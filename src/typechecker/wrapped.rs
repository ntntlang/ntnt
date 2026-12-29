//! Values that are certainly wrapped in `Some` or `Ok` when the app runs.
//!
//! `Type::Optional` doesn't say so: a map lookup and a function declared
//! `-> String?` give the plain value or `None`. A standard function documented
//! as returning `Option<...>` or `Result<...>` always wraps, so comparing what
//! it returns with plain text can never be true.

use super::TypeContext;
use crate::ast::{Expression, MatchArm, Pattern, Program, UnaryOp};
use crate::types::Type;
use serde_json::Value as Json;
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

/// The standard functions by module and name, and how they wrap what they
/// return, if they do. Global functions have an empty module.
static DOCUMENTED: LazyLock<HashMap<(String, String), Option<Returns>>> = LazyLock::new(|| {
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
        .map(|entry| {
            let returns = entry.signature.as_deref().and_then(returns);
            let module = entry.module.filter(|m| m.starts_with("std/"));
            ((module.unwrap_or_default(), entry.name), returns)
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
        .copied()
        .flatten()
        .map(Wrapped::Function)
}

/// What `import { name } from module` binds, under any name.
pub(super) fn imported(module: &str, name: &str) -> Wrapped {
    match (module, name) {
        ("std/collections", "includes") => Wrapped::Includes,
        _ => documented(module, name).unwrap_or(Wrapped::Plain),
    }
}

/// A standard module.
pub(super) fn module(source: &str) -> Option<Wrapped> {
    DOCUMENTED
        .keys()
        .find(|(module, _)| !module.is_empty() && module == source)
        .map(|(module, _)| Wrapped::Module(module))
}

/// What `import * from module` binds.
pub(super) fn exported_by(module: &str) -> impl Iterator<Item = (&'static str, Wrapped)> + '_ {
    DOCUMENTED
        .keys()
        .filter(move |(of, _)| !of.is_empty() && of == module)
        .map(|(of, name)| (name.as_str(), imported(of, name)))
}

/// How often each name of a file is declared by `let` or an import, or
/// [`CHANGES`] when it is assigned to or a function has it. A function or a loop
/// can run such a line before one above it, so the place doesn't matter.
pub(super) fn declared_names(program: &Program) -> HashMap<String, usize> {
    let mut names = HashMap::new();
    // As JSON, so that no kind of statement or expression can be forgotten.
    if let Ok(program) = serde_json::to_value(program) {
        count_names(&program, &mut names);
    }
    names
}

/// A name that is something else at some point.
const CHANGES: usize = usize::MAX;

fn declare(names: &mut HashMap<String, usize>, name: &str, times: usize) {
    let count = names.entry(name.to_string()).or_insert(0);
    *count = count.saturating_add(times);
}

fn count_names(node: &Json, names: &mut HashMap<String, usize>) {
    match node {
        Json::Array(items) => items.iter().for_each(|item| count_names(item, names)),
        Json::Object(fields) => {
            for (kind, node) in fields {
                match kind.as_str() {
                    "Assign" => {
                        // Also `module.get_env = ...`, which replaces a function.
                        let target = &node["target"];
                        let name = target["Identifier"]
                            .as_str()
                            .or(target["FieldAccess"]["object"]["Identifier"].as_str());
                        if let Some(name) = name {
                            declare(names, name, CHANGES);
                        }
                    }
                    "Function" => {
                        if let Some(name) = node["name"].as_str() {
                            declare(names, name, CHANGES);
                        }
                    }
                    "Let" if node["pattern"].is_null() => {
                        if let Some(name) = node["name"].as_str() {
                            declare(names, name, 1);
                        }
                    }
                    "Let" => each_text(&node["pattern"], &mut |name| declare(names, name, 1)),
                    "Import" => {
                        if let Some(module) = node["alias"].as_str() {
                            declare(names, module, 1);
                        }
                        for item in node["items"].as_array().into_iter().flatten() {
                            let name = item["alias"].as_str().or(item["name"].as_str());
                            declare(names, name.unwrap_or_default(), 1);
                        }
                        if node["wildcard"] == true {
                            let source = node["source"].as_str().unwrap_or("");
                            for (name, _) in exported_by(source) {
                                declare(names, name, 1);
                            }
                            // A file of the app can have any name, and replaces
                            // what was declared above it.
                            if !source.starts_with("std/") {
                                names.values_mut().for_each(|n| *n = n.saturating_add(1));
                            }
                        }
                    }
                    _ => {}
                }
            }
            fields.values().for_each(|node| count_names(node, names));
        }
        _ => {}
    }
}

/// Every text in a pattern: the names it binds, and some it doesn't, which only
/// means fewer warnings.
fn each_text(node: &Json, found: &mut impl FnMut(&str)) {
    match node {
        Json::String(text) => found(text),
        Json::Array(items) => items.iter().for_each(|item| each_text(item, found)),
        Json::Object(fields) => fields.values().for_each(|item| each_text(item, found)),
        _ => {}
    }
}

impl TypeContext {
    fn wrapped_name(&self, name: &str) -> Option<Wrapped> {
        let declared = self.declared_names.get(name).copied().unwrap_or(0);
        if declared == CHANGES {
            return None;
        }
        for (scope, wrapped) in self.scopes.iter().zip(&self.wrapped).rev() {
            if let Some(known) = wrapped.get(name) {
                let depth = match known {
                    Wrapped::Value(_, depth) => *depth,
                    _ => 0,
                };
                // A function sees the name as it is when the function runs.
                let settled = declared < 2 || self.function_depth <= depth;
                return settled.then_some(*known);
            }
            if scope.contains_key(name) {
                return None;
            }
        }
        if self.has_unseen_names || declared > 0 {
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
            && match self.wrapped_name(name) {
                Some(known) => matches!(known, Wrapped::Includes),
                None => {
                    name == "includes"
                        && !self.has_unseen_names
                        && !self.declared_names.contains_key(name)
                        && self.lookup(name).is_none()
                }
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

    /// Everything was imported from a file we can't see. It may replace any name
    /// from before it, variables included.
    pub(super) fn forget_imports(&mut self) {
        self.has_unseen_names = true;
        self.wrapped.iter_mut().for_each(HashMap::clear);
    }

    /// Whether `value.name()` certainly calls the function `name`. On a module it
    /// calls the module's own.
    fn takes_functions_as_methods(&self, value: &Expression) -> bool {
        match value {
            Expression::Identifier(name) => matches!(
                self.lookup(name),
                Some(
                    Type::Array(_)
                        | Type::Map { .. }
                        | Type::String
                        | Type::Int
                        | Type::Float
                        | Type::Bool
                )
            ),
            _ => written_out(value).is_some(),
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
    fn counts_what_can_change_a_name() {
        let source = r#"import { get_env as env, trim } from "std/env"
let a = 1
let mut b = 2
b
    = 3
let c: String = "d = 1"
fn f(x) {
    fn nested() { let c = 1 }
    if x == 4 { e = e + 1 }
    let [g, h] = x
}
let s = """{{i = 2}}"""
"#;
        let tokens = crate::lexer::Lexer::new(source).collect();
        let program = crate::parser::Parser::new(tokens).parse().unwrap();
        let names = declared_names(&program);
        let count = |name: &str| names.get(name).copied().unwrap_or(0);
        for name in ["b", "e", "f", "nested"] {
            assert_eq!(count(name), CHANGES, "{name}");
        }
        for name in ["env", "trim", "a", "g", "h", "s"] {
            assert_eq!(count(name), 1, "{name}");
        }
        assert_eq!(count("c"), 2);
        for name in ["d", "x", "get_env"] {
            assert_eq!(count(name), 0, "{name}");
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
