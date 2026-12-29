//! Values that are certainly wrapped in `Some` or `Ok` when the app runs.
//!
//! `Type::Optional` doesn't say so: a map lookup and a function declared
//! `-> String?` give the plain value or `None`. A standard function documented
//! as returning `Option<...>` or `Result<...>` always wraps, so comparing what
//! it returns with plain text can never be true.

use super::TypeContext;
use crate::ast::{Expression, MatchArm, Pattern};
use crate::types::Type;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wrapper {
    Option,
    Result,
}

/// What a name in scope is known to be.
#[derive(Debug, Clone, Copy)]
pub(super) enum Wrapped {
    /// A variable holding a wrapped value.
    Value(Wrapper),
    /// A standard function that returns one.
    Function(Returns),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Returns {
    wrapper: Wrapper,
    /// `first(list, default)` returns the plain value once it has a default:
    /// it wraps only when called with fewer arguments than this.
    below: Option<usize>,
}

/// Standard functions that wrap what they return, by module and name. Global
/// functions have an empty module.
static DOCUMENTED: LazyLock<HashMap<(String, String), Returns>> = LazyLock::new(|| {
    #[derive(serde::Deserialize)]
    struct Entry {
        name: String,
        module: Option<String>,
        signature: Option<String>,
    }
    let entries: Vec<Entry> =
        serde_json::from_str(crate::DOC_DATA).expect("the built-in documentation is valid JSON");
    entries
        .into_iter()
        .filter_map(|entry| {
            let returns = returns(entry.signature.as_deref()?)?;
            let module = entry.module.filter(|m| m.starts_with("std/"));
            Some(((module.unwrap_or_default(), entry.name), returns))
        })
        .collect()
});

fn returns(signature: &str) -> Option<Returns> {
    // A function with several forms is left alone.
    let (params, result) = signature.rsplit_once(") -> ")?;
    if params.contains(") -> ") {
        return None;
    }
    let wrapper = if result.starts_with("Option<") {
        Wrapper::Option
    } else if result.starts_with("Result<") {
        Wrapper::Result
    } else {
        return None;
    };
    let below = match result.strip_suffix(" | Any") {
        None => None,
        Some(_) => Some(params.split(", ").position(|p| p.starts_with("default?"))? + 1),
    };
    Some(Returns { wrapper, below })
}

pub(super) fn documented(module: &str, name: &str) -> Option<Wrapped> {
    DOCUMENTED
        .get(&(module.to_string(), name.to_string()))
        .map(|returns| Wrapped::Function(*returns))
}

/// Every wrapping function of a module, for `import * from`.
pub(super) fn documented_in(module: &str) -> impl Iterator<Item = (&'static str, Wrapped)> + '_ {
    DOCUMENTED
        .iter()
        .filter(move |((of, _), _)| of == module)
        .map(|((_, name), returns)| (name.as_str(), Wrapped::Function(*returns)))
}

impl TypeContext {
    fn wrapped_name(&self, name: &str) -> Option<Wrapped> {
        for (scope, wrapped) in self.scopes.iter().zip(&self.wrapped).rev() {
            if let Some(known) = wrapped.get(name) {
                return Some(*known);
            }
            if scope.contains_key(name) {
                return None;
            }
        }
        if self.functions.contains_key(name) {
            return None;
        }
        documented("", name)
    }

    /// How `expr` is wrapped, and what to call it in a message.
    pub(super) fn wrapper_of(&self, expr: &Expression) -> Option<(Wrapper, String)> {
        let call = |name: &String, arguments: usize| match self.wrapped_name(name)? {
            Wrapped::Function(f) if f.below.is_none_or(|below| arguments < below) => {
                Some((f.wrapper, format!("{name}()")))
            }
            _ => None,
        };
        match expr {
            Expression::Identifier(name) => match self.wrapped_name(name)? {
                Wrapped::Value(wrapper) => Some((wrapper, name.clone())),
                Wrapped::Function(_) => None,
            },
            Expression::Call {
                function,
                arguments,
            } => match function.as_ref() {
                Expression::Identifier(name) => call(name, arguments.len()),
                _ => None,
            },
            Expression::MethodCall {
                object,
                method,
                arguments,
            } if !matches!(object.as_ref(), Expression::Identifier(name) if self.is_module_alias(name)) => {
                call(method, arguments.len() + 1)
            }
            _ => None,
        }
    }

    /// The wrapped side of a comparison whose other side is plain.
    pub(super) fn wrapped_against_plain(
        &self,
        left: (&Expression, &Type),
        right: (&Expression, &Type),
    ) -> Option<(Wrapper, String, Type)> {
        [(left, right), (right, left)]
            .into_iter()
            .find_map(|((expr, _), (_, other))| {
                let (wrapper, name) = self.wrapper_of(expr)?;
                is_plain(other).then(|| (wrapper, name, other.clone()))
            })
    }

    pub(super) fn warn_unequal(
        &mut self,
        what: &str,
        line: usize,
        (wrapper, name, plain): (Wrapper, String, Type),
    ) {
        let kind = match wrapper {
            Wrapper::Option => "an Option",
            Wrapper::Result => "a Result",
        };
        let returns = if name.ends_with("()") {
            "returns"
        } else {
            "is"
        };
        let message = format!(
            "{what}: `{name}` {returns} {kind}, which never equals a plain {}",
            plain.name()
        );
        // The last expression of a block can be checked more than once.
        let known = |d: &super::TypeDiagnostic| d.line == line && d.message == message;
        if self.diagnostics.iter().any(known) {
            return;
        }
        self.warning(
            message,
            line,
            Some(match wrapper {
                Wrapper::Option => format!(
                    "Compare the value inside it, e.g. `({name} ?? {}) == ...`",
                    empty(&plain)
                ),
                Wrapper::Result => {
                    "Take the value out first, e.g. `let value = ... otherwise { return ... }`"
                        .to_string()
                }
            }),
        );
    }

    /// `match get_env("MODE") { "worker" => ... }`
    pub(super) fn check_match_on_wrapped(&mut self, scrutinee: &Expression, arms: &[MatchArm]) {
        let Some((wrapper, name)) = self.wrapper_of(scrutinee) else {
            return;
        };
        let literal = arms.iter().find_map(|arm| match &arm.pattern {
            Pattern::Literal(value) => Some(value.clone()),
            _ => None,
        });
        if let Some(literal) = literal {
            let plain = self.infer_expression(&literal);
            if is_plain(&plain) {
                let line = self.find_line_near("match ");
                self.warn_unequal("This arm never matches", line, (wrapper, name, plain));
            }
        }
    }
}

fn is_plain(ty: &Type) -> bool {
    matches!(
        ty,
        Type::String | Type::Int | Type::Float | Type::Bool | Type::Array(_) | Type::Map { .. }
    )
}

fn empty(ty: &Type) -> &'static str {
    match ty {
        Type::Int => "0",
        Type::Float => "0.0",
        Type::Bool => "false",
        Type::Array(_) => "[]",
        Type::Map { .. } => "map {}",
        _ => "\"\"",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_says_when_a_function_wraps() {
        let wraps = |wrapper, below| Some(Returns { wrapper, below });
        for (signature, expected) in [
            (
                "get_env(name: String) -> Option<String>",
                wraps(Wrapper::Option, None),
            ),
            (
                "read_file(path: String) -> Result<String, String>",
                wraps(Wrapper::Result, None),
            ),
            (
                "get_key(m: Map, key: String, default?: Any) -> Option<Any> | Any",
                wraps(Wrapper::Option, Some(3)),
            ),
            ("len(x: String | Array | Map) -> Int", None),
            ("parallel(fns: Array<Function>) -> Array | Err", None),
            ("pop(arr: Array) -> Array<[Array, Option<Any>]>", None),
            (
                "f(a: Int) -> Result<Int, String>\nf(a: Int, b: Int) -> Int",
                None,
            ),
        ] {
            assert_eq!(returns(signature), expected, "{signature}");
        }
    }

    #[test]
    fn the_documentation_covers_the_common_functions() {
        for (module, name) in [
            ("std/env", "get_env"),
            ("std/fs", "read_file"),
            ("std/kv", "get"),
            ("std/collections", "first"),
            ("std/http/server", "get_cookie"),
            ("", "int"),
            ("", "find"),
        ] {
            assert!(documented(module, name).is_some(), "{module} {name}");
        }
        assert!(documented("", "get").is_none(), "the route builtin");
    }
}
