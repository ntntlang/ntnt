//! Values that are certainly wrapped in `Some` or `Ok` when the app runs.
//!
//! `Type::Optional` doesn't say so: a map lookup and a function declared
//! `-> String?` give the plain value or `None`. A standard function documented
//! as returning `Option<...>` or `Result<...>` always wraps, so comparing what
//! it returns with plain text can never be true.

use super::TypeContext;
use crate::ast::{Expression, MatchArm, Pattern, UnaryOp};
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
    /// Every function of a standard module, through `import "..." as name`.
    Module(&'static str),
    /// A function that doesn't wrap, and hides any other with its name.
    /// `standard` when that is the standard function of the same name.
    Plain { standard: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Returns {
    wrapper: Wrapper,
    /// `first(list, default)` returns the plain value once it has a default:
    /// it wraps only when called with fewer arguments than this.
    below: Option<usize>,
}

impl Returns {
    fn wraps(self, arguments: usize) -> Option<Wrapper> {
        self.below
            .is_none_or(|below| arguments < below)
            .then_some(self.wrapper)
    }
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

/// What `import { name as local } from module` binds.
pub(super) fn imported(module: &str, name: &str, local: &str) -> Wrapped {
    documented(module, name).unwrap_or(Wrapped::Plain {
        standard: name == local,
    })
}

/// A standard module with functions that wrap.
pub(super) fn module(source: &str) -> Option<Wrapped> {
    DOCUMENTED
        .keys()
        .find(|(module, _)| !module.is_empty() && module == source)
        .map(|(module, _)| Wrapped::Module(module))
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
        if self.has_unseen_names {
            return None;
        }
        // The functions of these modules that need no import and wrap.
        documented("", name).or_else(|| match name {
            "get_env" | "load_env" => documented("std/env", name),
            "parse_json" => documented("std/json", name),
            "get_key" => documented("std/collections", name),
            _ => None,
        })
    }

    /// What calling `name` with this many arguments wraps its answer in.
    fn wrapper_of_call(&self, name: &str, arguments: usize) -> Option<Wrapper> {
        // The app's own function replaces one it imported.
        if self.functions.contains_key(name) {
            return None;
        }
        match self.wrapped_name(name)? {
            Wrapped::Function(f) => f.wraps(arguments),
            _ => None,
        }
    }

    /// Whether `includes` is the standard function here.
    pub(super) fn has_standard_includes(&self) -> bool {
        !self.functions.contains_key("includes")
            && match self.wrapped_name("includes") {
                Some(Wrapped::Plain { standard }) => standard,
                Some(_) => false,
                None => !self.has_unseen_names && self.lookup("includes").is_none(),
            }
    }

    /// `name` got another value, so nothing is known about it any more.
    pub(super) fn forget_wrapped(&mut self, name: &str) {
        for scope in &mut self.wrapped {
            if matches!(scope.get(name), Some(Wrapped::Value(_))) {
                scope.remove(name);
            }
        }
    }

    /// How `expr` is wrapped, and what to call it in a message.
    pub(super) fn wrapper_of(&self, expr: &Expression) -> Option<(Wrapper, String)> {
        let call = |name: &String, arguments: usize| {
            let wrapper = self.wrapper_of_call(name, arguments)?;
            Some((wrapper, format!("{name}()")))
        };
        match expr {
            Expression::Identifier(name) => match self.wrapped_name(name)? {
                Wrapped::Value(wrapper) => Some((wrapper, name.clone())),
                _ => None,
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
            } => match object.as_ref() {
                Expression::Identifier(alias) if self.is_module_alias(alias) => {
                    let Some(Wrapped::Module(module)) = self.wrapped_name(alias) else {
                        return None;
                    };
                    let Some(Wrapped::Function(f)) = documented(module, method) else {
                        return None;
                    };
                    let wrapper = f.wraps(arguments.len())?;
                    Some((wrapper, format!("{alias}.{method}()")))
                }
                _ => call(method, arguments.len() + 1),
            },
            _ => None,
        }
    }

    /// The wrapped side of a comparison whose other side is written out. The
    /// type of anything else doesn't say whether it is wrapped: `first([1])`
    /// counts as an Int.
    pub(super) fn wrapped_against_plain(
        &self,
        left: &Expression,
        right: &Expression,
    ) -> Option<(Wrapper, String, &'static str)> {
        [(left, right), (right, left)]
            .into_iter()
            .find_map(|(expr, other)| {
                let (wrapper, name) = self.wrapper_of(expr)?;
                Some((wrapper, name, written_out(other)?))
            })
    }

    /// `includes(["a", "b"], get_env("MODE"))`
    pub(super) fn check_includes(&mut self, list: &Expression, sought: &Expression) {
        let Expression::Array(items) = list else {
            return;
        };
        let Some(plain) = items.first().and_then(written_out) else {
            return;
        };
        if !self.has_standard_includes() || !items.iter().all(|item| written_out(item).is_some()) {
            return;
        }
        if let Some((wrapper, name)) = self.wrapper_of(sought) {
            let line = self.line_in_statement("includes", "(");
            let found = (wrapper, name, plain);
            self.warn_unequal("includes() is always false here", line, found);
        }
    }

    pub(super) fn warn_unequal(
        &mut self,
        what: &str,
        line: usize,
        (wrapper, name, plain): (Wrapper, String, &'static str),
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
        let message =
            format!("{what}: `{name}` {returns} {kind}, which never equals a plain {plain}");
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
                    empty(plain)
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
            Pattern::Literal(value) => written_out(value),
            _ => None,
        });
        if let Some(plain) = literal {
            let line = self.line_in_statement("match", "{");
            self.warn_unequal("This arm never matches", line, (wrapper, name, plain));
        }
    }
}

/// The type of a value written out in the code, which is never wrapped.
fn written_out(expr: &Expression) -> Option<&'static str> {
    Some(match expr {
        Expression::String(_) | Expression::InterpolatedString(_) => "String",
        Expression::Integer(_) => "Int",
        Expression::Float(_) => "Float",
        Expression::Bool(_) => "Bool",
        Expression::Array(_) => "Array",
        Expression::MapLiteral(_) => "Map",
        Expression::Unary {
            operator: UnaryOp::Neg,
            operand,
        } => match written_out(operand)? {
            number @ ("Int" | "Float") => number,
            _ => return None,
        },
        _ => return None,
    })
}

fn empty(plain: &str) -> &'static str {
    match plain {
        "Int" => "0",
        "Float" => "0.0",
        "Bool" => "false",
        "Array" => "[]",
        "Map" => "map {}",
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
