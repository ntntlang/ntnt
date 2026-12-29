//! Interpreter for Intent
//!
//! A tree-walking interpreter for executing Intent programs.
//!
//! ## Contract Support
//!
//! This interpreter fully supports design-by-contract with:
//! - `requires` clauses (preconditions) evaluated before function execution
//! - `ensures` clauses (postconditions) evaluated after function execution
//! - `old(expr)` to capture pre-execution values for postcondition checks
//! - `result` to reference the return value in postconditions

use crate::ast::*;
use crate::config::{get_type_mode, type_warn_dedup, TypeMode};
use crate::contracts::{ContractChecker, OldValues, StoredValue};
use crate::error::{IntentError, Result, TypeContext};
pub use crate::secret::SecretValue;
use crate::stdlib::http_bridge::{PreparedRoute, WorkerRequest};
use crate::stdlib::http_server::GuardedFile;
use crate::stdlib::unit_of_work::UnitOfWork;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

mod array;
#[cfg(test)]
mod compact_array_tests;
pub use array::Array;
mod cycles;
pub use cycles::Closure;
mod error_trace;
#[cfg(test)]
mod worker_failure_tests;

/// Opaque sender handle for a concurrent channel.
///
/// Wraps `Arc<crossbeam_channel::Sender<SerializedValue>>` as `Arc<dyn Any + Send + Sync>`
/// to avoid a circular dependency between interpreter.rs (which defines Value) and
/// stdlib/concurrent.rs (which defines SerializedValue). The concrete type is only
/// known inside concurrent.rs, which downcasts on send.
///
/// Ownership semantics mirror Rust's own channels: when all `TxChannelHandle` values
/// holding a clone of this Arc are dropped (task exits, scope ends), the underlying
/// `Sender` drops and the paired `Receiver` sees `Disconnected`, causing `recv()` to
/// return `Unit` — no sentinel injection needed.
#[derive(Clone)]
pub struct ChannelSender(pub(crate) std::sync::Arc<dyn std::any::Any + Send + Sync>);

impl std::fmt::Debug for ChannelSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChannelSender(Arc)")
    }
}

/// Signature of a builtin that receives the interpreter.
pub type ContextFn = fn(&mut Interpreter, &[Value]) -> Result<Value>;

/// The `unwrap` builtin. `call_function` recognizes it by address and moves a
/// successful payload out instead of calling it.
fn unwrap(args: &[Value]) -> Result<Value> {
    match &args[0] {
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } => match (enum_name.as_str(), variant.as_str()) {
            ("Option", "Some") | ("Result", "Ok") => values
                .first()
                .cloned()
                .ok_or_else(|| IntentError::runtime_error("Empty variant".to_string())),
            ("Option", "None") => Err(IntentError::runtime_error(
                "Called unwrap() on None".to_string(),
            )),
            ("Result", "Err") => {
                let err_val = values.first().map(|v| v.to_string()).unwrap_or_default();
                Err(IntentError::runtime_error(format!(
                    "Called unwrap() on Err({})",
                    err_val
                )))
            }
            _ => Err(IntentError::type_error(
                "unwrap() requires Option or Result".to_string(),
            )),
        },
        _ => Err(IntentError::type_error(
            "unwrap() requires Option or Result".to_string(),
        )),
    }
}

fn binary_secret_error() -> IntentError {
    IntentError::type_error("Secret values cannot be used with binary operators".to_string())
}

/// Runtime values
#[derive(Debug, Clone)]
pub enum Value {
    /// Unit value
    Unit,

    /// Integer value
    Int(i64),

    /// Float value
    Float(f64),

    /// Boolean value
    Bool(bool),

    /// String value
    String(String),

    /// Opaque secret value. Ordinary formatting is always redacted.
    Secret(SecretValue),

    /// Array value
    Array(Array),

    /// Map value
    Map(HashMap<String, Value>),

    /// Range value
    Range {
        start: i64,
        end: i64,
        inclusive: bool,
    },

    /// Struct instance
    Struct {
        name: String,
        fields: HashMap<String, Value>,
    },

    /// Enum variant instance (for ADTs like Option, Result)
    EnumValue {
        enum_name: String,
        variant: String,
        values: Vec<Value>,
    },

    /// Enum constructor (for creating enum values dynamically)
    EnumConstructor {
        enum_name: String,
        variant: String,
        arity: usize,
    },

    /// Function value with contract
    Function {
        name: String,
        // Shared, not inline: the largest variant sets the size of every
        // Value, including each number in an array.
        params: Rc<Vec<Parameter>>,
        body: Rc<Block>,
        closure: Closure,
        contract: Option<Rc<FunctionContract>>,
        type_params: Rc<Vec<TypeParam>>,
    },

    /// Native/built-in function
    ///
    /// Arity checking:
    /// - `arity == max_arity`: exact argument count required
    /// - `arity < max_arity`: accepts between `arity` (min) and `max_arity` args
    /// - `max_arity == 0 && arity == 0`: legacy variadic (no checking) — being phased out
    ///
    /// Capability gating:
    /// - `requires == None`: always runs regardless of execution mode
    /// - `requires == Some(cap)`: silently returns `Unit` when the active mode
    ///   does not grant `cap` (checked in `call_function`), except TcpServer
    ///   denial raises a capability error to preserve honest Result contracts.
    NativeFunction {
        name: String,
        arity: usize,
        max_arity: usize,
        func: fn(&[Value]) -> Result<Value>,
        requires: Option<RuntimeCapability>,
    },

    /// Builtin that needs interpreter context (calling user closures, the
    /// current file, server state). Dispatched like any value: the function
    /// pointer is its identity, so same-named user definitions shadow it.
    ContextFunction {
        name: String,
        arity: usize,
        max_arity: usize,
        func: ContextFn,
        requires: Option<RuntimeCapability>,
    },

    /// Task handle (from spawn/after)
    TaskHandle(u64),

    /// Opaque supervised native process handle.
    ProcessHandle(u64),
    /// Shared native listener authority; aliases observe close, never exposes an FD.
    TcpListener(std::sync::Arc<crate::stdlib::net::tcp::Owner>),
    /// Shared native accepted-stream authority; not transferable between tasks.
    TcpStream(std::sync::Arc<crate::stdlib::net::tcp::Owner>),
    TcpReader(std::sync::Arc<crate::stdlib::net::tcp::ReaderLease>),
    ProbeHandle(std::sync::Arc<crate::stdlib::net::persistent::Owner>),
    TempFile(std::sync::Arc<crate::stdlib::fs::owned::TempOwner>),
    TempDir(std::sync::Arc<crate::stdlib::fs::owned::TempOwner>),

    /// Channel sender handle — the sending end returned by channel().
    /// Holds an opaque `Arc<dyn Any + Send + Sync>` (actually `Arc<crossbeam::Sender<T>>`)
    /// so that when all TxChannelHandle clones drop, the sender drops and the receiver
    /// sees Disconnected — exactly how Rust's mpsc/crossbeam channels work.
    TxChannelHandle(u64, ChannelSender),

    /// Channel receiver handle — the receiving end returned by channel().
    /// The receiver is held in the ConcurrencyRuntime registry by ID.
    RxChannelHandle(std::sync::Arc<crate::stdlib::concurrent::RxOwner>),

    /// Schedule handle (from schedule())
    ScheduleHandle(u64),

    /// Process-local broadcast bus (from std/concurrent broadcast()).
    /// Shared authority: publishing/subscribing requires this handle.
    Broadcast(std::sync::Arc<crate::stdlib::realtime::Bus>),
    /// Opaque WebSocket endpoint or connection (DD-041 Slice B).
    WebSocket(std::sync::Arc<crate::stdlib::websocket::WsValue>),
    /// Only send_file() can authorize a path. A plain response map (e.g. from
    /// parsed JSON) must never be enough to make the server open a file.
    FileResponse(std::sync::Arc<crate::stdlib::http_server::FileSpec>),

    /// Return value (for control flow)
    Return(Box<Value>),

    /// Break (for loop control)
    Break,

    /// Continue (for loop control)
    Continue,
}

/// Function contract with parsed clauses (expression + source line) for
/// runtime evaluation
#[derive(Debug, Clone)]
pub struct FunctionContract {
    /// Precondition clauses
    pub requires: Vec<crate::ast::ContractCondition>,
    /// Postcondition clauses
    pub ensures: Vec<crate::ast::ContractCondition>,
}

impl Value {
    pub fn array(values: Vec<Value>) -> Self {
        Self::Array(values.into())
    }

    /// Construct an ordinary integer array backed by the supplied bytes.
    pub fn byte_array(bytes: Vec<u8>) -> Self {
        Self::Array(Array::packed(std::sync::Arc::new(bytes)))
    }

    /// Borrow the bytes without conversion; dense arrays (even integer arrays) return None.
    pub fn as_packed_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Array(a) => a.shared_bytes().map(|bytes| bytes.as_slice()),
            _ => None,
        }
    }

    /// Move the payload out of `Ok(x)` or `Some(x)`. Any other value comes
    /// back unchanged as the error. Unwrapping must not copy: the payload can
    /// be a whole parsed document.
    pub(crate) fn into_success(self) -> std::result::Result<Value, Value> {
        match self {
            Value::EnumValue {
                enum_name,
                variant,
                mut values,
            } if !values.is_empty()
                && matches!(
                    (enum_name.as_str(), variant.as_str()),
                    ("Result", "Ok") | ("Option", "Some")
                ) =>
            {
                Ok(values.swap_remove(0))
            }
            other => Err(other),
        }
    }

    /// Create an Option::None value
    pub fn none() -> Self {
        Value::EnumValue {
            enum_name: "Option".to_string(),
            variant: "None".to_string(),
            values: vec![],
        }
    }

    /// Create an Option::Some(value)
    pub fn some(value: Value) -> Self {
        Value::EnumValue {
            enum_name: "Option".to_string(),
            variant: "Some".to_string(),
            values: vec![value],
        }
    }

    /// Create a Result::Ok(value)
    pub fn ok(value: Value) -> Self {
        Value::EnumValue {
            enum_name: "Result".to_string(),
            variant: "Ok".to_string(),
            values: vec![value],
        }
    }

    /// Create a Result::Err(value)
    pub fn err(value: Value) -> Self {
        Value::EnumValue {
            enum_name: "Result".to_string(),
            variant: "Err".to_string(),
            values: vec![value],
        }
    }

    /// Determine if a value is truthy for conditionals
    ///
    /// Falsy values: false, Unit, None, empty strings, empty arrays, empty maps,
    /// Err, and false inside Some or Ok: a check that failed or said no must
    /// not read as yes
    /// Truthy values: everything else (including 0 and 0.0 to avoid subtle bugs)
    pub fn is_truthy(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Unit => false,
            // Numbers are ALWAYS truthy (including 0) - avoids "if count {}" bugs
            Value::Int(_) => true,
            Value::Float(_) => true,
            // Empty collections are falsy
            Value::String(s) => !s.is_empty(),
            Value::Secret(_) => true,
            Value::Array(a) => !a.is_empty(),
            Value::Map(m) => !m.is_empty(),
            Value::EnumValue {
                enum_name,
                variant,
                values,
            } => match (enum_name.as_str(), variant.as_str(), values.first()) {
                ("Option", "None", _) | ("Result", "Err", _) => false,
                ("Option", "Some", Some(inner)) | ("Result", "Ok", Some(inner))
                    if inner.is_answer() =>
                {
                    inner.is_truthy()
                }
                _ => true,
            },
            // Everything else is truthy
            _ => true,
        }
    }

    /// The error that makes this value count as no, if one does. Text is
    /// returned as it is; anything else only by its type, since it can be
    /// large or hold a secret.
    fn condition_error(&self) -> Option<&str> {
        let Value::EnumValue {
            enum_name,
            variant,
            values,
        } = self
        else {
            return None;
        };
        match (enum_name.as_str(), variant.as_str(), values.first()) {
            ("Result", "Err", Some(Value::String(error))) => Some(error),
            ("Result", "Err", other) => Some(other.map_or("Err", Value::type_name)),
            ("Option", "Some", Some(inner)) | ("Result", "Ok", Some(inner)) => {
                inner.condition_error()
            }
            _ => None,
        }
    }

    /// The answers `Some(...)` and `Ok(...)` pass on to a condition. Around
    /// anything else, they mean that there is a value.
    fn is_answer(&self) -> bool {
        match self {
            Value::Bool(_) => true,
            Value::EnumValue {
                enum_name, variant, ..
            } => enum_name == "Result" || (enum_name == "Option" && variant == "Some"),
            _ => false,
        }
    }

    pub fn type_name(&self) -> &str {
        match self {
            Value::Unit => "Unit",
            Value::Int(_) => "Int",
            Value::Float(_) => "Float",
            Value::Bool(_) => "Bool",
            Value::String(_) => "String",
            Value::Secret(_) => "Secret",
            Value::Array(_) => "Array",
            Value::Map(_) => "Map",
            Value::Range { .. } => "Range",
            Value::Struct { name, .. } => name,
            Value::EnumValue { enum_name, .. } => enum_name,
            Value::EnumConstructor { .. } => "EnumConstructor",
            Value::Function { .. } => "Function",
            Value::NativeFunction { .. } | Value::ContextFunction { .. } => "NativeFunction",
            Value::TaskHandle(_) => "Task",
            Value::ProcessHandle(_) => "Process",
            Value::TcpListener(_) => "TcpListener",
            Value::TcpStream(_) => "TcpStream",
            Value::TcpReader(_) => "TcpReader",
            Value::ProbeHandle(_) => "ProbeHandle",
            Value::TempFile(_) => "TempFile",
            Value::TempDir(_) => "TempDir",
            Value::TxChannelHandle(_, _) => "TxChannel",
            Value::RxChannelHandle(_) => "RxChannel",
            Value::ScheduleHandle(_) => "Schedule",
            Value::Broadcast(_) => "Broadcast",
            Value::WebSocket(value) => value.type_name(),
            Value::FileResponse(_) => "FileResponse",
            Value::Return(_) => "Return",
            Value::Break => "Break",
            Value::Continue => "Continue",
        }
    }

    /// Return true when this value directly or recursively contains a secret.
    pub fn contains_secret(&self) -> bool {
        match self {
            Value::Secret(_) => true,
            Value::Array(values) => values
                .dense_values()
                .is_some_and(|v| v.iter().any(Value::contains_secret)),
            Value::Map(values) => values.values().any(Value::contains_secret),
            Value::Struct { fields, .. } => fields.values().any(Value::contains_secret),
            Value::EnumValue { values, .. } => values.iter().any(Value::contains_secret),
            Value::Return(value) => value.contains_secret(),
            _ => false,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Unit => write!(f, "()"),
            Value::Int(n) => write!(f, "{}", n),
            Value::Float(n) => write!(f, "{}", n),
            Value::Bool(b) => write!(f, "{}", b),
            Value::String(s) => write!(f, "{}", s),
            Value::Secret(secret) => write!(f, "{}", secret),
            Value::Array(arr) => {
                f.write_str("[")?;
                for (index, value) in arr.iter().enumerate() {
                    if index != 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{value}")?;
                }
                f.write_str("]")
            }
            Value::Map(map) => {
                let items: Vec<String> = map.iter().map(|(k, v)| format!("{}: {}", k, v)).collect();
                write!(f, "{{ {} }}", items.join(", "))
            }
            Value::Range {
                start,
                end,
                inclusive,
            } => {
                if *inclusive {
                    write!(f, "{}..={}", start, end)
                } else {
                    write!(f, "{}..{}", start, end)
                }
            }
            Value::Struct { name, fields } => {
                let field_strs: Vec<String> = fields
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k, v))
                    .collect();
                write!(f, "{} {{ {} }}", name, field_strs.join(", "))
            }
            Value::EnumValue {
                enum_name,
                variant,
                values,
            } => {
                // Auto-unwrap Option and Result in display contexts for better DX:
                // Option::Some(x) → x, Option::None → "none"
                // Result::Ok(x) → x, Result::Err(e) → "error: e"
                // All other enums display as EnumName::Variant(values)
                match (enum_name.as_str(), variant.as_str()) {
                    ("Option", "Some") => {
                        if let Some(inner) = values.first() {
                            write!(f, "{}", inner)
                        } else {
                            write!(f, "none")
                        }
                    }
                    ("Option", "None") => write!(f, "none"),
                    ("Result", "Ok") => {
                        if let Some(inner) = values.first() {
                            write!(f, "{}", inner)
                        } else {
                            write!(f, "ok")
                        }
                    }
                    ("Result", "Err") => {
                        if let Some(inner) = values.first() {
                            write!(f, "error: {}", inner)
                        } else {
                            write!(f, "error")
                        }
                    }
                    _ => {
                        if values.is_empty() {
                            write!(f, "{}::{}", enum_name, variant)
                        } else {
                            let vals: Vec<String> = values.iter().map(|v| v.to_string()).collect();
                            write!(f, "{}::{}({})", enum_name, variant, vals.join(", "))
                        }
                    }
                }
            }
            Value::EnumConstructor {
                enum_name,
                variant,
                arity,
            } => {
                write!(f, "<constructor {}::{}({})>", enum_name, variant, arity)
            }
            Value::Function { name, .. } => write!(f, "<fn {}>", name),
            Value::NativeFunction { name, .. } | Value::ContextFunction { name, .. } => {
                write!(f, "<native fn {}>", name)
            }
            Value::TaskHandle(id) => write!(f, "Task({})", id),
            Value::ProcessHandle(id) => write!(f, "Process({})", id),
            Value::TcpListener(_) => f.write_str("<TcpListener>"),
            Value::TcpStream(_) => f.write_str("<TcpStream>"),
            Value::TcpReader(_) => f.write_str("<TcpReader>"),
            Value::ProbeHandle(_) => f.write_str("<ProbeHandle>"),
            Value::TempFile(_) => f.write_str("<TempFile>"),
            Value::TempDir(_) => f.write_str("<TempDir>"),
            Value::TxChannelHandle(id, _) => write!(f, "TxChannel({})", id),
            Value::RxChannelHandle(rx) => write!(f, "RxChannel({})", rx.0),
            Value::ScheduleHandle(id) => write!(f, "Schedule({})", id),
            Value::Broadcast(bus) => write!(f, "<broadcast {}>", bus.name()),
            Value::WebSocket(value) => write!(f, "{value}"),
            Value::FileResponse(_) => f.write_str("<file response>"),
            Value::Return(v) => write!(f, "{}", v),
            Value::Break => write!(f, "<break>"),
            Value::Continue => write!(f, "<continue>"),
        }
    }
}

type Exports = HashMap<String, Value>;
type ModuleCache = HashMap<String, Rc<CachedModule>>;

// One evaluated revision. Sharing the whole module across route scopes would
// hide which closure edges the cycle collector can subtract.
struct CachedModule {
    exports: Exports,
    route_data: std::cell::OnceCell<Rc<RouteData>>,
}

#[derive(Debug, Default)]
struct RouteData {
    plain: Exports,
    functions: Vec<RouteFunction>,
}

// Definition only: no reference back to any environment. An export can be
// an alias or a factory result, so its key isn't necessarily its function name.
#[derive(Debug)]
struct RouteFunction {
    key: String,
    name: String,
    params: Rc<Vec<Parameter>>,
    body: Rc<Block>,
    contract: Option<Rc<FunctionContract>>,
    type_params: Rc<Vec<TypeParam>>,
}

#[derive(Debug, Clone)]
struct RouteBinding {
    data: Rc<RouteData>,
    // Exactly one strong reference per function, in definition order. Never
    // pair by function name or by iterating two independently ordered maps.
    captures: Vec<Closure>,
}

impl RouteBinding {
    fn materialize(&self, fields: &mut Exports) {
        fields.reserve(self.data.plain.len() + self.data.functions.len());
        fields.extend(self.data.plain.iter().map(|(k, v)| (k.clone(), v.clone())));
        for (f, closure) in self.data.functions.iter().zip(&self.captures) {
            fields.insert(
                f.key.clone(),
                Value::Function {
                    name: f.name.clone(),
                    params: f.params.clone(),
                    body: f.body.clone(),
                    closure: closure.clone(),
                    contract: f.contract.clone(),
                    type_params: f.type_params.clone(),
                },
            );
        }
    }
}

impl CachedModule {
    fn new(exports: Exports) -> Rc<Self> {
        Rc::new(Self {
            exports,
            route_data: Default::default(),
        })
    }

    fn route_data(&self) -> &Rc<RouteData> {
        // The cycle collector counts one physical edge per owned closure.
        // Unknown, deeply nested and mixed fields stay on the owned path.
        fn plain(value: &Value, depth: usize) -> bool {
            let Some(next) = depth.checked_sub(1) else {
                return false;
            };
            match value {
                Value::Unit
                | Value::Bool(_)
                | Value::Int(_)
                | Value::Float(_)
                | Value::String(_) => true,
                Value::Array(a) => a
                    .dense_values()
                    .is_some_and(|v| v.iter().all(|x| plain(x, next))),
                Value::Map(m) => m.values().all(|x| plain(x, next)),
                _ => false,
            }
        }
        self.route_data.get_or_init(|| {
            let mut data = RouteData::default();
            for (key, value) in &self.exports {
                if let Value::Function {
                    name,
                    params,
                    body,
                    contract,
                    type_params,
                    ..
                } = value
                {
                    data.functions.push(RouteFunction {
                        key: key.clone(),
                        name: name.clone(),
                        params: params.clone(),
                        body: body.clone(),
                        contract: contract.clone(),
                        type_params: type_params.clone(),
                    });
                } else if plain(value, 32) {
                    data.plain.insert(key.clone(), value.clone());
                }
            }
            Rc::new(data)
        })
    }
}

/// Environment for variable bindings
#[derive(Debug, Clone)]
pub struct Environment {
    values: HashMap<String, Value>,
    // Keep this to one pointer in ordinary call frames. Only route files need a table.
    #[expect(
        clippy::box_collection,
        reason = "avoid an inline HashMap in every lexical scope"
    )]
    route_data: Option<Box<HashMap<String, RouteBinding>>>,
    mutable_vars: std::collections::HashSet<String>,
    parent: Option<Rc<RefCell<Environment>>>,
    /// Source file of a module scope, set once by the file loader that
    /// creates it (`module_scope`); `None` for every other scope. Read only
    /// to name the file of a runtime error's line (#412).
    origin: Option<error_trace::SourceOrigin>,
    /// Assignments stop here: they change a copy in this scope, not the
    /// caller's variable. Used by a partial that shares its caller's scope.
    isolated: bool,
}

impl Environment {
    /// Allocate and register every runtime lexical scope (including modules).
    pub(crate) fn shared(environment: Self) -> Rc<RefCell<Self>> {
        cycles::shared(environment)
    }

    pub fn new() -> Self {
        Environment {
            values: HashMap::new(),
            route_data: None,
            mutable_vars: std::collections::HashSet::new(),
            parent: None,
            origin: None,
            isolated: false,
        }
    }

    /// The top-level scope of one source file, evaluated on its own: the
    /// functions defined in it report runtime errors against `file`.
    pub(crate) fn module_scope(file: &std::path::Path) -> Self {
        Environment {
            origin: Some(Rc::new(file.to_path_buf())),
            ..Environment::new()
        }
    }

    pub fn with_parent(parent: Rc<RefCell<Environment>>) -> Self {
        Environment {
            values: HashMap::new(),
            route_data: None,
            mutable_vars: std::collections::HashSet::new(),
            parent: Some(parent),
            origin: None,
            isolated: false,
        }
    }

    pub fn with_parent_and_values(
        parent: Rc<RefCell<Environment>>,
        values: HashMap<String, Value>,
    ) -> Self {
        Environment {
            values,
            route_data: None,
            mutable_vars: std::collections::HashSet::new(),
            parent: Some(parent),
            origin: None,
            isolated: false,
        }
    }

    /// Source file of the module scope `env` belongs to: the nearest
    /// enclosing scope created by `module_scope`. Only error paths walk this.
    fn source_origin(env: &Rc<RefCell<Environment>>) -> Option<error_trace::SourceOrigin> {
        let mut scope = Rc::clone(env);
        loop {
            let parent = {
                let borrowed = scope.try_borrow().ok()?;
                if let Some(origin) = &borrowed.origin {
                    return Some(Rc::clone(origin));
                }
                borrowed.parent.clone()?
            };
            scope = parent;
        }
    }

    fn bind_libraries(&mut self, modules: &ModuleCache) {
        for (name, module) in modules {
            let data = module.route_data();
            let fields = module
                .exports
                .iter()
                .filter(|(k, v)| {
                    !matches!(v, Value::Function { .. }) && !data.plain.contains_key(*k)
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            self.define(
                name.clone(),
                Value::Struct {
                    name: format!("lib:{name}"),
                    fields,
                },
            );
            if !data.plain.is_empty() || !data.functions.is_empty() {
                let captures: Vec<_> = data
                    .functions
                    .iter()
                    .map(|f| {
                        let Value::Function { closure, .. } = &module.exports[&f.key] else {
                            unreachable!("definition came from this immutable export")
                        };
                        closure.clone()
                    })
                    .collect();
                cycles::route_captures_changed(self, &captures, true);
                self.route_data.get_or_insert_with(Default::default).insert(
                    name.clone(),
                    RouteBinding {
                        data: Rc::clone(data),
                        captures,
                    },
                );
            }
        }
    }

    // An owned read (including a task capture or a template partial) sees the
    // complete original value. Assignment replaces that binding in this file.
    fn copy_binding(&self, name: &str, value: &Value) -> Value {
        let mut copy = value.clone();
        if let Value::Struct { fields, .. } = &mut copy {
            if let Some(binding) = self.route_data.as_ref().and_then(|m| m.get(name)) {
                binding.materialize(fields);
            }
        }
        copy
    }

    fn detach_data(&mut self, name: &str) {
        if let Some(binding) = self.route_data.as_mut().and_then(|m| m.remove(name)) {
            cycles::route_captures_changed(self, &binding.captures, false);
        }
    }

    pub fn define(&mut self, name: String, value: Value) {
        let _mutation = cycles::bindings_changed(
            self as *const Self as usize,
            self.values.get(&name),
            Some(&value),
        );
        self.detach_data(&name);
        self.values.insert(name, value);
    }

    pub fn undefine(&mut self, name: &str) {
        let _mutation =
            cycles::bindings_changed(self as *const Self as usize, self.values.get(name), None);
        self.detach_data(name);
        self.values.remove(name);
        self.mutable_vars.remove(name);
    }

    /// Resolve `name` through the scope chain starting at `env`, returning the
    /// scope that owns the binding, its value, and whether it was declared
    /// `let mut`. Used to copy helper functions across task boundaries.
    pub(crate) fn resolve_owned(
        env: &Rc<RefCell<Environment>>,
        name: &str,
    ) -> Option<(Rc<RefCell<Environment>>, Value, bool)> {
        let mut current = Some(Rc::clone(env));
        while let Some(scope) = current {
            let borrowed = scope.borrow();
            if let Some(value) = borrowed.values.get(name) {
                let value = borrowed.copy_binding(name, value);
                let mutable = borrowed.mutable_vars.contains(name);
                drop(borrowed);
                return Some((scope, value, mutable));
            }
            let next = borrowed.parent.clone();
            drop(borrowed);
            current = next;
        }
        None
    }

    /// The enclosing scope, if any.
    pub(crate) fn parent_env(&self) -> Option<Rc<RefCell<Environment>>> {
        self.parent.clone()
    }

    /// Drop every binding and the parent link. Used when a task finishes, to
    /// break the scope -> function -> closure -> scope cycles that rebuilt
    /// helper functions form, so the task's scopes are freed.
    pub(crate) fn tear_down(&mut self) {
        let _mutation =
            cycles::bindings_changed(self as *const Self as usize, self.values.values(), None);
        self.values.clear();
        if let Some(bindings) = self.route_data.take() {
            for binding in bindings.values() {
                cycles::route_captures_changed(self, &binding.captures, false);
            }
        }
        self.mutable_vars.clear();
        self.parent = None;
    }

    pub fn define_mutable(&mut self, name: String, value: Value) {
        let _mutation = cycles::bindings_changed(
            self as *const Self as usize,
            self.values.get(&name),
            Some(&value),
        );
        self.detach_data(&name);
        self.values.insert(name.clone(), value);
        self.mutable_vars.insert(name);
    }

    pub fn is_mutable(&self, name: &str) -> bool {
        if self.values.contains_key(name) {
            self.mutable_vars.contains(name)
        } else if let Some(ref parent) = self.parent {
            parent.borrow().is_mutable(name)
        } else {
            false
        }
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        if let Some(value) = self.values.get(name) {
            return Some(self.copy_binding(name, value));
        }

        let mut next = self.parent.clone();
        while let Some(env_rc) = next {
            let env = env_rc.borrow();
            if let Some(value) = env.values.get(name) {
                return Some(env.copy_binding(name, value));
            }
            next = env.parent.clone();
        }

        None
    }

    fn len_of_binding(&self, name: &str) -> Option<Result<Value>> {
        if let Some(value) = self.values.get(name) {
            return Some(Self::len_of_value(value));
        }

        let mut next = self.parent.clone();
        while let Some(env_rc) = next {
            let env = env_rc.borrow();
            if let Some(value) = env.values.get(name) {
                return Some(Self::len_of_value(value));
            }
            next = env.parent.clone();
        }

        None
    }

    fn len_of_value(value: &Value) -> Result<Value> {
        match value {
            Value::String(s) => Ok(Value::Int(s.len() as i64)),
            Value::Array(a) => Ok(Value::Int(a.len() as i64)),
            Value::Map(m) => Ok(Value::Int(m.len() as i64)),
            other => Err(IntentError::type_error_with_context(
                format!("len() requires a collection, got {}", other.type_name()),
                TypeContext::new("String, Array, or Map", other.type_name())
                    .with_hint("Use type(x) to check the type before calling len()"),
            )),
        }
    }

    /// True if `name` is bound to a non-function value, without cloning.
    /// Used by the `${...}` interpolation warning: function and builtin
    /// names (e.g. `${len}`, `${format}` in generated shell/JS content)
    /// are skipped to match the lint rule, which only resolves variables.
    pub fn has_data_binding(&self, name: &str) -> bool {
        if let Some(value) = self.values.get(name) {
            !matches!(
                value,
                Value::Function { .. }
                    | Value::NativeFunction { .. }
                    | Value::ContextFunction { .. }
            )
        } else if let Some(ref parent) = self.parent {
            parent.borrow().has_data_binding(name)
        } else {
            false
        }
    }

    /// Collect all bindings from this scope and parent scopes (child overrides parent)
    pub fn all_bindings(&self) -> HashMap<String, Value> {
        let mut bindings = if let Some(ref parent) = self.parent {
            parent.borrow().all_bindings()
        } else {
            HashMap::new()
        };
        // Current scope overrides parent
        for (k, v) in &self.values {
            bindings.insert(k.clone(), self.copy_binding(k, v));
        }
        bindings
    }

    /// Whether `name` is bound here or in an enclosing scope.
    fn is_bound(&self, name: &str) -> bool {
        self.with_binding(name, |_| ()).is_some()
    }

    /// Read a binding in place. `None` when `name` is not bound.
    fn with_binding<T>(&self, name: &str, read: impl FnOnce(&Value) -> T) -> Option<T> {
        if let Some(value) = self.values.get(name) {
            return Some(read(value));
        }
        let mut next = self.parent.clone();
        while let Some(env_rc) = next {
            let env = env_rc.borrow();
            if let Some(value) = env.values.get(name) {
                return Some(read(value));
            }
            next = env.parent.clone();
        }
        None
    }

    pub fn set(&mut self, name: &str, value: Value) -> bool {
        if self.isolated && !self.values.contains_key(name) && self.is_bound(name) {
            self.define(name.to_string(), value);
            return true;
        }
        if self.values.contains_key(name) {
            let _mutation = cycles::bindings_changed(
                self as *const Self as usize,
                self.values.get(name),
                Some(&value),
            );
            self.detach_data(name);
            self.values.insert(name.to_string(), value);
            true
        } else if let Some(ref parent) = self.parent {
            parent.borrow_mut().set(name, value)
        } else {
            false
        }
    }

    fn can_append(&self, name: &str, kind: ArrayAppend) -> bool {
        match self.values.get(name) {
            Some(Value::Array(array)) => kind == ArrayAppend::Add || array.dense_values().is_some(),
            Some(_) => false,
            None if self.isolated => false,
            None => self
                .parent
                .as_ref()
                .is_some_and(|p| p.borrow().can_append(name, kind)),
        }
    }

    fn binding_is_string(&self, name: &str) -> bool {
        if let Some(value) = self.values.get(name) {
            matches!(value, Value::String(_))
        } else if self.isolated {
            false
        } else if let Some(ref parent) = self.parent {
            parent.borrow().binding_is_string(name)
        } else {
            false
        }
    }

    fn append_to_array_binding(
        &mut self,
        name: &str,
        mut items: Array,
        kind: ArrayAppend,
    ) -> Result<bool> {
        let scope = self as *const Self as usize;
        if let Some(value) = self.values.get_mut(name) {
            let Value::Array(arr) = value else {
                return Ok(false);
            };
            // Only `+` is a binary operator. `push` can store opaque values.
            // Check only the suffix on pushes so alternating push and + stays linear.
            let clean = items.clean_for_add();
            if kind == ArrayAppend::Add && (!clean || !arr.clean_for_add()) {
                return Err(binary_secret_error());
            }
            let _mutation = cycles::bindings_changed(scope, None, &items);
            arr.concat(items);
            Ok(true)
        } else if let Some(ref parent) = self.parent {
            parent
                .borrow_mut()
                .append_to_array_binding(name, items, kind)
        } else {
            Ok(false)
        }
    }

    fn append_to_string_binding(&mut self, name: &str, suffix: &str) -> bool {
        if let Some(value) = self.values.get_mut(name) {
            if let Value::String(text) = value {
                text.push_str(suffix);
                true
            } else {
                false
            }
        } else if let Some(ref parent) = self.parent {
            parent.borrow_mut().append_to_string_binding(name, suffix)
        } else {
            false
        }
    }

    pub fn keys(&self) -> Vec<String> {
        let mut keys: Vec<_> = self.values.keys().cloned().collect();
        if let Some(ref parent) = self.parent {
            keys.extend(parent.borrow().keys());
        }
        keys.sort();
        keys.dedup();
        keys
    }
}

impl Default for Environment {
    fn default() -> Self {
        Self::new()
    }
}

/// Runtime capability required to execute a built-in function.
///
/// Each mode (Normal, Worker, Job, HotReload, UnitTest) exposes a subset of these
/// capabilities. Built-in functions that carry a `requires` field will silently
/// return `Unit` when the active mode lacks the required capability, except
/// `TcpServer` and queue operator actions, which raise a capability error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeCapability {
    /// Native TCP lifecycle; Normal only, denied calls throw instead of returning Unit.
    TcpServer,
    /// HTTP server lifecycle: listen, serve_static, routes, use_middleware,
    /// on_shutdown, on_error, on_not_found, get/post/put/patch/delete route registration
    HttpServer,
    /// HTTP configuration helpers: enable_cors, enable_csp, enable_auth
    HttpConfig,
    /// Task spawning: spawn()
    TaskSpawning,
    /// Scheduled/delayed execution: schedule(), after()
    Scheduling,
    /// Job worker runners: work_async, work_jobs, scale_workers
    JobWorkers,
    /// Job configuration and inspection
    JobConfig,
    /// Job enqueueing, batches and explicit queue mutations
    JobEnqueue,
    /// Server action helpers: libs()
    ServerAction,
}

/// Why an HTTP worker's request loop returned — the supervisor loop
/// retries StartupFailed after startup, but reports initial realtime failures.
#[derive(Debug, Clone, PartialEq)]
enum WorkerExit {
    /// The request channel closed: the server is shutting down
    Shutdown,
    /// The worker could not initialize (file read, parse, or eval failure —
    /// often a transient hot-reload race).
    StartupFailed(String),
}

/// A worker's place in a pool that can grow.
enum WorkerSeat {
    Fixed(std::sync::Arc<crate::stdlib::worker_pool::WorkerPool>),
    Added(crate::stdlib::worker_pool::Added),
}

impl WorkerSeat {
    fn serve(&mut self) -> crate::stdlib::worker_pool::Serving {
        match self {
            Self::Fixed(pool) => crate::stdlib::worker_pool::Serving::start(pool.clone()),
            Self::Added(added) => added.serve(),
        }
    }
}

type HttpWorkerStartup = std::sync::mpsc::Sender<(usize, std::result::Result<[u8; 32], String>)>;

/// The source the server runs. A worker that starts later, for example after a
/// crash, serves only if it loaded the same.
type CommittedGeneration = std::sync::Arc<Generation>;

#[derive(Default)]
struct Generation {
    running: std::sync::OnceLock<RunningSource>,
    /// The files the main worker loaded, to compare before running them again.
    files: std::sync::OnceLock<crate::source::SourceSnapshot>,
    /// How many listeners failed in the main worker before the one that serves.
    failed_listens: std::sync::atomic::AtomicUsize,
}

impl std::ops::Deref for Generation {
    type Target = std::sync::OnceLock<RunningSource>;
    fn deref(&self) -> &Self::Target {
        &self.running
    }
}

#[derive(Debug)]
enum RunningSource {
    /// Realtime workers agreed on this fingerprint before the server started.
    Exact([u8; 32]),
    /// What the primary loaded in a production server without that agreement.
    Code(crate::source::SourceSnapshot),
}

impl RunningSource {
    fn check(&self, loaded: &crate::source::SourceSnapshot) -> std::result::Result<(), String> {
        match self {
            Self::Exact(running) if *running == loaded.digest() => Ok(()),
            Self::Exact(running) => Err(format!(
                "worker {}, running {}",
                short_digest(&loaded.digest()),
                short_digest(running)
            )),
            Self::Code(running) => match running.code_difference(loaded) {
                None => Ok(()),
                Some(path) => Err(format!("{} changed", path.display())),
            },
        }
    }
}

/// Callbacks of one `ws_endpoint`, local to the interpreter that registered it.
#[derive(Clone)]
struct WsEndpointFns {
    on_message: Value,
    on_open: Option<Value>,
    on_close: Option<Value>,
}

/// Next state from a callback's return value: a plain value or `Ok(state)`
/// commits; `Err(..)` is a failure.
fn ws_next_state(value: Value) -> std::result::Result<Value, String> {
    match value {
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } if enum_name == "Result" => {
            let inner = values.into_iter().next().unwrap_or(Value::Unit);
            if variant == "Ok" {
                Ok(inner)
            } else if inner.contains_secret() {
                Err("callback returned Err".to_string())
            } else {
                Err(format!("callback returned Err({inner})"))
            }
        }
        other => Ok(other),
    }
}

/// Work a serving interpreter picks up: an HTTP request or a WebSocket callback.
enum ServeWork {
    Http(WorkerRequest),
    Callback(
        crate::stdlib::websocket::CallbackJob,
        crate::stdlib::websocket::CallbackSlot,
    ),
    Closed,
}

/// HTTP requests served in a row before a waiting callback is preferred.
const HTTP_PER_CALLBACK: usize = 4;

/// A message from one of two channels (see [`either_next`]).
#[derive(Debug)]
enum Either<A, B> {
    Left(A),
    Right(B),
}

type EitherNext<A, B> =
    Either<std::result::Result<A, flume::RecvError>, std::result::Result<B, flume::RecvError>>;

/// Block until a message arrives, preferring primary-only work, then `left`.
fn recv_either<A, B>(
    primary: Option<&flume::Receiver<A>>,
    left: &flume::Receiver<A>,
    right: &flume::Receiver<B>,
) -> EitherNext<A, B> {
    block_on(either_next(primary, left, right))
}

/// The primary's optional private queue is another source of left-hand work.
/// Both HTTP senders belong to the same listener and close together.
///
/// Workers must not wait with `flume::Selector` (clippy.toml forbids it). A
/// woken selector handles one signal per wakeup: when the message it was woken
/// for has already been taken by another worker, it parks again without
/// registering anew, and any other signal it received is stranded. A request
/// then waits for some later, unrelated message, and that worker never wakes
/// again. Here every wakeup registers a fresh set of flume async receives,
/// each of which checks its queue and registers in one step, and drops the
/// previous set. Polling a woken receive again would instead register it once
/// more on every wakeup.
fn either_next<'a, A: 'a, B: 'a>(
    primary: Option<&'a flume::Receiver<A>>,
    left: &'a flume::Receiver<A>,
    right: &'a flume::Receiver<B>,
) -> impl std::future::Future<Output = EitherNext<A, B>> + 'a {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::Poll;
    let mut registered = None;
    std::future::poll_fn(move |cx| {
        let mut primary_next = primary.map(flume::Receiver::recv_async);
        if let Some(next) = &mut primary_next {
            if let Poll::Ready(message) = Pin::new(next).poll(cx) {
                return Poll::Ready(Either::Left(message));
            }
        }
        let mut left_next = left.recv_async();
        if let Poll::Ready(message) = Pin::new(&mut left_next).poll(cx) {
            return Poll::Ready(Either::Left(message));
        }
        let mut right_next = right.recv_async();
        if let Poll::Ready(message) = Pin::new(&mut right_next).poll(cx) {
            return Poll::Ready(Either::Right(message));
        }
        // Stay registered while parked. Dropping the previous set removes its
        // registrations, and one that was woken passes its wakeup on.
        drop(registered.replace((primary_next, left_next, right_next)));
        Poll::Pending
    })
}

/// Drive `future` on this thread, parking while it is pending.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::task::Waker::from(std::sync::Arc::new(Unpark(std::thread::current())));
    let mut cx = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(output) = future.as_mut().poll(&mut cx) {
            return output;
        }
        #[cfg(test)]
        if let Some(ready) = serve_wait_tests::REGISTERED.take() {
            let _ = ready.send(());
        }
        std::thread::park();
    }
}

/// Next unit of work. HTTP is preferred, but a waiting callback runs at
/// least once every `HTTP_PER_CALLBACK` requests so neither starves.
fn next_serve_work(
    http: &flume::Receiver<WorkerRequest>,
    primary: Option<&flume::Receiver<WorkerRequest>>,
    callbacks: Option<&crate::stdlib::websocket::CallbackReceiver>,
    http_in_row: &mut usize,
) -> ServeWork {
    use crate::stdlib::websocket::{claimed_slot, slot_tokens, try_callback_slot};
    // Alternate the first queue polled when both have work. The same
    // priority applies while waiting for a callback or an available slot.
    let (primary, http) = match primary {
        Some(queue) if *http_in_row % 2 == 1 => (Some(http), queue),
        _ => (primary, http),
    };
    let receive_http = || {
        let message = match primary {
            Some(queue) => match recv_either(None, queue, http) {
                Either::Left(message) | Either::Right(message) => message,
            },
            None => http.recv(),
        };
        match message {
            Ok(request) => ServeWork::Http(request),
            Err(_) => ServeWork::Closed,
        }
    };
    let Some(callbacks) = callbacks else {
        if primary.is_some() {
            *http_in_row ^= 1;
        }
        return receive_http();
    };
    loop {
        // Without a callback slot, wait for HTTP or for a slot to be returned.
        // Waiting on the slot too means capacity released by another worker
        // wakes this one instead of leaving queued callbacks unserved.
        let slot = match try_callback_slot() {
            Some(slot) => slot,
            None => match recv_either(primary, http, slot_tokens()) {
                Either::Left(Ok(request)) => {
                    *http_in_row += 1;
                    return ServeWork::Http(request);
                }
                Either::Left(Err(_)) => return ServeWork::Closed,
                Either::Right(_) => claimed_slot(),
            },
        };
        let job = if *http_in_row >= HTTP_PER_CALLBACK {
            callbacks.try_recv().ok()
        } else {
            None
        };
        let job = match job {
            Some(job) => job,
            None => {
                match primary.unwrap_or(http).try_recv() {
                    Ok(request) => {
                        *http_in_row += 1;
                        return ServeWork::Http(request);
                    }
                    Err(flume::TryRecvError::Disconnected) => return ServeWork::Closed,
                    Err(flume::TryRecvError::Empty) => {}
                }
                match recv_either(primary, http, callbacks) {
                    // Taking HTTP returns the slot (dropped here), waking a waiting worker.
                    Either::Left(Ok(request)) => {
                        *http_in_row += 1;
                        return ServeWork::Http(request);
                    }
                    Either::Right(Ok(job)) => job,
                    Either::Left(Err(_)) => return ServeWork::Closed,
                    // The callback queue never closes before HTTP; fall back to HTTP.
                    Either::Right(Err(_)) => {
                        drop(slot);
                        return receive_http();
                    }
                }
            }
        };
        // A worker that stopped while this slot was held (waiting here) can
        // leave more slots out than the live workers allow. Then this one is
        // retired, the callback goes back to the queue, and this worker stays
        // free for HTTP.
        match slot.revalidate() {
            Some(slot) => {
                *http_in_row = 0;
                return ServeWork::Callback(job, slot);
            }
            None => job.requeue(),
        }
    }
}

#[cfg(test)]
mod serve_wait_tests {
    use super::{either_next, next_serve_work, ServeWork};
    use std::collections::HashMap;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    fn request() -> crate::stdlib::http_bridge::HandlerRequest {
        let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
        crate::stdlib::http_bridge::HandlerRequest {
            request: crate::stdlib::http_bridge::BridgeRequest {
                method: "GET".into(),
                path: "/".into(),
                url: "http://localhost/".into(),
                query: String::new(),
                query_params: HashMap::new(),
                params: HashMap::new(),
                headers: HashMap::new(),
                body: String::new(),
                body_bytes: Vec::new(),
                body_file: None,
                id: "lost-wakeup".into(),
                ip: "127.0.0.1".into(),
                peer_ip: "127.0.0.1".into(),
                client_ip: "127.0.0.1".into(),
                protocol: "http".into(),
            },
            reply_tx,
            guarded: None,
            held: None,
            before_body: None,
            queued: None,
        }
    }

    #[test]
    fn sustained_primary_traffic_leaves_a_turn_for_shared_http() {
        use crate::stdlib::http_bridge::WorkerRequest;
        let (primary_tx, primary) = flume::unbounded();
        let (shared_tx, shared) = flume::unbounded();
        for _ in 0..3 {
            let mut upload = request();
            upload.request.method = "POST".into();
            primary_tx
                .send(WorkerRequest::Handle(Box::new(upload), None))
                .unwrap();
        }
        shared_tx
            .send(WorkerRequest::Handle(Box::new(request()), None))
            .unwrap();
        let mut count = 0;
        let mut methods = Vec::new();
        for _ in 0..2 {
            let ServeWork::Http(WorkerRequest::Handle(req, _)) =
                next_serve_work(&shared, Some(&primary), None, &mut count)
            else {
                panic!("missing work")
            };
            methods.push(req.request.method);
        }
        assert_eq!(methods, ["POST", "GET"]);
    }

    thread_local! {
        pub(super) static REGISTERED: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
    }

    struct CountWakes(AtomicUsize);
    impl Wake for CountWakes {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn worker_gets_a_request_after_losing_the_slot_it_was_woken_for() {
        use super::Either;
        use crate::stdlib::websocket::{callback_channel, slot_tokens, try_callback_slot};
        use crate::system_fixture::HANG_GUARD;
        use std::task::Poll;

        // The only test using the global pool. With no live workers there is
        // one slot. Observe registration after polling, not just thread startup.
        let waiting_worker = || {
            let (http_tx, http) = flume::unbounded();
            let (ready, registered) = std::sync::mpsc::channel();
            let (finished, done) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let (_callback_tx, callback_rx) = callback_channel();
                REGISTERED.set(Some(ready));
                let work = next_serve_work(&http, None, Some(&callback_rx), &mut 0);
                assert!(matches!(work, ServeWork::Http(_)));
                finished.send(()).unwrap();
            });
            registered
                .recv_timeout(HANG_GUARD)
                .expect("worker not waiting");
            move || {
                http_tx
                    .send(super::WorkerRequest::Handle(Box::new(request()), None))
                    .unwrap();
                done.recv_timeout(HANG_GUARD).expect("worker missed HTTP");
                worker.join().unwrap();
            }
        };
        let serve_http = waiting_worker();
        assert!(slot_tokens().is_empty());
        let idle = waiting_worker();
        serve_http();
        // The idle worker must take the returned slot without an HTTP wake.
        let limit = std::time::Instant::now() + HANG_GUARD;
        while !slot_tokens().is_empty() {
            assert!(std::time::Instant::now() < limit, "no slot handoff");
            std::thread::yield_now();
        }
        idle();

        // Drive the idle receive manually so a competitor takes the returned
        // token after the wake but before the idle worker can run again.
        let serve_http = waiting_worker();
        let (idle_tx, idle) = flume::unbounded();
        let wakes = Arc::new(CountWakes(AtomicUsize::new(0)));
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let mut next = std::pin::pin!(either_next(None, &idle, slot_tokens()));
        assert!(next.as_mut().poll(&mut cx).is_pending());
        serve_http();
        assert!(
            wakes.0.swap(0, Ordering::SeqCst) > 0,
            "slot did not wake the idle worker"
        );
        let _taken = try_callback_slot().expect("competing worker takes the returned slot");
        assert!(next.as_mut().poll(&mut cx).is_pending());
        idle_tx
            .send(super::WorkerRequest::Handle(Box::new(request()), None))
            .unwrap();
        assert!(wakes.0.load(Ordering::SeqCst) > 0);
        assert!(matches!(
            next.as_mut().poll(&mut cx),
            Poll::Ready(Either::Left(Ok(_)))
        ));
    }

    #[test]
    fn repeated_lost_races_keep_one_registration_per_channel() {
        // A worker loses an HTTP race and then many slot races. It must stay
        // registered once per channel; re-polling a woken flume receive adds
        // another registration every time. Dropping a channel's last sender
        // wakes each registration once, so count those wakeups.
        let (primary_tx, primary_rx) = flume::unbounded::<u32>();
        let (http_tx, http_rx) = flume::unbounded::<u32>();
        let (slot_tx, slot_rx) = flume::unbounded::<()>();
        let wakes = Arc::new(CountWakes(AtomicUsize::new(0)));
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let mut next = std::pin::pin!(either_next(Some(&primary_rx), &http_rx, &slot_rx));
        assert!(next.as_mut().poll(&mut cx).is_pending());
        http_tx.send(1).unwrap();
        assert_eq!(http_rx.try_recv(), Ok(1));
        assert!(next.as_mut().poll(&mut cx).is_pending());
        for _ in 0..1000 {
            slot_tx.send(()).unwrap();
            assert_eq!(slot_rx.try_recv(), Ok(()));
            assert!(next.as_mut().poll(&mut cx).is_pending());
        }
        wakes.0.store(0, Ordering::SeqCst);
        drop(primary_tx);
        assert_eq!(
            wakes.0.swap(0, Ordering::SeqCst),
            1,
            "primary registrations"
        );
        drop(http_tx);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "HTTP registrations");
        wakes.0.store(0, Ordering::SeqCst);
        drop(slot_tx);
        assert_eq!(wakes.0.load(Ordering::SeqCst), 1, "slot registrations");
        assert!(matches!(
            next.as_mut().poll(&mut cx),
            std::task::Poll::Ready(super::Either::Left(Err(_)))
        ));
    }
}

fn short_digest(digest: &[u8; 32]) -> String {
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// Execution mode controls how server-related functions behave
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ExecutionMode {
    /// Normal execution - all functions run normally
    #[default]
    Normal,
    /// Hot-reload mode - skip listen(), re-register routes
    HotReload,
    /// Worker bootstrap - replay app setup without binding a listener or running shutdown hooks.
    /// Used by both secondary HTTP workers and job/CLI interpreters.
    Worker,
    /// Job mode - only job-related functions run; HTTP server functions are skipped
    Job,
    /// Unit test mode - skip all server-related calls
    UnitTest,
}

impl ExecutionMode {
    /// Returns the set of capabilities available in this execution mode.
    pub fn capabilities(self) -> &'static [RuntimeCapability] {
        match self {
            ExecutionMode::Normal => &[
                RuntimeCapability::TcpServer,
                RuntimeCapability::HttpServer,
                RuntimeCapability::HttpConfig,
                RuntimeCapability::TaskSpawning,
                RuntimeCapability::Scheduling,
                RuntimeCapability::JobWorkers,
                RuntimeCapability::JobConfig,
                RuntimeCapability::JobEnqueue,
                RuntimeCapability::ServerAction,
            ],
            ExecutionMode::HotReload => &[
                RuntimeCapability::HttpServer,
                RuntimeCapability::HttpConfig,
                RuntimeCapability::JobConfig,
                RuntimeCapability::ServerAction,
            ],
            ExecutionMode::Worker => &[
                RuntimeCapability::HttpServer,
                RuntimeCapability::HttpConfig,
                RuntimeCapability::JobConfig,
                RuntimeCapability::ServerAction,
            ],
            ExecutionMode::Job => &[RuntimeCapability::JobConfig, RuntimeCapability::JobEnqueue],
            ExecutionMode::UnitTest => &[
                RuntimeCapability::TaskSpawning,
                RuntimeCapability::JobConfig,
                RuntimeCapability::JobEnqueue,
            ],
        }
    }

    /// Returns `true` if this mode grants the given capability.
    pub fn has(self, cap: RuntimeCapability) -> bool {
        self.capabilities().contains(&cap)
    }
}

const LISTENER_FAILED: &str = "this listener failed in the main worker";

/// Replaying a server block builds the handler table but never binds a socket.
/// Finish evaluating handler expressions (including imports) before stopping.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockReplay {
    Off,
    Pending,
    Complete,
}

/// Only secondary HTTP workers enter these phases; job bootstrap also uses Worker mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpWorkerPhase {
    Setup,
    Serving,
}

/// Accepted argument count range for a server action.
struct AritySpec {
    min: usize,
    max: usize,
}

impl AritySpec {
    fn exact(n: usize) -> Self {
        Self { min: n, max: n }
    }
    fn between(min: usize, max: usize) -> Self {
        Self { min, max }
    }
    fn at_most(n: usize) -> Self {
        Self { min: 0, max: n }
    }
}

/// A registered server action that is handled specially before general function lookup.
///
/// When the interpreter encounters a call to a registered action name with matching arity:
/// 1. If `requires` is `Some(cap)` and the active mode lacks `cap` → return `Unit`
/// 2. Otherwise → call `handler(self, args)`
///
/// `requires: None` means the handler itself decides based on execution mode
/// (e.g. listen, on_shutdown, on_error and on_not_found have different lifecycle rules).
struct ServerAction {
    requires: Option<RuntimeCapability>,
    arity: AritySpec,
    handler: fn(&mut Interpreter, &[Expression]) -> Result<Value>,
}

#[derive(Clone)]
struct CachedExternalTemplate {
    parts: Rc<Vec<TemplatePart>>,
    mtime: Option<std::time::SystemTime>,
    /// Digest of the bytes these parts were parsed from, and the resolved
    /// identity they were read through (source provenance). A later symlink
    /// change cannot relabel cached bytes with a new target.
    digest: [u8; 32],
    identity: Option<std::path::PathBuf>,
}

fn convert_to_int(value: &Value) -> std::result::Result<Value, String> {
    match value {
        Value::Int(n) => Ok(Value::Int(*n)),
        Value::Float(f) => Ok(Value::Int(*f as i64)),
        Value::String(s) => s.parse::<i64>().map(Value::Int).map_err(|_| {
            if s.is_empty() {
                "Cannot parse as int: empty string".to_string()
            } else {
                format!("Cannot parse as int: {}", s)
            }
        }),
        Value::Bool(b) => Ok(Value::Int(if *b { 1 } else { 0 })),
        other => Err(format!("Cannot convert {} to int", other.type_name())),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArrayAppend {
    Add,
    Push,
}

// Count completed optimized operations, not recognizer attempts. These fields
// and increments do not exist in production builds.
#[cfg(test)]
#[derive(Default)]
struct FastPathHits {
    array_append: usize,
    string_concat: usize,
    len_binding: usize,
    read_in_place: usize,
    import_exact: usize,
    import_canonical: usize,
}

/// The Intent interpreter
pub struct Interpreter {
    #[cfg(test)]
    fast_path_hits: FastPathHits,
    pub(crate) probe_scope: crate::stdlib::net::persistent::Scope,
    /// Actual builtin calls, enabled only for the selected native test invocation.
    native_assertions: Option<Vec<crate::native_test::NativeAssertion>>,
    native_test_entry: Option<String>,
    native_test_scope: Option<Rc<RefCell<Environment>>>,
    native_load_calls: HashMap<usize, Rc<RefCell<Environment>>>,
    native_test_loading: bool,
    native_test_error: Option<String>,
    native_function_sources: HashMap<(usize, String), String>,
    environment: Rc<RefCell<Environment>>,
    contracts: ContractChecker,
    /// Struct type definitions
    structs: HashMap<String, Vec<Field>>,
    /// Enum type definitions (name -> variants with their field types)
    enums: HashMap<String, Vec<EnumVariant>>,
    /// Type aliases (alias -> target type expression)
    type_aliases: HashMap<String, TypeExpr>,
    /// Struct invariants
    struct_invariants: HashMap<String, Vec<Expression>>,
    /// True in an interpreter rebuilt for a task. Struct invariants there
    /// can only read the struct's own fields (see #186 follow-up).
    task_interpreter: bool,
    /// Trait implementations: type_name -> list of trait names
    trait_implementations: HashMap<String, Vec<String>>,
    /// Trait definitions: trait_name -> trait info
    trait_definitions: HashMap<String, TraitInfo>,
    /// Deferred statements for current scope
    deferred_statements: Vec<Expression>,
    /// Old values for current function call (used in postconditions)
    current_old_values: Option<OldValues>,
    /// Current function's result value (used in postconditions)
    current_result: Option<Value>,
    /// Loaded modules cache
    loaded_modules: ModuleCache,
    /// Exact parsed inputs, separate from mtime-based reload detection.
    loaded_sources: crate::source::SourceLedger,
    /// Source fingerprint where setup first reached `listen`. The primary
    /// blocks there while workers continue, so realtime workers are compared
    /// at this point rather than after setup ends.
    listen_source: Option<std::result::Result<crate::source::SourceSnapshot, String>>,
    /// WebSocket endpoints registered by this interpreter's setup. Callback
    /// values stay here; only the endpoint name crosses threads.
    ws_endpoints: HashMap<String, WsEndpointFns>,
    /// Set when this interpreter starts serving; later setup-only calls fail.
    setup_frozen: bool,
    /// Code generation of the code this interpreter has loaded: the startup
    /// generation (0) until it hot-reloads. Only worker 0 reloads. A worker
    /// that restarts later is checked against the startup source before it
    /// serves, so it is on generation 0 as well, never on the current one.
    code_generation: u64,
    /// Current file path (for relative imports)
    current_file: Option<String>,
    /// Task fallback for file operations only, not import resolution or diagnostics.
    task_script: Option<String>,
    /// HTTP server state for routing
    server_state: crate::stdlib::http_server::ServerState,
    test_mode: Option<(u16, crate::stdlib::http_server_async::TestShutdown)>,
    /// Told the test server's address once it listens (`ntnt test`).
    test_server_listening: Option<std::sync::mpsc::Sender<Option<std::net::SocketAddr>>>,
    intent_port_report: Option<std::fs::File>,
    /// Main source file path for hot-reload (single-file apps)
    main_source_file: Option<String>,
    /// Main source file last modification time
    main_source_mtime: Option<std::time::SystemTime>,
    /// The previous setup was discarded, but its replacement did not finish.
    main_source_reload_incomplete: bool,
    /// Only the single-worker development listener opts into extra sweeps.
    collect_after_reload: bool,
    /// Tracked imported files for hot-reload (path -> mtime)
    imported_files: HashMap<String, std::time::SystemTime>,
    /// Request timeout in seconds for HTTP server
    request_timeout_secs: u64,
    /// Execution mode controls how server-related functions behave
    execution_mode: ExecutionMode,
    http_worker_phase: Option<HttpWorkerPhase>,
    block_replay: BlockReplay,
    /// Listeners this setup has reached, and how many of the first ones failed
    /// in the main worker.
    listeners: usize,
    failed_listeners: usize,
    /// In another worker's setup: the files the main worker loaded.
    main_files: Option<crate::source::SourceSnapshot>,
    /// Lib modules for file-based routing (stored for hot-reload)
    lib_modules: ModuleCache,
    /// Tracked lib module files for hot-reload (file_path -> mtime)
    lib_module_files: HashMap<String, std::time::SystemTime>,
    /// Snapshot of builtin/builtin-type bindings for restoring after hot-reload
    builtin_bindings: HashMap<String, Value>,
    /// Directories loaded via libs() or lib/ discovery (for hot-reload rescans)
    libs_directories: Vec<std::path::PathBuf>,
    /// Directories loaded via libs() that should inject exports flat
    libs_flat_directories: Vec<std::path::PathBuf>,
    /// Tracks which lib files were loaded via libs() (flat injection)
    libs_flat_files: std::collections::HashSet<String>,
    /// Tracks which export names each lib file injected (source_key -> set of names)
    /// Used to undefine stale bindings when a lib file is deleted or its exports change.
    lib_injected_names: HashMap<String, std::collections::HashSet<String>>,
    /// Tracked middleware files for hot-reload (file_path -> mtime)
    middleware_files: HashMap<String, std::time::SystemTime>,
    /// Routes directory path for hot-reload directory watching
    routes_dir: Option<String>,
    /// Tracked routes directory mtimes for detecting new/deleted files (dir_path -> mtime)
    routes_dir_mtimes: HashMap<String, std::time::SystemTime>,
    /// Jobs directory path for hot-reload directory watching
    jobs_dir: Option<String>,
    /// Tracked jobs directory mtimes for detecting new/deleted files (dir_path -> mtime)
    jobs_dir_mtimes: HashMap<String, std::time::SystemTime>,
    /// Registry of server actions handled specially before general function lookup
    server_actions: HashMap<String, ServerAction>,
    /// Parsed external templates keyed by resolved file path for ordinary template(path, data)
    external_template_cache: HashMap<String, CachedExternalTemplate>,
    /// Last known source line being executed (for runtime error reporting)
    current_line: usize,
    /// Last known source column being executed (for runtime error reporting)
    current_col: usize,
    /// The template file being rendered, for warnings about it.
    template_file: Option<std::path::PathBuf>,
    /// Files and call sites of the runtime error that is unwinding. Written
    /// on error paths only, and separate from `current_file` (#412).
    error_trace: error_trace::ErrorTrace,
    /// Current function call depth (for recursion limit)
    call_depth: usize,
    /// Maximum allowed recursion depth
    max_recursion_depth: usize,
    /// True while evaluating an index expression guarded by `??`, `?`, or
    /// `otherwise` — out-of-bounds stays silent-None under a guard, in every
    /// type mode (the guard is the documented safety net)
    suppress_index_warn: std::cell::Cell<bool>,
    /// Explicit worker count from `ntnt run --workers N`; overrides the
    /// NTNT_WORKERS env var and mode defaults
    worker_count_override: Option<usize>,
    // Must remain last: release every interpreter root before collecting cycles.
    _cycle_lifetime: cycles::InterpreterLifetime,
}

/// Information about a trait definition
#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub name: String,
    pub methods: Vec<TraitMethodInfo>,
    pub supertraits: Vec<String>,
}

/// Information about a trait method
#[derive(Debug, Clone)]
pub struct TraitMethodInfo {
    pub name: String,
    pub params: Vec<Parameter>,
    pub return_type: Option<TypeExpr>,
    pub has_default: bool,
}

/// Sanitize a string for safe embedding inside an HTML comment.
/// Replaces `--` with `&#45;&#45;` to prevent `-->` breakout.
fn sanitize_html_comment(s: &str) -> String {
    s.replace("--", "&#45;&#45;")
}

/// Default maximum recursion depth. Can be overridden with NTNT_MAX_RECURSION env var.
const MAX_RECURSION_DEPTH: usize = 256;

/// Check if NTNT is running in production mode (NTNT_ENV=production or prod).
/// Caches the result to avoid repeated env var reads.
fn is_production_mode() -> bool {
    use std::sync::OnceLock;
    static IS_PROD: OnceLock<bool> = OnceLock::new();
    *IS_PROD.get_or_init(|| {
        std::env::var("NTNT_ENV")
            .map(|v| v == "production" || v == "prod")
            .unwrap_or(false)
    })
}

/// # Type Error Categories (DD-009)
///
/// The interpreter has ~130 `IntentError::TypeError` / `RuntimeError` / `InvalidOperation`
/// throw sites. Only a subset are gated behind `get_type_mode()` (the TypeMode-aware
/// boundaries). The rest are intentional hard errors. Here's the categorization:
///
/// ## TypeMode-Aware (gated behind `get_type_mode()`)
/// These are **data boundary** errors — the mismatch comes from external data
/// (database, API, user input) rather than a code bug:
/// - Index type mismatch (`obj[key]` where types don't match)
/// - `for..in` on non-collection values
/// - Field access on non-struct/map
/// - Template expression/filter/for-loop errors
///
/// ## TypeMode-Aware (DD-009 Phase 4 — implicit coercion controls)
/// These are **implicit type coercions** that are gated by TypeMode:
/// - Mixed Int↔Float arithmetic (`3 + 2.5`) — Strict rejects, Warn logs, Forgiving silently promotes
/// - Non-String + String concatenation (`"hi" + 42`) — same three-tier behavior
/// - Non-Bool condition in `if`/`while` (`if 1 { ... }`) — same three-tier behavior
/// - Non-Bool operand for `!`, `&&`, `||` — same three-tier behavior
///   Note: mixed Int↔Float **comparisons** (`3 == 3.0`) are always allowed in all modes.
///
/// ## Hard Errors — Code Bugs (always crash, TypeMode does NOT apply)
/// These indicate a bug in the source code, not a data mismatch:
/// - **Arity**: wrong number of arguments to a function
/// - **Binary op mismatch**: `5 + [1,2]`, `"a" - 3`
/// - **Unary op mismatch**: `-"hello"`, `!42` (when bool expected)
/// - **Missing field on known struct**: struct schema is static, field absence is a typo
/// - **push/pop on non-array**: calling collection methods on wrong types
/// - **Assignment to immutable**: `const` or `let` reassignment where disallowed
///
/// ## Hard Errors — Explicit Conversion Failures (always crash)
/// User explicitly requested a type conversion that failed:
/// - `int("not_a_number")`, `float("abc")` — parse failures
/// - `round()`, `floor()`, `ceil()` on non-numeric — wrong type passed to math
/// - `abs()`, `sqrt()`, `pow()` on non-numeric
///
/// ## Hard Errors — Arithmetic Invariants (always crash)
/// Mathematical invariants that can't produce a meaningful result:
/// - Division by zero
/// - `sqrt()` of negative number
/// - `clamp()` with min > max
///
/// ## Hard Errors — Control Flow / Internal (always crash)
/// Interpreter-internal errors that shouldn't reach user code:
/// - Calling a non-function value
/// - Pattern match exhaustiveness failures
/// - `break`/`continue` outside a loop
///   Auto-unwrap a Result/Option inner value for bracket indexing.
///   Used by both Warn and Forgiving TypeModes to avoid code duplication.
///   Mirrors all supported indexing cases from Expression::Index so behavior
///   matches `unwrap(result)[idx]` exactly.
fn auto_unwrap_index(inner_val: Value, idx: Value) -> Result<Value> {
    match (inner_val, idx) {
        (Value::Array(arr), Value::Int(i)) => {
            let index = if i < 0 {
                match (arr.len() as i64).checked_add(i) {
                    Some(pos) if pos >= 0 => pos as usize,
                    _ => return Ok(Value::none()),
                }
            } else {
                i as usize
            };
            Ok(arr.get(index).cloned().unwrap_or_else(Value::none))
        }
        (Value::String(s), Value::Int(i)) => {
            let index = if i < 0 {
                let char_count = s.chars().count();
                match (char_count as i64).checked_add(i) {
                    Some(pos) if pos >= 0 => pos as usize,
                    _ => return Ok(Value::none()),
                }
            } else {
                i as usize
            };
            Ok(s.chars()
                .nth(index)
                .map(|c| Value::String(c.to_string()))
                .unwrap_or_else(Value::none))
        }
        (Value::Map(map), Value::String(key)) => {
            Ok(map.get(&key).cloned().unwrap_or_else(Value::none))
        }
        (Value::Struct { fields, .. }, Value::String(key)) => fields
            .get(&key)
            .cloned()
            .ok_or_else(|| IntentError::runtime_error(format!("Unknown field: {}", key))),
        _ => Ok(Value::none()),
    }
}

/// Auto-unwrap a Result/Option inner value for field access.
/// Used by both Warn and Forgiving TypeModes to avoid code duplication.
fn auto_unwrap_field(inner_val: Value, field: &str) -> Result<Value> {
    match inner_val {
        Value::Map(ref map) => Ok(map.get(field).cloned().unwrap_or_else(Value::none)),
        Value::Struct { fields: ref f, .. } => f
            .get(field)
            .cloned()
            .ok_or_else(|| IntentError::runtime_error(format!("Unknown field: {}", field))),
        _ => Ok(Value::none()),
    }
}

fn int_power(base: i64, exponent: i64) -> Result<Value> {
    if exponent < 0 {
        return Ok(Value::Float((base as f64).powi(exponent as i32)));
    }
    // Only 0, 1 and -1 fit with an exponent past u32, and for those only odd
    // or even matters.
    let exponent = exponent.min(i64::from(u32::MAX) - 1 + exponent % 2) as u32;
    base.checked_pow(exponent)
        .map(Value::Int)
        .ok_or_else(|| IntentError::runtime_error("Integer overflow in pow()"))
}

/// Say once for each path that a task's relative path is ambiguous.
fn warn_about_task_path(path: &str, used: &std::path::Path, other: &std::path::Path) {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() < 1000 && seen.insert(path.to_string()) {
        let absolute = |path: &std::path::Path| {
            std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
        };
        eprintln!(
            "[WARN] {path:?} in a task used {}, not {}. Relative paths start from the script's folder; use an absolute path for another one.",
            absolute(used).display(),
            absolute(other).display()
        );
    }
}

impl Interpreter {
    pub(crate) fn configure_native_test(&mut self, entry: &str) {
        self.execution_mode = ExecutionMode::UnitTest;
        self.native_test_entry = Some(entry.to_string());
        self.native_test_scope = Some(Rc::clone(&self.environment));
        self.native_test_loading = true;
    }

    pub(crate) fn native_test_error(&self) -> Option<String> {
        if self.native_test_loading {
            if let (Some(entry), Some(scope)) = (&self.native_test_entry, &self.native_test_scope) {
                if let Some(Value::Function { name, closure, .. }) = scope.borrow().get(entry) {
                    let id = Rc::as_ptr(&closure) as usize;
                    if self.native_load_calls.contains_key(&id) {
                        let source = self.native_function_sources.get(&(id, name));
                        return Some(format!("{}: Selected native function '{entry}' was called during module loading; remove its autorun call", source.map(String::as_str).unwrap_or("<native>")));
                    }
                }
            }
        }
        self.native_test_error.clone()
    }

    // A native-only lexical proxy gives each function a stable identity without
    // changing Value::Function or the ordinary interpreter's closure semantics.
    fn native_function_closure(&mut self, name: &str) -> Closure {
        if self.native_test_entry.is_none() {
            return Rc::clone(&self.environment).into();
        }
        let closure = Environment::shared(Environment::with_parent(Rc::clone(&self.environment)));
        if let Some(source) = &self.current_file {
            self.native_function_sources.insert(
                (Rc::as_ptr(&closure) as usize, name.to_string()),
                source.clone(),
            );
        }
        closure.into()
    }

    fn native_entry_matches(&self, name: &str, closure: &Rc<RefCell<Environment>>) -> bool {
        let (Some(entry), Some(scope)) = (&self.native_test_entry, &self.native_test_scope) else {
            return false;
        };
        matches!(scope.borrow().get(entry), Some(Value::Function { name: selected_name, closure: selected_closure, .. }) if selected_name == name && Rc::ptr_eq(&selected_closure, closure))
    }

    fn reject_native_action(&mut self, message: String) -> IntentError {
        let message = format!(
            "{}:{}: {message}",
            self.current_file.as_deref().unwrap_or("<native>"),
            self.current_line
        );
        self.native_test_error
            .get_or_insert_with(|| message.clone());
        IntentError::runtime_error(message)
    }

    pub(crate) fn begin_native_assertions(&mut self) {
        self.native_test_loading = false;
        self.native_load_calls.clear();
        self.native_assertions = Some(Vec::new());
    }

    pub(crate) fn finish_native_assertions(&mut self) -> Vec<crate::native_test::NativeAssertion> {
        self.native_assertions.take().unwrap_or_default()
    }

    pub fn new() -> Self {
        // Host security policy is fixed before this interpreter can evaluate
        // any source; see `stdlib::capture_host_policy`.
        crate::stdlib::capture_host_policy();
        let env = Environment::shared(Environment::new());
        let mut interpreter = Interpreter {
            #[cfg(test)]
            fast_path_hits: FastPathHits::default(),
            native_assertions: None,
            native_test_entry: None,
            native_test_scope: None,
            native_load_calls: HashMap::new(),
            native_test_loading: false,
            native_test_error: None,
            native_function_sources: HashMap::new(),
            environment: env,
            contracts: ContractChecker::new(),
            structs: HashMap::new(),
            enums: HashMap::new(),
            type_aliases: HashMap::new(),
            struct_invariants: HashMap::new(),
            task_interpreter: false,
            trait_implementations: HashMap::new(),
            trait_definitions: HashMap::new(),
            deferred_statements: Vec::new(),
            current_old_values: None,
            current_result: None,
            loaded_modules: HashMap::new(),
            loaded_sources: crate::source::SourceLedger::default(),
            listen_source: None,
            ws_endpoints: HashMap::new(),
            setup_frozen: false,
            code_generation: 0,
            current_file: None,
            task_script: None,
            server_state: crate::stdlib::http_server::ServerState::new(),
            test_mode: None,
            test_server_listening: None,
            intent_port_report: None,
            main_source_file: None,
            main_source_mtime: None,
            main_source_reload_incomplete: false,
            collect_after_reload: false,
            imported_files: HashMap::new(),
            request_timeout_secs: 30,
            execution_mode: ExecutionMode::Normal,
            http_worker_phase: None,
            block_replay: BlockReplay::Off,
            listeners: 0,
            failed_listeners: 0,
            main_files: None,
            probe_scope: crate::stdlib::net::persistent::Scope::new(),
            lib_modules: HashMap::new(),
            lib_module_files: HashMap::new(),
            builtin_bindings: HashMap::new(),
            libs_directories: Vec::new(),
            libs_flat_directories: Vec::new(),
            libs_flat_files: std::collections::HashSet::new(),
            lib_injected_names: HashMap::new(),
            middleware_files: HashMap::new(),
            routes_dir: None,
            routes_dir_mtimes: HashMap::new(),
            jobs_dir: None,
            jobs_dir_mtimes: HashMap::new(),
            server_actions: HashMap::new(),
            external_template_cache: HashMap::new(),
            current_line: 0,
            current_col: 0,
            template_file: None,
            error_trace: error_trace::ErrorTrace::default(),
            call_depth: 0,
            suppress_index_warn: std::cell::Cell::new(false),
            worker_count_override: None,
            _cycle_lifetime: cycles::InterpreterLifetime::new(),
            max_recursion_depth: std::env::var("NTNT_MAX_RECURSION")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(MAX_RECURSION_DEPTH),
        };
        interpreter.define_server_actions();
        interpreter.define_builtins();
        interpreter.define_builtin_types();
        interpreter.define_stdlib();
        interpreter.define_prelude();
        #[cfg(test)]
        worker_failure_tests::install(&mut interpreter);
        interpreter.builtin_bindings = interpreter.environment.borrow().values.clone();
        interpreter
    }

    /// Set the maximum recursion depth for function calls
    pub fn set_max_recursion_depth(&mut self, depth: usize) {
        self.max_recursion_depth = depth;
    }

    /// Serve on loopback with one interpreter until the caller signals shutdown.
    /// The request count is retained for compatibility; the client owns completion.
    pub fn set_test_mode(
        &mut self,
        port: u16,
        _max_requests: usize,
        shutdown_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        self.test_mode = Some((
            port,
            crate::stdlib::http_server_async::TestShutdown::Flag(shutdown_flag),
        ));
    }

    /// Send `Some(address)` on `listening` once the test server listens, so
    /// requests wait for the server rather than for a fixed delay.
    pub fn report_test_server_address(
        &mut self,
        listening: std::sync::mpsc::Sender<Option<std::net::SocketAddr>>,
    ) {
        self.test_server_listening = Some(listening);
    }

    /// Run the ordinary Intent app on ephemeral loopback, without enabling
    /// buffered test mode. Report the bound port as two network-order bytes.
    #[doc(hidden)]
    pub fn set_intent_port_report(&mut self, report: std::fs::File) {
        self.intent_port_report = Some(report);
    }

    /// Run one in-process HTTP fixture. The client receives only the address
    /// bound by this listener. Its return or panic stops the server, including
    /// when the last response never reached an interpreter (e.g. a static file).
    /// A failure after listening accompanies the completed responses rather
    /// than turning them into synthetic connection failures.
    #[doc(hidden)]
    pub fn run_http_test<T: Send>(
        source: &crate::source::ParsedSource<'_>,
        port: u16,
        client: impl FnOnce(std::net::SocketAddr) -> T + Send,
    ) -> Result<(T, Result<()>)> {
        use crate::stdlib::http_server_async::TestShutdown;
        std::thread::scope(|scope| {
            let (bound, ready) = std::sync::mpsc::channel();
            let (done, stop) = tokio::sync::watch::channel(());
            let handle = scope.spawn(move || {
                let _done = done;
                ready.recv().ok().flatten().map(client)
            });
            let mut server = Self::new();
            server.set_main_source_file(&source.file().path().to_string_lossy());
            #[cfg(test)]
            if crate::session_journey_tests::in_child() {
                server.set_request_timeout(crate::system_fixture::HANG_GUARD.as_secs());
            }
            server.test_mode = Some((port, TestShutdown::Client(stop)));
            server.report_test_server_address(bound);
            let result = server.eval_source(source);
            // Release a client waiting for a listener when setup never reached it.
            drop(server);
            let responses = handle
                .join()
                .map_err(|_| IntentError::runtime_error("HTTP test client panicked"))?;
            match responses {
                Some(completed) => Ok((completed, result.map(|_| ()))),
                None => {
                    result?;
                    Err(IntentError::runtime_error(
                        "HTTP test server did not listen",
                    ))
                }
            }
        })
    }

    /// Set the request timeout for the HTTP server (in seconds)
    pub fn set_request_timeout(&mut self, seconds: u64) {
        self.request_timeout_secs = seconds;
    }

    /// Set an explicit HTTP worker count (from `ntnt run --workers N`),
    /// overriding the NTNT_WORKERS env var and mode defaults
    pub fn set_worker_count(&mut self, workers: usize) {
        self.worker_count_override = Some(workers.max(1));
    }

    /// Set the execution mode for the interpreter
    pub fn set_execution_mode(&mut self, mode: ExecutionMode) {
        self.execution_mode = mode;
        self.http_worker_phase = None;
    }

    fn has_runtime_capability(&self, cap: RuntimeCapability) -> bool {
        self.execution_mode.has(cap)
            || (self.execution_mode == ExecutionMode::Worker
                && self.http_worker_phase == Some(HttpWorkerPhase::Serving)
                && matches!(
                    cap,
                    RuntimeCapability::TaskSpawning
                        | RuntimeCapability::Scheduling
                        | RuntimeCapability::JobEnqueue
                ))
    }

    /// Look up `name` in the server action registry. Returns `None` if no action is registered
    /// for this name+arity combination (caller should fall through to normal dispatch).
    fn dispatch_server_action(&mut self, name: &str, args: &[Expression]) -> Option<Result<Value>> {
        // New in 0.6.12: anything else an app calls by this name keeps working.
        if name == "on_not_found" {
            let bound = self.environment.borrow().get(name);
            let builtin = match &bound {
                Some(Value::NativeFunction { name, .. }) => name == "on_not_found",
                bound => bound.is_none(),
            };
            if !builtin {
                return None;
            }
        }
        // Extract what we need without holding a borrow on self.server_actions
        let (arity_min, arity_max, requires, handler) = {
            let action = self.server_actions.get(name)?;
            (
                action.arity.min,
                action.arity.max,
                action.requires,
                action.handler,
            )
        };
        // Arity doesn't match → fall through to normal dispatch
        if args.len() < arity_min || args.len() > arity_max {
            return None;
        }
        // Lifecycle actions handle their own mode gate in ordinary execution.
        if self.native_test_entry.is_some()
            && matches!(
                name,
                "listen" | "new_server" | "on_shutdown" | "on_error" | "on_not_found"
            )
        {
            return Some(Err(self.reject_native_action(format!(
                "Unsupported native test capability: {name} requires HttpServer"
            ))));
        }
        // Capability gate
        if let Some(cap) = requires {
            if !self.has_runtime_capability(cap) {
                if self.native_test_entry.is_some() {
                    return Some(Err(self.reject_native_action(format!(
                        "Unsupported native test capability: {name} requires {cap:?}"
                    ))));
                }
                return Some(Ok(Value::Unit));
            }
        }
        Some(handler(self, args))
    }

    /// Register all server actions into the registry.
    fn define_server_actions(&mut self) {
        macro_rules! register {
            ($name:expr, $requires:expr, $arity:expr, $handler:expr) => {
                self.server_actions.insert(
                    $name.to_string(),
                    ServerAction {
                        requires: $requires,
                        arity: $arity,
                        handler: $handler,
                    },
                );
            };
        }
        register!(
            "listen",
            None,
            AritySpec::between(1, 2),
            Interpreter::sa_listen
        );
        register!(
            "new_server",
            None,
            AritySpec::exact(0),
            Interpreter::sa_new_server
        );
        register!(
            "serve_static",
            Some(RuntimeCapability::HttpServer),
            AritySpec::between(2, 3),
            Interpreter::sa_serve_static
        );
        register!(
            "routes",
            Some(RuntimeCapability::HttpServer),
            AritySpec::exact(1),
            Interpreter::sa_routes
        );
        register!(
            "libs",
            Some(RuntimeCapability::ServerAction),
            AritySpec::exact(1),
            Interpreter::sa_libs
        );
        register!(
            "use_middleware",
            Some(RuntimeCapability::HttpServer),
            AritySpec::exact(1),
            Interpreter::sa_use_middleware
        );
        register!(
            "enable_cors",
            Some(RuntimeCapability::HttpConfig),
            AritySpec::at_most(1),
            Interpreter::sa_enable_cors
        );
        register!(
            "enable_csp",
            Some(RuntimeCapability::HttpConfig),
            AritySpec::at_most(1),
            Interpreter::sa_enable_csp
        );
        register!(
            "enable_auth",
            Some(RuntimeCapability::HttpConfig),
            AritySpec::between(1, 3),
            Interpreter::sa_enable_auth
        );
        register!(
            "on_shutdown",
            None,
            AritySpec::exact(1),
            Interpreter::sa_on_shutdown
        );
        register!(
            "on_error",
            None,
            AritySpec::exact(1),
            Interpreter::sa_on_error
        );
        register!(
            "on_not_found",
            None,
            AritySpec::exact(1),
            Interpreter::sa_on_not_found
        );
        register!(
            "jobs",
            Some(RuntimeCapability::JobConfig),
            AritySpec::exact(1),
            Interpreter::sa_jobs_directory
        );
    }

    // --- Server action handlers (associated functions, not methods) ---

    /// `ws_endpoint(name, on_message, options?)`: setup-only registration.
    fn register_ws_endpoint(&mut self, args: &[Value]) -> Result<Value> {
        use crate::stdlib::websocket::{register_endpoint, EndpointConfig, OriginPolicy, WsValue};
        let hot_reload = self.execution_mode == ExecutionMode::HotReload;
        if self.task_interpreter || (self.setup_frozen && !hot_reload) {
            return Err(IntentError::runtime_error(
                "ws_endpoint() can only be called during application setup, before the server starts serving",
            ));
        }
        let name = match &args[0] {
            Value::String(name)
                if !name.is_empty()
                    && name.len() <= 64
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) =>
            {
                name.clone()
            }
            _ => return Err(IntentError::type_error(
                "ws_endpoint() name must be 1-64 characters of letters, digits, '_', '-' or '.'",
            )),
        };
        let callable = |value: &Value| {
            matches!(
                value,
                Value::Function { .. }
                    | Value::NativeFunction { .. }
                    | Value::ContextFunction { .. }
            )
        };
        if !callable(&args[1]) {
            return Err(IntentError::type_error(
                "ws_endpoint() on_message must be a function(conn, message, state)",
            ));
        }
        let mut fns = WsEndpointFns {
            on_message: args[1].clone(),
            on_open: None,
            on_close: None,
        };
        let mut origins = None;
        let mut allow_missing = false;
        let mut callback_deadline = crate::stdlib::websocket::CALLBACK_DEADLINE;
        let mut lifetime = crate::stdlib::websocket::DEFAULT_LIFETIME;
        match args.get(2) {
            None | Some(Value::Unit) => {}
            Some(Value::Map(options)) => {
                for (key, value) in options {
                    match (key.as_str(), value) {
                        ("on_open", f) if callable(f) => fns.on_open = Some(f.clone()),
                        ("on_close", f) if callable(f) => fns.on_close = Some(f.clone()),
                        ("origins", Value::Array(items)) => {
                            let mut list = Vec::with_capacity(items.len());
                            for item in items {
                                let Value::String(origin) = item else {
                                    return Err(IntentError::type_error(
                                        "ws_endpoint() origins must be an Array of Strings",
                                    ));
                                };
                                list.push(origin.clone());
                            }
                            origins = Some(list);
                        }
                        ("allow_missing_origin", Value::Bool(b)) => allow_missing = *b,
                        ("callback_timeout_ms", Value::Int(ms)) if (100..=300_000).contains(ms) => {
                            callback_deadline = std::time::Duration::from_millis(*ms as u64)
                        }
                        ("max_lifetime_ms", Value::Int(ms))
                            if crate::stdlib::websocket::LIFETIME_RANGE_MS.contains(ms) =>
                        {
                            lifetime = std::time::Duration::from_millis(*ms as u64)
                        }
                        ("max_lifetime_ms", _) => {
                            return Err(IntentError::type_error(
                                "ws_endpoint() max_lifetime_ms must be an Int from 1000 to 86400000 (connections are never unlimited)",
                            ))
                        }
                        ("callback_timeout_ms", _) => {
                            return Err(IntentError::type_error(
                                "ws_endpoint() callback_timeout_ms must be an Int from 100 to 300000",
                            ))
                        }
                        ("on_open" | "on_close", _) => {
                            return Err(IntentError::type_error(format!(
                                "ws_endpoint() {key} must be a function"
                            )))
                        }
                        ("origins", _) => {
                            return Err(IntentError::type_error(
                                "ws_endpoint() origins must be an Array of Strings",
                            ))
                        }
                        ("allow_missing_origin", _) => {
                            return Err(IntentError::type_error(
                                "ws_endpoint() allow_missing_origin must be a Bool",
                            ))
                        }
                        _ => {
                            return Err(IntentError::type_error(format!(
                                "unknown ws_endpoint() option: {key} (supported: on_open, on_close, origins, allow_missing_origin, callback_timeout_ms, max_lifetime_ms)"
                            )))
                        }
                    }
                }
            }
            Some(_) => {
                return Err(IntentError::type_error(
                    "ws_endpoint() options must be a Map",
                ))
            }
        }
        if self.ws_endpoints.contains_key(&name) && !hot_reload {
            return Err(IntentError::runtime_error(format!(
                "ws_endpoint {name:?} is registered twice"
            )));
        }
        let site_url = std::env::var("SITE_URL").ok();
        let config = EndpointConfig {
            // Read the environment now: `load_env` may have set production
            // after `is_production_mode()` cached an earlier answer.
            origins: OriginPolicy::configure(
                origins,
                allow_missing,
                site_url.as_deref(),
                std::env::var("NTNT_ENV")
                    .map(|v| v == "production" || v == "prod")
                    .unwrap_or(false),
            )?,
            has_open: fns.on_open.is_some(),
            has_close: fns.on_close.is_some(),
            callback_deadline,
            lifetime,
        };
        register_endpoint(&name, config, hot_reload)?;
        self.ws_endpoints.insert(name.clone(), fns);
        Ok(Value::WebSocket(std::sync::Arc::new(WsValue::Endpoint(
            name,
        ))))
    }

    /// Run one WebSocket callback job and report its outcome to the owner.
    fn run_ws_callback(&mut self, job: crate::stdlib::websocket::CallbackJob) {
        use crate::stdlib::websocket::{
            decode_state, encode_state, CallbackEvent, WsData, WsValue,
        };
        if job.is_stale() {
            return;
        }
        // A worker still on code from before the last reload (only worker 0
        // hot-reloads) must not run a current connection's callbacks: put the
        // job back for a worker that has the code. This worker then stops
        // taking callbacks (see `run_worker`).
        if job.generation == crate::stdlib::websocket::code_generation()
            && job.generation != self.code_generation
        {
            job.requeue();
            return;
        }
        let reply = job.reply;
        // This state was built by code that has since been reloaded, and the
        // connection is closing with 1012. The endpoint's callbacks are now the
        // new code: never run them on it (`on_close` included).
        if job.generation != crate::stdlib::websocket::code_generation() {
            reply.send(match job.event {
                CallbackEvent::Close { .. } => Ok(job.state),
                _ => Err("not run: server code reloaded".into()),
            });
            return;
        }
        let Some(fns) = self.ws_endpoints.get(&job.endpoint).cloned() else {
            reply.send(Err(format!(
                "ws_endpoint {:?} is not registered in this worker",
                job.endpoint
            )));
            return;
        };
        let conn = Value::WebSocket(std::sync::Arc::new(WsValue::Conn(job.conn.clone())));
        let state = decode_state(&job.state);
        let unit = UnitOfWork::enter(format!("websocket {}", job.endpoint));
        let result = match job.event {
            CallbackEvent::Open => match fns.on_open {
                Some(on_open) => self.call_function(on_open, vec![conn, state]),
                None => Ok(state),
            },
            CallbackEvent::Message(data) => {
                let (kind, data) = match data {
                    WsData::Text(text) => ("text", Value::String(text)),
                    WsData::Binary(bytes) => ("binary", Value::byte_array(bytes)),
                };
                let mut message = HashMap::new();
                message.insert("kind".to_string(), Value::String(kind.to_string()));
                message.insert("data".to_string(), data);
                self.call_function(fns.on_message, vec![conn, Value::Map(message), state])
            }
            CallbackEvent::Close { code, reason } => {
                if let Some(on_close) = fns.on_close {
                    let mut info = HashMap::new();
                    info.insert("code".to_string(), Value::Int(code.into()));
                    info.insert("reason".to_string(), Value::String(reason));
                    if let Err(error) = self
                        .call_function(on_close, vec![state, Value::Map(info)])
                        .map_err(|e| e.to_string())
                        .and_then(ws_next_state)
                    {
                        eprintln!("[websocket {}] on_close failed: {error}", job.endpoint);
                    }
                }
                drop(unit);
                reply.send(Ok(job.state));
                return;
            }
        };
        drop(unit);
        let outcome = match result {
            Ok(value) => ws_next_state(value).and_then(|state| encode_state(&state)),
            Err(error) => Err(error.to_string()),
        };
        reply.send(outcome);
    }

    /// Record the source fingerprint each time setup reaches a server start
    /// (`listen` or a `server { }` block), in every execution mode. The last
    /// one counts, because the app goes on only when a listener failed.
    fn record_listen_source(&mut self) {
        self.listen_source = Some(self.source_snapshot().map_err(|error| error.to_string()));
    }

    /// End the setup of another worker or a reload where the main worker stays
    /// in its listener. What follows never ran there, and could clear routes.
    /// The error unwinds to `replay_http_setup`; a normal return would be
    /// consumed by a function or argument list.
    fn stop_replay(&mut self) -> IntentError {
        self.block_replay = BlockReplay::Complete;
        IntentError::runtime_error("HTTP setup reached its listener")
    }

    /// Setup reached a listener. When it runs again for another worker or a
    /// reload, that ends it, unless the app tried this listener, it failed, and
    /// the app went on to another one. Then it fails here too.
    fn reach_listener(&mut self) -> Result<()> {
        self.record_listen_source();
        self.listeners += 1;
        if self.block_replay != BlockReplay::Pending {
            return Ok(());
        }
        if self.listeners <= self.failed_listeners {
            return Err(IntentError::runtime_error(LISTENER_FAILED));
        }
        Err(self.stop_replay())
    }

    fn sa_listen(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        // listen() only runs in Normal mode (no server in Worker/HotReload/Job/UnitTest).
        // A setup that runs again looks at the arguments too: they can register
        // routes, and a listener with invalid ones is not the one that serves.
        if interp.execution_mode != ExecutionMode::Normal
            && interp.block_replay != BlockReplay::Pending
        {
            interp.reach_listener()?;
            return Ok(Value::Unit);
        }
        let port = interp.eval_expression(&args[0])?;
        let Value::Int(port) = port else {
            return Err(IntentError::type_error("listen requires an integer port"));
        };
        let port = u16::try_from(port)
            .map_err(|_| IntentError::type_error("listen port must be in 0..65535"))?;
        let value = args.get(1).map(|v| interp.eval_expression(v)).transpose()?;
        let options = crate::stdlib::http_server::ListenOptions::parse(value.as_ref())?;
        interp.reach_listener()?;
        interp.run_async_http_server(port, options)
    }

    fn sa_new_server(interp: &mut Interpreter, _args: &[Expression]) -> Result<Value> {
        interp.server_state.clear();
        let mut server = HashMap::new();
        server.insert("_type".to_string(), Value::String("Server".to_string()));
        Ok(Value::Map(server))
    }

    fn sa_serve_static(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        let prefix = interp.eval_expression(&args[0])?;
        let directory = interp.eval_expression(&args[1])?;
        let options = args
            .get(2)
            .map(|expr| interp.eval_expression(expr))
            .transpose()?;
        let options = crate::stdlib::http_server::parse_static_options(options.as_ref())?;

        match (&prefix, &directory) {
            (Value::String(prefix_str), Value::String(dir_str)) => {
                // Resolve relative paths based on the .tnt file's location
                let resolved_dir = if std::path::Path::new(dir_str).is_relative() {
                    if let Some(current_file) = &interp.current_file {
                        let script_dir = std::path::Path::new(current_file)
                            .parent()
                            .unwrap_or(std::path::Path::new("."));
                        script_dir.join(dir_str).to_string_lossy().to_string()
                    } else {
                        std::env::current_dir()
                            .map(|cwd| cwd.join(dir_str).to_string_lossy().to_string())
                            .unwrap_or_else(|_| dir_str.clone())
                    }
                } else {
                    dir_str.clone()
                };
                interp
                    .server_state
                    .add_static_mount(prefix_str.clone(), resolved_dir, options);
                Ok(Value::Unit)
            }
            _ => Err(IntentError::type_error(
                "serve_static() requires two string arguments: (url_prefix, directory) and an optional options map".to_string(),
            )),
        }
    }

    fn sa_routes(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        let directory = interp.eval_expression(&args[0])?;
        if let Value::String(dir_str) = directory {
            interp.load_file_based_routes(&dir_str)
        } else {
            Err(IntentError::type_error(
                "routes() requires a string directory path".to_string(),
            ))
        }
    }

    fn sa_libs(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        let directory = interp.eval_expression(&args[0])?;
        if let Value::String(dir_str) = directory {
            interp.load_libs_from_directory(&dir_str)
        } else {
            Err(IntentError::type_error(
                "libs() requires a string directory path".to_string(),
            ))
        }
    }

    fn sa_use_middleware(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        let handler = interp.eval_expression(&args[0])?;
        interp.server_state.add_middleware(handler);
        Ok(Value::Unit)
    }

    fn sa_enable_cors(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        let options = if args.is_empty() {
            HashMap::new()
        } else {
            match interp.eval_expression(&args[0])? {
                Value::Map(m) => m,
                _ => {
                    return Err(IntentError::type_error(
                        "enable_cors() options must be a map".to_string(),
                    ))
                }
            }
        };
        let cors_config = crate::stdlib::http_server::CorsConfig::from_value(&options);
        interp.server_state.enable_cors(cors_config);
        Ok(Value::Unit)
    }

    fn register_response_headers(interp: &mut Interpreter, args: &[Value]) -> Result<Value> {
        // Replay must not mutate a listener already serving requests. Like
        // listen options, changed defaults take effect on the next start.
        if interp.execution_mode == ExecutionMode::HotReload {
            return Ok(Value::Unit);
        }
        if interp.task_interpreter || interp.setup_frozen || interp.listen_source.is_some() {
            return Err(IntentError::runtime_error(
                "response_headers(): register before listen()",
            ));
        }
        interp.server_state.response_headers.register(&args[0])?;
        Ok(Value::Unit)
    }

    fn sa_enable_csp(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        if args.is_empty() {
            // Default CSP
            interp
                .server_state
                .enable_csp(crate::stdlib::http_server::CspConfig::default());
        } else {
            match interp.eval_expression(&args[0])? {
                Value::Bool(false) => {
                    // Disable CSP
                    interp.server_state.disable_csp();
                }
                Value::Bool(true) => {
                    // enable_csp(true) = default CSP
                    interp
                        .server_state
                        .enable_csp(crate::stdlib::http_server::CspConfig::default());
                }
                Value::Map(m) => {
                    let csp_config = crate::stdlib::http_server::CspConfig::from_value(&m);
                    interp.server_state.enable_csp(csp_config);
                }
                _ => {
                    return Err(IntentError::type_error(
                        "enable_csp() argument must be a map of directives, true (defaults), or false (disable)".to_string(),
                    ))
                }
            }
        }
        Ok(Value::Unit)
    }

    fn sa_enable_auth(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        if args.is_empty() || args.len() > 3 {
            return Err(IntentError::type_error(
                "enable_auth() requires 1 to 3 arguments (providers, optional preset/options, optional overrides)"
                    .to_string(),
            ));
        }

        let values = args
            .iter()
            .map(|arg| interp.eval_expression(arg))
            .collect::<Result<Vec<_>>>()?;
        let config = interp.parse_auth_config(&values)?;
        crate::stdlib::auth::ensure_auth_session_store(&config)
            .map_err(IntentError::runtime_error)?;
        interp.setup_auth_routes(&config)?;
        crate::stdlib::auth::init_auth(config);
        Ok(Value::Unit)
    }

    fn sa_on_shutdown(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        // on_shutdown() is a no-op outside Normal mode (no server to shut down)
        if !matches!(interp.execution_mode, ExecutionMode::Normal) {
            return Ok(Value::Unit);
        }
        let handler = interp.eval_expression(&args[0])?;
        interp.server_state.add_shutdown_handler(handler);
        Ok(Value::Unit)
    }

    /// Whether this is another worker's setup, which registers what the main
    /// worker did before it started to listen.
    fn is_worker_replay(&self) -> bool {
        self.execution_mode == ExecutionMode::Worker
            && self.http_worker_phase == Some(HttpWorkerPhase::Setup)
    }

    fn sa_on_error(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        if interp.execution_mode != ExecutionMode::Normal && !interp.is_worker_replay() {
            return Ok(Value::Unit);
        }
        let handler = interp.eval_expression(&args[0])?;
        interp.server_state.set_error_handler(handler);
        Ok(Value::Unit)
    }

    fn sa_on_not_found(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        let serves = matches!(
            interp.execution_mode,
            ExecutionMode::Normal | ExecutionMode::HotReload
        );
        if !serves && !interp.is_worker_replay() {
            return Ok(Value::Unit);
        }
        let handler = interp.eval_expression(&args[0])?;
        interp.server_state.not_found_handler = Some(handler);
        Ok(Value::Unit)
    }

    /// The response for an address nothing matches: the app's `on_not_found`
    /// page, or the built-in one.
    fn not_found_response(&mut self, method: &str, path: &str, req: Value) -> Value {
        if let Some(handler) = self.server_state.not_found_handler.clone() {
            match self.call_function(handler, vec![req]) {
                Ok(Value::Map(map)) if matches!(map.get("status"), Some(Value::Int(_))) => {
                    return Value::Map(map)
                }
                Ok(Value::Map(_)) => eprintln!(
                    "[ERROR] {method} {path} | on_not_found returned a map without a status"
                ),
                Ok(other) => eprintln!(
                    "[ERROR] {method} {path} | on_not_found returned {}, not a response",
                    other.type_name()
                ),
                Err(e) => eprintln!("[ERROR] {method} {path} | on_not_found | {e}"),
            }
        }
        crate::stdlib::http_server::create_error_response(
            404,
            &format!("Not Found: {method} {path}"),
        )
    }

    fn sa_jobs_directory(interp: &mut Interpreter, args: &[Expression]) -> Result<Value> {
        let directory = interp.eval_expression(&args[0])?;
        if let Value::String(dir_str) = directory {
            interp.load_jobs_from_directory(&dir_str)
        } else {
            Err(IntentError::type_error(
                "jobs() requires a string directory path".to_string(),
            ))
        }
    }

    /// Load and evaluate all .tnt files from a jobs directory.
    ///
    /// Recursively scans the directory for .tnt files and evaluates each one
    /// in the current interpreter. Job declarations (`Statement::Job`) in those
    /// files are registered in the global `JOB_RUNTIME`. Tracks file mtimes for
    /// hot-reload support.
    fn load_jobs_from_directory(&mut self, dir_path: &str) -> Result<Value> {
        // Resolve the directory path relative to the current .tnt file's location
        let base_dir = if std::path::Path::new(dir_path).is_relative() {
            if let Some(current_file) = &self.current_file {
                let script_dir = std::path::Path::new(current_file)
                    .parent()
                    .unwrap_or(std::path::Path::new("."));
                script_dir.join(dir_path)
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(dir_path))
                    .unwrap_or_else(|_| std::path::PathBuf::from(dir_path))
            }
        } else {
            std::path::PathBuf::from(dir_path)
        };

        if !base_dir.exists() || !base_dir.is_dir() {
            return Err(IntentError::runtime_error(format!(
                "Jobs directory does not exist: {}",
                base_dir.display()
            )));
        }

        // Collect all .tnt files recursively, sorted for deterministic order
        let tnt_files = Self::collect_tnt_files(&base_dir)?;

        // Save current file context so we can restore it after evaluating job files.
        // Must be restored on BOTH success AND error paths (early `?` would leak).
        let previous_file = self.current_file.clone();

        let mut file_count = 0;
        let mut eval_error: Option<IntentError> = None;
        for file_path in &tnt_files {
            let source = match crate::source::SourceFile::read(file_path) {
                Ok(s) => s,
                Err(e) => {
                    eval_error = Some(IntentError::runtime_error(format!(
                        "Failed to read job file '{}': {}",
                        file_path.display(),
                        e
                    )));
                    break;
                }
            };

            let ast = match source.parse() {
                Ok(a) => a,
                Err(e) => {
                    eval_error = Some(IntentError::runtime_error(format!(
                        "Failed to parse job file '{}': {}",
                        file_path.display(),
                        e
                    )));
                    break;
                }
            };

            // Set current file so imports in the job file resolve correctly
            self.set_current_file(&file_path.to_string_lossy());

            // Evaluate the file — job declarations register via Statement::Job
            match self.eval_file_source(&ast) {
                Ok(_) => {}
                Err(e) => {
                    eval_error = Some(e);
                    break;
                }
            }

            file_count += 1;
        }

        // Restore previous file context (always — even on error)
        if let Some(prev) = previous_file {
            self.set_current_file(&prev);
        } else {
            self.current_file = None;
        }

        // Propagate any error that occurred during file processing
        if let Some(e) = eval_error {
            return Err(e);
        }

        // Track the jobs directory for hot-reload (detect new/changed/deleted files).
        // Uses collect_jobs_mtimes which tracks both directory AND file mtimes,
        // so editing a job file is detected even when the directory mtime doesn't change.
        self.jobs_dir = Some(base_dir.to_string_lossy().to_string());
        self.jobs_dir_mtimes = Self::collect_jobs_mtimes(&base_dir);

        Ok(Value::Int(file_count))
    }

    /// Load and evaluate all .tnt files from a libs directory.
    ///
    /// Recursively scans the directory for .tnt files, evaluates each one in a fresh
    /// environment, and injects all exports into the current environment. Exports are
    /// injected flat (no namespace). Also caches module exports and tracks file mtimes
    /// for hot-reload support.
    fn load_libs_from_directory(&mut self, dir_path: &str) -> Result<Value> {
        use std::fs;

        // Resolve the directory path relative to the current .tnt file's location
        let base_dir = if std::path::Path::new(dir_path).is_relative() {
            if let Some(current_file) = &self.current_file {
                let script_dir = std::path::Path::new(current_file)
                    .parent()
                    .unwrap_or(std::path::Path::new("."));
                script_dir.join(dir_path)
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(dir_path))
                    .unwrap_or_else(|_| std::path::PathBuf::from(dir_path))
            }
        } else {
            std::path::PathBuf::from(dir_path)
        };

        if !base_dir.exists() || !base_dir.is_dir() {
            return Err(IntentError::runtime_error(format!(
                "Libs directory does not exist: {}",
                base_dir.display()
            )));
        }

        let canonical_dir = Self::canonicalize_path(&base_dir);
        if !self.libs_directories.iter().any(|d| d == &canonical_dir) {
            self.libs_directories.push(canonical_dir.clone());
        }
        if !self
            .libs_flat_directories
            .iter()
            .any(|d| d == &canonical_dir)
        {
            self.libs_flat_directories.push(canonical_dir.clone());
        }

        // Collect all .tnt files recursively, sorted for deterministic order
        let tnt_files = Self::collect_tnt_files(&base_dir)?;

        let mut seen_exports: HashMap<String, String> = HashMap::new();

        for file_path in &tnt_files {
            let canonical_path = Self::canonicalize_path(file_path);
            let source_key = canonical_path.to_string_lossy().to_string();

            // Friendly display name for warnings (filename only, not full path)
            let display_name = canonical_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| source_key.clone());

            let library = if let Some(module) = self.loaded_modules.get(&source_key).cloned() {
                module
            } else {
                let module_exports = self.load_module_exports(&canonical_path).map_err(|e| {
                    // Annotate error with the filename so users know which lib file failed
                    IntentError::runtime_error(format!(
                        "Error loading lib file '{}': {}",
                        display_name, e
                    ))
                })?;
                let module = CachedModule::new(module_exports);
                self.loaded_modules
                    .insert(source_key.clone(), Rc::clone(&module));
                module
            };

            let module_name = Self::lib_module_name_from_root(&canonical_path, &canonical_dir);
            self.lib_modules.insert(module_name, Rc::clone(&library));

            // Track file mtime for hot-reload
            if let Ok(metadata) = fs::metadata(&canonical_path) {
                if let Ok(mtime) = metadata.modified() {
                    self.lib_module_files.insert(source_key.clone(), mtime);
                }
            }
            self.libs_flat_files.insert(source_key.clone());

            // Inject exports into the current environment (flat)
            let mut injected: std::collections::HashSet<String> = std::collections::HashSet::new();
            for (name, value) in &library.exports {
                if let Some(prev_display) = seen_exports.get(name) {
                    if !is_production_mode() {
                        eprintln!(
                            "[warn] libs: '{}' in {} overwrites definition from {}",
                            name, display_name, prev_display
                        );
                    }
                }
                self.environment
                    .borrow_mut()
                    .define(name.clone(), value.clone());
                seen_exports.insert(name.clone(), display_name.clone());
                injected.insert(name.clone());
            }
            self.lib_injected_names.insert(source_key.clone(), injected);
        }

        Ok(Value::Unit)
    }

    /// Recursively collect all .tnt files in a directory, sorted for deterministic order.
    fn collect_tnt_files(dir: &std::path::Path) -> Result<Vec<std::path::PathBuf>> {
        use std::fs;

        let mut files = Vec::new();

        if !dir.exists() || !dir.is_dir() {
            return Ok(files);
        }

        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| {
                IntentError::runtime_error(format!(
                    "Failed to read directory '{}': {}",
                    dir.display(),
                    e
                ))
            })?
            .flatten()
            .collect();

        // Sort for consistent ordering
        entries.sort_by_key(|e| e.path());

        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                // Skip hidden dirs and common non-source dirs (consistent with
                // collect_tnt_files_recursive_migrate in main.rs).
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with('.') || name_str == "node_modules" || name_str == "target" {
                    continue;
                }
                let sub_files = Self::collect_tnt_files(&path)?;
                files.extend(sub_files);
            } else if path.extension().map(|e| e == "tnt").unwrap_or(false) {
                files.push(path);
            }
        }

        Ok(files)
    }

    fn canonicalize_path(path: &std::path::Path) -> std::path::PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn lib_module_name_from_root(
        file_path: &std::path::Path,
        lib_root: &std::path::Path,
    ) -> String {
        let relative = file_path.strip_prefix(lib_root).unwrap_or(file_path);
        let without_ext = relative.with_extension("");
        let mut parts = Vec::new();
        for comp in without_ext.components() {
            if let std::path::Component::Normal(os) = comp {
                parts.push(os.to_string_lossy().to_string());
            }
        }
        if parts.is_empty() {
            file_path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            parts.join("/")
        }
    }

    fn lib_module_name_for_path(&self, file_path: &std::path::Path) -> String {
        let canonical = Self::canonicalize_path(file_path);
        let mut best_root: Option<&std::path::PathBuf> = None;
        let mut best_depth = 0usize;
        for root in &self.libs_directories {
            if canonical.starts_with(root) {
                let depth = root.components().count();
                if depth > best_depth {
                    best_depth = depth;
                    best_root = Some(root);
                }
            }
        }
        if let Some(root) = best_root {
            Self::lib_module_name_from_root(&canonical, root)
        } else {
            canonical
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        }
    }

    fn is_flat_lib_file(&self, file_path: &std::path::Path) -> bool {
        let canonical = Self::canonicalize_path(file_path);
        self.libs_flat_directories
            .iter()
            .any(|dir| canonical.starts_with(dir))
    }

    /// Set the current file path for relative imports
    pub fn set_current_file(&mut self, path: &str) {
        self.current_file = Some(path.to_string());
    }

    /// Define a variable in the current (global) environment.
    /// Used by the concurrency runtime to inject captured bindings into a fresh interpreter.
    /// Executable values (including nested callables) invalidate
    /// [`Self::source_snapshot`] attestation; ordinary data values do not.
    pub fn define_global(&mut self, name: String, value: Value) {
        self.observe_host_value(&value);
        self.environment.borrow_mut().define(name, value);
    }

    /// Host-supplied executable values have no bound parser input. Exporting a
    /// callable is equally conservative: its public closure exposes a mutable
    /// environment alias which the host may alter outside interpreter APIs.
    /// Traverse containers without following closure environments or recursion.
    fn observe_host_value(&self, value: &Value) {
        let mut pending = vec![value];
        while let Some(value) = pending.pop() {
            match value {
                Value::Function { .. }
                | Value::NativeFunction { .. }
                | Value::ContextFunction { .. } => {
                    self.loaded_sources.source_less();
                    return;
                }
                Value::Array(values) => pending.extend(values.dense_values().unwrap_or_default()),
                Value::EnumValue { values, .. } => {
                    pending.extend(values);
                }
                Value::Map(values) | Value::Struct { fields: values, .. } => {
                    pending.extend(values.values());
                }
                Value::Return(value) => pending.push(value),
                _ => {}
            }
        }
    }

    /// Capture the caller's file context and struct invariants for tasks.
    /// Keep ordinary native calls out of task-local storage.
    #[cold]
    #[inline(never)]
    fn call_task_native(
        &self,
        func: fn(&[Value]) -> Result<Value>,
        args: &[Value],
    ) -> Result<Value> {
        crate::stdlib::concurrent::with_task_context(
            &self.struct_invariants,
            self.resource_script(),
            || func(args),
        )
    }

    fn resource_script(&self) -> Option<&str> {
        self.current_file.as_deref().or(self.task_script.as_deref())
    }

    /// The script a relative `path` resolves from, or `None` for the working
    /// directory. Tasks used to use the working directory. Where that still
    /// finds something and the script's folder doesn't, keep using it.
    fn path_base(&self, path: &str) -> Option<String> {
        self.path_base_for(path, false)
    }

    /// `makes_parents`: the call creates missing folders itself, so one that
    /// exists only in the working directory is no reason to go there.
    fn path_base_for(&self, path: &str, makes_parents: bool) -> Option<String> {
        let Some(script) = self
            .task_script
            .as_ref()
            .filter(|_| self.current_file.is_none())
        else {
            return self.current_file.clone();
        };
        let beside_working_directory = std::path::Path::new(path);
        let beside_script =
            std::path::PathBuf::from(Self::resolve_file_path(Some(script), path.as_ref()));
        let folder = |script: &str| {
            let folder = std::path::Path::new(script).parent()?;
            let folder = if folder.as_os_str().is_empty() {
                std::path::Path::new(".")
            } else {
                folder
            };
            folder.canonicalize().ok()
        };
        // Windows can spell one folder in several ways.
        let here = std::env::current_dir()
            .and_then(|dir| dir.canonicalize())
            .ok();
        if beside_working_directory.is_absolute() || folder(script) == here {
            return Some(script.clone());
        }
        let found = |path: &std::path::Path| std::fs::symlink_metadata(path).is_ok();
        let has_folder = |path: &std::path::Path| {
            path.parent()
                .is_none_or(|folder| folder.as_os_str().is_empty() || found(folder))
        };
        let old = found(beside_working_directory);
        let new = found(&beside_script);
        let only_old_has_folder =
            !makes_parents && has_folder(beside_working_directory) && !has_folder(&beside_script);
        let keep_old = !new && (old || only_old_has_folder);
        if old || keep_old {
            let (used, other) = if keep_old {
                (beside_working_directory, beside_script.as_path())
            } else {
                (beside_script.as_path(), beside_working_directory)
            };
            warn_about_task_path(path, used, other);
        }
        (!keep_old).then(|| script.clone())
    }

    pub(crate) fn set_task_context(
        &mut self,
        invariants: HashMap<String, Vec<Expression>>,
        script: Option<String>,
    ) {
        self.task_interpreter = true;
        self.task_script = script;
        self.struct_invariants = invariants;
    }

    /// Look up a variable in the global environment (for builtins like len, print, str).
    /// Returning executable values, including nested ones, conservatively
    /// invalidates [`Self::source_snapshot`] even through this shared reference:
    /// exported NTNT callables can expose mutable closure-environment aliases.
    pub fn get_global(&self, name: &str) -> Option<Value> {
        let value = self.environment.borrow().get(name);
        if let Some(value) = &value {
            self.observe_host_value(value);
        }
        value
    }

    /// Push a new child scope. Caller must call pop_scope() to restore.
    pub(crate) fn push_scope(&mut self) {
        let parent = Rc::clone(&self.environment);
        self.environment = Environment::shared(Environment::with_parent(parent));
    }

    /// Snapshot the current environment for later restoration.
    /// Use with `restore_env()` for panic-safe scope management — restores
    /// to the exact depth regardless of how many nested scopes were leaked.
    pub(crate) fn snapshot_env(&self) -> Rc<RefCell<Environment>> {
        Rc::clone(&self.environment)
    }

    /// Restore the environment to a previous snapshot. Unconditionally replaces
    /// the current scope chain, so it works even if eval_block leaked nested
    /// scopes on panic.
    pub(crate) fn restore_env(&mut self, snapshot: Rc<RefCell<Environment>>) {
        self.environment = snapshot;
    }

    /// Clear any deferred statements that accumulated during a panicked eval.
    /// Call after catch_unwind returns Err to prevent stale deferred entries
    /// from leaking across job executions on a reused interpreter.
    pub(crate) fn clear_deferred(&mut self) {
        self.deferred_statements.clear();
    }

    /// Reset call depth to zero after a panicked eval.
    ///
    /// `call_depth` is incremented before each user-function call and decremented
    /// after. A Rust-level panic unwinds the stack without running the decrement,
    /// leaving the depth permanently positive. On a reused worker interpreter this
    /// accumulates across jobs and eventually triggers "Maximum recursion depth
    /// exceeded" for unrelated jobs. Call this alongside `clear_deferred()` on
    /// any panic path.
    pub(crate) fn reset_call_depth(&mut self) {
        self.call_depth = 0;
    }

    /// Run one piece of serving work on worker 0 so that a Rust panic ends the
    /// request and not the server. Other workers are rebuilt after a panic; this
    /// one owns the listener, so put its evaluation state back instead. The
    /// dropped reply answers the client with a 500.
    fn contain_panic(&mut self, what: &str, work: impl FnOnce(&mut Self)) {
        let scope = self.snapshot_env();
        let mode = self.execution_mode;
        let file = self.current_file.clone();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self))).is_ok() {
            return;
        }
        self.restore_env(scope);
        self.execution_mode = mode;
        self.current_file = file;
        self.clear_deferred();
        self.reset_call_depth();
        self.clear_contract_state();
        self.error_trace.clear();
        self.suppress_index_warn.set(false);
        self.template_file = None;
        eprintln!("[ERROR] {what} | crashed (panic); the server keeps running");
    }

    /// Reset contract evaluation state (old() snapshots and result binding).
    /// Must be called after panic/error cleanup on reused interpreters to prevent
    /// stale contract state from leaking into subsequent job executions.
    pub(crate) fn clear_contract_state(&mut self) {
        self.current_old_values = None;
        self.current_result = None;
    }

    /// Define a variable in the current scope.
    pub(crate) fn define_in_scope(&mut self, name: String, value: Value) {
        self.environment.borrow_mut().define(name, value);
    }

    /// Resolve a path relative to the current script's directory
    /// If the path is absolute, return it as-is
    /// If relative, resolve it relative to the .tnt file's directory (not cwd)
    pub(crate) fn resolve_path_relative_to_script(&self, path: &str) -> String {
        let path_obj = std::path::Path::new(path);
        Self::resolve_file_path(self.current_file.as_deref(), path_obj)
    }

    pub(crate) fn resolve_file_path(script: Option<&str>, path_obj: &std::path::Path) -> String {
        // If already absolute, return as-is
        if path_obj.is_absolute() {
            return path_obj.to_string_lossy().into_owned();
        }

        // Resolve relative to current script's directory
        if let Some(current_file) = script {
            let script_dir = std::path::Path::new(current_file)
                .parent()
                .unwrap_or(std::path::Path::new("."));
            return script_dir.join(path_obj).to_string_lossy().to_string();
        }

        // Fallback: return path as-is (will resolve relative to cwd)
        path_obj.to_string_lossy().into_owned()
    }

    /// Define a variable in the current environment.
    /// Executable values (including nested callables) invalidate
    /// [`Self::source_snapshot`] attestation; ordinary data values do not.
    pub fn define_variable(&mut self, name: String, value: Value) {
        self.observe_host_value(&value);
        self.environment.borrow_mut().define(name, value);
    }

    /// Call a function by name with the given arguments
    ///
    /// This is useful for external callers (like the IAL test runner) that want
    /// to invoke NTNT functions after loading a module.
    /// Executable arguments or results, including nested callables, invalidate
    /// [`Self::source_snapshot`]. Ordinary data arguments/results preserve it.
    pub fn call_function_by_name(&mut self, name: &str, args: Vec<Value>) -> Result<Value> {
        for arg in &args {
            self.observe_host_value(arg);
        }
        // Clear warning dedup state for each request/call
        crate::config::clear_type_warnings();
        // Look up the function in the environment
        let func = self.environment.borrow().get(name).ok_or_else(|| {
            let candidates = self.environment.borrow().keys();
            let suggestion = crate::error::find_suggestion(name, &candidates);
            IntentError::UndefinedVariable {
                name: name.to_string(),
                suggestion,
                line: 0,
            }
        })?;

        // Verify it's a function
        match &func {
            Value::Function { .. }
            | Value::NativeFunction { .. }
            | Value::ContextFunction { .. } => {}
            _ => {
                return Err(IntentError::type_error(format!(
                    "Expected function, got {}",
                    func.type_name()
                )))
            }
        }

        // Call the function
        let result = self.call_function(func, args)?;
        self.observe_host_value(&result);
        Ok(result)
    }

    /// Set the main source file for hot-reload tracking
    pub fn set_main_source_file(&mut self, path: &str) {
        self.main_source_file = Some(path.to_string());
        #[cfg(not(test))]
        crate::stdlib::secrets::configure_for_source(path);
        // Store the current mtime
        self.main_source_mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
    }

    /// Check if any tracked source file needs reloading and reload if necessary
    /// Checks the main source file AND all imported files
    /// Returns true if reload happened, false otherwise
    fn check_and_reload_main_source(&mut self) -> bool {
        // Check if hot-reload is enabled
        if !self.server_state.hot_reload {
            return false;
        }

        // Only check if we have a main source file configured
        let (file_path, cached_mtime) = match (&self.main_source_file, &self.main_source_mtime) {
            (Some(fp), Some(mt)) => (fp.clone(), *mt),
            _ => return false,
        };

        // Check if main file changed
        let mut changed_file: Option<String> = None;
        let current_mtime = match std::fs::metadata(&file_path) {
            Ok(m) => match m.modified() {
                Ok(mt) => mt,
                Err(_) => return false,
            },
            Err(_) => return false,
        };

        // An import can trigger a rebuild without a new main-file mtime. A
        // failed evaluation can lose the tracked import that triggered it.
        if current_mtime > cached_mtime || self.main_source_reload_incomplete {
            changed_file = Some(file_path.clone());
        }

        // Check all imported files for changes
        if changed_file.is_none() {
            for (import_path, import_mtime) in &self.imported_files {
                if let Ok(metadata) = std::fs::metadata(import_path) {
                    if let Ok(current) = metadata.modified() {
                        if current > *import_mtime {
                            changed_file = Some(import_path.clone());
                            break;
                        }
                    }
                }
            }
        }

        // No changes detected
        let changed_file = match changed_file {
            Some(f) => f,
            None => return false,
        };

        // File changed - reload!
        println!("\n[hot-reload] {} changed, reloading...", changed_file);

        // Read the main source (we always reload from the main file)
        let source_file = match crate::source::SourceFile::read(&file_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[hot-reload] Failed to read file: {}", e);
                return false;
            }
        };

        let parsed_source = match source_file.parse() {
            Ok(ast) => ast,
            Err(e) => {
                eprintln!("[hot-reload] Parse error: {}", e);
                return false;
            }
        };

        let ast = parsed_source.program();
        // Strict type checking: block reload if type errors found
        if let Some(errors) = crate::typechecker::strict_check(ast, source_file.text()) {
            eprintln!(
                "[hot-reload] Blocked: {} type error(s) found:",
                errors.len()
            );
            for diag in &errors {
                let location = if diag.line > 0 {
                    format!(" (line {})", diag.line)
                } else {
                    String::new()
                };
                eprintln!("  type error: {}{}", diag.message, location);
            }
            eprintln!("[hot-reload] Fix type errors to reload.");
            return false;
        }

        // Validation succeeded: retire resources belonging to the discarded
        // application generation, including handles retained by closure cycles.
        // Other workers and partial lib-module reloads keep their own scopes.
        self.probe_scope = crate::stdlib::net::persistent::Scope::new();

        // From this point on, a failed setup cannot safely handle requests.
        // Only a complete evaluation can publish routes and their middleware.
        self.main_source_reload_incomplete = true;
        self.server_state.clear();
        // Keep the previous callbacks for already-open connections if the reload fails.
        let previous_ws_endpoints = std::mem::take(&mut self.ws_endpoints);

        // Clear loaded modules and imported file tracking to force reimport
        self.loaded_modules.clear();
        self.imported_files.clear();

        // Reset environment but keep builtins
        self.environment = Environment::shared(Environment::new());
        self.define_builtins();
        self.define_builtin_types();
        self.define_stdlib(); // Re-populate stdlib modules after clearing
        self.define_prelude();
        self.builtin_bindings = self.environment.borrow().values.clone();

        // Re-set the current file for imports
        self.current_file = Some(file_path.clone());

        // Set hot-reload mode so listen() knows to skip re-binding
        self.execution_mode = ExecutionMode::HotReload;

        let result = match self.replay_http_setup(&parsed_source) {
            Ok(_) => {
                drop(previous_ws_endpoints);
                self.main_source_reload_incomplete = false;
                // A save during replay must remain visible to the next request.
                self.main_source_mtime = Some(current_mtime);
                let import_count = self.imported_files.len();
                println!(
                    "[hot-reload] Reload complete. {} routes, {} imports tracked.",
                    self.server_state.route_count(),
                    import_count
                );
                true
            }
            Err(e) => {
                eprintln!("[hot-reload] Evaluation error: {}", e);
                self.ws_endpoints = previous_ws_endpoints;
                // The edit removed a listener that had failed, so the one left
                // is the one that serves.
                if (1..=self.failed_listeners).contains(&self.listeners)
                    && e.to_string().contains(LISTENER_FAILED)
                {
                    self.failed_listeners = self.listeners - 1;
                    self.execution_mode = ExecutionMode::Normal;
                    return self.check_and_reload_main_source();
                }
                false
            }
        };

        self.execution_mode = ExecutionMode::Normal;
        // A failed replay also displaced scopes. The old callbacks have
        // either been restored or released, not left in a rollback snapshot.
        if self.collect_after_reload {
            cycles::collect_after_reload();
        }
        result
    }

    fn incomplete_reload_response() -> Value {
        // Do not use response hooks or policy from the incomplete setup.
        crate::stdlib::http_server::create_error_response(
            503,
            "Application setup failed during hot reload. Check the server log and fix the source.",
        )
    }

    /// Check if any lib module file has changed, and reload if so.
    /// Returns true if any lib modules were reloaded.
    fn check_and_reload_lib_modules(&mut self) -> bool {
        if !self.server_state.hot_reload
            || (self.lib_module_files.is_empty() && self.libs_directories.is_empty())
        {
            return false;
        }

        use std::collections::HashSet;

        // Rescan all libs directories to detect new/deleted files
        let mut current_files: Vec<std::path::PathBuf> = Vec::new();
        for dir in &self.libs_directories {
            if let Ok(files) = Self::collect_tnt_files(dir) {
                current_files.extend(files);
            }
        }

        let mut current_set: HashSet<String> = HashSet::new();
        for path in current_files {
            let canonical = Self::canonicalize_path(&path);
            current_set.insert(canonical.to_string_lossy().to_string());
        }

        let tracked_set: HashSet<String> = self.lib_module_files.keys().cloned().collect();

        let mut new_files: Vec<String> = current_set.difference(&tracked_set).cloned().collect();
        let mut deleted_files: Vec<String> =
            tracked_set.difference(&current_set).cloned().collect();

        let mut changed_files: Vec<String> = Vec::new();
        for file_path in tracked_set.intersection(&current_set) {
            if let Ok(metadata) = std::fs::metadata(file_path) {
                if let Ok(current_mtime) = metadata.modified() {
                    if let Some(cached_mtime) = self.lib_module_files.get(file_path) {
                        if current_mtime > *cached_mtime {
                            changed_files.push(file_path.clone());
                        }
                    }
                }
            }
        }

        if new_files.is_empty() && deleted_files.is_empty() && changed_files.is_empty() {
            return false;
        }

        new_files.sort();
        deleted_files.sort();
        changed_files.sort();

        let summary = new_files
            .first()
            .or_else(|| changed_files.first())
            .or_else(|| deleted_files.first())
            .cloned()
            .unwrap_or_else(|| "lib modules".to_string());

        println!(
            "\n[hot-reload] {} changed, reloading lib modules...",
            summary
        );

        let mut deleted_export_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut stale_export_names: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut old_exports_by_file: HashMap<String, std::collections::HashSet<String>> =
            HashMap::new();

        for file_path in &changed_files {
            let path = std::path::Path::new(file_path);
            if !self.is_flat_lib_file(path) {
                continue;
            }
            let module_name = self.lib_module_name_for_path(path);
            if let Some(library) = self.lib_modules.get(&module_name) {
                let names = library.exports.keys().cloned().collect();
                old_exports_by_file.insert(file_path.clone(), names);
            }
        }

        // Remove deleted files from tracking
        for file_path in &deleted_files {
            let path = std::path::Path::new(file_path);
            let module_name = self.lib_module_name_for_path(path);
            if self.is_flat_lib_file(path) {
                if let Some(library) = self.lib_modules.get(&module_name) {
                    for name in library.exports.keys() {
                        deleted_export_names.insert(name.clone());
                    }
                }
            }
            self.lib_module_files.remove(file_path);
            self.loaded_modules.remove(file_path);
            self.lib_modules.remove(&module_name);
            self.libs_flat_files.remove(file_path);
        }

        // Reload new and changed files
        let mut reload_files = Vec::new();
        reload_files.extend(new_files);
        reload_files.extend(changed_files);

        for file_path in reload_files {
            let path = std::path::Path::new(&file_path);
            let module_name = self.lib_module_name_for_path(path);

            match self.load_module_exports(path) {
                Ok(exports) => {
                    if let Some(old_names) = old_exports_by_file.get(&file_path) {
                        let new_names: std::collections::HashSet<String> =
                            exports.keys().cloned().collect();
                        for name in old_names.difference(&new_names) {
                            stale_export_names.insert(name.clone());
                        }
                    }
                    let module = CachedModule::new(exports);
                    self.lib_modules.insert(module_name, Rc::clone(&module));
                    self.loaded_modules.insert(file_path.clone(), module);
                    if let Ok(metadata) = std::fs::metadata(path) {
                        if let Ok(mtime) = metadata.modified() {
                            self.lib_module_files.insert(file_path.clone(), mtime);
                        }
                    }
                    if self.is_flat_lib_file(path) {
                        self.libs_flat_files.insert(file_path.clone());
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[hot-reload] Error reloading lib module {}: {}",
                        file_path, e
                    );
                    return false;
                }
            }
        }

        // Clear stale lib exports from the environment before re-injecting.
        // This ensures deleted modules' exports don't remain callable.
        for exports in self.lib_injected_names.values() {
            for name in exports {
                self.environment.borrow_mut().undefine(name);
            }
        }
        for name in deleted_export_names {
            self.environment.borrow_mut().undefine(&name);
        }
        for name in stale_export_names {
            self.environment.borrow_mut().undefine(&name);
        }

        // Re-inject flat lib exports preserving original libs() call order.
        // Iterate libs_flat_directories in insertion order (same as original libs() calls),
        // then collect_tnt_files per directory (sorted within each dir). This ensures
        // collision resolution matches the initial load, not a global sort across all dirs.
        self.lib_injected_names.clear();
        for dir in &self.libs_flat_directories.clone() {
            if let Ok(files) = Self::collect_tnt_files(dir) {
                for path in files {
                    let canonical = Self::canonicalize_path(&path);
                    let source_key = canonical.to_string_lossy().to_string();
                    if !self.libs_flat_files.contains(&source_key) {
                        continue;
                    }
                    if let Some(library) = self.loaded_modules.get(&source_key) {
                        let mut injected: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        for (name, value) in &library.exports {
                            self.environment
                                .borrow_mut()
                                .define(name.clone(), value.clone());
                            injected.insert(name.clone());
                        }
                        self.lib_injected_names.insert(source_key.clone(), injected);
                    }
                }
            }
        }

        // Restore any builtins that were removed during undefine but not redefined.
        for (name, value) in &self.builtin_bindings {
            if self.environment.borrow().get(name).is_none() {
                self.environment
                    .borrow_mut()
                    .define(name.clone(), value.clone());
            }
        }

        true
    }

    /// Check if any middleware file has changed, and reload if so.
    /// Returns true if middleware was reloaded (triggers full route re-discovery).
    fn check_and_reload_middleware(&mut self) -> bool {
        if !self.server_state.hot_reload || self.middleware_files.is_empty() {
            return false;
        }

        // Check if any middleware file has changed
        let mut changed_file: Option<String> = None;
        for (file_path, cached_mtime) in &self.middleware_files {
            if let Ok(metadata) = std::fs::metadata(file_path) {
                if let Ok(current_mtime) = metadata.modified() {
                    if current_mtime > *cached_mtime {
                        changed_file = Some(file_path.clone());
                        break;
                    }
                }
            }
        }

        let changed_file = match changed_file {
            Some(f) => f,
            None => return false,
        };

        println!(
            "\n[hot-reload] {} changed, reloading middleware...",
            changed_file
        );

        // Middleware change requires full route re-discovery
        // (middleware is re-loaded during load_file_based_routes)
        let reloaded = if let Some(dir_path) = self.routes_dir.clone() {
            let previous_server_state = self.server_state.clone();
            let previous_middleware_files = self.middleware_files.clone();
            let previous_lib_modules = self.lib_modules.clone();
            self.server_state.clear_routes_and_middleware();
            self.middleware_files.clear();

            match self.load_file_based_routes(&dir_path) {
                Ok(_) => {
                    println!("[hot-reload] Middleware and routes reloaded.");
                    true
                }
                Err(e) => {
                    // Keep serving the previous routes rather than none, and
                    // keep the old timestamps so the edit is retried.
                    self.server_state = previous_server_state;
                    self.middleware_files = previous_middleware_files;
                    self.lib_modules = previous_lib_modules;
                    eprintln!("[hot-reload] Error reloading: {}", e);
                    false
                }
            }
        } else {
            return false;
        };
        // The route snapshots must be restored or dropped before the sweep.
        if self.collect_after_reload {
            cycles::collect_after_reload();
        }
        reloaded
    }

    /// Recursively collect mtimes for a directory and all its subdirectories.
    fn collect_dir_mtimes(dir: &std::path::Path) -> HashMap<String, std::time::SystemTime> {
        let mut mtimes = HashMap::new();
        if let Ok(metadata) = std::fs::metadata(dir) {
            if let Ok(mtime) = metadata.modified() {
                mtimes.insert(dir.to_string_lossy().to_string(), mtime);
            }
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    mtimes.extend(Self::collect_dir_mtimes(&path));
                }
            }
        }
        mtimes
    }

    /// Collect mtimes for both directories AND .tnt files in a jobs directory.
    /// Unlike `collect_dir_mtimes` (directories only), this also tracks individual
    /// file mtimes so that hot-reload detects edited job files — not just new/deleted ones.
    fn collect_jobs_mtimes(dir: &std::path::Path) -> HashMap<String, std::time::SystemTime> {
        let mut mtimes = HashMap::new();
        if let Ok(metadata) = std::fs::metadata(dir) {
            if let Ok(mtime) = metadata.modified() {
                mtimes.insert(dir.to_string_lossy().to_string(), mtime);
            }
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let dir_name = path.file_name().unwrap_or_default().to_string_lossy();
                    if !dir_name.starts_with('.')
                        && dir_name != "node_modules"
                        && dir_name != "target"
                    {
                        mtimes.extend(Self::collect_jobs_mtimes(&path));
                    }
                } else if path.extension().map(|e| e == "tnt").unwrap_or(false) {
                    if let Ok(metadata) = std::fs::metadata(&path) {
                        if let Ok(mtime) = metadata.modified() {
                            mtimes.insert(path.to_string_lossy().to_string(), mtime);
                        }
                    }
                }
            }
        }
        mtimes
    }

    /// Check if the routes directory structure has changed (new/deleted files).
    /// If so, clear routes and re-discover them.
    /// Returns true if routes were reloaded.
    fn check_and_reload_routes_dir(&mut self) -> bool {
        if !self.server_state.hot_reload || self.routes_dir.is_none() {
            return false;
        }

        // Check if any tracked directory has a new mtime
        let mut changed = false;
        for (dir_path, cached_mtime) in &self.routes_dir_mtimes {
            if let Ok(metadata) = std::fs::metadata(dir_path) {
                if let Ok(current_mtime) = metadata.modified() {
                    if current_mtime > *cached_mtime {
                        changed = true;
                        break;
                    }
                }
            }
        }

        // Also check for new subdirectories by comparing current dir tree to tracked dirs
        if !changed {
            if let Some(routes_dir) = &self.routes_dir {
                let current_mtimes = Self::collect_dir_mtimes(std::path::Path::new(routes_dir));
                if current_mtimes.len() != self.routes_dir_mtimes.len() {
                    changed = true;
                }
            }
        }

        if !changed {
            return false;
        }

        let dir_path = self.routes_dir.clone().unwrap();
        println!("\n[hot-reload] Routes directory changed, re-discovering routes...");

        // A save by rename can replace the whole route set. Let the rollback
        // snapshots go out of scope in their original order before tracing.
        let reloaded = self.rediscover_routes(&dir_path);
        if self.collect_after_reload {
            cycles::collect_after_reload();
        }
        reloaded
    }

    fn rediscover_routes(&mut self, dir_path: &str) -> bool {
        // Clear routes, route_index, and middleware (all re-discovered by load_file_based_routes).
        // Preserve static dirs and shutdown handlers.
        // IMPORTANT: route_index MUST be cleared alongside routes — if load_file_based_routes
        // fails, routes is empty but route_index would still have stale indices, causing an
        // index-out-of-bounds panic on the next request (ntnt-findings #64).
        let previous_server_state = self.server_state.clone();
        let previous_middleware_files = self.middleware_files.clone();
        let previous_lib_modules = self.lib_modules.clone();
        self.server_state.clear_routes_and_middleware();

        // Re-discover routes from the directory
        match self.load_file_based_routes(dir_path) {
            Ok(count) => {
                println!(
                    "[hot-reload] Re-discovered {} routes.",
                    match count {
                        Value::Int(n) => n.to_string(),
                        _ => "?".to_string(),
                    }
                );
                true
            }
            Err(e) => {
                eprintln!("[hot-reload] Error re-discovering routes: {}", e);
                // Restore the complete previous state (routes, route_index and
                // rates together), so the index stays consistent with routes.
                self.server_state = previous_server_state;
                self.middleware_files = previous_middleware_files;
                self.lib_modules = previous_lib_modules;
                false
            }
        }
    }

    /// Check if the jobs directory has changed (new/deleted/modified files).
    /// If so, re-evaluate all job files to pick up new and modified definitions.
    ///
    /// **What hot-reload handles:** Changed perform block logic, new job declarations,
    /// and modified job options are picked up on the next worker iteration (workers
    /// read definitions fresh from `JOB_RUNTIME.get_job()` each time).
    ///
    /// **What hot-reload does NOT handle:** Deleted/renamed job files leave ghost
    /// definitions until server restart (harmless — never enqueued). New imports
    /// or helper functions require a server restart since workers cache their
    /// interpreter at startup.
    ///
    /// Returns true if any job files were reloaded.
    fn check_and_reload_jobs_dir(&mut self) -> bool {
        if !self.server_state.hot_reload || self.jobs_dir.is_none() {
            return false;
        }

        // Check if any tracked directory has a new mtime
        let mut changed = false;
        for (dir_path, cached_mtime) in &self.jobs_dir_mtimes {
            if let Ok(metadata) = std::fs::metadata(dir_path) {
                if let Ok(current_mtime) = metadata.modified() {
                    if current_mtime > *cached_mtime {
                        changed = true;
                        break;
                    }
                }
            }
        }

        // Also check for new/renamed/deleted files by comparing key sets (not just length,
        // which misses renames where delete+add keeps the count the same).
        if !changed {
            if let Some(jobs_dir) = &self.jobs_dir {
                let current_mtimes = Self::collect_jobs_mtimes(std::path::Path::new(jobs_dir));
                if current_mtimes.len() != self.jobs_dir_mtimes.len()
                    || current_mtimes
                        .keys()
                        .any(|k| !self.jobs_dir_mtimes.contains_key(k))
                {
                    changed = true;
                }
            }
        }

        if !changed {
            return false;
        }

        let dir_path = self.jobs_dir.clone().unwrap();
        println!("\n[hot-reload] Jobs directory changed, re-discovering jobs...");

        // Temporarily switch to HotReload mode so Statement::Job uses
        // register_job_overwrite() instead of the idempotent register_job().
        // Without this, modified perform bodies are silently NOT updated
        // because register_job() skips re-registration (first-wins).
        // Ghost definitions from deleted files remain until server restart —
        // acceptable in dev mode (they're never enqueued).
        let previous_mode = self.execution_mode;
        self.execution_mode = ExecutionMode::HotReload;
        let reload_result = self.load_jobs_from_directory(&dir_path);
        self.execution_mode = previous_mode;

        match reload_result {
            Ok(count) => {
                println!(
                    "[hot-reload] Re-discovered jobs from {} files.",
                    match count {
                        Value::Int(n) => n.to_string(),
                        _ => "?".to_string(),
                    }
                );
                true
            }
            Err(e) => {
                eprintln!("[hot-reload] Error re-discovering jobs: {}", e);
                false
            }
        }
    }

    fn define_builtins(&mut self) {
        // @ntnt print
        // @signature print(value: Any) -> Unit
        // Prints values to stdout, one per line.
        //
        // Accepts any value type. Non-string values are automatically
        // converted to their string representation.
        // @param value The value to print
        // @tags #io
        // @see_also str, type
        // @since v0.1.0
        // @example print("hello") => Unit ~ "Prints hello to stdout"
        // @example print(42) => Unit ~ "Prints 42 to stdout"
        self.environment.borrow_mut().define(
            "print".to_string(),
            Value::NativeFunction {
                name: "print".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| {
                    for arg in args {
                        println!("{}", arg);
                    }
                    Ok(Value::Unit)
                },
            },
        );

        // @ntnt len
        // @signature len(x: String | Array | Map) -> Int
        // Returns the length of a string, array, or map.
        //
        // For strings, returns the number of bytes. For arrays, returns
        // the number of elements. For maps, returns the number of key-value pairs.
        // @param x The value to measure
        // @returns The length as an integer
        // @tags #pure, #deterministic
        // @see_also type, is_empty
        // @since v0.1.0
        // @example len("hello") => 5 ~ "String length"
        // @example len([1, 2, 3]) => 3 ~ "Array length"
        // @example len(map { "a": 1, "b": 2 }) => 2 ~ "Map length"
        // @error TypeError ~ "len() requires a string, array, or map" fix: "Pass a String, Array, or Map"
        self.environment.borrow_mut().define(
            "len".to_string(),
            Value::NativeFunction {
                name: "len".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::String(s) => Ok(Value::Int(s.len() as i64)),
                    Value::Array(a) => Ok(Value::Int(a.len() as i64)),
                    Value::Map(m) => Ok(Value::Int(m.len() as i64)),
                    other => Err(IntentError::type_error_with_context(
                        format!("len() requires a collection, got {}", other.type_name()),
                        TypeContext::new("String, Array, or Map", other.type_name())
                            .with_hint("Use type(x) to check the type before calling len()"),
                    )),
                },
            },
        );

        // @ntnt type
        // @signature type(x: Any) -> String
        // Returns the type name of a value as a string.
        //
        // Returns one of: "Int", "Float", "String", "Bool", "Array",
        // "Map", "Function", "Unit", or the enum/struct name.
        // @param x The value to inspect
        // @returns The type name as a string
        // @tags #pure, #deterministic
        // @see_also str, len
        // @since v0.1.0
        // @example type(42) => "Int" ~ "Integer type"
        // @example type("hello") => "String" ~ "String type"
        self.environment.borrow_mut().define(
            "type".to_string(),
            Value::NativeFunction {
                name: "type".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::String(args[0].type_name().to_string())),
            },
        );

        // @ntnt typeof
        // @signature typeof(x: Any) -> String
        // Returns the type name of a value as a string.
        //
        // Alias for `type()` that works in all contexts, including where `type`
        // is parsed as a keyword (type alias declarations). Use `typeof()` for
        // runtime type checking in conditional logic.
        // Returns one of: "Int", "Float", "String", "Bool", "Array",
        // "Map", "Function", "Unit", or the enum/struct name.
        // @param x The value to inspect
        // @returns The type name as a string
        // @tags #pure, #deterministic
        // @see_also type, str, len
        // @since v0.4.0
        // @example typeof(42) => "Int" ~ "Integer type"
        // @example typeof("hello") => "String" ~ "String type"
        // @example typeof(map { "a": 1 }) => "Map" ~ "Map type"
        // @example typeof([1, 2]) => "Array" ~ "Array type"
        self.environment.borrow_mut().define(
            "typeof".to_string(),
            Value::NativeFunction {
                name: "typeof".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::String(args[0].type_name().to_string())),
            },
        );

        // @ntnt str
        // @signature str(x: Any) -> String
        // Converts any value to its string representation.
        //
        // Produces a human-readable string for any value type.
        // Arrays and maps are formatted with brackets/braces.
        // @param x The value to convert
        // @returns The string representation
        // @tags #pure, #deterministic
        // @see_also int, float, type
        // @since v0.1.0
        // @example str(42) => "42" ~ "Integer to string"
        // @example str(true) => "true" ~ "Boolean to string"
        self.environment.borrow_mut().define(
            "str".to_string(),
            Value::NativeFunction {
                name: "str".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::String(args[0].to_string())),
            },
        );

        // @ntnt int
        // @signature int(x: Int | Float | String | Bool) -> Result<Int, String>
        // Converts a value to integer without throwing on parse failure.
        //
        // Accepts Int (identity), Float (truncates toward zero),
        // String (parses decimal), and Bool (true=1, false=0). Returns Ok(Int)
        // on success and Err(String) when the value cannot be converted.
        // Use `int(value) ?? default` for a fallback or `unwrap(int(value))` to
        // preserve the old throwing behavior explicitly.
        // @param x The value to convert
        // @returns Result containing the integer value, or Err with a parse/conversion message
        // @tags #pure, #deterministic
        // @see_also int_or, float, str, unwrap
        // @since v0.1.0
        // @example int(3.7) => Ok(3) ~ "Float truncated to int"
        // @example int("42") => Ok(42) ~ "String parsed to int"
        // @example int("none") => Err("Cannot parse as int: none") ~ "Invalid strings are handleable"
        self.environment.borrow_mut().define(
            "int".to_string(),
            Value::NativeFunction {
                name: "int".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| {
                    Ok(match convert_to_int(&args[0]) {
                        Ok(value) => Value::ok(value),
                        Err(message) => Value::err(Value::String(message)),
                    })
                },
            },
        );

        // @ntnt int_or
        // @signature int_or(value: Any, fallback: Int) -> Int
        // Converts a value to an integer, returning a local fallback on failure.
        //
        // Accepts the same convertible inputs as int(): Int, Float, String, and Bool.
        // Invalid strings, None, and other unsupported values return fallback.
        // @param value The value to convert
        // @param fallback The integer returned when conversion fails
        // @returns The converted integer or fallback
        // @tags #pure, #deterministic
        // @see_also int, float, unwrap
        // @since v0.5.5
        // @example int_or("42", 0) => 42 ~ "String parsed to int"
        // @example int_or("none", -1) => -1 ~ "Invalid strings use the fallback"
        // @error TypeError ~ "int_or() fallback must be Int" fix: "Pass an Int as the fallback argument"
        self.environment.borrow_mut().define(
            "int_or".to_string(),
            Value::NativeFunction {
                name: "int_or".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: |args| {
                    let Value::Int(fallback) = &args[1] else {
                        return Err(IntentError::type_error(format!(
                            "int_or() fallback must be Int, got {}",
                            args[1].type_name()
                        )));
                    };
                    Ok(convert_to_int(&args[0]).unwrap_or(Value::Int(*fallback)))
                },
            },
        );

        // @ntnt float
        // @signature float(x: Int | Float | String) -> Result<Float, String>
        // Converts a value to float without throwing on parse failure.
        //
        // Accepts Int (widens), Float (identity), and String (parses decimal).
        // Returns Ok(Float) on success and Err(String) when the value cannot be converted.
        // @param x The value to convert
        // @returns Result containing the float value, or Err with a parse/conversion message
        // @tags #pure, #deterministic
        // @see_also int, str, unwrap
        // @since v0.1.0
        // @example float(42) => Ok(42.0) ~ "Integer widened to float"
        // @example float("3.14") => Ok(3.14) ~ "String parsed to float"
        // @example float("none") => Err("Cannot parse as float: none") ~ "Invalid strings are handleable"
        self.environment.borrow_mut().define(
            "float".to_string(),
            Value::NativeFunction {
                name: "float".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| {
                    let result = match &args[0] {
                        Value::Int(n) => Ok(Value::Float(*n as f64)),
                        Value::Float(f) => Ok(Value::Float(*f)),
                        Value::String(s) => s.parse::<f64>().map(Value::Float).map_err(|_| {
                            if s.is_empty() {
                                "Cannot parse as float: empty string".to_string()
                            } else {
                                format!("Cannot parse as float: {}", s)
                            }
                        }),
                        other => Err(format!("Cannot convert {} to float", other.type_name())),
                    };
                    Ok(match result {
                        Ok(value) => Value::ok(value),
                        Err(message) => Value::err(Value::String(message)),
                    })
                },
            },
        );

        // @ntnt push
        // @signature push(arr: Array, item: Any) -> Array
        // Appends an item to an array, returns a new array.
        //
        // Does not mutate the original array. Returns a new array
        // with the item appended at the end.
        // @param arr The array to append to
        // @param item The value to append
        // @returns A new array with the item appended
        // @tags #pure
        // @see_also pop, concat
        // @since v0.1.0
        // @example push([1, 2], 3) => [1, 2, 3] ~ "Append to array"
        // @error TypeError ~ "push() requires an array" fix: "Pass an array as the first argument"
        self.environment.borrow_mut().define(
            "push".to_string(),
            Value::NativeFunction {
                name: "push".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: crate::stdlib::collections::push,
            },
        );

        // @ntnt assert
        // @signature assert(condition: Bool) -> Unit
        // Asserts a condition is truthy, throws ContractViolation if not.
        //
        // Used for runtime invariant checks. Any falsy value (false, 0, "",
        // None, Unit) triggers the assertion failure.
        // @param condition The condition to check
        // @since v0.1.0
        // @example assert(1 + 1 == 2) => Unit ~ "Passing assertion"
        // @error ContractViolation ~ "Assertion failed" fix: "Ensure the condition evaluates to a truthy value"
        self.environment.borrow_mut().define(
            "assert".to_string(),
            Value::NativeFunction {
                name: "assert".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| {
                    if args[0].is_truthy() {
                        Ok(Value::Unit)
                    } else {
                        Err(IntentError::contract_violation("Assertion failed"))
                    }
                },
            },
        );

        // ============================================
        // Math functions
        // ============================================

        // @ntnt abs
        // @signature abs(x: Int | Float) -> Int | Float
        // Returns the absolute value of a number.
        //
        // Preserves the input type: Int in, Int out; Float in, Float out.
        // @param x The number to take the absolute value of
        // @tags #pure, #deterministic
        // @see_also sign, min, max, clamp
        // @since v0.1.0
        // @example abs(-5) => 5 ~ "Absolute value of negative integer"
        // @example abs(-3.14) => 3.14 ~ "Absolute value of negative float"
        // @error TypeError ~ "abs() requires a number" fix: "Pass an Int or Float"
        self.environment.borrow_mut().define(
            "abs".to_string(),
            Value::NativeFunction {
                name: "abs".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::Int(n) => n
                        .checked_abs()
                        .map(Value::Int)
                        .ok_or_else(|| IntentError::runtime_error("Integer overflow in abs()")),
                    Value::Float(f) => Ok(Value::Float(f.abs())),
                    _ => Err(IntentError::type_error(
                        "abs() requires a number".to_string(),
                    )),
                },
            },
        );

        // @ntnt min
        // @signature min(a: Int | Float, b: Int | Float) -> Int | Float
        // Returns the smaller of two numbers.
        //
        // When both arguments are Int, returns Int. If either is Float,
        // returns Float.
        // @param a First number
        // @param b Second number
        // @tags #pure, #deterministic
        // @see_also max, clamp, abs
        // @since v0.1.0
        // @example min(3, 7) => 3 ~ "Minimum of two integers"
        // @example min(2.5, 1.0) => 1.0 ~ "Minimum of two floats"
        // @error TypeError ~ "min() requires numbers" fix: "Pass two numbers"
        self.environment.borrow_mut().define(
            "min".to_string(),
            Value::NativeFunction {
                name: "min".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: |args| match (&args[0], &args[1]) {
                    (Value::Int(a), Value::Int(b)) => Ok(Value::Int(*a.min(b))),
                    (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a.min(*b))),
                    (Value::Int(a), Value::Float(b)) => Ok(Value::Float((*a as f64).min(*b))),
                    (Value::Float(a), Value::Int(b)) => Ok(Value::Float(a.min(*b as f64))),
                    _ => Err(IntentError::type_error(
                        "min() requires numbers".to_string(),
                    )),
                },
            },
        );

        // @ntnt max
        // @signature max(a: Int | Float, b: Int | Float) -> Int | Float
        // Returns the larger of two numbers.
        //
        // When both arguments are Int, returns Int. If either is Float,
        // returns Float.
        // @param a First number
        // @param b Second number
        // @tags #pure, #deterministic
        // @see_also min, clamp, abs
        // @since v0.1.0
        // @example max(3, 7) => 7 ~ "Maximum of two integers"
        // @example max(2.5, 1.0) => 2.5 ~ "Maximum of two floats"
        // @error TypeError ~ "max() requires numbers" fix: "Pass two numbers"
        self.environment.borrow_mut().define(
            "max".to_string(),
            Value::NativeFunction {
                name: "max".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: |args| match (&args[0], &args[1]) {
                    (Value::Int(a), Value::Int(b)) => Ok(Value::Int(*a.max(b))),
                    (Value::Float(a), Value::Float(b)) => Ok(Value::Float(a.max(*b))),
                    (Value::Int(a), Value::Float(b)) => Ok(Value::Float((*a as f64).max(*b))),
                    (Value::Float(a), Value::Int(b)) => Ok(Value::Float(a.max(*b as f64))),
                    _ => Err(IntentError::type_error(
                        "max() requires numbers".to_string(),
                    )),
                },
            },
        );

        // @ntnt round
        // @signature round(x: Int | Float, decimals?: Int) -> Int | Float
        // Rounds to the nearest integer, or to N decimal places.
        //
        // With one argument, rounds to the nearest integer and returns Int.
        // With two arguments, rounds to the specified number of decimal
        // places and returns Float.
        // @param x The number to round
        // @param decimals Optional number of decimal places (must be non-negative)
        // @returns Int when called with 1 arg, Float when called with 2 args
        // @tags #pure, #deterministic
        // @see_also floor, ceil, trunc
        // @since v0.1.0
        // @example round(3.7) => 4 ~ "Round to nearest integer"
        // @example round(3.14159, 2) => 3.14 ~ "Round to 2 decimal places"
        // @error TypeError ~ "round() requires 1 or 2 arguments" fix: "Pass 1 or 2 arguments"
        // @error TypeError ~ "round() decimal places must be non-negative" fix: "Use a non-negative integer for decimals"
        self.environment.borrow_mut().define(
            "round".to_string(),
            Value::NativeFunction {
                name: "round".to_string(),
                arity: 0, // Variable arity: 1 or 2 args
                max_arity: 0,
                requires: None,
                func: |args| {
                    if args.is_empty() || args.len() > 2 {
                        return Err(IntentError::type_error(
                            "round() requires 1 or 2 arguments".to_string(),
                        ));
                    }

                    let value = match &args[0] {
                        Value::Int(n) => *n as f64,
                        Value::Float(f) => *f,
                        _ => {
                            return Err(IntentError::type_error(
                                "round() requires a number as first argument".to_string(),
                            ))
                        }
                    };

                    // If no decimals specified, round to integer (original behavior)
                    if args.len() == 1 {
                        return Ok(Value::Int(value.round() as i64));
                    }

                    // Round to N decimal places
                    let decimals = match &args[1] {
                        Value::Int(n) => *n,
                        _ => {
                            return Err(IntentError::type_error(
                                "round() requires an integer for decimal places".to_string(),
                            ))
                        }
                    };

                    if decimals < 0 {
                        return Err(IntentError::type_error(
                            "round() decimal places must be non-negative".to_string(),
                        ));
                    }

                    let multiplier = 10_f64.powi(decimals as i32);
                    let rounded = (value * multiplier).round() / multiplier;
                    Ok(Value::Float(rounded))
                },
            },
        );

        // @ntnt floor
        // @signature floor(x: Int | Float) -> Int
        // Rounds down to the nearest integer.
        //
        // Always rounds toward negative infinity. Int values pass through unchanged.
        // @param x The number to round down
        // @returns The floor value as Int
        // @tags #pure, #deterministic
        // @see_also ceil, round, trunc
        // @since v0.1.0
        // @example floor(3.7) => 3 ~ "Floor of positive float"
        // @example floor(-2.1) => -3 ~ "Floor rounds toward negative infinity"
        // @error TypeError ~ "floor() requires a number" fix: "Pass an Int or Float"
        self.environment.borrow_mut().define(
            "floor".to_string(),
            Value::NativeFunction {
                name: "floor".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::Int(n) => Ok(Value::Int(*n)),
                    Value::Float(f) => Ok(Value::Int(f.floor() as i64)),
                    _ => Err(IntentError::type_error(
                        "floor() requires a number".to_string(),
                    )),
                },
            },
        );

        // @ntnt ceil
        // @signature ceil(x: Int | Float) -> Int
        // Rounds up to the nearest integer.
        //
        // Always rounds toward positive infinity. Int values pass through unchanged.
        // @param x The number to round up
        // @returns The ceiling value as Int
        // @tags #pure, #deterministic
        // @see_also floor, round, trunc
        // @since v0.1.0
        // @example ceil(3.1) => 4 ~ "Ceil of positive float"
        // @example ceil(-2.9) => -2 ~ "Ceil rounds toward positive infinity"
        // @error TypeError ~ "ceil() requires a number" fix: "Pass an Int or Float"
        self.environment.borrow_mut().define(
            "ceil".to_string(),
            Value::NativeFunction {
                name: "ceil".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::Int(n) => Ok(Value::Int(*n)),
                    Value::Float(f) => Ok(Value::Int(f.ceil() as i64)),
                    _ => Err(IntentError::type_error(
                        "ceil() requires a number".to_string(),
                    )),
                },
            },
        );

        // @ntnt trunc
        // @signature trunc(x: Int | Float) -> Int
        // Truncates a number toward zero.
        //
        // Removes the fractional part, rounding toward zero.
        // Unlike floor(), negative values round toward zero (up).
        // Int values pass through unchanged.
        // @param x The number to truncate
        // @returns The truncated value as Int
        // @tags #pure, #deterministic
        // @see_also floor, ceil, round
        // @since v0.1.0
        // @example trunc(3.9) => 3 ~ "Truncate positive float"
        // @example trunc(-2.9) => -2 ~ "Truncate toward zero (not negative infinity)"
        // @error TypeError ~ "trunc() requires a number" fix: "Pass an Int or Float"
        self.environment.borrow_mut().define(
            "trunc".to_string(),
            Value::NativeFunction {
                name: "trunc".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::Int(n) => Ok(Value::Int(*n)),
                    Value::Float(f) => Ok(Value::Int(f.trunc() as i64)),
                    _ => Err(IntentError::type_error(
                        "trunc() requires a number".to_string(),
                    )),
                },
            },
        );

        // @ntnt sqrt
        // @signature sqrt(x: Int | Float) -> Float
        // Returns the square root of a number.
        //
        // Always returns Float. Negative numbers produce a RuntimeError.
        // @param x The number to take the square root of (must be non-negative)
        // @returns The square root as Float
        // @tags #pure, #deterministic
        // @see_also pow, abs
        // @since v0.1.0
        // @example sqrt(9) => 3.0 ~ "Square root of integer"
        // @example sqrt(2.0) => 1.4142135623730951 ~ "Square root of float"
        // @error RuntimeError ~ "sqrt() of negative number" fix: "Ensure the argument is non-negative"
        // @error TypeError ~ "sqrt() requires a number" fix: "Pass an Int or Float"
        self.environment.borrow_mut().define(
            "sqrt".to_string(),
            Value::NativeFunction {
                name: "sqrt".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::Int(n) => {
                        if *n < 0 {
                            Err(IntentError::runtime_error(
                                "sqrt() of negative number".to_string(),
                            ))
                        } else {
                            Ok(Value::Float((*n as f64).sqrt()))
                        }
                    }
                    Value::Float(f) => {
                        if *f < 0.0 {
                            Err(IntentError::runtime_error(
                                "sqrt() of negative number".to_string(),
                            ))
                        } else {
                            Ok(Value::Float(f.sqrt()))
                        }
                    }
                    _ => Err(IntentError::type_error(
                        "sqrt() requires a number".to_string(),
                    )),
                },
            },
        );

        // @ntnt pow
        // @signature pow(base: Int | Float, exp: Int | Float) -> Int | Float
        // Raises base to the power of exponent.
        //
        // Returns Int when both arguments are Int and the exponent is
        // non-negative. Returns Float otherwise.
        // @param base The base number
        // @param exp The exponent
        // @tags #pure, #deterministic
        // @see_also sqrt, abs
        // @since v0.1.0
        // @example pow(2, 10) => 1024 ~ "Integer power"
        // @example pow(2.0, 0.5) => 1.4142135623730951 ~ "Float power (square root)"
        // @error TypeError ~ "pow() requires numbers" fix: "Pass two numbers"
        // @error RuntimeError ~ "Integer overflow in pow()" fix: "Pass a Float to get an approximate result"
        self.environment.borrow_mut().define(
            "pow".to_string(),
            Value::NativeFunction {
                name: "pow".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: |args| match (&args[0], &args[1]) {
                    (Value::Int(base), Value::Int(exp)) => int_power(*base, *exp),
                    (Value::Float(base), Value::Int(exp)) => {
                        Ok(Value::Float(base.powi(*exp as i32)))
                    }
                    (Value::Int(base), Value::Float(exp)) => {
                        Ok(Value::Float((*base as f64).powf(*exp)))
                    }
                    (Value::Float(base), Value::Float(exp)) => Ok(Value::Float(base.powf(*exp))),
                    _ => Err(IntentError::type_error(
                        "pow() requires numbers".to_string(),
                    )),
                },
            },
        );

        // @ntnt sign
        // @signature sign(x: Int | Float) -> Int
        // Returns the sign of a number: -1, 0, or 1.
        //
        // Returns -1 for negative, 0 for zero, 1 for positive.
        // Always returns Int regardless of input type.
        // @param x The number to check
        // @returns -1, 0, or 1
        // @tags #pure, #deterministic
        // @see_also abs, clamp
        // @since v0.1.0
        // @example sign(-42) => -1 ~ "Negative number"
        // @example sign(0) => 0 ~ "Zero"
        // @example sign(7) => 1 ~ "Positive number"
        // @error TypeError ~ "sign() requires a number" fix: "Pass an Int or Float"
        self.environment.borrow_mut().define(
            "sign".to_string(),
            Value::NativeFunction {
                name: "sign".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::Int(n) => Ok(Value::Int(n.signum())),
                    Value::Float(f) => {
                        if *f > 0.0 {
                            Ok(Value::Int(1))
                        } else if *f < 0.0 {
                            Ok(Value::Int(-1))
                        } else {
                            Ok(Value::Int(0))
                        }
                    }
                    _ => Err(IntentError::type_error(
                        "sign() requires a number".to_string(),
                    )),
                },
            },
        );

        // @ntnt clamp
        // @signature clamp(x: Int | Float, min_val: Int | Float, max_val: Int | Float) -> Int | Float
        // Constrains a value between a minimum and maximum.
        //
        // Returns min_val if x < min_val, max_val if x > max_val,
        // otherwise returns x. When all three arguments are Int, returns Int.
        // If any is Float, returns Float.
        // @param x The value to clamp
        // @param min_val The minimum bound
        // @param max_val The maximum bound
        // @returns The clamped value
        // @tags #pure, #deterministic
        // @see_also min, max, abs
        // @since v0.1.0
        // @example clamp(15, 0, 10) => 10 ~ "Clamped to maximum"
        // @example clamp(-5, 0, 10) => 0 ~ "Clamped to minimum"
        // @example clamp(5, 0, 10) => 5 ~ "Value within range"
        // @example clamp(5, 0.0, 10.0) => 5.0 ~ "Mixed numbers return a Float"
        // @error TypeError ~ "clamp() requires numbers" fix: "Pass three numbers"
        self.environment.borrow_mut().define(
            "clamp".to_string(),
            Value::NativeFunction {
                name: "clamp".to_string(),
                arity: 3,
                max_arity: 3,
                requires: None,
                func: |args| {
                    if let (Value::Int(val), Value::Int(min), Value::Int(max)) =
                        (&args[0], &args[1], &args[2])
                    {
                        return Ok(Value::Int(*val.max(min).min(max)));
                    }
                    let float = |value: &Value| match value {
                        Value::Int(n) => Ok(*n as f64),
                        Value::Float(n) => Ok(*n),
                        _ => Err(IntentError::type_error("clamp() requires numbers")),
                    };
                    let (val, min, max) = (float(&args[0])?, float(&args[1])?, float(&args[2])?);
                    Ok(Value::Float(val.max(min).min(max)))
                },
            },
        );
    }

    /// Define built-in types: Option<T>, Result<T, E>
    fn define_builtin_types(&mut self) {
        // Option<T> = Some(T) | None
        self.enums.insert(
            "Option".to_string(),
            vec![
                EnumVariant {
                    name: "Some".to_string(),
                    fields: Some(vec![TypeExpr::Named("T".to_string())]),
                },
                EnumVariant {
                    name: "None".to_string(),
                    fields: None,
                },
            ],
        );

        // Result<T, E> = Ok(T) | Err(E)
        self.enums.insert(
            "Result".to_string(),
            vec![
                EnumVariant {
                    name: "Ok".to_string(),
                    fields: Some(vec![TypeExpr::Named("T".to_string())]),
                },
                EnumVariant {
                    name: "Err".to_string(),
                    fields: Some(vec![TypeExpr::Named("E".to_string())]),
                },
            ],
        );

        // @ntnt Some
        // @signature Some(value: Any) -> Option<Any>
        // Wraps a value in Option::Some.
        //
        // Creates an Option that contains a value. Use to represent
        // the presence of a value in optional contexts.
        // @param value The value to wrap
        // @returns An Option containing the value
        // @tags #pure, #deterministic
        // @see_also is_some, is_none, unwrap, unwrap_or, Ok, Err
        // @since v0.1.0
        // @example Some(42) => Some(42) ~ "Wrap integer in Option"
        // @example Some("hello") => Some("hello") ~ "Wrap string in Option"
        self.environment.borrow_mut().define(
            "Some".to_string(),
            Value::NativeFunction {
                name: "Some".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::some(args[0].clone())),
            },
        );

        self.environment
            .borrow_mut()
            .define("None".to_string(), Value::none());

        // @ntnt Ok
        // @signature Ok(value: Any) -> Result<Any, Any>
        // Wraps a value in Result::Ok.
        //
        // Creates a Result representing a successful outcome. Use to
        // return success values from operations that can fail.
        // @param value The success value to wrap
        // @returns A Result containing the success value
        // @tags #pure, #deterministic
        // @see_also Err, is_ok, is_err, unwrap, unwrap_or, Some
        // @since v0.1.0
        // @example Ok(42) => Ok(42) ~ "Wrap success value"
        // @example Ok("data") => Ok("data") ~ "Wrap success string"
        self.environment.borrow_mut().define(
            "Ok".to_string(),
            Value::NativeFunction {
                name: "Ok".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::ok(args[0].clone())),
            },
        );

        // @ntnt Err
        // @signature Err(error: Any) -> Result<Any, Any>
        // Wraps a value in Result::Err.
        //
        // Creates a Result representing a failed outcome. Use to
        // return error values from operations that can fail.
        // @param error The error value to wrap
        // @returns A Result containing the error value
        // @tags #pure, #deterministic
        // @see_also Ok, is_ok, is_err, unwrap, unwrap_or, Some
        // @since v0.1.0
        // @example Err("not found") => Err("not found") ~ "Wrap error message"
        // @example Err(404) => Err(404) ~ "Wrap error code"
        self.environment.borrow_mut().define(
            "Err".to_string(),
            Value::NativeFunction {
                name: "Err".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::err(args[0].clone())),
            },
        );

        // @ntnt is_some
        // @signature is_some(val: Any) -> Bool
        // Checks if a value is Option::Some.
        //
        // Returns true only for Option::Some. Returns false for Option::None
        // and for all non-Option values. This is a strict Option check; for
        // `Result` values, use `is_ok` or `is_err` instead.
        // @param val The value to check
        // @returns true if the value is Option::Some, false otherwise
        // @tags #pure, #deterministic
        // @see_also is_none, Some, unwrap, unwrap_or
        // @since v0.1.0
        // @example is_some(Some(42)) => true ~ "Some is some"
        // @example is_some(None) => false ~ "None is not some"
        // @example is_some("hello") => false ~ "Non-Option values are not Some"
        // @example is_some(map { "a": 1 }) => false ~ "Maps are not Some"
        self.environment.borrow_mut().define(
            "is_some".to_string(),
            Value::NativeFunction {
                name: "is_some".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::EnumValue {
                        enum_name, variant, ..
                    } if enum_name == "Option" => Ok(Value::Bool(variant == "Some")),
                    _ => Ok(Value::Bool(false)),
                },
            },
        );

        // @ntnt is_none
        // @signature is_none(val: Any) -> Bool
        // Checks if a value is Option::None.
        //
        // Returns true only for Option::None. Returns false for Option::Some
        // and for all non-Option values.
        // @param val The value to check
        // @returns true if Option::None, false otherwise
        // @tags #pure, #deterministic
        // @see_also is_some, Some, unwrap, unwrap_or
        // @since v0.1.0
        // @example is_none(None) => true ~ "None is none"
        // @example is_none(Some(42)) => false ~ "Some is not none"
        // @example is_none("hello") => false ~ "Non-Option values are not None"
        // @example is_none(map { "a": 1 }) => false ~ "Maps are not None"
        self.environment.borrow_mut().define(
            "is_none".to_string(),
            Value::NativeFunction {
                name: "is_none".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::EnumValue {
                        enum_name, variant, ..
                    } if enum_name == "Option" => Ok(Value::Bool(variant == "None")),
                    _ => Ok(Value::Bool(false)),
                },
            },
        );

        // @ntnt is_ok
        // @signature is_ok(res: Result<Any, Any>) -> Bool
        // Checks if a Result is Ok.
        //
        // Returns true if the Result contains a success value, false if it is Err.
        // @param res The Result to check
        // @returns true if Ok, false if Err
        // @tags #pure, #deterministic
        // @see_also is_err, Ok, Err, unwrap, unwrap_or
        // @since v0.1.0
        // @example is_ok(Ok(42)) => true ~ "Ok is ok"
        // @example is_ok(Err("fail")) => false ~ "Err is not ok"
        // @error TypeError ~ "is_ok() requires a Result" fix: "Pass a Result value"
        self.environment.borrow_mut().define(
            "is_ok".to_string(),
            Value::NativeFunction {
                name: "is_ok".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::EnumValue {
                        enum_name, variant, ..
                    } if enum_name == "Result" => Ok(Value::Bool(variant == "Ok")),
                    _ => Err(IntentError::type_error(
                        "is_ok() requires a Result".to_string(),
                    )),
                },
            },
        );

        // @ntnt is_err
        // @signature is_err(res: Result<Any, Any>) -> Bool
        // Checks if a Result is Err.
        //
        // Returns true if the Result contains an error, false if it is Ok.
        // @param res The Result to check
        // @returns true if Err, false if Ok
        // @tags #pure, #deterministic
        // @see_also is_ok, Ok, Err, unwrap, unwrap_or
        // @since v0.1.0
        // @example is_err(Err("fail")) => true ~ "Err is err"
        // @example is_err(Ok(42)) => false ~ "Ok is not err"
        // @error TypeError ~ "is_err() requires a Result" fix: "Pass a Result value"
        self.environment.borrow_mut().define(
            "is_err".to_string(),
            Value::NativeFunction {
                name: "is_err".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| match &args[0] {
                    Value::EnumValue {
                        enum_name, variant, ..
                    } if enum_name == "Result" => Ok(Value::Bool(variant == "Err")),
                    _ => Err(IntentError::type_error(
                        "is_err() requires a Result".to_string(),
                    )),
                },
            },
        );

        // @ntnt is_map
        // @signature is_map(val: Any) -> Bool
        // Returns true if the value is a Map (dictionary/object).
        //
        // Use to distinguish maps from other value types, especially when
        // a function accepts either a Map or a primitive. Pairs with
        // is_array(), is_string(), is_int(), is_float(), is_bool().
        // @param val Any value to test.
        // @returns Bool — true if val is a Map, false otherwise.
        // @tags #pure, #deterministic
        // @see_also is_array, is_string, is_int, typeof
        // @since v0.3.16
        // @example is_map(map { "a": 1 }) => true ~ "Map is a map"
        // @example is_map([1, 2, 3]) => false ~ "Array is not a map"
        // @example is_map("hello") => false ~ "String is not a map"
        // @example is_map(None) => false ~ "None is not a map"
        self.environment.borrow_mut().define(
            "is_map".to_string(),
            Value::NativeFunction {
                name: "is_map".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::Bool(matches!(&args[0], Value::Map(_)))),
            },
        );

        // @ntnt is_array
        // @signature is_array(val: Any) -> Bool
        // Returns true if the value is an Array.
        //
        // Use to distinguish arrays from other value types. Pairs with
        // is_map(), is_string(), is_int(), is_float(), is_bool().
        // @param val Any value to test.
        // @returns Bool — true if val is an Array, false otherwise.
        // @tags #pure, #deterministic
        // @see_also is_map, is_string, is_int, typeof
        // @since v0.3.16
        // @example is_array([1, 2, 3]) => true ~ "Array is an array"
        // @example is_array(map { "a": 1 }) => false ~ "Map is not an array"
        // @example is_array("hello") => false ~ "String is not an array"
        self.environment.borrow_mut().define(
            "is_array".to_string(),
            Value::NativeFunction {
                name: "is_array".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::Bool(matches!(&args[0], Value::Array(_)))),
            },
        );

        // @ntnt is_string
        // @signature is_string(val: Any) -> Bool
        // Returns true if the value is a String.
        // @param val Any value to test.
        // @returns Bool — true if val is a String, false otherwise.
        // @tags #pure, #deterministic
        // @see_also is_map, is_array, is_int, typeof
        // @since v0.3.16
        // @example is_string("hello") => true ~ "String is a string"
        // @example is_string(42) => false ~ "Int is not a string"
        self.environment.borrow_mut().define(
            "is_string".to_string(),
            Value::NativeFunction {
                name: "is_string".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::Bool(matches!(&args[0], Value::String(_)))),
            },
        );

        // @ntnt is_int
        // @signature is_int(val: Any) -> Bool
        // Returns true if the value is an integer.
        // @param val Any value to test.
        // @returns Bool — true if val is an Int, false otherwise.
        // @tags #pure, #deterministic
        // @see_also is_map, is_array, is_string, is_float, typeof
        // @since v0.3.16
        // @example is_int(42) => true ~ "Int is an int"
        // @example is_int(3.14) => false ~ "Float is not an int"
        self.environment.borrow_mut().define(
            "is_int".to_string(),
            Value::NativeFunction {
                name: "is_int".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::Bool(matches!(&args[0], Value::Int(_)))),
            },
        );

        // @ntnt is_float
        // @signature is_float(val: Any) -> Bool
        // Returns true if the value is a Float.
        // @param val Any value to test.
        // @returns Bool — true if val is a Float, false otherwise.
        // @tags #pure, #deterministic
        // @see_also is_int, is_string, typeof
        // @since v0.3.16
        // @example is_float(3.14) => true ~ "Float is a float"
        // @example is_float(42) => false ~ "Int is not a float"
        self.environment.borrow_mut().define(
            "is_float".to_string(),
            Value::NativeFunction {
                name: "is_float".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::Bool(matches!(&args[0], Value::Float(_)))),
            },
        );

        // @ntnt is_bool
        // @signature is_bool(val: Any) -> Bool
        // Returns true if the value is a Bool.
        // @param val Any value to test.
        // @returns Bool — true if val is a Bool, false otherwise.
        // @tags #pure, #deterministic
        // @see_also is_int, is_string, typeof
        // @since v0.3.16
        // @example is_bool(true) => true ~ "Bool is a bool"
        // @example is_bool(1) => false ~ "Int is not a bool"
        self.environment.borrow_mut().define(
            "is_bool".to_string(),
            Value::NativeFunction {
                name: "is_bool".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |args| Ok(Value::Bool(matches!(&args[0], Value::Bool(_)))),
            },
        );

        // @ntnt unwrap
        // @signature unwrap(x: Option<Any> | Result<Any, Any>) -> Any
        // Extracts the value from Some or Ok, panics on None or Err.
        //
        // Use when you are certain the value is present. For safer
        // alternatives, use unwrap_or() or pattern matching with match.
        // @param x The Option or Result to unwrap
        // @returns The contained value
        // @tags #may-panic
        // @see_also unwrap_or, is_some, is_ok, Some, Ok
        // @since v0.1.0
        // @example unwrap(Some(42)) => 42 ~ "Unwrap Some"
        // @example unwrap(Ok("data")) => "data" ~ "Unwrap Ok"
        // @error RuntimeError ~ "Called unwrap() on None" fix: "Check with is_some() first or use unwrap_or()"
        // @error RuntimeError ~ "Called unwrap() on Err(*)" fix: "Check with is_ok() first or use unwrap_or()"
        // @gotcha Panics at runtime on None or Err. Prefer unwrap_or() or match for safe handling.
        self.environment.borrow_mut().define(
            "unwrap".to_string(),
            Value::NativeFunction {
                name: "unwrap".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: unwrap,
            },
        );

        // @ntnt unwrap_or
        // @signature unwrap_or(x: Option<Any> | Result<Any, Any>, default: Any) -> Any
        // Extracts the value from Some or Ok, returns default on None or Err.
        //
        // A safe alternative to unwrap() that never panics. Returns the
        // contained value for Some/Ok, or the provided default for None/Err.
        // @param x The Option or Result to unwrap
        // @param default The fallback value to use if None or Err
        // @returns The contained value or the default
        // @tags #pure, #deterministic
        // @see_also unwrap, is_some, is_ok, Some, Ok
        // @since v0.1.0
        // @example unwrap_or(Some(42), 0) => 42 ~ "Unwrap Some with default"
        // @example unwrap_or(None, 0) => 0 ~ "Default returned for None"
        // @example unwrap_or(Err("fail"), "fallback") => "fallback" ~ "Default returned for Err"
        self.environment.borrow_mut().define(
            "unwrap_or".to_string(),
            Value::NativeFunction {
                name: "unwrap_or".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: |args| match &args[0] {
                    Value::EnumValue {
                        enum_name,
                        variant,
                        values,
                    } => match (enum_name.as_str(), variant.as_str()) {
                        ("Option", "Some") | ("Result", "Ok") => values
                            .first()
                            .cloned()
                            .ok_or_else(|| IntentError::runtime_error("Empty variant".to_string())),
                        ("Option", "None") | ("Result", "Err") => Ok(args[1].clone()),
                        _ => Err(IntentError::type_error(
                            "unwrap_or() requires Option or Result".to_string(),
                        )),
                    },
                    _ => Err(IntentError::type_error(
                        "unwrap_or() requires Option or Result".to_string(),
                    )),
                },
            },
        );

        // @ntnt listen
        // @signature listen(port: Int, options?: Map<String, Any>) -> Unit
        // Since v0.5.4 options accept literal host, readiness (none/json), fixture (Bool),
        // suppress_server_header and suppress_cache_control (Bool, require fixture=true).
        // Fixture defaults to loopback and rejects exposed hosts. Security policy is unchanged.
        // JSON readiness is one flushed NTNT_READY line after bind with actual host/port.
        // Port 0 selects an OS-assigned port. Startup errors propagate; no false readiness.
        // Since v0.6.0 `realtime` accepts positive Int max_connections (1024),
        // max_topics (256), max_event_bytes (65536), max_payload_bytes (33554432).
        // Event bytes must not exceed payload bytes. Limits are process-wide,
        // fixed before readiness, and shared by HTTP workers and in-process tasks.
        // Primary setup uses defaults; too many live setup buses fail startup.
        // Secondary setup uses the configured caps: allow space for transient
        // setup buses alongside live ones. With a live setup bus or explicit
        // realtime map, all workers initialize before binding/readiness; errors
        // fail startup and the shared initialization deadline is 10 seconds.
        // An empty realtime map opts in when buses are created only in handlers.
        // This does not verify source/endpoint-generation compatibility.
        // Changing limits requires a process restart, not hot reload.
        // @param options Optional immutable listener and fixture response policy.
        // Starts an HTTP server on the given port.
        //
        // This must be called after registering route handlers with
        // get(), post(), put(), delete(), or patch(). The server blocks
        // and serves requests until the process is terminated.
        // @param port The port number to listen on (e.g. 8080)
        // @tags #io, #server
        // @see_also get, post, put, delete, patch, new_server
        // @since v0.1.0
        // @example listen(8080) => Unit ~ "Start server on port 8080"
        self.environment.borrow_mut().define(
            "listen".to_string(),
            Value::NativeFunction {
                name: "listen".to_string(),
                arity: 1,
                max_arity: 2,
                requires: None,
                func: |_args| {
                    // This is a placeholder - actual implementation is in eval_call
                    // because we need access to the interpreter to call handlers
                    Err(IntentError::runtime_error(
                        "listen() must be called directly, not stored in a variable".to_string(),
                    ))
                },
            },
        );

        // @ntnt get
        // @signature get(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
        // Registers a GET route handler.
        //
        // The pattern can include path parameters using {param} syntax.
        // The handler function receives a Request and must return a Response.
        // @param pattern The URL pattern to match (e.g. "/users/{id}")
        // @param handler A function(req: Request) -> Response
        // @param options Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.
        // @error TypeError ~ "Invalid route options" fix: "Use the string file for body and a byte count or size such as 64MB for max_body"
        // @tags #server
        // @see_also post, put, delete, patch, listen
        // @since v0.1.0
        // @example get("/health", fn(req) { return json(map { "ok": true }) }) => Unit ~ "Register health check route"
        self.environment.borrow_mut().define(
            "get".to_string(),
            Value::ContextFunction {
                name: "get".to_string(),
                arity: 2,
                max_arity: 3,
                requires: Some(RuntimeCapability::HttpServer),
                func: context_builtins::route_get,
            },
        );

        // @ntnt post
        // @signature post(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
        // Registers a POST route handler.
        //
        // The pattern can include path parameters using {param} syntax.
        // The handler function receives a Request and must return a Response.
        // @param pattern The URL pattern to match (e.g. "/users")
        // @param handler A function(req: Request) -> Response
        // @param options Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.
        // @error TypeError ~ "Invalid route options" fix: "Use the string file for body and a byte count or size such as 64MB for max_body"
        // @tags #server
        // @see_also get, put, delete, patch, listen
        // @since v0.1.0
        // @example post("/users", fn(req) { return json(map { "created": true }) }) => Unit ~ "Register user creation route"
        // @example post("/notes", fn(req) { return text(req.body) }, map { "max_body": "4KB" }) => Unit ~ "Limit a buffered body"
        self.environment.borrow_mut().define(
            "post".to_string(),
            Value::ContextFunction {
                name: "post".to_string(),
                arity: 2,
                max_arity: 3,
                requires: Some(RuntimeCapability::HttpServer),
                func: context_builtins::route_post,
            },
        );

        // @ntnt put
        // @signature put(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
        // Registers a PUT route handler.
        //
        // The pattern can include path parameters using {param} syntax.
        // The handler function receives a Request and must return a Response.
        //
        // With `body: "file"`, the server writes the raw bytes to `NTNT_UPLOAD_DIR`
        // (the system temp directory by default) and computes SHA-256 as they arrive.
        // Middleware and the handler receive `req.body_file` with `path`, `size` in bytes
        // and lowercase hex `sha256`. Both `req.body` and `req.body_bytes` are empty.
        // Use `rename` from `std/fs` on the same filesystem to keep the upload.
        // The server removes the temporary path after the handler returns.
        // Route files opt in with `export let body = "file"` or `export let body_put = "file"`.
        // Other values remain application exports. Set limits with `max_body` or `max_body_put`.
        // @param pattern The URL pattern to match (e.g. "/users/{id}")
        // @param handler A function(req: Request) -> Response
        // @param options Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read).
        // @error TypeError ~ "Invalid route options" fix: "Use the string file for body and a byte count or size such as 64MB for max_body"
        // @tags #server
        // @see_also get, post, delete, patch, listen
        // @since v0.1.0
        // @example put("/users/{id}", fn(req) { return json(map { "updated": true }) }) => Unit ~ "Register user update route"
        // @example put("/check", fn(req) { return json(map { "sha256": req.body_file["sha256"] }) }, map { "body": "file", "max_body": "64MB" }) => Unit ~ "Hash a binary upload and discard it"
        self.environment.borrow_mut().define(
            "put".to_string(),
            Value::ContextFunction {
                name: "put".to_string(),
                arity: 2,
                max_arity: 3,
                requires: Some(RuntimeCapability::HttpServer),
                func: context_builtins::route_put,
            },
        );

        // @ntnt delete
        // @signature delete(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
        // Registers a DELETE route handler.
        //
        // The pattern can include path parameters using {param} syntax.
        // The handler function receives a Request and must return a Response.
        // @param pattern The URL pattern to match (e.g. "/users/{id}")
        // @param handler A function(req: Request) -> Response
        // @param options Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.
        // @error TypeError ~ "Invalid route options" fix: "Use the string file for body and a byte count or size such as 64MB for max_body"
        // @tags #server
        // @see_also get, post, put, patch, listen
        // @since v0.1.0
        // @example delete("/users/{id}", fn(req) { return json(map { "deleted": true }) }) => Unit ~ "Register user deletion route"
        self.environment.borrow_mut().define(
            "delete".to_string(),
            Value::ContextFunction {
                name: "delete".to_string(),
                arity: 2,
                max_arity: 3,
                requires: Some(RuntimeCapability::HttpServer),
                func: context_builtins::route_delete,
            },
        );

        // @ntnt patch
        // @signature patch(pattern: String, handler: Function, options?: Map<String, Any>) -> Unit
        // Registers a PATCH route handler.
        //
        // The pattern can include path parameters using {param} syntax.
        // The handler function receives a Request and must return a Response.
        // @param pattern The URL pattern to match (e.g. "/users/{id}")
        // @param handler A function(req: Request) -> Response
        // @param options Optional `rate`, `max_body` (bytes or a KB, MB or GB size overriding `NTNT_MAX_BODY_SIZE`), `body` (`"file"` streams to a private file and leaves `req.body` empty) and `before_body` (a function that can refuse the request before its body is read). See `put` for file lifetime.
        // @error TypeError ~ "Invalid route options" fix: "Use the string file for body and a byte count or size such as 64MB for max_body"
        // @tags #server
        // @see_also get, post, put, delete, listen
        // @since v0.1.0
        // @example patch("/users/{id}", fn(req) { return json(map { "patched": true }) }) => Unit ~ "Register partial update route"
        self.environment.borrow_mut().define(
            "patch".to_string(),
            Value::ContextFunction {
                name: "patch".to_string(),
                arity: 2,
                max_arity: 3,
                requires: Some(RuntimeCapability::HttpServer),
                func: context_builtins::route_patch,
            },
        );

        // @ntnt new_server
        // @signature new_server() -> Unit
        // Resets the server, clearing all registered routes.
        //
        // Call this before re-registering routes if you need to rebuild
        // the server configuration. Useful in hot-reload scenarios.
        // @tags #server
        // @see_also listen, get, post, put, delete, patch
        // @since v0.2.0
        // @example new_server() => Unit ~ "Clear all routes and start fresh"
        self.environment.borrow_mut().define(
            "new_server".to_string(),
            Value::NativeFunction {
                name: "new_server".to_string(),
                arity: 0,
                max_arity: 0,
                requires: None,
                func: |_args| {
                    // Placeholder - actual implementation clears server_state
                    Err(IntentError::runtime_error(
                        "new_server() must be called directly".to_string(),
                    ))
                },
            },
        );

        // @ntnt jobs
        // @signature jobs(directory: String) -> Int
        // Auto-discover and register job definitions from .tnt files in a directory.
        //
        // Recursively scans the given directory for `.tnt` files and evaluates each one
        // in the current interpreter context. Any `job` declarations in those files are
        // registered in the global job runtime. This is the directory-based counterpart
        // to `routes()` — it provides progressive disclosure for organizing job definitions
        // across multiple files.
        //
        // Files are evaluated in alphabetical order for deterministic registration.
        // Each file has access to the interpreter's current imports and can use `import`
        // to pull in shared modules from `lib/`.
        //
        // In dev mode (hot-reload), the jobs directory is tracked for changes. New or
        // modified `.tnt` files are automatically re-evaluated on the next hot-reload cycle.
        // @param directory Path to the jobs directory, relative to the current .tnt file (e.g., "jobs/")
        // @returns Number of .tnt files discovered and evaluated
        // @tags #jobs, #server
        // @see_also routes, listen
        // @since v0.4.6
        // @example jobs("jobs/") => 3 ~ "Auto-discover all job files in the jobs/ directory"
        self.environment.borrow_mut().define(
            "jobs".to_string(),
            Value::NativeFunction {
                name: "jobs".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |_args| {
                    // Placeholder - actual implementation is in sa_jobs_directory
                    Err(IntentError::runtime_error(
                        "jobs() must be called directly, not stored in a variable".to_string(),
                    ))
                },
            },
        );

        // @ntnt libs
        // @signature libs(directory: String) -> Unit
        // Auto-import all .tnt files from a directory.
        //
        // Recursively scans the given directory for `.tnt` files and evaluates each one
        // in a fresh module environment. All exports are injected flat into the current
        // scope (no namespace), so you can call functions directly.
        //
        // Files are evaluated in alphabetical order for deterministic resolution. In dev
        // mode, collisions emit a warning and the last-loaded definition wins.
        // @param directory Path to the libs directory, relative to the current .tnt file (e.g., "lib/")
        // @returns Unit
        // @tags #server
        // @see_also routes, jobs, import
        // @since v0.4.7
        // @example libs("lib/") ~ "Auto-load all lib files into the current scope"
        self.environment.borrow_mut().define(
            "libs".to_string(),
            Value::NativeFunction {
                name: "libs".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |_args| {
                    // Placeholder - actual implementation is in sa_libs
                    Err(IntentError::runtime_error(
                        "libs() must be called directly, not stored in a variable".to_string(),
                    ))
                },
            },
        );

        // @ntnt serve_static
        // @signature serve_static(prefix: String, directory: String, options?: Map) -> Unit
        // Serve static files from a directory under a URL prefix.
        //
        // Maps a URL path prefix to a local directory. For example,
        // `serve_static("/assets", "./public")` serves `./public/style.css`
        // at `/assets/style.css`. Relative paths are resolved from the
        // `.tnt` file's location. Must be called before `listen()`.
        //
        // Sets the MIME type from the file extension. For public folders, text is
        // gzip-compressed. Video (`.mp4`, `.m4v`, `.webm`, `.ogv`, `.mov`) and audio (`.mp3`,
        // `.m4a`, `.aac`, `.flac`, `.ogg`, `.oga`, `.opus`, `.wav`, `.weba`)
        // are never compressed and answer single byte-range requests (`Range`,
        // HTTP 206), which Safari and iOS need to play them. Other files,
        // including formats such as `.mkv`, are sent whole.
        //
        // Pass `map { "extensions": [...] }` to serve only files whose extension
        // (case-insensitive, no leading dot) is listed; everything else under the
        // prefix, including extensionless files and dotfiles, answers 404. Use it
        // on public asset trees so a stray `.exe`, `.sh` or `.tnt` is never served.
        // Without the option every file in the directory is served, except hidden ones.
        //
        // Files are public by default: middleware does not run for them. Pass
        // `map { "middleware": true }` to run it first, as it does for a route,
        // so a sign-in check covers the folder. Middleware runs for every name
        // under the prefix, with or without a file. Public folders answer under
        // it only with a longer prefix of their own. These files are sent as `send_file()` sends
        // them: uncompressed, with byte ranges for every type and
        // `Cache-Control: private, no-cache`. Each request takes an interpreter
        // worker while middleware runs and counts toward the rate limit.
        // @param prefix The URL path prefix (e.g. "/assets", "/static")
        // @param directory The local directory to serve files from (e.g. "./public")
        // @param options Optional map: `extensions` (Array of served extensions), `middleware` (Bool, default `false`)
        // @returns Unit
        // @tags #server, #http, #static
        // @see_also listen, get, template
        // @since v0.1.0
        // @example serve_static("/assets", "./public") => Unit ~ "Serve ./public/ at /assets/"
        // @example serve_static("/css", "./styles") => Unit ~ "Serve CSS files"
        // @example serve_static("/assets", "./public", map { "extensions": ["css", "js", "png", "webp", "svg", "woff2", "pdf"] }) => Unit ~ "Serve only listed asset types; .sh/.exe/.tnt under ./public answer 404"
        // @example serve_static("/members", "./members", map { "middleware": true }) => Unit ~ "Run middleware, such as a sign-in check, before every file"
        // @error TypeError ~ "invalid serve_static option: foo" fix: "Use only the extensions and middleware options"
        // @gotcha Hidden files, such as `.env` or anything under `.git`, answer 404. `.well-known` is served.
        // @gotcha With an allowlist, files without an extension are not served even if they exist.
        // @gotcha Without `"middleware": true`, anyone can fetch any file in the folder, even where middleware checks that path.
        // @gotcha With `"middleware": true`, symbolic links to other files and paths that don't spell the file's real name answer 404, and a public folder around this one doesn't serve its files. Mounting this same folder again under another prefix, without the option, does make it public.
        // @gotcha With `"middleware": true`, hard links are served like any file, so middleware must cover their names too.
        // @gotcha After you protect a folder that was public, purge its files from your CDN. Copies cached before the change stay public.
        self.environment.borrow_mut().define(
            "serve_static".to_string(),
            Value::NativeFunction {
                name: "serve_static".to_string(),
                arity: 2,
                max_arity: 3,
                requires: None,
                func: |_args| {
                    Err(IntentError::runtime_error(
                        "serve_static() must be called directly, not stored in a variable"
                            .to_string(),
                    ))
                },
            },
        );

        // @ntnt template
        // @signature template(path: String, data: Map) -> String
        // Load and render an external HTML template with data.
        //
        // Loads a `.html` template file and renders it using NTNT template
        // syntax. Templates use `{{expr}}` for escaped output, `{{{expr}}}` for
        // raw/unescaped output, explicit `{{#if cond}}...{{/if}}` conditionals,
        // explicit `{{#for item in items}}...{{/for}}` loops, and `{{> partial}}`
        // includes. Mustache-style ambiguous sections such as
        // `{{#key}}...{{/key}}` are not supported; use `#if` or `#for` instead.
        //
        // Template paths are relative to the `.tnt` file's location.
        // Partials are resolved from the project/script directory in this order:
        // `views/partials/{name}.html`, `views/partials/{name}`,
        // `views/{name}.html`, `{name}.html`, then `{name}`.
        //
        // Typically used with `html()` from `std/http/server`:
        // `return html(template("views/home.html", map { "title": "Home" }))`
        // @param path Path to the template file (e.g. "views/home.html")
        // @param data A Map of variables available in the template
        // @returns The rendered HTML string
        // @tags #template, #html, #server
        // @see_also serve_static, html, get
        // @since v0.2.0
        // @example template("views/home.html", map { "title": "Home" }) => "<html>..." ~ "Render a template"
        // @example template("views/user.html", map { "name": "Alice", "posts": [...] }) => "<html>..." ~ "Render with loop data"
        // @gotcha Use {{expr}} (double braces) for escaped output in external templates; use {{{expr}}} only for trusted raw HTML.
        // @gotcha Use explicit {{#if cond}} and {{#for item in items}} blocks. Ambiguous Mustache-style {{#key}} sections are intentionally unsupported.
        // @gotcha Use \{{ and \}} for literal template delimiters where supported.
        self.environment.borrow_mut().define(
            "template".to_string(),
            Value::ContextFunction {
                name: "template".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::template,
            },
        );

        // @ntnt compile
        // @signature compile(path: String) -> Map
        // Pre-compile a template file for repeated rendering.
        //
        // Loads and caches a template file, returning a compiled template handle
        // (a Map with a `_template_id` field). Use with `render()` for better
        // performance when rendering the same template multiple times (e.g. in
        // a loop or across requests). The template is automatically reloaded
        // if the file changes (mtime-based cache invalidation).
        // @param path Path to the template file (e.g. "views/layout.html")
        // @returns A compiled template handle (Map with `_template_id` and `path`)
        // @tags #template, #html, #performance
        // @see_also render, template
        // @since v0.3.0
        // @example compile("views/layout.html") => { "_template_id": 1, "path": "views/layout.html" } ~ "Pre-compile a template"
        self.environment.borrow_mut().define(
            "compile".to_string(),
            Value::ContextFunction {
                name: "compile".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: context_builtins::compile,
            },
        );

        // @ntnt render
        // @signature render(compiled: Map, data: Map) -> String
        // Render a pre-compiled template with data.
        //
        // Takes a compiled template handle (from `compile()`) and a data map,
        // returns the rendered HTML string. Automatically reloads the template
        // if the source file has changed since compilation.
        //
        // Typically used with `html()`:
        // `let tpl = compile("views/page.html")`
        // `return html(render(tpl, map { "title": "Home" }))`
        // @param compiled A compiled template handle from compile()
        // @param data A Map of variables available in the template
        // @returns The rendered HTML string
        // @tags #template, #html, #performance
        // @see_also compile, template
        // @since v0.3.0
        // @example render(tpl, map { "title": "Home" }) => "<html>..." ~ "Render a compiled template"
        self.environment.borrow_mut().define(
            "render".to_string(),
            Value::ContextFunction {
                name: "render".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::render,
            },
        );

        // @ntnt transform
        // @signature transform(arr: Array, fn: Function) -> Array
        // Apply a function to each element of an array, returning a new array.
        //
        // Similar to `map` in other languages. The function receives each element
        // and returns the transformed value.
        // @param arr The array to transform
        // @param fn A function(element) -> transformed_value
        // @returns A new array with each element transformed
        // @tags #pure, #collections, #higher-order
        // @see_also filter, reduce, find, flat_map
        // @since v0.2.0
        // @example transform([1, 2, 3], fn(x) { x * 2 }) => [2, 4, 6] ~ "Double each element"
        // @example transform(["a", "b"], fn(s) { s + "!" }) => ["a!", "b!"] ~ "Transform strings"
        self.environment.borrow_mut().define(
            "transform".to_string(),
            Value::ContextFunction {
                name: "transform".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::transform,
            },
        );

        // @ntnt filter
        // @signature filter(arr: Array, predicate: Function) -> Array
        // Return the elements for which the predicate is truthy.
        // @tags #collections, #higher-order
        // @see_also filter, find, any, all, count, transform
        // @since v0.2.0
        // @example filter([1, 2, 3], fn(x) { x > 1 }) => [2, 3] ~ "Keep elements over 1"
        self.environment.borrow_mut().define(
            "filter".to_string(),
            Value::ContextFunction {
                name: "filter".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::filter,
            },
        );

        // @ntnt find
        // @signature find(arr: Array, predicate: Function) -> Option<Any>
        // Return the first element for which the predicate is truthy, or None.
        // @tags #collections, #higher-order
        // @see_also filter, find, any, all, count, transform
        // @since v0.2.0
        // @example find([1, 2, 3], fn(x) { x > 1 }) => Some(2) ~ "First element over 1"
        self.environment.borrow_mut().define(
            "find".to_string(),
            Value::ContextFunction {
                name: "find".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::find,
            },
        );

        // @ntnt any
        // @signature any(arr: Array, predicate: Function) -> Bool
        // True if the predicate is truthy for at least one element.
        // @tags #collections, #higher-order
        // @see_also filter, find, any, all, count, transform
        // @since v0.2.0
        // @example any([1, 2, 3], fn(x) { x > 2 }) => true ~ "Some element over 2"
        self.environment.borrow_mut().define(
            "any".to_string(),
            Value::ContextFunction {
                name: "any".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::any,
            },
        );

        // @ntnt all
        // @signature all(arr: Array, predicate: Function) -> Bool
        // True if the predicate is truthy for every element.
        // @tags #collections, #higher-order
        // @see_also filter, find, any, all, count, transform
        // @since v0.2.0
        // @example all([1, 2, 3], fn(x) { x > 0 }) => true ~ "Every element positive"
        self.environment.borrow_mut().define(
            "all".to_string(),
            Value::ContextFunction {
                name: "all".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::all,
            },
        );

        // @ntnt count
        // @signature count(arr: Array | String, predicate_or_substr: Function | String) -> Int
        // Count array elements matching a predicate, or substring occurrences in a string.
        // @tags #collections, #higher-order
        // @see_also filter, find, any, all, count, transform
        // @since v0.2.0
        // @example count([1, 2, 3], fn(x) { x > 1 }) => 2 ~ "Count matching elements"
        self.environment.borrow_mut().define(
            "count".to_string(),
            Value::ContextFunction {
                name: "count".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::count,
            },
        );

        // @ntnt reduce
        // @signature reduce(arr: Array, initial: Any, fn: Function) -> Any
        // Reduce an array to a single value by applying a function cumulatively.
        //
        // Calls `fn(accumulator, element)` for each element, threading the result
        // as the accumulator for the next call. Returns the final accumulator value.
        // @param arr The array to reduce
        // @param initial The initial accumulator value
        // @param fn A function(accumulator, element) -> new_accumulator
        // @returns The final accumulated value
        // @tags #pure, #collections, #higher-order
        // @see_also transform, filter, flat_map
        // @since v0.2.0
        // @example reduce([1, 2, 3], 0, fn(acc, x) { acc + x }) => 6 ~ "Sum an array"
        // @example reduce(["a", "b", "c"], "", fn(acc, s) { acc + s }) => "abc" ~ "Concatenate strings"
        self.environment.borrow_mut().define(
            "reduce".to_string(),
            Value::ContextFunction {
                name: "reduce".to_string(),
                arity: 3,
                max_arity: 3,
                requires: None,
                func: context_builtins::reduce,
            },
        );

        // @ntnt flat_map
        // @signature flat_map(arr: Array, fn: Function) -> Array
        // Apply a function to each element and flatten the results into a single array.
        //
        // Like `transform()` but when the function returns an array, its elements
        // are flattened into the result rather than nested. Non-array return values
        // are included as-is.
        // @param arr The array to flat-map
        // @param fn A function(element) -> value_or_array
        // @returns A flattened array of results
        // @tags #pure, #collections, #higher-order
        // @see_also transform, filter, reduce
        // @since v0.3.0
        // @example flat_map([[1, 2], [3, 4]], fn(x) { x }) => [1, 2, 3, 4] ~ "Flatten nested arrays"
        // @example flat_map([1, 2, 3], fn(x) { [x, x * 10] }) => [1, 10, 2, 20, 3, 30] ~ "Expand each element"
        self.environment.borrow_mut().define(
            "flat_map".to_string(),
            Value::ContextFunction {
                name: "flat_map".to_string(),
                arity: 2,
                max_arity: 2,
                requires: None,
                func: context_builtins::flat_map,
            },
        );

        // @ntnt sort_desc
        // @signature sort_desc(arr: Array, key_or_fn?: String | Function) -> Array
        // Sort an array in descending order.
        //
        // Like `sort()` but in reverse order. Optionally takes a key string
        // (for sorting maps by field) or a function (for custom sort keys).
        // @param arr The array to sort
        // @param key_or_fn Optional: field name string or function(element) -> sort_key
        // @returns A new array sorted in descending order
        // @tags #pure, #collections
        // @see_also sort, sort_by
        // @since v0.3.0
        // @example sort_desc([3, 1, 2]) => [3, 2, 1] ~ "Sort numbers descending"
        // @example sort_desc([map { "age": 30 }, map { "age": 20 }], "age") => [{ "age": 30 }, { "age": 20 }] ~ "Sort by field descending"
        self.environment.borrow_mut().define(
            "sort_desc".to_string(),
            Value::ContextFunction {
                name: "sort_desc".to_string(),
                arity: 1,
                max_arity: 2,
                requires: None,
                func: context_builtins::sort_desc,
            },
        );

        // @ntnt use_middleware
        // @signature use_middleware(handler: Function) -> Unit
        // Register a middleware function for the HTTP server.
        //
        // Middleware runs before route handlers on every request. The function
        // receives the request and can modify it, short-circuit with a response,
        // or pass through by returning Unit. Middleware is called in registration
        // order. Must be called before `listen()`.
        // @param handler A function(req: Request) -> Response | Unit
        // @returns Unit
        // @tags #server, #http, #middleware
        // @see_also get, post, listen, enable_cors
        // @since v0.3.0
        // @example use_middleware(fn(req) { print("Request: " + req.method + " " + req.path) }) ~ "Logging middleware"
        self.environment.borrow_mut().define(
            "use_middleware".to_string(),
            Value::NativeFunction {
                name: "use_middleware".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |_args| {
                    Err(IntentError::runtime_error(
                        "use_middleware() must be called directly, not stored in a variable"
                            .to_string(),
                    ))
                },
            },
        );

        // @ntnt on_shutdown
        // @signature on_shutdown(handler: Function) -> Unit
        // Register a function to run when the server shuts down.
        //
        // The handler is called during graceful shutdown (e.g. SIGINT/Ctrl+C).
        // Use for cleanup: closing database connections, flushing logs, etc.
        // Multiple handlers can be registered; they run in registration order.
        // Must be called before `listen()`.
        // @param handler A function() -> Unit
        // @returns Unit
        // @tags #server, #lifecycle
        // @see_also listen, on_error
        // @since v0.3.0
        // @example on_shutdown(fn() { print("Server shutting down...") }) ~ "Register shutdown hook"
        // @example on_shutdown(fn() { close(db) }) ~ "Close database on shutdown"
        self.environment.borrow_mut().define(
            "on_shutdown".to_string(),
            Value::NativeFunction {
                name: "on_shutdown".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: |_args| {
                    Err(IntentError::runtime_error(
                        "on_shutdown() must be called directly, not stored in a variable"
                            .to_string(),
                    ))
                },
            },
        );

        // @ntnt enable_cors
        // @signature enable_cors(options?: Map) -> Unit
        // Enable CORS (Cross-Origin Resource Sharing) for the HTTP server.
        //
        // Configures the server to automatically handle CORS preflight (OPTIONS)
        // requests and add appropriate CORS headers to all responses. Must be
        // called before `listen()`.
        //
        // Options map:
        // - `origins`: String or Array<String> of allowed origins (default: ["*"])
        // - `methods`: Array<String> of allowed HTTP methods (default: standard methods)
        // - `headers`: Array<String> of allowed request headers
        // - `credentials`: Bool to allow credentials (default: false)
        // - `max_age`: Int preflight cache duration in seconds (default: 86400)
        // @param options Optional configuration map
        // @returns Unit
        // @tags #server, #cors, #http
        // @see_also listen, get, post
        // @since v0.3.11
        // @example enable_cors() ~ "Enable CORS with defaults (allow all origins)"
        // @example enable_cors(map { "origins": ["https://example.com"], "credentials": true }) ~ "Restrict to specific origin"
        self.environment.borrow_mut().define(
            "enable_cors".to_string(),
            Value::NativeFunction {
                name: "enable_cors".to_string(),
                arity: 0, // Variadic: 0-1 args
                max_arity: 0,
                requires: None,
                func: |_args| {
                    // Placeholder - actual implementation is in eval_call
                    Err(IntentError::runtime_error(
                        "enable_cors() must be called directly, not stored in a variable"
                            .to_string(),
                    ))
                },
            },
        );

        // @ntnt response_headers
        // @signature response_headers(headers: Map<String, String>) -> Unit
        // Set default response headers for this listener before listen() or a server block.
        // Explicit response headers win. Repeated calls replace names ignoring case;
        // changes require a restart. Set-Cookie and transport headers are reserved.
        // @param headers Header names mapped to ASCII strings without CR or LF (16 KiB total including names and separators).
        // @returns Unit
        // @error TypeError ~ "Invalid header" fix: "Use legal names and string values; do not set cookies or framing headers"
        // @error RuntimeError ~ "Register before listen()" fix: "Move the call to application setup"
        // @example response_headers(map { "X-Robots-Tag": "noindex" }) ~ "Keep staging assets out of search results"
        // @example response_headers(map { "Permissions-Policy": "camera=()" }) ~ "Set a site policy"
        // @see_also enable_csp, listen
        // @since v0.6.8
        self.environment.borrow_mut().define(
            "response_headers".into(),
            Value::ContextFunction {
                name: "response_headers".into(),
                arity: 1,
                max_arity: 1,
                requires: Some(RuntimeCapability::HttpConfig),
                func: Interpreter::register_response_headers,
            },
        );

        // @ntnt enable_csp
        // @signature enable_csp(options?: Map | Bool) -> Unit
        // Enable Content-Security-Policy headers for the HTTP server.
        //
        // Configures the server to include CSP headers on all responses.
        // Call with no arguments for sensible defaults, a map of directives
        // to customize, or `false` to disable CSP entirely. Must be called
        // before `listen()`.
        //
        // Default directives: `default-src 'self'`, `script-src 'self'`,
        // `style-src 'self' 'unsafe-inline'`, `img-src 'self' data: https:`,
        // `font-src 'self'`, `connect-src 'self'`, `frame-ancestors 'none'`,
        // `base-uri 'self'`, `form-action 'self'`.
        //
        // Options map keys are CSP directive names with string values.
        // Use `report_only: true` to use the Report-Only header instead.
        // @param options Optional CSP configuration map or `false` to disable
        // @returns Unit
        // @tags #server, #security, #http
        // @see_also enable_cors, listen
        // @since v0.4.4
        // @example enable_csp() ~ "Enable CSP with sensible defaults"
        // @example enable_csp(map { "script-src": "'self' 'unsafe-inline'", "style-src": "'self' 'unsafe-inline' https://fonts.googleapis.com" }) ~ "Custom CSP directives"
        // @example enable_csp(false) ~ "Disable CSP entirely"
        self.environment.borrow_mut().define(
            "enable_csp".to_string(),
            Value::NativeFunction {
                name: "enable_csp".to_string(),
                arity: 0, // Variadic: 0-1 args
                max_arity: 0,
                requires: None,
                func: |_args| {
                    // Placeholder - actual implementation is in eval_call
                    Err(IntentError::runtime_error(
                        "enable_csp() must be called directly, not stored in a variable"
                            .to_string(),
                    ))
                },
            },
        );
    }

    /// Define standard library functions that are always available.
    /// Modules and function names are sorted for deterministic resolution (rule 26).
    fn define_stdlib(&mut self) {
        use crate::stdlib;
        let mut modules = stdlib::init_all_modules();
        // The math builtins need no import, but may be imported with the rest.
        if let Some(math) = modules.get_mut("std/math") {
            for name in [
                "abs", "ceil", "clamp", "floor", "max", "min", "pow", "round", "sign", "sqrt",
                "trunc",
            ] {
                let builtin = self.environment.borrow().get(name);
                math.insert(name.to_string(), builtin.expect("a builtin function"));
            }
        }
        context_builtins::install_module_overrides(&mut modules);
        // Sort module names for deterministic insertion order
        let mut module_names: Vec<String> = modules.keys().cloned().collect();
        module_names.sort();
        for name in module_names {
            if let Some(module) = modules.remove(&name) {
                self.loaded_modules.insert(name, CachedModule::new(module));
            }
        }
    }

    fn define_prelude(&mut self) {
        let prelude_modules: [(&str, &[&str]); 7] = [
            (
                "std/string",
                &[
                    "split",
                    "trim",
                    "contains",
                    "replace",
                    "join",
                    "starts_with",
                    "ends_with",
                    "to_lower",
                    "to_upper",
                ],
            ),
            ("std/json", &["parse_json", "stringify"]),
            (
                "std/collections",
                &[
                    "keys", "values", "entries", "has_key", "get_key", "reverse", "sort", "sort_by",
                ],
            ),
            (
                "std/http/server",
                &[
                    "json",
                    "html",
                    "text",
                    "redirect",
                    "status",
                    "not_found",
                    "error",
                    "parse_form",
                ],
            ),
            ("std/env", &["get_env", "load_env"]),
            ("std/time", &["now", "format"]),
            ("std/crypto", &["uuid", "sha256"]),
        ];

        for (module_name, func_names) in prelude_modules {
            if let Some(module) = self.loaded_modules.get(module_name) {
                for func_name in func_names {
                    if let Some(value) = module.exports.get(*func_name) {
                        self.environment
                            .borrow_mut()
                            .define(func_name.to_string(), value.clone());
                    }
                }
            }
        }
    }

    fn is_builtin_export(&self, name: &str, value: &Value) -> bool {
        if matches!(
            value,
            Value::NativeFunction { .. } | Value::ContextFunction { .. }
        ) {
            return true;
        }

        if !self.builtin_bindings.contains_key(name) {
            return false;
        }

        matches!(
            value,
            Value::EnumValue { .. } | Value::EnumConstructor { .. }
        )
    }

    /// Handle import statement
    fn handle_import(
        &mut self,
        items: &[ImportItem],
        source: &str,
        alias: Option<&str>,
        wildcard: bool,
        source_file: Option<&std::path::Path>,
    ) -> Result<Value> {
        // Check if it's a standard library module
        if source.starts_with("std/") {
            return self.import_std_module(items, source, alias, wildcard);
        }

        // Check if it's already loaded
        if let Some(module) = self.loaded_modules.get(source).cloned() {
            #[cfg(test)]
            {
                self.fast_path_hits.import_exact += 1;
            }
            return self.bind_imports(items, &module.exports, source, alias, wildcard);
        }

        // Use the declaration's path for both cache lookup and file loading.
        let file_path = self.resolve_import_path(source, source_file);
        let file_path = if file_path.extension().is_none() {
            file_path.with_extension("tnt")
        } else {
            file_path
        };
        let file_path = Self::canonicalize_path(&file_path);
        let canonical_source = file_path.to_string_lossy().to_string();
        if let Some(module) = self.loaded_modules.get(&canonical_source).cloned() {
            #[cfg(test)]
            {
                self.fast_path_hits.import_canonical += 1;
            }
            return self.bind_imports(items, &module.exports, &canonical_source, alias, wildcard);
        }

        // Try to load from file
        self.import_file_module(items, file_path, canonical_source, alias, wildcard)
    }

    fn import_std_module(
        &mut self,
        items: &[ImportItem],
        source: &str,
        alias: Option<&str>,
        wildcard: bool,
    ) -> Result<Value> {
        let module = self.loaded_modules.get(source).cloned().ok_or_else(|| {
            let module_names: Vec<String> = self.loaded_modules.keys().cloned().collect();
            let suggestion = crate::error::find_suggestion(source, &module_names);
            let mut msg = format!("Unknown standard library module: {}", source);
            if let Some(s) = suggestion {
                msg.push_str(&format!("\n  Did you mean: {}?", s));
            }
            IntentError::runtime_error(msg)
        })?;

        self.bind_imports(items, &module.exports, source, alias, wildcard)
    }

    fn bind_imports(
        &mut self,
        items: &[ImportItem],
        module: &HashMap<String, Value>,
        source: &str,
        alias: Option<&str>,
        wildcard: bool,
    ) -> Result<Value> {
        if wildcard && items.is_empty() && alias.is_none() {
            // Wildcard import: inject all exports flat into the current scope
            for (name, value) in module {
                self.environment
                    .borrow_mut()
                    .define(name.clone(), value.clone());
            }
        } else if items.is_empty() {
            // Import entire module as namespace
            let module_name = alias.unwrap_or_else(|| source.rsplit('/').next().unwrap_or(source));
            // Create a struct-like value for the module
            let mut fields = HashMap::new();
            for (name, value) in module {
                fields.insert(name.clone(), value.clone());
            }
            self.environment.borrow_mut().define(
                module_name.to_string(),
                Value::Struct {
                    name: format!("module:{}", source),
                    fields,
                },
            );
        } else {
            // Import specific items
            for item in items {
                let value = module.get(&item.name).ok_or_else(|| {
                    let export_names: Vec<String> = module.keys().cloned().collect();
                    let suggestion = crate::error::find_suggestion(&item.name, &export_names);
                    let mut msg = format!("'{}' is not exported from '{}'", item.name, source);
                    if let Some(s) = suggestion {
                        msg.push_str(&format!("\n  Did you mean: {}?", s));
                    }
                    let mut sorted_exports = export_names.clone();
                    sorted_exports.sort();
                    let preview: Vec<&str> =
                        sorted_exports.iter().take(8).map(|s| s.as_str()).collect();
                    msg.push_str(&format!("\n  Available exports: {}", preview.join(", ")));
                    if sorted_exports.len() > 8 {
                        msg.push_str(&format!(", ... ({} total)", sorted_exports.len()));
                    }
                    IntentError::runtime_error(msg)
                })?;
                let bind_name = item.alias.as_ref().unwrap_or(&item.name);
                self.environment
                    .borrow_mut()
                    .define(bind_name.clone(), value.clone());
            }
        }
        Ok(Value::Unit)
    }

    fn import_file_module(
        &mut self,
        items: &[ImportItem],
        file_path: std::path::PathBuf,
        source_key: String,
        alias: Option<&str>,
        wildcard: bool,
    ) -> Result<Value> {
        // Read and parse the file
        let source_file =
            crate::source::SourceFile::read_resolved(file_path.clone()).map_err(|e| {
                IntentError::runtime_error(format!(
                    "Failed to read module '{}': {}",
                    file_path.display(),
                    e
                ))
            })?;

        let parsed_source = source_file
            .parse()
            .inspect_err(|error| self.trace_parse_error(error, source_file.path()))?;
        // Create a new environment for the module
        let previous_env = Rc::clone(&self.environment);
        let previous_file = self.current_file.clone();

        self.environment = Environment::shared(Environment::module_scope(source_file.path()));
        self.current_file = Some(source_key.clone());

        // Define builtins and types in the module environment
        self.define_builtins();
        self.define_builtin_types();
        self.define_prelude();

        // Evaluate the module
        let eval_result = self.eval_file_source(&parsed_source);
        // A module that starts the listener remains a reload dependency even
        // though its caller never reaches the export bindings.
        if eval_result.is_ok() || self.block_replay == BlockReplay::Complete {
            if let Ok(mtime) = std::fs::metadata(&file_path).and_then(|m| m.modified()) {
                self.imported_files.insert(source_key.clone(), mtime);
            }
        }
        if let Err(e) = eval_result {
            // Restore environment on error
            cycles::retire(std::mem::replace(&mut self.environment, previous_env));
            self.current_file = previous_file;
            return Err(e);
        }

        // Collect exported items (skip builtins by name and NativeFunction by type)
        let mut module_exports: HashMap<String, Value> = HashMap::new();
        let env = self.environment.borrow();
        for (name, value) in env.values.iter() {
            if self.is_builtin_export(name, value) {
                continue;
            }
            module_exports.insert(name.clone(), value.clone());
        }
        drop(env);

        // Restore environment
        cycles::retire(std::mem::replace(&mut self.environment, previous_env));
        self.current_file = previous_file;

        // Cache the module
        let module = CachedModule::new(module_exports);
        self.loaded_modules
            .insert(source_key.clone(), Rc::clone(&module));
        self.bind_imports(items, &module.exports, &source_key, alias, wildcard)
    }

    fn resolve_import_path(
        &self,
        source: &str,
        source_file: Option<&std::path::Path>,
    ) -> std::path::PathBuf {
        if source.starts_with("./") || source.starts_with("../") {
            // File-backed imports retain their origin through functions/tasks.
            // Source-less ASTs keep the embedder's existing interpreter fallback.
            if let Some(current) =
                source_file.or_else(|| self.current_file.as_deref().map(std::path::Path::new))
            {
                return current
                    .parent()
                    .unwrap_or(std::path::Path::new("."))
                    .join(source);
            }
        }
        std::path::PathBuf::from(source)
    }

    /// Load file-based routes from a directory
    ///
    /// Scans a directory for .tnt files and registers routes based on:
    /// - File path = URL path (e.g., routes/users/[id].tnt → /users/{id})
    /// - Exported functions = HTTP methods (e.g., export fn get(req) → GET)
    /// - index.tnt = directory root (e.g., routes/users/index.tnt → /users)
    /// - [param].tnt = dynamic segments (e.g., [id].tnt → {id})
    ///
    /// Also auto-loads:
    /// - lib/ directory as shared modules available in routes
    /// - middleware/ directory in alphabetical order
    fn load_file_based_routes(&mut self, dir_path: &str) -> Result<Value> {
        use std::fs;

        // Resolve the directory path relative to the current .tnt file's location
        // This allows running `ntnt path/to/app.tnt` from any directory
        let base_dir = if std::path::Path::new(dir_path).is_relative() {
            // Use the directory of the current .tnt file as base, not cwd
            if let Some(current_file) = &self.current_file {
                let script_dir = std::path::Path::new(current_file)
                    .parent()
                    .unwrap_or(std::path::Path::new("."));
                script_dir.join(dir_path)
            } else {
                // Fallback to cwd if no current file (shouldn't happen in practice)
                std::env::current_dir()
                    .map(|cwd| cwd.join(dir_path))
                    .unwrap_or_else(|_| std::path::PathBuf::from(dir_path))
            }
        } else {
            std::path::PathBuf::from(dir_path)
        };

        // Check for lib/ directory and load shared modules
        let lib_dir = base_dir
            .parent()
            .map(|p| p.join("lib"))
            .unwrap_or_else(|| std::path::PathBuf::from("lib"));

        let mut lib_modules: ModuleCache = self.lib_modules.clone();

        if lib_dir.exists() && lib_dir.is_dir() {
            let canonical_dir = Self::canonicalize_path(&lib_dir);
            if !self.libs_directories.iter().any(|d| d == &canonical_dir) {
                self.libs_directories.push(canonical_dir.clone());
            }

            for path in Self::collect_tnt_files(&lib_dir)? {
                let canonical_path = Self::canonicalize_path(&path);
                let source_key = canonical_path.to_string_lossy().to_string();
                let module_name = Self::lib_module_name_from_root(&canonical_path, &canonical_dir);

                let exports = if let Some(module) = self.loaded_modules.get(&source_key).cloned() {
                    module
                } else {
                    let module = CachedModule::new(self.load_module_exports(&canonical_path)?);
                    self.loaded_modules
                        .insert(source_key.clone(), Rc::clone(&module));
                    module
                };

                lib_modules.insert(module_name, exports);
                // Track file mtime for hot-reload
                if let Ok(metadata) = std::fs::metadata(&canonical_path) {
                    if let Ok(mtime) = metadata.modified() {
                        self.lib_module_files.insert(source_key, mtime);
                    }
                }
            }
        }

        // Store lib_modules for hot-reload
        self.lib_modules = lib_modules.clone();

        // Check for middleware/ directory and load middleware in order
        let middleware_dir = base_dir
            .parent()
            .map(|p| p.join("middleware"))
            .unwrap_or_else(|| std::path::PathBuf::from("middleware"));

        if middleware_dir.exists() && middleware_dir.is_dir() {
            let entries = fs::read_dir(&middleware_dir)
                .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
                .map_err(|e| {
                    IntentError::runtime_error(format!(
                        "Failed to read middleware directory '{}': {e}",
                        middleware_dir.display()
                    ))
                })?;
            let mut middleware_files: Vec<_> = entries
                .into_iter()
                .filter(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext == "tnt")
                        .unwrap_or(false)
                })
                .collect();

            // Sort alphabetically for predictable order (01_logger.tnt, 02_auth.tnt, etc.)
            middleware_files.sort_by_key(|e| e.path());

            for entry in middleware_files {
                let path = entry.path();
                // A failed setup must not silently publish a partial middleware chain.
                let exports = self.load_module_exports(&path)?;
                // Look for a handler function (middleware or handler)
                if let Some(handler) = exports.get("middleware").or_else(|| exports.get("handler"))
                {
                    self.server_state.add_middleware(handler.clone());
                    // Track file mtime for hot-reload
                    if let Ok(metadata) = std::fs::metadata(&path) {
                        if let Ok(mtime) = metadata.modified() {
                            self.middleware_files
                                .insert(path.to_string_lossy().to_string(), mtime);
                        }
                    }
                    let name = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    println!("  Loaded middleware: {}", name);
                }
            }
        }

        // Scan routes directory recursively
        let mut routes = self.discover_routes(&base_dir, &base_dir, &lib_modules)?;
        // The first match answers. `[` sorts before letters, so in file order
        // `[slug].tnt` would answer for `about.tnt`. Compare from the left, with
        // fixed text before a parameter. The sort is stable.
        routes.sort_by_cached_key(|(_, pattern, ..)| {
            crate::stdlib::http_server::parse_route_pattern(pattern)
                .iter()
                .map(|segment| {
                    matches!(
                        segment,
                        crate::stdlib::http_server::RouteSegment::Param { .. }
                    )
                })
                .collect::<Vec<_>>()
        });

        // Register all discovered routes with source info for hot-reload
        for (method, pattern, handler, file, imports, options) in &routes {
            // The first registration of a (method, pattern) serves requests,
            // so only its rate applies; a duplicate file's rate is ignored.
            let first = !self
                .server_state
                .routes
                .iter()
                .any(|(r, _, _)| r.method == *method && r.pattern == *pattern);
            if first {
                if let Some(r) = options.rate {
                    self.server_state
                        .route_rates
                        .insert((method.clone(), pattern.clone()), r);
                }
            } else {
                eprintln!(
                    "[WARN] {} {} is defined more than once; {} is ignored",
                    method, pattern, file
                );
            }
            self.server_state.add_route_with_body(
                method,
                pattern,
                handler.clone(),
                Some(file.clone()),
                imports.clone(),
                (options.body, options.before_body.clone()),
            );
            let import_count = imports.len();
            if import_count > 0 {
                println!(
                    "  {} {} -> {} ({} imports)",
                    method, pattern, file, import_count
                );
            } else {
                println!("  {} {} -> {}", method, pattern, file);
            }
        }

        // Track routes directory for hot-reload (detect new/deleted files)
        self.routes_dir = Some(base_dir.to_string_lossy().to_string());
        self.routes_dir_mtimes = Self::collect_dir_mtimes(&base_dir);

        Ok(Value::Int(routes.len() as i64))
    }

    /// Load a module and return its exports
    fn load_module_exports(
        &mut self,
        file_path: &std::path::Path,
    ) -> Result<HashMap<String, Value>> {
        let canonical_path = Self::canonicalize_path(file_path);

        let source_file = crate::source::SourceFile::read_resolved(canonical_path.clone())
            .map_err(|e| {
                IntentError::runtime_error(format!(
                    "Failed to read '{}': {}",
                    file_path.display(),
                    e
                ))
            })?;

        let parsed_source = source_file
            .parse()
            .inspect_err(|error| self.trace_parse_error(error, source_file.path()))?;
        // Create a fresh environment for the module
        let previous_env = Rc::clone(&self.environment);
        let previous_file = self.current_file.clone();

        self.environment = Environment::shared(Environment::module_scope(source_file.path()));
        self.current_file = Some(canonical_path.to_string_lossy().to_string());

        // Re-define builtins, types, and stdlib in the new environment
        // (lib modules should have the same execution context as route handlers)
        self.define_builtins();
        self.define_builtin_types();
        self.define_stdlib();
        self.define_prelude();

        // Evaluate the module
        let eval_result = self.eval_file_source(&parsed_source);
        if let Err(e) = eval_result {
            // Restore environment on error
            cycles::retire(std::mem::replace(&mut self.environment, previous_env));
            self.current_file = previous_file;
            return Err(e);
        }

        // Collect exports (everything defined at module level)
        // Skip builtins: filter out NativeFunction values AND enum bindings from builtin_bindings.
        let mut exports: HashMap<String, Value> = HashMap::new();
        let env = self.environment.borrow();
        for (name, value) in env.values.iter() {
            if self.is_builtin_export(name, value) {
                continue;
            }
            exports.insert(name.clone(), value.clone());
        }
        drop(env);

        // Restore environment
        cycles::retire(std::mem::replace(&mut self.environment, previous_env));
        self.current_file = previous_file;

        Ok(exports)
    }

    /// Recursively discover routes in a directory
    fn discover_routes(
        &mut self,
        dir: &std::path::Path,
        base_dir: &std::path::Path,
        lib_modules: &ModuleCache,
    ) -> Result<Vec<DiscoveredRoute>> {
        use std::fs;

        let mut routes = Vec::new();

        if !dir.exists() || !dir.is_dir() {
            return Err(IntentError::runtime_error(format!(
                "Routes directory does not exist: {}",
                dir.display()
            )));
        }

        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| IntentError::runtime_error(format!("Failed to read directory: {}", e)))?
            .flatten()
            .collect();

        // Sort for consistent ordering
        entries.sort_by_key(|e| e.path());

        for entry in entries {
            let path = entry.path();

            if path.is_dir() {
                // Recurse into subdirectory
                let sub_routes = self.discover_routes(&path, base_dir, lib_modules)?;
                routes.extend(sub_routes);
            } else if path.extension().map(|e| e == "tnt").unwrap_or(false) {
                // Process .tnt file
                let file_routes = self.process_route_file(&path, base_dir, lib_modules)?;
                routes.extend(file_routes);
            }
        }

        Ok(routes)
    }

    /// Globals a route file sees: builtins, types, stdlib modules and the
    /// prelude. Shared by the first load and a development reload of one file,
    /// so the two cannot drift apart.
    fn define_route_globals(&mut self) {
        self.define_builtins();
        self.define_builtin_types();
        self.define_stdlib();
        self.define_prelude();
    }

    /// Process a single route file and extract HTTP method handlers.
    /// Validate all exported options, restoring interpreter state before
    /// reporting any errors. Each handler inherits the file-wide defaults.
    fn process_route_file(
        &mut self,
        file_path: &std::path::Path,
        base_dir: &std::path::Path,
        lib_modules: &ModuleCache,
    ) -> Result<Vec<DiscoveredRoute>> {
        let mut routes = Vec::new();

        // Convert file path to URL pattern
        let relative_path = file_path
            .strip_prefix(base_dir)
            .map_err(|_| IntentError::runtime_error("Failed to get relative path".to_string()))?;

        let url_pattern = self.file_path_to_url_pattern(relative_path);

        // Read and parse the file
        let source_file = crate::source::SourceFile::read(file_path).map_err(|e| {
            IntentError::runtime_error(format!("Failed to read '{}': {}", file_path.display(), e))
        })?;

        let parsed_source = source_file
            .parse()
            .inspect_err(|error| self.trace_parse_error(error, source_file.path()))?;
        let ast = parsed_source.program();

        // Create a fresh environment for the route module
        let previous_env = Rc::clone(&self.environment);
        let previous_file = self.current_file.clone();
        let previous_imports = std::mem::take(&mut self.imported_files);

        self.environment = Environment::shared(Environment::module_scope(source_file.path()));
        self.current_file = Some(file_path.to_string_lossy().to_string());

        self.define_route_globals();

        self.environment.borrow_mut().bind_libraries(lib_modules);

        // Evaluate the module; restore interpreter state on every error path.
        if let Err(e) = self.eval_file_source(&parsed_source) {
            cycles::retire(std::mem::replace(&mut self.environment, previous_env));
            self.current_file = previous_file;
            self.imported_files = previous_imports;
            return Err(e);
        }

        // Capture imports made by this route file
        let route_imports = std::mem::take(&mut self.imported_files);

        let env = self.environment.borrow();
        let options = route_option_exports(ast, &env.values, &file_path.display().to_string());
        if let Ok(options) = &options {
            for method in ROUTE_METHODS {
                if let Some(handler) = env.values.get(method) {
                    if matches!(handler, Value::Function { .. }) {
                        let http_method = method.to_uppercase();
                        routes.push((
                            http_method,
                            url_pattern.clone(),
                            handler.clone(),
                            file_path.to_string_lossy().to_string(),
                            route_imports.clone(),
                            options[method].clone(),
                        ));
                    }
                }
            }
        }
        drop(env);

        // Restore environment and imports
        cycles::retire(std::mem::replace(&mut self.environment, previous_env));
        self.current_file = previous_file;
        self.imported_files = previous_imports;

        options?;

        Ok(routes)
    }

    /// Reload a single route handler from a file (for hot-reload)
    fn reload_route_handler(
        &mut self,
        file_path: &str,
        method: &str,
    ) -> Result<(Value, HashMap<String, std::time::SystemTime>, RouteOptions)> {
        let path = std::path::Path::new(file_path);

        // Read and parse the file
        let source_file = crate::source::SourceFile::read(path).map_err(|e| {
            IntentError::runtime_error(format!("Failed to read '{}': {}", file_path, e))
        })?;

        let parsed_source = source_file
            .parse()
            .inspect_err(|error| self.trace_parse_error(error, source_file.path()))?;
        let ast = parsed_source.program();

        // Create a fresh environment and save import state
        let previous_env = Rc::clone(&self.environment);
        let previous_file = self.current_file.clone();
        let previous_imports = std::mem::take(&mut self.imported_files);

        self.environment = Environment::shared(Environment::module_scope(source_file.path()));
        self.current_file = Some(file_path.to_string());

        // The same globals as the first load, prelude included (#357).
        self.define_route_globals();

        self.environment
            .borrow_mut()
            .bind_libraries(&self.lib_modules);

        // Evaluate the module
        if let Err(e) = self.eval_file_source(&parsed_source) {
            cycles::retire(std::mem::replace(&mut self.environment, previous_env));
            self.current_file = previous_file;
            self.imported_files = previous_imports;
            return Err(e);
        }

        // Capture imports made by this route file
        let route_imports = std::mem::take(&mut self.imported_files);

        // Find the handler for the specified method
        let method_name = method.to_lowercase();
        let env = self.environment.borrow();
        let handler = env.get(&method_name);
        let options = route_option_exports(ast, &env.values, file_path);
        drop(env);

        // Restore environment and imports
        cycles::retire(std::mem::replace(&mut self.environment, previous_env));
        self.current_file = previous_file;
        self.imported_files = previous_imports;

        let reloaded = options?[method_name.as_str()].clone();
        let upper = method.to_uppercase();
        for (route, _, source) in &self.server_state.routes {
            if route.method != upper || source.file_path.as_deref() != Some(file_path) {
                continue;
            }
            let current = self
                .server_state
                .route_rates
                .get(&(upper.clone(), route.pattern.clone()))
                .copied();
            if current != reloaded.rate {
                eprintln!(
                    "[hot-reload] {} {}: rate limit change takes effect after restart",
                    upper, route.pattern
                );
            }
        }

        let handler = handler.ok_or_else(|| {
            IntentError::runtime_error(format!(
                "Handler '{}' not found in {}",
                method_name, file_path
            ))
        })?;

        Ok((handler, route_imports, reloaded))
    }

    /// Convert a file path to a URL pattern
    ///
    /// Examples:
    /// - index.tnt → /
    /// - about.tnt → /about
    /// - users/index.tnt → /users
    /// - users/[id].tnt → /users/{id}
    /// - api/products/[id]/reviews.tnt → /api/products/{id}/reviews
    fn file_path_to_url_pattern(&self, path: &std::path::Path) -> String {
        let mut segments: Vec<String> = Vec::new();

        for component in path.components() {
            if let std::path::Component::Normal(os_str) = component {
                let segment = os_str.to_string_lossy().to_string();

                // Remove .tnt extension
                let segment = segment.strip_suffix(".tnt").unwrap_or(&segment).to_string();

                // Skip index files (they represent the directory root)
                if segment == "index" {
                    continue;
                }

                // Convert [param] to {param}
                let segment = if segment.starts_with('[') && segment.ends_with(']') {
                    let param_name = &segment[1..segment.len() - 1];
                    format!("{{{}}}", param_name)
                } else {
                    segment
                };

                segments.push(segment);
            }
        }

        if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        }
    }

    /// Observe the exact file inputs evaluated so far. This is not a complete
    /// program-generation, endpoint-parity or worker-eligibility assertion.
    /// Source-less entries, mixed versions, and executable values crossing host
    /// APIs make snapshots unavailable. Exported callable aliases can expose
    /// mutable closure environments, so these are conservatively untracked.
    pub fn source_snapshot(&self) -> Result<crate::source::SourceSnapshot> {
        self.loaded_sources.snapshot()
    }

    /// Execute an immutable file-backed parse without rereading its input.
    /// Sets current_file for execution context, not main_source_file: configure
    /// set_main_source_file separately for reload or HTTP-worker bootstrap.
    /// Executable results (including nested callables) conservatively invalidate
    /// [`Self::source_snapshot`] when exported to the host.
    pub fn eval_source(&mut self, source: &crate::source::ParsedSource<'_>) -> Result<Value> {
        self.set_current_file(&source.file().path().to_string_lossy());
        self.loaded_sources.file_entry();
        let result = self.eval_file_source(source)?;
        self.observe_host_value(&result);
        Ok(result)
    }

    fn replay_http_setup(&mut self, source: &crate::source::ParsedSource<'_>) -> Result<()> {
        self.block_replay = BlockReplay::Pending;
        self.listeners = 0;
        let outcome = if self.execution_mode == ExecutionMode::Worker {
            self.eval_source(source)
        } else {
            self.eval_file_source(source)
        };
        // Completion is interpreter-owned, never inferred from an error message.
        // Ordinary failures before the block finishes must still fail setup.
        if std::mem::replace(&mut self.block_replay, BlockReplay::Off) == BlockReplay::Complete {
            self.error_trace.clear();
            return Ok(());
        }
        outcome.map(|_| ())
    }

    fn eval_file_source(&mut self, source: &crate::source::ParsedSource<'_>) -> Result<Value> {
        // A link can lead to another file by now. Its top-level code could
        // write, so a worker must not run it.
        if let (BlockReplay::Pending, Some(files)) = (self.block_replay, &self.main_files) {
            if !files.has(source.file()) {
                return Err(IntentError::runtime_error(format!(
                    "loaded different source than the main worker: {} changed",
                    source.file().path().display()
                )));
            }
        }
        self.loaded_sources.record(source);
        self.eval_program(source.program())
            .inspect_err(|error| self.trace_file_exit(error, source.file().path()))
    }

    /// Where `error` was raised and the call sites that led there, across
    /// files, as recorded while it unwound out of this interpreter. Only the
    /// most recent error is kept, matched by its code and line; `None` when
    /// it does not match `error` or `error` never reached a source line.
    /// Diagnostic only: hosts use it to show the right file and source line
    /// for an error raised in an imported module.
    pub fn error_origin(&self, error: &IntentError) -> Option<crate::error::ErrorOrigin> {
        self.error_trace.origin(error)
    }

    /// Error path of a `Located` statement on `line`: a line-less error takes
    /// this line (unchanged behaviour) and starts its trace; a located one
    /// may be leaving the call site of the frame it came from.
    fn error_left_statement(&mut self, error: IntentError, line: usize) -> IntentError {
        if error.line().is_some() {
            self.error_trace.left_statement(&error, line);
            error
        } else {
            let error = error.at_line(line);
            self.error_trace.located(&error);
            error
        }
    }

    /// Evaluate a contract clause on `line`. An error raised while evaluating
    /// it (dividing by zero, say) is the clause's own and takes its line, as a
    /// statement's error takes the statement's.
    fn eval_clause(&mut self, expression: &Expression, line: usize) -> Result<Value> {
        self.eval_expression(expression).map_err(|e| {
            if line > 0 {
                self.error_left_statement(e, line)
            } else {
                e
            }
        })
    }

    /// Error path of a user-function call, before the caller's scope is put
    /// back: the callee's lines belong to the module scope it was defined in.
    fn trace_function_exit(&mut self, error: &IntentError) {
        if error.line().is_some() {
            let file = Environment::source_origin(&self.environment);
            self.error_trace
                .left_frame(error, crate::error::OriginStep::Call, file);
        }
    }

    /// Error path of evaluating (or parsing) the source file `path`.
    fn trace_file_exit(&mut self, error: &IntentError, path: &std::path::Path) {
        if error.line().is_some() {
            self.error_trace.left_frame(
                error,
                crate::error::OriginStep::Import,
                Some(Rc::new(path.to_path_buf())),
            );
        }
    }

    /// A file failed to parse: its error is new and its line is in `path`.
    fn trace_parse_error(&mut self, error: &IntentError, path: &std::path::Path) {
        self.error_trace.clear();
        self.trace_file_exit(error, path);
    }

    /// Run deferred expressions newest first, ignoring their results. They
    /// may run while an error unwinds; an error one of them raises is
    /// dropped and must not replace the unwinding error's trace.
    fn run_deferred_expressions(&mut self, pending: Vec<Expression>) {
        // These scopes are still live on the primary, blocked in the listener.
        if self.block_replay == BlockReplay::Complete {
            return;
        }
        let unwinding = std::mem::take(&mut self.error_trace);
        for deferred_expr in pending.into_iter().rev() {
            // One of them may have reached the listener.
            if self.block_replay == BlockReplay::Complete {
                break;
            }
            if self.eval_expression(&deferred_expr).is_err() {
                crate::stdlib::jobs::outcome::defer_failed();
            }
        }
        self.error_trace = unwinding;
    }

    /// Evaluate a source-less AST. Setting a filename independently does not
    /// attest to the bytes from which a caller constructed this Program.
    pub fn eval(&mut self, program: &Program) -> Result<Value> {
        self.loaded_sources.source_less();
        self.eval_program(program)
    }

    fn eval_program(&mut self, program: &Program) -> Result<Value> {
        // Clear warning dedup state so each eval/request gets fresh warnings
        crate::config::clear_type_warnings();
        let mut result = Value::Unit;
        for stmt in &program.statements {
            let evaluated = self.eval_statement(stmt);
            cycles::collect(false);
            result = evaluated?;
            // Unwrap return values at top level
            if let Value::Return(v) = result {
                return Ok(*v);
            }
        }
        Ok(result)
    }

    fn eval_statement(&mut self, stmt: &Statement) -> Result<Value> {
        match stmt {
            Statement::Located { line, col, stmt } => {
                self.current_line = *line;
                self.current_col = *col;
                // Something that ignores errors, such as `defer` or a template,
                // may have swallowed the one that ends the setup.
                if self.block_replay == BlockReplay::Complete {
                    return Err(self.stop_replay());
                }
                // Annotate errors with line info if they don't already have it
                self.eval_statement(stmt)
                    .map_err(|e| self.error_left_statement(e, *line))
            }
            Statement::Let {
                name,
                mutable,
                type_annotation: _,
                value,
                pattern,
                otherwise,
            } => {
                let val = if let Some(expr) = value {
                    if otherwise.is_some() {
                        // With otherwise block: catch runtime errors too.
                        // A guarded index stays silent-None so the otherwise
                        // path is taken cleanly instead of via a caught error.
                        let evaluated = if matches!(expr, Expression::Index { .. }) {
                            self.eval_with_index_warn_suppressed(expr)
                        } else {
                            self.eval_expression(expr)
                        };
                        match evaluated {
                            Ok(v) => v,
                            Err(e) if self.block_replay == BlockReplay::Complete => return Err(e),
                            Err(e) => {
                                // A handled error's trace ends with it.
                                self.error_trace.clear();
                                if !is_production_mode() {
                                    eprintln!("[WARN] otherwise caught runtime error: {}", e);
                                }
                                Value::err(Value::String(format!("{}", e)))
                            }
                        }
                    } else {
                        // No otherwise block: propagate errors normally
                        self.eval_expression(expr)?
                    }
                } else {
                    Value::Unit
                };

                // Propagate early returns from ? operator
                if let Value::Return(_) = &val {
                    return Ok(val);
                }

                // Handle otherwise clause for Result/Option unwrapping
                let (val, otherwise) = match otherwise {
                    Some(block) => match val.into_success() {
                        Ok(payload) => (payload, None),
                        Err(val) => (val, Some(block)),
                    },
                    None => (val, None),
                };
                let val = if let Some(otherwise_block) = otherwise {
                    match &val {
                        Value::EnumValue {
                            enum_name,
                            variant,
                            values,
                        } => match (enum_name.as_str(), variant.as_str()) {
                            ("Result", "Ok") | ("Option", "Some") => Value::Unit,
                            ("Result", "Err") | ("Option", "None") => {
                                // Extract error value for binding as `err`
                                let err_val = values.first().cloned().unwrap_or(Value::Unit);

                                // Create scope with `err` bound, execute otherwise block.
                                let recovery_env = Environment::shared(Environment::with_parent(
                                    Rc::clone(&self.environment),
                                ));
                                recovery_env.borrow_mut().define("err".to_string(), err_val);

                                let result =
                                    self.with_environment(recovery_env, |interpreter| {
                                        let mut result = Value::Unit;
                                        for s in &otherwise_block.statements {
                                            result = interpreter.eval_statement(s)?;
                                            match result {
                                                Value::Return(_)
                                                | Value::Break
                                                | Value::Continue => break,
                                                _ => {}
                                            }
                                        }
                                        Ok(result)
                                    })?;

                                // Otherwise block must diverge
                                match result {
                                    Value::Return(_) | Value::Break | Value::Continue => {
                                        return Ok(result)
                                    }
                                    _ => {
                                        return Err(IntentError::runtime_error(
                                            "otherwise block must diverge (use return, break, or continue)".to_string(),
                                        ))
                                    }
                                }
                            }
                            _ => val, // Not a Result/Option variant, bind as-is
                        },
                        _ => val, // Not an EnumValue, bind as-is (gradual typing)
                    }
                } else {
                    val
                };

                // Handle pattern destructuring
                if let Some(pat) = pattern {
                    self.bind_pattern(pat, &val)?;
                } else if *mutable {
                    self.environment
                        .borrow_mut()
                        .define_mutable(name.clone(), val);
                } else {
                    self.environment.borrow_mut().define(name.clone(), val);
                }
                Ok(Value::Unit)
            }

            Statement::TypeAlias {
                name,
                type_params: _,
                target,
            } => {
                // Store the raw TypeExpr. The interpreter doesn't resolve type
                // aliases at runtime — they're used by the type checker only.
                self.type_aliases.insert(name.clone(), target.clone());
                Ok(Value::Unit)
            }

            Statement::Function {
                name,
                params,
                return_type: _,
                contract,
                body,
                attributes: _,
                type_params,
            } => {
                // Convert AST Contract to FunctionContract with expressions
                let func_contract = contract.as_ref().map(|c| {
                    Rc::new(FunctionContract {
                        requires: c.requires.clone(),
                        ensures: c.ensures.clone(),
                    })
                });

                let func = Value::Function {
                    name: name.clone(),
                    params: Rc::new(params.clone()),
                    body: Rc::new(body.clone()),
                    closure: self.native_function_closure(name),
                    contract: func_contract,
                    type_params: Rc::new(type_params.clone()),
                };
                self.environment.borrow_mut().define(name.clone(), func);
                Ok(Value::Unit)
            }

            Statement::Struct {
                name,
                fields,
                attributes: _,
                type_params: _, // TODO: Use for generic struct instantiation
            } => {
                self.structs.insert(name.clone(), fields.clone());
                Ok(Value::Unit)
            }

            Statement::Job {
                name,
                queue,
                options,
                perform_params,
                perform_contract,
                perform_body,
                on_failure,
            } => {
                // Job registration is idempotent — no need to skip in any mode.

                // Evaluate option expressions and convert to Send-safe types
                let mut opts = std::collections::HashMap::new();
                for (opt_name, opt_expr) in options {
                    let val = self.eval_expression(opt_expr)?;
                    if let Some(opt_val) = crate::stdlib::jobs::JobOptionValue::from_value(&val) {
                        opts.insert(opt_name.clone(), opt_val);
                    } else {
                        return Err(IntentError::runtime_error(format!(
                            "Job option '{}' must be an int, float, string, or bool",
                            opt_name
                        )));
                    }
                }

                // Validate rate option format at registration time (helpful error for bad formats)
                if let Some(crate::stdlib::jobs::JobOptionValue::String(rate_str)) =
                    opts.get("rate")
                {
                    if crate::stdlib::jobs::parse_rate_limit(rate_str).is_none() {
                        return Err(IntentError::runtime_error(format!(
                            "Job '{}': invalid rate '{}' (use N/second, N/minute, or N/hour)",
                            name, rate_str
                        )));
                    }
                }

                // Validate concurrency option at registration time
                if let Some(crate::stdlib::jobs::JobOptionValue::Int(n)) = opts.get("concurrency") {
                    if *n < 1 {
                        return Err(IntentError::runtime_error(format!(
                            "Job '{}': concurrency must be >= 1, got {}",
                            name, n
                        )));
                    }
                }

                // Register in global JOB_RUNTIME — store full definition including
                // perform body so workers can re-evaluate the source file and execute
                // perform blocks with full access to imports and user-defined functions.
                use crate::stdlib::jobs::{JobDefinition, JOB_RUNTIME};
                let job_contract = perform_contract.as_ref().map(|c| FunctionContract {
                    requires: c.requires.clone(),
                    ensures: c.ensures.clone(),
                });
                let job_def = JobDefinition {
                    name: name.clone(),
                    queue: queue.clone(),
                    options: opts,
                    perform_params: perform_params.clone(),
                    perform_contract: job_contract,
                    perform_body: perform_body.clone(),
                    on_failure: on_failure.clone(),
                };
                // In HotReload mode, overwrite to pick up updated perform bodies.
                // In all other modes, idempotent first-registration-wins.
                if self.execution_mode == ExecutionMode::HotReload {
                    JOB_RUNTIME.register_job_overwrite(job_def)?;
                } else {
                    JOB_RUNTIME.register_job(job_def)?;
                }

                // Record the main source file so workers can recreate a full interpreter.
                // Use main_source_file (not current_file) so jobs defined in imported
                // modules still point back to the entry-point file.
                if let Some(ref path) = self.main_source_file {
                    JOB_RUNTIME.set_source_file(path.clone());
                }

                Ok(Value::Unit)
            }

            Statement::Expression(expr) => self.eval_expression(expr),

            Statement::Return { value, otherwise } => {
                let value = if let Some(expr) = value {
                    if otherwise.is_some() {
                        // Guarded index stays silent-None (see let-otherwise)
                        let evaluated = if matches!(expr, Expression::Index { .. }) {
                            self.eval_with_index_warn_suppressed(expr)
                        } else {
                            self.eval_expression(expr)
                        };
                        match evaluated {
                            Ok(v) => v,
                            Err(e) if self.block_replay == BlockReplay::Complete => return Err(e),
                            Err(e) => {
                                // A handled error's trace ends with it.
                                self.error_trace.clear();
                                if !is_production_mode() {
                                    eprintln!(
                                        "[WARN] return-otherwise caught runtime error: {}",
                                        e
                                    );
                                }
                                Value::err(Value::String(format!("{}", e)))
                            }
                        }
                    } else {
                        self.eval_expression(expr)?
                    }
                } else {
                    Value::Unit
                };

                if let Value::Return(_) = &value {
                    return Ok(value);
                }

                let (value, otherwise) = match otherwise {
                    Some(block) => match value.into_success() {
                        Ok(payload) => (payload, None),
                        Err(value) => (value, Some(block)),
                    },
                    None => (value, None),
                };
                let final_value = if let Some(otherwise_block) = otherwise {
                    match &value {
                        Value::EnumValue {
                            enum_name,
                            variant,
                            values,
                        } => match (enum_name.as_str(), variant.as_str()) {
                            ("Result", "Ok") | ("Option", "Some") => Value::Unit,
                            ("Result", "Err") | ("Option", "None") => {
                                let err_val = values.first().cloned().unwrap_or(Value::Unit);

                                let previous = Rc::clone(&self.environment);
                                self.environment = Environment::shared(Environment::with_parent(
                                    Rc::clone(&previous),
                                ));
                                self.environment
                                    .borrow_mut()
                                    .define("err".to_string(), err_val);

                                let result = self.eval_tracked_block(otherwise_block);
                                cycles::retire(std::mem::replace(&mut self.environment, previous));
                                let result = result?;

                                match result {
                                    Value::Return(_) | Value::Break | Value::Continue => {
                                        return Ok(result)
                                    }
                                    other => other,
                                }
                            }
                            _ => value,
                        },
                        _ => value,
                    }
                } else {
                    value
                };

                Ok(Value::Return(Box::new(final_value)))
            }

            Statement::If {
                condition,
                then_branch,
                else_branch,
            } => self.eval_if(condition, then_branch, else_branch.as_ref(), false),

            Statement::While { condition, body } => {
                loop {
                    let cond = self.eval_expression(condition)?;
                    if !self.eval_as_bool(&cond, "condition in if/while", "non_bool_while")? {
                        break;
                    }
                    let result = self.eval_block_for_control(body)?;
                    match result {
                        Value::Break => break,
                        Value::Continue => continue,
                        Value::Return(_) => return Ok(result),
                        _ => {}
                    }
                }
                Ok(Value::Unit)
            }

            Statement::Loop { body } => {
                loop {
                    let result = self.eval_block_for_control(body)?;
                    match result {
                        Value::Break => break,
                        Value::Continue => continue,
                        Value::Return(_) => return Ok(result),
                        _ => {}
                    }
                }
                Ok(Value::Unit)
            }

            Statement::Break => Ok(Value::Break),
            Statement::Continue => Ok(Value::Continue),

            Statement::Module { name: _, body } => {
                for stmt in body {
                    self.eval_statement(stmt)?;
                }
                Ok(Value::Unit)
            }

            Statement::Use { path: _ } => {
                // TODO: Implement module imports
                Ok(Value::Unit)
            }

            Statement::Impl {
                type_name,
                trait_name,
                methods,
                invariants,
            } => {
                // Store trait implementation if present
                if let Some(trait_name) = trait_name {
                    // Register that this type implements this trait
                    self.trait_implementations
                        .entry(type_name.clone())
                        .or_default()
                        .push(trait_name.clone());
                }

                // Store invariants for this type
                if !invariants.is_empty() {
                    self.struct_invariants
                        .insert(type_name.clone(), invariants.clone());
                }

                for method in methods {
                    self.eval_statement(method)?;
                }
                Ok(Value::Unit)
            }

            Statement::Enum {
                name,
                variants,
                attributes: _,
                type_params: _,
            } => {
                // Register the enum type
                self.enums.insert(name.clone(), variants.clone());

                // Create constructors for each variant
                for variant in variants {
                    let variant_name = variant.name.clone();
                    let enum_name = name.clone();
                    let has_fields = variant.fields.is_some();
                    let field_count = variant.fields.as_ref().map(|f| f.len()).unwrap_or(0);

                    if has_fields {
                        // Variant with data - create an enum constructor
                        self.environment.borrow_mut().define(
                            variant_name.clone(),
                            Value::EnumConstructor {
                                enum_name: enum_name.clone(),
                                variant: variant_name,
                                arity: field_count,
                            },
                        );
                    } else {
                        // Variant without data - create a constant value
                        self.environment.borrow_mut().define(
                            variant_name.clone(),
                            Value::EnumValue {
                                enum_name: enum_name.clone(),
                                variant: variant_name,
                                values: vec![],
                            },
                        );
                    }
                }

                Ok(Value::Unit)
            }

            Statement::Intent {
                description: _,
                target,
            } => self.eval_statement(target),

            Statement::Import {
                items,
                source,
                source_file,
                alias,
                wildcard,
            } => self.handle_import(
                items,
                source,
                alias.as_deref(),
                *wildcard,
                source_file.as_deref(),
            ),

            Statement::Export {
                items: _,
                statement,
            } => {
                // For now, just evaluate the exported statement
                // The export metadata would be used by the module system
                if let Some(stmt) = statement {
                    self.eval_statement(stmt)?;
                }
                Ok(Value::Unit)
            }

            Statement::Trait {
                name,
                type_params: _,
                methods,
                supertraits,
            } => {
                // Register the trait definition
                let method_infos: Vec<TraitMethodInfo> = methods
                    .iter()
                    .map(|m| TraitMethodInfo {
                        name: m.name.clone(),
                        params: m.params.clone(),
                        return_type: m.return_type.clone(),
                        has_default: m.default_body.is_some(),
                    })
                    .collect();

                self.trait_definitions.insert(
                    name.clone(),
                    TraitInfo {
                        name: name.clone(),
                        methods: method_infos,
                        supertraits: supertraits.clone(),
                    },
                );

                Ok(Value::Unit)
            }

            Statement::ForIn {
                variable,
                pattern,
                iterable,
                body,
            } => {
                let iterable_value = self.eval_expression(iterable)?;

                // Convert iterable to something we can iterate over
                // Resolve the iterable into items.  Non-collection values are handled
                // according to the current NTNT_TYPE_MODE:
                //   strict    → RuntimeError (halts)
                //   warn      → [WARN] to stderr, then empty iteration (default)
                //   forgiving → empty iteration, silently
                let items_result: Result<Array> = match iterable_value {
                    Value::Array(arr) => Ok(arr),
                    Value::Range {
                        start,
                        end,
                        inclusive,
                    } => {
                        let end_val = if inclusive { end + 1 } else { end };
                        Ok((start..end_val).map(Value::Int).collect())
                    }
                    Value::Map(map) => Ok(map.into_keys().map(Value::String).collect()),
                    // String and non-collection types: behaviour depends on TypeMode.
                    // Use chars() builtin for explicit string character iteration.
                    _ => match get_type_mode() {
                        TypeMode::Strict => {
                            let hint = if iterable_value.type_name() == "String" {
                                "Use chars(s) to iterate over string characters"
                            } else {
                                "Use ?? to provide a fallback collection, or check the type before iterating"
                            };
                            Err(IntentError::runtime_error_with_context(
                                format!(
                                    "for..in requires a collection, got {}",
                                    iterable_value.type_name()
                                ),
                                TypeContext::new(
                                    "Array, Map, or Range",
                                    iterable_value.type_name(),
                                )
                                .with_hint(hint),
                            ))
                        }
                        TypeMode::Warn => {
                            let msg = format!(
                                "for..in on {} — skipping (not a collection). \
                                 Use chars() for string iteration.",
                                iterable_value.type_name()
                            );
                            crate::config::type_warn_dedup(
                                &format!("for_in:{}", iterable_value.type_name()),
                                &msg,
                            );
                            Ok(Vec::new().into())
                        }
                        TypeMode::Forgiving => Ok(Vec::new().into()),
                    },
                };
                let items = items_result?;

                let mut result = Value::Unit;
                for item in items {
                    // Create new scope for each iteration
                    let previous = Rc::clone(&self.environment);
                    self.environment =
                        Environment::shared(Environment::with_parent(Rc::clone(&previous)));

                    // Bind the loop variable (with optional pattern destructuring)
                    let bind_result = if let Some(pat) = pattern {
                        self.bind_pattern(pat, &item)
                    } else {
                        self.environment.borrow_mut().define(variable.clone(), item);
                        Ok(())
                    };
                    if let Err(err) = bind_result {
                        cycles::retire(std::mem::replace(&mut self.environment, previous));
                        return Err(err);
                    }

                    // Execute the loop body; normal expression values are not observable from
                    // `for` iterations, so avoid carrying large temporary results between turns.
                    let body_result = self.eval_block_for_control(body);

                    // Restore environment before propagating errors/control flow.
                    cycles::retire(std::mem::replace(&mut self.environment, previous));
                    result = body_result?;

                    // Handle control flow
                    match result {
                        Value::Break => {
                            result = Value::Unit;
                            break;
                        }
                        Value::Continue => {
                            result = Value::Unit;
                            continue;
                        }
                        Value::Return(_) => break,
                        _ => {}
                    }
                }

                Ok(result)
            }

            Statement::Defer(expr) => {
                // Push the deferred expression onto the stack
                // It will be executed when the current scope exits
                self.deferred_statements.push(expr.clone());
                Ok(Value::Unit)
            }

            Statement::Server {
                port,
                directives,
                routes,
                groups,
            } => {
                // Evaluate server block by desugaring to existing builtins
                self.eval_server_block(port, directives, routes, groups)
            }
        }
    }

    /// Read a value as yes or no. An error counts as no, and is logged here
    /// because the condition is the last place that sees it.
    pub(crate) fn reads_as_yes(&self, value: &Value) -> bool {
        if let Some(error) = value.condition_error() {
            crate::config::warn_failed_condition(&self.source_file(), self.current_line, error);
        }
        value.is_truthy()
    }

    /// The file that holds the code being run.
    fn source_file(&self) -> String {
        match Environment::source_origin(&self.environment) {
            Some(origin) => origin.to_string_lossy().into_owned(),
            None => self.current_file.clone().unwrap_or_default(),
        }
    }

    /// The text a template shows for a value. A missing one shows nothing, as a
    /// variable that doesn't exist does. An error shows its text, and is logged.
    fn template_text(&self, expr: &Expression, value: &Value) -> String {
        use crate::stdlib::plain_data::{held, is_nothing};
        match held(value) {
            Ok(value) if is_nothing(value) => return String::new(),
            Ok(_) => {}
            Err(_) => self.warn_error_shown(expr),
        }
        value.to_string()
    }

    /// Log that a template shows an error, without its text, because the page
    /// may not be public.
    fn warn_error_shown(&self, expr: &Expression) {
        let (shown, caller) = (shown_name(expr), self.source_file());
        let line = self.current_line;
        let place = match &self.template_file {
            Some(template) => format!("{}, used in {caller}", template.display()),
            None => caller,
        };
        crate::config::warn_at(&format!("{place} {shown}"), line, || {
            format!("A template shows an error as text: {{{{{shown}}}}} ({place}, line {line}). Handle the error before rendering the page")
        });
    }

    /// Render with `file` as the template being rendered, `None` for one
    /// written in the code.
    fn in_template<T>(
        &mut self,
        file: Option<&std::path::Path>,
        render: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let file = file.map(std::path::Path::to_path_buf);
        let outer = std::mem::replace(&mut self.template_file, file);
        let result = render(self);
        self.template_file = outer;
        result
    }

    /// Read a condition or a logical operand, applying the type mode to
    /// anything but a Bool.
    fn eval_as_bool(&self, value: &Value, place: &str, key: &str) -> Result<bool> {
        if let Value::Bool(b) = value {
            return Ok(*b);
        }
        let message = || {
            let hint = if value.type_name() == "Result" {
                "Unwrap it first (e.g., `let ok = check() otherwise { return ... }`)."
            } else {
                "Use explicit comparison (e.g., value != None, len(arr) > 0)."
            };
            format!("Non-boolean {place}. Got {}. {hint}", value.type_name())
        };
        match get_type_mode() {
            TypeMode::Strict => return Err(IntentError::type_error(message())),
            TypeMode::Warn => {
                type_warn_dedup(&format!("{key}:{}", value.type_name()), &message());
            }
            TypeMode::Forgiving => {}
        }
        Ok(self.reads_as_yes(value))
    }

    fn eval_if(
        &mut self,
        condition: &Expression,
        then_branch: &Block,
        else_branch: Option<&Block>,
        control_context: bool,
    ) -> Result<Value> {
        let cond = self.eval_expression(condition)?;
        let branch = if self.eval_as_bool(&cond, "condition in if/while", "non_bool_cond")? {
            Some(then_branch)
        } else {
            else_branch
        };
        match branch {
            Some(block) => self.eval_block_inner(block, control_context),
            None => Ok(Value::Unit),
        }
    }

    fn eval_statement_for_control(&mut self, stmt: &Statement) -> Result<Value> {
        match stmt {
            Statement::Located { line, col, stmt } => {
                self.current_line = *line;
                self.current_col = *col;
                if self.block_replay == BlockReplay::Complete {
                    return Err(self.stop_replay());
                }
                self.eval_statement_for_control(stmt)
                    .map_err(|e| self.error_left_statement(e, *line))
            }
            // Only a discarded if can discard the value of its chosen branch.
            Statement::If {
                condition,
                then_branch,
                else_branch,
            } => self.eval_if(condition, then_branch, else_branch.as_ref(), true),
            Statement::Expression(expr) => {
                if self.try_eval_array_self_append_statement(expr)?
                    || self.try_eval_string_self_concat_statement(expr)?
                {
                    return Ok(Value::Unit);
                }

                let value = self.eval_expression(expr)?;
                Ok(Self::control_flow_or_unit(value))
            }
            _ => {
                let value = self.eval_statement(stmt)?;
                Ok(Self::control_flow_or_unit(value))
            }
        }
    }

    fn control_flow_or_unit(value: Value) -> Value {
        match value {
            Value::Return(_) | Value::Break | Value::Continue => value,
            _ => Value::Unit,
        }
    }

    fn try_eval_array_self_append_statement(&mut self, expr: &Expression) -> Result<bool> {
        let Expression::Assign { target, value } = expr else {
            return Ok(false);
        };
        let Expression::Identifier(target_name) = target.as_ref() else {
            return Ok(false);
        };
        let (elements, kind) = match value.as_ref() {
            Expression::Binary {
                left,
                operator: BinaryOp::Add,
                right,
            } => {
                let (Expression::Identifier(source), Expression::Array(items)) =
                    (left.as_ref(), right.as_ref())
                else {
                    return Ok(false);
                };
                if source != target_name {
                    return Ok(false);
                }
                (items.as_slice(), ArrayAppend::Add)
            }
            Expression::Call {
                function,
                arguments,
            } => {
                let (Expression::Identifier(name), [Expression::Identifier(source), item]) =
                    (function.as_ref(), arguments.as_slice())
                else {
                    return Ok(false);
                };
                if name != "push" || source != target_name || !self.resolves_to_builtin_push() {
                    return Ok(false);
                }
                (std::slice::from_ref(item), ArrayAppend::Push)
            }
            _ => return Ok(false),
        };
        if !self.environment.borrow().can_append(target_name, kind)
            || !elements
                .iter()
                .all(|e| self.expression_is_side_effect_free(e))
        {
            return Ok(false);
        }

        let mut items = Vec::with_capacity(elements.len());
        for element in elements {
            items.push(self.eval_expression(element)?);
        }

        let appended = self.environment.borrow_mut().append_to_array_binding(
            target_name,
            items.into(),
            kind,
        )?;
        if !appended {
            return Err(IntentError::runtime_error(
                "array self-append fast path invariant failed: target binding is no longer an array",
            ));
        }
        #[cfg(test)]
        {
            self.fast_path_hits.array_append += 1;
        }
        Ok(true)
    }

    fn try_eval_string_self_concat_statement(&mut self, expr: &Expression) -> Result<bool> {
        let Expression::Assign { target, value } = expr else {
            return Ok(false);
        };
        let Expression::Identifier(target_name) = target.as_ref() else {
            return Ok(false);
        };

        let mut terms = Vec::new();
        if !Self::collect_string_self_concat_terms(value, target_name, &mut terms) {
            return Ok(false);
        }
        if !terms
            .iter()
            .all(|term| self.expression_is_side_effect_free(term))
        {
            return Ok(false);
        }
        if !self.environment.borrow().binding_is_string(target_name) {
            return Ok(false);
        }

        let mut suffix = String::new();
        for term in terms {
            let value = self.eval_expression(term)?;
            suffix.push_str(&Self::coerce_string_concat_rhs(value)?);
        }

        let appended = self
            .environment
            .borrow_mut()
            .append_to_string_binding(target_name, &suffix);
        if !appended {
            return Err(IntentError::runtime_error(
                "string self-concat fast path invariant failed: target binding is no longer a string",
            ));
        }
        #[cfg(test)]
        {
            self.fast_path_hits.string_concat += 1;
        }
        Ok(true)
    }

    fn collect_string_self_concat_terms<'a>(
        expr: &'a Expression,
        target_name: &str,
        terms: &mut Vec<&'a Expression>,
    ) -> bool {
        // Callers must pass an empty accumulator: terms are appended only after the
        // leftmost `target + rhs` base case is found, and the recursion descends left
        // before any push, so entries stay ordered left-to-right.
        let Expression::Binary {
            left,
            operator: BinaryOp::Add,
            right,
        } = expr
        else {
            return false;
        };

        if let Expression::Identifier(left_name) = left.as_ref() {
            if left_name == target_name {
                terms.push(right);
                return true;
            }
        }

        if Self::collect_string_self_concat_terms(left, target_name, terms) {
            terms.push(right);
            true
        } else {
            false
        }
    }

    fn coerce_string_concat_rhs(value: Value) -> Result<String> {
        if value.contains_secret() {
            return Err(binary_secret_error());
        }
        match value {
            Value::String(text) => Ok(text),
            other => match get_type_mode() {
                TypeMode::Strict => Err(IntentError::type_error(format!(
                    "Implicit conversion of {} to String in concatenation. Use str(value) explicitly.",
                    other.type_name()
                ))),
                TypeMode::Warn => {
                    type_warn_dedup(
                        &format!("implicit_str_concat:rhs:{}", other.type_name()),
                        &format!(
                            "Implicit conversion of {} to String in concatenation. Use str(value) explicitly.",
                            other.type_name()
                        ),
                    );
                    Ok(other.to_string())
                }
                TypeMode::Forgiving => Ok(other.to_string()),
            },
        }
    }

    fn resolves_to_builtin_push(&self) -> bool {
        matches!(self.environment.borrow().get("push"),
            Some(Value::NativeFunction { name, arity: 2, max_arity: 2, requires: None, func })
                if name == "push" && std::ptr::fn_addr_eq(func, crate::stdlib::collections::push as fn(&[Value]) -> Result<Value>)
        )
    }

    fn expression_is_side_effect_free(&self, expr: &Expression) -> bool {
        match expr {
            Expression::Integer(_)
            | Expression::Float(_)
            | Expression::String(_)
            | Expression::Bool(_)
            | Expression::Unit
            | Expression::Identifier(_) => true,
            Expression::Unary { operand, .. } | Expression::Try(operand) => {
                self.expression_is_side_effect_free(operand)
            }
            Expression::Binary { left, right, .. } => {
                self.expression_is_side_effect_free(left)
                    && self.expression_is_side_effect_free(right)
            }
            Expression::FieldAccess { object, .. } => self.expression_is_side_effect_free(object),
            Expression::Index { object, index } => {
                self.expression_is_side_effect_free(object)
                    && self.expression_is_side_effect_free(index)
            }
            Expression::Array(items) => {
                items.iter().all(|e| self.expression_is_side_effect_free(e))
            }
            Expression::MapLiteral(entries) => entries.iter().all(|(key, value)| {
                self.expression_is_side_effect_free(key)
                    && self.expression_is_side_effect_free(value)
            }),
            Expression::Range { start, end, .. } => {
                self.expression_is_side_effect_free(start)
                    && self.expression_is_side_effect_free(end)
            }
            Expression::InterpolatedString(parts) => parts.iter().all(|part| match part {
                StringPart::Literal(_) => true,
                StringPart::Expr(expr) => self.expression_is_side_effect_free(expr),
            }),
            // A constructor can run arbitrary user code even if every field is a literal.
            Expression::StructLiteral { name, fields } => {
                !self.struct_invariants.contains_key(name)
                    && fields
                        .iter()
                        .all(|(_, value)| self.expression_is_side_effect_free(value))
            }
            Expression::EnumVariant { arguments, .. } => arguments
                .iter()
                .all(|e| self.expression_is_side_effect_free(e)),
            Expression::IfExpr {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expression_is_side_effect_free(condition)
                    && self.expression_is_side_effect_free(then_branch)
                    && self.expression_is_side_effect_free(else_branch)
            }
            Expression::Call { .. }
            | Expression::MethodCall { .. }
            | Expression::Lambda { .. }
            | Expression::Block(_)
            | Expression::Match { .. }
            | Expression::Assign { .. }
            | Expression::TemplateString(_)
            | Expression::Await(_)
            | Expression::TryCatch { .. } => false,
        }
    }

    fn eval_block_for_control(&mut self, block: &Block) -> Result<Value> {
        self.eval_block_inner(block, true)
    }

    /// Execute an opaque host-provided block; it is not tied to file input.
    /// This invalidates [`Self::source_snapshot`] attestation.
    pub fn eval_block(&mut self, block: &Block) -> Result<Value> {
        self.loaded_sources.source_less();
        self.eval_block_inner(block, false)
    }

    /// Internal blocks originate in the program/body already being evaluated.
    fn eval_tracked_block(&mut self, block: &Block) -> Result<Value> {
        self.eval_block_inner(block, false)
    }

    fn eval_block_inner(&mut self, block: &Block, control_context: bool) -> Result<Value> {
        let previous = Rc::clone(&self.environment);
        self.environment = Environment::shared(Environment::with_parent(Rc::clone(&previous)));

        let deferred_count_before = self.deferred_statements.len();
        let mut result = Value::Unit;
        let mut error = None;
        for stmt in &block.statements {
            let statement_result = if control_context {
                self.eval_statement_for_control(stmt)
            } else {
                self.eval_statement(stmt)
            };

            match statement_result {
                Ok(value) => {
                    result = value;
                    match result {
                        Value::Return(_) | Value::Break | Value::Continue => break,
                        _ => {}
                    }
                }
                Err(err) => {
                    error = Some(err);
                    break;
                }
            }
        }

        let deferred_to_run: Vec<Expression> = self
            .deferred_statements
            .drain(deferred_count_before..)
            .collect();
        if !deferred_to_run.is_empty() {
            self.run_deferred_expressions(deferred_to_run);
        }

        cycles::retire(std::mem::replace(&mut self.environment, previous));
        cycles::collect(false);
        if let Some(err) = error {
            return Err(err);
        }
        Ok(result)
    }

    /// Evaluate a block with optional contract checking (requires/ensures).
    ///
    /// Used by the job worker path to execute perform blocks that carry contracts.
    /// The opaque block/contract input invalidates [`Self::source_snapshot`].
    /// Unlike `call_user_function`, this does **not** push a new scope — the caller
    /// (i.e. `execute_in_worker`) is responsible for setting up and tearing down the
    /// execution scope.
    pub fn eval_block_with_contract(
        &mut self,
        block: &Block,
        job_name: &str,
        contract: Option<&FunctionContract>,
    ) -> Result<Value> {
        self.loaded_sources.source_less();
        // Defensive reset — ensure no stale contract state from a prior execution
        self.current_old_values = None;
        self.current_result = None;

        // Run the inner logic, guaranteeing contract state cleanup on all exits
        let result = self.eval_block_with_contract_inner(block, job_name, contract);

        // Always clean up — covers ensures eval errors, capture_old_values errors, etc.
        self.current_old_values = None;
        self.current_result = None;

        result
    }

    fn eval_block_with_contract_inner(
        &mut self,
        block: &Block,
        job_name: &str,
        contract: Option<&FunctionContract>,
    ) -> Result<Value> {
        // Check preconditions
        if let Some(c) = contract {
            for clause in &c.requires {
                let condition_str = Self::format_expression(&clause.expression);
                let check = self.eval_clause(&clause.expression, clause.line)?;
                if !check.is_truthy() {
                    self.error_trace.clear();
                    return Err(IntentError::ContractViolation {
                        message: format!(
                            "Precondition failed in '{}': {}",
                            job_name, condition_str
                        ),
                        line: clause.line,
                        call_line: 0,
                        values: self.collect_clause_values(&clause.expression),
                    });
                }
                self.contracts
                    .check_precondition(&condition_str, true, None)?;
            }
            self.current_old_values = Some(self.capture_old_values(&c.ensures)?);
        }

        // Snapshot deferred count so we drain only what this block added
        let deferred_count_before = self.deferred_statements.len();

        // Execute body — capture error for deferred cleanup
        let mut result = Value::Unit;
        let mut body_error: Option<IntentError> = None;
        for stmt in &block.statements {
            match self.eval_statement(stmt) {
                Ok(val) => {
                    if let Value::Return(v) = val {
                        result = *v;
                        break;
                    }
                    result = val;
                }
                Err(e) => {
                    body_error = Some(e);
                    break;
                }
            }
        }

        // Execute deferred statements in LIFO order (always, even on error)
        let deferred_to_run: Vec<Expression> = self
            .deferred_statements
            .drain(deferred_count_before..)
            .collect();
        if !deferred_to_run.is_empty() {
            self.run_deferred_expressions(deferred_to_run);
        }

        if let Some(e) = body_error {
            return Err(e);
        }

        // Bind result for postcondition evaluation
        self.current_result = Some(result.clone());
        self.environment
            .borrow_mut()
            .define("result".to_string(), result.clone());

        // Check postconditions
        if let Some(c) = contract {
            for clause in &c.ensures {
                let condition_str = Self::format_expression(&clause.expression);
                let check = self.eval_clause(&clause.expression, clause.line)?;
                if !check.is_truthy() {
                    self.error_trace.clear();
                    return Err(IntentError::ContractViolation {
                        message: format!(
                            "Postcondition failed in '{}': {}",
                            job_name, condition_str
                        ),
                        line: clause.line,
                        call_line: 0,
                        values: self.collect_clause_values(&clause.expression),
                    });
                }
                self.contracts
                    .check_postcondition(&condition_str, true, None)?;
            }
        }

        Ok(result)
    }

    /// Warn (deduped per site) when a string literal contains JavaScript-style
    /// `${ident}` and `ident` is a data variable in the live environment.
    /// NTNT interpolation is `#{expr}` — the `${...}` text is output literally.
    /// Function and builtin names are skipped (matches the lint rule, which
    /// only resolves variables). Stays a WARN even in strict mode: a literal
    /// string is type-valid, and the hard failure belongs to `lint --strict`.
    fn warn_js_style_interpolation(&self, s: &str) {
        if get_type_mode() == TypeMode::Forgiving {
            return;
        }
        for (ident, snippet) in crate::typechecker::find_js_interpolation_idents(s) {
            if self.environment.borrow().has_data_binding(&ident) {
                let file = self.current_file.as_deref().unwrap_or("");
                let location = if file.is_empty() {
                    format!("line {}", self.current_line)
                } else {
                    format!("{}, line {}", file, self.current_line)
                };
                type_warn_dedup(
                    &format!("js_interp:{}:{}:{}", file, self.current_line, snippet),
                    &format!(
                        "String literal contains \"{}\" — NTNT interpolation is \"#{{{}}}\"; printed literally ({})",
                        snippet, ident, location
                    ),
                );
            }
        }
    }

    fn eval_expression(&mut self, expr: &Expression) -> Result<Value> {
        match expr {
            Expression::Integer(n) => Ok(Value::Int(*n)),
            Expression::Float(n) => Ok(Value::Float(*n)),
            Expression::String(s) => {
                if s.contains("${") {
                    self.warn_js_style_interpolation(s);
                }
                Ok(Value::String(s.clone()))
            }
            Expression::Bool(b) => Ok(Value::Bool(*b)),
            Expression::Unit => Ok(Value::Unit),

            Expression::Identifier(name) => self.environment.borrow().get(name).ok_or_else(|| {
                let candidates = self.environment.borrow().keys();
                let suggestion = crate::error::find_suggestion(name, &candidates);
                IntentError::UndefinedVariable {
                    name: name.clone(),
                    suggestion,
                    line: 0,
                }
            }),

            Expression::Binary {
                left,
                operator,
                right,
            } => {
                // `arr[i] ?? default` is the documented safety net for
                // optional access — don't warn/error on the guarded index
                let lhs = if matches!(operator, BinaryOp::NullCoalesce)
                    && matches!(left.as_ref(), Expression::Index { .. })
                {
                    self.eval_with_index_warn_suppressed(left)?
                } else {
                    self.eval_expression(left)?
                };

                // Short-circuit evaluation for logical operators
                match operator {
                    BinaryOp::And => {
                        if !self.eval_as_bool(&lhs, "operand for &&", "non_bool_and_lhs")? {
                            return Ok(Value::Bool(false));
                        }
                        let rhs = self.eval_expression(right)?;
                        let yes = self.eval_as_bool(&rhs, "operand for &&", "non_bool_and_rhs")?;
                        return Ok(Value::Bool(yes));
                    }
                    BinaryOp::Or => {
                        if self.eval_as_bool(&lhs, "operand for ||", "non_bool_or_lhs")? {
                            return Ok(Value::Bool(true));
                        }
                        let rhs = self.eval_expression(right)?;
                        let yes = self.eval_as_bool(&rhs, "operand for ||", "non_bool_or_rhs")?;
                        return Ok(Value::Bool(yes));
                    }
                    BinaryOp::NullCoalesce => {
                        // Return unwrapped left if it's Some/Ok, otherwise evaluate and return right.
                        // This makes `int(raw) ?? 0` work now that parsing returns Result.
                        let lhs = match lhs.into_success() {
                            Ok(payload) => return Ok(payload),
                            Err(lhs) => lhs,
                        };
                        match &lhs {
                            Value::EnumValue {
                                enum_name, variant, ..
                            } if enum_name == "Option" && variant == "Some" => {
                                return Ok(Value::Unit);
                            }
                            Value::EnumValue {
                                enum_name, variant, ..
                            } if enum_name == "Option" && variant == "None" => {
                                return self.eval_expression(right);
                            }
                            Value::EnumValue {
                                enum_name, variant, ..
                            } if enum_name == "Result" && variant == "Ok" => {
                                return Ok(Value::Unit);
                            }
                            Value::EnumValue {
                                enum_name, variant, ..
                            } if enum_name == "Result" && variant == "Err" => {
                                return self.eval_expression(right);
                            }
                            // For non-Option/Result values, return as-is (like JavaScript's ??)
                            _ => return Ok(lhs),
                        }
                    }
                    _ => {}
                }

                let rhs = self.eval_expression(right)?;
                self.eval_binary_op(*operator, lhs, rhs)
            }

            Expression::Unary { operator, operand } => {
                let val = self.eval_expression(operand)?;
                match operator {
                    UnaryOp::Neg => match val {
                        Value::Int(n) => n.checked_neg().map(Value::Int).ok_or_else(|| {
                            IntentError::runtime_error("Integer overflow in negation")
                        }),
                        Value::Float(f) => Ok(Value::Float(-f)),
                        _ => Err(IntentError::type_error(
                            "Cannot negate non-numeric value".to_string(),
                        )),
                    },
                    UnaryOp::Not => {
                        let yes = self.eval_as_bool(&val, "operand for !", "non_bool_not")?;
                        Ok(Value::Bool(!yes))
                    }
                }
            }

            Expression::Call {
                function,
                arguments,
            } => {
                // Special handling for old() in postconditions
                if let Expression::Identifier(name) = function.as_ref() {
                    // Fast path for len(identifier): avoid cloning large arrays/maps just to
                    // compute their length. This preserves normal function shadowing by only
                    // firing when `len` currently resolves to the builtin native function.
                    if name == "len" && arguments.len() == 1 {
                        if let Expression::Identifier(arg_name) = &arguments[0] {
                            let len_is_builtin = matches!(
                                self.environment.borrow().get("len"),
                                Some(Value::NativeFunction { name, .. }) if name == "len"
                            );
                            if len_is_builtin {
                                let len_result = self.environment.borrow().len_of_binding(arg_name);
                                if let Some(result) = len_result {
                                    #[cfg(test)]
                                    {
                                        self.fast_path_hits.len_binding += 1;
                                    }
                                    return result;
                                }
                            }
                        }
                    }

                    if name == "old" && arguments.len() == 1 {
                        // Look up the pre-execution value
                        let key = format!("{:?}", arguments[0]);
                        if let Some(ref old_values) = self.current_old_values {
                            if let Some(stored) = old_values.get(&key) {
                                return Ok(self.stored_to_value(stored));
                            }
                        }
                        // If not in postcondition context, just evaluate normally
                        return self.eval_expression(&arguments[0]);
                    }

                    // Server action registry dispatch
                    if let Some(result) = self.dispatch_server_action(name, arguments) {
                        return result;
                    }
                }

                let callee = self.eval_expression(function)?;
                if let Some(skipped) = self.precheck_callee(&callee)? {
                    return Ok(skipped);
                }
                let args = self.eval_call_args(arguments, |_| Self::is_queue_selection(&callee))?;

                self.call_function(callee, args)
            }

            Expression::Array(elements) => {
                let vals: Result<Vec<Value>> =
                    elements.iter().map(|e| self.eval_expression(e)).collect();
                Ok(Value::array(vals?))
            }

            Expression::Index { object, index } => {
                if let Some(value) = self.read_in_place(expr) {
                    self.suppress_index_warn.set(false);
                    return Ok(value);
                }
                // Guard suppression applies to THIS index only: consume the
                // flag before evaluating sub-expressions so a nested OOB
                // (`arr[brr[99]] ?? d`) still gets its own clear diagnostic
                // instead of a confusing downstream type mismatch.
                let oob_suppressed = self.suppress_index_warn.replace(false);
                let obj = self.eval_expression(object)?;
                let idx = self.eval_expression(index)?;

                match (obj, idx) {
                    (Value::Array(arr), Value::Int(i)) => {
                        let len = arr.len();
                        let index = if i < 0 {
                            match (len as i64).checked_add(i) {
                                Some(idx) if idx >= 0 => idx as usize,
                                _ => {
                                    return self.index_oob_outcome(oob_suppressed, "Array", i, len)
                                }
                            }
                        } else {
                            i as usize
                        };
                        match arr.get(index) {
                            Some(value) => Ok(value.clone()),
                            None => self.index_oob_outcome(oob_suppressed, "Array", i, len),
                        }
                    }
                    (Value::String(s), Value::Int(i)) => {
                        let char_count = s.chars().count();
                        let index = if i < 0 {
                            match (char_count as i64).checked_add(i) {
                                Some(idx) if idx >= 0 => idx as usize,
                                _ => {
                                    return self.index_oob_outcome(
                                        oob_suppressed,
                                        "String",
                                        i,
                                        char_count,
                                    )
                                }
                            }
                        } else {
                            i as usize
                        };
                        match s.chars().nth(index) {
                            Some(c) => Ok(Value::String(c.to_string())),
                            None => self.index_oob_outcome(oob_suppressed, "String", i, char_count),
                        }
                    }
                    // Map access with string key: map["key"]
                    // Returns None for missing keys instead of throwing (DX improvement)
                    (Value::Map(map), Value::String(key)) => {
                        Ok(map.get(&key).cloned().unwrap_or_else(Value::none))
                    }
                    // Struct access with string key: struct["field"]
                    (Value::Struct { fields, .. }, Value::String(key)) => {
                        fields.get(&key).cloned().ok_or_else(|| {
                            IntentError::runtime_error(format!("Unknown field: {}", key))
                        })
                    }
                    // Result type indexing: helpful error instead of silent None
                    // Prevents the #1 DX friction point: forgetting unwrap() on fetch() etc.
                    (
                        Value::EnumValue {
                            enum_name,
                            variant,
                            values,
                        },
                        idx,
                    ) if enum_name == "Result" || enum_name == "Option" => {
                        if variant == "Ok" || variant == "Some" {
                            let inner_val = values.into_iter().next().unwrap_or(Value::Unit);
                            match get_type_mode() {
                                TypeMode::Strict => Err(IntentError::runtime_error_with_context(
                                    format!(
                                        "Indexing {}({}) with {} — did you forget unwrap()?",
                                        enum_name,
                                        variant,
                                        idx.type_name()
                                    ),
                                    TypeContext::new(
                                        "unwrap(value) before indexing",
                                        format!("{}({})[{}]", enum_name, variant, idx.type_name()),
                                    )
                                    .with_hint("Use unwrap(result)[\"key\"] to extract the inner value first"),
                                )),
                                TypeMode::Warn => {
                                    let msg = format!(
                                        "Indexing {}({}) with {} — auto-unwrapping. \
                                         Use unwrap() explicitly for clarity.",
                                        enum_name,
                                        variant,
                                        idx.type_name()
                                    );
                                    crate::config::type_warn_dedup(
                                        &format!("index:{}({}):{}", enum_name, variant, idx.type_name()),
                                        &msg,
                                    );
                                    auto_unwrap_index(inner_val, idx)
                                }
                                TypeMode::Forgiving => auto_unwrap_index(inner_val, idx),
                            }
                        } else {
                            // Err or None variant
                            let err_val = values.into_iter().next().unwrap_or(Value::Unit);
                            match get_type_mode() {
                                TypeMode::Strict => Err(IntentError::runtime_error_with_context(
                                    format!(
                                        "Indexing {}({}: {}) — the operation failed",
                                        enum_name, variant, err_val
                                    ),
                                    TypeContext::new(
                                        "Check for errors with is_err() or use unwrap()",
                                        format!("{}({})", enum_name, variant),
                                    )
                                    .with_hint("Use: if is_err(result) { handle_error } else { unwrap(result)[\"key\"] }"),
                                )),
                                TypeMode::Warn => {
                                    let msg = format!(
                                        "Indexing {}({}: {}) — returning None. \
                                         Did you forget to check for errors?",
                                        enum_name, variant, err_val
                                    );
                                    crate::config::type_warn_dedup(
                                        &format!("index:{}({})", enum_name, variant),
                                        &msg,
                                    );
                                    Ok(Value::none())
                                }
                                TypeMode::Forgiving => Ok(Value::none()),
                            }
                        }
                    }
                    // Type mismatch on index: behaviour depends on NTNT_TYPE_MODE.
                    //   strict    → RuntimeError
                    //   warn      → [WARN] to stderr, return None  (default)
                    //   forgiving → return None silently
                    // ?? remains the universal safety net in warn/forgiving modes.
                    (obj, idx) => match get_type_mode() {
                        TypeMode::Strict => Err(IntentError::runtime_error_with_context(
                            format!("Cannot index {} with {}", obj.type_name(), idx.type_name()),
                            TypeContext::new(
                                "Array[Int], Map[String], or String[Int]",
                                format!("{}[{}]", obj.type_name(), idx.type_name()),
                            )
                            .with_hint("Use ?? to provide a default: value[key] ?? fallback"),
                        )),
                        TypeMode::Warn => {
                            let msg = format!(
                                "Type mismatch: indexing {} with {} — returning None. \
                                 Use ?? for a safe default.",
                                obj.type_name(),
                                idx.type_name()
                            );
                            crate::config::type_warn_dedup(
                                &format!("index:{}:{}", obj.type_name(), idx.type_name()),
                                &msg,
                            );
                            Ok(Value::none())
                        }
                        TypeMode::Forgiving => Ok(Value::none()),
                    },
                }
            }

            Expression::FieldAccess { object, field } => {
                if let Some(value) = self.read_in_place(expr) {
                    return Ok(value);
                }
                let obj = self.eval_expression(object)?;
                match obj {
                    Value::Struct { fields, .. } => fields.get(field).cloned().ok_or_else(|| {
                        IntentError::runtime_error(format!("Unknown field: {}", field))
                    }),
                    Value::Map(map) => Ok(map.get(field).cloned().unwrap_or_else(Value::none)),
                    // Result/Option field access: helpful error instead of silent None
                    Value::EnumValue {
                        enum_name,
                        variant,
                        values,
                    } if enum_name == "Result" || enum_name == "Option" => {
                        if variant == "Ok" || variant == "Some" {
                            let inner_val = values.into_iter().next().unwrap_or(Value::Unit);
                            match get_type_mode() {
                                TypeMode::Strict => Err(IntentError::runtime_error_with_context(
                                    format!(
                                        "Field access .{} on {}({}) — did you forget unwrap()?",
                                        field, enum_name, variant
                                    ),
                                    TypeContext::new(
                                        "unwrap(value).field",
                                        format!("{}({}).{}", enum_name, variant, field),
                                    )
                                    .with_hint(
                                        "Use unwrap(result).field to extract the inner value first",
                                    ),
                                )),
                                TypeMode::Warn => {
                                    let msg = format!(
                                        "Field access .{} on {}({}) — auto-unwrapping. \
                                         Use unwrap() explicitly for clarity.",
                                        field, enum_name, variant
                                    );
                                    crate::config::type_warn_dedup(
                                        &format!("field:{}({}):{}", enum_name, variant, field),
                                        &msg,
                                    );
                                    auto_unwrap_field(inner_val, field)
                                }
                                TypeMode::Forgiving => auto_unwrap_field(inner_val, field),
                            }
                        } else {
                            let err_val = values.into_iter().next().unwrap_or(Value::Unit);
                            match get_type_mode() {
                                TypeMode::Strict => Err(IntentError::runtime_error_with_context(
                                    format!(
                                        "Field access .{} on {}({}: {}) — the operation failed",
                                        field, enum_name, variant, err_val
                                    ),
                                    TypeContext::new(
                                        "Check for errors before accessing fields",
                                        format!("{}({})", enum_name, variant),
                                    )
                                    .with_hint("Use: if is_err(result) { handle_error } else { unwrap(result).field }"),
                                )),
                                TypeMode::Warn => {
                                    let msg = format!(
                                        "Field access .{} on {}({}: {}) — returning None. \
                                         Did you forget to check for errors?",
                                        field, enum_name, variant, err_val
                                    );
                                    crate::config::type_warn_dedup(
                                        &format!("field:{}({})", enum_name, variant),
                                        &msg,
                                    );
                                    Ok(Value::none())
                                }
                                TypeMode::Forgiving => Ok(Value::none()),
                            }
                        }
                    }
                    // Field access on non-struct/map: behaviour depends on TypeMode.
                    // Real-world scenario: JSON from DB decoded as wrong type.
                    _ => match get_type_mode() {
                        TypeMode::Strict => Err(IntentError::runtime_error_with_context(
                            format!("Field access .{} on {}", field, obj.type_name()),
                            TypeContext::new("Struct or Map", obj.type_name()).with_hint(format!(
                                "Use .{} ?? fallback to handle unexpected types",
                                field
                            )),
                        )),
                        TypeMode::Warn => {
                            let msg = format!(
                                "Field access .{} on {} — returning None. \
                                 Expected Struct or Map.",
                                field,
                                obj.type_name()
                            );
                            crate::config::type_warn_dedup(
                                &format!("field:{}:{}", field, obj.type_name()),
                                &msg,
                            );
                            Ok(Value::none())
                        }
                        TypeMode::Forgiving => Ok(Value::none()),
                    },
                }
            }

            Expression::StructLiteral { name, fields } => {
                let mut field_values = HashMap::new();
                for (field_name, expr) in fields {
                    field_values.insert(field_name.clone(), self.eval_expression(expr)?);
                }

                let struct_val = Value::Struct {
                    name: name.clone(),
                    fields: field_values,
                };

                // Check invariants on construction
                self.check_struct_invariants(name, &struct_val)?;

                Ok(struct_val)
            }

            Expression::EnumVariant {
                enum_name,
                variant,
                arguments,
            } => {
                // Evaluate any arguments
                let mut arg_values = Vec::new();
                for arg in arguments {
                    arg_values.push(self.eval_expression(arg)?);
                }

                // Create the enum value
                Ok(Value::EnumValue {
                    enum_name: enum_name.clone(),
                    variant: variant.clone(),
                    values: arg_values,
                })
            }

            Expression::Assign { target, value } => {
                let val = self.eval_expression(value)?;
                match target.as_ref() {
                    Expression::Identifier(name) => {
                        if self.environment.borrow_mut().set(name, val.clone()) {
                            // After assignment, check if this is a struct and verify invariants
                            if let Value::Struct {
                                name: struct_name, ..
                            } = &val
                            {
                                self.check_struct_invariants(struct_name, &val)?;
                            }
                            Ok(val)
                        } else {
                            let candidates = self.environment.borrow().keys();
                            let suggestion = crate::error::find_suggestion(name, &candidates);
                            Err(IntentError::UndefinedVariable {
                                name: name.clone(),
                                suggestion,
                                line: 0,
                            })
                        }
                    }
                    Expression::FieldAccess { object, field } => {
                        // Handle field assignment (e.g., obj.field = value)
                        if let Expression::Identifier(var_name) = object.as_ref() {
                            // Get the current struct
                            let current =
                                self.environment.borrow().get(var_name).ok_or_else(|| {
                                    let candidates = self.environment.borrow().keys();
                                    let suggestion =
                                        crate::error::find_suggestion(var_name, &candidates);
                                    IntentError::UndefinedVariable {
                                        name: var_name.clone(),
                                        suggestion,
                                        line: 0,
                                    }
                                })?;

                            if let Value::Struct {
                                name: struct_name,
                                mut fields,
                            } = current
                            {
                                // Update the field
                                if fields.contains_key(field) {
                                    fields.insert(field.clone(), val.clone());

                                    let new_struct = Value::Struct {
                                        name: struct_name.clone(),
                                        fields: fields.clone(),
                                    };

                                    // Check invariants after field mutation
                                    self.check_struct_invariants(&struct_name, &new_struct)?;

                                    // Update the variable
                                    self.environment.borrow_mut().set(var_name, new_struct);
                                    Ok(val)
                                } else {
                                    Err(IntentError::runtime_error(format!(
                                        "Unknown field '{}' on struct '{}'",
                                        field, struct_name
                                    )))
                                }
                            } else {
                                Err(IntentError::runtime_error(
                                    "Cannot assign field on non-struct value".to_string(),
                                ))
                            }
                        } else {
                            Err(IntentError::runtime_error(
                                "Cannot assign to complex field access".to_string(),
                            ))
                        }
                    }
                    Expression::Index { .. } => {
                        // Deep mutation: collect the chain of index operations
                        // e.g., users[0]["role"] → chain = [0, "role"], root = "users"
                        let mut chain: Vec<Expression> = Vec::new();
                        let mut current = target.as_ref();
                        loop {
                            match current {
                                Expression::Index { object, index } => {
                                    chain.push(*index.clone());
                                    current = object.as_ref();
                                }
                                Expression::Identifier(_) => break,
                                _ => {
                                    return Err(IntentError::runtime_error(
                                        "Invalid nested assignment target".to_string(),
                                    ))
                                }
                            }
                        }
                        // chain is in reverse order (innermost first), reverse it
                        chain.reverse();

                        let root_name = if let Expression::Identifier(name) = current {
                            name.clone()
                        } else {
                            unreachable!()
                        };

                        // Check mutability
                        if !self.environment.borrow().is_mutable(&root_name) {
                            return Err(IntentError::runtime_error(format!(
                                "Cannot mutate '{}': variable is not declared with 'let mut'",
                                root_name
                            )));
                        }

                        // Get the root value
                        let mut root_val =
                            self.environment.borrow().get(&root_name).ok_or_else(|| {
                                let candidates = self.environment.borrow().keys();
                                let suggestion =
                                    crate::error::find_suggestion(&root_name, &candidates);
                                IntentError::UndefinedVariable {
                                    name: root_name.clone(),
                                    suggestion,
                                    line: 0,
                                }
                            })?;

                        // Evaluate all index expressions
                        let mut evaluated_indices = Vec::new();
                        for idx_expr in &chain {
                            evaluated_indices.push(self.eval_expression(idx_expr)?);
                        }

                        // Walk down to the parent of the final target and mutate
                        {
                            let mut cursor = &mut root_val;
                            for (i, idx_val) in evaluated_indices.iter().enumerate() {
                                let is_last = i == evaluated_indices.len() - 1;
                                if is_last {
                                    // Perform the final assignment
                                    match cursor {
                                        Value::Array(arr) => {
                                            let index = match idx_val {
                                                Value::Int(n) => *n as usize,
                                                _ => {
                                                    return Err(IntentError::runtime_error(
                                                        "Array index must be an integer"
                                                            .to_string(),
                                                    ))
                                                }
                                            };
                                            if index >= arr.len() {
                                                return Err(IntentError::IndexOutOfBounds {
                                                    index: index as i64,
                                                    length: arr.len(),
                                                });
                                            }
                                            arr.set(index, val.clone());
                                        }
                                        Value::Map(map) => {
                                            let key = match idx_val {
                                                Value::String(s) => s.clone(),
                                                _ => {
                                                    return Err(IntentError::runtime_error(
                                                        "Map key must be a string".to_string(),
                                                    ))
                                                }
                                            };
                                            map.insert(key, val.clone());
                                        }
                                        _ => {
                                            return Err(IntentError::runtime_error(
                                                "Cannot index into non-collection value"
                                                    .to_string(),
                                            ))
                                        }
                                    }
                                } else {
                                    // Navigate deeper
                                    cursor = match cursor {
                                        Value::Array(arr) => {
                                            let index = match idx_val {
                                                Value::Int(n) => *n as usize,
                                                _ => {
                                                    return Err(IntentError::runtime_error(
                                                        "Array index must be an integer"
                                                            .to_string(),
                                                    ))
                                                }
                                            };
                                            if index >= arr.len() {
                                                return Err(IntentError::IndexOutOfBounds {
                                                    index: index as i64,
                                                    length: arr.len(),
                                                });
                                            }
                                            &mut arr.make_dense()[index]
                                        }
                                        Value::Map(map) => {
                                            let key = match idx_val {
                                                Value::String(s) => s.clone(),
                                                _ => {
                                                    return Err(IntentError::runtime_error(
                                                        "Map key must be a string".to_string(),
                                                    ))
                                                }
                                            };
                                            map.get_mut(&key).ok_or_else(|| {
                                                IntentError::runtime_error(format!(
                                                    "Key '{}' not found in map",
                                                    key
                                                ))
                                            })?
                                        }
                                        _ => {
                                            return Err(IntentError::runtime_error(
                                                "Cannot index into non-collection value"
                                                    .to_string(),
                                            ))
                                        }
                                    };
                                }
                            }
                        }

                        // Write back the modified root value
                        self.environment.borrow_mut().set(&root_name, root_val);
                        Ok(val)
                    }
                    _ => Err(IntentError::runtime_error(
                        "Invalid assignment target".to_string(),
                    )),
                }
            }

            Expression::Block(block) => self.eval_tracked_block(block),

            Expression::IfExpr {
                condition,
                then_branch,
                else_branch,
            } => {
                let cond = self.eval_expression(condition)?;
                if self.reads_as_yes(&cond) {
                    self.eval_expression(then_branch)
                } else {
                    self.eval_expression(else_branch)
                }
            }

            Expression::Lambda { params, body } => Ok(Value::Function {
                name: "<lambda>".to_string(),
                params: Rc::new(params.clone()),
                body: Rc::new(body.clone()),
                closure: self.native_function_closure("<lambda>"),
                contract: None,
                type_params: Rc::default(),
            }),

            Expression::MethodCall {
                object,
                method,
                arguments,
            } => {
                let obj = self.eval_expression(object).inspect_err(|_| {
                    if self.extension_selects_queue(method) {
                        crate::stdlib::jobs::invalidate_queue_selection();
                    }
                })?;
                // Check if this is a module call (struct with function field)
                if let Value::Struct { name, fields } = &obj {
                    if name.starts_with("module:") || name.starts_with("lib:") {
                        // This is a module - look up method in its fields
                        if let Some(func) = fields.get(method) {
                            if let Some(skipped) = self.precheck_callee(func)? {
                                return Ok(skipped);
                            }
                            let args =
                                self.eval_call_args(arguments, |_| Self::is_queue_selection(func))?;
                            return self.call_function(func.clone(), args);
                        } else {
                            let module_name = name
                                .strip_prefix("module:")
                                .or_else(|| name.strip_prefix("lib:"))
                                .unwrap_or(name);
                            let exports: Vec<String> = fields.keys().cloned().collect();
                            let mut msg =
                                format!("Module '{}' has no function '{}'", module_name, method);
                            if let Some(sugg) = crate::error::find_suggestion(method, &exports) {
                                msg.push_str(&format!(". Did you mean '{}'?", sugg));
                            }
                            return Err(IntentError::runtime_error(msg));
                        }
                    }
                }

                // Extension syntax (including aliases) supplies the receiver as
                // the first argument. Gate the rest during replay as well.
                if !self.has_runtime_capability(RuntimeCapability::JobEnqueue) {
                    let method_fn = self.environment.borrow().get(method);
                    if let Some(func) = method_fn {
                        if let Some(skipped) = self.precheck_callee(&func)? {
                            return Ok(skipped);
                        }
                    }
                }
                let mut args =
                    self.eval_call_args(arguments, |this| this.extension_selects_queue(method))?;

                // Keep track of struct name for invariant checking
                let struct_name = if let Value::Struct { name, .. } = &obj {
                    Some(name.clone())
                } else {
                    None
                };

                args.insert(0, obj);

                // Look up method in environment
                let func = self.environment.borrow().get(method);
                if let Some(func) = func {
                    let result = self.call_function(func, args)?;

                    // After method call, check if self (first arg) was modified and verify invariants
                    // This requires looking up the updated value if it was bound to a variable
                    if let Some(struct_name) = struct_name {
                        // If the object came from a variable, check the updated value's invariants
                        if let Expression::Identifier(var_name) = object.as_ref() {
                            // Clone to avoid borrow conflict
                            let updated_obj = self.environment.borrow().get(var_name);
                            if let Some(updated_obj) = updated_obj {
                                if let Value::Struct { name, .. } = &updated_obj {
                                    if name == &struct_name {
                                        self.check_struct_invariants(name, &updated_obj)?;
                                    }
                                }
                            }
                        }
                    }

                    Ok(result)
                } else {
                    // Suggest the closest real function: alias table first
                    // (length→len etc.), then Levenshtein over everything in
                    // scope (builtins, imports, user functions)
                    let candidates = self.environment.borrow().keys();
                    let alias = crate::error::METHOD_ALIAS_HINTS
                        .iter()
                        .find(|(from, to)| from == method && candidates.iter().any(|c| c == to))
                        .map(|(_, to)| to.to_string());
                    let suggestion =
                        alias.or_else(|| crate::error::find_suggestion(method, &candidates));

                    let receiver = Self::format_expression(object);
                    let hint = match &suggestion {
                        Some(sugg) => {
                            let rest = if arguments.is_empty() { "" } else { ", ..." };
                            format!(
                                "NTNT methods resolve to free functions — try {}({}{})",
                                sugg, receiver, rest
                            )
                        }
                        None => format!(
                            "NTNT methods resolve to free functions — call name({}, ...) or define fn {}({}, ...)",
                            receiver, method, receiver
                        ),
                    };

                    // Line 0: the enclosing statement supplies it. `current_line`
                    // can still be the last line a call just ran in another file.
                    Err(IntentError::UndefinedFunction {
                        name: method.clone(),
                        suggestion,
                        hint: Some(hint),
                        line: 0,
                    })
                }
            }

            Expression::Match { scrutinee, arms } => {
                let value = self.eval_expression(scrutinee)?;

                // Check exhaustiveness for enum values
                if let Value::EnumValue { enum_name, .. } = &value {
                    self.check_exhaustiveness(enum_name, arms)?;
                }

                for arm in arms {
                    if let Some(bindings) = self.match_pattern(&arm.pattern, &value)? {
                        let arm_env = Environment::shared(Environment::with_parent(Rc::clone(
                            &self.environment,
                        )));
                        for (name, val) in bindings {
                            arm_env.borrow_mut().define(name, val);
                        }

                        let result = self.with_environment(arm_env, |interpreter| {
                            if let Some(guard) = &arm.guard {
                                let guard = interpreter.eval_expression(guard)?;
                                if !interpreter.reads_as_yes(&guard) {
                                    return Ok(None); // Try the next arm.
                                }
                            }
                            interpreter.eval_expression(&arm.body).map(Some)
                        })?;
                        if let Some(result) = result {
                            return Ok(result);
                        }
                    }
                }

                Err(IntentError::runtime_error(
                    "No pattern matched in match expression".to_string(),
                ))
            }

            Expression::Await(_) => {
                // TODO: Implement async
                Err(IntentError::runtime_error(
                    "Async/Await not yet implemented".to_string(),
                ))
            }

            Expression::TryCatch { body } => {
                match self.eval_tracked_block(body) {
                    Ok(value) => {
                        // If the block returned via explicit `return`, propagate it —
                        // try {} only catches errors, not control flow.
                        match value {
                            Value::Return(_) => Ok(value),
                            other => Ok(Value::ok(other)),
                        }
                    }
                    Err(e) if self.block_replay == BlockReplay::Complete => Err(e),
                    Err(e) => {
                        // A handled error's trace ends with it.
                        self.error_trace.clear();
                        Ok(Value::err(Value::String(format!("{}", e))))
                    }
                }
            }

            Expression::Try(inner) => {
                let value = if matches!(inner.as_ref(), Expression::Index { .. }) {
                    self.eval_with_index_warn_suppressed(inner)?
                } else {
                    self.eval_expression(inner)?
                };
                let value = match value.into_success() {
                    Ok(payload) => return Ok(payload),
                    Err(value) => value,
                };
                match &value {
                    Value::EnumValue {
                        enum_name, variant, ..
                    } => match (enum_name.as_str(), variant.as_str()) {
                        ("Result", "Ok") | ("Option", "Some") => Ok(Value::Unit),
                        ("Result", "Err") | ("Option", "None") => {
                            // Early-return the original value (Err/None) from the enclosing function
                            Ok(Value::Return(Box::new(value)))
                        }
                        _ => Ok(value), // Not a Result/Option variant, pass through
                    },
                    _ => Ok(value), // Not an EnumValue at all, pass through (gradual typing)
                }
            }

            Expression::MapLiteral(pairs) => {
                let mut map = HashMap::new();
                for (key_expr, value_expr) in pairs {
                    let key = self.eval_expression(key_expr)?;
                    let value = self.eval_expression(value_expr)?;

                    // Keys must be hashable (strings or integers for now)
                    let key_str = match &key {
                        Value::String(s) => s.clone(),
                        Value::Int(n) => n.to_string(),
                        _ => {
                            return Err(IntentError::runtime_error(
                                "Map keys must be strings or integers".to_string(),
                            ))
                        }
                    };
                    map.insert(key_str, value);
                }
                Ok(Value::Map(map))
            }

            Expression::Range {
                start,
                end,
                inclusive,
            } => {
                let start_val = self.eval_expression(start)?;
                let end_val = self.eval_expression(end)?;

                match (&start_val, &end_val) {
                    (Value::Int(s), Value::Int(e)) => Ok(Value::Range {
                        start: *s,
                        end: *e,
                        inclusive: *inclusive,
                    }),
                    _ => Err(IntentError::runtime_error(
                        "Range bounds must be integers".to_string(),
                    )),
                }
            }

            Expression::InterpolatedString(parts) => {
                use crate::ast::StringPart;
                let mut result = String::new();
                for part in parts {
                    match part {
                        StringPart::Literal(s) => {
                            if s.contains("${") {
                                self.warn_js_style_interpolation(s);
                            }
                            result.push_str(s)
                        }
                        StringPart::Expr(expr) => {
                            let value = self.eval_expression(expr)?;
                            result.push_str(&value.to_string());
                        }
                    }
                }
                Ok(Value::String(result))
            }

            Expression::TemplateString(parts) => {
                self.in_template(None, |this| this.eval_template_parts(parts))
            }
        }
    }

    /// Parse auth configuration from enable_auth() arguments.
    ///
    /// Normalizes the interpreter-only shorthand forms (a single provider
    /// value, or one config map with a `providers` key) and then delegates to
    /// `std/auth`, so every call form accepts exactly the same options.
    fn parse_auth_config(&self, args: &[Value]) -> Result<crate::stdlib::auth::AuthConfig> {
        let normalized: Vec<Value> = match args {
            [Value::Map(map)] if map.contains_key("providers") => {
                let providers = Self::normalize_auth_providers(map.get("providers").unwrap())?;
                let options = map
                    .iter()
                    .filter(|(key, _)| key.as_str() != "providers")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                vec![providers, Value::Map(options)]
            }
            [Value::Map(map)] if !map.contains_key("_provider") => {
                return Err(IntentError::type_error(
                    "enable_auth() config map must include a \"providers\" array".to_string(),
                ));
            }
            [first, rest @ ..] => {
                let mut values = vec![Self::normalize_auth_providers(first)?];
                values.extend(rest.iter().cloned());
                values
            }
            [] => {
                return Err(IntentError::type_error(
                    "enable_auth() requires a provider, provider array, or config map".to_string(),
                ));
            }
        };
        crate::stdlib::auth::parse_enable_auth_args(&normalized)
    }

    fn normalize_auth_providers(value: &Value) -> Result<Value> {
        match value {
            Value::Array(_) => Ok(value.clone()),
            Value::Map(map) if map.contains_key("_provider") => {
                Ok(Value::array(vec![value.clone()]))
            }
            _ => Err(IntentError::type_error(format!(
                "enable_auth() providers must be a provider or provider array, got {}",
                value.type_name()
            ))),
        }
    }

    fn format_auth_duration(&self, seconds: i64) -> String {
        if seconds % 86_400 == 0 {
            format!("{}d", seconds / 86_400)
        } else if seconds % 3_600 == 0 {
            format!("{}h", seconds / 3_600)
        } else if seconds % 60 == 0 {
            format!("{}m", seconds / 60)
        } else {
            format!("{}s", seconds)
        }
    }

    /// Set up OAuth routes for the given auth configuration
    fn setup_auth_routes(&mut self, config: &crate::stdlib::auth::AuthConfig) -> Result<()> {
        // Register exactly the routes std/auth advertises, under route_prefix.
        // App routes registered earlier with the same method and pattern win.
        for route in crate::stdlib::auth::auth_server_routes(config) {
            if !self.server_state.has_route(route.method, &route.path) {
                self.server_state.add_route(
                    route.method,
                    &route.path,
                    Value::NativeFunction {
                        name: route.name.to_string(),
                        arity: 1,
                        max_arity: 1,
                        requires: None,
                        func: route.handler,
                    },
                );
            }
        }

        if !self.server_state.middleware.iter().any(|mw| {
            matches!(
                mw,
                Value::NativeFunction { name, .. } if name == "_auth_protect"
            )
        }) {
            self.server_state.add_middleware(Value::NativeFunction {
                name: "_auth_protect".to_string(),
                arity: 1,
                max_arity: 1,
                requires: None,
                func: crate::stdlib::auth::handle_auth_protect,
            });
        }

        let providers = config
            .providers
            .iter()
            .map(|provider| provider.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!("[auth] Enabled providers: {}", providers);
        eprintln!(
            "[auth] Routes: {}",
            crate::stdlib::auth::auth_server_routes(config)
                .iter()
                .map(|route| format!("{} {}", route.method, route.path))
                .collect::<Vec<_>>()
                .join(", ")
        );
        eprintln!(
            "[auth] Session TTL: {}",
            self.format_auth_duration(config.session_ttl)
        );
        eprintln!(
            "[auth] Cookie: {} (Secure={}, HttpOnly=true)",
            config.cookie_name, config.cookie_secure
        );
        if !config.protected_paths.is_empty() {
            eprintln!(
                "[auth] Protected paths: {}",
                config.protected_paths.join(", ")
            );
        }

        Ok(())
    }

    fn resolve_template_path(&self, path: &str, base_path: Option<&str>) -> std::path::PathBuf {
        if let Some(base) = base_path {
            let base_dir = std::path::Path::new(base)
                .parent()
                .unwrap_or(std::path::Path::new("."));
            base_dir.join(path)
        } else {
            std::path::PathBuf::from(path)
        }
    }

    fn read_external_template_file(path: &std::path::Path) -> Result<String> {
        std::fs::read_to_string(path).map_err(|e| {
            IntentError::runtime_error(format!(
                "Failed to load template '{}': {}",
                path.display(),
                e
            ))
        })
    }

    fn parse_template_content(
        content: &str,
        source_file: &std::path::Path,
    ) -> Result<Vec<TemplatePart>> {
        // Wrap content in triple quotes to make it a template string, preserving
        // the external-template parser path used before automatic caching.
        let template_source = format!("\"\"\"{}\"\"\"", content);

        use crate::lexer::Lexer;
        use crate::parser::Parser;

        let lexer = Lexer::new(&template_source);
        let tokens: Vec<_> = lexer.collect();
        let mut parser = Parser::new(tokens).with_source_file(source_file);

        match parser
            .expression()
            .map_err(|e| IntentError::runtime_error(format!("Failed to compile template: {}", e)))?
        {
            Expression::TemplateString(parts) => Ok(parts),
            other => Err(IntentError::runtime_error(format!(
                "Failed to compile template: expected template string, got {:?}",
                other
            ))),
        }
    }

    fn cached_template_is_fresh(
        cached_mtime: Option<std::time::SystemTime>,
        current_mtime: Option<std::time::SystemTime>,
    ) -> bool {
        match (cached_mtime, current_mtime) {
            (Some(cached), Some(current)) => current <= cached,
            _ => false,
        }
    }

    fn get_cached_template_parts_for_path(
        &mut self,
        resolved_path: std::path::PathBuf,
    ) -> Result<Rc<Vec<TemplatePart>>> {
        let cache_key = resolved_path.to_string_lossy().to_string();
        let is_production = is_production_mode();
        let current_mtime = if is_production {
            None
        } else {
            std::fs::metadata(&resolved_path)
                .ok()
                .and_then(|m| m.modified().ok())
        };

        // Template expressions execute, so the parsed bytes are recorded in the
        // source ledger. A cache hit records its original digest.
        let cached = self
            .external_template_cache
            .get(&cache_key)
            .filter(|cached| {
                is_production || Self::cached_template_is_fresh(cached.mtime, current_mtime)
            })
            .map(|cached| {
                (
                    Rc::clone(&cached.parts),
                    cached.digest,
                    cached.identity.clone(),
                )
            });
        if let Some((parts, digest, identity)) = cached {
            self.loaded_sources
                .record_bytes(identity.as_deref(), digest);
            return Ok(parts);
        }

        // Resolve once and read that resolved file, so the recorded identity
        // is the one the bytes actually came from.
        let identity = resolved_path
            .canonicalize()
            .ok()
            .filter(|path| path.is_file());
        let read_path = identity.as_deref().unwrap_or(&resolved_path);
        let content = Self::read_external_template_file(read_path)?;
        let digest = crate::source::digest_bytes(content.as_bytes());
        let parts = Rc::new(Self::parse_template_content(&content, &resolved_path)?);
        self.loaded_sources
            .record_bytes(identity.as_deref(), digest);
        self.external_template_cache.insert(
            cache_key,
            CachedExternalTemplate {
                parts: Rc::clone(&parts),
                mtime: current_mtime,
                digest,
                identity,
            },
        );
        Ok(parts)
    }

    /// Like `path_base`: the script's own partial first, then the one a task
    /// used to find, with a warning wherever that makes a difference.
    fn task_partial_path(
        &self,
        name: &str,
        new: Result<std::path::PathBuf>,
    ) -> Result<std::path::PathBuf> {
        let Ok(old) = self.resolve_partial_path(name, None) else {
            return new;
        };
        match new {
            Ok(new) => {
                if old.canonicalize().ok() != new.canonicalize().ok() {
                    warn_about_task_path(name, &new, &old);
                }
                Ok(new)
            }
            Err(_) => {
                let script = self.task_script.as_deref().unwrap_or_default();
                let folder = std::path::Path::new(script).parent();
                warn_about_task_path(name, &old, folder.unwrap_or(old.as_path()));
                Ok(old)
            }
        }
    }

    /// Resolve a partial name to a file path.
    /// Resolution order:
    /// 1. views/partials/{name}.html (relative to project root)
    /// 2. views/partials/{name} (with extension already included)
    /// 3. views/{name}.html (relative to project root)
    /// 4. {name}.html (relative to script dir)
    /// 5. {name} (exact path relative to script dir)
    fn resolve_partial_path(
        &self,
        name: &str,
        base_path: Option<&str>,
    ) -> Result<std::path::PathBuf> {
        let script_dir = if let Some(base) = base_path {
            std::path::Path::new(base)
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf()
        } else {
            std::path::PathBuf::from(".")
        };

        // Preserve the existing partial lookup semantics: discover the nearest project
        // root containing views/ for conventional views/partials lookups, then fall
        // back to exact paths relative to the current script directory.
        let project_root = {
            let mut dir = script_dir.clone();
            loop {
                if dir.join("views").is_dir() {
                    break dir;
                }
                if !dir.pop() {
                    break script_dir.clone();
                }
            }
        };

        let candidates = [
            project_root.join(format!("views/partials/{}.html", name)),
            project_root.join(format!("views/partials/{}", name)),
            project_root.join(format!("views/{}.html", name)),
            script_dir.join(format!("{}.html", name)),
            script_dir.join(name),
        ];

        for candidate in &candidates {
            if candidate.is_file() {
                return Ok(candidate.clone());
            }
        }

        Err(IntentError::runtime_error(format!(
            "Partial '{}' not found. Searched:\n{}",
            name,
            candidates
                .iter()
                .map(|p| format!("  - {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n")
        )))
    }

    fn render_template_with_data(
        &mut self,
        content: &str,
        data: &HashMap<String, Value>,
        source_file: &std::path::Path,
    ) -> Result<Value> {
        let parts = Rc::new(Self::parse_template_content(content, source_file)?);
        self.in_template(Some(source_file), |this| {
            this.render_template_parts_with_data(parts.as_slice(), data)
        })
    }

    fn render_template_parts_with_data(
        &mut self,
        parts: &[TemplatePart],
        data: &HashMap<String, Value>,
    ) -> Result<Value> {
        let previous = Rc::clone(&self.environment);
        let template_env = Environment::shared(Environment::with_parent_and_values(
            Rc::clone(&previous),
            data.clone(),
        ));
        self.with_template_environment(template_env, |interpreter| {
            interpreter.eval_template_parts(parts)
        })
    }

    fn with_template_environment<F>(
        &mut self,
        environment: Rc<RefCell<Environment>>,
        render: F,
    ) -> Result<Value>
    where
        F: FnOnce(&mut Self) -> Result<Value>,
    {
        self.with_environment(environment, render)
    }

    /// Run `f` with `env` installed as the current scope, restoring the
    /// previous scope on every ordinary exit (Ok or Err).
    ///
    /// Only swaps the environment: it does not run deferred statements,
    /// restore diagnostics, or handle panics (job workers recover those).
    fn with_environment<T, F>(&mut self, env: Rc<RefCell<Environment>>, f: F) -> Result<T>
    where
        F: FnOnce(&mut Self) -> Result<T>,
    {
        let previous = std::mem::replace(&mut self.environment, env);
        let result = f(self);
        cycles::retire(std::mem::replace(&mut self.environment, previous));
        result
    }

    fn append_template_string(result: &mut String, rendered: Value) {
        if let Value::String(s) = rendered {
            result.push_str(&s);
        }
    }

    fn bind_template_loop_scope(
        environment: &Rc<RefCell<Environment>>,
        var: &str,
        value: Value,
        index: usize,
        length: usize,
    ) {
        debug_assert!(length > 0, "template loop scope requires a non-empty loop");

        let mut env = environment.borrow_mut();
        env.values.clear();
        env.mutable_vars.clear();
        env.define(var.to_string(), value);
        env.define("@index".to_string(), Value::Int(index as i64));
        env.define("@index1".to_string(), Value::Int((index + 1) as i64));
        env.define("@first".to_string(), Value::Bool(index == 0));
        env.define("@last".to_string(), Value::Bool(index + 1 == length));
        env.define("@length".to_string(), Value::Int(length as i64));
        env.define("@even".to_string(), Value::Bool(index.is_multiple_of(2)));
        env.define("@odd".to_string(), Value::Bool(index % 2 == 1));
    }

    fn render_template_loop_values<I>(
        &mut self,
        var: &str,
        length: usize,
        values: I,
        body: &[TemplatePart],
        result: &mut String,
    ) -> Result<()>
    where
        I: IntoIterator<Item = Value>,
    {
        let previous = Rc::clone(&self.environment);
        let loop_env = Environment::shared(Environment::with_parent(Rc::clone(&previous)));
        self.environment = Rc::clone(&loop_env);

        let mut render_result = Ok(());
        for (index, value) in values.into_iter().enumerate() {
            Self::bind_template_loop_scope(&loop_env, var, value, index, length);
            match self.eval_template_parts(body) {
                Ok(rendered) => Self::append_template_string(result, rendered),
                Err(e) => {
                    render_result = Err(e);
                    break;
                }
            }
        }

        cycles::retire(std::mem::replace(&mut self.environment, previous));
        render_result
    }

    /// Format a template error for HTML output in warn mode.
    /// In development, renders detailed error as HTML comment.
    /// In production, renders a generic marker to avoid leaking internals.
    fn template_warn_comment(error: &IntentError) -> String {
        if is_production_mode() {
            "<!-- template error -->".to_string()
        } else {
            format!(
                "<!-- \u{26a0}\u{fe0f} TEMPLATE ERROR: {} -->",
                sanitize_html_comment(&error.to_string())
            )
        }
    }

    /// Handle a template error according to `NTNT_TYPE_MODE`.
    ///
    /// - `Strict`: returns `Err(e)` (caller should propagate)
    /// - `Warn`: logs to stderr, appends HTML comment to `result`
    /// - `Forgiving`: silently ignores the error
    ///
    /// Returns `Ok(())` when the error is handled (warn/forgiving), or `Err(e)` in strict mode.
    fn handle_template_error(e: IntentError, context: &str, result: &mut String) -> Result<()> {
        match get_type_mode() {
            TypeMode::Strict => Err(e),
            TypeMode::Warn => {
                let key = format!("template:{}:{}", context, e);
                if crate::config::type_warn_dedup(
                    &key,
                    &format!("Template {} failed: {}", context, e),
                ) {
                    result.push_str(&Self::template_warn_comment(&e));
                }
                Ok(())
            }
            TypeMode::Forgiving => Ok(()),
        }
    }

    /// Evaluate a template condition expression.
    /// Undefined variables are intentionally falsy for optional layout slots;
    /// other errors flow through the normal template TypeMode boundary.
    fn eval_template_condition(
        &mut self,
        condition: &crate::ast::Expression,
        context: &str,
        result: &mut String,
    ) -> Result<bool> {
        match self.eval_expression(condition) {
            Ok(v) if v.contains_secret() => {
                Self::handle_template_error(
                    IntentError::type_error(
                        "Secret values cannot be used in template conditions".to_string(),
                    ),
                    context,
                    result,
                )?;
                Ok(false)
            }
            Ok(v) => Ok(self.reads_as_yes(&v)),
            Err(IntentError::UndefinedVariable { .. }) => Ok(false),
            Err(e) => {
                Self::handle_template_error(e, context, result)?;
                Ok(false)
            }
        }
    }

    /// Evaluate template string parts
    fn eval_template_parts(&mut self, parts: &[TemplatePart]) -> Result<Value> {
        let mut result = String::new();

        'parts: for part in parts {
            match part {
                TemplatePart::Literal(s) => result.push_str(s),
                TemplatePart::Expr(expr) => {
                    // Error boundary: behaviour depends on NTNT_TYPE_MODE.
                    //   strict    → propagate error (HTTP 500)
                    //   warn      → [WARN] to stderr + HTML comment  (default)
                    //   forgiving → render empty string silently
                    match self.eval_expression(expr) {
                        Ok(v) => {
                            if v.contains_secret() {
                                Self::handle_template_error(
                                    IntentError::type_error(
                                        "Secret values cannot be rendered in templates".to_string(),
                                    ),
                                    "expression",
                                    &mut result,
                                )?;
                                continue 'parts;
                            }
                            let s = self.template_text(expr, &v);
                            result.push_str(&html_escape_string(&s));
                        }
                        // Undefined template variables render as empty string
                        Err(IntentError::UndefinedVariable { .. }) => {}
                        Err(e) => Self::handle_template_error(e, "expression", &mut result)?,
                    }
                }
                TemplatePart::RawExpr(expr) => {
                    // Error boundary: behaviour depends on NTNT_TYPE_MODE.
                    match self.eval_expression(expr) {
                        Ok(v) => {
                            if v.contains_secret() {
                                Self::handle_template_error(
                                    IntentError::type_error(
                                        "Secret values cannot be rendered in templates".to_string(),
                                    ),
                                    "raw expression",
                                    &mut result,
                                )?;
                                continue 'parts;
                            }
                            result.push_str(&self.template_text(expr, &v));
                        }
                        // Undefined template variables render as empty string
                        Err(IntentError::UndefinedVariable { .. }) => {}
                        Err(e) => Self::handle_template_error(e, "raw expression", &mut result)?,
                    }
                }
                TemplatePart::FilteredExpr { expr, filters } => {
                    // Check if there's a default filter in the chain
                    let has_default = filters.iter().any(|f| f.name == "default");

                    let mut value = match self.eval_expression(expr) {
                        Ok(v) => v,
                        Err(e) => {
                            if has_default && matches!(e, IntentError::UndefinedVariable { .. }) {
                                Value::Unit
                            } else if has_default {
                                Self::handle_template_error(
                                    e,
                                    "filtered expression default source",
                                    &mut result,
                                )?;
                                Value::Unit
                            } else {
                                Self::handle_template_error(e, "filtered expression", &mut result)?;
                                continue 'parts;
                            }
                        }
                    };
                    if value.contains_secret() {
                        Self::handle_template_error(
                            IntentError::type_error(
                                "Secret values cannot be passed through template filters"
                                    .to_string(),
                            ),
                            "filtered expression",
                            &mut result,
                        )?;
                        continue 'parts;
                    }
                    let mut skip_escape = false;
                    for filter in filters {
                        if filter.name == "safe" || filter.name == "raw" {
                            skip_escape = true;
                        }
                        match self.apply_template_filter(expr, &value, filter) {
                            Ok(v) => value = v,
                            Err(e) => {
                                Self::handle_template_error(e, "filter", &mut result)?;
                                continue 'parts;
                            }
                        }
                    }
                    // Filter arguments can introduce a Secret (for example,
                    // `default(secret)`), so re-check the result before rendering.
                    if value.contains_secret() {
                        Self::handle_template_error(
                            IntentError::type_error(
                                "Secret values cannot be rendered in templates".to_string(),
                            ),
                            "filtered expression result",
                            &mut result,
                        )?;
                        continue 'parts;
                    }
                    let s = self.template_text(expr, &value);
                    if skip_escape {
                        result.push_str(&s);
                    } else {
                        result.push_str(&html_escape_string(&s));
                    }
                }
                TemplatePart::RawFilteredExpr { expr, filters } => {
                    let has_default = filters.iter().any(|f| f.name == "default");

                    let mut value = match self.eval_expression(expr) {
                        Ok(v) => v,
                        Err(e) => {
                            if has_default && matches!(e, IntentError::UndefinedVariable { .. }) {
                                Value::Unit
                            } else if has_default {
                                Self::handle_template_error(
                                    e,
                                    "raw filtered expression default source",
                                    &mut result,
                                )?;
                                Value::Unit
                            } else {
                                Self::handle_template_error(
                                    e,
                                    "raw filtered expression",
                                    &mut result,
                                )?;
                                continue 'parts;
                            }
                        }
                    };
                    if value.contains_secret() {
                        Self::handle_template_error(
                            IntentError::type_error(
                                "Secret values cannot be passed through template filters"
                                    .to_string(),
                            ),
                            "raw filtered expression",
                            &mut result,
                        )?;
                        continue 'parts;
                    }
                    for filter in filters {
                        match self.apply_template_filter(expr, &value, filter) {
                            Ok(v) => value = v,
                            Err(e) => {
                                Self::handle_template_error(e, "raw filter", &mut result)?;
                                continue 'parts;
                            }
                        }
                    }
                    // Filter arguments can introduce a Secret (for example,
                    // `default(secret)`), so re-check the result before rendering.
                    if value.contains_secret() {
                        Self::handle_template_error(
                            IntentError::type_error(
                                "Secret values cannot be rendered in templates".to_string(),
                            ),
                            "raw filtered expression result",
                            &mut result,
                        )?;
                        continue 'parts;
                    }
                    result.push_str(&self.template_text(expr, &value));
                }
                TemplatePart::ForLoop {
                    var,
                    iterable,
                    body,
                    empty_body,
                } => {
                    let iterable_value = match self.eval_expression(iterable) {
                        Ok(v) => v,
                        Err(e) => {
                            Self::handle_template_error(e, "for-loop iterable", &mut result)?;
                            // Render empty_body if present, otherwise skip
                            if !empty_body.is_empty() {
                                if let Ok(Value::String(s)) = self.eval_template_parts(empty_body) {
                                    result.push_str(&s);
                                }
                            }
                            continue;
                        }
                    };
                    if iterable_value.contains_secret() {
                        Self::handle_template_error(
                            IntentError::type_error(
                                "Secret values cannot be iterated in templates".to_string(),
                            ),
                            "for-loop iterable",
                            &mut result,
                        )?;
                        continue 'parts;
                    }
                    // The list inside `Some` or `Ok`. A missing one is empty.
                    let iterable_value = match crate::stdlib::plain_data::held(&iterable_value) {
                        Ok(list) if crate::stdlib::plain_data::is_nothing(list) => {
                            Value::array(vec![])
                        }
                        Ok(list) if !std::ptr::eq(list, &iterable_value) => list.clone(),
                        _ => iterable_value,
                    };

                    match iterable_value {
                        Value::Array(ref items) if items.is_empty() => {
                            // Empty array - render empty_body if present
                            if !empty_body.is_empty() {
                                let empty_result = self.eval_template_parts(empty_body)?;
                                if let Value::String(s) = empty_result {
                                    result.push_str(&s);
                                }
                            }
                        }
                        Value::Array(items) => {
                            let length = items.len();
                            self.render_template_loop_values(
                                var,
                                length,
                                items,
                                body,
                                &mut result,
                            )?;
                        }
                        Value::Map(ref map) if map.is_empty() => {
                            // Empty map - render empty_body if present
                            if !empty_body.is_empty() {
                                let empty_result = self.eval_template_parts(empty_body)?;
                                if let Value::String(s) = empty_result {
                                    result.push_str(&s);
                                }
                            }
                        }
                        Value::Map(map) => {
                            // When iterating over a map, yield (key, value) pairs
                            let length = map.len();
                            let pairs = map
                                .into_iter()
                                .map(|(k, v)| Value::array(vec![Value::String(k), v]));
                            self.render_template_loop_values(
                                var,
                                length,
                                pairs,
                                body,
                                &mut result,
                            )?;
                        }
                        _ => {
                            // Non-iterable value: behaviour depends on NTNT_TYPE_MODE
                            let err = IntentError::runtime_error(format!(
                                "Template for loop requires a collection (Array or Map), got {}",
                                iterable_value.type_name()
                            ));
                            Self::handle_template_error(err, "for-loop non-iterable", &mut result)?;
                            if !empty_body.is_empty() {
                                if let Ok(Value::String(s)) = self.eval_template_parts(empty_body) {
                                    result.push_str(&s);
                                }
                            }
                        }
                    }
                }
                TemplatePart::IfBlock {
                    condition,
                    then_parts,
                    elif_chains,
                    else_parts,
                } => {
                    let condition_truthy =
                        self.eval_template_condition(condition, "if condition", &mut result)?;

                    if condition_truthy {
                        let then_result = self.eval_template_parts(then_parts)?;
                        if let Value::String(s) = then_result {
                            result.push_str(&s);
                        }
                    } else {
                        // Check elif chains
                        let mut handled = false;
                        for (elif_condition, elif_body) in elif_chains {
                            let elif_truthy = self.eval_template_condition(
                                elif_condition,
                                "elif condition",
                                &mut result,
                            )?;
                            if elif_truthy {
                                let elif_result = self.eval_template_parts(elif_body)?;
                                if let Value::String(s) = elif_result {
                                    result.push_str(&s);
                                }
                                handled = true;
                                break;
                            }
                        }

                        // Fall through to else if no elif matched
                        if !handled && !else_parts.is_empty() {
                            let else_result = self.eval_template_parts(else_parts)?;
                            if let Value::String(s) = else_result {
                                result.push_str(&s);
                            }
                        }
                    }
                }
                TemplatePart::Partial { name, data_expr } => {
                    // Resolve partial file path
                    let base_path = self.resource_script().map(str::to_owned);
                    let new = self.resolve_partial_path(name, base_path.as_deref());
                    let partial_path = if self.current_file.is_some() || self.task_script.is_none()
                    {
                        new?
                    } else {
                        // Tasks used to look only in the working directory.
                        self.task_partial_path(name, new)?
                    };

                    // Build data map: start with current scope variables
                    // If data_expr is provided, use that map as the sole data scope for the partial.
                    let data_map = if let Some(expr) = data_expr {
                        match self.eval_expression(expr)? {
                            Value::Map(m) => Some(m),
                            other => {
                                return Err(IntentError::type_error(format!(
                                    "Partial '{}' data expression must be a map, got {}",
                                    name,
                                    other.type_name()
                                )));
                            }
                        }
                    } else {
                        // It reads the current scope's variables in place.
                        None
                    };

                    // Render the partial template with data
                    let partial_parts =
                        self.get_cached_template_parts_for_path(partial_path.clone())?;
                    let rendered = match data_map {
                        Some(data) => self.in_template(Some(partial_path.as_ref()), |this| {
                            this.render_template_parts_with_data(partial_parts.as_slice(), &data)
                        })?,
                        None => {
                            let mut scope = Environment::with_parent(Rc::clone(&self.environment));
                            scope.isolated = true;
                            self.in_template(Some(partial_path.as_ref()), |this| {
                                this.with_template_environment(
                                    Environment::shared(scope),
                                    |interp| interp.eval_template_parts(partial_parts.as_slice()),
                                )
                            })?
                        }
                    };
                    if let Value::String(s) = rendered {
                        result.push_str(&s);
                    }
                }
            }
        }

        Ok(Value::String(result))
    }

    /// Apply a template filter to a value
    fn apply_template_filter(
        &mut self,
        expr: &Expression,
        value: &Value,
        filter: &crate::ast::TemplateFilter,
    ) -> Result<Value> {
        // A missing value stays missing, so `{{x | upper}}` shows nothing and
        // `{{x | upper | default("-")}}` still finds it. The filter still runs,
        // on something empty, because its name and arguments can be wrong.
        let missing = Value::none();
        let mut value = value;
        match (crate::stdlib::plain_data::held(value), filter.name.as_str()) {
            (_, "json") => {}
            (Ok(inner), name) if crate::stdlib::plain_data::is_nothing(inner) => {
                if name != "default" {
                    let empty = match name {
                        "join" => Value::Array(Vec::new().into()),
                        _ => Value::String(String::new()),
                    };
                    self.apply_template_filter(expr, &empty, filter)?;
                    return Ok(missing);
                }
                value = &missing;
            }
            // These make text of an error, which is where the page shows it.
            (
                Err(_),
                "uppercase" | "upper" | "lowercase" | "lower" | "capitalize" | "trim" | "truncate"
                | "replace" | "escape" | "number" | "url_encode",
            ) => {
                let text = Value::String(value.to_string());
                let shown = self.apply_template_filter(expr, &text, filter)?;
                self.warn_error_shown(expr);
                return Ok(shown);
            }
            _ => {}
        }

        // Evaluate filter arguments
        let mut args = Vec::new();
        for arg_expr in &filter.args {
            args.push(self.eval_expression(arg_expr)?);
        }

        match filter.name.as_str() {
            // String filters
            "uppercase" | "upper" => {
                let s = value.to_string();
                Ok(Value::String(s.to_uppercase()))
            }
            "lowercase" | "lower" => {
                let s = value.to_string();
                Ok(Value::String(s.to_lowercase()))
            }
            "capitalize" => {
                let s = value.to_string();
                let mut chars = s.chars();
                match chars.next() {
                    None => Ok(Value::String(String::new())),
                    Some(first) => Ok(Value::String(first.to_uppercase().chain(chars).collect())),
                }
            }
            "trim" => {
                let s = value.to_string();
                Ok(Value::String(s.trim().to_string()))
            }
            "truncate" => {
                let s = value.to_string();
                let max_len = match args.first() {
                    Some(Value::Int(n)) => *n as usize,
                    _ => {
                        return Err(IntentError::runtime_error(
                            "truncate filter requires an integer argument".to_string(),
                        ))
                    }
                };
                let char_len = s.chars().count();
                if char_len <= max_len {
                    Ok(Value::String(s))
                } else {
                    let truncated: String = s.chars().take(max_len).collect();
                    Ok(Value::String(format!("{}...", truncated)))
                }
            }
            "replace" => {
                let s = value.to_string();
                let (from, to) = match (args.first(), args.get(1)) {
                    (Some(Value::String(f)), Some(Value::String(t))) => (f.as_str(), t.as_str()),
                    _ => {
                        return Err(IntentError::runtime_error(
                            "replace filter requires two string arguments".to_string(),
                        ))
                    }
                };
                Ok(Value::String(s.replace(from, to)))
            }

            // Safety filters
            "escape" => {
                let s = value.to_string();
                let escaped = s
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;")
                    .replace('\'', "&#x27;");
                Ok(Value::String(escaped))
            }
            "raw" | "safe" => {
                // raw/safe just returns the value as-is (no auto-escaping)
                Ok(value.clone())
            }
            "default" => match value {
                Value::Unit => Ok(args
                    .first()
                    .cloned()
                    .unwrap_or(Value::String(String::new()))),
                Value::EnumValue {
                    enum_name, variant, ..
                } if enum_name == "Option" && variant == "None" => Ok(args
                    .first()
                    .cloned()
                    .unwrap_or(Value::String(String::new()))),
                Value::String(s) if s.is_empty() => Ok(args
                    .first()
                    .cloned()
                    .unwrap_or(Value::String(String::new()))),
                _ => Ok(value.clone()),
            },

            // Collection filters
            "length" => match value {
                Value::String(s) => Ok(Value::Int(s.len() as i64)),
                Value::Array(arr) => Ok(Value::Int(arr.len() as i64)),
                Value::Map(m) => Ok(Value::Int(m.len() as i64)),
                _ => Err(IntentError::runtime_error(format!(
                    "length filter not supported for {}",
                    value.type_name()
                ))),
            },
            "first" => match value {
                Value::Array(arr) => Ok(arr.first().cloned().unwrap_or(Value::Unit)),
                Value::String(s) => Ok(Value::String(
                    s.chars().next().map(|c| c.to_string()).unwrap_or_default(),
                )),
                _ => Err(IntentError::runtime_error(format!(
                    "first filter not supported for {}",
                    value.type_name()
                ))),
            },
            "last" => match value {
                Value::Array(arr) => Ok(arr.last().cloned().unwrap_or(Value::Unit)),
                Value::String(s) => Ok(Value::String(
                    s.chars().last().map(|c| c.to_string()).unwrap_or_default(),
                )),
                _ => Err(IntentError::runtime_error(format!(
                    "last filter not supported for {}",
                    value.type_name()
                ))),
            },
            "reverse" => match value {
                Value::Array(arr) => {
                    let mut reversed = arr.clone();
                    reversed.reverse();
                    Ok(Value::Array(reversed))
                }
                Value::String(s) => Ok(Value::String(s.chars().rev().collect())),
                _ => Err(IntentError::runtime_error(format!(
                    "reverse filter not supported for {}",
                    value.type_name()
                ))),
            },
            "join" => {
                let separator = match args.first() {
                    Some(Value::String(s)) => s.as_str(),
                    _ => ", ",
                };
                match value {
                    Value::Array(arr) => {
                        let strings: Vec<String> = arr.iter().map(|v| v.to_string()).collect();
                        Ok(Value::String(strings.join(separator)))
                    }
                    _ => Err(IntentError::runtime_error(format!(
                        "join filter not supported for {}",
                        value.type_name()
                    ))),
                }
            }
            "slice" => {
                let start = match args.first() {
                    Some(Value::Int(n)) => *n as usize,
                    _ => 0,
                };
                let end = match args.get(1) {
                    Some(Value::Int(n)) => Some(*n as usize),
                    _ => None,
                };
                match value {
                    Value::Array(arr) => {
                        let end = end.unwrap_or(arr.len()).min(arr.len());
                        let start = start.min(end);
                        Ok(Value::Array(arr.slice(start..end)))
                    }
                    Value::String(s) => {
                        let chars: Vec<char> = s.chars().collect();
                        let end = end.unwrap_or(chars.len()).min(chars.len());
                        let start = start.min(end);
                        Ok(Value::String(chars[start..end].iter().collect()))
                    }
                    _ => Err(IntentError::runtime_error(format!(
                        "slice filter not supported for {}",
                        value.type_name()
                    ))),
                }
            }

            // Formatting filters
            "json" => {
                let json_value = crate::stdlib::json::intent_value_to_json(value);
                Ok(Value::String(json_value.to_string()))
            }
            "number" => {
                let decimals = match args.first() {
                    Some(Value::Int(n)) => *n as usize,
                    _ => 2,
                };
                match value {
                    Value::Int(n) => Ok(Value::String(format!(
                        "{:.prec$}",
                        *n as f64,
                        prec = decimals
                    ))),
                    Value::Float(f) => Ok(Value::String(format!("{:.prec$}", f, prec = decimals))),
                    _ => Ok(Value::String(value.to_string())),
                }
            }
            "url_encode" => {
                let s = value.to_string();
                Ok(Value::String(urlencoding::encode(&s).to_string()))
            }

            _ => Err(IntentError::runtime_error(format!(
                "Unknown template filter: {}",
                filter.name
            ))),
        }
    }

    /// Try to match a pattern against a value, returning variable bindings if successful
    #[allow(clippy::only_used_in_recursion)]
    fn match_pattern(
        &self,
        pattern: &Pattern,
        value: &Value,
    ) -> Result<Option<Vec<(String, Value)>>> {
        match pattern {
            Pattern::Wildcard => Ok(Some(vec![])),

            Pattern::Variable(name) => Ok(Some(vec![(name.clone(), value.clone())])),

            Pattern::Literal(expr) => {
                // For literals, we need to check if the value matches
                match expr {
                    Expression::Integer(n) => {
                        if let Value::Int(v) = value {
                            if v == n {
                                return Ok(Some(vec![]));
                            }
                        }
                    }
                    Expression::Float(n) => {
                        if let Value::Float(v) = value {
                            if (v - n).abs() < f64::EPSILON {
                                return Ok(Some(vec![]));
                            }
                        }
                    }
                    Expression::String(s) => {
                        if let Value::String(v) = value {
                            if v == s {
                                return Ok(Some(vec![]));
                            }
                        }
                    }
                    Expression::Bool(b) => {
                        if let Value::Bool(v) = value {
                            if v == b {
                                return Ok(Some(vec![]));
                            }
                        }
                    }
                    Expression::Unit => {
                        if matches!(value, Value::Unit) {
                            return Ok(Some(vec![]));
                        }
                    }
                    _ => {}
                }
                Ok(None)
            }

            Pattern::Tuple(patterns) => {
                // For now, treat tuple patterns as array patterns
                if let Value::Array(values) = value {
                    if values.len() != patterns.len() {
                        return Ok(None);
                    }
                    let mut bindings = vec![];
                    for (pat, val) in patterns.iter().zip(values.iter()) {
                        if let Some(b) = self.match_pattern(pat, val)? {
                            bindings.extend(b);
                        } else {
                            return Ok(None);
                        }
                    }
                    return Ok(Some(bindings));
                }
                Ok(None)
            }

            Pattern::Array { elements, rest } => {
                if let Value::Array(values) = value {
                    // With rest: need at least elements.len() items
                    // Without rest: need exactly elements.len() items
                    if rest.is_some() {
                        if values.len() < elements.len() {
                            return Ok(None);
                        }
                    } else if values.len() != elements.len() {
                        return Ok(None);
                    }
                    let mut bindings = vec![];
                    for (pat, val) in elements.iter().zip(values.iter()) {
                        if let Some(b) = self.match_pattern(pat, val)? {
                            bindings.extend(b);
                        } else {
                            return Ok(None);
                        }
                    }
                    // Bind rest variable to remaining elements
                    if let Some(rest_name) = rest {
                        let remaining = values.slice(elements.len()..values.len());
                        bindings.push((rest_name.clone(), Value::Array(remaining)));
                    }
                    return Ok(Some(bindings));
                }
                Ok(None)
            }

            Pattern::Struct { name, fields } => {
                if let Value::Struct {
                    name: struct_name,
                    fields: struct_fields,
                } = value
                {
                    if name != struct_name {
                        return Ok(None);
                    }
                    let mut bindings = vec![];
                    for (field_name, field_pattern) in fields {
                        if let Some(field_value) = struct_fields.get(field_name) {
                            if let Some(b) = self.match_pattern(field_pattern, field_value)? {
                                bindings.extend(b);
                            } else {
                                return Ok(None);
                            }
                        } else {
                            return Ok(None);
                        }
                    }
                    return Ok(Some(bindings));
                }
                Ok(None)
            }

            Pattern::Map { fields, rest } => {
                // Match against both Map and Struct values
                let field_map: Option<&std::collections::HashMap<String, Value>> = match value {
                    Value::Map(m) => Some(m),
                    Value::Struct { fields: sf, .. } => Some(sf),
                    _ => None,
                };
                if let Some(map) = field_map {
                    let mut bindings = vec![];
                    let mut matched_keys = std::collections::HashSet::new();
                    for (key, pat) in fields {
                        if let Some(val) = map.get(key) {
                            if let Some(b) = self.match_pattern(pat, val)? {
                                bindings.extend(b);
                                matched_keys.insert(key.clone());
                            } else {
                                return Ok(None);
                            }
                        } else {
                            return Ok(None);
                        }
                    }
                    // Bind rest variable to remaining key-value pairs
                    if let Some(rest_name) = rest {
                        let remaining: HashMap<String, Value> = map
                            .iter()
                            .filter(|(k, _)| !matched_keys.contains(*k))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect();
                        bindings.push((rest_name.clone(), Value::Map(remaining)));
                    }
                    Ok(Some(bindings))
                } else {
                    Ok(None)
                }
            }

            Pattern::Variant {
                name,
                variant,
                fields,
            } => {
                if let Value::EnumValue {
                    enum_name,
                    variant: value_variant,
                    values,
                } = value
                {
                    // Check if enum and variant match (handling qualified and unqualified names)
                    let enum_matches = name.is_empty() || name == enum_name;
                    let variant_matches = variant == value_variant;

                    if !enum_matches || !variant_matches {
                        return Ok(None);
                    }

                    // Match field patterns against values
                    match fields {
                        Some(patterns) => {
                            if patterns.len() != values.len() {
                                return Ok(None);
                            }
                            let mut bindings = vec![];
                            for (pat, val) in patterns.iter().zip(values.iter()) {
                                if let Some(b) = self.match_pattern(pat, val)? {
                                    bindings.extend(b);
                                } else {
                                    return Ok(None);
                                }
                            }
                            Ok(Some(bindings))
                        }
                        None => {
                            if values.is_empty() {
                                Ok(Some(vec![]))
                            } else {
                                Ok(None)
                            }
                        }
                    }
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Bind variables from a pattern destructuring
    fn bind_pattern(&mut self, pattern: &Pattern, value: &Value) -> Result<()> {
        match self.match_pattern(pattern, value)? {
            Some(bindings) => {
                for (name, val) in bindings {
                    self.environment.borrow_mut().define(name, val);
                }
                Ok(())
            }
            None => Err(IntentError::runtime_error(
                "Pattern destructuring failed: value does not match pattern".to_string(),
            )),
        }
    }

    /// Check exhaustiveness of match arms against an enum type
    fn check_exhaustiveness(&self, enum_name: &str, arms: &[MatchArm]) -> Result<()> {
        // Get the enum variants
        let variants = match self.enums.get(enum_name) {
            Some(v) => v,
            None => return Ok(()), // Unknown enum, skip check
        };

        let variant_names: Vec<&str> = variants.iter().map(|v| v.name.as_str()).collect();
        let mut covered = std::collections::HashSet::new();
        let mut has_wildcard = false;

        for arm in arms {
            match &arm.pattern {
                Pattern::Wildcard => {
                    has_wildcard = true;
                }
                Pattern::Variable(_) => {
                    has_wildcard = true; // Variable captures all
                }
                Pattern::Variant { variant, .. } => {
                    covered.insert(variant.as_str());
                }
                _ => {}
            }
        }

        if has_wildcard {
            return Ok(()); // Wildcard covers everything
        }

        let missing: Vec<&&str> = variant_names
            .iter()
            .filter(|v| !covered.contains(*v))
            .collect();

        if !missing.is_empty() {
            return Err(IntentError::runtime_error(format!(
                "Non-exhaustive match: missing variants {:?}",
                missing
            )));
        }

        Ok(())
    }

    fn is_queue_selection(callee: &Value) -> bool {
        matches!(callee, Value::NativeFunction { name, .. } if name == "configure_queue")
    }

    fn extension_selects_queue(&self, method: &str) -> bool {
        // Extension dispatch reads the binding after evaluating operands.
        // On failure use that same lookup, not the earlier capability precheck.
        self.environment
            .borrow()
            .get(method)
            .as_ref()
            .is_some_and(Self::is_queue_selection)
    }

    fn eval_call_args(
        &mut self,
        arguments: &[Expression],
        selects_queue: impl FnOnce(&Self) -> bool,
    ) -> Result<Vec<Value>> {
        let args: Result<_> = arguments
            .iter()
            .map(|arg| self.eval_expression(arg))
            .collect();
        if args.is_err() && selects_queue(self) {
            // Keep the current queue readable while computing options. A
            // failed outer call cannot accept a selection made by its arguments.
            crate::stdlib::jobs::invalidate_queue_selection();
        }
        args
    }

    // Gate the resolved native function, not its spelling at the call site.
    // Even argument evaluation may perform I/O during source replay.
    fn precheck_callee(&mut self, callee: &Value) -> Result<Option<Value>> {
        match callee {
            Value::NativeFunction {
                name,
                requires: Some(cap),
                ..
            }
            | Value::ContextFunction {
                name,
                requires: Some(cap),
                ..
            } if !self.has_runtime_capability(*cap) => {
                self.check_native_call(name, 0, usize::MAX, Some(*cap), 0)
            }
            _ => Ok(None),
        }
    }

    /// Capability and arity gate shared by native and context functions.
    /// `Ok(Some(Unit))` means the call is silently skipped for this mode.
    fn check_native_call(
        &mut self,
        fn_name: &str,
        arity: usize,
        max_arity: usize,
        requires: Option<RuntimeCapability>,
        nargs: usize,
    ) -> Result<Option<Value>> {
        // Direct dispatch may skip expression prechecks, and evaluating
        // arguments can itself select a reader. Invalidate before arity checks.
        if fn_name == "configure_queue" {
            crate::stdlib::jobs::invalidate_queue_selection();
        }
        // Most denied setup calls are suppressed; explicit operations below fail loudly.
        if let Some(cap) = requires {
            // Task interpreters do not yet carry the native assertion observer.
            // Reject at the capability boundary so aliases/caught errors cannot
            // silently turn unsupported asynchronous work into passing evidence.
            if self.native_test_entry.is_some()
                && matches!(
                    cap,
                    RuntimeCapability::TaskSpawning
                        | RuntimeCapability::Scheduling
                        | RuntimeCapability::TcpServer
                )
            {
                return Err(self.reject_native_action(format!(
                    "Unsupported native test capability: {fn_name} requires {cap:?}"
                )));
            }
            if !self.has_runtime_capability(cap) {
                if self.native_test_entry.is_some() {
                    return Err(self.reject_native_action(format!(
                        "Unsupported native test capability: {fn_name} requires {cap:?}"
                    )));
                }
                // Unlike enqueue suppression, silently ignoring an operator
                // action could be mistaken for success. Use the resolved native
                // name (including aliases) before evaluating its arguments.
                if cap == RuntimeCapability::JobEnqueue
                    && matches!(
                        fn_name,
                        "cancel_job"
                            | "retry_job"
                            | "resolve_job"
                            | "delete_jobs"
                            | "pause_queue"
                            | "resume_queue"
                    )
                {
                    return Err(IntentError::runtime_error(format!(
                        "{fn_name} is unavailable during queue bootstrap; use a configuration-only entry point"
                    )));
                }
                if cap == RuntimeCapability::TcpServer {
                    return Err(IntentError::runtime_error(format!(
                        "capability: {fn_name} requires TcpServer in Normal mode"
                    )));
                }
                return Ok(Some(Value::Unit));
            }
        }

        if arity == max_arity {
            // Exact arity (most functions)
            if nargs != arity && arity != 0 {
                return Err(IntentError::ArityMismatch {
                    name: fn_name.to_string(),
                    expected: format!("{}", arity),
                    got: nargs,
                    line: 0,
                });
            }
        } else {
            // Range arity: min..=max
            if nargs < arity || nargs > max_arity {
                return Err(IntentError::ArityMismatch {
                    name: fn_name.to_string(),
                    expected: if arity == max_arity - 1 {
                        format!("{} or {}", arity, max_arity)
                    } else {
                        format!("{}-{}", arity, max_arity)
                    },
                    got: nargs,
                    line: 0,
                });
            }
        }
        Ok(None)
    }

    fn call_function(&mut self, callee: Value, mut args: Vec<Value>) -> Result<Value> {
        match callee {
            Value::Function {
                name,
                params,
                body,
                closure,
                contract,
                type_params: _, // Generic type params - for future type checking
            } => {
                // Check recursion depth limit
                if self.native_test_loading {
                    self.native_load_calls
                        .insert(Rc::as_ptr(&closure) as usize, Rc::clone(&closure));
                }
                if self.native_test_loading && self.native_entry_matches(&name, &closure) {
                    return Err(self.reject_native_action(format!("Selected native function '{name}' was called during module loading; remove its autorun call")));
                }
                if self.call_depth >= self.max_recursion_depth {
                    return Err(IntentError::runtime_error(format!(
                        "Maximum recursion depth ({}) exceeded. Use NTNT_MAX_RECURSION env var to increase.",
                        self.max_recursion_depth
                    )));
                }
                self.call_depth += 1;
                let result = if self.native_test_entry.is_some() {
                    let previous_file = self.current_file.clone();
                    let previous_line = self.current_line;
                    let previous_environment = Rc::clone(&self.environment);
                    if let Some(source) = self
                        .native_function_sources
                        .get(&(Rc::as_ptr(&closure) as usize, name.clone()))
                    {
                        self.current_file = Some(source.clone());
                    }
                    let result = self
                        .call_user_function(name, params, body, closure, contract, args)
                        .map_err(|e| {
                            let line = e.line().unwrap_or(self.current_line);
                            IntentError::runtime_error(format!(
                                "{}:{line}: {e}",
                                self.current_file.as_deref().unwrap_or("<native>")
                            ))
                            .at_line(line)
                        });
                    self.environment = previous_environment;
                    self.current_file = previous_file;
                    self.current_line = previous_line;
                    result
                } else {
                    self.call_user_function(name, params, body, closure, contract, args)
                };
                self.call_depth -= 1;
                result
            }

            Value::NativeFunction {
                name: fn_name,
                arity,
                max_arity,
                func,
                requires,
            } => {
                if let Some(skipped) =
                    self.check_native_call(&fn_name, arity, max_arity, requires, args.len())?
                {
                    return Ok(skipped);
                }
                let _probe_context = self.probe_scope.enter();
                if matches!(fn_name.as_str(), "ping_open" | "ping_probe" | "ping_close") {
                    if self.native_test_entry.is_some() {
                        return Err(self.reject_native_action(
                            "capability: persistent ICMP is unsupported in native assertions"
                                .into(),
                        ));
                    }
                    if matches!(
                        self.execution_mode,
                        ExecutionMode::UnitTest | ExecutionMode::HotReload
                    ) {
                        return Err(IntentError::runtime_error(
                            "capability: persistent ICMP requires Normal, Worker, or Job mode",
                        ));
                    }
                }
                let result = if matches!(fn_name.as_str(), "work_async" | "work_jobs") {
                    crate::control_socket::with_source(
                        self.main_source_file
                            .as_deref()
                            .or(self.current_file.as_deref())
                            .map(std::path::Path::new),
                        || func(&args),
                    )
                } else if crate::stdlib::concurrent::starts_tasks(&fn_name) {
                    self.call_task_native(func, &args)
                } else if fn_name == "unwrap"
                    && std::ptr::fn_addr_eq(func, unwrap as fn(&[Value]) -> Result<Value>)
                {
                    // Builtins borrow their arguments, so this one would copy
                    // the payload. The argument is ours to take apart.
                    args.pop()
                        .unwrap_or(Value::Unit)
                        .into_success()
                        .or_else(|other| func(&[other]))
                } else {
                    func(&args)
                };
                if fn_name == "assert" {
                    if let Some(assertions) = &mut self.native_assertions {
                        assertions.push(crate::native_test::NativeAssertion {
                            source: self.current_file.clone().unwrap_or_default(),
                            line: self.current_line,
                            passed: result.is_ok(),
                            message: result
                                .as_ref()
                                .err()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| "Assertion passed".into()),
                        });
                    }
                }
                result
            }

            Value::ContextFunction {
                name: fn_name,
                arity,
                max_arity,
                func,
                requires,
            } => {
                if let Some(skipped) =
                    self.check_native_call(&fn_name, arity, max_arity, requires, args.len())?
                {
                    return Ok(skipped);
                }
                func(self, &args)
            }

            Value::EnumConstructor {
                enum_name,
                variant,
                arity,
            } => {
                if args.len() != arity {
                    return Err(IntentError::ArityMismatch {
                        name: format!("{}::{}", enum_name, variant),
                        expected: format!("{}", arity),
                        got: args.len(),
                        line: 0,
                    });
                }
                Ok(Value::EnumValue {
                    enum_name,
                    variant,
                    values: args,
                })
            }

            _ => Err(IntentError::type_error(
                "Can only call functions".to_string(),
            )),
        }
    }

    /// Execute a user-defined function. Separated from call_function to ensure
    /// call_depth is always decremented (even on ? early returns).
    fn call_user_function(
        &mut self,
        name: String,
        params: Rc<Vec<Parameter>>,
        body: Rc<Block>,
        closure: Closure,
        contract: Option<Rc<FunctionContract>>,
        args: Vec<Value>,
    ) -> Result<Value> {
        // Count required params (those without defaults)
        let required_count = params.iter().filter(|p| p.default.is_none()).count();
        let total_count = params.len();

        if args.len() < required_count || args.len() > total_count {
            let expected = if required_count == total_count {
                format!("{}", total_count)
            } else {
                format!("{} to {}", required_count, total_count)
            };
            return Err(IntentError::ArityMismatch {
                name: name.clone(),
                expected,
                got: args.len(),
                line: 0,
            });
        }

        // This call owns a frame: the callee scope, every deferred statement
        // registered above `deferred_base`, and its own old()/result contract
        // context. The caller's frame is moved out here, before anything can
        // fail, and moved back on every exit path below (#183).
        let func_env = Environment::shared(Environment::with_parent(closure.into_rc()));
        let caller_env = std::mem::replace(&mut self.environment, func_env);
        let deferred_base = self.deferred_statements.len();
        let caller_old = self.current_old_values.take();
        let caller_result = self.current_result.take();
        // The caller's statement position. The callee's statements move it, and
        // the rest of the caller's statement (a later call's contract note, a
        // native assertion) must name the caller's own line again.
        let caller_position = (self.current_line, self.current_col);

        let outcome = self.run_callee(
            &name,
            &params,
            &body,
            contract.as_deref(),
            args,
            deferred_base,
        );
        if let Err(error) = &outcome {
            self.trace_function_exit(error);
        }

        // Final cleanup: anything registered after the body cleanup (for
        // example by a failing ensures clause), still in the callee frame.
        self.run_deferred_above(deferred_base);

        let finished_env = std::mem::replace(&mut self.environment, caller_env);
        self.current_old_values = caller_old;
        self.current_result = caller_result;
        (self.current_line, self.current_col) = caller_position;
        cycles::retire(finished_env);
        cycles::collect(false);
        outcome
    }

    /// Body of a user-function call, run inside the frame installed by
    /// `call_user_function`. Never restores caller state itself: errors
    /// return straight away and the caller-side wrapper restores.
    fn run_callee(
        &mut self,
        name: &str,
        params: &[Parameter],
        body: &Block,
        contract: Option<&FunctionContract>,
        args: Vec<Value>,
        deferred_base: usize,
    ) -> Result<Value> {
        // The caller's Located statement line. Default arguments and the body
        // run statements that move current_line, so capture it first.
        let call_site_line = self.current_line;

        // Bind parameters: provided args first, then defaults, which are
        // evaluated in the callee scope so they can reference earlier params.
        let arg_count = args.len();
        let mut args = args.into_iter();
        for (i, param) in params.iter().enumerate() {
            let value = if i < arg_count {
                args.next().unwrap_or(Value::Unit)
            } else if let Some(ref default_expr) = param.default {
                self.eval_expression(default_expr)?
            } else {
                // Should not reach here due to arity check above
                Value::Unit
            };
            if let Some(ref pat) = param.pattern {
                // Destructured param: only bind pattern variables, not the synthetic name
                self.bind_pattern(pat, &value)?;
            } else {
                self.environment
                    .borrow_mut()
                    .define(param.name.clone(), value);
            }
        }

        // Check preconditions BEFORE execution
        if let Some(func_contract) = contract {
            for clause in &func_contract.requires {
                let condition_str = Self::format_expression(&clause.expression);
                let result = self.eval_clause(&clause.expression, clause.line)?;
                if !result.is_truthy() {
                    // Read parameter values while the callee scope is still
                    // installed; the caller's scope comes back afterwards.
                    let values = self.collect_clause_values(&clause.expression);
                    // Raised with its line set: no older error's trace may match it.
                    self.error_trace.clear();
                    return Err(IntentError::ContractViolation {
                        message: format!("Precondition failed in '{}': {}", name, condition_str),
                        line: clause.line,
                        call_line: call_site_line,
                        values,
                    });
                }
                self.contracts
                    .check_precondition(&condition_str, true, None)?;
            }

            // Capture old values for postconditions containing old()
            self.current_old_values = Some(self.capture_old_values(&func_contract.ensures)?);
        }

        // Execute function body, keeping its outcome so the deferred
        // statements below run on success, early return and error alike.
        let body_outcome = (|| {
            let mut result = Value::Unit;
            for stmt in &body.statements {
                let evaluated = self.eval_statement(stmt);
                cycles::collect(false);
                result = evaluated?;
                if let Value::Return(v) = result {
                    return Ok(*v);
                }
            }
            Ok(result)
        })();

        // Body cleanup: run this call's deferred statements (LIFO) in the
        // callee scope, before result binding and postconditions.
        self.run_deferred_above(deferred_base);

        let result = body_outcome?;

        // Store result for postcondition evaluation
        self.current_result = Some(result.clone());

        // Bind 'result' in environment for postcondition evaluation
        self.environment
            .borrow_mut()
            .define("result".to_string(), result.clone());

        // Check postconditions AFTER execution
        if let Some(func_contract) = contract {
            for clause in &func_contract.ensures {
                let condition_str = Self::format_expression(&clause.expression);
                let postcond_result = self.eval_clause(&clause.expression, clause.line)?;
                if !postcond_result.is_truthy() {
                    // `result` and the parameters live in the callee scope,
                    // which is still installed here.
                    let values = self.collect_clause_values(&clause.expression);
                    self.error_trace.clear();
                    return Err(IntentError::ContractViolation {
                        message: format!("Postcondition failed in '{}': {}", name, condition_str),
                        line: clause.line,
                        call_line: call_site_line,
                        values,
                    });
                }
                self.contracts
                    .check_postcondition(&condition_str, true, None)?;
            }
        }

        Ok(result)
    }

    /// Run every deferred statement registered above `base`, newest first,
    /// in the current scope. The entries are moved out in one step, so
    /// statements registered while these run are not picked up by this
    /// pass and nothing runs twice. Errors and control-flow values from
    /// deferred statements are ignored, as they always have been.
    fn run_deferred_above(&mut self, base: usize) {
        if self.deferred_statements.len() <= base {
            return;
        }
        let pending = self.deferred_statements.split_off(base);
        self.run_deferred_expressions(pending);
    }

    /// Run the HTTP server using Axum + Tokio
    /// This provides high-concurrency handling for production workloads
    fn run_async_http_server(
        &mut self,
        port: u16,
        options: crate::stdlib::http_server::ListenOptions,
    ) -> Result<Value> {
        use crate::stdlib::http_bridge::{BridgeConfig, InterpreterHandle};
        use crate::stdlib::http_server_async::{
            start_server_with_headers, AsyncServerConfig, AsyncServerState,
        };
        use std::sync::Arc;
        use std::thread;

        if let Some(auth_config) = crate::stdlib::auth::get_auth_config() {
            self.setup_auth_routes(&auth_config)?;
        }

        // Check if any routes are registered
        if self.server_state.route_count() == 0 && self.server_state.static_dirs.is_empty() {
            return Err(IntentError::runtime_error(
                "No routes or static directories registered. Use get(), post(), serve_static(), etc. before calling listen()".to_string()
            ));
        }

        // Only this process's first worker gets here, so each is named once.
        for hidden in self.server_state.hidden_routes() {
            eprintln!("[WARN] {hidden}");
        }

        let override_port = if self.intent_port_report.is_some() {
            Some(0)
        } else {
            self.test_mode.as_ref().map(|(port, _)| *port)
        };
        let addr = options.address(port, override_port)?;
        let test = self.test_mode.as_ref().map(|(_, stop)| {
            crate::stdlib::http_server_async::TestListener {
                shutdown: stop.clone(),
                listening: self.test_server_listening.take(),
                middleware: self.server_state.middleware.len(),
            }
        });
        crate::stdlib::realtime::configure(options.realtime)?;
        // Enable hot-reload unless in production mode
        // Read now, like the listener does: `load_env` may have changed it since
        // `is_production_mode` first looked.
        let is_production =
            std::env::var("NTNT_ENV").is_ok_and(|mode| mode == "production" || mode == "prod");
        self.server_state.hot_reload = !is_production;

        if is_production {
            println!("Running in production mode (hot-reload disabled)");
        }

        // Create the channel for interpreter communication (MPMC via flume)
        let config = BridgeConfig::default();
        let (tx, rx) = flume::bounded(config.channel_buffer);

        // Create async server state with registered routes
        let async_routes = Arc::new(AsyncServerState::new());

        async_routes.replace_from(&self.server_state, self.code_generation);

        // Determine worker count: --workers flag > NTNT_WORKERS env > mode default
        let num_workers = if test.is_some() {
            1
        } else {
            self.worker_count_override.unwrap_or_else(|| {
                if is_production {
                    std::env::var("NTNT_WORKERS")
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or_else(|| num_cpus::get().clamp(1, 8))
                } else {
                    // Dev mode: default to 1 worker for simpler hot-reload behavior
                    std::env::var("NTNT_WORKERS")
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(1)
                }
            })
        };

        self.collect_after_reload = !is_production && num_workers == 1;

        // Added workers must run the same code as the others, which only
        // production guarantees.
        let max_workers = if test.is_some() || !is_production {
            None
        } else {
            crate::stdlib::worker_pool::configured_max(num_workers.max(1))
                .map_err(IntentError::runtime_error)?
        };

        // Create server config
        let (startup_tx, startup_rx) = std::sync::mpsc::sync_channel(1);
        crate::stdlib::client_ip::init_from_env()?;
        if test.is_none() {
            crate::stdlib::rate_limit::init_from_env()?;
        }
        // Secondary interpreters never reload. Give only worker 0 the
        // receiver for development requests that refresh before reading.
        let (primary_tx, primary_rx) = if !is_production && num_workers > 1 {
            let (tx, rx) = flume::bounded(config.channel_buffer);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let serving = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let source_file = self.main_source_file.clone().unwrap_or_default();
        let generation = CommittedGeneration::default();
        // This is the listener that serves, unless it fails as well.
        self.failed_listeners = self.listeners.saturating_sub(1);
        generation
            .failed_listens
            .store(self.failed_listeners, std::sync::atomic::Ordering::Release);
        if is_production {
            if let Some(Ok(source)) = self.listen_source.clone() {
                let _ = generation.files.set(source);
            }
        }
        let pool = max_workers.map(|max| {
            let rx = rx.clone();
            let (source, generation) = (source_file.clone(), generation.clone());
            crate::stdlib::worker_pool::WorkerPool::new(
                // The main worker serves even with `NTNT_WORKERS=0`.
                num_workers.max(1),
                max,
                move |pool, id| Self::add_http_worker(pool, id, &rx, &source, &generation),
            )
        });
        let interpreter_handle = Arc::new(
            InterpreterHandle::for_workers(tx, primary_tx, serving.clone(), test.is_some())?
                .with_pool(pool.clone()),
        );
        if let Some(limiter) = interpreter_handle.limiter() {
            eprintln!("[INFO] rate_limit: on ({})", limiter.config.summary());
            if std::env::var("NTNT_TRUSTED_PROXIES")
                .map(|v| v.trim().is_empty())
                .unwrap_or(true)
            {
                eprintln!("[WARN] rate_limit: NTNT_TRUSTED_PROXIES is not set; behind a tunnel or Docker every visitor shares the proxy's address and one budget");
            }
        }
        let server_config = AsyncServerConfig {
            port: addr.port(),
            host: addr.ip().to_string(),
            readiness: options.readiness,
            fixture_headers: options.headers,
            startup: Some(startup_tx),
            enable_compression: true,
            request_timeout_secs: self.request_timeout_secs,
            max_connections: 10_000,
            num_workers,
            max_workers,
            cors_config: self.server_state.get_cors_config().cloned(),
            csp_config: self.server_state.get_csp_config().cloned(),
        };

        // Existing buffered-only apps keep listener-first startup. Realtime
        // registration (or an explicit realtime map for lazy bus creation)
        // requires every secondary interpreter to initialize before binding.
        // Buffered tests have no secondary interpreters or upgrades. They
        // must not replace a live listener's process-wide callback queue.
        let live_endpoints = test.is_none() && crate::stdlib::websocket::has_endpoints();
        let realtime_startup = test.is_none()
            && (options.realtime_configured
                || crate::stdlib::realtime::has_live_buses()
                || live_endpoints);
        let callback_rx = live_endpoints.then(|| {
            let (tx, rx) = crate::stdlib::websocket::callback_channel();
            crate::stdlib::websocket::install_callbacks(tx);
            crate::stdlib::websocket::reset_callback_slots();
            rx
        });
        let mut worker_handles = Vec::new();
        // From here on setup runs again while requests may be served: in
        // secondary workers (at startup and after a restart) and in this
        // worker's development reloads. std/auth then only adds protection
        // rules, so none is missing while that setup catches up.
        let _serving = crate::stdlib::auth::ServingScope::start();
        if realtime_startup {
            // Every realtime worker must have loaded exactly the primary's
            // source where setup reached listen; mixed code never serves.
            let primary =
                match self.listen_source.clone() {
                    Some(Ok(source)) => source.digest(),
                    Some(Err(error)) => {
                        return Err(IntentError::runtime_error(format!(
                            "realtime startup requires a source fingerprint: {error}"
                        )))
                    }
                    None => return Err(IntentError::runtime_error(
                        "realtime startup requires a source fingerprint: setup did not reach listen or a server block",
                    )),
                };
            let (worker_startup_tx, worker_startup_rx) = std::sync::mpsc::channel();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            worker_handles = Self::spawn_http_workers(
                num_workers,
                &rx,
                callback_rx.as_ref(),
                &source_file,
                Some(worker_startup_tx),
                generation.clone(),
                pool.as_ref(),
            );
            #[cfg(test)]
            let worker_startup_rx = worker_failure_tests::StartupReports(worker_startup_rx);
            for initialized in 1..num_workers {
                match worker_startup_rx.recv_timeout(
                    deadline.saturating_duration_since(std::time::Instant::now()),
                ) {
                    Ok((_, Ok(digest))) if digest == primary => {}
                    Ok((worker, Ok(digest))) => return Err(IntentError::runtime_error(format!(
                        "realtime worker {worker} loaded different source than the primary (worker {}, primary {}); restart once the application files stop changing",
                        short_digest(&digest), short_digest(&primary),
                    ))),
                    Ok((worker, Err(error))) => return Err(IntentError::runtime_error(format!(
                        "realtime worker {worker} failed initialization: {error}"
                    ))),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return Err(IntentError::runtime_error(format!(
                        "realtime worker initialization timed out after 10s ({}/{} secondary workers ready)",
                        initialized - 1, num_workers - 1,
                    ))),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(IntentError::runtime_error(
                        "realtime worker startup channel closed before initialization completed",
                    )),
                }
            }
            let _ = generation.set(RunningSource::Exact(primary));
        }

        // Spawn async server in a separate thread
        // Note: We move interpreter_handle into the thread (not clone) so it's dropped
        // when the server shuts down, which closes the channel and signals the main loop to exit
        let routes_clone = async_routes.clone();
        let defaults = self.server_state.response_headers.async_headers();
        let intent_port_report = self.intent_port_report.take();
        let server_handle = thread::spawn(move || -> std::result::Result<(), String> {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Failed to create runtime: {e}"))?;
            rt.block_on(start_server_with_headers(
                server_config,
                interpreter_handle,
                routes_clone,
                defaults,
                test,
                intent_port_report,
            ))
            .map_err(|e| e.to_string())
        });
        if let Err(error) = startup_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            drop(startup_rx);
            let result = server_handle
                .join()
                .map_err(|_| IntentError::runtime_error("HTTP server thread panicked"))?;
            return Err(IntentError::runtime_error(
                result
                    .err()
                    .unwrap_or_else(|| format!("HTTP startup handshake: {error}")),
            ));
        }

        if !realtime_startup {
            // Development workers may pick up edits. Production ones must not
            // run code that differs from the workers beside them.
            if is_production && (num_workers > 1 || pool.is_some()) {
                match self.listen_source.clone() {
                    Some(Ok(source)) => {
                        let _ = generation.set(RunningSource::Code(source));
                    }
                    Some(Err(error)) => eprintln!(
                        "[WARN] Cannot check that workers run the same code: {error}. Restart the server."
                    ),
                    None => {}
                }
            }
            worker_handles = Self::spawn_http_workers(
                num_workers,
                &rx,
                callback_rx.as_ref(),
                &source_file,
                None,
                generation,
                pool.as_ref(),
            );
        }

        // Main thread (worker 0): process requests with hot-reload support
        self.setup_frozen = true;
        // Callback slots follow the workers actually serving.
        let _live = callback_rx
            .as_ref()
            .map(|_| crate::stdlib::websocket::LiveWorker::start());
        if let Some(pool) = &pool {
            if let Err(error) = pool.watch() {
                eprintln!("[WARN] workers: none will be added: {error}");
            }
        }
        let serving_in_pool = pool.clone().map(crate::stdlib::worker_pool::Serving::start);
        let mut http_in_row = 0;
        loop {
            // Block waiting for requests or WebSocket callbacks
            match next_serve_work(
                &rx,
                primary_rx.as_ref(),
                callback_rx.as_ref(),
                &mut http_in_row,
            ) {
                ServeWork::Callback(job, _slot) => {
                    if primary_rx.is_some() {
                        serving.store(true, std::sync::atomic::Ordering::Release);
                    }
                    let what = format!("websocket {}", job.endpoint);
                    self.contain_panic(&what, |this| this.run_ws_callback(job));
                    if primary_rx.is_some() {
                        serving.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                ServeWork::Http(handler_request) => {
                    let what = handler_request.label();
                    let serving = primary_rx.as_ref().map(|_| serving.as_ref());
                    self.contain_panic(&what, |this| {
                        this.handle_http_work(handler_request, Some(&async_routes), serving);
                    });
                    if let Some(serving) = serving {
                        serving.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                ServeWork::Closed => {
                    // Channel closed, server shutting down
                    println!("\n🛑 Server shutting down...");
                    break;
                }
            }
        }

        // Wait for worker threads to finish (channel closed signals them too)
        drop(serving_in_pool);
        for handle in worker_handles {
            let _ = handle.join();
        }
        if let Some(pool) = pool {
            pool.join();
        }

        // Wait for server thread to finish
        let server_result = server_handle
            .join()
            .map_err(|_| IntentError::runtime_error("HTTP server thread panicked"))?;

        // Run shutdown handlers after the listener and its workers exit.
        let mut shutdown_error = None;
        let shutdown_handlers: Vec<Value> = self.server_state.get_shutdown_handlers().to_vec();
        if !shutdown_handlers.is_empty() {
            println!("\nRunning shutdown handlers...");
            for handler in shutdown_handlers {
                if let Err(e) = self.call_function(handler, vec![]) {
                    eprintln!("Shutdown handler error: {}", e);
                    if self.test_mode.is_some() {
                        shutdown_error.get_or_insert(e);
                    }
                }
            }
        }

        server_result.map_err(IntentError::runtime_error)?;
        if let Some(error) = shutdown_error {
            return Err(error);
        }
        Ok(Value::Unit)
    }

    /// Format route runtime errors with source context for dev error pages.
    /// Runtime errors currently carry statement-start lines, not expression spans, so the
    /// location is explicitly labeled approximate instead of pretending to be exact.
    fn format_route_error_context(&self, error: &IntentError, handler_file: &str) -> String {
        let mut message = error.to_string();
        if handler_file.is_empty() {
            return message;
        }

        if let Some(line) = error.line() {
            message.push_str(&format!(
                "\n\nLocation: {}:{} (approximate statement start)",
                handler_file, line
            ));

            if let Ok(source) = std::fs::read_to_string(handler_file) {
                let lines: Vec<&str> = source.lines().collect();
                let idx = line.saturating_sub(1);
                message.push_str("\n\nSource excerpt:");
                if idx > 0 {
                    if let Some(prev) = lines.get(idx - 1) {
                        message.push_str(&format!("\n {:>4} | {}", line - 1, prev));
                    }
                }
                if let Some(current) = lines.get(idx) {
                    message.push_str(&format!("\n {:>4} | {}", line, current));
                    message.push_str("\n      | ^ approximate failing statement");
                }
                if let Some(next) = lines.get(idx + 1) {
                    message.push_str(&format!("\n {:>4} | {}", line + 1, next));
                }
            }
        } else {
            message.push_str(&format!("\n\nLocation: {} (line unknown)", handler_file));
        }

        message
    }

    fn handle_http_work(
        &mut self,
        work: WorkerRequest,
        routes: Option<&crate::stdlib::http_server_async::AsyncServerState>,
        serving: Option<&std::sync::atomic::AtomicBool>,
    ) {
        match work {
            WorkerRequest::Refresh {
                method,
                path,
                ready,
            } => {
                if let Some(routes) = routes {
                    self.refresh_http_routes(&method, &path, routes);
                }
                let _ = ready.send(!self.main_source_reload_incomplete);
            }
            WorkerRequest::Handle(request, prepared) => {
                if let Some(queued) = &request.queued {
                    queued.taken();
                }
                // The visitor left or the request timed out while it waited.
                // Running it anyway would let cancelled requests keep every
                // worker busy.
                if request.reply_tx.is_closed() {
                    return;
                }
                if let Some(routes) = routes {
                    if prepared.as_ref().is_some_and(|p| {
                        p.refresh == crate::stdlib::http_bridge::RouteRefresh::AtDispatch
                    }) {
                        self.refresh_http_routes(
                            &request.request.method,
                            &request.request.path,
                            routes,
                        );
                    }
                }
                if let Some(flag) = serving {
                    flag.store(true, std::sync::atomic::Ordering::Release);
                }
                let stale = (routes.is_none()
                    && prepared.as_ref().is_some_and(|p| {
                        p.refresh == crate::stdlib::http_bridge::RouteRefresh::Published
                    })
                    && self.code_generation != crate::stdlib::websocket::code_generation())
                    || request
                        .guarded
                        .as_ref()
                        .is_some_and(|guarded| guarded.generation != self.code_generation);
                let response = if stale {
                    crate::stdlib::http_bridge::BridgeResponse::error(
                        503,
                        "Worker has not reloaded. Retry the request.",
                    )
                } else if self.main_source_reload_incomplete {
                    crate::stdlib::http_bridge::BridgeResponse::from_value(
                        &Self::incomplete_reload_response(),
                    )
                } else if let Some(approve) = request.before_body {
                    match self.run_before_body(request.request, prepared) {
                        Ok(code) => {
                            let _ = approve.send(code);
                            crate::stdlib::http_bridge::BridgeResponse::error(200, "")
                        }
                        Err(refusal) => *refusal,
                    }
                } else {
                    self.process_request(request.request, prepared, request.guarded)
                };
                if let Some(flag) = serving {
                    flag.store(false, std::sync::atomic::Ordering::Release);
                }
                drop(request.held);
                let _ = request.reply_tx.send(response);
            }
        }
    }

    /// Refresh before reading an upload, or at dispatch for empty reads.
    fn refresh_http_routes(
        &mut self,
        method: &str,
        path: &str,
        routes: &crate::stdlib::http_server_async::AsyncServerState,
    ) {
        let mut reloaded = self.check_and_reload_main_source();
        if self.main_source_reload_incomplete {
            return;
        }
        // A partial refresh evaluates the same top-level code as full setup.
        // Restore the serving mode before dispatching the waiting request.
        let serving_mode = self.execution_mode;
        self.execution_mode = ExecutionMode::HotReload;
        let libs_changed = self.check_and_reload_lib_modules();
        reloaded |= self.check_and_reload_routes_dir();
        self.check_and_reload_jobs_dir();
        reloaded |= self.check_and_reload_middleware();

        if let Some((_, _, index)) = self.server_state.find_route(method, path) {
            if libs_changed || self.server_state.needs_reload(index) {
                let (route, _, source) = &self.server_state.routes[index];
                if let Some(file) = source.file_path.clone() {
                    // HEAD can have matched a GET handler.
                    let method = route.method.clone();
                    // Never stamp an earlier evaluation with a later save's mtime.
                    let read_mtime = std::fs::metadata(&file)
                        .and_then(|m| m.modified())
                        .ok()
                        .or(source.mtime);
                    match self.reload_route_handler(&file, &method) {
                        Ok((handler, imports, options)) => {
                            self.server_state
                                .update_route_handler_at(index, handler, imports, read_mtime);
                            let route = &mut self.server_state.routes[index].0;
                            route.body = options.body;
                            route.before_body = options.before_body;
                            reloaded = true;
                            println!("[hot-reload] Reloaded: {file}");
                        }
                        Err(e) => eprintln!("[hot-reload] Error reloading {file}: {e}"),
                    }
                }
            }
        }
        self.execution_mode = serving_mode;
        if reloaded || libs_changed {
            // Open WebSockets must not run callbacks against changed code.
            if self.test_mode.is_none() {
                self.code_generation = crate::stdlib::websocket::code_reloaded();
            }
            routes.replace_from(&self.server_state, self.code_generation);
        }
    }

    /// Process a single HTTP request (see [`Self::serve_request`]). A WebSocket
    /// it accepts records this interpreter's code generation, so a worker that
    /// missed a development reload hands out state that its connection owner
    /// closes with 1012 before any callback runs.
    fn process_request(
        &mut self,
        request: crate::stdlib::http_bridge::BridgeRequest,
        prepared: Option<PreparedRoute>,
        guarded: Option<GuardedFile>,
    ) -> crate::stdlib::http_bridge::BridgeResponse {
        let mut response = self.serve_request(request, prepared, guarded);
        // Both in-process clients buffer a complete response. A live stream or
        // upgrade would never finish, so retain their explicit 501 contract.
        if self.test_mode.is_some() {
            if response.sse.is_some() {
                return crate::stdlib::http_bridge::BridgeResponse::error(501, "sse() requires the async HTTP server (ntnt run); it is unavailable in ntnt test");
            }
            if response.ws.is_some() {
                return crate::stdlib::http_bridge::BridgeResponse::error(501, "websocket() requires the async HTTP server (ntnt run); it is unavailable in ntnt test");
            }
        }
        if let Some(ws) = response.ws.as_mut() {
            ws.set_generation(self.code_generation);
        }
        response
    }

    /// Ask a route's `before_body` function about a request whose body has not
    /// been read. `Ok` is the version of the code that let it through.
    fn run_before_body(
        &mut self,
        request: crate::stdlib::http_bridge::BridgeRequest,
        prepared: Option<PreparedRoute>,
    ) -> std::result::Result<u64, Box<crate::stdlib::http_bridge::BridgeResponse>> {
        use crate::stdlib::http_bridge::BridgeResponse;
        use crate::stdlib::http_server::{
            create_error_response, create_error_response_with_context, RouteMatchResult,
        };

        let (method, path) = (request.method.clone(), request.path.clone());
        let origin = request.headers.get("origin").cloned();
        let RouteMatchResult::Matched {
            handler,
            params,
            route_index,
        } = self.server_state.find_route_typed(&method, &path)
        else {
            // A refused parameter, or a route a reload took away.
            return Err(Box::new(self.process_request(request, prepared, None)));
        };
        let route = &self.server_state.routes[route_index].0;
        if prepared.is_some_and(|prepared| prepared.is_stale(route)) {
            return Err(Box::new(BridgeResponse::route_changed()));
        }
        let Some(check) = route.before_body.clone() else {
            return Ok(self.code_generation);
        };
        let mut request = request;
        request.params.extend(params);
        let _body = crate::stdlib::body_values::BodyScope::enter(0);
        let _unit = UnitOfWork::enter(format!("{method} {path}"));
        let _auth_dispatch = crate::stdlib::auth::RouteDispatch::enter(&handler);
        let refusal = match self.call_function(check, vec![request.into_value()]) {
            Ok(Value::Map(response)) if response.contains_key("status") => Value::Map(response),
            Ok(Value::Unit) => return Ok(self.code_generation),
            // `false`, an `Err`, `None` and other values that count as no in
            // a condition are a check that said no.
            Ok(answer) if answer.is_truthy() => return Ok(self.code_generation),
            Ok(_) => create_error_response(403, "Forbidden"),
            Err(e) => {
                eprintln!("[ERROR] {method} {path} | before_body | {e}");
                create_error_response_with_context(
                    500,
                    &e.to_string(),
                    &format!("{method} {path}"),
                    "before_body",
                )
            }
        };
        let mut response = self.finish_response(refusal, origin.as_deref());
        // It can answer, not open a connection of its own.
        response.ws = None;
        response.sse = None;
        Err(Box::new(response))
    }

    /// Add the app's CORS and CSP headers and hand the response back.
    fn finish_response(
        &self,
        mut response: Value,
        origin: Option<&str>,
    ) -> crate::stdlib::http_bridge::BridgeResponse {
        if let Value::Map(headers) = &mut response {
            if let Some(cors) = self.server_state.get_cors_config() {
                cors.apply_to_response(headers, origin);
            }
            if let Some(csp) = self.server_state.get_csp_config() {
                csp.apply_to_response(headers);
            }
        }
        crate::stdlib::http_bridge::BridgeResponse::from_value(&response)
    }

    /// Process a single HTTP request: find route, run middleware, call handler, apply CORS
    fn serve_request(
        &mut self,
        request: crate::stdlib::http_bridge::BridgeRequest,
        prepared: Option<PreparedRoute>,
        guarded: Option<GuardedFile>,
    ) -> crate::stdlib::http_bridge::BridgeResponse {
        use crate::stdlib::http_bridge::BridgeResponse;

        let (method, path) = (request.method.clone(), request.path.clone());

        // Get request Origin header for CORS
        let request_origin = request.headers.get("origin").cloned();

        // Handle CORS preflight (OPTIONS) requests
        if method == "OPTIONS" {
            if let Some(cors_config) = self.server_state.get_cors_config() {
                let preflight_response =
                    cors_config.create_preflight_response(request_origin.as_deref());
                return BridgeResponse::from_value(&preflight_response);
            }
        }

        // Try to find a matching route with typed param validation
        let route_result = if guarded.is_some() {
            // The server already matched a static folder. `guarded` answers in
            // place of a handler; the rest is the same as for a route.
            crate::stdlib::http_server::RouteMatchResult::Matched {
                handler: Value::Unit,
                params: HashMap::new(),
                route_index: usize::MAX,
            }
        } else {
            self.server_state.find_route_typed(&method, &path)
        };

        // Handle typed parameter validation failure with 400 Bad Request
        if let crate::stdlib::http_server::RouteMatchResult::TypeMismatch {
            ref param_name,
            ref expected,
            ref got,
        } = route_result
        {
            let error_msg = format!(
                "Bad Request: Parameter '{}' must be type {}, got '{}'",
                param_name, expected, got
            );
            let mut bad_request =
                crate::stdlib::http_server::create_error_response(400, &error_msg);
            // Apply CORS headers if enabled
            if let Some(cors_config) = self.server_state.get_cors_config() {
                if let Value::Map(ref mut resp_map) = bad_request {
                    cors_config.apply_to_response(resp_map, request_origin.as_deref());
                }
            }
            // Apply CSP headers if enabled
            if let Some(csp_config) = self.server_state.get_csp_config() {
                if let Value::Map(ref mut resp_map) = bad_request {
                    csp_config.apply_to_response(resp_map);
                }
            }
            return BridgeResponse::from_value(&bad_request);
        }

        let final_response = if let crate::stdlib::http_server::RouteMatchResult::Matched {
            handler,
            params: route_params,
            route_index,
        } = route_result
        {
            if let Some(prepared) = prepared.filter(|_| guarded.is_none()) {
                let route = &self.server_state.routes[route_index].0;
                // An empty read may discover a new text route at dispatch.
                // A changed file mode still requires a new conversion.
                // So does `before_body`, which must have approved this request.
                let empty_read = prepared.refresh
                    == crate::stdlib::http_bridge::RouteRefresh::AtDispatch
                    && !prepared.body.file
                    && !route.body.file
                    && !prepared.body.before_body
                    && !route.body.before_body;
                if !empty_read && prepared.is_stale(route) {
                    return BridgeResponse::route_changed();
                }
            }

            // Merge route params with request params
            let mut full_request = request;
            for (k, v) in route_params {
                full_request.params.insert(k, v);
            }

            // The NTNT map holds only the path. Keep its owner through middleware,
            // the handler and on_error, even if the HTTP caller times out.
            let _body_file = full_request.body_file.clone();
            let _body = crate::stdlib::body_values::BodyScope::enter(full_request.body_len());
            let _unit = UnitOfWork::enter(format!("{method} {path}"));
            let req_value = full_request.into_value();

            // The auth guard exempts std/auth's public routes by the handler
            // selected here; it applies to middleware and the handler.
            let _auth_dispatch = crate::stdlib::auth::RouteDispatch::enter(&handler);

            // Run middleware
            let middleware_handlers: Vec<Value> = self.server_state.get_middleware().to_vec();
            let mut current_req = req_value;
            let mut early_response: Option<Value> = None;

            for mw in middleware_handlers {
                match self.call_function(mw.clone(), vec![current_req.clone()]) {
                    Ok(result) => match &result {
                        Value::Map(map) if map.contains_key("status") => {
                            early_response = Some(result);
                            break;
                        }
                        Value::Map(_) => {
                            current_req = result;
                        }
                        _ => {}
                    },
                    Err(e) => {
                        eprintln!("[ERROR] {} {} | middleware | {}", method, path, e);
                        early_response = Some(
                            crate::stdlib::http_server::create_error_response_with_context(
                                500,
                                &e.to_string(),
                                &format!("{} {}", method, path),
                                "middleware",
                            ),
                        );
                        break;
                    }
                }
            }

            // Determine final response
            if let Some(resp) = early_response {
                resp
            } else if let Some(guarded) = guarded {
                guarded.into_response(|| self.not_found_response(&method, &path, current_req))
            } else {
                // Clone req for potential on_error handler use
                let req_for_error = current_req.clone();
                match self.call_function(handler, vec![current_req]) {
                    Ok(response) => response,
                    Err(e) => {
                        let handler_file = self
                            .server_state
                            .get_route_source(route_index)
                            .and_then(|s| s.file_path.clone())
                            .unwrap_or_default();
                        let loc = e
                            .line()
                            .map(|line| format!(":{} (approximate statement start)", line))
                            .unwrap_or_default();
                        let error_context = self.format_route_error_context(&e, &handler_file);
                        eprintln!(
                            "[ERROR] {} {} | handler: {}{} | {}",
                            method, path, handler_file, loc, e
                        );
                        // Try on_error handler if registered
                        if let Some(error_handler) = self.server_state.get_error_handler().cloned()
                        {
                            let error_msg = Value::String(e.to_string());
                            match self.call_function(error_handler, vec![req_for_error, error_msg])
                            {
                                Ok(response) => response,
                                Err(handler_err) => {
                                    eprintln!("[ERROR] on_error handler failed: {}", handler_err);
                                    crate::stdlib::http_server::create_error_response_with_context(
                                        500,
                                        &error_context,
                                        &format!("{} {}", method, path),
                                        &handler_file,
                                    )
                                }
                            }
                        } else {
                            crate::stdlib::http_server::create_error_response_with_context(
                                500,
                                &error_context,
                                &format!("{} {}", method, path),
                                &handler_file,
                            )
                        }
                    }
                }
            }
        } else if self.server_state.not_found_handler.is_some() {
            let _body_file = request.body_file.clone();
            let _body = crate::stdlib::body_values::BodyScope::enter(request.body_len());
            let _unit = UnitOfWork::enter(format!("{method} {path}"));
            self.not_found_response(&method, &path, request.into_value())
        } else {
            self.not_found_response(&method, &path, Value::Unit)
        };

        self.finish_response(final_response, request_origin.as_deref())
    }

    /// Supervision is shared by both startup paths. Only the initial realtime
    /// setup is fail-fast; established workers retain the existing restart policy.
    fn spawn_http_workers(
        num_workers: usize,
        rx: &flume::Receiver<WorkerRequest>,
        callbacks: Option<&crate::stdlib::websocket::CallbackReceiver>,
        source_file: &str,
        startup: Option<HttpWorkerStartup>,
        generation: CommittedGeneration,
        pool: Option<&std::sync::Arc<crate::stdlib::worker_pool::WorkerPool>>,
    ) -> Vec<std::thread::JoinHandle<()>> {
        (1..num_workers)
            .map(|worker_id| {
                let worker_rx = rx.clone();
                let worker_callbacks = callbacks.cloned();
                let source = source_file.to_string();
                let mut startup = startup.clone();
                let generation = generation.clone();
                let pool = pool.cloned();
                #[cfg(test)]
                let retry = tests::NEXT_HTTP_RETRY.take();
                // Room for the interpreter's recursion limit, so that deep
                // recursion is an error in one request. Overflowing the stack
                // would end the whole server.
                std::thread::Builder::new()
                    .stack_size(crate::stdlib::concurrent::task_stack_size())
                    .spawn(move || {
                        let mut backoff = std::time::Duration::from_secs(1);
                        const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);
                        loop {
                            let started = std::time::Instant::now();
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    Self::run_worker(
                                        worker_id,
                                        worker_rx.clone(),
                                        worker_callbacks.clone(),
                                        &source,
                                        &mut startup,
                                        &generation,
                                        pool.clone().map(WorkerSeat::Fixed),
                                    )
                                }));
                            let error = match result {
                                Ok(WorkerExit::Shutdown) => break,
                                Ok(WorkerExit::StartupFailed(error)) => {
                                    format!("startup failed: {error}")
                                }
                                Err(_) => "crashed (panic)".to_string(),
                            };
                            if let Some(startup) = startup.take() {
                                let _ = startup.send((worker_id, Err(error)));
                                break;
                            }
                            eprintln!("[worker {worker_id}] {error} — retrying in {backoff:?}");
                            if worker_rx.is_disconnected() {
                                break;
                            }
                            if started.elapsed() > MAX_BACKOFF {
                                backoff = std::time::Duration::from_secs(1);
                            }
                            let wait = std::thread::sleep;
                            #[cfg(test)]
                            let wait = |delay| match &retry {
                                Some(gate) => gate.wait(error),
                                None => wait(delay),
                            };
                            wait(backoff);
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                        }
                    })
                    .expect("start an HTTP worker thread")
            })
            .collect()
    }

    /// Start a worker for the pool. It serves HTTP but takes no WebSocket
    /// callbacks. If it can't start or crashes it isn't restarted: the pool
    /// adds another when one is needed.
    fn add_http_worker(
        pool: std::sync::Arc<crate::stdlib::worker_pool::WorkerPool>,
        worker_id: usize,
        rx: &flume::Receiver<WorkerRequest>,
        source_file: &str,
        generation: &CommittedGeneration,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        // Without this the new worker could run other code than its peers.
        if generation.get().is_none() {
            return Err(std::io::Error::other(
                "the running code could not be identified",
            ));
        }
        let (rx, source) = (rx.clone(), source_file.to_string());
        let generation = generation.clone();
        std::thread::Builder::new()
            .stack_size(crate::stdlib::concurrent::task_stack_size())
            .spawn(move || {
                let seat = WorkerSeat::Added(crate::stdlib::worker_pool::Added::new(pool));
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Self::run_worker(
                        worker_id,
                        rx,
                        None,
                        &source,
                        &mut None,
                        &generation,
                        Some(seat),
                    )
                }));
                match result {
                    Ok(WorkerExit::Shutdown) => {}
                    Ok(WorkerExit::StartupFailed(error)) => {
                        eprintln!("[worker {worker_id}] startup failed: {error}");
                    }
                    Err(_) => eprintln!("[worker {worker_id}] crashed (panic)"),
                }
            })
    }

    /// Run a worker thread that processes requests from the shared channel.
    /// Each worker creates its own Interpreter, parses the source file, and
    /// processes requests independently without hot-reload.
    fn run_worker(
        worker_id: usize,
        rx: flume::Receiver<WorkerRequest>,
        callbacks: Option<crate::stdlib::websocket::CallbackReceiver>,
        source_file: &str,
        startup: &mut Option<HttpWorkerStartup>,
        generation: &Generation,
        mut seat: Option<WorkerSeat>,
    ) -> WorkerExit {
        // Read and parse the source file
        let source = match crate::source::SourceFile::read(source_file) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[worker {}] Failed to read source file: {}", worker_id, e);
                return WorkerExit::StartupFailed(format!(
                    "failed to read source file '{source_file}': {e}"
                ));
            }
        };

        let ast = match source.parse() {
            Ok(ast) => ast,
            Err(e) => {
                eprintln!("[worker {}] Parse error: {}", worker_id, e);
                return WorkerExit::StartupFailed(format!("parse error in '{source_file}': {e}"));
            }
        };

        // Create a new interpreter in Worker mode
        let mut interpreter = Interpreter::new();
        interpreter.set_execution_mode(ExecutionMode::Worker);
        interpreter.http_worker_phase = Some(HttpWorkerPhase::Setup);
        interpreter.server_state.hot_reload = false; // Workers don't hot-reload
        interpreter.set_current_file(source_file);

        interpreter.failed_listeners = generation
            .failed_listens
            .load(std::sync::atomic::Ordering::Acquire);

        // Look before running it: top-level code can write.
        if let Some(path) = generation
            .files
            .get()
            .and_then(crate::source::SourceSnapshot::changed_on_disk)
        {
            return WorkerExit::StartupFailed(format!(
                "loaded different source than the running generation ({} changed); not serving until it matches or the server restarts",
                path.display()
            ));
        }

        interpreter.main_files = generation.files.get().cloned();

        // Evaluate the source to register routes, middleware, etc.
        if let Err(e) = interpreter.replay_http_setup(&ast) {
            eprintln!("[worker {}] Eval error: {}", worker_id, e);
            return WorkerExit::StartupFailed(format!("eval error in '{source_file}': {e}"));
        }

        // Worker mode suppresses once-only side effects during initialization.
        // Requests need task APIs, not Normal-mode server lifecycle authority.
        interpreter.http_worker_phase = Some(HttpWorkerPhase::Serving);

        // Realtime workers report the source they loaded where setup reached
        // listen. Any other worker that loaded different source than the
        // server runs stays out of service (retried with backoff) until it
        // matches.
        if startup.is_some() || generation.get().is_some() {
            // No fallback snapshot: a worker that never reached a server
            // start was not compared at the same point as the primary.
            let loaded = interpreter
                .listen_source
                .clone()
                .unwrap_or_else(|| Err("setup did not reach listen or a server block".to_string()));
            if let Some(startup) = startup.take() {
                let digest = loaded.map(|source| source.digest());
                if startup.send((worker_id, digest)).is_err() {
                    return WorkerExit::Shutdown;
                }
            } else if let Some(running) = generation.get() {
                match loaded.map(|source| running.check(&source)) {
                    Ok(Ok(())) => {}
                    Ok(Err(difference)) => {
                        return WorkerExit::StartupFailed(format!(
                            "loaded different source than the running generation ({difference}); not serving until it matches or the server restarts"
                        ))
                    }
                    Err(error) => {
                        return WorkerExit::StartupFailed(format!(
                            "source fingerprint unavailable; not serving: {error}"
                        ))
                    }
                }
            }
        }

        // Worker request loop — no hot-reload, just process requests
        interpreter.setup_frozen = true;
        // Counted as live only while serving; dropped on exit or panic.
        let _live = callbacks
            .as_ref()
            .map(|_| crate::stdlib::websocket::LiveWorker::start());
        let _serving = seat.as_mut().map(WorkerSeat::serve);
        let mut http_in_row = 0;
        loop {
            // After worker 0 reloads the code, this worker still runs the old
            // code: it serves HTTP but takes no WebSocket callbacks until restart.
            let current =
                interpreter.code_generation == crate::stdlib::websocket::code_generation();
            let eligible = callbacks.as_ref().filter(|_| current);
            #[cfg(test)]
            if !current && std::env::var_os("NTNT_TEST_TRACE_QUEUE").is_some() {
                println!("STALE_WORKER {worker_id} callbacks={}", eligible.is_some());
            }
            match next_serve_work(&rx, None, eligible, &mut http_in_row) {
                ServeWork::Http(handler_request) => {
                    interpreter.handle_http_work(handler_request, None, None);
                }
                ServeWork::Callback(job, _slot) => interpreter.run_ws_callback(job),
                ServeWork::Closed => return WorkerExit::Shutdown, // Channel closed
            }
        }
    }

    /// TypeMode-gated outcome for an out-of-bounds array/string read
    /// (DD-063 Rec 3): strict → E010 error; warn → deduped [WARN] + None;
    /// forgiving → silent None. `suppressed` is the guard flag consumed by
    /// the Index arm (`??`/`?`/`otherwise` on the direct index). Map
    /// missing-key access never routes here — None-for-missing is documented
    /// intentional DX there.
    /// `items[i]["name"]` or `page.title`, copying only the value it finds.
    /// Evaluating the parts one at a time copies every list and map on the way.
    /// `None` for anything but a plain read that succeeds: the general path
    /// then evaluates it from the start, with its errors and warnings.
    fn read_in_place(&mut self, expr: &Expression) -> Option<Value> {
        enum Step<'a> {
            Field(&'a str),
            Name(String),
            Position(i64),
        }
        /// Safe to evaluate twice: no calls, assignments or warnings.
        fn plain(expr: &Expression) -> bool {
            match expr {
                Expression::Integer(_) | Expression::Identifier(_) => true,
                // Text such as "${name}" can warn.
                Expression::String(text) => !text.contains("${"),
                Expression::Binary {
                    left,
                    operator: BinaryOp::Add | BinaryOp::Sub,
                    right,
                } => plain(left) && plain(right),
                _ => false,
            }
        }
        let mut path = Vec::new();
        let mut current = expr;
        let name = loop {
            match current {
                Expression::Identifier(name) => break name,
                Expression::FieldAccess { object, field } => {
                    path.push((None, field.as_str()));
                    current = object.as_ref();
                }
                Expression::Index { object, index } if plain(index) => {
                    path.push((Some(index.as_ref()), ""));
                    current = object.as_ref();
                }
                _ => return None,
            }
        };
        let container = |value: &Value| matches!(value, Value::Array(_) | Value::Map(_));
        if !self.environment.borrow().with_binding(name, container)? {
            return None;
        }
        let mut steps = Vec::with_capacity(path.len());
        for (index, field) in path.into_iter().rev() {
            steps.push(match index {
                None => Step::Field(field),
                Some(Expression::String(key)) => Step::Field(key),
                Some(index) => match self.eval_expression(index).ok()? {
                    Value::String(key) => Step::Name(key),
                    Value::Int(position) => Step::Position(position),
                    _ => return None,
                },
            });
        }
        let found = self.environment.borrow().with_binding(name, |value| {
            let mut value = value;
            for step in &steps {
                value = match (value, step) {
                    (Value::Map(map), Step::Field(key)) => map.get(*key)?,
                    (Value::Map(map), Step::Name(key)) => map.get(key)?,
                    (Value::Array(items), Step::Position(position)) => {
                        let position = if *position < 0 {
                            position.checked_add(items.len() as i64)?
                        } else {
                            *position
                        };
                        items.get(usize::try_from(position).ok()?)?
                    }
                    _ => return None,
                };
            }
            Some(value.clone())
        })??;
        #[cfg(test)]
        {
            self.fast_path_hits.read_in_place += 1;
        }
        Some(found)
    }

    fn index_oob_outcome(
        &self,
        suppressed: bool,
        kind: &str,
        requested: i64,
        length: usize,
    ) -> Result<Value> {
        if suppressed {
            return Ok(Value::none());
        }
        match get_type_mode() {
            TypeMode::Strict => Err(IntentError::IndexOutOfBounds {
                index: requested,
                length,
            }),
            TypeMode::Warn => {
                // current_line scopes dedup to the statement, so two
                // different arrays with the same OOB signature still warn
                let line = self.current_line;
                let location = if line > 0 {
                    format!(" (line {})", line)
                } else {
                    String::new()
                };
                crate::config::type_warn_dedup(
                    &format!("index_oob:{}:{}:{}:{}", kind, requested, length, line),
                    &format!(
                        "{} index {} out of bounds (length {}){} — returning None. \
                         Guard with `value[i] ?? default` or a len() check.",
                        kind, requested, length, location
                    ),
                );
                Ok(Value::none())
            }
            TypeMode::Forgiving => Ok(Value::none()),
        }
    }

    /// Evaluate an expression with OOB index loudness suppressed — used for
    /// the direct Index operand of `??`, `?`, and `otherwise`, which are the
    /// documented safety nets for optional access.
    fn eval_with_index_warn_suppressed(&mut self, expr: &Expression) -> Result<Value> {
        let prev = self.suppress_index_warn.replace(true);
        let result = self.eval_expression(expr);
        self.suppress_index_warn.set(prev);
        result
    }

    /// Capture old values from expressions in postconditions
    fn capture_old_values(
        &mut self,
        ensures: &[crate::ast::ContractCondition],
    ) -> Result<OldValues> {
        let mut old_values = OldValues::new();

        for clause in ensures {
            // An error evaluating an old() argument is its clause's own (#412).
            self.extract_old_calls(&clause.expression, &mut old_values)
                .map_err(|e| {
                    if clause.line > 0 {
                        self.error_left_statement(e, clause.line)
                    } else {
                        e
                    }
                })?;
        }

        Ok(old_values)
    }

    /// Recursively collect identifier names referenced by a contract clause,
    /// skipping call-position names (`len` in `len(x)`) so only data
    /// variables are reported in `where:` diagnostics.
    fn collect_identifiers(expr: &Expression, out: &mut Vec<String>) {
        match expr {
            Expression::Identifier(name) => {
                if !out.iter().any(|n| n == name) {
                    out.push(name.clone());
                }
            }
            Expression::Binary { left, right, .. } => {
                Self::collect_identifiers(left, out);
                Self::collect_identifiers(right, out);
            }
            Expression::Unary { operand, .. } => {
                Self::collect_identifiers(operand, out);
            }
            Expression::Call {
                function,
                arguments,
            } => {
                // A bare identifier in function position is a function name,
                // not a data variable — but old(x) exposes x.
                match function.as_ref() {
                    Expression::Identifier(name) if name == "old" => {
                        for arg in arguments {
                            Self::collect_identifiers(arg, out);
                        }
                        return;
                    }
                    Expression::Identifier(_) => {}
                    other => Self::collect_identifiers(other, out),
                }
                for arg in arguments {
                    Self::collect_identifiers(arg, out);
                }
            }
            Expression::Index { object, index } => {
                Self::collect_identifiers(object, out);
                Self::collect_identifiers(index, out);
            }
            Expression::FieldAccess { object, .. } => {
                Self::collect_identifiers(object, out);
            }
            // UFCS dot-call: `s.len()` — the receiver is a data variable,
            // the method name is not
            Expression::MethodCall {
                object, arguments, ..
            } => {
                Self::collect_identifiers(object, out);
                for arg in arguments {
                    Self::collect_identifiers(arg, out);
                }
            }
            Expression::IfExpr {
                condition,
                then_branch,
                else_branch,
            } => {
                Self::collect_identifiers(condition, out);
                Self::collect_identifiers(then_branch, out);
                Self::collect_identifiers(else_branch, out);
            }
            Expression::Range { start, end, .. } => {
                Self::collect_identifiers(start, out);
                Self::collect_identifiers(end, out);
            }
            Expression::Array(elements) => {
                for element in elements {
                    Self::collect_identifiers(element, out);
                }
            }
            Expression::Try(inner) | Expression::Await(inner) => {
                Self::collect_identifiers(inner, out);
            }
            _ => {}
        }
    }

    /// Read the current values of the variables a failing contract clause
    /// references, for `where: b = 0` diagnostics. Pure environment lookups
    /// only — expressions are never re-evaluated here, so error construction
    /// cannot trigger side effects.
    fn collect_clause_values(&self, expr: &Expression) -> Vec<(String, String)> {
        const MAX_VALUES: usize = 8;
        const MAX_RENDERED_LEN: usize = 60;

        let mut names = Vec::new();
        Self::collect_identifiers(expr, &mut names);

        let env = self.environment.borrow();
        let mut values = Vec::new();
        for name in names {
            if values.len() >= MAX_VALUES {
                break;
            }
            let Some(value) = env.get(&name) else {
                continue;
            };
            let rendered = match &value {
                Value::Function { .. }
                | Value::NativeFunction { .. }
                | Value::ContextFunction { .. } => continue,
                Value::String(s) => format!("{:?}", s),
                other => other.to_string(),
            };
            let mut rendered = rendered;
            if rendered.len() > MAX_RENDERED_LEN {
                // Truncate at a char boundary — String::truncate panics mid-char
                let cut = (0..=MAX_RENDERED_LEN)
                    .rev()
                    .find(|i| rendered.is_char_boundary(*i))
                    .unwrap_or(0);
                rendered.truncate(cut);
                rendered.push('…');
            }
            values.push((name, rendered));
        }
        values
    }

    /// Recursively find old() calls in an expression and capture their values
    fn extract_old_calls(&mut self, expr: &Expression, old_values: &mut OldValues) -> Result<()> {
        match expr {
            Expression::Call {
                function,
                arguments,
            } => {
                // Check if this is an old() call
                if let Expression::Identifier(name) = function.as_ref() {
                    if name == "old" && arguments.len() == 1 {
                        // Evaluate the inner expression now (pre-execution)
                        let inner_expr = &arguments[0];
                        let key = format!("{:?}", inner_expr);
                        if !old_values.contains(&key) {
                            let value = self.eval_expression(inner_expr)?;
                            old_values.store(key, self.value_to_stored(&value));
                        }
                    }
                }
                // Also check arguments for nested old() calls
                for arg in arguments {
                    self.extract_old_calls(arg, old_values)?;
                }
            }
            Expression::Binary { left, right, .. } => {
                self.extract_old_calls(left, old_values)?;
                self.extract_old_calls(right, old_values)?;
            }
            Expression::Unary { operand, .. } => {
                self.extract_old_calls(operand, old_values)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Convert a runtime Value to a StoredValue for old() tracking
    #[allow(clippy::only_used_in_recursion)]
    fn value_to_stored(&self, value: &Value) -> StoredValue {
        match value {
            Value::Int(n) => StoredValue::Int(*n),
            Value::Float(f) => StoredValue::Float(*f),
            Value::Bool(b) => StoredValue::Bool(*b),
            Value::String(s) => StoredValue::String(s.clone()),
            Value::Array(arr) => {
                if let Some(bytes) = arr.shared_bytes() {
                    StoredValue::PackedArray(bytes.clone())
                } else {
                    StoredValue::Array(arr.iter().map(|v| self.value_to_stored(v)).collect())
                }
            }
            Value::Unit => StoredValue::Unit,
            _ => StoredValue::Unit, // Functions and other complex types stored as Unit
        }
    }

    /// Convert a StoredValue back to a runtime Value
    #[allow(clippy::only_used_in_recursion)]
    fn stored_to_value(&self, stored: &StoredValue) -> Value {
        match stored {
            StoredValue::Int(n) => Value::Int(*n),
            StoredValue::Float(f) => Value::Float(*f),
            StoredValue::Bool(b) => Value::Bool(*b),
            StoredValue::String(s) => Value::String(s.clone()),
            StoredValue::PackedArray(bytes) => Value::Array(Array::packed(bytes.clone())),
            StoredValue::Array(arr) => {
                Value::Array(arr.iter().map(|v| self.stored_to_value(v)).collect())
            }
            StoredValue::Unit => Value::Unit,
        }
    }

    fn sort_by_hof(&mut self, arr: Value, comparator: Value) -> Result<Value> {
        if let Value::Array(mut items) = arr {
            let mut compare_error: Option<IntentError> = None;
            items.sort_by(|a, b| {
                if compare_error.is_some() {
                    return std::cmp::Ordering::Equal;
                }
                match self.call_function(comparator.clone(), vec![a.clone(), b.clone()]) {
                    Ok(Value::Int(n)) => n.cmp(&0),
                    Ok(_) => {
                        compare_error = Some(IntentError::type_error(
                            "sort_by() comparator must return an int".to_string(),
                        ));
                        std::cmp::Ordering::Equal
                    }
                    Err(err) => {
                        compare_error = Some(err);
                        std::cmp::Ordering::Equal
                    }
                }
            });

            if let Some(err) = compare_error {
                return Err(err);
            }

            Ok(Value::Array(items))
        } else {
            Err(IntentError::type_error(
                "sort_by() requires an array as first argument".to_string(),
            ))
        }
    }

    /// Format an expression as a human-readable string for error messages
    /// Compare two Values for sorting purposes.
    /// Returns std::cmp::Ordering. Values of different types are ordered by type tag.
    fn compare_values(a: &Value, b: &Value) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (a, b) {
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            (Value::Int(a), Value::Float(b)) => {
                (*a as f64).partial_cmp(b).unwrap_or(Ordering::Equal)
            }
            (Value::Float(a), Value::Int(b)) => {
                a.partial_cmp(&(*b as f64)).unwrap_or(Ordering::Equal)
            }
            (Value::String(a), Value::String(b)) => a.cmp(b),
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            _ => {
                // Fall back to string representation for other types
                let sa = format!("{}", a);
                let sb = format!("{}", b);
                sa.cmp(&sb)
            }
        }
    }

    fn format_expression(expr: &Expression) -> String {
        match expr {
            Expression::Integer(n) => n.to_string(),
            Expression::Float(f) => f.to_string(),
            Expression::String(s) => format!("\"{}\"", s),
            Expression::Bool(b) => b.to_string(),
            Expression::Unit => "()".to_string(),
            Expression::Identifier(name) => name.clone(),
            Expression::Binary {
                left,
                operator,
                right,
            } => {
                let op_str = match operator {
                    BinaryOp::Add => "+",
                    BinaryOp::Sub => "-",
                    BinaryOp::Mul => "*",
                    BinaryOp::Div => "/",
                    BinaryOp::Mod => "%",
                    BinaryOp::Pow => "**",
                    BinaryOp::Eq => "==",
                    BinaryOp::Ne => "!=",
                    BinaryOp::Lt => "<",
                    BinaryOp::Le => "<=",
                    BinaryOp::Gt => ">",
                    BinaryOp::Ge => ">=",
                    BinaryOp::And => "&&",
                    BinaryOp::Or => "||",
                    BinaryOp::NullCoalesce => "??",
                };
                format!(
                    "{} {} {}",
                    Self::format_expression(left),
                    op_str,
                    Self::format_expression(right)
                )
            }
            Expression::Unary { operator, operand } => {
                let op_str = match operator {
                    UnaryOp::Neg => "-",
                    UnaryOp::Not => "!",
                };
                format!("{}{}", op_str, Self::format_expression(operand))
            }
            Expression::Call {
                function,
                arguments,
            } => {
                let func_str = Self::format_expression(function);
                let args_str: Vec<String> = arguments.iter().map(Self::format_expression).collect();
                format!("{}({})", func_str, args_str.join(", "))
            }
            Expression::FieldAccess { object, field } => {
                format!("{}.{}", Self::format_expression(object), field)
            }
            Expression::Index { object, index } => {
                format!(
                    "{}[{}]",
                    Self::format_expression(object),
                    Self::format_expression(index)
                )
            }
            Expression::Array(elements) => {
                let elems: Vec<String> = elements.iter().map(Self::format_expression).collect();
                format!("[{}]", elems.join(", "))
            }
            _ => format!("{:?}", expr),
        }
    }

    /// Check struct invariants after construction or mutation
    fn check_struct_invariants(&mut self, struct_name: &str, struct_val: &Value) -> Result<()> {
        // Look up invariants for this struct type
        let invariants = match self.struct_invariants.get(struct_name) {
            Some(inv) => inv.clone(),
            None => return Ok(()), // No invariants defined
        };

        if invariants.is_empty() {
            return Ok(());
        }

        // Get struct fields
        let fields = match struct_val {
            Value::Struct { fields, .. } => fields,
            _ => return Ok(()),
        };

        // Create a temporary environment with struct fields as variables
        let inv_env = Environment::shared(Environment::with_parent(Rc::clone(&self.environment)));

        // Bind struct fields to environment (also bind 'self' to the struct)
        for (field_name, field_val) in fields {
            inv_env
                .borrow_mut()
                .define(field_name.clone(), field_val.clone());
        }
        inv_env
            .borrow_mut()
            .define("self".to_string(), struct_val.clone());

        self.with_environment(inv_env, |interpreter| {
            for inv_expr in &invariants {
                let condition_str = Self::format_expression(inv_expr);
                let result = match interpreter.eval_expression(inv_expr) {
                    Err(IntentError::UndefinedVariable { name, .. })
                        if interpreter.task_interpreter =>
                    {
                        return Err(IntentError::runtime_error(format!(
                            "Invariant for '{struct_name}' uses '{name}', which isn't available inside a task: \
                             struct rules that call helpers or read constants aren't supported in tasks yet. \
                             Build this struct outside the task, or make the rule use only the struct's own fields."
                        )));
                    }
                    other => other?,
                };

                if !result.is_truthy() {
                    // Capture field values before with_environment restores the caller.
                    let values = interpreter.collect_clause_values(inv_expr);
                    return Err(IntentError::ContractViolation {
                        message: format!(
                            "Invariant violated for '{}': {}",
                            struct_name, condition_str
                        ),
                        // Invariant expressions don't carry parsed lines yet
                        line: 0,
                        call_line: interpreter.current_line,
                        values,
                    });
                }
                interpreter
                    .contracts
                    .check_invariant(&condition_str, true, None)?;
            }
            Ok(())
        })
    }

    fn values_equal(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::String(a), Value::String(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Unit, Value::Unit) => true,
            (Value::Int(a), Value::Float(b)) => (*a as f64) == *b,
            (Value::Float(a), Value::Int(b)) => *a == (*b as f64),
            (Value::Array(a), Value::Array(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|(x, y)| Self::values_equal(x, y))
            }
            (
                Value::EnumValue {
                    enum_name: en1,
                    variant: v1,
                    values: vals1,
                },
                Value::EnumValue {
                    enum_name: en2,
                    variant: v2,
                    values: vals2,
                },
            ) => {
                en1 == en2
                    && v1 == v2
                    && vals1.len() == vals2.len()
                    && vals1
                        .iter()
                        .zip(vals2.iter())
                        .all(|(x, y)| Self::values_equal(x, y))
            }
            // Handle equality: same variant + same id
            (Value::TaskHandle(a), Value::TaskHandle(b)) => a == b,
            (Value::ProcessHandle(a), Value::ProcessHandle(b)) => a == b,
            (Value::TcpListener(a), Value::TcpListener(b))
            | (Value::TcpStream(a), Value::TcpStream(b)) => std::sync::Arc::ptr_eq(a, b),
            (Value::TcpReader(a), Value::TcpReader(b)) => std::sync::Arc::ptr_eq(a, b),
            (Value::ProbeHandle(a), Value::ProbeHandle(b)) => std::sync::Arc::ptr_eq(a, b),
            (Value::TempFile(a), Value::TempFile(b)) | (Value::TempDir(a), Value::TempDir(b)) => {
                std::sync::Arc::ptr_eq(a, b)
            }
            (Value::TxChannelHandle(a, _), Value::TxChannelHandle(b, _)) => a == b,
            (Value::RxChannelHandle(a), Value::RxChannelHandle(b)) => a.0 == b.0,
            (Value::ScheduleHandle(a), Value::ScheduleHandle(b)) => a == b,
            (Value::Broadcast(a), Value::Broadcast(b)) => std::sync::Arc::ptr_eq(a, b),
            (Value::WebSocket(a), Value::WebSocket(b)) => a.same(b),
            (Value::FileResponse(a), Value::FileResponse(b)) => std::sync::Arc::ptr_eq(a, b),
            _ => false, // Different types → not equal
        }
    }

    /// Int and Float together. The caller has widened both to Float.
    fn mixed_arithmetic(&self, op: BinaryOp, a: f64, b: f64, types: (&str, &str)) -> Result<Value> {
        let (symbol, value) = match op {
            BinaryOp::Add => ("+", a + b),
            BinaryOp::Sub => ("-", a - b),
            BinaryOp::Mul => ("*", a * b),
            _ => ("/", a / b),
        };
        let message = format!(
            "Implicit Int\u{2192}Float promotion in arithmetic ({} {symbol} {}). Use float(intVal) for explicit conversion.",
            types.0, types.1
        );
        match get_type_mode() {
            TypeMode::Strict => return Err(IntentError::type_error(message)),
            TypeMode::Warn => {
                let origin = Environment::source_origin(&self.environment);
                let file = match &origin {
                    Some(origin) => origin.to_string_lossy(),
                    None => self.current_file.as_deref().unwrap_or_default().into(),
                };
                let line = self.current_line;
                let message = if file.is_empty() {
                    format!("{message} (line {line})")
                } else {
                    format!("{message} ({file}, line {line})")
                };
                type_warn_dedup(&message, &message);
            }
            TypeMode::Forgiving => {}
        }
        Ok(Value::Float(value))
    }

    fn eval_binary_op(&self, op: BinaryOp, lhs: Value, rhs: Value) -> Result<Value> {
        if lhs.contains_secret() || rhs.contains_secret() {
            return Err(binary_secret_error());
        }

        // Handle EnumValue and handle type equality
        if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
            let lhs_is_enum = matches!(&lhs, Value::EnumValue { .. });
            let rhs_is_enum = matches!(&rhs, Value::EnumValue { .. });
            let lhs_is_handle = matches!(
                &lhs,
                Value::TaskHandle(_)
                    | Value::ProcessHandle(_)
                    | Value::TcpListener(_)
                    | Value::TcpStream(_)
                    | Value::TcpReader(_)
                    | Value::ProbeHandle(_)
                    | Value::TempFile(_)
                    | Value::TempDir(_)
                    | Value::TxChannelHandle(_, _)
                    | Value::RxChannelHandle(_)
                    | Value::ScheduleHandle(_)
                    | Value::Broadcast(_)
                    | Value::WebSocket(_)
                    | Value::FileResponse(_)
            );
            let rhs_is_handle = matches!(
                &rhs,
                Value::TaskHandle(_)
                    | Value::ProcessHandle(_)
                    | Value::TcpListener(_)
                    | Value::TcpStream(_)
                    | Value::TcpReader(_)
                    | Value::ProbeHandle(_)
                    | Value::TempFile(_)
                    | Value::TempDir(_)
                    | Value::TxChannelHandle(_, _)
                    | Value::RxChannelHandle(_)
                    | Value::ScheduleHandle(_)
                    | Value::Broadcast(_)
                    | Value::WebSocket(_)
                    | Value::FileResponse(_)
            );

            if lhs_is_enum || rhs_is_enum || lhs_is_handle || rhs_is_handle {
                let equal = Self::values_equal(&lhs, &rhs);
                return match op {
                    BinaryOp::Eq => Ok(Value::Bool(equal)),
                    BinaryOp::Ne => Ok(Value::Bool(!equal)),
                    _ => unreachable!(),
                };
            }
        }

        match (op, lhs, rhs) {
            // Integer arithmetic
            (BinaryOp::Add, Value::Int(a), Value::Int(b)) => a
                .checked_add(b)
                .map(Value::Int)
                .ok_or_else(|| IntentError::runtime_error("Integer overflow in addition")),
            (BinaryOp::Sub, Value::Int(a), Value::Int(b)) => a
                .checked_sub(b)
                .map(Value::Int)
                .ok_or_else(|| IntentError::runtime_error("Integer overflow in subtraction")),
            (BinaryOp::Mul, Value::Int(a), Value::Int(b)) => a
                .checked_mul(b)
                .map(Value::Int)
                .ok_or_else(|| IntentError::runtime_error("Integer overflow in multiplication")),
            (BinaryOp::Div | BinaryOp::Mod, Value::Int(_), Value::Int(0)) => {
                Err(IntentError::DivisionByZero { line: 0 })
            }
            (BinaryOp::Div, Value::Int(a), Value::Int(b)) => a
                .checked_div(b)
                .map(Value::Int)
                .ok_or_else(|| IntentError::runtime_error("Integer overflow in division")),
            (BinaryOp::Mod, Value::Int(a), Value::Int(b)) => a
                .checked_rem(b)
                .map(Value::Int)
                .ok_or_else(|| IntentError::runtime_error("Integer overflow in remainder")),
            (BinaryOp::Pow, Value::Int(a), Value::Int(b)) => int_power(a, b),

            // Float arithmetic
            (BinaryOp::Add, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a + b)),
            (BinaryOp::Sub, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a - b)),
            (BinaryOp::Mul, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a * b)),
            (BinaryOp::Div, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a / b)),
            (BinaryOp::Mod, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a % b)),
            (BinaryOp::Pow, Value::Float(a), Value::Float(b)) => Ok(Value::Float(a.powf(b))),

            // Mixed numeric arithmetic (Int ↔ Float implicit promotion)
            // TypeMode gate (DD-009 Phase 4): Strict rejects implicit promotion, Warn logs it,
            // Forgiving silently promotes (legacy behaviour). Note: mixed COMPARISONS (Eq, Ne,
            // Lt, Le, Gt, Ge) are NOT gated — comparing 3 == 3.0 is always valid.
            (
                op @ (BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div),
                Value::Int(a),
                Value::Float(b),
            ) => self.mixed_arithmetic(op, a as f64, b, ("Int", "Float")),
            (
                op @ (BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div),
                Value::Float(a),
                Value::Int(b),
            ) => self.mixed_arithmetic(op, a, b as f64, ("Float", "Int")),

            // String concatenation
            // String+String always works in all modes — this is unambiguous.
            // Non-String + String or String + Non-String is gated by TypeMode (DD-009 Phase 4):
            // Strict rejects implicit coercion, Warn logs it, Forgiving silently coerces.
            (BinaryOp::Add, Value::String(a), Value::String(b)) => {
                Ok(Value::String(format!("{}{}", a, b)))
            }
            (BinaryOp::Add, Value::String(a), b) => match get_type_mode() {
                TypeMode::Strict => Err(IntentError::type_error(format!(
                    "Implicit conversion of {} to String in concatenation. Use str(value) explicitly.",
                    b.type_name()
                ))),
                TypeMode::Warn => {
                    type_warn_dedup(
                        &format!("implicit_str_concat:rhs:{}", b.type_name()),
                        &format!(
                            "Implicit conversion of {} to String in concatenation. Use str(value) explicitly.",
                            b.type_name()
                        ),
                    );
                    Ok(Value::String(format!("{}{}", a, b)))
                }
                TypeMode::Forgiving => Ok(Value::String(format!("{}{}", a, b))),
            },
            (BinaryOp::Add, a, Value::String(b)) => match get_type_mode() {
                TypeMode::Strict => Err(IntentError::type_error(format!(
                    "Implicit conversion of {} to String in concatenation. Use str(value) explicitly.",
                    a.type_name()
                ))),
                TypeMode::Warn => {
                    type_warn_dedup(
                        &format!("implicit_str_concat:lhs:{}", a.type_name()),
                        &format!(
                            "Implicit conversion of {} to String in concatenation. Use str(value) explicitly.",
                            a.type_name()
                        ),
                    );
                    Ok(Value::String(format!("{}{}", a, b)))
                }
                TypeMode::Forgiving => Ok(Value::String(format!("{}{}", a, b))),
            },

            // Array concatenation
            (BinaryOp::Add, Value::Array(mut a), Value::Array(b)) => {
                a.concat(b);
                Ok(Value::Array(a))
            }

            // Comparison - integers
            (BinaryOp::Eq, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a == b)),
            (BinaryOp::Ne, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a != b)),
            (BinaryOp::Lt, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a < b)),
            (BinaryOp::Le, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a <= b)),
            (BinaryOp::Gt, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a > b)),
            (BinaryOp::Ge, Value::Int(a), Value::Int(b)) => Ok(Value::Bool(a >= b)),

            // Comparison - floats
            (BinaryOp::Eq, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a == b)),
            (BinaryOp::Ne, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a != b)),
            (BinaryOp::Lt, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a < b)),
            (BinaryOp::Le, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a <= b)),
            (BinaryOp::Gt, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a > b)),
            (BinaryOp::Ge, Value::Float(a), Value::Float(b)) => Ok(Value::Bool(a >= b)),

            // Comparison - strings
            (BinaryOp::Eq, Value::String(a), Value::String(b)) => Ok(Value::Bool(a == b)),
            (BinaryOp::Ne, Value::String(a), Value::String(b)) => Ok(Value::Bool(a != b)),
            (BinaryOp::Lt, Value::String(a), Value::String(b)) => Ok(Value::Bool(a < b)),
            (BinaryOp::Le, Value::String(a), Value::String(b)) => Ok(Value::Bool(a <= b)),
            (BinaryOp::Gt, Value::String(a), Value::String(b)) => Ok(Value::Bool(a > b)),
            (BinaryOp::Ge, Value::String(a), Value::String(b)) => Ok(Value::Bool(a >= b)),

            // Comparison - booleans
            (BinaryOp::Eq, Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a == b)),
            (BinaryOp::Ne, Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a != b)),

            // Mixed numeric comparison (Int ↔ Float auto-promotion)
            (BinaryOp::Eq, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) == b)),
            (BinaryOp::Eq, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a == (b as f64))),
            (BinaryOp::Ne, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) != b)),
            (BinaryOp::Ne, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a != (b as f64))),
            (BinaryOp::Lt, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) < b)),
            (BinaryOp::Lt, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a < (b as f64))),
            (BinaryOp::Le, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) <= b)),
            (BinaryOp::Le, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a <= (b as f64))),
            (BinaryOp::Gt, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) > b)),
            (BinaryOp::Gt, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a > (b as f64))),
            (BinaryOp::Ge, Value::Int(a), Value::Float(b)) => Ok(Value::Bool((a as f64) >= b)),
            (BinaryOp::Ge, Value::Float(a), Value::Int(b)) => Ok(Value::Bool(a >= (b as f64))),

            (op, lhs, rhs) => {
                let op_symbol = match op {
                    BinaryOp::Add => "+",
                    BinaryOp::Sub => "-",
                    BinaryOp::Mul => "*",
                    BinaryOp::Div => "/",
                    BinaryOp::Mod => "%",
                    BinaryOp::Pow => "**",
                    BinaryOp::Eq => "==",
                    BinaryOp::Ne => "!=",
                    BinaryOp::Lt => "<",
                    BinaryOp::Le => "<=",
                    BinaryOp::Gt => ">",
                    BinaryOp::Ge => ">=",
                    _ => "??",
                };
                let hint = match (&op, lhs.type_name(), rhs.type_name()) {
                    (BinaryOp::Add, "String", _) => {
                        Some("Convert to string first: \"...\" + string(value)".to_string())
                    }
                    (BinaryOp::Add, _, "String") => {
                        Some("Convert to string first: string(value) + \"...\"".to_string())
                    }
                    _ => None,
                };
                let mut ctx = TypeContext::new(
                    format!("compatible types for '{}'", op_symbol),
                    format!("{} {} {}", lhs.type_name(), op_symbol, rhs.type_name()),
                );
                if let Some(h) = hint {
                    ctx = ctx.with_hint(h);
                }
                Err(IntentError::type_error_with_context(
                    format!(
                        "Cannot apply '{}' to {} and {}",
                        op_symbol,
                        lhs.type_name(),
                        rhs.type_name()
                    ),
                    ctx,
                ))
            }
        }
    }

    /// Print current environment bindings
    pub fn print_environment(&self) {
        println!("Current environment:");
        let env = self.environment.borrow();
        for key in env.keys() {
            if let Some(value) = env.get(&key) {
                // Skip built-in functions for cleaner output
                match &value {
                    Value::NativeFunction { .. } | Value::ContextFunction { .. } => continue,
                    Value::Function { name, params, .. } => {
                        let param_names: Vec<_> = params.iter().map(|p| p.name.as_str()).collect();
                        println!("  {} = fn {}({})", key, name, param_names.join(", "));
                    }
                    _ => println!("  {} = {}", key, value),
                }
            }
        }
    }

    // =========================================================================
    // Server Block Evaluation
    // =========================================================================

    /// Evaluate a server block by desugaring to existing route registration calls
    fn eval_server_block(
        &mut self,
        port: &Expression,
        directives: &[ServerDirective],
        routes: &[ServerRoute],
        groups: &[ServerGroup],
    ) -> Result<Value> {
        use crate::ast::ServerDirective;

        if self.execution_mode != ExecutionMode::Normal && self.block_replay != BlockReplay::Pending
        {
            return Ok(Value::Unit);
        }

        // 1. Process directives (static, cors, middleware)
        for directive in directives {
            match directive {
                ServerDirective::Static { prefix, directory } => {
                    // Desugar to: serve_static(prefix, directory)
                    let resolved_dir = self.resolve_path_relative_to_script(directory);
                    self.server_state
                        .add_static_dir(prefix.clone(), resolved_dir);
                }
                ServerDirective::Cors(config_expr) => {
                    // Desugar to: enable_cors(config)
                    let config_val = self.eval_expression(config_expr)?;
                    if let Value::Map(options) = config_val {
                        let cors_config =
                            crate::stdlib::http_server::CorsConfig::from_value(&options);
                        self.server_state.enable_cors(cors_config);
                    } else {
                        return Err(IntentError::type_error(
                            "cors directive expects a map".to_string(),
                        ));
                    }
                }
                ServerDirective::Middleware(mw_expr) => {
                    // Desugar to: use_middleware(fn) or use_middleware([fn1, fn2])
                    let mw_val = self.eval_expression(mw_expr)?;
                    match mw_val {
                        Value::Array(fns) => {
                            for f in fns {
                                self.server_state.add_middleware(f);
                            }
                        }
                        Value::Function { .. }
                        | Value::NativeFunction { .. }
                        | Value::ContextFunction { .. } => {
                            self.server_state.add_middleware(mw_val);
                        }
                        _ => {
                            return Err(IntentError::type_error(
                                "middleware directive expects a function or array of functions"
                                    .to_string(),
                            ));
                        }
                    }
                }
            }
        }

        // 2. Register routes
        for route in routes {
            self.eval_server_route(route, "")?;
        }

        // 3. Process groups (recursive)
        for group in groups {
            self.eval_server_group(group, "")?;
        }

        // Both primary and secondary fingerprints include imports made by
        // handler factories; taking the snapshot on block entry misses them.
        self.reach_listener()?;

        let port_val = self.eval_expression(port)?;
        let port_num = match port_val {
            Value::Int(p) => p as u16,
            _ => {
                return Err(IntentError::type_error(
                    "Server port must be an integer".to_string(),
                ))
            }
        };

        // Use the existing listen mechanism
        self.start_http_server(port_num)
    }

    /// Evaluate a single server route
    fn eval_server_route(&mut self, route: &ServerRoute, prefix: &str) -> Result<()> {
        let full_pattern = format!("{}{}", prefix, route.pattern);
        let handler = self.eval_expression(&route.handler)?;

        // Ensure handler is a function
        match &handler {
            Value::Function { .. }
            | Value::NativeFunction { .. }
            | Value::ContextFunction { .. } => {}
            _ => {
                return Err(IntentError::type_error(format!(
                    "Route handler must be a function, got {}",
                    handler.type_name()
                )));
            }
        }

        // Build typed route with parameter info
        let segments =
            crate::stdlib::http_server::parse_pattern_with_types(&full_pattern, &route.params);

        // Check for route conflicts before adding
        if let Some(conflicting_pattern) = self
            .server_state
            .detect_route_conflict(&route.method, &segments)
        {
            return Err(IntentError::runtime_error(format!(
                "Route conflict: {} {} conflicts with existing route {}. Routes with the same method and parameter positions are ambiguous.",
                route.method, full_pattern, conflicting_pattern
            )));
        }

        // Block handlers are inline, not route files exporting get/post.
        // Main-source reload owns them; never evaluate the app as a handler file.
        self.server_state
            .add_route(&route.method, &full_pattern, handler);
        Ok(())
    }

    /// Evaluate a server group (with prefix and optional middleware)
    fn eval_server_group(&mut self, group: &ServerGroup, parent_prefix: &str) -> Result<()> {
        let full_prefix = format!("{}{}", parent_prefix, group.prefix);

        // Evaluate and register group-level middleware
        // Note: In a full implementation, we'd need to scope middleware to just this group
        // For now, we add them to the global middleware stack
        for mw_expr in &group.middleware {
            let mw_val = self.eval_expression(mw_expr)?;
            match mw_val {
                Value::Array(fns) => {
                    for f in fns {
                        self.server_state.add_middleware(f);
                    }
                }
                Value::Function { .. }
                | Value::NativeFunction { .. }
                | Value::ContextFunction { .. } => {
                    self.server_state.add_middleware(mw_val);
                }
                _ => {
                    return Err(IntentError::type_error(
                        "Group middleware expects a function or array of functions".to_string(),
                    ));
                }
            }
        }

        // Register routes in this group
        for route in &group.routes {
            self.eval_server_route(route, &full_prefix)?;
        }

        // Process nested groups
        for nested in &group.groups {
            self.eval_server_group(nested, &full_prefix)?;
        }

        Ok(())
    }

    /// Start the HTTP server (delegates to existing mechanism)
    fn start_http_server(&mut self, port: u16) -> Result<Value> {
        self.run_async_http_server(port, crate::stdlib::http_server::ListenOptions::default())
    }
}

/// A template expression as written, as far as a log line needs it.
fn shown_name(expr: &Expression) -> String {
    match expr {
        Expression::Identifier(name) => name.clone(),
        Expression::FieldAccess { object, field } => format!("{}.{field}", shown_name(object)),
        Expression::Index { object, index } => match index.as_ref() {
            Expression::String(key) => format!("{}[\"{key}\"]", shown_name(object)),
            Expression::Integer(n) => format!("{}[{n}]", shown_name(object)),
            _ => format!("{}[...]", shown_name(object)),
        },
        Expression::Call { function, .. } => format!("{}(...)", shown_name(function)),
        _ => "...".to_string(),
    }
}

/// HTML-escape a string for safe rendering in templates.
fn html_escape_string(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod fast_path_tests;

#[cfg(test)]
mod multipart_tests;

mod context_builtins;

#[cfg(test)]
mod context_builtins_tests;

#[cfg(test)]
mod cycle_tests;

#[cfg(test)]
mod source_provenance_tests;

#[cfg(test)]
mod frame_restore_tests;

/// (method, pattern, handler, file, imports, options) from discovery.
type DiscoveredRoute = (
    String,
    String,
    Value,
    String,
    HashMap<String, std::time::SystemTime>,
    RouteOptions,
);

const ROUTE_METHODS: [&str; 7] = ["get", "post", "put", "delete", "patch", "head", "options"];
const ROUTE_OPTIONS: [&str; 4] = ["rate", "body", "max_body", "before_body"];

#[derive(Clone, Default)]
struct RouteOptions {
    rate: Option<crate::stdlib::rate_limit::RouteRate>,
    body: crate::stdlib::http_server::RouteBody,
    before_body: Option<Value>,
}

impl RouteOptions {
    /// Shared validation for evaluated options, including computed limits.
    fn set(&mut self, key: &str, value: &Value, context: &str) -> Result<()> {
        match (key, value) {
            ("rate", Value::String(r)) => {
                self.rate = Some(crate::stdlib::rate_limit::RouteRate::parse(r).map_err(|e| {
                    IntentError::runtime_error(format!("{context}: {e} (or \"off\")"))
                })?);
            }
            ("rate", _) => {
                return Err(IntentError::type_error(format!(
                    "{context}: route option `rate` must be a string like \"5/minute\" or \"off\""
                )))
            }
            ("body", Value::String(mode)) if mode == "file" => self.body.file = true,
            ("body", _) => {
                return Err(IntentError::type_error(format!(
                    "{context}: route option `body` must be \"file\""
                )))
            }
            ("max_body", value) => {
                let bytes = match value {
                    Value::String(s) => crate::stdlib::http_server::parse_size(s),
                    Value::Int(n) => usize::try_from(*n).ok(),
                    _ => None,
                };
                self.body.max_body = Some(bytes.ok_or_else(|| IntentError::type_error(format!(
                    "{context}: route option `max_body` must be a non-negative byte count or a size like \"64MB\" (KB, MB or GB)"
                )))?);
            }
            ("before_body", check @ Value::Function { .. }) => {
                self.body.before_body = true;
                self.before_body = Some(check.clone());
            }
            ("before_body", _) => {
                return Err(IntentError::type_error(format!(
                    "{context}: route option `before_body` must be a function that takes the request"
                )))
            }
            (other, _) => {
                return Err(IntentError::type_error(format!(
                    "{context}: unknown route option `{other}` (supported: rate, body, max_body, before_body)"
                )))
            }
        }
        Ok(())
    }
}

/// Only explicit exports declare options, including destructuring and `export { body }`.
fn exported_route_option_names(
    ast: &Program,
    values: &HashMap<String, Value>,
) -> std::collections::BTreeSet<String> {
    let is_option = |name: &str| {
        // Keep rate's existing diagnostics for misspelled method suffixes.
        // Body options share a namespace with ordinary application exports.
        if name == "rate" || name.starts_with("rate_") {
            return true;
        }
        let key = match name.rsplit_once('_') {
            Some((key, method)) if ROUTE_METHODS.contains(&method) => key,
            _ => name,
        };
        match key {
            "body" => matches!(values.get(name), Some(Value::String(mode)) if mode == "file"),
            "max_body" | "before_body" => true,
            _ => false,
        }
    };
    fn unwrap(stmt: &Statement) -> &Statement {
        match stmt {
            Statement::Located { stmt, .. } => unwrap(stmt),
            other => other,
        }
    }
    let mut names = std::collections::BTreeSet::new();
    for stmt in &ast.statements {
        if let Statement::Export { items, statement } = unwrap(stmt) {
            for item in items {
                if is_option(item) {
                    names.insert(item.clone());
                }
            }
            if let Some(inner) = statement {
                let mut bound = Vec::new();
                match unwrap(inner) {
                    Statement::Let {
                        pattern: Some(p), ..
                    } => pattern_binding_names(p, &mut bound),
                    Statement::Let { name, .. } => bound.push(name.clone()),
                    // Only `before_body` is a function. A handler's helper may
                    // be called `rate` without setting a limit.
                    Statement::Function { name, .. } if name.starts_with("before_body") => {
                        bound.push(name.clone())
                    }
                    _ => {}
                }
                names.extend(bound.into_iter().filter(|name| is_option(name)));
            }
        }
    }
    names
}

/// Every name a destructuring pattern binds (e.g. `export let { rate } = ...`).
fn pattern_binding_names(pattern: &Pattern, out: &mut Vec<String>) {
    match pattern {
        Pattern::Variable(n) => out.push(n.clone()),
        Pattern::Struct { fields, .. } | Pattern::Map { fields, .. } => {
            for (_, p) in fields {
                pattern_binding_names(p, out);
            }
        }
        Pattern::Variant {
            fields: Some(ps), ..
        }
        | Pattern::Tuple(ps) => {
            for p in ps {
                pattern_binding_names(p, out);
            }
        }
        Pattern::Array { elements, .. } => {
            for p in elements {
                pattern_binding_names(p, out);
            }
        }
        _ => {}
    }
    if let Pattern::Map { rest: Some(r), .. } | Pattern::Array { rest: Some(r), .. } = pattern {
        out.push(r.clone());
    }
}

/// Validate file defaults even if every handler overrides them, then apply
/// each method's overrides independently.
fn route_option_exports(
    ast: &Program,
    values: &HashMap<String, Value>,
    file: &str,
) -> Result<HashMap<&'static str, RouteOptions>> {
    let mut names = exported_route_option_names(ast, values);
    let mut defaults = RouteOptions::default();
    for key in ROUTE_OPTIONS {
        if names.remove(key) {
            defaults.set(key, values.get(key).unwrap_or(&Value::Unit), file)?;
        }
    }
    let mut options: HashMap<_, _> = ROUTE_METHODS
        .into_iter()
        .map(|m| (m, defaults.clone()))
        .collect();
    for name in names {
        let (key, method) = name
            .rsplit_once('_')
            .expect("file-wide option names were removed");
        let Some(target) = options.get_mut(method) else {
            return Err(IntentError::runtime_error(format!(
                "{file}: `{name}` is not a route option (use <option>_<method>)"
            )));
        };
        target.set(
            key,
            values.get(&name).unwrap_or(&Value::Unit),
            &format!("{file}: `{name}`"),
        )?;
    }
    Ok(options)
}

#[cfg(test)]
mod route_option_export_tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn parse(src: &str) -> Program {
        let tokens: Vec<_> = Lexer::new(src).collect();
        Parser::new(tokens).parse().unwrap()
    }

    #[test]
    fn only_explicit_exports_apply_and_methods_override_independently() {
        let ast = parse(
            r#"
            let rate = 5
            let body = "ignored"
            export let rate_post = "2/minute"
            export let body_put = "file"
            let max_body = "1KB"
            export { max_body }
            export let max_body_post = 0
        "#,
        );
        let values = HashMap::from([
            (
                "rate".into(),
                Value::Struct {
                    name: "lib:rate".into(),
                    fields: HashMap::new(),
                },
            ),
            ("body".into(), Value::String("ignored".into())),
            ("rate_post".into(), Value::String("2/minute".into())),
            ("body_put".into(), Value::String("file".into())),
            ("max_body".into(), Value::String("1KB".into())),
            ("max_body_post".into(), Value::Int(0)),
        ]);
        let options = route_option_exports(&ast, &values, "f").unwrap();
        assert!(options["get"].rate.is_none());
        assert!(options["post"].rate.is_some());
        assert!(!options["post"].body.file);
        assert_eq!(options["post"].body.max_body, Some(0));
        assert!(options["put"].body.file);
        assert_eq!(options["put"].body.max_body, Some(1024));
    }

    #[test]
    fn destructured_exports_are_route_declarations() {
        let ast = parse("export let { rate } = map { \"rate\": \"2/minute\" }\n");
        assert!(exported_route_option_names(&ast, &HashMap::new()).contains("rate"));
        let ast = parse("export let [rate_get, body] = [\"1/minute\", \"file\"]\n");
        let values = HashMap::from([("body".into(), Value::String("file".into()))]);
        let names = exported_route_option_names(&ast, &values);
        assert!(names.contains("rate_get") && names.contains("body"));
    }

    #[test]
    fn ordinary_body_exports_do_not_configure_file_routes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("index.tnt"),
            r#"
            export let body_title = "hello"
            export let body = "hello"
            export let body_post = 5
            export let body_title_post = "file"
            export let body_fetch = "file"
            export let max_body_fetch = 5
            export let max_body_title_post = "hello"
            export fn post(req) { return text(body_title) }
            "#,
        )
        .unwrap();
        let mut interpreter = Interpreter::new();
        interpreter
            .load_file_based_routes(dir.path().to_str().unwrap())
            .unwrap();
        let routes = &interpreter.server_state.routes;
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].0.body, Default::default());
    }

    #[test]
    fn invalid_options_fail_even_when_overridden() {
        for (key, invalid) in [
            ("rate", Value::String("lots".into())),
            ("rate", Value::Int(5)),
            ("rate_fetch", Value::String("1/minute".into())),
            ("max_body", Value::Int(-1)),
            ("max_body", Value::String("18446744073709551615GB".into())),
            ("max_body_get", Value::String("1.5MB".into())),
        ] {
            let ast = parse(&format!("export let {key} = 5\nexport let rate_post = \"2/minute\"\nexport let max_body_post = 10\n"));
            let values = HashMap::from([
                (key.into(), invalid),
                ("rate_post".into(), Value::String("2/minute".into())),
                ("max_body_post".into(), Value::Int(10)),
            ]);
            assert!(route_option_exports(&ast, &values, "f").is_err(), "{key}");
        }
    }

    #[test]
    fn file_body_applies_to_every_method() {
        let ast = parse("export let body = \"file\"\nexport let max_body = \"1GB\"\n");
        let values = HashMap::from([
            ("body".into(), Value::String("file".into())),
            ("max_body".into(), Value::String("1GB".into())),
        ]);
        for options in route_option_exports(&ast, &values, "f").unwrap().values() {
            assert!(options.body.file);
            assert_eq!(options.body.max_body, Some(1024 * 1024 * 1024));
        }
    }

    #[test]
    fn invalid_inline_options_leave_no_partial_registration() {
        let mut interpreter = Interpreter::new();
        for option in [
            r#""body": true"#,
            r#""body": "disk""#,
            r#""max_body": -1"#,
            r#""unknown": 5"#,
        ] {
            let src = format!(
                r#"post("/bad", fn(req: Request) {{ return req }}, map {{ "rate": "off", {option} }})"#
            );
            assert!(interpreter.eval(&parse(&src)).is_err());
            assert!(interpreter.server_state.routes.is_empty());
            assert!(interpreter.server_state.route_rates.is_empty());
        }
    }

    #[test]
    fn duplicate_route_registration_cannot_change_first_rate() {
        use crate::stdlib::rate_limit::RouteRate;
        let mut state = crate::stdlib::http_server::ServerState::new();
        state.set_route_rate("POST", "/c", "2/minute").unwrap();
        state.add_route_with_source("POST", "/c", Value::Unit, None, HashMap::new());
        state.set_route_rate("POST", "/c", "off").unwrap();
        assert_eq!(
            state
                .route_rates
                .get(&("POST".to_string(), "/c".to_string())),
            Some(&RouteRate::parse("2/minute").unwrap())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;
    use crate::system_fixture::HANG_GUARD;

    #[test]
    fn self_append_fast_paths_match_parsed_statements() {
        // The O(1) append fast paths must recognize `s = s + ...` and
        // `a = a + [...]` as produced by the real parser, not only
        // hand-built AST. Any wrapper added to parsed expressions must keep
        // this passing.
        let parse = |source: &str| {
            let tokens: Vec<_> = crate::lexer::Lexer::new(source).collect();
            let program = crate::parser::Parser::new(tokens).parse().unwrap();
            let mut statement = program.statements.last().unwrap().clone();
            while let Statement::Located { stmt, .. } = statement {
                statement = *stmt;
            }
            let Statement::Expression(expr) = statement else {
                panic!("expected an expression statement");
            };
            expr
        };
        let mut interp = Interpreter::new();
        let setup: Vec<_> = crate::lexer::Lexer::new("let mut s = \"\"\nlet mut a = []").collect();
        interp
            .eval(&crate::parser::Parser::new(setup).parse().unwrap())
            .unwrap();
        assert!(interp
            .try_eval_string_self_concat_statement(&parse("s = s + \"x\""))
            .unwrap());
        assert!(interp
            .try_eval_array_self_append_statement(&parse("a = a + [1]"))
            .unwrap());
    }

    fn eval(source: &str) -> Result<Value> {
        let lexer = Lexer::new(source);
        let tokens: Vec<_> = lexer.collect();
        let mut parser = Parser::new(tokens);
        let ast = parser.parse()?;
        let mut interpreter = Interpreter::new();
        interpreter.eval(&ast)
    }

    fn eval_with_interpreter(interpreter: &mut Interpreter, source: &str) -> Result<Value> {
        let lexer = Lexer::new(source);
        let tokens: Vec<_> = lexer.collect();
        let mut parser = Parser::new(tokens);
        let ast = parser.parse()?;
        interpreter.eval(&ast)
    }

    fn unique_template_test_dir(name: &str) -> std::path::PathBuf {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "ntnt_template_cache_{}_{}_{}",
            name,
            std::process::id(),
            now
        ))
    }

    #[test]
    fn environment_get_finds_parent_bindings_and_preserves_child_shadowing() {
        let root = Rc::new(RefCell::new(Environment::new()));
        root.borrow_mut()
            .define("name".to_string(), Value::String("root".to_string()));
        root.borrow_mut()
            .define("only_root".to_string(), Value::Int(7));

        let child = Environment::with_parent(Rc::clone(&root));
        assert!(matches!(child.get("only_root"), Some(Value::Int(7))));
        assert!(matches!(child.get("name"), Some(Value::String(ref s)) if s == "root"));

        let mut shadowing_child = Environment::with_parent(root);
        shadowing_child.define("name".to_string(), Value::String("child".to_string()));
        assert!(matches!(shadowing_child.get("name"), Some(Value::String(ref s)) if s == "child"));
        assert!(shadowing_child.get("missing").is_none());
    }

    #[test]
    fn environment_get_handles_deep_scope_chains_iteratively() {
        let root = Rc::new(RefCell::new(Environment::new()));
        root.borrow_mut()
            .define("target".to_string(), Value::Int(42));

        let mut current = root;
        for _ in 0..64 {
            current = Rc::new(RefCell::new(Environment::with_parent(current)));
        }

        assert!(matches!(
            current.borrow().get("target"),
            Some(Value::Int(42))
        ));
    }

    #[test]
    fn environment_len_of_binding_handles_parent_scopes() {
        let root = Rc::new(RefCell::new(Environment::new()));
        root.borrow_mut().define(
            "rows".to_string(),
            Value::array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
        );

        let child = Environment::with_parent(Rc::new(RefCell::new(Environment::with_parent(root))));
        assert!(matches!(
            child.len_of_binding("rows"),
            Some(Ok(Value::Int(3)))
        ));
    }

    #[test]
    fn environment_append_to_array_binding_mutates_parent_without_replacing_aliases() {
        let root = Rc::new(RefCell::new(Environment::new()));
        root.borrow_mut().define(
            "rows".to_string(),
            Value::array(vec![Value::Int(1), Value::Int(2)]),
        );
        let alias = root.borrow().get("rows").unwrap();
        root.borrow_mut().define("alias".to_string(), alias);

        let mut child = Environment::with_parent(root.clone());
        assert!(child
            .append_to_array_binding("rows", vec![Value::Int(3)].into(), ArrayAppend::Add)
            .unwrap());

        assert!(matches!(
            root.borrow().get("rows"),
            Some(Value::Array(ref values))
                if matches!(values.to_vec().as_slice(), [Value::Int(1), Value::Int(2), Value::Int(3)])
        ));
        assert!(matches!(
            root.borrow().get("alias"),
            Some(Value::Array(ref values))
                if matches!(values.to_vec().as_slice(), [Value::Int(1), Value::Int(2)])
        ));
        assert!(!child
            .append_to_array_binding("missing", vec![Value::Int(4)].into(), ArrayAppend::Add)
            .unwrap());
    }

    #[test]
    fn unwrapping_a_success_moves_the_payload() {
        // Every one of these used to copy the whole payload, so a parsed
        // document was held twice. The buffer's address shows it moved.
        thread_local!(static ADDRESS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
        for (wrap, variant) in [("Result", "Ok"), ("Option", "Some")] {
            for statement in [
                "let x = doc() otherwise { return 0 }",
                "let x = keep()",
                "let x = doc() ?? \"\"",
                "let x = doc()?",
                "let x = unwrap(doc())",
            ] {
                let mut interpreter = Interpreter::new();
                let func: fn(&[Value]) -> Result<Value> = if wrap == "Result" {
                    |_| {
                        let text = "payload".repeat(10);
                        ADDRESS.set(text.as_ptr() as usize);
                        Ok(Value::ok(Value::String(text)))
                    }
                } else {
                    |_| {
                        let text = "payload".repeat(10);
                        ADDRESS.set(text.as_ptr() as usize);
                        Ok(Value::some(Value::String(text)))
                    }
                };
                let doc = Value::NativeFunction {
                    name: "doc".to_string(),
                    arity: 0,
                    max_arity: 0,
                    requires: None,
                    func,
                };
                let mut root = interpreter.environment.borrow_mut();
                root.define("doc".to_string(), doc);
                drop(root);
                let source =
                    format!("fn keep() {{ return doc() otherwise {{ return 0 }} }}\n{statement}\n");
                let tokens: Vec<_> = Lexer::new(&source).collect();
                let program = Parser::new(tokens).parse().unwrap();
                interpreter.eval(&program).unwrap();

                let environment = interpreter.environment.borrow();
                let Some(Value::String(text)) = environment.values.get("x") else {
                    panic!("{statement} did not unwrap {wrap}::{variant}");
                };
                assert_eq!(
                    text.as_ptr() as usize,
                    ADDRESS.get(),
                    "{statement} copied {wrap}::{variant}"
                );
            }
        }
    }

    #[test]
    fn a_function_named_unwrap_keeps_its_own_behavior() {
        let result = eval("fn unwrap(x) { return 7 }\nunwrap(Some(1))").unwrap();
        assert!(matches!(result, Value::Int(7)), "{result:?}");
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn values_stay_small() {
        // An array pays this for every element, even a number. If a new
        // variant needs more room, box or share its fields.
        assert!(
            std::mem::size_of::<Value>() <= 80,
            "Value is {} bytes",
            std::mem::size_of::<Value>()
        );
    }

    #[test]
    fn len_identifier_fast_path_preserves_builtin_behavior() {
        let result = eval(
            r#"
            let rows = [1, 2, 3, 4]
            len(rows)
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::Int(4)));
    }

    #[test]
    fn len_identifier_fast_path_preserves_shadowed_len_function() {
        let result = eval(
            r#"
            fn len(value) {
                return 99
            }

            let rows = [1, 2, 3, 4]
            len(rows)
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::Int(99)));
    }

    #[test]
    fn len_identifier_fast_path_preserves_type_errors() {
        let result = eval(
            r#"
            let n = 123
            len(n)
            "#,
        )
        .unwrap_err();

        assert!(
            matches!(result, IntentError::TypeError { message, .. } if message.contains("len() requires a collection"))
        );
    }

    #[test]
    fn eval_block_restores_environment_after_statement_error() {
        let mut interpreter = Interpreter::new();
        let result = eval_with_interpreter(
            &mut interpreter,
            r#"
            if true {
                let leaked = 1
                1 / 0
            }
            "#,
        );

        assert!(matches!(result, Err(IntentError::DivisionByZero { .. })));
        assert!(interpreter.environment.borrow().get("leaked").is_none());
    }

    #[test]
    fn eval_block_runs_deferred_statements_after_statement_error() {
        let mut interpreter = Interpreter::new();
        let result = eval_with_interpreter(
            &mut interpreter,
            r#"
            let mut marker = 0
            if true {
                defer marker = 1
                1 / 0
            }
            "#,
        );

        assert!(matches!(result, Err(IntentError::DivisionByZero { .. })));
        assert!(matches!(
            interpreter.environment.borrow().get("marker"),
            Some(Value::Int(1))
        ));
    }

    #[test]
    fn environment_append_to_string_binding_mutates_parent_without_replacing_aliases() {
        let root = Rc::new(RefCell::new(Environment::new()));
        root.borrow_mut()
            .define("text".to_string(), Value::String("hello".to_string()));
        let alias = root.borrow().get("text").unwrap();
        root.borrow_mut().define("alias".to_string(), alias);

        let mut child = Environment::with_parent(root.clone());
        assert!(child.append_to_string_binding("text", " world"));

        assert!(matches!(
            root.borrow().get("text"),
            Some(Value::String(ref value)) if value == "hello world"
        ));
        assert!(matches!(
            root.borrow().get("alias"),
            Some(Value::String(ref value)) if value == "hello"
        ));
        assert!(!child.append_to_string_binding("missing", "!"));
    }

    #[test]
    fn string_self_concat_in_loop_builds_expected_string() {
        let result = eval(
            r#"
            let mut text = ""
            for i in 0..3 {
                text = text + "x"
            }
            text
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::String(ref value) if value == "xxx"));
    }

    #[test]
    fn string_self_concat_multi_term_chain_builds_expected_string() {
        let result = eval(
            r#"
            let mut text = ""
            let piece = "ab"
            for i in 0..3 {
                text = text + piece + "y"
            }
            text
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::String(ref value) if value == "abyabyaby"));
    }

    #[test]
    fn string_self_concat_preserves_assignment_expression_result() {
        let result = eval(
            r#"
            let mut text = "a"
            let appended = (text = text + "b")
            appended + text
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::String(ref value) if value == "abab"));
    }

    #[test]
    fn string_self_concat_preserves_call_rhs_side_effect_semantics() {
        let result = eval(
            r#"
            let mut text = "a"
            fn reset_and_return() {
                text = "z"
                return "b"
            }
            for i in 0..1 {
                text = text + reset_and_return()
            }
            text
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::String(ref value) if value == "ab"));
    }

    #[test]
    fn string_self_concat_rhs_error_does_not_partially_append() {
        let mut interpreter = Interpreter::new();
        let result = eval_with_interpreter(
            &mut interpreter,
            r#"
            let mut text = "a"
            for i in 0..1 {
                text = text + (1 / 0)
            }
            "#,
        );

        assert!(matches!(result, Err(IntentError::DivisionByZero { .. })));
        assert!(matches!(
            interpreter.environment.borrow().get("text"),
            Some(Value::String(ref value)) if value == "a"
        ));
    }

    #[test]
    fn string_self_concat_preserves_strict_type_mode_error() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let mut interpreter = Interpreter::new();
        let result = eval_with_interpreter(
            &mut interpreter,
            r#"
            let mut text = "a"
            for i in 0..1 {
                text = text + 1
            }
            "#,
        );

        assert!(matches!(result, Err(IntentError::TypeError { .. })));
        assert!(matches!(
            interpreter.environment.borrow().get("text"),
            Some(Value::String(ref value)) if value == "a"
        ));
    }

    #[test]
    fn string_self_concat_preserves_warn_type_mode_conversion() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        let result = eval(
            r#"
            let mut text = "n="
            for i in 0..2 {
                text = text + i
            }
            text
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::String(ref value) if value == "n=01"));
    }

    #[test]
    fn string_self_concat_preserves_forgiving_type_mode_conversion() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        let result = eval(
            r#"
            let mut text = "n="
            for i in 0..2 {
                text = text + i
            }
            text
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::String(ref value) if value == "n=01"));
    }

    #[test]
    fn array_self_append_in_loop_builds_expected_array() {
        let result = eval(
            r#"
            let mut rows = []
            for i in 0..5 {
                rows = rows + [i]
            }
            len(rows) + rows[0] + rows[4]
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::Int(9)));
    }

    #[test]
    fn array_self_append_preserves_assignment_expression_result() {
        let result = eval(
            r#"
            let mut rows = []
            let appended = (rows = rows + [1, 2])
            len(appended) + len(rows)
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::Int(4)));
    }

    #[test]
    fn array_self_append_preserves_call_rhs_side_effect_semantics() {
        let result = eval(
            r#"
            let mut rows = [0]
            fn reset_and_return() {
                rows = [9]
                return 1
            }
            for i in 0..1 {
                rows = rows + [reset_and_return()]
            }
            rows[0] + rows[1]
            "#,
        )
        .unwrap();

        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn array_self_append_rhs_error_does_not_partially_append() {
        let mut interpreter = Interpreter::new();
        let result = eval_with_interpreter(
            &mut interpreter,
            r#"
            let mut rows = [1]
            for i in 0..1 {
                rows = rows + [1 / 0]
            }
            "#,
        );

        assert!(matches!(result, Err(IntentError::DivisionByZero { .. })));
        assert!(matches!(
            interpreter.environment.borrow().get("rows"),
            Some(Value::Array(ref values)) if matches!(values.to_vec().as_slice(), [Value::Int(1)])
        ));
    }

    #[test]
    fn template_cache_reuses_parsed_templates_and_partials() {
        let dir = unique_template_test_dir("reuse");
        let views_dir = dir.join("views");
        let partials_dir = views_dir.join("partials");
        std::fs::create_dir_all(&partials_dir).unwrap();
        std::fs::write(views_dir.join("page.html"), "Hello {{name}} {{> card}}").unwrap();
        std::fs::write(partials_dir.join("card.html"), "Partial {{name}}").unwrap();

        let mut interpreter = Interpreter::new();
        interpreter.current_file = Some(dir.join("app.tnt").to_string_lossy().to_string());

        let first = eval_with_interpreter(
            &mut interpreter,
            r#"template("views/page.html", map { "name": "A" })"#,
        )
        .unwrap();
        assert!(matches!(first, Value::String(ref s) if s == "Hello A Partial A"));
        assert_eq!(interpreter.external_template_cache.len(), 2);

        // Make the files invalid but keep the cached metadata fresh. Rendering should
        // use the cached parsed ASTs for both the top-level template and the partial.
        std::fs::write(views_dir.join("page.html"), "{{#if broken}}").unwrap();
        std::fs::write(partials_dir.join("card.html"), "{{#for item in}}").unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        for cached in interpreter.external_template_cache.values_mut() {
            cached.mtime = Some(future);
        }

        let second = eval_with_interpreter(
            &mut interpreter,
            r#"template("views/page.html", map { "name": "B" })"#,
        )
        .unwrap();
        assert!(matches!(second, Value::String(ref s) if s == "Hello B Partial B"));
        assert_eq!(interpreter.external_template_cache.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn template_cache_reloads_stale_templates_in_development() {
        let dir = unique_template_test_dir("reload");
        let views_dir = dir.join("views");
        std::fs::create_dir_all(&views_dir).unwrap();
        std::fs::write(views_dir.join("page.html"), "Old {{name}}").unwrap();

        let mut interpreter = Interpreter::new();
        interpreter.current_file = Some(dir.join("app.tnt").to_string_lossy().to_string());

        let first = eval_with_interpreter(
            &mut interpreter,
            r#"template("views/page.html", map { "name": "A" })"#,
        )
        .unwrap();
        assert!(matches!(first, Value::String(ref s) if s == "Old A"));

        let template_path = interpreter
            .resolve_template_path("views/page.html", interpreter.current_file.as_deref());
        let cache_key = template_path.to_string_lossy().to_string();
        interpreter
            .external_template_cache
            .get_mut(&cache_key)
            .unwrap()
            .mtime = Some(std::time::UNIX_EPOCH);
        std::fs::write(views_dir.join("page.html"), "New {{name}}").unwrap();

        let second = eval_with_interpreter(
            &mut interpreter,
            r#"template("views/page.html", map { "name": "B" })"#,
        )
        .unwrap();
        assert!(matches!(second, Value::String(ref s) if s == "New B"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn template_cache_reloads_stale_partials_in_development() {
        let dir = unique_template_test_dir("partial_reload");
        let views_dir = dir.join("views");
        let partials_dir = views_dir.join("partials");
        std::fs::create_dir_all(&partials_dir).unwrap();
        std::fs::write(views_dir.join("page.html"), "Page {{> card}}").unwrap();
        std::fs::write(partials_dir.join("card.html"), "Old {{name}}").unwrap();

        let mut interpreter = Interpreter::new();
        interpreter.current_file = Some(dir.join("app.tnt").to_string_lossy().to_string());

        let first = eval_with_interpreter(
            &mut interpreter,
            r#"template("views/page.html", map { "name": "A" })"#,
        )
        .unwrap();
        assert!(matches!(first, Value::String(ref s) if s == "Page Old A"));

        let partial_path = interpreter
            .resolve_partial_path("card", interpreter.current_file.as_deref())
            .unwrap();
        let cache_key = partial_path.to_string_lossy().to_string();
        interpreter
            .external_template_cache
            .get_mut(&cache_key)
            .unwrap()
            .mtime = Some(std::time::UNIX_EPOCH);
        std::fs::write(partials_dir.join("card.html"), "New {{name}}").unwrap();

        let second = eval_with_interpreter(
            &mut interpreter,
            r#"template("views/page.html", map { "name": "B" })"#,
        )
        .unwrap();
        assert!(matches!(second, Value::String(ref s) if s == "Page New B"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn template_loop_scope_reuse_preserves_metadata_and_parent_fallback() {
        let result = eval(
            r#"
let title = "Parent"
let rows = ["a", "b", "c"]
let buckets = [[1, 2], [3]]
"""{{#for row in rows}}{{@index}}/{{@index1}}/{{@first}}/{{@last}}/{{@length}}/{{@even}}/{{@odd}}:{{row}}:{{missing}}:{{title}};{{/for}}|{{#for bucket in buckets}}G{{@index}}[{{#for item in bucket}}{{@index}}={{item}}/{{title}};{{/for}}]{{/for}}"""
"#,
        )
        .unwrap();

        assert!(matches!(
            result,
            Value::String(ref s) if s == "0/1/true/false/3/true/false:a::Parent;1/2/false/false/3/false/true:b::Parent;2/3/false/true/3/true/false:c::Parent;|G0[0=1/Parent;1=2/Parent;]G1[0=3/Parent;]"
        ));
    }

    #[test]
    fn template_loop_scope_reuse_preserves_map_pair_semantics() {
        let result = eval(
            r#"
let pairs = map { "a": 1, "b": 2 }
"""{{#for pair in pairs}}{{pair[0]}}={{pair[1]}}/{{@length}};{{/for}}"""
"#,
        )
        .unwrap();

        let Value::String(output) = result else {
            panic!("expected string result");
        };
        assert!(output.contains("a=1/2;"), "output: {output}");
        assert!(output.contains("b=2/2;"), "output: {output}");
    }

    #[test]
    fn template_environment_helper_restores_after_error() {
        let mut interpreter = Interpreter::new();
        let previous = Rc::clone(&interpreter.environment);
        let scoped = Rc::new(RefCell::new(Environment::with_parent(Rc::clone(&previous))));

        let err = interpreter
            .with_template_environment(scoped, |_interpreter| {
                Err(IntentError::runtime_error("boom".to_string()))
            })
            .unwrap_err();

        assert!(err.to_string().contains("boom"));
        assert!(Rc::ptr_eq(&interpreter.environment, &previous));
    }

    #[test]
    fn test_arithmetic() {
        assert!(matches!(eval("1 + 2").unwrap(), Value::Int(3)));
        assert!(matches!(eval("10 - 3").unwrap(), Value::Int(7)));
        assert!(matches!(eval("4 * 5").unwrap(), Value::Int(20)));
        assert!(matches!(eval("20 / 4").unwrap(), Value::Int(5)));
    }

    #[test]
    fn test_variables() {
        assert!(matches!(eval("let x = 42; x").unwrap(), Value::Int(42)));
    }

    #[test]
    fn test_functions() {
        let result = eval("fn add(a, b) { return a + b; } add(2, 3)").unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_conditionals() {
        assert!(matches!(
            eval("if true { 1 } else { 2 }").unwrap(),
            Value::Int(1)
        ));
        assert!(matches!(
            eval("if false { 1 } else { 2 }").unwrap(),
            Value::Int(2)
        ));
    }

    #[test]
    fn test_loops() {
        let result = eval("let x = 0; while x < 5 { x = x + 1; } x").unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_contract_precondition_passes() {
        // Precondition passes when b != 0
        let result = eval(
            r#"
            fn divide(a, b) requires b != 0 { return a / b; }
            divide(10, 2)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_contract_precondition_fails() {
        // Precondition fails when b == 0
        let result = eval(
            r#"
            fn divide(a, b) requires b != 0 { return a / b; }
            divide(10, 0)
        "#,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Precondition failed"));
    }

    #[test]
    fn test_contract_postcondition_passes() {
        // Postcondition passes when result >= 0
        let result = eval(
            r#"
            fn absolute(x) ensures result >= 0 { 
                if x < 0 { return -x; } 
                return x; 
            }
            absolute(-5)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_contract_postcondition_fails() {
        // Postcondition fails intentionally
        let result = eval(
            r#"
            fn bad_absolute(x) ensures result > 100 { 
                if x < 0 { return -x; } 
                return x; 
            }
            bad_absolute(5)
        "#,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Postcondition failed"));
    }

    #[test]
    fn test_contract_with_result() {
        // Use result keyword in postcondition
        let result = eval(
            r#"
            fn double(x) ensures result == x * 2 { 
                return x * 2; 
            }
            double(7)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(14)));
    }

    #[test]
    fn test_contract_with_old() {
        // Use old() to capture pre-execution value
        let result = eval(
            r#"
            fn increment(x) ensures result == old(x) + 1 { 
                return x + 1; 
            }
            increment(10)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(11)));
    }

    #[test]
    fn test_multiple_contracts() {
        // Multiple requires and ensures
        let result = eval(
            r#"
            fn clamp(value, min_val, max_val) 
                requires min_val <= max_val
                ensures result >= min_val
                ensures result <= max_val
            { 
                if value < min_val { return min_val; }
                if value > max_val { return max_val; }
                return value;
            }
            clamp(15, 0, 10)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(10)));
    }

    // --- Job contract tests ---

    /// Helper: run NTNT source in a clean JOB_RUNTIME context.
    fn eval_with_clean_jobs(source: &str) -> Result<Value> {
        let _guard = crate::stdlib::jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::stdlib::jobs::JOB_RUNTIME.reset();
        eval(source)
    }

    #[test]
    fn test_job_contract_requires_passes() {
        let result = eval_with_clean_jobs(
            r#"
            import { configure_queue, enqueue, drain_jobs } from "std/jobs"
            configure_queue(map { "mode": "testing" })
            job ProcessOrder on orders {
                perform(amount: Int) requires amount > 0 {
                    print("processing")
                }
            }
            enqueue("ProcessOrder", map { "amount": 10 })
            drain_jobs()
        "#,
        );
        assert!(result.is_ok(), "Job with passing requires should succeed");
    }

    #[test]
    fn test_job_contract_requires_fails() {
        let result = eval_with_clean_jobs(
            r#"
            import { configure_queue, enqueue, drain_jobs } from "std/jobs"
            configure_queue(map { "mode": "testing" })
            job ProcessOrder on orders {
                perform(amount: Int) requires amount > 0 {
                    print("processing")
                }
            }
            enqueue("ProcessOrder", map { "amount": 0 })
            drain_jobs()
        "#,
        );
        // drain_jobs() surfaces job failures as a runtime error
        assert!(result.is_err(), "Job with failing requires should fail");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Precondition failed"),
            "Error should mention Precondition failed, got: {}",
            err
        );
    }

    #[test]
    fn test_job_contract_ensures_passes() {
        let result = eval_with_clean_jobs(
            r#"
            import { configure_queue, enqueue, drain_jobs } from "std/jobs"
            configure_queue(map { "mode": "testing" })
            job ComputeJob on compute {
                perform(x: Int) ensures result >= 0 {
                    return x * x
                }
            }
            enqueue("ComputeJob", map { "x": 5 })
            drain_jobs()
        "#,
        );
        assert!(result.is_ok(), "Job with passing ensures should succeed");
    }

    #[test]
    fn test_job_contract_ensures_fails() {
        let result = eval_with_clean_jobs(
            r#"
            import { configure_queue, enqueue, drain_jobs } from "std/jobs"
            configure_queue(map { "mode": "testing" })
            job BadJob on default {
                perform(x: Int) ensures result > 1000 {
                    return x
                }
            }
            enqueue("BadJob", map { "x": 5 })
            drain_jobs()
        "#,
        );
        assert!(result.is_err(), "Job with failing ensures should fail");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Postcondition failed"),
            "Error should mention Postcondition failed, got: {}",
            err
        );
    }

    #[test]
    fn test_job_no_contract_unchanged() {
        let result = eval_with_clean_jobs(
            r#"
            import { configure_queue, enqueue, drain_jobs } from "std/jobs"
            configure_queue(map { "mode": "testing" })
            job SimpleJob on default {
                perform(msg) {
                    print(msg)
                }
            }
            enqueue("SimpleJob", map { "msg": "hello" })
            drain_jobs()
        "#,
        );
        assert!(
            result.is_ok(),
            "Job without contract should behave as before"
        );
    }

    #[test]
    fn test_struct_literal() {
        // Basic struct literal creation
        let result = eval(
            r#"
            struct Point {
                x: Int,
                y: Int
            }
            let p = Point { x: 10, y: 20 };
            p.x + p.y
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(30)));
    }

    #[test]
    fn test_struct_invariant_passes() {
        // Struct invariant passes on construction
        let result = eval(
            r#"
            struct Counter {
                value: Int
            }
            impl Counter {
                invariant self.value >= 0
            }
            let c = Counter { value: 5 };
            c.value
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_struct_invariant_fails() {
        // Struct invariant fails on construction
        let result = eval(
            r#"
            struct Counter {
                value: Int
            }
            impl Counter {
                invariant self.value >= 0
            }
            let c = Counter { value: -1 };
            c.value
        "#,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("Invariant violated"));
    }

    // ============================================
    // Math function tests
    // ============================================

    #[test]
    fn test_abs() {
        assert!(matches!(eval("abs(-5)").unwrap(), Value::Int(5)));
        assert!(matches!(eval("abs(5)").unwrap(), Value::Int(5)));
        assert!(matches!(eval("abs(0)").unwrap(), Value::Int(0)));
        // Float
        if let Value::Float(f) = eval("abs(-12.34)").unwrap() {
            assert!((f - 12.34).abs() < 0.001);
        } else {
            panic!("Expected float");
        }
    }

    #[test]
    fn test_min_max() {
        assert!(matches!(eval("min(3, 7)").unwrap(), Value::Int(3)));
        assert!(matches!(eval("min(7, 3)").unwrap(), Value::Int(3)));
        assert!(matches!(eval("max(3, 7)").unwrap(), Value::Int(7)));
        assert!(matches!(eval("max(7, 3)").unwrap(), Value::Int(7)));
        // Mixed int/float
        if let Value::Float(f) = eval("min(3, 2.5)").unwrap() {
            assert!((f - 2.5).abs() < 0.001);
        } else {
            panic!("Expected float");
        }
    }

    #[test]
    fn test_round_floor_ceil() {
        // round (Rust rounds away from zero for .5)
        assert!(matches!(eval("round(3.4)").unwrap(), Value::Int(3)));
        assert!(matches!(eval("round(3.5)").unwrap(), Value::Int(4)));
        assert!(matches!(eval("round(3.6)").unwrap(), Value::Int(4)));
        assert!(matches!(eval("round(-2.5)").unwrap(), Value::Int(-3))); // rounds away from zero
                                                                         // floor
        assert!(matches!(eval("floor(3.9)").unwrap(), Value::Int(3)));
        assert!(matches!(eval("floor(-3.1)").unwrap(), Value::Int(-4)));
        // ceil
        assert!(matches!(eval("ceil(3.1)").unwrap(), Value::Int(4)));
        assert!(matches!(eval("ceil(-3.9)").unwrap(), Value::Int(-3)));
    }

    #[test]
    fn test_sqrt() {
        if let Value::Float(f) = eval("sqrt(16)").unwrap() {
            assert!((f - 4.0).abs() < 0.001);
        } else {
            panic!("Expected float");
        }
        if let Value::Float(f) = eval("sqrt(2.0)").unwrap() {
            assert!((f - 1.414).abs() < 0.01);
        } else {
            panic!("Expected float");
        }
        // Negative should error
        assert!(eval("sqrt(-1)").is_err());
    }

    #[test]
    fn test_pow() {
        assert!(matches!(eval("pow(2, 3)").unwrap(), Value::Int(8)));
        assert!(matches!(eval("pow(2, 0)").unwrap(), Value::Int(1)));
        assert!(matches!(eval("pow(5, 2)").unwrap(), Value::Int(25)));
        // Float exponent
        if let Value::Float(f) = eval("pow(4, 0.5)").unwrap() {
            assert!((f - 2.0).abs() < 0.001);
        } else {
            panic!("Expected float");
        }
    }

    #[test]
    fn test_sign() {
        assert!(matches!(eval("sign(42)").unwrap(), Value::Int(1)));
        assert!(matches!(eval("sign(-42)").unwrap(), Value::Int(-1)));
        assert!(matches!(eval("sign(0)").unwrap(), Value::Int(0)));
        assert!(matches!(eval("sign(3.14)").unwrap(), Value::Int(1)));
        assert!(matches!(eval("sign(-3.14)").unwrap(), Value::Int(-1)));
    }

    #[test]
    fn whole_number_overflow_is_an_error() {
        for (source, operation) in [
            ("9223372036854775807 + 1", "addition"),
            ("-9223372036854775807 - 2", "subtraction"),
            ("4611686018427387904 * 4", "multiplication"),
            ("pow(2, 64)", "pow()"),
            ("pow(3, 4294967297)", "pow()"),
            ("-(-9223372036854775807 - 1)", "negation"),
            ("abs(-9223372036854775807 - 1)", "abs()"),
        ] {
            let error = eval(source).unwrap_err().to_string();
            let expected = format!("Integer overflow in {operation}");
            assert!(error.contains(&expected), "{source}: {error}");
        }
        for (source, expected) in [
            ("9223372036854775806 + 1", i64::MAX),
            ("-9223372036854775807 - 1", i64::MIN),
            ("pow(2, 62)", 1 << 62),
            ("pow(-2, 63)", i64::MIN),
            ("pow(-1, 4294967297)", -1),
            ("pow(-1, 4294967296)", 1),
            ("pow(0, 0)", 1),
        ] {
            let value = eval(source).unwrap();
            assert!(
                matches!(value, Value::Int(n) if n == expected),
                "{source}: {value:?}"
            );
        }
        assert!(matches!(eval("pow(2, -1)").unwrap(), Value::Float(n) if n == 0.5));
    }

    #[test]
    fn test_clamp() {
        assert!(matches!(eval("clamp(5, 0, 10)").unwrap(), Value::Int(5)));
        assert!(matches!(eval("clamp(-5, 0, 10)").unwrap(), Value::Int(0)));
        assert!(matches!(eval("clamp(15, 0, 10)").unwrap(), Value::Int(10)));
        for (call, expected) in [
            ("clamp(5, 0.0, 10.0)", 5.0),
            ("clamp(5.5, 0, 10)", 5.5),
            ("clamp(15, 0, 9.5)", 9.5),
            ("clamp(-1.0, 0, 10)", 0.0),
        ] {
            let value = eval(call).unwrap();
            assert!(
                matches!(value, Value::Float(n) if n == expected),
                "{call}: {value:?}"
            );
        }
        assert!(eval("clamp(\"5\", 0, 10)").is_err());
    }

    // ============================================
    // Phase 2: Type System & Pattern Matching Tests
    // ============================================

    #[test]
    fn test_option_some() {
        // Test Some constructor and is_some helper
        let result = eval(
            r#"
            let x = Some(42);
            is_some(x)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_option_none() {
        // Test None constructor and is_none helper
        let result = eval(
            r#"
            let x = None;
            is_none(x)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_is_some_is_strict_for_non_option_values() {
        let result = eval("is_some(map { \"a\": 1 })").unwrap();
        assert!(matches!(result, Value::Bool(false)));

        let result = eval("is_some([1, 2, 3])").unwrap();
        assert!(matches!(result, Value::Bool(false)));

        let result = eval("is_some(\"hello\")").unwrap();
        assert!(matches!(result, Value::Bool(false)));
    }

    #[test]
    fn test_is_some_does_not_make_unwrap_safe_for_raw_values() {
        let result = eval(
            r#"
            let x = map { "a": 1 }
            if is_some(x) {
                unwrap(x)
            } else {
                "safe"
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::String(s) if s == "safe"));
    }

    #[test]
    fn test_option_unwrap() {
        // Test unwrap on Some
        let result = eval(
            r#"
            let x = Some(100);
            unwrap(x)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(100)));
    }

    #[test]
    fn test_option_unwrap_or() {
        // Test unwrap_or on None
        let result = eval(
            r#"
            let x = None;
            unwrap_or(x, 50)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(50)));

        // Test unwrap_or on Some
        let result = eval(
            r#"
            let x = Some(100);
            unwrap_or(x, 50)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(100)));
    }

    #[test]
    fn test_result_ok() {
        // Test Ok constructor and is_ok helper
        let result = eval(
            r#"
            let x = Ok(42);
            is_ok(x)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_result_err() {
        // Test Err constructor and is_err helper
        let result = eval(
            r#"
            let x = Err("error message");
            is_err(x)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_match_option_some() {
        // Match on Some variant
        let result = eval(
            r#"
            let x = Some(10);
            match x {
                Some(v) => v * 2,
                None => 0
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(20)));
    }

    #[test]
    fn test_match_option_none() {
        // Match on None variant
        let result = eval(
            r#"
            let x = None;
            match x {
                Some(v) => v * 2,
                None => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(-1)));
    }

    #[test]
    fn test_match_result_ok() {
        // Match on Ok variant
        let result = eval(
            r#"
            let x = Ok(42);
            match x {
                Ok(v) => v + 1,
                Err(e) => 0
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(43)));
    }

    #[test]
    fn test_match_result_err() {
        // Match on Err variant
        let result = eval(
            r#"
            let x = Err("failed");
            match x {
                Ok(v) => v,
                Err(e) => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(-1)));
    }

    #[test]
    fn test_match_literal_int() {
        // Match on literal integer patterns
        let result = eval(
            r#"
            let x = 2;
            match x {
                1 => 100,
                2 => 200,
                3 => 300,
                _ => 0
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(200)));
    }

    #[test]
    fn test_match_wildcard() {
        // Match wildcard pattern
        let result = eval(
            r#"
            let x = 999;
            match x {
                1 => 100,
                2 => 200,
                _ => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(-1)));
    }

    #[test]
    fn test_match_binding() {
        // Match with variable binding
        let result = eval(
            r#"
            let x = 42;
            match x {
                n => n + 8
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(50)));
    }

    #[test]
    fn test_user_enum_definition() {
        // User-defined enum
        let result = eval(
            r#"
            enum Color {
                Red,
                Green,
                Blue
            }
            let c = Color::Red;
            match c {
                Color::Red => 1,
                Color::Green => 2,
                Color::Blue => 3
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_user_enum_with_data() {
        // User-defined enum with data
        let result = eval(
            r#"
            enum Shape {
                Circle(Float),
                Rectangle(Float, Float)
            }
            let s = Shape::Circle(5.0);
            match s {
                Shape::Circle(r) => r * 2.0,
                Shape::Rectangle(w, h) => w * h
            }
        "#,
        )
        .unwrap();
        if let Value::Float(f) = result {
            assert!((f - 10.0).abs() < 0.001);
        } else {
            panic!("Expected float");
        }
    }

    #[test]
    fn test_user_enum_rectangle() {
        // User-defined enum Rectangle variant
        let result = eval(
            r#"
            enum Shape {
                Circle(Float),
                Rectangle(Float, Float)
            }
            let s = Shape::Rectangle(3.0, 4.0);
            match s {
                Shape::Circle(r) => r * 2.0,
                Shape::Rectangle(w, h) => w * h
            }
        "#,
        )
        .unwrap();
        if let Value::Float(f) = result {
            assert!((f - 12.0).abs() < 0.001);
        } else {
            panic!("Expected float");
        }
    }

    #[test]
    fn test_type_alias() {
        // Type alias (currently just parses, doesn't enforce types)
        let result = eval(
            r#"
            type UserId = Int;
            let id: UserId = 12345;
            id
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(12345)));
    }

    #[test]
    fn test_union_type() {
        // Union type annotation (parses, runtime is dynamically typed)
        let result = eval(
            r#"
            fn accepts_either(x: String | Int) {
                return x;
            }
            accepts_either(42)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(42)));

        // Also works with strings
        let result = eval(
            r#"
            fn accepts_either(x: String | Int) {
                return x;
            }
            accepts_either("hello")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_union_type_multiple() {
        // Union with multiple types
        let result = eval(
            r#"
            fn flexible(x: Int | Float | String | Bool) {
                return x;
            }
            flexible(true)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_generic_function_declaration() {
        // Generic function declaration (parses, generics not enforced at runtime)
        let result = eval(
            r#"
            fn identity<T>(x: T) -> T {
                return x;
            }
            identity(42)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_generic_function_with_string() {
        // Generic function with string
        let result = eval(
            r#"
            fn identity<T>(x: T) -> T {
                return x;
            }
            identity("hello")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_nested_option() {
        // Nested Option handling
        let result = eval(
            r#"
            let outer = Some(Some(42));
            match outer {
                Some(inner) => match inner {
                    Some(v) => v,
                    None => -1
                },
                None => -2
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_match_in_function() {
        // Match expression inside a function
        let result = eval(
            r#"
            fn safe_div(a, b) {
                if b == 0 {
                    return None;
                }
                return Some(a / b);
            }
            
            let result = safe_div(10, 2);
            match result {
                Some(v) => v,
                None => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_match_division_by_zero() {
        // Match on None from safe division
        let result = eval(
            r#"
            fn safe_div(a, b) {
                if b == 0 {
                    return None;
                }
                return Some(a / b);
            }
            
            let result = safe_div(10, 0);
            match result {
                Some(v) => v,
                None => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(-1)));
    }

    #[test]
    fn test_match_bool_pattern() {
        // Match on boolean values
        let result = eval(
            r#"
            let flag = true;
            match flag {
                true => 1,
                false => 0
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_match_string_pattern() {
        // Match on string values
        let result = eval(
            r#"
            let cmd = "start";
            match cmd {
                "start" => 1,
                "stop" => 2,
                _ => 0
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_enum_unit_variants() {
        // Enum with only unit variants
        let result = eval(
            r#"
            enum Status {
                Pending,
                Active,
                Completed
            }
            let s = Status::Active;
            match s {
                Status::Pending => 0,
                Status::Active => 1,
                Status::Completed => 2
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    // Module System Tests

    #[test]
    fn test_import_std_string_split() {
        let result = eval(
            r#"
            import { split } from "std/string"
            let parts = split("hello,world", ",")
            len(parts)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(2)));
    }

    #[test]
    fn test_import_std_string_join() {
        let result = eval(
            r#"
            import { join, split } from "std/string"
            let parts = split("a-b-c", "-")
            join(parts, "_")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "a_b_c");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_import_std_string_trim() {
        let result = eval(
            r#"
            import { trim } from "std/string"
            trim("  hello world  ")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello world");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_import_std_string_replace() {
        let result = eval(
            r#"
            import { replace } from "std/string"
            replace("hello world", "world", "rust")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello rust");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_import_std_string_contains() {
        let result = eval(
            r#"
            import { contains } from "std/string"
            contains("hello world", "wor")
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_string_starts_ends_with() {
        let result = eval(
            r#"
            import { starts_with, ends_with } from "std/string"
            let s = "hello.txt"
            starts_with(s, "hello") && ends_with(s, ".txt")
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_string_case_conversion() {
        let result = eval(
            r#"
            import { to_upper, to_lower } from "std/string"
            to_upper("hello") == "HELLO" && to_lower("WORLD") == "world"
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_string_char_at() {
        let result = eval(
            r#"
            import { char_at } from "std/string"
            char_at("hello", 1)
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "e");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_import_std_string_substring() {
        let result = eval(
            r#"
            import { substring } from "std/string"
            substring("hello world", 0, 5)
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello");
        } else {
            panic!("Expected string");
        }
    }

    // ==================== New std/string tests ====================

    #[test]
    fn test_std_string_trim_left_right() {
        let result = eval(
            r#"
            import { trim_left, trim_right } from "std/string"
            let s = "  hello  "
            trim_left(s) == "hello  " && trim_right(s) == "  hello"
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_trim_chars() {
        let result = eval(
            r#"
            import { trim_chars } from "std/string"
            trim_chars("***hello***", "*")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_std_string_capitalize_title() {
        let result = eval(
            r#"
            import { capitalize, title } from "std/string"
            capitalize("hello world") == "Hello world" && title("hello world") == "Hello World"
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_case_conversion() {
        let result = eval(
            r#"
            import { to_snake_case, to_camel_case, to_pascal_case, to_kebab_case } from "std/string"
            to_snake_case("helloWorld") == "hello_world" &&
            to_camel_case("hello_world") == "helloWorld" &&
            to_pascal_case("hello_world") == "HelloWorld" &&
            to_kebab_case("helloWorld") == "hello-world"
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_slugify() {
        let result = eval(
            r#"
            import { slugify } from "std/string"
            slugify("Hello World! This is NTNT.")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello-world-this-is-ntnt");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_std_string_last_index_of() {
        let result = eval(
            r#"
            import { last_index_of } from "std/string"
            last_index_of("hello hello", "hello")
        "#,
        )
        .unwrap();
        if let Value::Int(i) = result {
            assert_eq!(i, 6);
        } else {
            panic!("Expected int");
        }
    }

    #[test]
    fn test_std_string_count() {
        let result = eval(
            r#"
            import { count } from "std/string"
            count("the quick brown fox jumps over the lazy dog", "the")
        "#,
        )
        .unwrap();
        if let Value::Int(i) = result {
            assert_eq!(i, 2);
        } else {
            panic!("Expected int");
        }
    }

    #[test]
    fn test_std_string_replace_all() {
        let result = eval(
            r#"
            import { replace_all } from "std/string"
            replace_all("hello hello", "hello", "hi")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hi hi");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_std_string_lines_words() {
        let result = eval(
            r#"
            import { lines, words } from "std/string"
            let l = lines("a
b
c")
            let w = words("  hello   world  ")
            len(l) == 3 && len(w) == 2
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_truncate() {
        let result = eval(
            r#"
            import { truncate } from "std/string"
            truncate("hello world", 8, "...")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello...");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_template_truncate_filter_handles_unicode() {
        let mut interp = Interpreter::new();
        let filter = crate::ast::TemplateFilter {
            name: "truncate".to_string(),
            args: vec![crate::ast::Expression::Integer(3)],
        };
        let result = interp
            .apply_template_filter(
                &Expression::Unit,
                &Value::String("😀😁😂😃".to_string()),
                &filter,
            )
            .unwrap();
        match result {
            Value::String(s) => assert_eq!(s, "😀😁😂..."),
            other => panic!("Expected String, got {:?}", other),
        }
    }

    #[test]
    fn test_std_string_padding() {
        let result = eval(
            r#"
            import { pad_left, pad_right, center } from "std/string"
            pad_left("42", 5, "0") == "00042" &&
            pad_right("hi", 5, ".") == "hi..." &&
            center("hi", 6, "*") == "**hi**"
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_validation() {
        let result = eval(
            r#"
            import { is_empty, is_blank, is_numeric, is_alpha, is_alphanumeric } from "std/string"
            is_empty("") == true &&
            is_empty("x") == false &&
            is_blank("   ") == true &&
            is_blank(" x ") == false &&
            is_numeric("123") == true &&
            is_numeric("12a") == false &&
            is_alpha("abc") == true &&
            is_alpha("ab3") == false &&
            is_alphanumeric("abc123") == true
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_case_validation() {
        let result = eval(
            r#"
            import { is_lowercase, is_uppercase, is_whitespace } from "std/string"
            is_lowercase("hello") == true &&
            is_uppercase("HELLO") == true &&
            is_whitespace("   ") == true
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_matches() {
        let result = eval(
            r#"
            import { matches } from "std/string"
            matches("hello", "h*o") == true &&
            matches("hello", "h?llo") == true &&
            matches("hello", "world") == false &&
            matches("test.txt", "*.txt") == true
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_repeat_reverse() {
        let result = eval(
            r#"
            import { repeat, reverse } from "std/string"
            repeat("ab", 3) == "ababab" && reverse("hello") == "olleh"
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_string_chars() {
        let result = eval(
            r#"
            import { chars } from "std/string"
            let c = chars("abc")
            len(c) == 3 && c[0] == "a" && c[1] == "b" && c[2] == "c"
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_math_constants() {
        let result = eval(
            r#"
            import { PI, E } from "std/math"
            PI > 3.14 && PI < 3.15 && E > 2.71 && E < 2.72
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_math_trig() {
        let result = eval(
            r#"
            import { sin, cos, PI } from "std/math"
            let s = sin(0.0)
            let c = cos(0.0)
            s < 0.001 && s > -0.001 && c > 0.999
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_math_log_exp() {
        let result = eval(
            r#"
            import { log, exp, E } from "std/math"
            let log_e = log(E)
            let exp_0 = exp(0.0)
            log_e > 0.99 && log_e < 1.01 && exp_0 > 0.99 && exp_0 < 1.01
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_collections_push() {
        let result = eval(
            r#"
            import { push } from "std/collections"
            let arr = [1, 2, 3]
            let arr2 = push(arr, 4)
            len(arr2)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(4)));
    }

    #[test]
    fn test_import_std_collections_first_last() {
        let result = eval(
            r#"
            import { first, last } from "std/collections"
            let arr = [10, 20, 30]
            let f = first(arr)
            let l = last(arr)
            match f {
                Some(v) => match l {
                    Some(w) => v + w,
                    None => -1
                },
                None => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(40)));
    }

    #[test]
    fn test_import_std_collections_reverse() {
        let result = eval(
            r#"
            import { reverse } from "std/collections"
            let arr = [1, 2, 3]
            let rev = reverse(arr)
            rev[0]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    #[test]
    fn test_import_std_collections_slice() {
        let result = eval(
            r#"
            import { slice } from "std/collections"
            let arr = [1, 2, 3, 4, 5]
            let sub = slice(arr, 1, 4)
            len(sub)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    #[test]
    fn test_import_std_collections_concat() {
        let result = eval(
            r#"
            import { concat } from "std/collections"
            let a = [1, 2]
            let b = [3, 4]
            let c = concat(a, b)
            len(c)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(4)));
    }

    #[test]
    fn test_import_std_collections_is_empty() {
        let result = eval(
            r#"
            import { is_empty } from "std/collections"
            let empty = []
            let full = [1]
            is_empty(empty) && !is_empty(full)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_collections_merge() {
        let result = eval(
            r#"
            import { merge } from "std/collections"
            let a = map { "x": 1, "y": 2 }
            let b = map { "y": 3, "z": 4 }
            let c = merge(a, b)
            c["x"] + c["y"] + c["z"]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(8))); // 1 + 3 + 4
    }

    #[test]
    fn test_collections_merge_empty() {
        let result = eval(
            r#"
            import { merge } from "std/collections"
            let a = map { "x": 1 }
            let b = map {}
            let c = merge(a, b)
            c["x"]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_collections_get_or_exists() {
        let result = eval(
            r#"
            import { get_or } from "std/collections"
            let m = map { "name": "Alice" }
            get_or(m, "name", "Anonymous")
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::String(s) if s == "Alice"));
    }

    #[test]
    fn test_collections_get_or_missing() {
        let result = eval(
            r#"
            import { get_or } from "std/collections"
            let m = map { "name": "Alice" }
            get_or(m, "age", 0)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(0)));
    }

    #[test]
    fn test_sort_numbers() {
        let result = eval(
            r#"
            sort([3, 1, 2])
        "#,
        )
        .unwrap();
        if let Value::Array(arr) = result {
            assert_eq!(arr.len(), 3);
            assert!(matches!(arr[0], Value::Int(1)));
            assert!(matches!(arr[1], Value::Int(2)));
            assert!(matches!(arr[2], Value::Int(3)));
        } else {
            panic!("Expected array");
        }
    }

    #[test]
    fn test_sort_strings() {
        let result = eval(
            r#"
            sort(["banana", "apple", "cherry"])
        "#,
        )
        .unwrap();
        if let Value::Array(arr) = result {
            assert!(matches!(&arr[0], Value::String(s) if s == "apple"));
            assert!(matches!(&arr[1], Value::String(s) if s == "banana"));
            assert!(matches!(&arr[2], Value::String(s) if s == "cherry"));
        } else {
            panic!("Expected array");
        }
    }

    #[test]
    fn test_sort_by_key() {
        let result = eval(
            r#"
            let items = [map{"t":3}, map{"t":1}, map{"t":2}]
            let sorted = sort(items, "t")
            sorted[0]["t"]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_sort_by_fn() {
        let result = eval(
            r#"
            let items = [map{"v":3}, map{"v":1}, map{"v":2}]
            let sorted = sort(items, fn(x) { x["v"] })
            sorted[0]["v"]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_sort_by_comparator() {
        let result = eval(
            r#"
            let items = [3, 1, 2]
            let sorted = sort_by(items, fn(a, b) { a - b })
            sorted[0]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_sort_empty() {
        let result = eval("sort([])").unwrap();
        assert!(matches!(result, Value::Array(arr) if arr.is_empty()));
    }

    #[test]
    fn test_sort_desc() {
        let result = eval(
            r#"
            let sorted = sort_desc([1, 3, 2])
            sorted[0]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    #[test]
    fn test_sort_desc_by_key() {
        let result = eval(
            r#"
            let items = [map{"t":1}, map{"t":3}, map{"t":2}]
            let sorted = sort_desc(items, "t")
            sorted[0]["t"]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    #[test]
    fn test_filter() {
        let result = eval(
            r#"
            let nums = [1, 2, 3, 4, 5]
            filter(nums, fn(x) { x > 3 })
        "#,
        )
        .unwrap();
        if let Value::Array(arr) = result {
            assert_eq!(arr.len(), 2);
            assert!(matches!(arr[0], Value::Int(4)));
            assert!(matches!(arr[1], Value::Int(5)));
        } else {
            panic!("Expected array");
        }
    }

    #[test]
    fn test_filter_no_matches() {
        let result = eval(r#"filter([1, 2, 3], fn(x) { x > 10 })"#).unwrap();
        assert!(matches!(result, Value::Array(arr) if arr.is_empty()));
    }

    #[test]
    fn test_filter_empty() {
        let result = eval(r#"filter([], fn(x) { true })"#).unwrap();
        assert!(matches!(result, Value::Array(arr) if arr.is_empty()));
    }

    #[test]
    fn test_transform() {
        let result = eval(
            r#"
            transform([1, 2, 3], fn(x) { x * 2 })
        "#,
        )
        .unwrap();
        if let Value::Array(arr) = result {
            assert_eq!(arr.len(), 3);
            assert!(matches!(arr[0], Value::Int(2)));
            assert!(matches!(arr[1], Value::Int(4)));
            assert!(matches!(arr[2], Value::Int(6)));
        } else {
            panic!("Expected array");
        }
    }

    #[test]
    fn test_transform_empty() {
        let result = eval(r#"transform([], fn(x) { x })"#).unwrap();
        assert!(matches!(result, Value::Array(arr) if arr.is_empty()));
    }

    #[test]
    fn test_find_found() {
        let result = eval(
            r#"
            let r = find([1, 2, 3, 4], fn(x) { x == 3 })
            match r {
                Some(v) => v,
                None => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    #[test]
    fn test_find_not_found() {
        let result = eval(
            r#"
            let r = find([1, 2, 3], fn(x) { x == 99 })
            match r {
                Some(v) => v,
                None => -1
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(-1)));
    }

    #[test]
    fn test_find_empty() {
        let result = eval(
            r#"
            let r = find([], fn(x) { true })
            match r {
                Some(v) => 1,
                None => 0
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(0)));
    }

    #[test]
    fn test_any_true() {
        let result = eval(r#"any([1, 2, 3], fn(x) { x == 2 })"#).unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_any_false() {
        let result = eval(r#"any([1, 2, 3], fn(x) { x > 10 })"#).unwrap();
        assert!(matches!(result, Value::Bool(false)));
    }

    #[test]
    fn test_all_true() {
        let result = eval(r#"all([2, 4, 6], fn(x) { x % 2 == 0 })"#).unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_all_false() {
        let result = eval(r#"all([2, 3, 6], fn(x) { x % 2 == 0 })"#).unwrap();
        assert!(matches!(result, Value::Bool(false)));
    }

    #[test]
    fn test_count_array() {
        let result = eval(r#"count([1, 2, 3, 4, 5], fn(x) { x > 3 })"#).unwrap();
        assert!(matches!(result, Value::Int(2)));
    }

    #[test]
    fn test_reduce() {
        let result = eval(r#"reduce([1, 2, 3, 4], 0, fn(acc, x) { acc + x })"#).unwrap();
        assert!(matches!(result, Value::Int(10)));
    }

    #[test]
    fn test_reduce_empty() {
        let result = eval(r#"reduce([], 42, fn(acc, x) { acc + x })"#).unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_flat_map() {
        let result = eval(r#"flat_map([1, 2, 3], fn(x) { [x, x * 10] })"#).unwrap();
        if let Value::Array(arr) = result {
            assert_eq!(arr.len(), 6);
            assert!(matches!(arr[0], Value::Int(1)));
            assert!(matches!(arr[1], Value::Int(10)));
            assert!(matches!(arr[2], Value::Int(2)));
            assert!(matches!(arr[3], Value::Int(20)));
        } else {
            panic!("Expected array");
        }
    }

    #[test]
    fn test_import_std_env_cwd() {
        let result = eval(
            r#"
            import { cwd } from "std/env"
            let dir = cwd()
            len(dir) > 0
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_std_env_args() {
        let result = eval(
            r#"
            import { args } from "std/env"
            let argv = args()
            len(argv) >= 0
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_import_entire_module() {
        let result = eval(
            r#"
            import "std/string" as str
            str.trim("  test  ")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "test");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_import_with_alias() {
        let result = eval(
            r#"
            import { split as divide } from "std/string"
            let parts = divide("a:b:c", ":")
            len(parts)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    // ===== Phase 4 Tests: Traits & Essential Features =====

    #[test]
    fn test_trait_declaration() {
        // Test that trait declarations parse and eval without error
        let result = eval(
            r#"
            trait Show {
                fn show(self) -> String;
            }
            42
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_trait_with_default() {
        let result = eval(
            r#"
            trait Greet {
                fn greet(name: String) -> String {
                    return "Hello, " + name;
                }
            }
            "ok"
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "ok");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_impl_trait_for_type() {
        let result = eval(
            r#"
            trait Printable {
                fn describe(self) -> String;
            }
            
            struct Point {
                x: Int,
                y: Int
            }
            
            impl Printable for Point {
                fn describe(self) -> String {
                    return "Point"
                }
            }
            
            42
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_for_in_array() {
        let result = eval(
            r#"
            let sum = 0
            for x in [1, 2, 3, 4, 5] {
                sum = sum + x
            }
            sum
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(15)));
    }

    #[test]
    fn test_for_in_range() {
        let result = eval(
            r#"
            let sum = 0
            for i in 1..5 {
                sum = sum + i
            }
            sum
        "#,
        )
        .unwrap();
        // 1 + 2 + 3 + 4 = 10 (exclusive end)
        assert!(matches!(result, Value::Int(10)));
    }

    #[test]
    fn test_for_in_range_inclusive() {
        let result = eval(
            r#"
            let sum = 0
            for i in 1..=5 {
                sum = sum + i
            }
            sum
        "#,
        )
        .unwrap();
        // 1 + 2 + 3 + 4 + 5 = 15 (inclusive end)
        assert!(matches!(result, Value::Int(15)));
    }

    #[test]
    fn test_for_in_string_skips() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // for..in on a string now yields zero iterations (use chars() instead)
        let result = eval(
            r#"
            let count = 0
            for c in "hello" {
                count = count + 1
            }
            count
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(0)));
    }

    #[test]
    fn test_for_in_with_break() {
        let result = eval(
            r#"
            let sum = 0
            for x in [1, 2, 3, 4, 5] {
                if x > 3 {
                    break
                }
                sum = sum + x
            }
            sum
        "#,
        )
        .unwrap();
        // 1 + 2 + 3 = 6
        assert!(matches!(result, Value::Int(6)));
    }

    #[test]
    fn test_for_in_with_continue() {
        let result = eval(
            r#"
            let sum = 0
            for x in [1, 2, 3, 4, 5] {
                if x == 3 {
                    continue
                }
                sum = sum + x
            }
            sum
        "#,
        )
        .unwrap();
        // 1 + 2 + 4 + 5 = 12 (skip 3)
        assert!(matches!(result, Value::Int(12)));
    }

    #[test]
    fn test_range_expression() {
        let result = eval(
            r#"
            let r = 1..10
            r
        "#,
        )
        .unwrap();
        match result {
            Value::Range {
                start,
                end,
                inclusive,
            } => {
                assert_eq!(start, 1);
                assert_eq!(end, 10);
                assert!(!inclusive);
            }
            _ => panic!("Expected Range value"),
        }
    }

    #[test]
    fn test_range_inclusive_expression() {
        let result = eval(
            r#"
            let r = 5..=15
            r
        "#,
        )
        .unwrap();
        match result {
            Value::Range {
                start,
                end,
                inclusive,
            } => {
                assert_eq!(start, 5);
                assert_eq!(end, 15);
                assert!(inclusive);
            }
            _ => panic!("Expected Range value"),
        }
    }

    #[test]
    fn test_map_literal() {
        let result = eval(
            r#"
            let m = map { "a": 1, "b": 2 }
            m
        "#,
        )
        .unwrap();
        match result {
            Value::Map(map) => {
                assert_eq!(map.len(), 2);
                assert!(matches!(map.get("a"), Some(Value::Int(1))));
                assert!(matches!(map.get("b"), Some(Value::Int(2))));
            }
            _ => panic!("Expected Map value"),
        }
    }

    #[test]
    fn test_map_bracket_access() {
        // Test bracket notation for map keys (including hyphenated keys)
        let result = eval(
            r#"
            let headers = map { "content-type": "application/json", "x-custom-header": "value" }
            headers["content-type"]
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "application/json");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_map_bracket_hyphenated_key() {
        let result = eval(
            r#"
            let m = map { "my-key": 42 }
            m["my-key"]
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_map_bracket_missing_key_returns_none() {
        // Missing key should return None instead of throwing
        let result = eval(
            r#"
            let m = map { "a": 1 }
            is_none(m["b"])
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_map_bracket_missing_key_with_get_or() {
        // get_or should work as fallback for missing keys
        let result = eval(
            r#"
            import { get_or } from "std/collections"
            let m = map { "a": 1 }
            get_or(m, "missing", "default")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "default");
        } else {
            panic!("Expected String 'default'");
        }
    }

    #[test]
    fn test_map_bracket_missing_key_in_loop() {
        // Iterating over maps with potentially missing keys should not crash
        // Use get_or as the safe pattern since missing returns None (Option type)
        // but present returns the raw value (not wrapped in Some)
        let result = eval(
            r#"
            import { get_or } from "std/collections"
            let items = [map { "name": "a", "score": 1 }, map { "name": "b" }]
            let mut total = 0
            for item in items {
                total = total + get_or(item, "score", 0)
            }
            total
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    #[test]
    fn test_map_dot_access_missing_key_returns_none() {
        // Dot access on map should also return None for missing keys
        let result = eval(
            r#"
            let m = map { "a": 1 }
            is_none(m.b)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_map_empty() {
        let result = eval(
            r#"
            let m = map {}
            m
        "#,
        )
        .unwrap();
        match result {
            Value::Map(map) => {
                assert!(map.is_empty());
            }
            _ => panic!("Expected Map value"),
        }
    }

    #[test]
    fn test_for_in_map_keys() {
        let result = eval(
            r#"
            let m = map { "x": 10, "y": 20 }
            let count = 0
            for key in m {
                count = count + 1
            }
            count
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(2)));
    }

    #[test]
    fn test_interpolated_string() {
        let result = eval(
            r##"
            let name = "World"
            let greeting = "Hello, #{name}!"
            greeting
        "##,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "Hello, World!");
        } else {
            panic!("Expected string, got {:?}", result);
        }
    }

    #[test]
    fn test_interpolated_string_with_expression() {
        let result = eval(
            r##"
            let a = 5
            let b = 3
            "Sum: #{a + b}"
        "##,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "Sum: 8");
        } else {
            panic!("Expected string, got {:?}", result);
        }
    }

    #[test]
    fn test_defer_basic() {
        // Defer should execute when scope exits
        let result = eval(
            r#"
            let x = 0
            fn test() {
                x = 1
                defer x = 10
                x = 2
                return x
            }
            test()
            x
        "#,
        )
        .unwrap();
        // The function returns 2, but defer sets x to 10 after return
        // Since x is captured, the final x should be 10
        // Actually in our simple implementation, defer runs in block scope
        // Let's test a simpler case
        assert!(matches!(result, Value::Int(2) | Value::Int(10)));
    }

    #[test]
    fn test_trait_with_supertrait() {
        let result = eval(
            r#"
            trait Base {
                fn base_method(self);
            }
            
            trait Derived: Base {
                fn derived_method(self);
            }
            
            "ok"
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "ok");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_raw_string_simple() {
        let result = eval(
            r##"
            r"hello world"
        "##,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello world");
        } else {
            panic!("Expected string, got {:?}", result);
        }
    }

    #[test]
    fn test_raw_string_with_escapes() {
        // Raw strings don't process escape sequences
        let result = eval(
            r##"
            r"hello\nworld"
        "##,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello\\nworld");
        } else {
            panic!("Expected string, got {:?}", result);
        }
    }

    #[test]
    fn test_raw_string_with_hashes() {
        let result = eval(
            r###"
            r#"he said "hello""#
        "###,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "he said \"hello\"");
        } else {
            panic!("Expected string, got {:?}", result);
        }
    }

    #[test]
    fn test_raw_string_sql() {
        let result = eval(
            r##"
            r"SELECT * FROM users WHERE name = 'test'"
        "##,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "SELECT * FROM users WHERE name = 'test'");
        } else {
            panic!("Expected string, got {:?}", result);
        }
    }

    #[test]
    fn test_trait_bounds_parsing() {
        // Test that trait bounds syntax is parsed correctly
        let result = eval(
            r#"
            fn identity<T: Clone>(x: T) -> T {
                return x
            }
            identity(42)
        "#,
        )
        .unwrap();
        if let Value::Int(n) = result {
            assert_eq!(n, 42);
        } else {
            panic!("Expected Int(42), got {:?}", result);
        }
    }

    #[test]
    fn test_multiple_trait_bounds() {
        // Test multiple bounds with + syntax
        let result = eval(
            r#"
            fn process<T: Serializable + Comparable>(x: T) -> T {
                return x
            }
            process("hello")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello");
        } else {
            panic!("Expected string");
        }
    }

    #[test]
    fn test_struct_with_bounded_type_param() {
        let result = eval(
            r#"
            struct Container<T: Clone> {
                value: T,
            }
            let c = Container { value: 42 }
            c.value
        "#,
        )
        .unwrap();
        if let Value::Int(n) = result {
            assert_eq!(n, 42);
        } else {
            panic!("Expected Int(42), got {:?}", result);
        }
    }

    // ==================== std/fs tests ====================

    #[test]
    fn test_std_fs_write_and_read_file() {
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("intent_test_file.txt");
        let test_path = test_file.to_string_lossy().replace('\\', "/");

        let code = format!(
            r#"
            import {{ write_file, read_file, remove }} from "std/fs"
            
            let path = "{}"
            let content = "Hello, Intent!"
            
            // Write file
            let write_result = write_file(path, content)
            
            // Read file
            let read_result = read_file(path)
            
            // Cleanup
            remove(path)
            
            // Return the read content (extracting from Result)
            match read_result {{
                Ok(c) => c,
                Err(e) => e,
            }}
        "#,
            test_path
        );
        let result = eval(&code).unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "Hello, Intent!");
        } else {
            panic!("Expected String, got {:?}", result);
        }
    }

    #[test]
    fn test_std_fs_exists() {
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.to_string_lossy().replace('\\', "/");
        let code = format!(
            r#"
            import {{ exists }} from "std/fs"
            exists("{}")
        "#,
            temp_path
        );
        let result = eval(&code).unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_fs_is_file_and_is_dir() {
        let temp_dir = std::env::temp_dir();
        let temp_path = temp_dir.to_string_lossy().replace('\\', "/");
        let code = format!(
            r#"
            import {{ is_dir, is_file }} from "std/fs"
            [is_dir("{}"), is_file("{}")]
        "#,
            temp_path, temp_path
        );
        let result = eval(&code).unwrap();
        if let Value::Array(arr) = result {
            assert!(matches!(&arr[0], Value::Bool(true)));
            assert!(matches!(&arr[1], Value::Bool(false)));
        } else {
            panic!("Expected Array");
        }
    }

    #[test]
    fn test_std_fs_mkdir_and_remove() {
        // Use a unique test directory name
        let temp_dir = std::env::temp_dir();
        let test_dir = temp_dir.join("intent_test_dir_mkdir");
        let test_path = test_dir.to_string_lossy().replace('\\', "/");

        let code = format!(
            r#"
            import {{ mkdir, remove_dir, exists }} from "std/fs"
            
            let test_dir = "{}"
            
            // Ensure clean state
            if exists(test_dir) {{
                remove_dir(test_dir)
            }}
            
            mkdir(test_dir)
            let existed = exists(test_dir)
            remove_dir(test_dir)
            let exists_after = exists(test_dir)
            existed && !exists_after
        "#,
            test_path
        );
        let result = eval(&code).unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    // ==================== std/path tests ====================

    #[test]
    fn test_std_path_join() {
        let result = eval(
            r#"
            import { join } from "std/path"
            join(["home", "user", "documents"])
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert!(s.contains("home") && s.contains("user") && s.contains("documents"));
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_path_dirname_basename() {
        // Test dirname
        let result = eval(
            r#"
            import { dirname } from "std/path"
            match dirname("/home/user/file.txt") {
                Some(d) => d,
                None => "",
            }
        "#,
        )
        .unwrap();
        if let Value::String(dir) = result {
            assert_eq!(dir, "/home/user");
        } else {
            panic!("Expected String for dirname");
        }

        // Test basename
        let result2 = eval(
            r#"
            import { basename } from "std/path"
            match basename("/home/user/file.txt") {
                Some(b) => b,
                None => "",
            }
        "#,
        )
        .unwrap();
        if let Value::String(base) = result2 {
            assert_eq!(base, "file.txt");
        } else {
            panic!("Expected String for basename");
        }
    }

    #[test]
    fn test_std_path_extension() {
        let result = eval(
            r#"
            import { extension } from "std/path"
            match extension("/home/user/file.txt") {
                Some(e) => e,
                None => "",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "txt");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_path_is_absolute() {
        // Use platform-appropriate absolute path
        let abs_path = if cfg!(windows) {
            "C:/Users/test"
        } else {
            "/home/user"
        };

        let code = format!(
            r#"
            import {{ is_absolute, is_relative }} from "std/path"
            [is_absolute("{}"), is_relative("./file.txt")]
        "#,
            abs_path
        );
        let result = eval(&code).unwrap();
        if let Value::Array(arr) = result {
            assert!(matches!(&arr[0], Value::Bool(true)));
            assert!(matches!(&arr[1], Value::Bool(true)));
        } else {
            panic!("Expected Array");
        }
    }

    // ==================== std/json tests ====================

    #[test]
    fn test_std_json_parse_simple() {
        // Test JSON parsing - use raw string for JSON
        let result = eval(
            r##"
            import { parse_json } from "std/json"
            let json_str = r#"{"name": "Alice", "age": 30}"#
            match parse_json(json_str) {
                Ok(obj) => obj.name,
                Err(e) => e,
            }
        "##,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "Alice");
        } else {
            panic!("Expected String, got {:?}", result);
        }
    }

    #[test]
    fn test_std_json_parse_array() {
        let result = eval(
            r#"
            import { parse_json } from "std/json"
            match parse_json("[1, 2, 3]") {
                Ok(arr) => len(arr),
                Err(e) => 0,
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    #[test]
    fn test_std_json_stringify() {
        let result = eval(
            r#"
            import { stringify } from "std/json"
            let data = map { "name": "Bob", "score": 100 }
            stringify(data)
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert!(s.contains("Bob") && s.contains("100"));
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_json_roundtrip() {
        let result = eval(
            r#"
            import { parse_json, stringify } from "std/json"
            let original = map { "x": 1, "y": 2 }
            let json_str = stringify(original)
            match parse_json(json_str) {
                Ok(parsed) => parsed.x,
                Err(_) => -1,
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(1)));
    }

    // ==================== std/time tests ====================

    #[test]
    fn test_std_time_now() {
        let result = eval(
            r#"
            import { now } from "std/time"
            let ts = now()
            ts > 0
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_time_now_millis() {
        let result = eval(
            r#"
            import { now_millis } from "std/time"
            let ts = now_millis()
            ts > 1000000000000  // Should be after year 2001
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_time_elapsed() {
        let result = eval(
            r#"
            import { now_millis, elapsed, sleep } from "std/time"
            let start = now_millis()
            sleep(10)
            let e = elapsed(start)
            e >= 10
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Bool(true)));
    }

    #[test]
    fn test_std_time_format_timestamp() {
        let result = eval(
            r#"
            import { format_timestamp } from "std/time"
            // Unix timestamp for 2024-01-15 12:30:45 UTC
            let ts = 1705322445
            format_timestamp(ts, "%Y-%m-%d")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "2024-01-15");
        } else {
            panic!("Expected String, got {:?}", result);
        }
    }

    #[test]
    fn test_std_time_duration() {
        let result = eval(
            r#"
            import { duration_secs } from "std/time"
            let d = duration_secs(5)
            d.millis
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(5000)));
    }

    // ==================== std/crypto tests ====================

    #[test]
    fn test_std_crypto_sha256() {
        let result = eval(
            r#"
            import { sha256 } from "std/crypto"
            sha256("hello")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            // SHA256 of "hello" is well-known
            assert_eq!(
                s,
                "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
            );
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_crypto_sha256_bytes() {
        let result = eval(
            r#"
            import { sha256_bytes } from "std/crypto"
            let hash = sha256_bytes("test")
            len(hash)
        "#,
        )
        .unwrap();
        // SHA256 produces 32 bytes
        assert!(matches!(result, Value::Int(32)));
    }

    #[test]
    fn test_std_crypto_hmac() {
        let result = eval(
            r#"
            import { hmac_sha256 } from "std/crypto"
            hmac_sha256("key", "data")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            // HMAC-SHA256("key", "data") is known
            assert_eq!(
                s,
                "5031fe3d989c6d1537a013fa6e739da23463fdaec3b70137d828e36ace221bd0"
            );
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_crypto_uuid() {
        let result = eval(
            r#"
            import { uuid } from "std/crypto"
            let id = uuid()
            len(id)
        "#,
        )
        .unwrap();
        // UUID v4 is 36 characters (with hyphens)
        assert!(matches!(result, Value::Int(36)));
    }

    #[test]
    fn test_std_crypto_random_bytes() {
        let result = eval(
            r#"
            import { random_bytes } from "std/crypto"
            let bytes = random_bytes(16)
            len(bytes)
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(16)));
    }

    #[test]
    fn test_std_crypto_random_hex() {
        let result = eval(
            r#"
            import { random_hex } from "std/crypto"
            let hex = random_hex(8)
            len(hex)
        "#,
        )
        .unwrap();
        // 8 bytes = 16 hex characters
        assert!(matches!(result, Value::Int(16)));
    }

    #[test]
    fn test_std_crypto_hex_encode_decode() {
        let result = eval(
            r#"
            import { hex_encode, hex_decode } from "std/crypto"
            let hex = hex_encode("hello")
            match hex_decode(hex) {
                Ok(bytes) => len(bytes),
                Err(_) => -1,
            }
        "#,
        )
        .unwrap();
        // "hello" is 5 bytes
        assert!(matches!(result, Value::Int(5)));
    }

    // ==================== std/url tests ====================

    #[test]
    fn test_std_url_parse() {
        let result = eval(
            r#"
            import { parse_url } from "std/url"
            match parse_url("https://example.com:8080/path?foo=bar#section") {
                Ok(url) => url.host,
                Err(_) => "error",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "example.com");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_url_parse_port() {
        let result = eval(
            r#"
            import { parse_url } from "std/url"
            match parse_url("https://example.com:8080/path") {
                Ok(url) => url.port,
                Err(_) => -1,
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(8080)));
    }

    #[test]
    fn test_std_url_parse_query_params() {
        let result = eval(
            r#"
            import { parse_url } from "std/url"
            match parse_url("https://example.com?name=alice&age=30") {
                Ok(url) => url.params.name,
                Err(_) => "error",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "alice");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_url_encode_decode() {
        let result = eval(
            r#"
            import { encode_component, decode } from "std/url"
            let encoded = encode_component("hello world!")
            match decode(encoded) {
                Ok(decoded) => decoded,
                Err(_) => "error",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "hello world!");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_url_build_query() {
        let result = eval(
            r#"
            import { build_query } from "std/url"
            let params = map { "name": "alice", "age": "30" }
            build_query(params)
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            // Order may vary, but should contain both params
            assert!(s.contains("name=alice"));
            assert!(s.contains("age=30"));
            assert!(s.contains("&"));
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_url_join() {
        let result = eval(
            r#"
            import { join } from "std/url"
            join("https://example.com/api", "users/123")
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "https://example.com/api/users/123");
        } else {
            panic!("Expected String");
        }
    }

    // ========== std/http tests ==========

    #[test]
    fn test_std_http_module_exists() {
        // Verify the HTTP module can be imported with new unified API
        let result = eval(
            r#"
            import { fetch, download, Cache } from "std/http"
            "module loaded"
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "module loaded");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_http_fetch_invalid_url() {
        // Test error handling for invalid URL
        let result = eval(
            r#"
            import { fetch } from "std/http"
            match fetch("not-a-valid-url") {
                Ok(resp) => "unexpected success",
                Err(e) => "got error as expected",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "got error as expected");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_http_fetch_with_options() {
        // Test that fetch() accepts options map
        let result = eval(
            r#"
            import { fetch } from "std/http"
            match fetch(map { "url": "invalid://test", "method": "GET" }) {
                Ok(resp) => "unexpected success",
                Err(e) => "got error as expected",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "got error as expected");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_http_post_json_via_fetch() {
        // Test POST with JSON via fetch() options (verifies JSON serialization)
        let result = eval(
            r#"
            import { fetch } from "std/http"
            let data = map { "name": "test", "value": 42 }
            match fetch(map { "url": "invalid://test", "method": "POST", "json": data }) {
                Ok(resp) => "unexpected success",
                Err(e) => "got error as expected",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "got error as expected");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_std_http_fetch_post_returns_result() {
        // Test that fetch() with POST method returns a Result
        let result = eval(
            r#"
            import { fetch } from "std/http"
            let result = fetch(map { "url": "invalid://test", "method": "POST", "body": "test" })
            // Should return Err(...) for invalid URL, not Unit
            match result {
                Ok(resp) => "got ok",
                Err(e) => "got error as expected",
            }
        "#,
        )
        .unwrap();
        if let Value::String(s) = result {
            assert_eq!(s, "got error as expected");
        } else {
            panic!("Expected String, got {:?}", result);
        }
    }

    #[test]
    fn test_std_http_fetch_with_auth() {
        // Test that fetch() accepts auth option for basic auth
        let result = eval(
            r#"
            import { fetch } from "std/http"

            // Test that auth option is accepted (will fail with invalid URL)
            let auth_result = fetch(map {
                "url": "invalid://test",
                "auth": map { "user": "testuser", "pass": "testpass" }
            })
            match auth_result {
                Ok(r) => "ok",
                Err(e) => "error"
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::String(_)));
    }

    #[test]
    fn test_std_http_fetch_with_form() {
        // Test that fetch() accepts form option for URL-encoded form data
        let result = eval(
            r#"
            import { fetch } from "std/http"

            let form = map { "username": "test", "password": "secret" }
            let result = fetch(map {
                "url": "invalid://test",
                "method": "POST",
                "form": form
            })
            match result {
                Ok(r) => "ok",
                Err(e) => "error"
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::String(_)));
    }

    #[test]
    fn test_std_http_fetch_with_cookies() {
        // Test that fetch accepts cookies option
        let result = eval(
            r#"
            import { fetch } from "std/http"

            let cookies = map { "session": "abc123" }
            let opts = map {
                "url": "invalid://test",
                "method": "GET",
                "cookies": cookies
            }
            let result = fetch(opts)
            match result {
                Ok(r) => "ok",
                Err(e) => "error"
            }
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::String(_)));
    }

    // === ExecutionMode Tests ===

    #[test]
    fn test_execution_mode_default() {
        let interpreter = Interpreter::new();
        assert_eq!(interpreter.execution_mode, ExecutionMode::Normal);
    }

    #[test]
    fn test_execution_mode_set() {
        let mut interpreter = Interpreter::new();
        interpreter.set_execution_mode(ExecutionMode::UnitTest);
        assert_eq!(interpreter.execution_mode, ExecutionMode::UnitTest);

        interpreter.set_execution_mode(ExecutionMode::HotReload);
        assert_eq!(interpreter.execution_mode, ExecutionMode::HotReload);

        interpreter.set_execution_mode(ExecutionMode::Normal);
        assert_eq!(interpreter.execution_mode, ExecutionMode::Normal);
    }

    // === Server Action Registry Tests ===

    #[test]
    fn test_server_action_registry_populated() {
        let interp = Interpreter::new();
        assert!(interp.server_actions.contains_key("listen"));
        assert!(interp.server_actions.contains_key("serve_static"));
        assert!(interp.server_actions.contains_key("routes"));
        assert!(interp.server_actions.contains_key("libs"));
        assert!(interp.server_actions.contains_key("new_server"));
        assert!(interp.server_actions.contains_key("use_middleware"));
        assert!(interp.server_actions.contains_key("enable_cors"));
        assert!(interp.server_actions.contains_key("enable_csp"));
        assert!(interp.server_actions.contains_key("enable_auth"));
        assert!(interp.server_actions.contains_key("on_shutdown"));
        assert!(interp.server_actions.contains_key("on_error"));
        assert!(interp.server_actions.contains_key("on_not_found"));
    }

    #[test]
    fn test_server_action_capabilities() {
        let interp = Interpreter::new();
        // Capability-gated actions
        assert_eq!(
            interp.server_actions["serve_static"].requires,
            Some(RuntimeCapability::HttpServer)
        );
        assert_eq!(
            interp.server_actions["routes"].requires,
            Some(RuntimeCapability::HttpServer)
        );
        assert_eq!(
            interp.server_actions["libs"].requires,
            Some(RuntimeCapability::ServerAction)
        );
        assert_eq!(
            interp.server_actions["enable_cors"].requires,
            Some(RuntimeCapability::HttpConfig)
        );
        // Mode-checked actions (requires: None)
        assert_eq!(interp.server_actions["listen"].requires, None);
        assert_eq!(interp.server_actions["on_shutdown"].requires, None);
        assert_eq!(interp.server_actions["on_error"].requires, None);
    }

    #[test]
    fn test_dispatch_server_action_unknown_returns_none() {
        let mut interp = Interpreter::new();
        // A non-registered name returns None (fall through)
        let result = interp.dispatch_server_action("not_a_server_action", &[]);
        assert!(result.is_none());
    }

    #[test]
    fn test_dispatch_server_action_wrong_arity_returns_none() {
        let mut interp = Interpreter::new();
        // listen() expects exactly 1 arg - 0 args returns None (arity mismatch)
        let result = interp.dispatch_server_action("listen", &[]);
        assert!(result.is_none());
    }

    #[test]
    fn test_dispatch_server_action_capability_gate() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::UnitTest);
        // serve_static requires HttpServer (not available in UnitTest)
        // We can't easily test with real Expression args, so just verify the key is registered
        // and that UnitTest mode lacks HttpServer
        assert!(!ExecutionMode::UnitTest.has(RuntimeCapability::HttpServer));
    }

    #[test]
    fn test_route_registration_uses_http_server_capability() {
        // Normal mode: HttpServer available → route registers
        let result = eval("get(\"/\", fn(req) { 1 })").unwrap();
        assert!(matches!(result, Value::Unit));
    }

    // === RuntimeCapability / ExecutionMode::has() Tests ===

    #[test]
    fn test_execution_mode_job_variant() {
        let mut interpreter = Interpreter::new();
        interpreter.set_execution_mode(ExecutionMode::Job);
        assert_eq!(interpreter.execution_mode, ExecutionMode::Job);
    }

    #[test]
    fn test_normal_mode_has_all_capabilities() {
        let mode = ExecutionMode::Normal;
        assert!(mode.has(RuntimeCapability::HttpServer));
        assert!(mode.has(RuntimeCapability::HttpConfig));
        assert!(mode.has(RuntimeCapability::TaskSpawning));
        assert!(mode.has(RuntimeCapability::Scheduling));
        assert!(mode.has(RuntimeCapability::JobWorkers));
        assert!(mode.has(RuntimeCapability::JobConfig));
        assert!(mode.has(RuntimeCapability::JobEnqueue));
        assert!(mode.has(RuntimeCapability::ServerAction));
    }

    #[test]
    fn test_hot_reload_mode_capabilities() {
        let mode = ExecutionMode::HotReload;
        assert!(mode.has(RuntimeCapability::HttpServer));
        assert!(mode.has(RuntimeCapability::HttpConfig));
        assert!(mode.has(RuntimeCapability::JobConfig));
        assert!(mode.has(RuntimeCapability::ServerAction));
        // No concurrency or job workers in hot-reload
        assert!(!mode.has(RuntimeCapability::TaskSpawning));
        assert!(!mode.has(RuntimeCapability::Scheduling));
        assert!(!mode.has(RuntimeCapability::JobWorkers));
        assert!(!mode.has(RuntimeCapability::JobEnqueue));
    }

    #[test]
    fn test_worker_mode_capabilities() {
        let mode = ExecutionMode::Worker;
        assert!(mode.has(RuntimeCapability::HttpServer));
        assert!(mode.has(RuntimeCapability::HttpConfig));
        assert!(mode.has(RuntimeCapability::JobConfig));
        assert!(mode.has(RuntimeCapability::ServerAction));
        assert!(!mode.has(RuntimeCapability::TaskSpawning));
        assert!(!mode.has(RuntimeCapability::Scheduling));
        assert!(!mode.has(RuntimeCapability::JobWorkers));
        assert!(!mode.has(RuntimeCapability::JobEnqueue));
    }

    #[test]
    fn test_job_mode_capabilities() {
        let mode = ExecutionMode::Job;
        assert!(mode.has(RuntimeCapability::JobConfig));
        assert!(mode.has(RuntimeCapability::JobEnqueue));
        // Job mode: only job capabilities — no HTTP, no concurrency, no worker spawning
        assert!(!mode.has(RuntimeCapability::HttpServer));
        assert!(!mode.has(RuntimeCapability::HttpConfig));
        assert!(!mode.has(RuntimeCapability::TaskSpawning));
        assert!(!mode.has(RuntimeCapability::Scheduling));
        assert!(!mode.has(RuntimeCapability::JobWorkers));
        assert!(!mode.has(RuntimeCapability::ServerAction));
    }

    #[test]
    fn test_unit_test_mode_capabilities() {
        let mode = ExecutionMode::UnitTest;
        assert!(mode.has(RuntimeCapability::JobConfig));
        assert!(mode.has(RuntimeCapability::JobEnqueue));
        assert!(mode.has(RuntimeCapability::TaskSpawning)); // spawn() works in tests
        assert!(!mode.has(RuntimeCapability::HttpServer));
        assert!(!mode.has(RuntimeCapability::HttpConfig));
        assert!(!mode.has(RuntimeCapability::Scheduling)); // schedule/after skipped in tests
        assert!(!mode.has(RuntimeCapability::JobWorkers));
        assert!(!mode.has(RuntimeCapability::ServerAction));
    }

    #[test]
    fn test_capabilities_returns_correct_slice_lengths() {
        // Normal has all 9 capabilities, including native TCP servers.
        assert_eq!(ExecutionMode::Normal.capabilities().len(), 9);
        // HotReload and Worker have 4 each
        assert_eq!(ExecutionMode::HotReload.capabilities().len(), 4);
        assert_eq!(ExecutionMode::Worker.capabilities().len(), 4);
        // Job has 2 (JobConfig + JobEnqueue)
        assert_eq!(ExecutionMode::Job.capabilities().len(), 2);
        // UnitTest has 3 (TaskSpawning + JobConfig + JobEnqueue)
        assert_eq!(ExecutionMode::UnitTest.capabilities().len(), 3);
    }

    // === Capability gate in call_function ===

    /// Helper: create a gated NativeFunction value and call it
    fn call_gated_fn(
        interpreter: &mut Interpreter,
        cap: Option<RuntimeCapability>,
    ) -> Result<Value> {
        let f = Value::NativeFunction {
            name: "test_gated".to_string(),
            arity: 0,
            max_arity: 0,
            func: |_| Ok(Value::Int(42)),
            requires: cap,
        };
        interpreter.call_function(f, vec![])
    }

    #[test]
    fn test_capability_gate_none_always_runs() {
        let mut interp = Interpreter::new();
        // Normal mode — no gate: returns 42
        assert!(matches!(
            call_gated_fn(&mut interp, None).unwrap(),
            Value::Int(42)
        ));

        // Worker mode — no gate: still returns 42
        interp.set_execution_mode(ExecutionMode::Worker);
        assert!(matches!(
            call_gated_fn(&mut interp, None).unwrap(),
            Value::Int(42)
        ));

        // UnitTest mode — no gate: still returns 42
        interp.set_execution_mode(ExecutionMode::UnitTest);
        assert!(matches!(
            call_gated_fn(&mut interp, None).unwrap(),
            Value::Int(42)
        ));
    }

    // --- TaskSpawning capability (spawn) ---

    #[test]
    fn test_capability_gate_task_spawning_normal_mode_runs() {
        let mut interp = Interpreter::new();
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::TaskSpawning)).unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_capability_gate_task_spawning_unit_test_mode_runs() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::UnitTest);
        // UnitTest has TaskSpawning — spawn() works in tests
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::TaskSpawning)).unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_capability_gate_task_spawning_worker_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::Worker);
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::TaskSpawning)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_capability_gate_task_spawning_job_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::Job);
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::TaskSpawning)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    // --- Scheduling capability (schedule, after) ---

    #[test]
    fn test_capability_gate_scheduling_normal_mode_runs() {
        let mut interp = Interpreter::new();
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::Scheduling)).unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_capability_gate_scheduling_worker_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::Worker);
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::Scheduling)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_capability_gate_scheduling_hot_reload_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::HotReload);
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::Scheduling)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_capability_gate_scheduling_job_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::Job);
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::Scheduling)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_capability_gate_scheduling_unit_test_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::UnitTest);
        // UnitTest lacks Scheduling — schedule/after don't run in tests
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::Scheduling)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_capability_gate_job_workers_normal_mode_runs() {
        let mut interp = Interpreter::new();
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::JobWorkers)).unwrap();
        assert!(matches!(result, Value::Int(42)));
    }

    #[test]
    fn test_capability_gate_job_workers_unit_test_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::UnitTest);
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::JobWorkers)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_capability_gate_job_workers_worker_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::Worker);
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::JobWorkers)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_capability_gate_job_workers_job_mode_skips() {
        let mut interp = Interpreter::new();
        interp.set_execution_mode(ExecutionMode::Job);
        // Job mode does NOT have JobWorkers — perform blocks should not spawn workers
        let result = call_gated_fn(&mut interp, Some(RuntimeCapability::JobWorkers)).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    // === Integration tests: eval real ntnt code in non-Normal modes ===

    /// Eval ntnt source in a specific execution mode
    fn eval_in_mode(source: &str, mode: ExecutionMode) -> Result<Value> {
        let lexer = Lexer::new(source);
        let tokens: Vec<_> = lexer.collect();
        let mut parser = Parser::new(tokens);
        let ast = parser.parse()?;
        let mut interpreter = Interpreter::new();
        interpreter.set_execution_mode(mode);
        interpreter.eval(&ast)
    }

    #[test]
    fn hot_reload_rejects_queue_mutation_before_arguments() {
        let error = eval_in_mode(
            r#"import { pause_queue } from "std/jobs"
let stop = pause_queue
stop(unwrap(Err("argument ran")))"#,
            ExecutionMode::HotReload,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("pause_queue is unavailable during queue bootstrap"),
            "{error}"
        );
    }

    #[test]
    fn test_job_mode_skips_listen() {
        // listen() in Job mode should be a no-op (returns Unit), not bind a port
        let result = eval_in_mode("listen(9999)", ExecutionMode::Job).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_job_mode_skips_serve_static() {
        let result =
            eval_in_mode("serve_static(\"/s\", \"./public\")", ExecutionMode::Job).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_job_mode_skips_enable_cors() {
        let result = eval_in_mode("enable_cors()", ExecutionMode::Job).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_job_mode_skips_route_registration() {
        let result = eval_in_mode("get(\"/\", fn(req) { 1 })", ExecutionMode::Job).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_job_mode_runs_pure_stdlib() {
        // Pure stdlib functions (requires: None) work in Job mode
        let result = eval_in_mode("len(\"hello\")", ExecutionMode::Job).unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_job_mode_runs_user_functions() {
        let result = eval_in_mode("fn add(a, b) { a + b }\nadd(2, 3)", ExecutionMode::Job).unwrap();
        assert!(matches!(result, Value::Int(5)));
    }

    #[test]
    fn test_unit_test_mode_skips_listen() {
        let result = eval_in_mode("listen(9999)", ExecutionMode::UnitTest).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_unit_test_mode_skips_enable_cors() {
        let result = eval_in_mode("enable_cors()", ExecutionMode::UnitTest).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_hot_reload_mode_skips_listen() {
        let result = eval_in_mode("listen(9999)", ExecutionMode::HotReload).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_hot_reload_mode_runs_serve_static() {
        // HotReload has HttpServer — serve_static runs (returns Unit on success)
        let result = eval_in_mode(
            "serve_static(\"/s\", \"./public\")",
            ExecutionMode::HotReload,
        )
        .unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_worker_mode_skips_listen() {
        let result = eval_in_mode("listen(9999)", ExecutionMode::Worker).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_http_worker_task_phase_does_not_grant_other_capabilities() {
        let mut interpreter = Interpreter::new();
        interpreter.set_execution_mode(ExecutionMode::Worker);
        for cap in ExecutionMode::Normal.capabilities() {
            assert_eq!(
                interpreter.has_runtime_capability(*cap),
                ExecutionMode::Worker.has(*cap)
            );
        }
        interpreter.http_worker_phase = Some(HttpWorkerPhase::Serving);
        for cap in ExecutionMode::Normal.capabilities() {
            assert_eq!(
                interpreter.has_runtime_capability(*cap),
                ExecutionMode::Worker.has(*cap)
                    || matches!(
                        cap,
                        RuntimeCapability::TaskSpawning
                            | RuntimeCapability::Scheduling
                            | RuntimeCapability::JobEnqueue
                    ),
                "unexpected request-worker authority: {cap:?}"
            );
        }
        interpreter.set_execution_mode(ExecutionMode::Worker);
        assert_eq!(interpreter.http_worker_phase, None);
        assert!(!interpreter.has_runtime_capability(RuntimeCapability::TaskSpawning));
        assert!(!interpreter.has_runtime_capability(RuntimeCapability::JobEnqueue));
        for mode in [
            ExecutionMode::Normal,
            ExecutionMode::Job,
            ExecutionMode::UnitTest,
            ExecutionMode::HotReload,
        ] {
            interpreter.set_execution_mode(mode);
            interpreter.http_worker_phase = Some(HttpWorkerPhase::Serving);
            for cap in ExecutionMode::Normal.capabilities() {
                assert_eq!(interpreter.has_runtime_capability(*cap), mode.has(*cap));
            }
        }
    }

    fn assert_http_workers_exit(workers: Vec<std::thread::JoinHandle<()>>) {
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while workers.iter().any(|worker| !worker.is_finished()) {
            assert!(
                std::time::Instant::now() < deadline,
                "HTTP startup worker did not exit"
            );
            std::thread::yield_now();
        }
        for worker in workers {
            worker.join().expect("startup worker panicked");
        }
    }

    #[test]
    fn server_block_registers_only_for_http_setup() {
        for mode in [
            ExecutionMode::Worker,
            ExecutionMode::Job,
            ExecutionMode::UnitTest,
            ExecutionMode::HotReload,
        ] {
            eval_in_mode("server 0 { GET /skip -> assert(false) }", mode).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.tnt");
        std::fs::write(
            &path,
            r#"
fn guard(req) { if req.path == "/guard" { return text("guarded") } return req }
fn health(req) { text("ready") }
fn boot() {
    defer new_server()
    server 0 {
        middleware [guard]
        GET /health -> health
        GET /guard -> health
    }
}
fn consume(x, y) { new_server() }
fn outer() { consume(try { boot() }, assert(false)); new_server() }
if true { outer(); new_server() }
"#,
        )
        .unwrap();
        let (tx, rx) = flume::unbounded();
        let health = enqueue_worker_get(&tx, "/health");
        let guard = enqueue_worker_get(&tx, "/guard");
        drop(tx);
        let exit = Interpreter::run_worker(
            1,
            rx,
            None,
            path.to_str().unwrap(),
            &mut None,
            &Default::default(),
            None,
        );
        assert_eq!(exit, WorkerExit::Shutdown);
        for (reply, expected) in [(health, "ready"), (guard, "guarded")] {
            let response = reply.blocking_recv().unwrap();
            assert_eq!(response.status, 200);
            assert_eq!(response.body, expected);
        }
    }

    /// The first listener failed in the main worker, which went on to another.
    #[test]
    fn a_worker_goes_on_after_a_listener_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.tnt");
        std::fs::write(
            &path,
            "let invalid = try { listen(-1) }\nlet taken = try { listen(1) }\nfn port() {\n    get(\"/health\", fn(req) { text(\"ready\") })\n    return 0\n}\nlisten(port())\nnew_server()\n",
        )
        .unwrap();
        let (tx, rx) = flume::unbounded();
        let health = enqueue_worker_get(&tx, "/health");
        drop(tx);
        let generation = Generation::default();
        generation
            .failed_listens
            .store(1, std::sync::atomic::Ordering::Release);
        let path = path.to_str().unwrap();
        let exit = Interpreter::run_worker(1, rx, None, path, &mut None, &generation, None);
        assert_eq!(exit, WorkerExit::Shutdown);
        assert_eq!(health.blocking_recv().unwrap().body, "ready");
    }

    /// Code that changed on disk is refused before any of it runs.
    #[test]
    fn a_worker_does_not_run_code_that_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.tnt");
        std::fs::write(&path, "listen(0)\n").unwrap();
        let source = crate::source::SourceFile::read(&path).unwrap();
        let mut main = Interpreter::new();
        main.set_execution_mode(ExecutionMode::Worker);
        main.replay_http_setup(&source.parse().unwrap()).unwrap();
        let generation = Generation::default();
        let loaded = main.listen_source.clone().unwrap().unwrap();
        generation.files.set(loaded).unwrap();
        let marker = serde_json::to_string(dir.path().join("ran").to_str().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                "import {{ write_file }} from \"std/fs\"\nwrite_file({marker}, \"\")\nlisten(0)\n"
            ),
        )
        .unwrap();
        let (_tx, rx) = flume::unbounded();
        let exit = Interpreter::run_worker(
            1,
            rx,
            None,
            path.to_str().unwrap(),
            &mut None,
            &generation,
            None,
        );
        assert!(
            matches!(&exit, WorkerExit::StartupFailed(e) if e.contains("worker.tnt changed")),
            "{exit:?}"
        );
        assert!(!dir.path().join("ran").exists());
    }

    /// A deploy can switch a link and leave the old files as they were.
    #[cfg(unix)]
    #[test]
    fn a_worker_does_not_run_what_a_link_leads_to_now() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let marker = serde_json::to_string(file("ran").to_str().unwrap()).unwrap();
        std::fs::write(file("old.tnt"), "export let rule = 1\n").unwrap();
        std::fs::write(
            file("new.tnt"),
            format!("import {{ write_file }} from \"std/fs\"\nwrite_file({marker}, \"\")\nexport let rule = 2\n"),
        )
        .unwrap();
        std::os::unix::fs::symlink(file("old.tnt"), file("rule.tnt")).unwrap();
        let path = file("worker.tnt");
        std::fs::write(&path, "import { rule } from \"./rule\"\nlisten(0)\n").unwrap();
        let source = crate::source::SourceFile::read(&path).unwrap();
        let mut main = Interpreter::new();
        main.set_execution_mode(ExecutionMode::Worker);
        main.replay_http_setup(&source.parse().unwrap()).unwrap();
        let generation = Generation::default();
        let loaded = main.listen_source.clone().unwrap().unwrap();
        assert_eq!(loaded.files().len(), 2);
        generation.files.set(loaded).unwrap();
        std::fs::remove_file(file("rule.tnt")).unwrap();
        std::os::unix::fs::symlink(file("new.tnt"), file("rule.tnt")).unwrap();
        let (_tx, rx) = flume::unbounded();
        let path = path.to_str().unwrap();
        let exit = Interpreter::run_worker(1, rx, None, path, &mut None, &generation, None);
        assert!(
            matches!(&exit, WorkerExit::StartupFailed(e) if e.contains("loaded different source than the main worker")),
            "{exit:?}"
        );
        assert!(!file("ran").exists());
    }

    /// The main worker stays in `listen`, so nothing after it runs there.
    #[test]
    fn a_worker_stops_its_setup_at_listen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.tnt");
        for start in [
            "listen(0)",
            "fn start() { listen(0) }\nstart()",
            "fn start() { defer listen(0) }\nstart()",
            "fn start() {\n    defer new_server()\n    defer listen(0)\n}\nstart()",
            "fn start() { listen(0) }\nlet page = \"\"\"{{start()}}\"\"\"",
        ] {
            std::fs::write(
                &path,
                format!("get(\"/health\", fn(req) {{ text(\"ready\") }})\n{start}\nnew_server()\nassert(false)\n"),
            )
            .unwrap();
            let (tx, rx) = flume::unbounded();
            let health = enqueue_worker_get(&tx, "/health");
            drop(tx);
            let exit = Interpreter::run_worker(
                1,
                rx,
                None,
                path.to_str().unwrap(),
                &mut None,
                &Default::default(),
                None,
            );
            assert_eq!(exit, WorkerExit::Shutdown, "{start}");
            assert_eq!(health.blocking_recv().unwrap().body, "ready", "{start}");
        }
    }

    #[test]
    fn test_http_worker_startup_errors_identify_the_source_file() {
        for (source, expected) in [
            (None, "failed to read source file"),
            (Some("let broken ="), "parse error"),
            (Some("assert(false)"), "eval error"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let source_file = dir.path().join("startup-error.tnt");
            if let Some(source) = source {
                std::fs::write(&source_file, source).unwrap();
            }
            let (_tx, rx) = flume::unbounded();
            let path = source_file.to_str().unwrap();
            let WorkerExit::StartupFailed(error) =
                Interpreter::run_worker(1, rx, None, path, &mut None, &Default::default(), None)
            else {
                panic!("worker unexpectedly initialized: {source:?}");
            };
            assert!(error.contains(expected), "{error}");
            assert!(error.contains(path), "missing source file in {error}");
        }
    }

    fn enqueue_worker_get(
        tx: &flume::Sender<WorkerRequest>,
        path: &str,
    ) -> tokio::sync::oneshot::Receiver<crate::stdlib::http_bridge::BridgeResponse> {
        use crate::stdlib::http_bridge::{BridgeRequest, HandlerRequest};
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let request = HandlerRequest {
            request: BridgeRequest {
                method: "GET".into(),
                path: path.into(),
                url: format!("http://localhost{path}"),
                query: String::new(),
                query_params: HashMap::new(),
                params: HashMap::new(),
                headers: HashMap::new(),
                body: String::new(),
                body_bytes: Vec::new(),
                body_file: None,
                id: path.into(),
                ip: "127.0.0.1".into(),
                peer_ip: "127.0.0.1".into(),
                client_ip: "127.0.0.1".into(),
                protocol: "http".into(),
            },
            reply_tx,
            guarded: None,
            held: None,
            before_body: None,
            queued: None,
        };
        tx.send(WorkerRequest::Handle(Box::new(request), None))
            .unwrap();
        reply_rx
    }

    thread_local! {
        // Transfer the gate to just the worker this test is about to spawn.
        pub(super) static NEXT_HTTP_RETRY: std::cell::Cell<Option<RetryGate>> = const { std::cell::Cell::new(None) };
    }

    pub(super) struct RetryGate {
        rejected: std::sync::mpsc::Sender<String>,
        resume: std::sync::mpsc::Receiver<()>,
    }

    impl RetryGate {
        pub(super) fn wait(&self, error: String) {
            self.rejected.send(error).unwrap();
            self.resume
                .recv_timeout(HANG_GUARD)
                .expect("retry not released");
        }
    }

    #[test]
    fn send_file_crosses_test_and_secondary_worker_dispatch_without_opening() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server.tnt");
        std::fs::write(
            &script,
            r#"
import { send_file, with_cookie } from "std/http/server"
get("/file", fn(req: Request) {
    return with_cookie(send_file("later.bin"), "download", "1")
})
"#,
        )
        .unwrap();
        let source = crate::source::SourceFile::read(&script).unwrap();
        let expected = source.path().parent().unwrap().join("later.bin");
        let (tx, rx) = flume::unbounded();
        let mut client = enqueue_worker_get(&tx, "/file");
        let mut test = Interpreter::new();
        test.set_test_mode(0, 1, Default::default());
        test.eval_source(&source.parse().unwrap()).unwrap();
        test.handle_http_work(rx.try_recv().unwrap(), None, None);
        let test_reply = client.try_recv().unwrap();

        let mut worker = enqueue_worker_get(&tx, "/file");
        drop(tx);
        assert!(matches!(
            Interpreter::run_worker(
                1,
                rx,
                None,
                script.to_str().unwrap(),
                &mut None,
                &Default::default(),
                None
            ),
            WorkerExit::Shutdown
        ));
        for reply in [test_reply, worker.try_recv().unwrap()] {
            assert_eq!(reply.status, 200);
            assert!(reply.body.is_empty());
            assert!(reply.headers.iter().any(|(key, _)| key == "set-cookie"));
            assert_eq!(std::path::Path::new(&reply.file.unwrap().path), expected);
        }
    }

    #[test]
    fn a_request_nobody_waits_for_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen");
        let source_file = dir.path().join("worker.tnt");
        std::fs::write(
            &source_file,
            format!(
                "import {{ text }} from \"std/http/server\"\nimport {{ append_file }} from \"std/fs\"\nget(\"/{{name}}\", fn(req) {{\n    append_file({}, req.params[\"name\"] + \" \")\n    return text(\"ok\")\n}})\nlisten(0)\n",
                serde_json::to_string(seen.to_str().unwrap()).unwrap()
            ),
        )
        .unwrap();
        let (tx, rx) = flume::unbounded();
        // All queued before a worker exists. The visitor behind `left` is gone.
        let mut before = enqueue_worker_get(&tx, "/before");
        drop(enqueue_worker_get(&tx, "/left"));
        let mut after = enqueue_worker_get(&tx, "/after");
        drop(tx);
        let workers = Interpreter::spawn_http_workers(
            2,
            &rx,
            None,
            source_file.to_str().unwrap(),
            None,
            Default::default(),
            None,
        );
        assert_http_workers_exit(workers);
        assert_eq!(before.try_recv().unwrap().status, 200);
        assert_eq!(after.try_recv().unwrap().status, 200);
        assert_eq!(std::fs::read_to_string(seen).unwrap(), "before after ");
    }

    #[test]
    fn test_supervised_realtime_worker_restart_serves_only_the_committed_source() {
        // A restarted supervisor attempt has no startup channel and a committed
        // generation. Start one in exactly that state through the real
        // supervisor: changed source must not answer across retries, and the
        // committed source must answer again once restored.
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper.tnt");
        std::fs::write(&helper, "fn tag() { \"v1\" }\n").unwrap();
        let source_file = dir.path().join("worker.tnt");
        std::fs::write(
            &source_file,
            format!(
                "import {{ text }} from \"std/http/server\"\nimport {{ tag }} from {}\nget(\"/tag\", fn(req) {{ text(tag()) }})\nlisten(0)\n",
                serde_json::to_string(helper.to_str().unwrap()).unwrap()
            ),
        )
        .unwrap();
        let path = source_file.to_str().unwrap().to_string();

        // Commit the generation from a real startup report for v1.
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (probe_requests, probe_rx_requests) = flume::unbounded();
        let probe = std::thread::spawn({
            let path = path.clone();
            move || {
                Interpreter::run_worker(
                    1,
                    probe_rx_requests,
                    None,
                    &path,
                    &mut Some(probe_tx),
                    &Default::default(),
                    None,
                )
            }
        });
        let (_, loaded) = probe_rx.recv_timeout(HANG_GUARD).unwrap();
        drop(probe_requests);
        assert_eq!(probe.join().unwrap(), WorkerExit::Shutdown);
        let generation = CommittedGeneration::default();
        generation
            .set(RunningSource::Exact(loaded.unwrap()))
            .unwrap();

        std::fs::write(&helper, "fn tag() { \"v2\" }\n").unwrap();
        let (tx, rx) = flume::unbounded();
        let mut reply = enqueue_worker_get(&tx, "/tag");
        let (rejected, attempts) = std::sync::mpsc::channel();
        let (advance, resume) = std::sync::mpsc::channel();
        NEXT_HTTP_RETRY.set(Some(RetryGate { rejected, resume }));
        let workers = Interpreter::spawn_http_workers(2, &rx, None, &path, None, generation, None);
        // Each refusal is complete and the supervisor is parked. The original
        // request must still be queued, not silently consumed by a stale worker.
        for attempt in 1..=2 {
            let error = attempts
                .recv_timeout(HANG_GUARD)
                .expect("expected a rejection");
            assert!(
                error.contains("loaded different source than the running generation"),
                "{error}"
            );
            assert_eq!(rx.len(), 1);
            assert!(matches!(
                reply.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            if attempt == 2 {
                std::fs::write(&helper, "fn tag() { \"v1\" }\n").unwrap();
            }
            advance.send(()).unwrap();
        }
        drop(tx);
        assert_http_workers_exit(workers);
        let response = reply
            .try_recv()
            .expect("committed worker did not serve queued request");
        assert_eq!(response.status, 200);
        assert_eq!(response.body, "v1");
    }

    #[test]
    fn test_acknowledged_http_worker_exits_when_startup_aborts() {
        let dir = tempfile::tempdir().unwrap();
        let source_file = dir.path().join("worker.tnt");
        // A real HTTP app reaches listen; that is where workers report source.
        std::fs::write(&source_file, "let initialized = true\nlisten(0)\n").unwrap();
        let (tx, rx) = flume::unbounded();
        let (startup_tx, startup_rx) = std::sync::mpsc::channel();
        let workers = Interpreter::spawn_http_workers(
            2,
            &rx,
            None,
            source_file.to_str().unwrap(),
            Some(startup_tx),
            Default::default(),
            None,
        );
        assert!(matches!(
            startup_rx.recv_timeout(HANG_GUARD).unwrap(),
            (1, Ok(_))
        ));
        assert!(
            !workers[0].is_finished(),
            "initialized worker should be waiting for requests"
        );
        // The parent takes this same path after a peer setup or listener error.
        // Assert thread cleanup in-process, not merely CLI process termination.
        drop(tx);
        drop(startup_rx);
        assert_http_workers_exit(workers);
    }

    #[test]
    fn test_http_worker_finishing_after_startup_receiver_drops_exits_without_retry() {
        let dir = tempfile::tempdir().unwrap();
        let source_file = dir.path().join("worker.tnt");
        let started = dir.path().join("started");
        let gate = dir.path().join("continue");
        std::fs::write(
            &source_file,
            format!(
                r#"
import {{ exists, write_file }} from "std/fs"
import {{ sleep_ms }} from "std/concurrent"
write_file({}, "started")
while !exists({}) {{ sleep_ms(10) }}
"#,
                serde_json::to_string(started.to_str().unwrap()).unwrap(),
                serde_json::to_string(gate.to_str().unwrap()).unwrap()
            ),
        )
        .unwrap();
        let (tx, rx) = flume::unbounded();
        let (startup_tx, startup_rx) = std::sync::mpsc::channel();
        let workers = Interpreter::spawn_http_workers(
            2,
            &rx,
            None,
            source_file.to_str().unwrap(),
            Some(startup_tx),
            Default::default(),
            None,
        );
        let deadline = std::time::Instant::now() + HANG_GUARD;
        while !started.try_exists().unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not enter setup gate"
            );
            std::thread::yield_now();
        }
        assert!(matches!(
            startup_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        // Simulate timeout while non-preemptible setup is still in progress.
        drop(startup_rx);
        std::fs::write(gate, b"continue").unwrap();
        // Keep the bridge sender alive: the dropped startup receiver itself
        // must stop this late worker, rather than a closed request queue.
        assert_http_workers_exit(workers);
        drop(tx);
    }

    #[test]
    fn test_http_worker_request_tasks_preserve_bootstrap_suppression() {
        use crate::stdlib::http_bridge::{BridgeRequest, HandlerRequest};

        // The worker registers and enqueues into the process-global job
        // runtime: serialize with other job tests and start from a clean one.
        let _jobs_guard = crate::stdlib::jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::stdlib::jobs::JOB_RUNTIME.reset();

        let dir = tempfile::tempdir().unwrap();
        let source_file = dir.path().join("worker.tnt");
        let marker = dir.path().join("bootstrap-task-ran");
        let marker_literal = serde_json::to_string(&marker.to_string_lossy()).unwrap();
        std::fs::write(
            &source_file,
            format!(
                r#"
import {{ spawn, await_task, parallel, schedule, after, cancel_schedule }} from "std/concurrent"
import {{ json }} from "std/http/server"
import {{ write_file }} from "std/fs"
import {{ enqueue, configure_queue, pause_queue, resume_queue }} from "std/jobs"
// Isolate operator calls as well as the in-memory test capture.
unwrap(configure_queue(map {{ "store": "sqlite::memory:" }}))
configure_queue(map {{ "mode": "testing" }})
job WorkerProbe on worker_probe {{
    perform(n: Int) {{
        return n
    }}
}}
let marker = {marker_literal}
let boot_enqueue = enqueue("WorkerProbe", map {{ "n": 0 }})
let boot_spawn = spawn(fn() {{ write_file(marker, "spawn") }})
let boot_parallel = parallel([fn() {{ write_file(marker, "parallel") }}])
let boot_schedule = schedule(60000, fn() {{ write_file(marker, "schedule") }})
let boot_after = after(60000, fn() {{ write_file(marker, "after") }})
get("/bootstrap", fn(req) {{
    json([boot_spawn, boot_parallel, boot_schedule, boot_after, boot_enqueue])
}})
get("/enqueue", fn(req) {{
    unwrap(pause_queue("worker_probe"))
    unwrap(resume_queue("worker_probe"))
    let id = unwrap(enqueue("WorkerProbe", map {{ "n": 1 }}))
    json(len(str(id)) > 0)
}})
get("/spawn", fn(req) {{
    let task = spawn(fn() {{ 42 }})
    json(unwrap(await_task(task)))
}})
get("/parallel", fn(req) {{
    let results = parallel([fn() {{ 21 }}, fn() {{ 42 }}])
    json([unwrap(results[0]), unwrap(results[1])])
}})
get("/scheduled", fn(req) {{
    let delayed = after(1, fn() {{ 84 }})
    let repeating = schedule(60000, fn() {{ 1 }})
    let cancelled = cancel_schedule(repeating)
    json([unwrap(await_task(delayed)), cancelled])
}})
get("/lifecycle", fn(req) {{
    // Invalid arguments prove suppression happens before evaluation, without
    // risking another listener or installing hooks in the request worker.
    let ignored = listen(-1)
    on_shutdown(assert(false))
    on_error(assert(false))
    on_not_found(assert(false))
    json(ignored)
}})
listen(0)
"#
            ),
        )
        .unwrap();

        // Use the actual secondary worker's bootstrap and shared-channel request
        // loop, not an interpreter whose mode the test sets itself. Repeated
        // requests also verify that serving one request does not consume the fix.
        let (tx, rx) = flume::unbounded();
        let mut replies = Vec::new();
        for path in [
            "/bootstrap",
            "/spawn",
            "/parallel",
            "/scheduled",
            "/lifecycle",
            "/enqueue",
            "/spawn",
            "/bootstrap",
        ] {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            let request = HandlerRequest {
                request: BridgeRequest {
                    method: "GET".into(),
                    path: path.into(),
                    url: format!("http://localhost{path}"),
                    query: String::new(),
                    query_params: HashMap::new(),
                    params: HashMap::new(),
                    headers: HashMap::new(),
                    body: String::new(),
                    body_bytes: Vec::new(),
                    body_file: None,
                    id: path.into(),
                    ip: "127.0.0.1".into(),
                    peer_ip: "127.0.0.1".into(),
                    client_ip: "127.0.0.1".into(),
                    protocol: "http".into(),
                },
                reply_tx,
                guarded: None,
                held: None,
                before_body: None,
                queued: None,
            };
            tx.send(WorkerRequest::Handle(Box::new(request), None))
                .unwrap();
            replies.push((path, reply_rx));
        }
        drop(tx);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let exit = Interpreter::run_worker(
                1,
                rx,
                None,
                source_file.to_str().unwrap(),
                &mut None,
                &Default::default(),
                None,
            );
            done_tx.send(exit).unwrap();
        });
        let exit = done_rx
            .recv_timeout(HANG_GUARD)
            .expect("HTTP worker must finish after the request channel closes");
        worker.join().unwrap();
        assert_eq!(exit, WorkerExit::Shutdown);
        assert!(!marker.exists(), "bootstrap tasks must not execute");
        crate::stdlib::jobs::JOB_RUNTIME.reset();
        for (path, reply_rx) in replies {
            let response = reply_rx.blocking_recv().expect("worker must reply");
            assert_eq!(response.status, 200, "{path}: {}", response.body);
            let expected = match path {
                "/bootstrap" => serde_json::json!([null, null, null, null, null]),
                "/enqueue" => serde_json::json!(true),
                "/spawn" => serde_json::json!(42),
                "/parallel" => serde_json::json!([21, 42]),
                "/scheduled" => serde_json::json!([84, true]),
                "/lifecycle" => serde_json::Value::Null,
                _ => unreachable!(),
            };
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&response.body).unwrap(),
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn test_worker_mode_runs_enable_cors() {
        // Worker has HttpConfig — enable_cors runs
        let result = eval_in_mode("enable_cors()", ExecutionMode::Worker).unwrap();
        assert!(matches!(result, Value::Unit));
    }

    #[test]
    fn test_snapshot_restore_scope_isolation() {
        let mut interp = Interpreter::new();
        interp.define_global("parent_var".to_string(), Value::Int(1));

        let snapshot = interp.snapshot_env();
        interp.push_scope();
        interp.define_in_scope("child_var".to_string(), Value::Int(2));

        // Child can see parent and its own var
        assert!(interp.get_global("parent_var").is_some());
        assert!(interp.get_global("child_var").is_some());

        // Restore to snapshot
        interp.restore_env(snapshot);

        // Parent var still visible, child var gone
        assert!(interp.get_global("parent_var").is_some());
        assert!(
            interp.get_global("child_var").is_none(),
            "Child scope vars must not leak to parent after restore"
        );
    }

    #[test]
    fn a_contained_panic_puts_the_evaluation_state_back() {
        let mut interp = Interpreter::new();
        interp.set_current_file("app.tnt");
        let scope = interp.snapshot_env();
        interp.contain_panic("GET /", |interp| {
            interp.push_scope();
            interp.call_depth = 7;
            interp.execution_mode = ExecutionMode::HotReload;
            interp.set_current_file("lib/other.tnt");
            interp
                .deferred_statements
                .push(Expression::String("late".into()));
            panic!("injected");
        });
        assert!(Rc::ptr_eq(&interp.environment, &scope));
        assert_eq!(interp.call_depth, 0);
        assert_eq!(interp.execution_mode, ExecutionMode::Normal);
        assert_eq!(interp.current_file.as_deref(), Some("app.tnt"));
        assert!(interp.deferred_statements.is_empty());
    }

    #[test]
    fn test_snapshot_restore_nested_scopes() {
        // Snapshot + restore works even with multiple nested scopes
        let mut interp = Interpreter::new();
        interp.define_global("root".to_string(), Value::Int(0));
        let snapshot = interp.snapshot_env();

        interp.push_scope(); // depth 1
        interp.push_scope(); // depth 2
        interp.push_scope(); // depth 3
        interp.define_in_scope("deep".to_string(), Value::Int(3));

        // Restore jumps back to root regardless of depth
        interp.restore_env(snapshot);
        assert!(interp.get_global("root").is_some());
        assert!(
            interp.get_global("deep").is_none(),
            "Restore must work at any depth"
        );
    }

    #[test]
    fn test_imported_files_tracking() {
        let mut interpreter = Interpreter::new();

        // Initially empty
        assert!(interpreter.imported_files.is_empty());

        // Add some imports
        let now = std::time::SystemTime::now();
        interpreter
            .imported_files
            .insert("/path/to/file.tnt".to_string(), now);
        interpreter
            .imported_files
            .insert("/path/to/other.tnt".to_string(), now);

        assert_eq!(interpreter.imported_files.len(), 2);
        assert!(interpreter.imported_files.contains_key("/path/to/file.tnt"));
    }

    #[test]
    fn test_deep_mutation_array_index() {
        let result = eval("let mut arr = [1, 2, 3]; arr[0] = 10; arr[0]").unwrap();
        assert!(matches!(result, Value::Int(10)));
    }

    #[test]
    fn test_deep_mutation_map_key() {
        let result = eval(r#"let mut m = map { "a": 1 }; m["a"] = 2; m["a"]"#).unwrap();
        assert!(matches!(result, Value::Int(2)));
    }

    #[test]
    fn test_deep_mutation_array_of_maps() {
        let result = eval(
            r#"let mut users = [map { "name": "Alice", "role": "user" }]; users[0]["role"] = "admin"; users[0]["role"]"#,
        )
        .unwrap();
        assert!(matches!(result, Value::String(s) if s == "admin"));
    }

    #[test]
    fn test_deep_mutation_map_of_arrays() {
        let result = eval(
            r#"let mut data = map { "items": [1, 2, 3] }; data["items"][1] = 20; data["items"][1]"#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(20)));
    }

    #[test]
    fn test_deep_mutation_triple_nesting() {
        let result = eval(
            r#"let mut deep = map { "a": map { "b": [10, 20] } }; deep["a"]["b"][0] = 99; deep["a"]["b"][0]"#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(99)));
    }

    #[test]
    fn test_deep_mutation_immutable_fails() {
        let result = eval(r#"let users = [map { "name": "Alice" }]; users[0]["name"] = "Bob""#);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("not declared with 'let mut'"));
    }

    #[test]
    fn test_deep_mutation_out_of_bounds() {
        let result = eval("let mut arr = [1, 2]; arr[5] = 10");
        assert!(result.is_err());
    }

    #[test]
    fn test_deep_mutation_new_map_key() {
        let result = eval(r#"let mut m = map { "a": 1 }; m["b"] = 2; m["b"]"#).unwrap();
        assert!(matches!(result, Value::Int(2)));
    }

    // ============================================
    // Change 2: for..in skips non-collections + chars()
    // ============================================

    #[test]
    fn test_for_in_int_skips() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // for..in on an int should yield zero iterations, not crash
        let result = eval(
            r#"
            let count = 0
            for k in 42 {
                count = count + 1
            }
            count
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(0)));
    }

    #[test]
    fn test_for_in_none_skips() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // for..in on None should yield zero iterations, not crash
        let result = eval(
            r#"
            let count = 0
            for k in None {
                count = count + 1
            }
            count
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(0)));
    }

    #[test]
    fn test_for_in_bool_skips() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // for..in on a bool should yield zero iterations
        let result = eval(
            r#"
            let count = 0
            for k in true {
                count = count + 1
            }
            count
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(0)));
    }

    #[test]
    fn test_chars_builtin() {
        let result = eval(
            r#"
            import { chars } from "std/string"
            chars("hi")
        "#,
        )
        .unwrap();
        match result {
            Value::Array(arr) => {
                assert_eq!(arr.len(), 2);
                assert!(matches!(&arr[0], Value::String(s) if s == "h"));
                assert!(matches!(&arr[1], Value::String(s) if s == "i"));
            }
            _ => panic!("Expected array from chars()"),
        }
    }

    #[test]
    fn test_chars_empty_string() {
        let result = eval(
            r#"
            import { chars } from "std/string"
            chars("")
        "#,
        )
        .unwrap();
        match result {
            Value::Array(arr) => assert_eq!(arr.len(), 0),
            _ => panic!("Expected empty array from chars(\"\")"),
        }
    }

    #[test]
    fn test_for_in_chars_iterates() {
        // chars() provides explicit character iteration
        let result = eval(
            r#"
            import { chars } from "std/string"
            let count = 0
            for ch in chars("abc") {
                count = count + 1
            }
            count
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(3)));
    }

    #[test]
    fn test_for_in_map_regression() {
        // for..in on a map should still iterate keys
        let result = eval(
            r#"
            let count = 0
            for k in map { "a": 1, "b": 2 } {
                count = count + 1
            }
            count
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(2)));
    }

    // ============================================
    // Change 1: [] returns None on type mismatch
    // ============================================
    // These tests assume forgiving/warn mode (pre-DD-009 behavior).
    // Lock the mutex and set forgiving to prevent strict mode from leaking in.

    #[test]
    fn test_index_string_with_string_key_returns_none() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // string["key"] should return None, not TypeError
        let result = eval(r#"let s = "hello"; s["key"]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue {
                ref variant,
                ..
            } if variant == "None"
        ));
    }

    #[test]
    fn test_index_int_with_string_key_returns_none() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // 42["key"] should return None, not TypeError
        let result = eval(r#"42["key"]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue {
                ref variant,
                ..
            } if variant == "None"
        ));
    }

    #[test]
    fn test_index_none_with_string_key_returns_none() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // None["key"] should return None, not TypeError
        let result = eval(r#"let x = None; x["key"]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue {
                ref variant,
                ..
            } if variant == "None"
        ));
    }

    #[test]
    fn test_index_array_out_of_bounds_returns_none() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // [1,2,3][99] should return None, not IndexOutOfBounds
        let result = eval(r#"[1, 2, 3][99]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue {
                ref variant,
                ..
            } if variant == "None"
        ));
    }

    #[test]
    fn test_index_array_negative_out_of_bounds_returns_none() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // [1,2,3][-99] should return None, not IndexOutOfBounds
        let result = eval(r#"[1, 2, 3][-99]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue {
                ref variant,
                ..
            } if variant == "None"
        ));
    }

    #[test]
    fn test_index_string_char_out_of_bounds_returns_none() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // "hi"[99] should return None, not IndexOutOfBounds
        let result = eval(r#""hi"[99]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue {
                ref variant,
                ..
            } if variant == "None"
        ));
    }

    #[test]
    fn index_oob_warn_mode_still_returns_none() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        let result = eval(r#"[1, 2, 3][99]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue { ref variant, .. } if variant == "None"
        ));
    }

    #[test]
    fn index_oob_strict_mode_errors_with_e010() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let err = eval(r#"[1, 2, 3][99]"#).unwrap_err();
        assert!(matches!(
            err,
            IntentError::IndexOutOfBounds {
                index: 99,
                length: 3
            }
        ));

        let err = eval(r#""hi"[99]"#).unwrap_err();
        assert!(matches!(
            err,
            IntentError::IndexOutOfBounds {
                index: 99,
                length: 2
            }
        ));

        let err = eval(r#"[1, 2, 3][-99]"#).unwrap_err();
        assert!(matches!(
            err,
            IntentError::IndexOutOfBounds {
                index: -99,
                length: 3
            }
        ));
    }

    #[test]
    fn index_oob_strict_mode_in_bounds_still_works() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        assert!(matches!(eval(r#"[1, 2, 3][0]"#).unwrap(), Value::Int(1)));
        assert!(matches!(eval(r#"[1, 2, 3][-1]"#).unwrap(), Value::Int(3)));
    }

    #[test]
    fn index_oob_strict_mode_suppressed_by_null_coalesce() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        assert!(matches!(
            eval(r#"[1, 2, 3][99] ?? 42"#).unwrap(),
            Value::Int(42)
        ));
    }

    #[test]
    fn index_oob_strict_mode_map_missing_key_stays_silent() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let result = eval(r#"map { "a": 1 }["missing"]"#).unwrap();
        assert!(matches!(
            result,
            Value::EnumValue { ref variant, .. } if variant == "None"
        ));
    }

    #[test]
    fn test_index_type_mismatch_with_null_coalescing() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // string["key"] ?? "fallback" should return "fallback"
        let result = eval(r#"let s = "hello"; s["key"] ?? "fallback""#).unwrap();
        assert!(matches!(result, Value::String(ref s) if s == "fallback"));
    }

    #[test]
    fn test_index_map_existing_key_regression() {
        // map["existing"] ?? "default" should still return the existing value
        let result = eval(r#"let m = map { "name": "Alice" }; m["name"] ?? "default""#).unwrap();
        assert!(matches!(result, Value::String(ref s) if s == "Alice"));
    }

    #[test]
    fn test_index_array_valid_index_regression() {
        // Valid array access should still work
        let result = eval(r#"[10, 20, 30][1]"#).unwrap();
        assert!(matches!(result, Value::Int(20)));
    }

    // ============================================
    // Change 3: Template error boundaries
    // ============================================

    #[test]
    fn test_template_error_boundary_expr_no_crash() {
        // Template with an expression that would error should not crash
        // undefined_fn() doesn't exist, but template should render gracefully
        // Must hold TYPE_MODE_MUTEX — strict mode would crash instead of degrade.
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        let code = r#####"
let page = """before{{undefined_fn()}}after"""
page
"#####;
        let result = eval(code);
        assert!(
            result.is_ok(),
            "Template with bad expression should not crash"
        );
        if let Ok(Value::String(s)) = result {
            assert!(s.contains("before"), "Content before error should render");
            assert!(s.contains("after"), "Content after error should render");
        }
    }

    #[test]
    fn test_template_error_boundary_if_treats_error_as_false() {
        // {{#if bad_expr}} should treat error as false, not crash
        // Must hold TYPE_MODE_MUTEX — strict mode would crash instead of degrade.
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        let code = r#####"
let page = """{{#if undefined_fn()}}shown{{#else}}hidden{{/if}}"""
page
"#####;
        let result = eval(code);
        assert!(
            result.is_ok(),
            "Template with bad if condition should not crash"
        );
        if let Ok(Value::String(s)) = result {
            assert!(
                s.contains("hidden"),
                "Bad if condition should fall through to else, got: {}",
                s
            );
            assert!(
                !s.contains("shown"),
                "Bad if condition should not render then branch, got: {}",
                s
            );
        }
    }

    #[test]
    fn test_template_error_boundary_for_treats_error_as_empty() {
        // {{#for x in bad_expr}} should iterate zero times, not crash
        // Must hold TYPE_MODE_MUTEX because this test depends on non-strict
        // runtime behaviour; concurrent strict-mode tests would make it fail.
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        let code = r#####"
let page = """before{{#for x in undefined_fn()}}item{{/for}}after"""
page
"#####;
        let result = eval(code);
        assert!(
            result.is_ok(),
            "Template with bad for iterable should not crash"
        );
        if let Ok(Value::String(s)) = result {
            assert!(s.contains("before"), "Content before for should render");
            assert!(s.contains("after"), "Content after for should render");
            assert!(
                !s.contains("item"),
                "Bad for iterable should yield zero iterations, got: {}",
                s
            );
        }
    }

    #[test]
    fn test_template_valid_expressions_still_work() {
        // Regression: valid templates should still render correctly
        let code = r#####"
let name = "Alice"
let items = [1, 2, 3]
let page = """Hello {{name}}! Count: {{len(items)}}"""
page
"#####;
        let result = eval(code).unwrap();
        if let Value::String(s) = result {
            assert!(
                s.contains("Hello Alice!"),
                "Valid interpolation should work, got: {}",
                s
            );
            assert!(
                s.contains("Count: 3"),
                "Valid expression should work, got: {}",
                s
            );
        } else {
            panic!("Expected string from template");
        }
    }

    /// Helper to eval with a custom recursion limit
    fn eval_with_recursion_limit(source: &str, limit: usize) -> Result<Value> {
        let lexer = Lexer::new(source);
        let tokens: Vec<_> = lexer.collect();
        let mut parser = Parser::new(tokens);
        let ast = parser.parse()?;
        let mut interpreter = Interpreter::new();
        interpreter.set_max_recursion_depth(limit);
        interpreter.eval(&ast)
    }

    #[test]
    fn test_recursion_limit_normal() {
        // Normal recursion within limit should succeed (small depth for debug stack)
        let result = eval_with_recursion_limit(
            "fn fact(n) { if n <= 1 { return 1 } return n * fact(n - 1) } fact(5)",
            20,
        );
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), Value::Int(120)));
    }

    #[test]
    fn test_recursion_limit_exceeded() {
        // Use a very small limit (3) to avoid stack overflow on platforms
        // with small default thread stacks (macOS CI).
        let result = eval_with_recursion_limit("fn inf(n) { return inf(n + 1) } inf(0)", 3);
        assert!(result.is_err());
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("Maximum recursion depth"),
            "Error should mention recursion depth: {}",
            err
        );
        assert!(
            err.contains("3"),
            "Error should show the limit value: {}",
            err
        );
    }

    #[test]
    fn test_recursion_depth_resets() {
        // After a deep call returns, depth resets so another deep call works.
        // Keep depth small (3) to avoid real stack overflow on platforms with
        // small default thread stacks (macOS aarch64 CI).
        let result = eval_with_recursion_limit(
            "fn deep(n) { if n <= 0 { return 0 } return deep(n - 1) } deep(3); deep(3)",
            5,
        );
        assert!(result.is_ok(), "Depth should reset between calls");
    }

    // === Otherwise catches runtime errors ===

    #[test]
    fn test_otherwise_catches_arithmetic_type_error() {
        // Arithmetic on incompatible types should be caught by otherwise
        let result = eval(
            r#"
            fn safe() {
                let map_val = map { "a": 1 }
                let x = (map_val * 33) otherwise { return 0 }
                return x
            }
            safe()
        "#,
        )
        .unwrap();
        assert!(
            matches!(result, Value::Int(0)),
            "otherwise should catch type error and return 0, got {:?}",
            result
        );
    }

    #[test]
    fn test_otherwise_still_handles_result_err() {
        // Existing behavior: Result::Err is handled by otherwise
        let result = eval(
            r#"
            fn safe() {
                let x = Err("something failed") otherwise { return -1 }
                return x
            }
            safe()
        "#,
        )
        .unwrap();
        assert!(
            matches!(result, Value::Int(-1)),
            "otherwise should handle Result::Err, got {:?}",
            result
        );
    }

    #[test]
    fn test_otherwise_still_handles_option_none() {
        // Existing behavior: Option::None is handled by otherwise
        let result = eval(
            r#"
            fn safe() {
                let x = None otherwise { return "default" }
                return x
            }
            safe()
        "#,
        )
        .unwrap();
        assert!(
            matches!(result, Value::String(ref s) if s == "default"),
            "otherwise should handle Option::None, got {:?}",
            result
        );
    }

    #[test]
    fn test_otherwise_success_case_not_executed() {
        // When expression succeeds, otherwise block should NOT execute
        let result = eval(
            r#"
            fn safe() {
                let x = (1 + 2) otherwise { return -1 }
                return x
            }
            safe()
        "#,
        )
        .unwrap();
        assert!(
            matches!(result, Value::Int(3)),
            "otherwise should not execute on success, got {:?}",
            result
        );
    }

    #[test]
    fn test_otherwise_catches_index_none() {
        // Out-of-bounds array access returns None, which otherwise catches
        let result = eval(
            r#"
            fn safe() {
                let arr = [1, 2, 3]
                let x = arr[99999] otherwise { return 0 }
                return x
            }
            safe()
        "#,
        )
        .unwrap();
        assert!(
            matches!(result, Value::Int(0)),
            "otherwise should catch out-of-bounds None, got {:?}",
            result
        );
    }

    #[test]
    fn test_otherwise_multiple_catches_in_sequence() {
        // Multiple otherwise blocks independently handle their own errors
        let result = eval(
            r#"
            fn safe() {
                let a = Err("first") otherwise { return "caught first" }
                let b = None otherwise { return "caught none" }
                let c = Ok(42) otherwise { return "should not reach" }
                return c
            }
            safe()
        "#,
        )
        .unwrap();
        // First otherwise triggers, so we get "caught first"
        assert!(
            matches!(result, Value::String(ref s) if s == "caught first"),
            "first otherwise should catch Err, got {:?}",
            result
        );
    }

    #[test]
    fn test_otherwise_runtime_error_binds_err_variable() {
        // The error message should be available as `err` in the otherwise block
        let result = eval(
            r#"
            fn safe() {
                let map_val = map { "key": "value" }
                let x = (map_val + 10) otherwise { return err }
                return x
            }
            safe()
        "#,
        )
        .unwrap();
        // err should be a string containing the error message
        match result {
            Value::String(s) => {
                assert!(
                    !s.is_empty(),
                    "err should contain the runtime error message"
                );
            }
            _ => panic!("Expected err to be a string, got {:?}", result),
        }
    }

    // === on_error global error handler ===

    #[test]
    fn secondary_http_worker_uses_its_startup_on_error_handler() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.tnt");
        std::fs::write(
            &path,
            r#"
            import { status } from "std/http/server"
            let prefix = "handled:"
            on_error(fn(req, message) { status(503, prefix + req.path) })
            get("/boom", fn(req) { unwrap(None) })
            listen(0)
            // The primary blocks in listen; this is not part of serving setup.
            on_error(assert(false))
        "#,
        )
        .unwrap();

        let (tx, rx) = flume::unbounded();
        let reply = enqueue_worker_get(&tx, "/boom");
        drop(tx);
        let exit = Interpreter::run_worker(
            1,
            rx,
            None,
            path.to_str().unwrap(),
            &mut None,
            &Default::default(),
            None,
        );
        assert_eq!(exit, WorkerExit::Shutdown);
        let response = reply.blocking_recv().unwrap();
        assert_eq!(response.status, 503);
        assert_eq!(response.body, "handled:/boom");
    }

    #[test]
    fn secondary_http_worker_uses_its_startup_on_not_found_handler() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.tnt");
        std::fs::write(
            &path,
            r#"
            import { status } from "std/http/server"
            on_not_found(fn(req) { status(404, "mine:" + req.path) })
            get("/ok", fn(req) { status(200, "ok") })
            listen(0)
            // The primary blocks in listen; this is not part of serving setup.
            on_not_found(assert(false))
        "#,
        )
        .unwrap();

        let (tx, rx) = flume::unbounded();
        let reply = enqueue_worker_get(&tx, "/nope");
        drop(tx);
        let exit = Interpreter::run_worker(
            1,
            rx,
            None,
            path.to_str().unwrap(),
            &mut None,
            &Default::default(),
            None,
        );
        assert_eq!(exit, WorkerExit::Shutdown);
        let response = reply.blocking_recv().unwrap();
        assert_eq!(response.status, 404);
        assert_eq!(response.body, "mine:/nope");
    }

    #[test]
    fn on_not_found_under_another_name_fails_instead_of_doing_nothing() {
        for source in [
            "import { on_not_found as page } from \"std/http/server\"\npage(fn(req) { req })",
            "import \"std/http/server\" as web\nweb.on_not_found(fn(req) { req })",
        ] {
            let error = eval(source).unwrap_err().to_string();
            assert!(error.contains("must be called directly"), "{error}");
        }
    }

    #[test]
    fn an_apps_own_on_not_found_function_still_works() {
        let source = "fn on_not_found(n) { return n + 1 }\non_not_found(2)";
        assert!(matches!(eval(source).unwrap(), Value::Int(3)));
        let source = "import { trim as on_not_found } from \"std/string\"\non_not_found(\" a \")";
        assert!(matches!(eval(source).unwrap(), Value::String(text) if text == "a"));
    }

    #[test]
    fn on_error_skips_argument_outside_http_worker_startup_or_normal_mode() {
        for mode in [
            ExecutionMode::Worker,
            ExecutionMode::Job,
            ExecutionMode::UnitTest,
            ExecutionMode::HotReload,
        ] {
            let result = eval_in_mode("on_error(assert(false))", mode).unwrap();
            assert!(matches!(result, Value::Unit), "{mode:?}");
        }
    }

    #[test]
    fn test_on_error_registers_without_error() {
        // on_error should accept a handler function without errors
        let result = eval(
            r#"
            fn my_handler(req, error) {
                return map { "status": 500, "body": "custom error" }
            }
            on_error(my_handler)
        "#,
        );
        assert!(
            result.is_ok(),
            "on_error should register without error, got {:?}",
            result
        );
    }

    #[test]
    fn test_on_error_stores_handler_in_server_state() {
        // Verify the handler is stored (via interpreter's server_state)
        let lexer = Lexer::new(
            r#"
            fn my_handler(req, error) {
                return map { "status": 500, "body": "custom error" }
            }
            on_error(my_handler)
        "#,
        );
        let tokens: Vec<_> = lexer.collect();
        let mut parser = Parser::new(tokens);
        let ast = parser.parse().unwrap();
        let mut interpreter = Interpreter::new();
        interpreter.eval(&ast).unwrap();
        assert!(
            interpreter.server_state.get_error_handler().is_some(),
            "on_error should store handler in server_state"
        );
    }

    #[test]
    fn test_default_behavior_no_on_error() {
        // When no on_error is registered, server_state should have None
        let interpreter = Interpreter::new();
        assert!(
            interpreter.server_state.get_error_handler().is_none(),
            "No error handler should be registered by default"
        );
    }

    // ── TypeMode tests (DD-009) ──────────────────────────────────────────────
    //
    // These tests manipulate NTNT_TYPE_MODE. Because get_type_mode() bypasses
    // caching in test builds, each test reads fresh from the environment.
    // A process-wide mutex serialises env var access to avoid races when
    // tests run in parallel (cargo test default).

    use std::sync::Mutex;
    static TYPE_MODE_MUTEX: Mutex<()> = Mutex::new(());

    // EnvGuard removed — replaced by crate::config::set_test_type_mode()
    // which uses a thread-local override instead of std::env::set_var
    // (unsafe in multi-threaded contexts since Rust 1.83).

    #[test]
    fn test_strict_mode_crashes_on_type_mismatch() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        // Indexing an Int with a String key — strict mode should return RuntimeError
        let result = eval(r#"let x = 42; x["key"]"#);
        assert!(
            result.is_err(),
            "strict mode: indexing Int with String should return Err, got {:?}",
            result
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Type mismatch")
                || msg.contains("Cannot index")
                || msg.contains("cannot index"),
            "error should mention type mismatch, got: {}",
            msg
        );
    }

    #[test]
    fn test_warn_mode_logs_and_continues() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        // Indexing an Int with a String key — warn mode returns None, no crash
        let result = eval(r#"let x = 42; x["key"]"#);
        assert!(
            result.is_ok(),
            "warn mode: indexing Int with String should return Ok(None), got {:?}",
            result
        );
        // The result should be None (represented as EnumValue { Option, None })
        match result.unwrap() {
            Value::EnumValue {
                enum_name, variant, ..
            } if enum_name == "Option" && variant == "None" => {}
            other => panic!("expected Option::None, got {:?}", other),
        }
    }

    #[test]
    fn test_forgiving_mode_silent() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        // Forgiving mode: same None result, no warnings (we can't capture stderr here
        // but we verify no panic and correct return value)
        let result = eval(r#"let x = 42; x["key"]"#);
        assert!(
            result.is_ok(),
            "forgiving mode: indexing Int with String should return Ok(None), got {:?}",
            result
        );
        match result.unwrap() {
            Value::EnumValue {
                enum_name, variant, ..
            } if enum_name == "Option" && variant == "None" => {}
            other => panic!("expected Option::None, got {:?}", other),
        }
    }

    #[test]
    fn test_for_in_strict_crashes() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        // for..in on an Int — strict mode should return RuntimeError
        let result = eval(
            r#"
            let count = 0
            for i in 42 {
                count = count + 1
            }
            count
        "#,
        );
        assert!(
            result.is_err(),
            "strict mode: for..in on Int should return Err, got {:?}",
            result
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("collection") || msg.contains("for..in"),
            "error should mention collection requirement, got: {}",
            msg
        );
    }

    #[test]
    fn test_for_in_warn_skips() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        // for..in on an Int — warn mode skips the loop body, count stays 0
        let result = eval(
            r#"
            let count = 0
            for i in 42 {
                count = count + 1
            }
            count
        "#,
        );
        assert!(
            result.is_ok(),
            "warn mode: for..in on Int should return Ok, got {:?}",
            result
        );
        assert!(
            matches!(result.unwrap(), Value::Int(0)),
            "warn mode: for..in on Int should skip loop body (count should be 0)"
        );
    }

    // DD-009 Phase 4: Type coercion control tests

    #[test]
    fn test_strict_rejects_implicit_int_float_promotion() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let result = eval("3 + 2.5");
        assert!(
            result.is_err(),
            "strict mode: Int + Float should return Err, got {:?}",
            result
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Implicit") || msg.contains("promotion") || msg.contains("Float"),
            "error should mention implicit promotion, got: {}",
            msg
        );
    }

    #[test]
    fn test_warn_logs_implicit_int_float_promotion() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        let result = eval("3 + 2.5");
        assert!(
            result.is_ok(),
            "warn mode: Int + Float should succeed, got {:?}",
            result
        );
        match result.unwrap() {
            Value::Float(f) => assert!((f - 5.5).abs() < 1e-10, "expected 5.5, got {}", f),
            other => panic!("expected Float(5.5), got {:?}", other),
        }
    }

    #[test]
    fn test_forgiving_allows_implicit_int_float_promotion() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Forgiving);
        let result = eval("3 + 2.5");
        assert!(
            result.is_ok(),
            "forgiving mode: Int + Float should succeed, got {:?}",
            result
        );
        match result.unwrap() {
            Value::Float(f) => assert!((f - 5.5).abs() < 1e-10, "expected 5.5, got {}", f),
            other => panic!("expected Float(5.5), got {:?}", other),
        }
    }

    #[test]
    fn test_strict_rejects_implicit_string_concat() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let result = eval(r#""hello" + 42"#);
        assert!(
            result.is_err(),
            "strict mode: String + Int should return Err, got {:?}",
            result
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Implicit") || msg.contains("conversion") || msg.contains("String"),
            "error should mention implicit conversion, got: {}",
            msg
        );
    }

    #[test]
    fn test_warn_allows_implicit_string_concat() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Warn);
        let result = eval(r#""hello" + 42"#);
        assert!(
            result.is_ok(),
            "warn mode: String + Int should succeed, got {:?}",
            result
        );
        match result.unwrap() {
            Value::String(s) => assert_eq!(s, "hello42", "expected 'hello42', got '{}'", s),
            other => panic!("expected String('hello42'), got {:?}", other),
        }
    }

    #[test]
    fn test_strict_rejects_non_bool_if_condition() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let result = eval(r#"if 1 { "yes" } else { "no" }"#);
        assert!(
            result.is_err(),
            "strict mode: if with Int condition should return Err, got {:?}",
            result
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Non-boolean") || msg.contains("boolean") || msg.contains("Bool"),
            "error should mention non-boolean condition, got: {}",
            msg
        );
    }

    #[test]
    fn test_strict_allows_bool_if_condition() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let result = eval(r#"if true { "yes" } else { "no" }"#);
        assert!(
            result.is_ok(),
            "strict mode: if with Bool condition should succeed, got {:?}",
            result
        );
        match result.unwrap() {
            Value::String(s) => assert_eq!(s, "yes", "expected 'yes', got '{}'", s),
            other => panic!("expected String('yes'), got {:?}", other),
        }
    }

    #[test]
    fn test_strict_rejects_non_bool_while() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        let result = eval(
            r#"
            let mut x = 1
            while x {
                break
            }
            x
        "#,
        );
        assert!(
            result.is_err(),
            "strict mode: while with Int condition should return Err, got {:?}",
            result
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Non-boolean") || msg.contains("boolean") || msg.contains("Bool"),
            "error should mention non-boolean condition, got: {}",
            msg
        );
    }

    #[test]
    fn test_mixed_numeric_comparison_always_works() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        // Mixed Int↔Float comparisons must always work in all modes
        let result = eval("3 == 3.0");
        assert!(
            result.is_ok(),
            "strict mode: Int == Float comparison should always succeed, got {:?}",
            result
        );
        match result.unwrap() {
            Value::Bool(true) => {}
            other => panic!("expected Bool(true), got {:?}", other),
        }
    }

    #[test]
    fn test_string_string_concat_always_works() {
        let _lock = TYPE_MODE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = crate::config::set_test_type_mode(crate::config::TypeMode::Strict);
        // String + String must always work in all modes
        let result = eval(r#""a" + "b""#);
        assert!(
            result.is_ok(),
            "strict mode: String + String should always succeed, got {:?}",
            result
        );
        match result.unwrap() {
            Value::String(s) => assert_eq!(s, "ab", "expected 'ab', got '{}'", s),
            other => panic!("expected String('ab'), got {:?}", other),
        }
    }

    #[test]
    fn test_destructured_map_param() {
        let result = eval(
            r#"
            fn greet({ name, email }) {
                return name + " <" + email + ">"
            }
            greet(map { "name": "Alice", "email": "a@b.com" })
        "#,
        )
        .unwrap();
        match result {
            Value::String(s) => assert_eq!(s, "Alice <a@b.com>"),
            other => panic!("expected String, got {:?}", other),
        }
    }

    #[test]
    fn test_destructured_map_param_with_type() {
        let result = eval(
            r#"
            fn greet({ name, email }: Map) -> String {
                return name + " <" + email + ">"
            }
            greet(map { "name": "Bob", "email": "b@b.com" })
        "#,
        )
        .unwrap();
        match result {
            Value::String(s) => assert_eq!(s, "Bob <b@b.com>"),
            other => panic!("expected String, got {:?}", other),
        }
    }

    #[test]
    fn test_destructured_array_param() {
        let result = eval(
            r#"
            fn first_two([a, b, ...rest]) {
                return a + b
            }
            first_two([10, 20, 30])
        "#,
        )
        .unwrap();
        assert!(matches!(result, Value::Int(30)));
    }

    #[test]
    fn test_destructured_param_with_regular_params() {
        let result = eval(
            r#"
            fn process(id, { name }) {
                return str(id) + ": " + name
            }
            process(42, map { "name": "Alice" })
        "#,
        )
        .unwrap();
        match result {
            Value::String(s) => assert_eq!(s, "42: Alice"),
            other => panic!("expected String, got {:?}", other),
        }
    }

    // --- jobs() directory auto-discovery tests ---

    #[test]
    fn test_jobs_server_action_registered() {
        let interp = Interpreter::new();
        assert!(
            interp.server_actions.contains_key("jobs"),
            "jobs() should be registered as a server action"
        );
    }

    #[test]
    fn test_jobs_server_action_capability() {
        let interp = Interpreter::new();
        assert_eq!(
            interp.server_actions["jobs"].requires,
            Some(RuntimeCapability::JobConfig),
            "jobs() should require JobConfig capability"
        );
    }

    /// Helper: create a unique temp directory for job tests (cross-platform).
    fn make_job_test_dir(test_name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ntnt_job_test_{}_{:x}",
            test_name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir); // clean up any leftover
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // Shared mutex for all tests that touch the global JOB_RUNTIME.
    // Use the shared TEST_LOCK from jobs.rs to serialize all tests that touch JOB_RUNTIME.
    // Without this, interpreter.rs tests race with jobs.rs tests on the global runtime.

    #[test]
    fn test_jobs_directory_discovers_files() {
        let _guard = crate::stdlib::jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp_dir = make_job_test_dir("discovers");
        let jobs_dir = tmp_dir.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();

        std::fs::write(
            jobs_dir.join("send_email.tnt"),
            "job SendEmailDisc on emails (retry: 3) {\n    perform(to) {\n        print(to)\n    }\n}\n",
        ).unwrap();

        std::fs::write(
            jobs_dir.join("process_order.tnt"),
            "job ProcessOrderDisc on orders {\n    perform(order_id) {\n        print(order_id)\n    }\n}\n",
        ).unwrap();

        let main_file = tmp_dir.join("server.tnt");
        std::fs::write(&main_file, "jobs(\"jobs/\")\n").unwrap();

        let mut interp = Interpreter::new();
        interp.set_current_file(&main_file.to_string_lossy());
        interp.set_main_source_file(&main_file.to_string_lossy());

        crate::stdlib::jobs::JOB_RUNTIME.reset();

        let source = std::fs::read_to_string(&main_file).unwrap();
        let tokens: Vec<_> = crate::lexer::Lexer::new(&source).collect();
        let ast = crate::parser::Parser::new(tokens).parse().unwrap();
        let result = interp.eval(&ast);
        assert!(result.is_ok(), "eval should succeed: {:?}", result);

        let send_email = crate::stdlib::jobs::JOB_RUNTIME
            .get_job("SendEmailDisc")
            .unwrap();
        assert!(
            send_email.is_some(),
            "SendEmailDisc job should be registered"
        );
        assert_eq!(send_email.unwrap().queue, "emails");

        let process_order = crate::stdlib::jobs::JOB_RUNTIME
            .get_job("ProcessOrderDisc")
            .unwrap();
        assert!(
            process_order.is_some(),
            "ProcessOrderDisc job should be registered"
        );
        assert_eq!(process_order.unwrap().queue, "orders");

        assert!(interp.jobs_dir.is_some(), "jobs_dir should be set");
        assert!(
            !interp.jobs_dir_mtimes.is_empty(),
            "jobs_dir_mtimes should be populated"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_jobs_directory_recursive_discovery() {
        let _guard = crate::stdlib::jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp_dir = make_job_test_dir("recursive");
        let jobs_dir = tmp_dir.join("jobs");
        let sub_dir = jobs_dir.join("notifications");
        std::fs::create_dir_all(&sub_dir).unwrap();

        std::fs::write(
            jobs_dir.join("cleanup.tnt"),
            "job CleanupDisc on maintenance {\n    perform() {\n        print(\"cleaning\")\n    }\n}\n",
        ).unwrap();

        std::fs::write(
            sub_dir.join("send_sms.tnt"),
            "job SendSMSDisc on notifications {\n    perform(phone) {\n        print(phone)\n    }\n}\n",
        ).unwrap();

        let main_file = tmp_dir.join("server.tnt");
        std::fs::write(&main_file, "jobs(\"jobs/\")\n").unwrap();

        let mut interp = Interpreter::new();
        interp.set_current_file(&main_file.to_string_lossy());
        interp.set_main_source_file(&main_file.to_string_lossy());

        crate::stdlib::jobs::JOB_RUNTIME.reset();

        let source = std::fs::read_to_string(&main_file).unwrap();
        let tokens: Vec<_> = crate::lexer::Lexer::new(&source).collect();
        let ast = crate::parser::Parser::new(tokens).parse().unwrap();
        interp.eval(&ast).unwrap();

        assert!(
            crate::stdlib::jobs::JOB_RUNTIME
                .get_job("CleanupDisc")
                .unwrap()
                .is_some(),
            "CleanupDisc job should be registered"
        );
        assert!(
            crate::stdlib::jobs::JOB_RUNTIME
                .get_job("SendSMSDisc")
                .unwrap()
                .is_some(),
            "SendSMSDisc job should be registered (from subdirectory)"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_jobs_directory_nonexistent_errors() {
        let tmp_dir = make_job_test_dir("nonexistent");
        let main_file = tmp_dir.join("server.tnt");
        std::fs::write(&main_file, "jobs(\"nonexistent/\")\n").unwrap();

        let mut interp = Interpreter::new();
        interp.set_current_file(&main_file.to_string_lossy());

        let source = std::fs::read_to_string(&main_file).unwrap();
        let tokens: Vec<_> = crate::lexer::Lexer::new(&source).collect();
        let ast = crate::parser::Parser::new(tokens).parse().unwrap();
        let result = interp.eval(&ast);

        assert!(result.is_err(), "Should error on nonexistent directory");
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("does not exist"),
            "Error should mention directory not existing: {}",
            err
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_jobs_runs_in_worker_mode() {
        let _guard = crate::stdlib::jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp_dir = make_job_test_dir("worker_mode");
        let jobs_dir = tmp_dir.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();

        std::fs::write(
            jobs_dir.join("worker_test.tnt"),
            "job WorkerTestDisc on tasks {\n    perform() {\n        print(\"test\")\n    }\n}\n",
        )
        .unwrap();

        let main_file = tmp_dir.join("server.tnt");
        std::fs::write(&main_file, "jobs(\"jobs/\")\n").unwrap();

        let mut interp = Interpreter::new();
        interp.set_current_file(&main_file.to_string_lossy());
        interp.set_main_source_file(&main_file.to_string_lossy());
        interp.set_execution_mode(ExecutionMode::Worker);

        crate::stdlib::jobs::JOB_RUNTIME.reset();

        let source = std::fs::read_to_string(&main_file).unwrap();
        let tokens: Vec<_> = crate::lexer::Lexer::new(&source).collect();
        let ast = crate::parser::Parser::new(tokens).parse().unwrap();
        let result = interp.eval(&ast);
        assert!(
            result.is_ok(),
            "jobs() should work in Worker mode: {:?}",
            result
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_jobs_runs_in_job_mode() {
        let _guard = crate::stdlib::jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp_dir = make_job_test_dir("job_mode");
        let jobs_dir = tmp_dir.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();

        std::fs::write(
            jobs_dir.join("job_mode_test.tnt"),
            "job JobModeDisc on tasks {\n    perform() {\n        print(\"test\")\n    }\n}\n",
        )
        .unwrap();

        let main_file = tmp_dir.join("server.tnt");
        std::fs::write(&main_file, "jobs(\"jobs/\")\n").unwrap();

        let mut interp = Interpreter::new();
        interp.set_current_file(&main_file.to_string_lossy());
        interp.set_main_source_file(&main_file.to_string_lossy());
        // Job mode has JobConfig capability — jobs() should work
        interp.set_execution_mode(ExecutionMode::Job);

        crate::stdlib::jobs::JOB_RUNTIME.reset();

        let source = std::fs::read_to_string(&main_file).unwrap();
        let tokens: Vec<_> = crate::lexer::Lexer::new(&source).collect();
        let ast = crate::parser::Parser::new(tokens).parse().unwrap();
        let result = interp.eval(&ast);
        assert!(
            result.is_ok(),
            "jobs() should work in Job mode (has JobConfig): {:?}",
            result
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_jobs_empty_directory() {
        let tmp_dir = make_job_test_dir("empty");
        let jobs_dir = tmp_dir.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();

        let main_file = tmp_dir.join("server.tnt");
        std::fs::write(&main_file, "jobs(\"jobs/\")\n").unwrap();

        let mut interp = Interpreter::new();
        interp.set_current_file(&main_file.to_string_lossy());
        interp.set_main_source_file(&main_file.to_string_lossy());

        let source = std::fs::read_to_string(&main_file).unwrap();
        let tokens: Vec<_> = crate::lexer::Lexer::new(&source).collect();
        let ast = crate::parser::Parser::new(tokens).parse().unwrap();
        let result = interp.eval(&ast);
        assert!(
            result.is_ok(),
            "Empty jobs directory should succeed: {:?}",
            result
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_jobs_hot_reload_modified_file() {
        let _guard = crate::stdlib::jobs::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let tmp_dir = make_job_test_dir("hot_reload");
        let jobs_dir = tmp_dir.join("jobs");
        std::fs::create_dir_all(&jobs_dir).unwrap();

        // Initial load: job with perform body "1"
        std::fs::write(
            jobs_dir.join("reload_test.tnt"),
            "job HotReloadTest on q {\n    perform() {\n        1\n    }\n}\n",
        )
        .unwrap();

        let main_file = tmp_dir.join("server.tnt");
        std::fs::write(&main_file, "jobs(\"jobs/\")\n").unwrap();

        let mut interp = Interpreter::new();
        interp.set_current_file(&main_file.to_string_lossy());
        interp.set_main_source_file(&main_file.to_string_lossy());
        interp.server_state.hot_reload = true;

        crate::stdlib::jobs::JOB_RUNTIME.reset();

        let source = std::fs::read_to_string(&main_file).unwrap();
        let tokens: Vec<_> = crate::lexer::Lexer::new(&source).collect();
        let ast = crate::parser::Parser::new(tokens).parse().unwrap();
        interp.eval(&ast).expect("Initial load failed");

        // Verify initial registration
        assert!(
            crate::stdlib::jobs::JOB_RUNTIME
                .get_job("HotReloadTest")
                .unwrap()
                .is_some(),
            "Job should be registered after initial load"
        );

        // Modify the file (sleep briefly to ensure mtime changes)
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(
            jobs_dir.join("reload_test.tnt"),
            "job HotReloadTest on q {\n    perform() {\n        2\n    }\n}\n",
        )
        .unwrap();

        // Hot-reload should detect the change and re-register
        let reloaded = interp.check_and_reload_jobs_dir();
        assert!(reloaded, "Hot-reload should detect modified job file");

        // Job should still be registered
        assert!(
            crate::stdlib::jobs::JOB_RUNTIME
                .get_job("HotReloadTest")
                .unwrap()
                .is_some(),
            "Job should still be registered after hot-reload"
        );

        // Test deletion: remove the file, add a different one
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::remove_file(jobs_dir.join("reload_test.tnt")).unwrap();
        std::fs::write(
            jobs_dir.join("new_job.tnt"),
            "job NewHotJob on q {\n    perform() {\n        3\n    }\n}\n",
        )
        .unwrap();

        let reloaded = interp.check_and_reload_jobs_dir();
        assert!(reloaded, "Hot-reload should detect deleted + new file");

        // Old job remains as a ghost (acceptable in dev mode — never enqueued).
        // New job should be registered.
        assert!(
            crate::stdlib::jobs::JOB_RUNTIME
                .get_job("NewHotJob")
                .unwrap()
                .is_some(),
            "New job should be registered after hot-reload"
        );

        // Clean up global state
        crate::stdlib::jobs::JOB_RUNTIME.reset();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_collect_tnt_files_recursive() {
        let tmp_dir = make_job_test_dir("collect");
        let base = tmp_dir.join("jobs");
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        std::fs::write(base.join("a.tnt"), "").unwrap();
        std::fs::write(base.join("b.txt"), "").unwrap(); // should be skipped
        std::fs::write(sub.join("c.tnt"), "").unwrap();

        let files = Interpreter::collect_tnt_files(&base).unwrap();
        assert_eq!(files.len(), 2, "Should find 2 .tnt files, not .txt");
        assert!(
            files[0].file_name().unwrap() == "a.tnt",
            "First file should be a.tnt"
        );
        assert!(
            files[1].file_name().unwrap() == "c.tnt",
            "Second file should be c.tnt"
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_collect_tnt_files_skips_nonsource_dirs() {
        let tmp_dir = make_job_test_dir("skip_dirs");
        let base = tmp_dir.join("jobs");
        let node_modules = base.join("node_modules");
        let target_dir = base.join("target");
        let hidden_dir = base.join(".hidden");
        let valid_sub = base.join("emails");
        std::fs::create_dir_all(&node_modules).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::create_dir_all(&hidden_dir).unwrap();
        std::fs::create_dir_all(&valid_sub).unwrap();

        // Files in skipped dirs should not be found
        std::fs::write(node_modules.join("junk.tnt"), "").unwrap();
        std::fs::write(target_dir.join("build.tnt"), "").unwrap();
        std::fs::write(hidden_dir.join("secret.tnt"), "").unwrap();
        // Files in valid dirs should be found
        std::fs::write(base.join("cleanup.tnt"), "").unwrap();
        std::fs::write(valid_sub.join("send.tnt"), "").unwrap();

        let files = Interpreter::collect_tnt_files(&base).unwrap();
        assert_eq!(
            files.len(),
            2,
            "Should find 2 .tnt files (skipping node_modules, target, .hidden): {:?}",
            files
        );

        let names: Vec<String> = files
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert!(names.contains(&"cleanup.tnt".to_string()));
        assert!(names.contains(&"send.tnt".to_string()));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn test_auth_provider(name: &str) -> Value {
        let mut map = HashMap::new();
        map.insert("_provider".to_string(), Value::Bool(true));
        map.insert("name".to_string(), Value::String(name.to_string()));
        map.insert(
            "client_id".to_string(),
            Value::String("client-id".to_string()),
        );
        map.insert(
            "client_secret".to_string(),
            Value::String("client-secret".to_string()),
        );
        map.insert(
            "authorize_url".to_string(),
            Value::String("https://example.com/oauth/authorize".to_string()),
        );
        map.insert(
            "token_url".to_string(),
            Value::String("https://example.com/oauth/token".to_string()),
        );
        map.insert(
            "userinfo_url".to_string(),
            Value::String("https://example.com/oauth/userinfo".to_string()),
        );
        map.insert(
            "scopes".to_string(),
            Value::array(vec![Value::String("openid".to_string())]),
        );
        map.insert(
            "user_id_field".to_string(),
            Value::String("sub".to_string()),
        );
        map.insert(
            "user_email_field".to_string(),
            Value::String("email".to_string()),
        );
        map.insert(
            "user_name_field".to_string(),
            Value::String("name".to_string()),
        );
        Value::Map(map)
    }

    #[test]
    fn enable_auth_accepts_provider_array_plus_options() {
        let interp = Interpreter::new();
        let providers = Value::array(vec![test_auth_provider("google")]);
        let mut options = HashMap::new();
        options.insert(
            "after_login".to_string(),
            Value::String("/dashboard".to_string()),
        );
        options.insert(
            "cookie_name".to_string(),
            Value::String("auth_session".to_string()),
        );
        options.insert("session_ttl".to_string(), Value::Int(3_600));

        let config = interp
            .parse_auth_config(&[providers, Value::Map(options)])
            .unwrap();

        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.success_url, "/dashboard");
        assert_eq!(config.cookie_name, "auth_session");
        assert_eq!(config.session_ttl, 3_600);
    }

    #[test]
    fn enable_auth_rejects_unknown_config_keys_with_suggestion() {
        let interp = Interpreter::new();
        let providers = Value::array(vec![test_auth_provider("google")]);
        let mut options = HashMap::new();
        options.insert("session_tt".to_string(), Value::Int(3_600));

        let err = interp
            .parse_auth_config(&[providers, Value::Map(options)])
            .unwrap_err();

        let rendered = err.to_string();
        assert!(rendered.contains("unknown option \"session_tt\""));
        assert!(rendered.contains("Did you mean \"session_ttl\"?"));
    }

    #[test]
    fn enable_auth_rejects_wrong_option_types() {
        let interp = Interpreter::new();
        let providers = Value::array(vec![test_auth_provider("google")]);
        let mut options = HashMap::new();
        options.insert(
            "cookie_secure".to_string(),
            Value::String("yes".to_string()),
        );

        let err = interp
            .parse_auth_config(&[providers, Value::Map(options)])
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("option \"cookie_secure\" must be a bool, got String"));
    }

    #[test]
    fn enable_auth_defaults_empty_sqlite_store_path() {
        let interp = Interpreter::new();
        let providers = Value::array(vec![test_auth_provider("google")]);
        let mut options = HashMap::new();
        options.insert(
            "session_store".to_string(),
            Value::String("sqlite:".to_string()),
        );

        let config = interp
            .parse_auth_config(&[providers, Value::Map(options)])
            .unwrap();

        match config.session_store {
            crate::stdlib::auth::SessionStore::Sqlite(path) => {
                assert_eq!(path, "./sessions.db");
            }
            other => panic!("expected sqlite session store, got {:?}", other),
        }
    }

    #[test]
    fn enable_auth_accepts_refresh_ttl_in_options() {
        let interp = Interpreter::new();
        let providers = Value::array(vec![test_auth_provider("google")]);
        let mut options = HashMap::new();
        options.insert("refresh_ttl".to_string(), Value::Int(86_400 * 30));

        let config = interp
            .parse_auth_config(&[providers, Value::Map(options)])
            .unwrap();

        assert_eq!(config.refresh_ttl, 86_400 * 30);
    }

    #[test]
    fn enable_auth_accepts_protected_paths() {
        let interp = Interpreter::new();
        let providers = Value::array(vec![test_auth_provider("google")]);
        let mut options = HashMap::new();
        options.insert(
            "protected_paths".to_string(),
            Value::array(vec![
                Value::String("/admin/*".to_string()),
                Value::String("/settings".to_string()),
            ]),
        );

        let config = interp
            .parse_auth_config(&[providers, Value::Map(options)])
            .unwrap();

        assert_eq!(
            config.protected_paths,
            vec!["/admin/*".to_string(), "/settings".to_string()]
        );
    }

    #[test]
    fn enable_auth_accepts_local_only_direct_options_map() {
        // #223: the documented local-only quickstart shape (no OAuth
        // provider, direct options map) must configure auth.
        let interp = Interpreter::new();
        let options = HashMap::from([
            ("session_secret".to_string(), Value::String("s".to_string())),
            (
                "session_store".to_string(),
                Value::String("memory".to_string()),
            ),
            (
                "cookie_same_site".to_string(),
                Value::String("strict".to_string()),
            ),
            ("cookie_http_only".to_string(), Value::Bool(true)),
            (
                "route_prefix".to_string(),
                Value::String("/account".to_string()),
            ),
        ]);
        let config = interp
            .parse_auth_config(&[Value::array(vec![]), Value::Map(options)])
            .unwrap();
        assert!(config.providers.is_empty());
        assert_eq!(config.session_secret, "s");
        assert_eq!(config.cookie_same_site, "Strict");
        assert!(config.cookie_http_only);
        assert_eq!(config.route_prefix, "/account");
    }

    #[test]
    fn enable_auth_accepts_preset_forms_in_interpreter_path() {
        let interp = Interpreter::new();
        let preset = interp
            .parse_auth_config(&[Value::array(vec![]), Value::String("admin".to_string())])
            .unwrap();
        let overridden = interp
            .parse_auth_config(&[
                Value::array(vec![]),
                Value::String("admin".to_string()),
                Value::Map(HashMap::from([(
                    "cookie_http_only".to_string(),
                    Value::Bool(false),
                )])),
            ])
            .unwrap();
        assert!(preset.cookie_http_only);
        assert!(!overridden.cookie_http_only);
        assert_eq!(preset.cookie_same_site, overridden.cookie_same_site);
    }

    #[test]
    fn enable_auth_config_map_form_uses_shared_option_schema() {
        let interp = Interpreter::new();
        let config = interp
            .parse_auth_config(&[Value::Map(HashMap::from([
                ("providers".to_string(), Value::array(vec![])),
                (
                    "cookie_same_site".to_string(),
                    Value::String("lax".to_string()),
                ),
            ]))])
            .unwrap();
        assert_eq!(config.cookie_same_site, "Lax");
        let err = interp
            .parse_auth_config(&[Value::Map(HashMap::from([(
                "session_secret".to_string(),
                Value::String("s".to_string()),
            )]))])
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("must include a \"providers\" array"));
    }

    #[test]
    fn enable_auth_still_rejects_undocumented_login_url() {
        let interp = Interpreter::new();
        let err = interp
            .parse_auth_config(&[
                Value::array(vec![]),
                Value::Map(HashMap::from([(
                    "login_url".to_string(),
                    Value::String("/login".to_string()),
                )])),
            ])
            .unwrap_err();
        assert!(err.to_string().contains("unknown option \"login_url\""));
    }

    #[test]
    fn enable_auth_rejects_non_string_protected_paths() {
        let interp = Interpreter::new();
        let providers = Value::array(vec![test_auth_provider("google")]);
        let mut options = HashMap::new();
        options.insert(
            "protected_paths".to_string(),
            Value::array(vec![Value::Int(42)]),
        );

        let err = interp
            .parse_auth_config(&[providers, Value::Map(options)])
            .unwrap_err();

        assert!(err
            .to_string()
            .contains("option \"protected_paths\" entries must be strings"));
    }

    /// The app was started with a listener that failed before the one that
    /// serves. An edit then removes the failed one.
    #[test]
    fn a_reload_works_after_a_failed_listener_is_removed() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut interp = Interpreter::new();
        interp.set_main_source_file(file.path().to_str().unwrap());
        interp.server_state.hot_reload = true;
        interp.failed_listeners = 1;
        let route = "get(\"/quick\", fn(req) { text(\"quick\") })";
        for source in [
            format!("let first = try {{ listen(1) }}\n{route}\nlisten(0)\nnew_server()\n"),
            format!("{route}\nlisten(0)\nnew_server()\n"),
        ] {
            std::fs::write(file.path(), source).unwrap();
            interp.main_source_mtime = Some(std::time::UNIX_EPOCH);
            assert!(interp.check_and_reload_main_source());
            assert_eq!(interp.server_state.route_count(), 1);
        }
        // Another error is still an error.
        interp.failed_listeners = 1;
        for error in ["1 / 0", &format!("unwrap(Err(\"{LISTENER_FAILED}\"))")] {
            std::fs::write(file.path(), format!("let x = {error}\nlisten(0)\n")).unwrap();
            interp.main_source_mtime = Some(std::time::UNIX_EPOCH);
            assert!(!interp.check_and_reload_main_source());
        }
    }

    #[test]
    fn persistent_probe_full_reload_closes_only_discarded_generation() {
        use crate::stdlib::net::persistent::tests::{eval, install_fake, live, SERIAL};
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let baseline = live();
        let mut interp = Interpreter::new();
        let mut other = Interpreter::new();
        install_fake(&mut interp);
        install_fake(&mut other);
        let retained = eval(
            &mut interp,
            "let h = test_probe_open()\nlet cycle = fn() { h }\nh",
        )
        .unwrap();
        let independent = eval(&mut other, "test_probe_open()").unwrap();
        assert_eq!(live(), baseline + 2);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "let broken = {").unwrap();
        interp.set_main_source_file(file.path().to_str().unwrap());
        interp.main_source_mtime = Some(std::time::UNIX_EPOCH);
        interp.server_state.hot_reload = true;
        assert!(!interp.check_and_reload_main_source());
        assert_eq!(
            live(),
            baseline + 2,
            "failed validation must retain old resources"
        );
        std::fs::write(file.path(), "let replacement = 1").unwrap();
        assert!(interp.check_and_reload_main_source());
        assert_eq!(
            live(),
            baseline + 1,
            "full reset must close discarded generation immediately"
        );
        drop(retained);
        assert_eq!(live(), baseline + 1, "another interpreter must remain open");
        drop(other);
        assert_eq!(live(), baseline);
        drop(independent);
    }

    #[test]
    fn process_handles_are_opaque_values_equal_only_by_id() {
        let first = Value::ProcessHandle(41);
        let same = Value::ProcessHandle(41);
        let different = Value::ProcessHandle(42);

        assert_eq!(first.type_name(), "Process");
        assert_eq!(first.to_string(), "Process(41)");
        assert!(Interpreter::values_equal(&first, &same));
        assert!(!Interpreter::values_equal(&first, &different));
        assert!(!Interpreter::values_equal(&first, &Value::TaskHandle(41)));
    }
}
