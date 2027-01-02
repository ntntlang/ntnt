//! Equality, ordering and arithmetic use the actual value, not its declared type.
//! In particular `x != None` does not take the value out of `x`. Walk once in
//! evaluation order: inference may skip an export or revisit a function body.
use super::{get_module_signatures, std_module_export_names, Type, TypeContext};
use crate::ast::{BinaryOp, Expression as Expr, ImportItem, Program};
use std::collections::{BTreeSet, HashMap, HashSet};

mod walk;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain(&'static str),
    Option,
    Result,
    ResultOption,
}

#[derive(Clone, Copy)]
enum Function {
    Returns(Kind),
    WithoutDefault(usize),
    Includes,
    Unwrap,
    Secret,
    Ok,
}

#[derive(Clone, Default)]
enum Shape {
    #[default]
    Unknown,
    Opaque,
    Absent,
    Scalar(Kind),
    Array(Option<Kind>),
    Map,
    Function(Function),
    Module(String),
}

#[derive(Clone, Default)]
struct Fact {
    shape: Shape,
    // An immediate copy is a snapshot. A copy made inside a callback still
    // depends on what its captured names mean when the callback runs.
    guards: BTreeSet<usize>,
}

impl Fact {
    fn new(shape: Shape) -> Self {
        Self {
            shape,
            guards: BTreeSet::new(),
        }
    }

    fn plain(name: &'static str) -> Self {
        Self::new(Shape::Scalar(Kind::Plain(name)))
    }

    fn scalar_kind(&self) -> Option<Kind> {
        match self.shape {
            Shape::Absent => Some(Kind::Option),
            Shape::Scalar(kind) => Some(kind),
            _ => None,
        }
    }

    fn kind(&self) -> Option<Kind> {
        match self.shape {
            Shape::Array(_) => Some(Kind::Plain("Array")),
            Shape::Map => Some(Kind::Plain("Map")),
            _ => self.scalar_kind(),
        }
    }

    fn unwrap(mut self) -> Self {
        if matches!(self.shape, Shape::Opaque) {
            return self;
        }
        if matches!(self.shape, Shape::Scalar(Kind::ResultOption)) {
            self.shape = Shape::Scalar(Kind::Option);
            self
        } else {
            Self::default()
        }
    }
}

#[derive(Default)]
struct Scope {
    values: HashMap<String, Fact>,
    captures: HashMap<String, usize>,
    // A callback may assign even a name defined after the callback itself.
    writers: HashSet<String>,
    unknown_exports: bool,
}

struct LoopReads {
    boundary: usize,
    names: HashMap<(usize, String), usize>,
}

struct Finding {
    line: usize,
    message: String,
    hint: &'static str,
    guards: BTreeSet<usize>,
}

#[derive(Default)]
struct Comparisons {
    scopes: Vec<Scope>,
    // Only reads outside the current function or loop need invalidation.
    boundary: usize,
    loops: Vec<LoopReads>,
    changed: Vec<bool>,
    pending: Vec<Finding>,
    operators: HashSet<usize>,
    line: usize,

    returns: HashMap<String, HashMap<String, Kind>>,
    in_string: bool,
    in_template: bool,
}

impl TypeContext {
    pub(super) fn check_comparisons(&mut self, program: &Program) {
        let mut pass = Comparisons::default();
        pass.scopes.push(Scope::default());
        use Function::{Returns, WithoutDefault};
        for (name, function) in [
            ("get_env", Returns(Kind::Option)),
            ("find", Returns(Kind::Option)),
            ("get_key", WithoutDefault(2)),
            ("Some", Returns(Kind::Option)),
            ("Ok", Function::Ok),
            ("Err", Returns(Kind::Result)),
            ("int", Returns(Kind::Result)),
            ("float", Returns(Kind::Result)),
            ("parse_json", Returns(Kind::Result)),
            ("unwrap", Function::Unwrap),
        ] {
            pass.bind(name, Fact::new(Shape::Function(function)));
        }
        pass.bind("None", Fact::new(Shape::Absent));
        pass.statements(&program.statements);
        // Don't reissue the generic mismatch for one of these sites, even if
        // a later write invalidated the type visible at function definition.
        self.wrapped_operands = pass.operators;
        for finding in pass.pending {
            if !finding.guards.iter().any(|&id| pass.changed[id]) {
                self.warning(finding.message, finding.line, Some(finding.hint.into()));
            }
        }
    }
}

impl Comparisons {
    fn bind(&mut self, name: &str, value: Fact) {
        let scope = self.scopes.last_mut().unwrap();
        if let Some(id) = scope.captures.remove(name) {
            self.changed[id] = true;
        }
        scope.values.insert(name.into(), value);
    }

    fn shadow(&mut self, name: &str) {
        self.bind(name, Fact::default());
    }

    fn lookup(&mut self, name: &str) -> Fact {
        let mut guards = Vec::new();
        for (index, scope) in self.scopes.iter_mut().enumerate().rev() {
            if scope.writers.contains(name) {
                break;
            }
            // A nearer scope could acquire this name before a delayed read.
            if index < self.boundary {
                guards.push(*scope.captures.entry(name.into()).or_insert_with(|| {
                    self.changed.push(false);
                    self.changed.len() - 1
                }));
            } else if let Some(active) = self.loops.iter_mut().find(|l| index < l.boundary) {
                guards.push(
                    *active.names.entry((index, name.into())).or_insert_with(|| {
                        self.changed.push(false);
                        self.changed.len() - 1
                    }),
                );
            }
            if let Some(value) = scope.values.get(name) {
                let mut value = value.clone();
                value.guards.extend(guards);
                return value;
            }
            if scope.unknown_exports {
                break;
            }
        }
        Fact::default()
    }

    fn assign(&mut self, mut target: &Expr, rhs: &Fact) {
        let whole = matches!(target, Expr::Identifier(_));
        while let Expr::FieldAccess { object, .. } | Expr::Index { object, .. } = target {
            target = object;
        }
        let Expr::Identifier(name) = target else {
            return;
        };
        for (index, scope) in self.scopes.iter_mut().enumerate().rev() {
            // Keep the common scalar kind across all paths, not the more
            // specific absence fact. An array replacement can change its items.
            if whole && index >= self.boundary && rhs.guards.is_empty() {
                if let (Some(before), Some(kind)) = (scope.values.get_mut(name), rhs.scalar_kind())
                {
                    if before.scalar_kind() == Some(kind) {
                        if !matches!(rhs.shape, Shape::Absent) {
                            before.shape = Shape::Scalar(kind);
                        }
                        break;
                    }
                }
            }
            if let Some(id) = scope.captures.remove(name) {
                self.changed[id] = true;
            }
            for active in &mut self.loops {
                if let Some(id) = active.names.remove(&(index, name.clone())) {
                    self.changed[id] = true;
                }
            }
            if index < self.boundary {
                scope.writers.insert(name.clone());
            }
            if let Some(value) = scope.values.get_mut(name) {
                *value = Fact::default();
                break;
            }
        }
    }

    // Only standard signatures are contracts. A user annotation alone is not
    // evidence of a wrapper. Some gradual signatures describe the payload or
    // omit a function; handle those and arity-dependent defaults explicitly.
    fn export(&self, source: &str, name: &str) -> Shape {
        use Function::{Includes, Returns, WithoutDefault};
        Shape::Function(match (source, name) {
            ("std/collections", "includes" | "has_value") => Includes,
            ("std/collections", "first" | "last") => WithoutDefault(1),
            ("std/collections", "get_key" | "get_index") => WithoutDefault(2),
            ("std/path", "basename" | "dirname" | "extension" | "stem") => Returns(Kind::Option),
            ("std/secrets", "get_secret" | "require_secret") => Function::Secret,
            ("std/kv", "has") => Returns(Kind::Result),
            ("std/http/server", "get_cookie") => Returns(Kind::Option),
            ("std/kv", "get") => Returns(Kind::ResultOption),
            ("std/fs", "read_file" | "file_size")
            | ("std/json" | "std/http/server", "parse_json")
            | ("std/db/postgres", "commit" | "rollback") => Returns(Kind::Result),
            _ => match self
                .returns
                .get(source)
                .and_then(|exports| exports.get(name))
            {
                Some(&kind) => Returns(kind),
                None => return Shape::Unknown,
            },
        })
    }

    fn unknown_exports(&mut self) {
        let depth = self.scopes.len() - 1;
        for active in &self.loops {
            for (&(index, _), &id) in &active.names {
                if index == depth {
                    self.changed[id] = true;
                }
            }
        }
        let scope = &mut self.scopes[depth];
        for (_, id) in scope.captures.drain() {
            self.changed[id] = true;
        }
        scope.values.clear();
        scope.unknown_exports = true;
    }

    fn import(&mut self, source: &str, items: &[ImportItem], alias: Option<&str>, wildcard: bool) {
        if source.starts_with("std/") && !self.returns.contains_key(source) {
            let mut returns = HashMap::new();
            for (name, sig) in get_module_signatures(source) {
                let kind = match sig.return_type {
                    Type::Optional(_) => Kind::Option,
                    Type::Generic { name, args } if name == "Result" => match args.first() {
                        Some(Type::Optional(_)) => Kind::ResultOption,
                        _ => Kind::Result,
                    },
                    _ => continue,
                };
                returns.insert(name, kind);
            }
            self.returns.insert(source.into(), returns);
        }
        if wildcard && items.is_empty() && alias.is_none() {
            let names = std_module_export_names(source);
            if names.is_empty() {
                self.unknown_exports();
            }
            for name in names {
                self.bind(&name, Fact::new(self.export(source, &name)));
            }
        } else if items.is_empty() {
            let name = alias.unwrap_or_else(|| source.rsplit('/').next().unwrap_or(source));
            self.bind(name, Fact::new(Shape::Module(source.into())));
        } else {
            for item in items {
                self.bind(
                    item.alias.as_ref().unwrap_or(&item.name),
                    Fact::new(self.export(source, &item.name)),
                );
            }
        }
    }

    /// What `operand` is, without its arguments or literal contents. `None` is
    /// an item of an array.
    fn origin(operand: Option<&Expr>) -> String {
        match operand {
            None => "each array item is".into(),
            Some(Expr::Identifier(name)) => format!("`{name}` is"),
            Some(Expr::MethodCall { method, .. }) => format!("`{method}()` returns"),
            Some(Expr::Call { function, .. }) => match function.as_ref() {
                Expr::Identifier(name) => format!("`{name}()` returns"),
                _ => "the call returns".into(),
            },
            _ => "the value is".into(),
        }
    }

    /// Report arithmetic or ordering on a value that is still wrapped. It
    /// always stops the program, except that `+` can add it to text.
    fn calculate(&mut self, site: &Expr, a: &Fact, b: &Fact) {
        let Expr::Binary {
            left,
            operator,
            right,
        } = site
        else {
            return;
        };
        let wrapped = |fact: &Fact| match fact.kind() {
            Some(Kind::Option) => Some("an Option"),
            Some(Kind::Result | Kind::ResultOption) => Some("a Result"),
            _ => None,
        };
        let (operand, what, other) = match (wrapped(a), wrapped(b)) {
            (Some(what), _) => (left, what, b),
            (None, Some(what)) => (right, what, a),
            _ => return,
        };
        let may_be_text = matches!(other.kind(), None | Some(Kind::Plain("String" | "value")));
        if self.in_template || (*operator == BinaryOp::Add && may_be_text) {
            return;
        }
        self.operators.insert(std::ptr::from_ref(site) as usize);
        self.pending.push(Finding {
            line: self.line,
            message: format!(
                "'{}' stops with an error here: {} {what}, not the value inside it",
                super::binary_op_str(operator),
                Self::origin(Some(operand))
            ),
            hint: if what == "an Option" {
                "Checking for None doesn't take the value out. Use unwrap(value) after the check, match Some(value), or (value ?? fallback)."
            } else {
                "Checking for Err doesn't take the value out. Use otherwise, unwrap(value) after the check, or match Ok(value)."
            },
            guards: a.guards.iter().chain(&b.guards).copied().collect(),
        });
    }

    fn compare(&mut self, site: &Expr, a: &Fact, b: &Fact) {
        if self.in_string {
            return;
        }
        let (wrapped, plain, first) = match (a.kind(), b.kind()) {
            (Some(Kind::Plain(_)), Some(Kind::Plain(_))) => return,
            (Some(w), Some(Kind::Plain(p))) => (w, p, true),
            (Some(Kind::Plain(p)), Some(w)) => (w, p, false),
            _ => return,
        };
        let (what, hint) = match wrapped {
            Kind::Option => (
                "an Option",
                "Match Some(value) and None, or use (value ?? fallback) before comparing.",
            ),
            Kind::Result => (
                "a Result",
                "Handle Err first with otherwise, or match Ok(value) and Err(error).",
            ),
            Kind::ResultOption => (
                "a Result",
                "Handle Err first with otherwise, then match Some(value) and None.",
            ),
            Kind::Plain(_) => unreachable!(),
        };
        let (action, operand) = match site {
            Expr::Binary {
                left,
                operator,
                right,
            } => {
                // Only an actual absence sentinel is a presence check. A
                // user can bind `None` to a plain value or even a constructor.
                let sentinel = |expr: &Expr, fact: &Fact| {
                    matches!(fact.shape, Shape::Absent)
                        && match expr {
                            Expr::Identifier(name) => name == "None",
                            Expr::EnumVariant { .. } => true,
                            _ => false,
                        }
                };
                if sentinel(left, a) || sentinel(right, b) {
                    return;
                }
                self.operators.insert(std::ptr::from_ref(site) as usize);
                let action = if *operator == BinaryOp::Eq {
                    "'==' is always false here"
                } else {
                    "'!=' is always true here"
                };
                (
                    action,
                    Some(if first { left.as_ref() } else { right.as_ref() }),
                )
            }
            Expr::Match { scrutinee, .. } => ("This arm never matches", Some(scrutinee.as_ref())),
            Expr::Call { arguments, .. } | Expr::MethodCall { arguments, .. } => (
                "includes() is always false here",
                if first { None } else { arguments.last() },
            ),
            _ => return,
        };
        let origin = Self::origin(operand);
        self.pending.push(Finding {
            line: self.line,
            message: format!("{action}: {origin} {what}, which never equals a plain {plain}"),
            hint,
            guards: a.guards.iter().chain(&b.guards).copied().collect(),
        });
    }
}

#[cfg(test)]
#[test]
fn repeated_method_calls_share_one_captured_binding() {
    let source = "fn f() { let a = 1
let b = a.int()
let c = b.int()
return c.int() == 1 }";
    let tokens = crate::lexer::Lexer::new(source).collect();
    let program = crate::parser::Parser::new(tokens).parse().unwrap();
    let mut pass = Comparisons::default();
    pass.scopes.push(Scope::default());
    pass.bind(
        "int",
        Fact::new(Shape::Function(Function::Returns(Kind::Result))),
    );
    pass.statements(&program.statements);
    assert_eq!(pass.pending.len(), 1);
    assert_eq!(pass.pending[0].guards.len(), 1);
}
