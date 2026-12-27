//! Type system for Intent
//!
//! Defines the type representation and type checking logic.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Runtime value types
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Type {
    /// Unit type
    Unit,

    /// Integer type
    Int,

    /// Floating point type
    Float,

    /// Boolean type
    Bool,

    /// String type
    String,

    /// Opaque provider-backed secret type
    Secret,

    /// Array type
    Array(Box<Type>),

    /// Tuple type
    Tuple(Vec<Type>),

    /// Function type
    Function {
        params: Vec<Type>,
        required_params: usize,
        return_type: Box<Type>,
    },

    /// Named type (struct, enum, etc.)
    Named(String),

    /// Generic type
    Generic { name: String, args: Vec<Type> },

    /// Optional type
    Optional(Box<Type>),

    /// Map type
    Map {
        key_type: Box<Type>,
        value_type: Box<Type>,
    },

    /// Union type
    Union(Vec<Type>),

    /// Any type (for gradual typing)
    Any,

    /// Never type (for functions that don't return)
    Never,
}

/// Type environment for type checking
#[derive(Debug, Clone)]
pub struct TypeEnv {
    bindings: HashMap<String, Type>,
    parent: Option<Box<TypeEnv>>,
}

impl TypeEnv {
    pub fn new() -> Self {
        TypeEnv {
            bindings: HashMap::new(),
            parent: None,
        }
    }

    pub fn with_parent(parent: TypeEnv) -> Self {
        TypeEnv {
            bindings: HashMap::new(),
            parent: Some(Box::new(parent)),
        }
    }

    pub fn define(&mut self, name: String, typ: Type) {
        self.bindings.insert(name, typ);
    }

    pub fn lookup(&self, name: &str) -> Option<Type> {
        if let Some(typ) = self.bindings.get(name) {
            Some(typ.clone())
        } else if let Some(ref parent) = self.parent {
            parent.lookup(name)
        } else {
            None
        }
    }
}

impl Default for TypeEnv {
    fn default() -> Self {
        Self::new()
    }
}

/// Marks the result of `validate_csrf` inside its union: `true`, or the
/// response to send instead.
pub(crate) const CSRF_RESPONSE: &str = "std/auth::CsrfResponse";

impl Type {
    /// Check if two types are compatible
    pub fn is_compatible(&self, other: &Type) -> bool {
        match (self, other) {
            (Type::Any, _) | (_, Type::Any) => true,
            (Type::Unit, Type::Unit) => true,
            (Type::Int, Type::Int) => true,
            (Type::Float, Type::Float) => true,
            (Type::Int, Type::Float) | (Type::Float, Type::Int) => true, // Allow numeric coercion
            (Type::Bool, Type::Bool) => true,
            (Type::String, Type::String) => true,
            (Type::Secret, Type::Secret) => true,
            (Type::Array(a), Type::Array(b)) => a.is_compatible(b),
            (Type::Optional(a), Type::Optional(b)) => a.is_compatible(b),
            (
                Type::Map {
                    key_type: k1,
                    value_type: v1,
                },
                Type::Map {
                    key_type: k2,
                    value_type: v2,
                },
            ) => k1.is_compatible(k2) && v1.is_compatible(v2),
            // Code that checked this one with `typeof` or `== true` was right,
            // and types can't follow that. So either half may stand for the
            // whole, also inside a list or a map.
            (Type::Union(types), other) if self.is_csrf_result() => {
                types.iter().any(|t| t.is_compatible(other))
            }
            // A union VALUE is compatible with a target only if ALL members fit
            (Type::Union(types), other) => types.iter().all(|t| t.is_compatible(other)),
            // A concrete value is compatible with a union TARGET if it matches ANY member
            (other, Type::Union(types)) => types.iter().any(|t| other.is_compatible(t)),
            (Type::Named(a), Type::Named(b)) => a == b,
            (
                Type::Generic {
                    name: name_a,
                    args: args_a,
                },
                Type::Generic {
                    name: name_b,
                    args: args_b,
                },
            ) => {
                name_a == name_b
                    && args_a.len() == args_b.len()
                    && args_a
                        .iter()
                        .zip(args_b.iter())
                        .all(|(a, b)| a.is_compatible(b))
            }
            (Type::Tuple(a), Type::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.is_compatible(y))
            }
            (
                Type::Function {
                    params: p1,
                    return_type: r1,
                    ..
                },
                Type::Function {
                    params: p2,
                    return_type: r2,
                    ..
                },
            ) => {
                p1.len() == p2.len()
                    && p1.iter().zip(p2.iter()).all(|(x, y)| x.is_compatible(y))
                    && r1.is_compatible(r2)
            }
            _ => false,
        }
    }

    /// The result of `validate_csrf`. An app's own `Bool | Map` is not one.
    pub(crate) fn is_csrf_result(&self) -> bool {
        matches!(self, Type::Union(types) if types.iter().any(Type::is_csrf_marker))
    }

    fn is_csrf_marker(&self) -> bool {
        matches!(self, Type::Named(name) if name == CSRF_RESPONSE)
    }

    /// Get a human-readable name for the type
    pub fn name(&self) -> String {
        match self {
            Type::Unit => "()".to_string(),
            Type::Int => "Int".to_string(),
            Type::Float => "Float".to_string(),
            Type::Bool => "Bool".to_string(),
            Type::String => "String".to_string(),
            Type::Secret => "Secret".to_string(),
            Type::Array(inner) => format!("[{}]", inner.name()),
            Type::Tuple(types) => {
                let names: Vec<_> = types.iter().map(|t| t.name()).collect();
                format!("({})", names.join(", "))
            }
            Type::Function {
                params,
                return_type,
                ..
            } => {
                let param_names: Vec<_> = params.iter().map(|t| t.name()).collect();
                format!("({}) -> {}", param_names.join(", "), return_type.name())
            }
            Type::Named(name) => name.clone(),
            Type::Generic { name, args } => {
                let arg_names: Vec<_> = args.iter().map(|t| t.name()).collect();
                format!("{}<{}>", name, arg_names.join(", "))
            }
            Type::Optional(inner) => format!("{}?", inner.name()),
            Type::Map {
                key_type,
                value_type,
            } => {
                format!("Map<{}, {}>", key_type.name(), value_type.name())
            }
            Type::Union(types) => {
                let shown = types.iter().filter(|t| !t.is_csrf_marker());
                let names: Vec<_> = shown.map(|t| t.name()).collect();
                names.join(" | ")
            }
            Type::Any => "Any".to_string(),
            Type::Never => "Never".to_string(),
        }
    }
}

/// Subtract a type from another (for flow-sensitive narrowing).
/// `subtract_type(Optional<T>, Optional<Any>)` → `T` (remove None possibility)
/// `subtract_type(Union(A, B), A)` → `B`
pub fn subtract_type(from: &Type, remove: &Type) -> Type {
    match (from, remove) {
        // Remove None possibility from Optional → inner type
        (Type::Optional(inner), Type::Optional(_)) => (**inner).clone(),
        // Remove a member from a union
        (Type::Union(types), _) => {
            let remaining: Vec<Type> = types
                .iter()
                .filter(|t| !t.is_compatible(remove))
                .cloned()
                .collect();
            match remaining.len() {
                0 => Type::Never,
                1 => remaining.into_iter().next().unwrap(),
                _ => Type::Union(remaining),
            }
        }
        _ => from.clone(),
    }
}

impl std::fmt::Display for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name())
    }
}
