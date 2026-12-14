//! CI runs this like any other integration test. Check test syntax on every
//! platform, including cfg-disabled branches, without executing the fixtures.
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use syn::parse::Parser;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Item, Meta};

const MIN_SECONDS: f64 = 60.0;
type Sites = BTreeMap<String, Vec<usize>>;

fn test_only(attrs: &[Attribute]) -> bool {
    fn requires_test(meta: &Meta) -> bool {
        if meta.path().is_ident("test") {
            return true;
        }
        if let Meta::List(list) = meta {
            if list.path.is_ident("all") {
                return list
                    .parse_args_with(
                        syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated,
                    )
                    .is_ok_and(|args| args.iter().any(requires_test));
            }
        }
        false
    }
    attrs.iter().any(|a| {
        a.path().segments.last().is_some_and(|s| s.ident == "test")
            || (a.path().is_ident("cfg") && a.parse_args::<Meta>().is_ok_and(|m| requires_test(&m)))
    })
}

#[derive(Default, Clone)]
struct Bindings {
    durations: BTreeMap<String, f64>,
    elapsed: BTreeSet<String>,
}

impl Bindings {
    fn seconds(&self, expr: &Expr) -> Option<f64> {
        match expr {
            Expr::Paren(p) => self.seconds(&p.expr),
            Expr::Reference(r) => self.seconds(&r.expr),
            Expr::Path(p)
                if p.path.segments.last()?.ident == "ZERO"
                    && p.path.segments.iter().any(|s| s.ident == "Duration") =>
            {
                Some(0.0)
            }
            Expr::Path(p) => self
                .durations
                .get(&p.path.get_ident()?.to_string())
                .copied(),
            Expr::Call(call) => {
                let Expr::Path(path) = call.func.as_ref() else {
                    return None;
                };
                let arg = call.args.first()?;
                let name = path.path.segments.last()?.ident.to_string();
                if name == "Some" {
                    return self.seconds(arg);
                }
                if !path.path.segments.iter().any(|s| s.ident == "Duration") {
                    return None;
                }
                let Expr::Lit(lit) = arg else { return None };
                let n: f64 = match &lit.lit {
                    syn::Lit::Int(i) => i.base10_parse().ok()?,
                    syn::Lit::Float(f) => f.base10_parse().ok()?,
                    _ => return None,
                };
                match name.as_str() {
                    "from_secs" | "from_secs_f32" | "from_secs_f64" => Some(n),
                    "new" => {
                        let Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Int(ns),
                            ..
                        }) = call.args.get(1)?
                        else {
                            return None;
                        };
                        Some(n + f64::from(ns.base10_parse::<u32>().ok()?) / 1e9)
                    }
                    "from_millis" => Some(n / 1e3),
                    "from_micros" => Some(n / 1e6),
                    "from_nanos" => Some(n / 1e9),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn measures_time(&self, tokens: TokenStream) -> bool {
        let mut tokens = tokens.into_iter().peekable();
        while let Some(token) = tokens.next() {
            match token {
                TokenTree::Ident(i) if self.elapsed.contains(&i.to_string()) => return true,
                TokenTree::Ident(i)
                    if i == "elapsed"
                        && matches!(tokens.peek(), Some(TokenTree::Group(g)) if g.delimiter()==Delimiter::Parenthesis) =>
                {
                    return true
                }
                TokenTree::Group(g) if self.measures_time(g.stream()) => return true,
                _ => (),
            }
        }
        false
    }

    fn bind(&mut self, name: &str, expr: &Expr) {
        if let Some(seconds) = self.seconds(expr) {
            self.durations.insert(name.to_owned(), seconds);
        } else {
            self.durations.remove(name);
        }
        // A clock used to guard a polling loop does not make its result a duration.
        if !matches!(
            expr,
            Expr::Loop(_) | Expr::Closure(_) | Expr::Block(_) | Expr::Async(_)
        ) && self.measures_time(expr.to_token_stream())
        {
            self.elapsed.insert(name.to_owned());
        } else {
            self.elapsed.remove(name);
        }
    }
}

struct Body<'a> {
    sites: &'a mut Sites,
    scope: String,
    bindings: Bindings,
    paused: bool,
}

impl Body<'_> {
    fn flag(&mut self, line: usize, rule: &str, detail: impl std::fmt::Display) {
        let key = format!("{} | {rule} {detail}", self.scope).replace(['\n', '\r'], " ");
        self.sites.entry(key).or_default().push(line);
    }

    fn call(
        &mut self,
        name: &syn::Ident,
        tokio_timer: bool,
        args: &syn::punctuated::Punctuated<Expr, syn::Token![,]>,
    ) {
        let line = name.span().start().line;
        let call = name.to_string();
        if self.paused && tokio_timer && matches!(call.as_str(), "sleep" | "timeout") {
            return;
        }
        if call == "sleep" {
            self.flag(line, "sleep", args.to_token_stream());
        } else if call == "timeout" || call.ends_with("_timeout") {
            for arg in args {
                if let Some(s) = self.bindings.seconds(arg).filter(|s| *s < MIN_SECONDS) {
                    self.flag(line, &call, format_args!("{s}s"));
                }
            }
        }
    }

    // syn leaves macro bodies opaque. Walk their delimited tokens as well, so
    // select! and nested assertions cannot hide waits. Strings are single tokens.
    fn macro_tokens(&mut self, stream: TokenStream) {
        let tokens: Vec<_> = stream.into_iter().collect();
        for (i, t) in tokens.iter().enumerate() {
            let TokenTree::Group(group) = t else { continue };
            // A select! arm can be ordinary Rust even when the surrounding
            // macro isn't. Visit a parsed block once with its own bindings.
            if group.delimiter() == Delimiter::Brace
                && !matches!(tokens[..i].last(), Some(TokenTree::Punct(p)) if p.as_char() == '!')
            {
                if let Ok(block) = syn::parse2::<syn::Block>(t.clone().into()) {
                    self.visit_block(&block);
                    continue;
                }
            }
            self.macro_tokens(group.stream());
            let (name, assertion, prefix) = match &tokens[..i] {
                [.., TokenTree::Ident(n), TokenTree::Punct(mark)] if mark.as_char() == '!' => {
                    (n, true, &[][..])
                }
                [prefix @ .., TokenTree::Ident(n)]
                    if group.delimiter() == Delimiter::Parenthesis =>
                {
                    (n, false, prefix)
                }
                _ => continue,
            };
            let call = name.to_string();
            if !assertion && call != "sleep" && !call.ends_with("timeout") {
                continue;
            }
            let count = match call.as_str() {
                "assert" | "debug_assert" | "assert_matches" => 1,
                "assert_eq" | "assert_ne" | "debug_assert_eq" | "debug_assert_ne" => 2,
                _ if assertion => continue,
                _ => 0,
            };
            let parser = syn::punctuated::Punctuated::<Expr, syn::Token![,]>::parse_terminated;
            let Ok(args) = parser.parse2(group.stream()) else {
                continue;
            };
            if assertion {
                // Diagnostic arguments may report elapsed time without asserting on it.
                let operands: TokenStream = args
                    .iter()
                    .take(count)
                    .map(ToTokens::to_token_stream)
                    .collect();
                if self.bindings.measures_time(operands.clone()) {
                    self.flag(name.span().start().line, "elapsed assertion", operands);
                }
            } else {
                let tokio_timer = matches!(prefix, [.., TokenTree::Ident(t), TokenTree::Punct(_), TokenTree::Punct(_)] if t == "time");
                self.call(name, tokio_timer, &args);
            }
        }
    }
}

fn binding_name(pat: &syn::Pat) -> Option<String> {
    match pat {
        syn::Pat::Type(ty) => binding_name(&ty.pat),
        syn::Pat::Ident(p) => Some(p.ident.to_string()),
        _ => None,
    }
}

impl<'ast> Visit<'ast> for Body<'_> {
    fn visit_block(&mut self, block: &'ast syn::Block) {
        let saved = self.bindings.clone();
        visit::visit_block(self, block);
        self.bindings = saved;
    }
    fn visit_expr_block(&mut self, block: &'ast syn::ExprBlock) {
        // A break can skip a labeled block's final assignment. Inspect its
        // contents without exporting the last value as unconditional.
        if block.label.is_some() {
            return visit::visit_expr_block(self, block);
        }
        // Plain blocks, including initializers, can update outer bindings.
        // Restore only the names shadowed by declarations.
        let mut shadows = Vec::new();
        for inner in &block.block.stmts {
            let name = match inner {
                syn::Stmt::Local(local) => binding_name(&local.pat),
                syn::Stmt::Item(Item::Const(c)) => Some(c.ident.to_string()),
                _ => None,
            };
            if let Some(name) = name {
                shadows.push((
                    self.bindings.durations.get(&name).copied(),
                    self.bindings.elapsed.contains(&name),
                    name,
                ));
            }
            self.visit_stmt(inner);
        }
        for (duration, elapsed, name) in shadows.into_iter().rev() {
            self.bindings.durations.remove(&name);
            self.bindings.elapsed.remove(&name);
            if let Some(d) = duration {
                self.bindings.durations.insert(name.clone(), d);
            }
            if elapsed {
                self.bindings.elapsed.insert(name);
            }
        }
    }
    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        // Defining a closure does not execute it, even for an unbraced body.
        let saved = self.bindings.clone();
        for name in closure.inputs.iter().filter_map(binding_name) {
            self.bindings.durations.remove(&name);
            self.bindings.elapsed.remove(&name);
        }
        visit::visit_expr_closure(self, closure);
        self.bindings = saved;
    }
    fn visit_local(&mut self, local: &'ast syn::Local) {
        visit::visit_local(self, local);
        if let (Some(name), Some(init)) = (binding_name(&local.pat), &local.init) {
            self.bindings.bind(&name, &init.expr);
        }
    }
    fn visit_item_const(&mut self, c: &'ast syn::ItemConst) {
        self.bindings.bind(&c.ident.to_string(), &c.expr);
    }
    fn visit_expr_assign(&mut self, expr: &'ast syn::ExprAssign) {
        visit::visit_expr_assign(self, expr);
        if let Expr::Path(p) = &*expr.left {
            if let Some(name) = p.path.get_ident() {
                self.bindings.bind(&name.to_string(), &expr.right);
            }
        }
    }
    fn visit_expr_binary(&mut self, expr: &'ast syn::ExprBinary) {
        let is_now = |expr: &Expr| {
            let Expr::Call(call) = expr else { return false };
            let Expr::Path(path) = call.func.as_ref() else {
                return false;
            };
            let mut segments = path.path.segments.iter().rev();
            let instant = segments.next().is_some_and(|s| s.ident == "now")
                && segments.next().is_some_and(|s| s.ident == "Instant");
            let virtual_time = self.paused
                && segments.next().is_some_and(|s| s.ident == "time")
                && segments.next().is_some_and(|s| s.ident == "tokio");
            instant && !virtual_time
        };
        if matches!(expr.op, syn::BinOp::Add(_)) && is_now(&expr.left) {
            if let Some(s) = self
                .bindings
                .seconds(&expr.right)
                .filter(|s| *s < MIN_SECONDS)
            {
                self.flag(
                    expr.op.span().start().line,
                    "deadline",
                    format_args!("{s}s"),
                );
            }
        }
        visit::visit_expr_binary(self, expr);
    }
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(path) = call.func.as_ref() {
            let mut segments = path.path.segments.iter().rev();
            if let Some(name) = segments.next() {
                self.call(
                    &name.ident,
                    segments.next().is_some_and(|s| s.ident == "time"),
                    &call.args,
                );
            }
        }
        visit::visit_expr_call(self, call);
    }
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.call(&call.method, false, &call.args);
        visit::visit_expr_method_call(self, call);
    }
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.macro_tokens(mac.to_token_stream());
    }
}

fn module_path(scope: &str, child: &Path, attrs: &[Attribute], inline: bool) -> PathBuf {
    for attr in attrs.iter().filter(|a| a.path().is_ident("path")) {
        if let Meta::NameValue(n) = &attr.meta {
            if let Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &n.value
            {
                // At file scope #[path] is relative to the containing file;
                // inside inline modules it follows their module directory.
                let base = if scope.contains("::") {
                    child
                } else {
                    Path::new(scope)
                };
                return base.parent().unwrap().join(s.value());
            }
        }
    }
    if inline {
        return child.to_owned();
    }
    let flat = child.with_extension("rs");
    if flat.is_file() {
        flat
    } else {
        child.join("mod.rs")
    }
}

// Follow Rust's file modules so a #[cfg(test)] on the declaration covers
// helpers in the entire subtree, not just functions named `test_*`.
#[derive(Default)]
struct Scan {
    sites: Sites,
    files: BTreeMap<PathBuf, bool>,
}

impl Scan {
    fn file(&mut self, path: &Path, test: bool) {
        // Shared fixtures may also be imported through #[path = "../tests/..."].
        let absolute = path
            .canonicalize()
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let root = Path::new(".").canonicalize().unwrap();
        let path = absolute
            .strip_prefix(root)
            .expect("module outside checkout");
        let test = test || path.starts_with("tests");
        match self.files.get(path) {
            Some(true) => return,
            Some(false) if !test => return,
            Some(false) => {
                // A second import under cfg(test) covers the whole file. Replace
                // earlier inline findings rather than counting them twice.
                let prefix = format!("{}::", path.to_str().unwrap().replace('\\', "/"));
                self.sites.retain(|key, _| !key.starts_with(&prefix));
            }
            None => (),
        }
        self.files.insert(path.to_owned(), test);
        let source =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        self.source(path, &source, test);
    }

    fn source(&mut self, path: &Path, source: &str, test: bool) {
        let file = syn::parse_file(source)
            .unwrap_or_else(|e| panic!("{}:{}: {e}", path.display(), e.span().start().line));
        let scope = path.to_str().unwrap().replace('\\', "/");
        let mut dir = path.parent().unwrap().to_owned();
        let stem = path.file_stem().unwrap().to_str().unwrap();
        if dir != Path::new("tests") && !matches!(stem, "lib" | "main" | "mod" | "build") {
            dir.push(stem);
        }
        self.items(
            &file.items,
            &scope,
            test || test_only(&file.attrs),
            &dir,
            Bindings::default(),
        );
    }

    fn items(&mut self, items: &[Item], scope: &str, test: bool, dir: &Path, mut vars: Bindings) {
        for item in items {
            if let Item::Const(c) = item {
                vars.bind(&c.ident.to_string(), &c.expr);
            }
        }
        for item in items {
            let mut check =
                |name: String, attrs: &[Attribute], block: &syn::Block, enabled: bool| {
                    if enabled || test_only(attrs) {
                        let paused = attrs.iter().any(|a| {
                            a.path().segments.last().is_some_and(|s| s.ident == "test")
                                && a.meta
                                    .to_token_stream()
                                    .to_string()
                                    .contains("start_paused = true")
                        });
                        Body {
                            sites: &mut self.sites,
                            scope: format!("{scope}::{name}"),
                            bindings: vars.clone(),
                            paused,
                        }
                        .visit_block(block);
                    }
                };
            match item {
                Item::Fn(f) => check(f.sig.ident.to_string(), &f.attrs, &f.block, test),
                Item::Trait(tr) => {
                    for it in &tr.items {
                        if let syn::TraitItem::Fn(f) = it {
                            if let Some(block) = &f.default {
                                check(
                                    format!("{}::{}", tr.ident, f.sig.ident),
                                    &f.attrs,
                                    block,
                                    test || test_only(&tr.attrs),
                                );
                            }
                        }
                    }
                }
                Item::Impl(imp) => {
                    for it in &imp.items {
                        if let syn::ImplItem::Fn(f) = it {
                            check(
                                format!("{}::{}", imp.self_ty.to_token_stream(), f.sig.ident),
                                &f.attrs,
                                &f.block,
                                test || test_only(&imp.attrs),
                            );
                        }
                    }
                }
                Item::Mod(m) => {
                    let enabled = test || test_only(&m.attrs);
                    let child = module_path(
                        scope,
                        &dir.join(m.ident.to_string()),
                        &m.attrs,
                        m.content.is_some(),
                    );
                    if let Some((_, inner)) = &m.content {
                        self.items(
                            inner,
                            &format!("{scope}::{}", m.ident),
                            enabled,
                            &child,
                            vars.clone(),
                        );
                    } else {
                        self.file(&child, enabled);
                    }
                }
                _ => (),
            }
        }
    }

    fn integration(&mut self, dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                let name = entry.file_name();
                if name != "target"
                    && name != "node_modules"
                    && !name.to_string_lossy().starts_with('.')
                {
                    self.integration(&path);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                self.file(&path, true);
            }
        }
    }
}

fn findings(path: &str, source: &str) -> Sites {
    let mut scan = Scan::default();
    scan.source(Path::new(path), source, path.starts_with("tests/"));
    scan.sites
}

fn compare(mut sites: Sites, allowed: &str) -> Vec<String> {
    let mut errors = Vec::new();
    // One row pays for one occurrence. Match in source order, so an
    // appended duplicate reports its new location instead of the old one.
    for lines in sites.values_mut() {
        lines.reverse();
    }
    for row in allowed.lines() {
        if sites.get_mut(row).and_then(Vec::pop).is_none() {
            errors.push(format!("remove obsolete allowance: {row}"));
        }
    }
    for (key, lines) in sites {
        for line in lines {
            let (path, detail) = key.split_once("::").unwrap();
            errors.push(format!("{path}:{line}: {detail}"));
        }
    }
    errors
}

#[test]
fn no_new_timing_dependencies() {
    let mut scan = Scan::default();
    for path in ["src/lib.rs", "src/main.rs", "build.rs"] {
        scan.file(Path::new(path), false);
    }
    scan.integration(Path::new("tests"));
    eprintln!(
        "checked {} files, {} timing sites",
        scan.files.len(),
        scan.sites.values().flatten().count()
    );
    let errors = compare(scan.sites, include_str!("fixtures/test-timing.allow"));
    assert!(
        errors.is_empty(),
        "Use an event or a test clock, or a named hang guard of at least 60s. See CONTRIBUTING.md.\n{}",
        errors.join("\n")
    );
}

#[test]
fn detects_test_timing_without_matching_production_or_fixture_text() {
    let sites = findings(
        "src/example.rs",
        r##"
        fn serve() { thread::sleep(delay); }
        #[cfg(not(test))] fn prod() { thread::sleep(delay); }
        #[cfg(all(unix, test))] mod checks {
            fn helper() { std::thread::sleep(delay); }
            #[test] fn bad() {
                // thread::sleep(delay);
                let script = r#"assert!(start.elapsed()); sleep_ms(5)"#;
                assert!(start.elapsed() < limit, "{:?}", start.elapsed());
                rx.recv_timeout(std::time::Duration::from_millis(500));
            }
        }
        #[tokio::test] async fn async_case() {
            tokio::time::sleep(delay).await;
            tokio::time::timeout(Duration::from_secs(1), task).await;
        }
    "##,
    );
    assert_eq!(sites.values().flatten().count(), 5, "{sites:?}");
}
#[test]
fn handles_nested_calls_local_bindings_and_guard_boundaries() {
    let sites = findings(
        "tests/support/probe.rs",
        r#"
        const SHORT: Duration = Duration::from_secs(59);
        fn helper() {
            let budget: Duration = Duration::from_millis(59_999);
            sock.set_read_timeout(Some(budget)).unwrap();
            let until = Instant::now() + SHORT;
            let took = timer.elapsed().as_millis();
            debug_assert_eq!(0, took, "late");
            tokio::select! { _ = tokio::time::sleep(d) => {} }
            tokio::spawn(async move {
                let t = timer.elapsed();
                assert!(t < SHORT);
                tokio::time::timeout_at(Instant::now() + SHORT, work()).await;
            });
        }
    "#,
    );
    assert_eq!(sites.values().flatten().count(), 6, "{sites:?}");
    assert!(findings(
        "tests/safe.rs",
        r#"
        const GUARD: Duration = Duration::from_secs(60);
        fn helper() {
            rx.recv_timeout(GUARD);
            socket.set_read_timeout(Some(Duration::from_millis(60_000)));
            let status = loop { if started.elapsed() > GUARD {break false} };
            assert!(status, "{:?}", started.elapsed());
            let elapsed = 3;
            assert_eq!(elapsed, 3);
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        #[tokio::test(start_paused = true)] async fn virtual_time() {
            tokio::time::sleep(delay).await;
            tokio::time::timeout(Duration::from_secs(1), task).await;
        }
    "#
    )
    .is_empty());
}

#[test]
fn one_allowance_never_exempts_the_rest_of_a_file() {
    let path = "tests/old.rs";
    let old = findings(path, "fn old(){ thread::sleep(d); }");
    let allowed = old.keys().next().unwrap();
    assert!(compare(findings(path, "\n fn old() {thread::sleep( d );}"), allowed).is_empty());
    let added = findings(
        path,
        "fn old(){thread::sleep(d);thread::sleep(d);} fn new(){thread::sleep(d);}",
    );
    assert_eq!(compare(added, allowed).len(), 2);
    assert_eq!(compare(Sites::new(), allowed).len(), 1);
}

#[test]
fn select_branches_track_their_own_bindings() {
    let sites = findings(
        "tests/a.rs",
        r#"
        async fn run() {
            let budget = Duration::from_secs(60);
            tokio::select! {
                _ = f() => {
                    let budget = Duration::from_millis(77);
                    rx.recv_timeout(budget);
                    let took = started.elapsed();
                    assert!(took < budget);
                }
            }
            rx.recv_timeout(budget);
        }
    "#,
    );
    assert_eq!(sites.values().flatten().count(), 2, "{sites:?}");
}

#[test]
fn closure_assignments_do_not_change_the_callers_budget() {
    let sites = findings(
        "tests/a.rs",
        r#"
        fn probe() {
            let mut budget = Duration::from_millis(77);
            let reset = || budget = Duration::from_secs(60);
            drop(reset);
            let receive = |budget: Duration| rx.recv_timeout(budget);
            rx.recv_timeout(budget);
        }
    "#,
    );
    assert_eq!(sites["tests/a.rs::probe | recv_timeout 0.077s"], [7]);
}

#[test]
fn duration_new_accounts_for_nanosecond_carry() {
    let sites = findings(
        "tests/a.rs",
        r#"
        fn probe() {
            rx.recv_timeout(Duration::new(59, 1_000_000_000));
            rx.recv_timeout(Duration::new(0, 1_000_000));
            rx.recv_timeout(Duration::new(0, 2_000_000));
        }
    "#,
    );
    assert_eq!(sites.values().flatten().count(), 2, "{sites:?}");
    assert!(sites.contains_key("tests/a.rs::probe | recv_timeout 0.001s"));
    assert!(sites.contains_key("tests/a.rs::probe | recv_timeout 0.002s"));
}

#[test]
fn straight_line_blocks_keep_outer_writes_but_not_shadows() {
    let sites = findings(
        "tests/a.rs",
        r#"
        fn probe() {
            let mut budget = Duration::from_secs(60);
            { budget = Duration::from_secs(1); }
            { let budget = Duration::from_secs(60); rx.recv_timeout(budget); }
            rx.recv_timeout(budget);
            'setup: {
                if ready { break 'setup; }
                budget = Duration::from_secs(60);
            }
            rx.recv_timeout(budget);
            budget = Duration::from_secs(60);
            let _ = { budget = Duration::from_secs(2); };
            rx.recv_timeout(budget);
        }
    "#,
    );
    assert_eq!(sites["tests/a.rs::probe | recv_timeout 1s"].len(), 2);
    assert_eq!(sites["tests/a.rs::probe | recv_timeout 2s"].len(), 1);
}

#[test]
fn mutable_budgets_follow_assignments() {
    let sites = findings(
        "tests/a.rs",
        r#"
        fn probe() {
            let mut budget = Duration::from_secs(60);
            rx.recv_timeout(budget);
            budget = Duration::from_secs(1);
            rx.recv_timeout(budget);
            budget = Duration::from_secs(60);
            rx.recv_timeout(budget);
        }
    "#,
    );
    assert_eq!(sites.values().flatten().copied().collect::<Vec<_>>(), [6]);
}

#[test]
fn paused_tokio_deadlines_do_not_exempt_wall_time() {
    let sites = findings(
        "tests/a.rs",
        r#"
        #[tokio::test(start_paused = true)] async fn probe() {
            let virtual_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let real_deadline = std::time::Instant::now() + Duration::from_secs(2);
            std::thread::sleep(Duration::from_secs(3));
        }
    "#,
    );
    assert_eq!(sites.len(), 2, "{sites:?}");
    assert!(sites.contains_key("tests/a.rs::probe | deadline 2s"));
}

#[test]
fn default_trait_methods_are_helpers() {
    let sites = findings(
        "tests/a.rs",
        "trait Fixture { fn wait(&self) { std::thread::sleep(delay); } }",
    );
    assert_eq!(sites.len(), 1);
}

#[test]
fn path_attributes_are_relative_to_the_declaring_module() {
    let item: syn::ItemMod = syn::parse_str(r#"#[path = "helper.rs"] mod other;"#).unwrap();
    let child = Path::new("src/example/checks/other");
    assert_eq!(
        module_path("src/example.rs::checks", child, &item.attrs, false),
        Path::new("src/example/checks/helper.rs")
    );
    assert_eq!(
        module_path(
            "src/example.rs",
            Path::new("src/example/other"),
            &item.attrs,
            false
        ),
        Path::new("src/helper.rs")
    );
    let inline: syn::ItemMod = syn::parse_str(r#"#[path = "other"] mod checks {}"#).unwrap();
    assert_eq!(
        module_path("src/lib.rs", Path::new("src/checks"), &inline.attrs, true),
        Path::new("src/other")
    );
}
