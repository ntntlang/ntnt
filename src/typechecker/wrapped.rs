//! Values that are certainly wrapped in `Some` or `Ok` when the app runs.
//!
//! `Type::Optional` doesn't say so: a map lookup and a function declared
//! `-> String?` give the plain value or `None`. A standard function documented
//! as returning `Option<...>` or `Result<...>` always wraps, so comparing what
//! it returns with plain text can never be true.

use super::TypeContext;
use crate::ast::{Expression, MatchArm, Pattern, UnaryOp};
use crate::types::Type;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Wrapper {
    Option,
    Result,
}

/// What a name in scope is known to be.
#[derive(Debug, Clone, Copy)]
pub(super) enum Wrapped {
    /// A variable holding a wrapped value, and how many functions deep it is.
    Value(Wrapper, usize),
    /// A standard function that returns one.
    Function(Returns),
    /// Every function of a standard module, through `import "..." as name`.
    Module(&'static str),
    /// The standard `includes`.
    Includes,
    /// A function that doesn't wrap, and hides any other with its name.
    Plain,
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

/// What `import { name } from module` binds, under any name.
pub(super) fn imported(module: &str, name: &str) -> Wrapped {
    match (module, name) {
        ("std/collections", "includes") => Wrapped::Includes,
        _ => documented(module, name).unwrap_or(Wrapped::Plain),
    }
}

/// A standard module with functions that wrap.
pub(super) fn module(source: &str) -> Option<Wrapped> {
    DOCUMENTED
        .keys()
        .find(|(module, _)| !module.is_empty() && module == source)
        .map(|(module, _)| Wrapped::Module(module))
}

/// Every wrapping function of a module, for `import * from`.
pub(super) fn documented_in(module: &str) -> impl Iterator<Item = (&'static str, Wrapped)> + '_ {
    DOCUMENTED
        .iter()
        .filter(move |((of, _), _)| of == module)
        .map(|((_, name), returns)| (name.as_str(), Wrapped::Function(*returns)))
}

/// Names that get another value somewhere, by `name = ...` without `let`, and
/// names that `let` declares more than once. A function or a loop can run such
/// a line before one above it, so the place doesn't matter. Text and comments
/// may add names, which only means fewer warnings.
pub(super) fn changing_names(source: &str) -> (HashSet<String>, HashSet<String>) {
    let (mut assigned, mut redeclared) = (HashSet::new(), HashSet::new());
    let mut declared = HashSet::new();
    for line in source.lines() {
        for (at, _) in line.match_indices('=') {
            let before = &line[..at];
            if line[at + 1..].starts_with(['=', '>']) || before.ends_with(['=', '!', '<', '>']) {
                continue;
            }
            let before = before
                .trim_end_matches(['+', '-', '*', '/', '%'])
                .trim_end();
            let start = before
                .rfind(|c: char| !c.is_alphanumeric() && c != '_')
                .map_or(0, |at| {
                    at + before[at..].chars().next().map_or(1, char::len_utf8)
                });
            let name = &before[start..];
            let word = before[..start].split_whitespace().next_back();
            if name.is_empty() {
                continue;
            } else if !matches!(word, Some("let" | "mut")) {
                assigned.insert(name.to_string());
            } else if !declared.insert(name.to_string()) {
                redeclared.insert(name.to_string());
            }
        }
    }
    (assigned, redeclared)
}

impl TypeContext {
    fn wrapped_name(&self, name: &str) -> Option<Wrapped> {
        if self.assigned.contains(name) {
            return None;
        }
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

    /// Whether `name` is the standard `includes` here.
    fn is_standard_includes(&self, name: &str) -> bool {
        !self.functions.contains_key(name)
            && !self.assigned.contains(name)
            && match self.wrapped_name(name) {
                Some(known) => matches!(known, Wrapped::Includes),
                None => name == "includes" && !self.has_unseen_names && self.lookup(name).is_none(),
            }
    }

    /// The list and the value of a call to the standard `includes`, in any form.
    fn includes_call<'a>(&self, call: &'a Expression) -> Option<(&'a Expression, &'a Expression)> {
        match call {
            Expression::Call {
                function,
                arguments,
            } => match (function.as_ref(), &arguments[..]) {
                (Expression::Identifier(name), [list, sought])
                    if self.is_standard_includes(name) =>
                {
                    Some((list, sought))
                }
                _ => None,
            },
            Expression::MethodCall {
                object,
                method,
                arguments,
            } => match (object.as_ref(), &arguments[..]) {
                (Expression::Identifier(alias), [list, sought]) if self.is_module_alias(alias) => {
                    let of = self.wrapped_name(alias);
                    let standard = method == "includes"
                        && matches!(of, Some(Wrapped::Module("std/collections")));
                    standard.then_some((list, sought))
                }
                (list, [sought]) if self.is_standard_includes(method) => Some((list, sought)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Everything was imported from a file we can't see. It may replace what was
    /// imported before it, but not the variables.
    pub(super) fn forget_imports(&mut self) {
        self.has_unseen_names = true;
        for scope in &mut self.wrapped {
            scope.retain(|_, known| matches!(known, Wrapped::Value(..)));
        }
    }

    /// Whether `value.name()` calls the function `name`. On a map or a module it
    /// calls what the field `name` holds.
    fn takes_functions_as_methods(&self, value: &Expression) -> bool {
        match value {
            Expression::Identifier(name) => matches!(
                self.lookup(name),
                Some(Type::Array(_) | Type::String | Type::Int | Type::Float | Type::Bool)
            ),
            _ => written_out(value).is_some_and(|plain| plain != "Map"),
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
                // A function sees the variable as it is when the function runs.
                Wrapped::Value(_, depth)
                    if self.function_depth > depth && self.redeclared.contains(name) =>
                {
                    None
                }
                Wrapped::Value(wrapper, _) => Some((wrapper, name.clone())),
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
                value if self.takes_functions_as_methods(value) => {
                    call(method, arguments.len() + 1)
                }
                _ => None,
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

    /// `includes(["a", "b"], get_env("MODE"))` compares each item with `==`.
    pub(super) fn check_includes(&mut self, call: &Expression) {
        let Some((Expression::Array(items), sought)) = self.includes_call(call) else {
            return;
        };
        let Some(plain) = items.first().and_then(written_out) else {
            return;
        };
        if !items.iter().all(|item| written_out(item).is_some()) {
            return;
        }
        if let Some((wrapper, name)) = self.wrapper_of(sought) {
            let line = self.line_in_statement(&super::expr_search_hint(call), "(");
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
    fn finds_the_names_that_get_another_value() {
        let source = "let a = 1\nlet mut b = 2\nb = 3\nif c == 4 { d += 1 }\nfn(x) => x\ne != 5\nf<=6\ngé = 7\nmap { \"h\": 1 }\n    i=8";
        let (assigned, _) = changing_names(source);
        let mut names: Vec<_> = assigned.into_iter().collect();
        names.sort_unstable();
        assert_eq!(names, ["b", "d", "gé", "i"]);
        let (assigned, redeclared) = changing_names("let a = 1\nlet a = a + 1\nlet mut c = 1");
        assert!(assigned.is_empty());
        assert_eq!(redeclared, HashSet::from(["a".to_string()]));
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
