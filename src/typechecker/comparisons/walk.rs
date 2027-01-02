//! The pass never infers a user function's return type or changes type-checker bindings.
use super::{Comparisons, Fact, Function, Kind, LoopReads, Scope, Shape};
use crate::ast::{
    BinaryOp, Block, Contract, Expression as Expr, Parameter, Pattern, ServerDirective,
    ServerGroup, ServerRoute, Statement as Stmt, StringPart, TemplatePart, UnaryOp,
};

impl Comparisons {
    fn scoped(&mut self, delayed: bool, visit: impl FnOnce(&mut Self)) {
        let boundary = self.boundary;
        if delayed {
            self.boundary = self.scopes.len();
        }
        self.scopes.push(Scope::default());
        visit(self);
        self.scopes.pop();
        self.boundary = boundary;
    }

    fn repeated(&mut self, condition: Option<&Expr>, visit: impl FnOnce(&mut Self)) {
        self.loops.push(LoopReads {
            boundary: self.scopes.len(),
            names: Default::default(),
        });
        // A while condition is repeated but runs before the body scope exists.
        if let Some(test) = condition {
            self.value(test);
        }
        self.scoped(false, visit);
        self.loops.pop();
    }

    fn bind_pattern(&mut self, pattern: &Pattern) {
        let mut names = Vec::new();
        crate::interpreter::pattern_binding_names(pattern, &mut names);
        for name in names {
            self.shadow(&name);
        }
    }

    fn function(&mut self, params: &[Parameter], contract: Option<&Contract>, body: &Block) {
        self.scoped(true, |pass| {
            for param in params {
                if let Some(default) = &param.default {
                    pass.value(default);
                }
                if let Some(pattern) = &param.pattern {
                    pass.bind_pattern(pattern);
                } else {
                    pass.shadow(&param.name);
                }
            }
            let line = pass.line;
            if let Some(contract) = contract {
                for c in &contract.requires {
                    pass.line = c.line;
                    pass.value(&c.expression);
                }
                // An early return can bypass a later declaration. Only use
                // bindings that remain valid from entry through exit.
                pass.scoped(true, |exit| {
                    exit.shadow("result");
                    for c in &contract.ensures {
                        exit.line = c.line;
                        exit.value(&c.expression);
                    }
                });
                pass.line = line;
            }
            pass.statements(&body.statements);
            // run_callee writes the return value into the captured scope.
            pass.shadow("result");
        });
    }

    pub(super) fn statements(&mut self, statements: &[Stmt]) {
        let previous = self.line;
        for stmt in statements {
            let mut inner = stmt;
            self.line = previous;
            loop {
                match inner {
                    Stmt::Located { line, stmt, .. } => {
                        self.line = *line;
                        inner = stmt;
                    }
                    Stmt::Export {
                        statement: Some(stmt),
                        ..
                    }
                    | Stmt::Intent { target: stmt, .. } => inner = stmt,
                    _ => break,
                }
            }
            match inner {
                Stmt::Defer(expr) => self.scoped(true, |pass| {
                    pass.value(expr);
                }),
                Stmt::Expression(expr) => {
                    self.value(expr);
                }
                Stmt::Let {
                    name,
                    value,
                    otherwise,
                    pattern,
                    ..
                } => {
                    let mut fact = value.as_ref().map(|v| self.value(v)).unwrap_or_default();
                    if let Some(fallback) = otherwise {
                        self.fallback(fallback);
                        fact = fact.unwrap();
                    }
                    if let Some(p) = pattern {
                        self.bind_pattern(p);
                    } else {
                        self.bind(name, fact);
                    }
                }
                Stmt::Return { value, otherwise } => {
                    if let Some(value) = value {
                        self.value(value);
                    }
                    if let Some(fallback) = otherwise {
                        self.fallback(fallback);
                    }
                }
                Stmt::Function {
                    name,
                    params,
                    contract,
                    body,
                    ..
                } => {
                    self.shadow(name);
                    self.function(params, contract.as_ref(), body);
                }
                Stmt::Import {
                    items,
                    source,
                    alias,
                    wildcard,
                    ..
                } => self.import(source, items, alias.as_deref(), *wildcard),
                Stmt::Enum { variants, .. } => {
                    for variant in variants {
                        self.shadow(&variant.name);
                    }
                }
                Stmt::If {
                    condition,
                    then_branch,
                    else_branch,
                } => {
                    self.value(condition);
                    self.block(then_branch);
                    if let Some(block) = else_branch {
                        self.block(block);
                    }
                }
                Stmt::While { condition, body } => {
                    self.repeated(Some(condition), |pass| pass.statements(&body.statements))
                }
                Stmt::Loop { body } => {
                    self.repeated(None, |pass| pass.statements(&body.statements))
                }
                Stmt::ForIn {
                    variable,
                    pattern,
                    iterable,
                    body,
                } => {
                    self.value(iterable);
                    self.repeated(None, |pass| {
                        if let Some(p) = pattern {
                            pass.bind_pattern(p);
                        } else {
                            pass.shadow(variable);
                        }
                        pass.statements(&body.statements);
                    });
                }
                Stmt::Job {
                    options,
                    perform_params,
                    perform_contract,
                    perform_body,
                    on_failure,
                    ..
                } => {
                    for (_, option) in options {
                        self.value(option);
                    }
                    self.function(perform_params, perform_contract.as_ref(), perform_body);
                    if let Some((params, body)) = on_failure {
                        self.scoped(true, |pass| {
                            // The worker also binds these when the parameters have other names.
                            pass.shadow("attempt");
                            pass.shadow("error");
                            for param in params {
                                pass.shadow(&param.name);
                            }
                            pass.statements(&body.statements);
                        });
                    }
                }
                Stmt::Server {
                    port,
                    directives,
                    routes,
                    groups,
                } => {
                    for directive in directives {
                        if let ServerDirective::Cors(e) | ServerDirective::Middleware(e) = directive
                        {
                            self.value(e);
                        }
                    }
                    self.routes(routes, groups);
                    self.value(port);
                }
                Stmt::Impl {
                    methods,
                    invariants,
                    ..
                } => {
                    // Invariants inherit the construction site's bindings, not
                    // the impl's. Still visit writes that can affect outer names.
                    self.scoped(true, |pass| {
                        pass.unknown_exports();
                        for expr in invariants {
                            pass.value(expr);
                        }
                    });
                    self.statements(methods);
                }
                Stmt::Module { body, .. } => self.statements(body),
                Stmt::Struct { .. }
                | Stmt::TypeAlias { .. }
                | Stmt::Trait { .. }
                | Stmt::Use { .. }
                | Stmt::Break
                | Stmt::Continue
                | Stmt::Export { .. }
                | Stmt::Intent { .. }
                | Stmt::Located { .. } => {}
            }
        }
        self.line = previous;
    }

    fn routes(&mut self, routes: &[ServerRoute], groups: &[ServerGroup]) {
        for route in routes {
            self.value(&route.handler);
        }
        for group in groups {
            for expr in &group.middleware {
                self.value(expr);
            }
            self.routes(&group.routes, &group.groups);
        }
    }

    fn fallback(&mut self, block: &Block) {
        self.scoped(false, |pass| {
            pass.shadow("err");
            pass.statements(&block.statements);
        });
    }

    fn block(&mut self, block: &Block) {
        self.scoped(false, |pass| pass.statements(&block.statements));
    }

    fn template(&mut self, parts: &[TemplatePart]) {
        for part in parts {
            match part {
                TemplatePart::Literal(_)
                | TemplatePart::Partial {
                    data_expr: None, ..
                } => {}
                TemplatePart::Expr(e)
                | TemplatePart::RawExpr(e)
                | TemplatePart::Partial {
                    data_expr: Some(e), ..
                } => {
                    self.value(e);
                }
                TemplatePart::FilteredExpr { expr, filters }
                | TemplatePart::RawFilteredExpr { expr, filters } => {
                    self.value(expr);
                    for filter in filters {
                        for arg in &filter.args {
                            self.value(arg);
                        }
                    }
                }
                TemplatePart::IfBlock {
                    condition,
                    then_parts,
                    elif_chains,
                    else_parts,
                } => {
                    self.value(condition);
                    self.template(then_parts);
                    for (test, body) in elif_chains {
                        self.value(test);
                        self.template(body);
                    }
                    self.template(else_parts);
                }
                TemplatePart::ForLoop {
                    var,
                    iterable,
                    body,
                    empty_body,
                } => {
                    self.value(iterable);
                    self.repeated(None, |pass| {
                        pass.shadow(var);
                        pass.template(body);
                    });
                    self.template(empty_body);
                }
            }
        }
    }

    fn array(&mut self, elements: &[Expr]) -> Fact {
        use Kind::*;
        let mut common = None;
        let mut guards = std::collections::BTreeSet::new();
        let mut opaque = false;
        for (i, element) in elements.iter().enumerate() {
            let item = self.value(element);
            opaque |= matches!(item.shape, Shape::Opaque);
            let next = match item.kind() {
                Some(ResultOption) => Some(Result),
                other => other,
            };
            if i == 0 {
                common = next;
            } else if common != next {
                common = match (common, next) {
                    (Some(Plain(_)), Some(Plain(_))) => Some(Plain("value")),
                    _ => None,
                };
            }
            if common.is_some() {
                guards.extend(item.guards);
            }
        }
        if opaque {
            return Fact::new(Shape::Opaque);
        }
        Fact {
            shape: Shape::Array(common),
            guards,
        }
    }

    fn apply(&mut self, call: &Expr, target: Fact, args: &[Fact]) -> Fact {
        let Fact {
            shape: Shape::Function(fun),
            mut guards,
        } = target
        else {
            return Fact::default();
        };
        // Binary operators reject opaque Secrets, even nested in containers.
        if matches!(fun, Function::Secret) || args.iter().any(|a| matches!(a.shape, Shape::Opaque))
        {
            return Fact::new(Shape::Opaque);
        }
        let kind = match (fun, args) {
            (Function::Returns(kind), _) => kind,
            (Function::Ok, [arg])
                if arg.scalar_kind() == Some(Kind::Option) && arg.guards.is_empty() =>
            {
                Kind::ResultOption
            }
            (Function::Ok, _) => Kind::Result,
            (Function::WithoutDefault(n), _) if args.len() == n => Kind::Option,
            (Function::Unwrap, [arg]) => {
                let mut payload = arg.clone().unwrap();
                payload.guards.extend(guards);
                return payload;
            }
            (Function::Includes, [array, needle]) => {
                if let Shape::Array(Some(item)) = array.shape {
                    guards.extend(&array.guards);
                    self.compare(
                        call,
                        &Fact {
                            shape: Shape::Scalar(item),
                            guards,
                        },
                        needle,
                    );
                }
                return Fact::default();
            }
            _ => return Fact::default(),
        };
        Fact {
            shape: Shape::Scalar(kind),
            guards,
        }
    }

    fn value(&mut self, expr: &Expr) -> Fact {
        match expr {
            Expr::Identifier(name) => return self.lookup(name),
            Expr::String(_) => return Fact::plain("String"),
            Expr::Bool(_) => return Fact::plain("Bool"),
            Expr::Integer(_) => return Fact::plain("Int"),
            Expr::Float(_) => return Fact::plain("Float"),
            Expr::Unit => {}
            Expr::Array(elements) => return self.array(elements),
            Expr::MapLiteral(pairs) => {
                let mut shape = Shape::Map;
                for (key, value) in pairs {
                    self.value(key);
                    if matches!(self.value(value).shape, Shape::Opaque) {
                        shape = Shape::Opaque;
                    }
                }
                return Fact::new(shape);
            }
            Expr::Binary {
                left,
                operator,
                right,
            } => {
                let a = self.value(left);
                let b = self.value(right);
                if matches!(operator, BinaryOp::Eq | BinaryOp::Ne) {
                    self.compare(expr, &a, &b);
                } else if matches!(
                    operator,
                    BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
                ) && a.kind() == Some(Kind::Plain("Int"))
                    && b.kind() == a.kind()
                {
                    return Fact::plain("Int");
                } else if !matches!(
                    operator,
                    BinaryOp::And | BinaryOp::Or | BinaryOp::NullCoalesce
                ) {
                    self.calculate(expr, &a, &b);
                }
            }
            Expr::Unary { operator, operand } => {
                let inner = self.value(operand);
                if matches!(operator, UnaryOp::Neg)
                    && matches!(inner.shape, Shape::Scalar(Kind::Plain("Int" | "Float")))
                {
                    return inner;
                }
            }
            Expr::Call {
                function,
                arguments,
            } => {
                // These calls run before ordinary function lookup, even if
                // an import happens to use the same local name.
                if let (Expr::Identifier(name), [arg]) = (function.as_ref(), arguments.as_slice()) {
                    match name.as_str() {
                        "libs" | "jobs" => {
                            self.value(arg);
                            self.unknown_exports();
                            return Fact::default();
                        }
                        "old" => {
                            self.value(arg);
                            return Fact::default();
                        }
                        _ => {}
                    }
                }
                let target = self.value(function);
                let args: Vec<_> = arguments.iter().map(|a| self.value(a)).collect();
                return self.apply(expr, target, &args);
            }
            Expr::MethodCall {
                object,
                method,
                arguments,
            } => {
                let receiver = self.value(object);
                let mut args = Vec::with_capacity(arguments.len() + 1);
                let target = match &receiver.shape {
                    Shape::Module(source) => Some(Fact {
                        shape: self.export(source, method),
                        guards: receiver.guards,
                    }),
                    Shape::Unknown => Some(Fact::default()),
                    _ => {
                        args.push(receiver);
                        None
                    }
                };
                args.extend(arguments.iter().map(|a| self.value(a)));
                // A module selects its field before arguments. Ordinary dot
                // syntax looks up the free function after evaluating them.
                let target = target.unwrap_or_else(|| {
                    let mut free = self.lookup(method);
                    // Choosing free dispatch also relies on the receiver
                    // remaining a non-module until the callback runs.
                    free.guards.extend(&args[0].guards);
                    free
                });
                return self.apply(expr, target, &args);
            }
            Expr::FieldAccess { object, .. } => {
                self.value(object);
            }
            Expr::Index { object, index } => {
                self.value(object);
                self.value(index);
            }
            Expr::Range { start, end, .. } => {
                self.value(start);
                self.value(end);
            }
            // Even without linting string contents, an embedded assignment
            // can invalidate a comparison in the following statement.
            Expr::InterpolatedString(parts) => {
                let prev = std::mem::replace(&mut self.in_string, true);
                for part in parts {
                    if let StringPart::Expr(expr) = part {
                        self.value(expr);
                    }
                }
                self.in_string = prev;
                return Fact::plain("String");
            }
            Expr::TemplateString(parts) => {
                let string = std::mem::replace(&mut self.in_string, true);
                let template = std::mem::replace(&mut self.in_template, true);
                self.template(parts);
                self.in_string = string;
                self.in_template = template;
                return Fact::plain("String");
            }
            Expr::StructLiteral { fields, .. } => {
                for (_, field) in fields {
                    self.value(field);
                }
            }
            Expr::EnumVariant {
                enum_name,
                variant,
                arguments,
            } => {
                let args: Vec<_> = arguments.iter().map(|arg| self.value(arg)).collect();
                let constructor = match (enum_name.as_str(), variant.as_str()) {
                    ("Option", "None") if args.is_empty() => return Fact::new(Shape::Absent),
                    ("Option", "Some") => Function::Returns(Kind::Option),
                    ("Result", "Ok") => Function::Ok,
                    ("Result", "Err") => Function::Returns(Kind::Result),
                    _ => return Fact::default(),
                };
                return self.apply(expr, Fact::new(Shape::Function(constructor)), &args);
            }
            Expr::Block(block) => self.block(block),
            Expr::Lambda { params, body } => self.function(params, None, body),
            Expr::IfExpr {
                condition,
                then_branch,
                else_branch,
            } => {
                self.value(condition);
                self.value(then_branch);
                self.value(else_branch);
            }
            Expr::Match { scrutinee, arms } => {
                let value = self.value(scrutinee);
                for arm in arms {
                    if let Pattern::Literal(lit) = &arm.pattern {
                        let pattern = self.value(lit);
                        self.compare(expr, &value, &pattern);
                    }
                    self.scoped(false, |pass| {
                        pass.bind_pattern(&arm.pattern);
                        if let Some(guard) = &arm.guard {
                            pass.value(guard);
                        }
                        pass.value(&arm.body);
                    });
                }
            }
            Expr::Assign { target, value } => {
                let rhs = self.value(value);
                self.value(target);
                self.assign(target, &rhs);
            }
            Expr::Await(inner) => {
                self.value(inner);
            }
            Expr::Try(inner) => return self.value(inner).unwrap(),
            Expr::TryCatch { body } => {
                self.block(body);
                return Fact::new(Shape::Scalar(Kind::Result));
            }
        }
        Fact::default()
    }
}
