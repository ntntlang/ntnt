use super::*;
use crate::source::SourceFile;
use std::path::Path;

fn execute(interpreter: &mut Interpreter, path: &Path) {
    let source = SourceFile::read(path).unwrap();
    interpreter.eval_source(&source.parse().unwrap()).unwrap();
}

fn edit(path: &Path, source: &str) {
    let previous = std::fs::metadata(path).unwrap().modified().unwrap();
    std::fs::write(path, source).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new().set_modified(previous + std::time::Duration::from_secs(2)),
        )
        .unwrap();
}

fn route_app() -> (tempfile::TempDir, Interpreter) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::create_dir(root.join("routes")).unwrap();
    std::fs::write(
        root.join("lib/data.tnt"),
        "let ITEMS = [1, 2, 3]\nfn count() { len(ITEMS) }",
    )
    .unwrap();
    let main = root.join("app.tnt");
    std::fs::write(&main, "fn local() { 1 }\nroutes(\"routes\")").unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(
            root.join(format!("routes/{name}.tnt")),
            "fn get(req) { data.count() }",
        )
        .unwrap();
    }
    let mut interp = Interpreter::new();
    interp.set_main_source_file(main.to_str().unwrap());
    execute(&mut interp, &main);
    interp.server_state.hot_reload = true;
    (dir, interp)
}

fn capture(handler: &Value) -> &Rc<RefCell<Environment>> {
    let Value::Function { closure, .. } = handler else {
        panic!("not a function")
    };
    closure
}

fn call_page(interp: &mut Interpreter, path: &str) -> i64 {
    let handler = interp.server_state.find_route("GET", path).unwrap().0;
    let Value::Int(n) = interp.call_function(handler, vec![Value::Unit]).unwrap() else {
        panic!("not a count")
    };
    n
}

#[test]
fn route_namespace_storage_is_shared_but_assignment_stays_local() {
    let (dir, mut interp) = route_app();
    let owners: Vec<_> = interp
        .server_state
        .routes
        .iter()
        .map(|(_, handler, _)| {
            Environment::resolve_owned(capture(handler), "data")
                .unwrap()
                .0
        })
        .collect();
    assert_eq!(owners.len(), 3);
    assert!(
        owners.iter().all(|env| Rc::ptr_eq(&owners[0], env)),
        "one lib namespace per route set"
    );
    edit(
        &dir.path().join("routes/a.tnt"),
        "fn get(req) { data.count = fn() { 19 }; data.count() }",
    );
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 19);
    assert_eq!(call_page(&mut interp, "/b"), 3);
}

#[test]
fn route_generation_releases_unrooted_scopes_on_every_full_reload() {
    let (dir, mut interp) = route_app();
    let main = dir.path().join("app.tnt");
    for n in 1..=4 {
        let old_main = Rc::downgrade(&interp.environment);
        let routes: Vec<_> = interp
            .server_state
            .routes
            .iter()
            .map(|(_, value, _)| Rc::downgrade(capture(value)))
            .collect();
        let key = dir.path().join("lib/data.tnt").canonicalize().unwrap();
        let module = Rc::downgrade(capture(
            &interp.loaded_modules[key.to_str().unwrap()]["count"],
        ));
        edit(&main, &format!("fn local() {{ {n} }}\nroutes(\"routes\")"));
        assert!(interp.check_and_reload_main_source());
        assert!(old_main.upgrade().is_none(), "main scope {n}");
        assert!(
            routes.iter().all(|weak| weak.upgrade().is_none()),
            "route scopes {n}"
        );
        assert!(module.upgrade().is_none(), "module scope {n}");
        assert_eq!(call_page(&mut interp, "/c"), 3);
    }
}

#[test]
fn route_replacement_collects_old_handlers_but_not_escaped_ones() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let escaped = interp.server_state.find_route("GET", "/a").unwrap().0;
    let old = Rc::downgrade(capture(&escaped));
    let other = Rc::downgrade(capture(
        &interp.server_state.find_route("GET", "/b").unwrap().0,
    ));
    edit(&dir.path().join("routes/a.tnt"), "fn get(req) { 7 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 7);
    assert!(matches!(
        interp.call_function(escaped, vec![Value::Unit]).unwrap(),
        Value::Int(3)
    ));
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 11 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/b"), 11);
    assert!(other.upgrade().is_none());
    assert!(old.upgrade().is_none());
}

#[test]
fn partial_library_edits_do_not_pin_a_route_snapshot_per_page() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let data = dir.path().join("lib/data.tnt");
    let key = data.canonicalize().unwrap();
    for (path, count) in [("/a", 4), ("/b", 5), ("/c", 6)] {
        let previous = Rc::downgrade(capture(
            &interp.loaded_modules[key.to_str().unwrap()]["count"],
        ));
        edit(&data, &format!("fn count() {{ {count} }}"));
        interp.refresh_http_routes("GET", path, &routes);
        assert_eq!(call_page(&mut interp, path), count);
        assert!(
            previous.upgrade().is_none(),
            "other routes retained the old library"
        );
        for page in ["/a", "/b", "/c"] {
            assert_eq!(call_page(&mut interp, page), count);
        }
    }
}

#[test]
fn repeated_helper_edits_reuse_untouched_data_and_keep_writes_local() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let helper = dir.path().join("lib/helper.tnt");
    std::fs::write(&helper, "fn n() { 2 }").unwrap();
    edit(
        &dir.path().join("routes/a.tnt"),
        "fn get(req) { data.count = fn() { 19 }; data.count() + helper.n() }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    let owner = |interp: &Interpreter| {
        let h = interp.server_state.find_route("GET", "/b").unwrap().0;
        Environment::resolve_owned(capture(&h), "data").unwrap().0
    };
    let stable = owner(&interp);
    for n in 3..=5 {
        edit(&helper, &format!("fn n() {{ {n} }}"));
        interp.refresh_http_routes("GET", "/a", &routes);
        assert!(Rc::ptr_eq(&stable, &owner(&interp)));
        assert_eq!(call_page(&mut interp, "/a"), 19 + n);
        assert_eq!(call_page(&mut interp, "/b"), 3);
    }
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 10 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 24);
    assert_eq!(call_page(&mut interp, "/b"), 10);
}

#[test]
fn failed_library_batch_can_publish_all_edits_on_retry() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let extra = dir.path().join("lib/z.tnt");
    std::fs::write(&extra, "fn z() { 1 }").unwrap();
    interp.refresh_http_routes("GET", "/a", &routes);
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 8 }");
    edit(&extra, "fn broken(");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 3);
    // A rescan may reuse cached exports but must not acknowledge the failed batch.
    for mtime in interp.routes_dir_mtimes.values_mut() {
        *mtime = std::time::UNIX_EPOCH;
    }
    assert!(interp.check_and_reload_routes_dir());
    interp
        .load_libs_from_directory(dir.path().join("lib").to_str().unwrap())
        .unwrap();
    edit(&extra, "fn z() { 2 }");
    interp.refresh_http_routes("GET", "/c", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 8);
}

#[test]
fn edited_library_cannot_import_a_deleted_dependency_from_the_cache() {
    let (dir, mut interp) = route_app();
    let lib = dir.path().join("lib");
    let dependent = lib.join("other.tnt");
    std::fs::write(&dependent, "fn read() { 0 }").unwrap();
    assert!(interp.check_and_reload_lib_modules());
    let data = lib.join("data.tnt").canonicalize().unwrap();
    let source = serde_json::to_string(data.to_str().unwrap()).unwrap();
    std::fs::remove_file(data).unwrap();
    edit(
        &dependent,
        &format!("import {{ count }} from {source}\nfn read() {{ count() }}"),
    );
    assert!(!interp.check_and_reload_lib_modules());
    assert_eq!(call_page(&mut interp, "/a"), 3);
    edit(&dependent, "fn read() { 1 }");
    assert!(interp.check_and_reload_lib_modules());
    let (_, handler, _) = &interp.server_state.routes[0];
    assert!(capture(handler).borrow().get("data").is_none());
}

#[test]
fn failed_route_scan_restores_the_shared_library_scope() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let page = dir.path().join("routes/c.tnt");
    edit(&page, "fn broken(");
    for mtime in interp.routes_dir_mtimes.values_mut() {
        *mtime = std::time::UNIX_EPOCH;
    }
    assert!(!interp.check_and_reload_routes_dir());
    assert_eq!(call_page(&mut interp, "/a"), 3);
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 12 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 12);
    assert_eq!(call_page(&mut interp, "/b"), 12);
}

#[test]
fn sibling_route_directories_keep_one_current_library_parent() {
    let (dir, mut interp) = route_app();
    let second = dir.path().join("second");
    std::fs::create_dir(&second).unwrap();
    std::fs::write(second.join("d.tnt"), "fn get(req) { data.count() }").unwrap();
    interp
        .load_file_based_routes(second.to_str().unwrap())
        .unwrap();
    interp
        .load_libs_from_directory(dir.path().join("lib").to_str().unwrap())
        .unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 8 }");
    interp.refresh_http_routes("GET", "/d", &routes);
    assert_eq!(call_page(&mut interp, "/d"), 8);
    assert_eq!(call_page(&mut interp, "/a"), 8);
    let owner = |path| {
        let handler = interp.server_state.find_route("GET", path).unwrap().0;
        Environment::resolve_owned(capture(&handler), "data")
            .unwrap()
            .0
    };
    assert!(Rc::ptr_eq(&owner("/a"), &owner("/d")));
}

#[test]
fn same_named_libraries_in_different_roots_do_not_cross_on_reload() {
    let (dir, mut interp) = route_app();
    let second = dir.path().join("second");
    let pages = second.join("routes");
    let data = second.join("lib/data.tnt");
    std::fs::create_dir_all(&pages).unwrap();
    std::fs::create_dir_all(second.join("lib")).unwrap();
    std::fs::write(&data, "fn count() { 88 }").unwrap();
    std::fs::write(pages.join("d.tnt"), "fn get(req) { data.count() }").unwrap();
    interp
        .load_file_based_routes(pages.to_str().unwrap())
        .unwrap();
    assert_eq!(call_page(&mut interp, "/a"), 3);
    assert_eq!(call_page(&mut interp, "/d"), 88);
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 8 }");
    edit(&pages.join("d.tnt"), "fn get(req) { data.count() + 1 }");
    interp.refresh_http_routes("GET", "/d", &routes);
    assert_eq!(call_page(&mut interp, "/d"), 89);
    assert_eq!(call_page(&mut interp, "/a"), 8);
    std::fs::remove_file(&data).unwrap();
    interp.refresh_http_routes("GET", "/a", &routes);
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 10 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    let handler = interp.server_state.find_route("GET", "/d").unwrap().0;
    assert!(capture(&handler).borrow().get("data").is_none());
    std::fs::write(&data, "fn count() { 99 }").unwrap();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 10);
    assert_eq!(call_page(&mut interp, "/d"), 100);
}

#[test]
fn nested_lib_alias_does_not_replace_an_earlier_routes_builtin() {
    let (dir, mut interp) = route_app();
    let sub = dir.path().join("lib/sub");
    std::fs::create_dir(&sub).unwrap();
    let len = sub.join("len.tnt");
    std::fs::write(&len, "fn size() { 3 }").unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let page = dir.path().join("routes/a.tnt");
    edit(&page, "fn get(req) { len([1, 2]) }");
    interp.refresh_http_routes("GET", "/a", &routes);
    interp
        .load_libs_from_directory(sub.to_str().unwrap())
        .unwrap();
    edit(&len, "fn size() { 4 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 2);
    let handler = interp.server_state.find_route("GET", "/a").unwrap().0;
    let Value::Struct { fields, .. } = capture(&handler).borrow().get("sub/len").unwrap() else {
        panic!("alias missing")
    };
    assert!(matches!(
        interp
            .call_function(fields["size"].clone(), vec![])
            .unwrap(),
        Value::Int(4)
    ));
    std::fs::remove_file(len).unwrap();
    interp.refresh_http_routes("GET", "/c", &routes);
    let current = interp.server_state.find_route("GET", "/a").unwrap().0;
    assert!(capture(&current).borrow().get("sub/len").is_none());
    assert!(!interp
        .lib_modules
        .values()
        .any(|key| key.ends_with("len.tnt")));
    assert_eq!(call_page(&mut interp, "/a"), 2);
}

#[test]
fn rejected_route_keeps_working_library_until_the_file_is_fixed() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let page = dir.path().join("routes/a.tnt");
    edit(&page, "fn broken(");
    edit(&dir.path().join("lib/data.tnt"), "fn replacement() { 12 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 3);
    edit(&page, "fn get(req) { data.replacement() }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 12);
}

#[test]
fn one_source_in_two_registrations_uses_each_registrations_libraries() {
    let dir = tempfile::tempdir().unwrap();
    for (root, count) in [(dir.path().to_owned(), 3), (dir.path().join("routes"), 8)] {
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(
            root.join("lib/data.tnt"),
            format!("fn count() {{ {count} }}"),
        )
        .unwrap();
    }
    let nested = dir.path().join("routes/nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("page.tnt"), "fn get(req) { data.count() }").unwrap();
    let main = dir.path().join("app.tnt");
    std::fs::write(&main, "routes(\"routes\")\nroutes(\"routes/nested\")").unwrap();
    let mut interp = Interpreter::new();
    execute(&mut interp, &main);
    interp.server_state.hot_reload = true;
    assert_eq!(call_page(&mut interp, "/nested/page"), 3);
    assert_eq!(call_page(&mut interp, "/page"), 8);
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&nested.join("page.tnt"), "fn get(req) { data.count() + 1 }");
    for (path, count) in [("/nested/page", 4), ("/page", 9)] {
        interp.refresh_http_routes("GET", path, &routes);
        assert_eq!(call_page(&mut interp, path), count);
    }
}

#[test]
fn file_local_libs_cannot_change_a_sibling_namespace() {
    let (dir, mut interp) = route_app();
    std::fs::create_dir(dir.path().join("extras")).unwrap();
    std::fs::write(dir.path().join("extras/data.tnt"), "fn count() { 33 }").unwrap();
    edit(
        &dir.path().join("routes/a.tnt"),
        "libs(\"../extras\")\nfn get(req) { count() }",
    );
    edit(&dir.path().join("app.tnt"), "routes(\"routes\")");
    assert!(interp.check_and_reload_main_source());
    assert_eq!(call_page(&mut interp, "/a"), 33);
    assert_eq!(call_page(&mut interp, "/b"), 3);
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&dir.path().join("extras/data.tnt"), "fn count() { 44 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 44);
    assert_eq!(call_page(&mut interp, "/b"), 3);
}

#[test]
fn failed_route_setup_keeps_the_prior_namespace() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(
        &dir.path().join("routes/a.tnt"),
        "let n = data.count()\nfn get(req) { n + data.count() }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 6);
    edit(&dir.path().join("lib/data.tnt"), "fn replacement() { 12 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 6);
}

#[test]
fn neighboring_file_cannot_replace_builtin_enum_metadata() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(
        &dir.path().join("routes/a.tnt"),
        "enum Option { Other }\nfn get(req) { 0 }",
    );
    let b = dir.path().join("routes/b.tnt");
    let body = "fn get(req) { match Some(1) { Some(x) => x, None => 0 } }";
    edit(&b, body);
    edit(&dir.path().join("app.tnt"), "routes(\"routes\")");
    assert!(interp.check_and_reload_main_source());
    assert_eq!(call_page(&mut interp, "/b"), 1);
    edit(
        &dir.path().join("routes/a.tnt"),
        "enum Option { Other }\nfn get(req) { 2 }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    edit(&b, body);
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/b"), 1);
}

#[test]
fn library_change_keeps_setup_and_request_on_the_same_generation() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(
        &dir.path().join("routes/a.tnt"),
        "let n = data.count()\nfn get(req) { n + data.count() }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 12 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 24);
}

#[test]
fn file_import_tracks_a_library_cached_by_a_different_route() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("extras")).unwrap();
    let helper = root.join("extras/util.tnt");
    std::fs::write(&helper, "fn n() { 7 }").unwrap();
    edit(
        &root.join("routes/a.tnt"),
        "libs(\"../extras\")\nfn get(req) { n() }",
    );
    edit(
        &root.join("routes/b.tnt"),
        "import { n } from \"../extras/util\"\nfn get(req) { n() }",
    );
    edit(&root.join("app.tnt"), "routes(\"routes\")");
    assert!(interp.check_and_reload_main_source());
    assert_eq!(call_page(&mut interp, "/b"), 7);
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&helper, "fn n() { 8 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/b"), 8);
}

#[test]
fn file_local_libs_track_directory_membership() {
    let (dir, mut interp) = route_app();
    let extras = dir.path().join("extras");
    std::fs::create_dir_all(extras.join("sub")).unwrap();
    let page = dir.path().join("routes/a.tnt");
    edit(
        &page,
        "fn n() { 0 }\nlibs(\"../extras\")\nfn get(req) { n() }",
    );
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 0);
    let helper = extras.join("sub/util.tnt");
    for n in [6, 7] {
        std::fs::write(&helper, format!("fn n() {{ {n} }}")).unwrap();
        interp.refresh_http_routes("GET", "/a", &routes);
        assert_eq!(call_page(&mut interp, "/a"), n);
        std::fs::remove_file(&helper).unwrap();
        interp.refresh_http_routes("GET", "/a", &routes);
        assert_eq!(call_page(&mut interp, "/a"), 0);
    }
}

#[test]
fn removing_a_method_publishes_the_survivors_once() {
    let (dir, mut interp) = route_app();
    let page = dir.path().join("routes/a.tnt");
    edit(
        &page,
        "export let rate_post = \"2/minute\"\nfn get(req) { 1 }\nfn post(req) { 2 }",
    );
    edit(&dir.path().join("app.tnt"), "routes(\"routes\")");
    assert!(interp.check_and_reload_main_source());
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&page, "fn get(req) { 3 }");
    interp.refresh_http_routes("POST", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 3);
    let removed = interp.server_state.find_route("POST", "/a").unwrap().0;
    let Value::Map(resp) = interp.call_function(removed, vec![Value::Unit]).unwrap() else {
        panic!("removed POST still live")
    };
    assert!(matches!(resp.get("status"), Some(Value::Int(404))));
    let old = interp.server_state.find_route("GET", "/a").unwrap().0;
    interp.refresh_http_routes("POST", "/a", &routes);
    let current = interp.server_state.find_route("GET", "/a").unwrap().0;
    assert!(Rc::ptr_eq(capture(&old), capture(&current)));
    edit(
        &page,
        "export let rate_post = \"2/minute\"\nfn get(req) { 4 }\nfn post(req) { 5 }",
    );
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 12 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 4);
    assert!(interp.server_state.find_route("POST", "/a").is_some());
    assert_eq!(
        interp
            .server_state
            .route_rates
            .get(&("POST".into(), "/a".into())),
        Some(&crate::stdlib::rate_limit::RouteRate::parse("2/minute").unwrap())
    );
    assert_eq!(call_page(&mut interp, "/c"), 12);
    edit(&dir.path().join("routes/b.tnt"), "fn get(req) { 6 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/b"), 6);
}

#[test]
fn standalone_route_import_reloads_once_after_a_save() {
    let (dir, mut interp) = route_app();
    let dep = dir.path().join("outside.tnt");
    std::fs::write(&dep, "fn n() { 1 }").unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    for path in ["a", "b"] {
        edit(
            &dir.path().join(format!("routes/{path}.tnt")),
            "import { n } from \"../outside\"\nfn get(req) { n() }",
        );
        interp.refresh_http_routes("GET", &format!("/{path}"), &routes);
    }
    edit(&dep, "fn n() { 9 }");
    for path in ["/b", "/a"] {
        interp.refresh_http_routes("GET", path, &routes);
        assert_eq!(call_page(&mut interp, path), 9);
        let (_, _, index) = interp.server_state.find_route("GET", path).unwrap();
        assert!(!interp.server_state.needs_reload(index));
    }
}

#[test]
fn failed_setup_does_not_cache_exports_without_their_invariants() {
    let (dir, mut interp) = route_app();
    let page = dir.path().join("routes/a.tnt");
    std::fs::write(dir.path().join("counter.tnt"), "struct Counter { value: Int }\nimpl Counter { invariant self.value >= 0 }\nfn bad() { let c = Counter { value: -1 }; c.value }").unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(
        &page,
        "import { bad } from \"../counter\"\nlet n = missing()\nfn get(req) { bad() }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 3);
    edit(
        &page,
        "import { bad } from \"../counter\"\nfn get(req) { bad() }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    let handler = interp.server_state.find_route("GET", "/a").unwrap().0;
    assert!(matches!(
        interp.call_function(handler, vec![Value::Unit]),
        Err(IntentError::ContractViolation { .. })
    ));
}

#[test]
fn imported_helper_checks_the_route_enum_it_receives() {
    let (dir, mut interp) = route_app();
    std::fs::write(
        dir.path().join("classify.tnt"),
        "enum Unrelated { Marker }\nfn classify(v) { match v { Mode::Ready => 7 } }",
    )
    .unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&dir.path().join("routes/a.tnt"), "import { classify } from \"../classify\"\nenum Mode { Ready, Failed }\nfn get(req) { classify(Mode::Ready) }");
    interp.refresh_http_routes("GET", "/a", &routes);
    let handler = interp.server_state.find_route("GET", "/a").unwrap().0;
    let error = interp
        .call_function(handler, vec![Value::Unit])
        .unwrap_err();
    assert!(error.to_string().contains("Failed"), "{error}");
    edit(&dir.path().join("routes/a.tnt"), "import { classify } from \"../classify\"\nenum Mode { Ready, Failed }\nfn get(req) { return fn() { classify(Mode::Ready) } }");
    interp.refresh_http_routes("GET", "/a", &routes);
    let handler = interp.server_state.find_route("GET", "/a").unwrap().0;
    let nested = interp.call_function(handler, vec![Value::Unit]).unwrap();
    assert!(interp
        .call_function(nested, vec![])
        .unwrap_err()
        .to_string()
        .contains("Failed"));
}

#[test]
fn route_module_call_does_not_clone_the_whole_namespace() {
    let (_dir, mut interp) = route_app();
    assert_eq!(call_page(&mut interp, "/b"), 3);
    assert_eq!(interp.fast_path_hits.lib_method, 1);
}

#[test]
fn rejected_setup_preserves_live_enum_metadata() {
    let (dir, mut interp) = route_app();
    let page = dir.path().join("routes/c.tnt");
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(
        &page,
        "enum Mode { Ready }\nfn get(req) { match Mode::Ready { Mode::Ready => 7 } }",
    );
    interp.refresh_http_routes("GET", "/c", &routes);
    assert_eq!(call_page(&mut interp, "/c"), 7);
    edit(
        &page,
        "enum Mode { Other }\nlet n = missing()\nfn get(req) { n }",
    );
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 9 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 9);
    assert_eq!(call_page(&mut interp, "/c"), 7);
}

#[test]
fn cached_route_import_before_sibling_lib_registration_observes_edits() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir_all(root.join("other/lib")).unwrap();
    std::fs::create_dir_all(root.join("other/pages")).unwrap();
    let data = root.join("other/lib/n.tnt");
    std::fs::write(&data, "fn n() { 1 }").unwrap();
    for name in ["a", "b"] {
        edit(
            &root.join(format!("routes/{name}.tnt")),
            "import { n } from \"../other/lib/n\"\nfn get(req) { n() }",
        );
    }
    edit(&root.join("app.tnt"), "routes(\"routes\")");
    assert!(interp.check_and_reload_main_source());
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&data, "fn n() { 12 }");
    // Registration must not acknowledge a save that happened after the import.
    interp
        .load_file_based_routes(root.join("other/pages").to_str().unwrap())
        .unwrap();
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 12);
    assert_eq!(call_page(&mut interp, "/b"), 12);
}

#[test]
fn reloading_a_route_enum_does_not_overwrite_main_or_escaped_handlers() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    let page = root.join("routes/a.tnt");
    edit(
        &page,
        "enum Status { Other }\nfn get(req) { match Status::Other { Status::Other => 5 } }",
    );
    edit(&root.join("app.tnt"), "routes(\"routes\")\nenum Status { Ready, Failed }\nget(\"/direct\", fn(req) { match Status::Ready { Status::Ready => 1, Status::Failed => 0 } })");
    assert!(interp.check_and_reload_main_source());
    assert_eq!(call_page(&mut interp, "/direct"), 1);
    let old = interp.server_state.find_route("GET", "/a").unwrap().0;
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(
        &page,
        "enum Status { New }\nfn get(req) { match Status::New { Status::New => 6 } }",
    );
    edit(&root.join("lib/data.tnt"), "fn count() { 9 }");
    interp.refresh_http_routes("GET", "/direct", &routes);
    assert_eq!(call_page(&mut interp, "/direct"), 1);
    assert_eq!(call_page(&mut interp, "/a"), 6);
    assert!(matches!(
        interp.call_function(old, vec![Value::Unit]).unwrap(),
        Value::Int(5)
    ));
}

#[test]
fn last_method_can_return_without_changing_rate_or_registration_order() {
    let (dir, mut interp) = route_app();
    let page = dir.path().join("routes/a.tnt");
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let size = interp.server_state.route_count();
    edit(&page, "let empty = 1");
    interp.refresh_http_routes("GET", "/a", &routes);
    edit(&page, "fn get(req) { 12 }\nfn post(req) { 3 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 12);
    assert_eq!(interp.server_state.route_count(), size);
    assert!(interp.server_state.find_route("POST", "/a").is_none());
}

#[test]
fn imported_enum_and_invariants_belong_to_their_defining_module() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let module = dir.path().join("helper.tnt");
    let source = "enum Mode { Ready }\nstruct Counter { value: Int }\nimpl Counter { invariant self.value >= 0 }\nfn read() { let c = Counter { value: 0 }; match Mode::Ready { Mode::Ready => c.value } }";
    std::fs::write(&module, source).unwrap();
    for name in ["a", "b"] {
        edit(
            &dir.path().join(format!("routes/{name}.tnt")),
            "import { read } from \"../helper\"\nenum Mode { Other }\nfn get(req) { read() }",
        );
        interp.refresh_http_routes("GET", &format!("/{name}"), &routes);
    }
    assert_eq!(call_page(&mut interp, "/a"), 0);
    edit(
        &module,
        &source
            .replace(">= 0", "> 0")
            .replace("value: 0", "value: 1"),
    );
    edit(&dir.path().join("routes/b.tnt"), "fn bad(");
    interp.refresh_http_routes("GET", "/a", &routes);
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 1);
    assert_eq!(call_page(&mut interp, "/b"), 0);
}

#[test]
fn rejected_batch_drops_nested_imports_and_declarations() {
    let (dir, mut interp) = route_app();
    let lib = dir.path().join("lib");
    std::fs::write(lib.join("a.tnt"), "import { n } from \"./b\"").unwrap();
    std::fs::write(lib.join("b.tnt"), "enum Pending { First }\nfn n() { 9 }").unwrap();
    std::fs::write(lib.join("z.tnt"), "fn broken(").unwrap();
    let key = lib.join("b.tnt").canonicalize().unwrap();
    assert!(!interp.check_and_reload_lib_modules());
    assert!(!interp.loaded_modules.contains_key(key.to_str().unwrap()));
    assert!(!interp.enums.contains_key("Pending"));
}

#[test]
fn local_watch_roots_do_not_supply_implicit_modules_to_later_registrations() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("extras")).unwrap();
    std::fs::create_dir(root.join("second")).unwrap();
    std::fs::write(root.join("second/d.tnt"), "fn get(req) { len([1]) }").unwrap();
    edit(
        &root.join("routes/a.tnt"),
        "libs(\"../extras\")\nfn get(req) { 1 }",
    );
    edit(
        &root.join("app.tnt"),
        "routes(\"routes\")\nroutes(\"second\")",
    );
    assert!(interp.check_and_reload_main_source());
    std::fs::write(root.join("extras/len.tnt"), "fn size() { 4 }").unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/d", &routes);
    assert_eq!(call_page(&mut interp, "/d"), 1);
}

#[test]
fn rediscovery_does_not_steal_a_temporarily_missing_alias() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    let pages = root.join("other/routes");
    std::fs::create_dir_all(&pages).unwrap();
    std::fs::create_dir_all(root.join("other/lib")).unwrap();
    let data = root.join("other/lib/data.tnt");
    std::fs::write(&data, "fn count() { 55 }").unwrap();
    std::fs::write(pages.join("d.tnt"), "fn get(req) { data.count() }").unwrap();
    interp
        .load_file_based_routes(pages.to_str().unwrap())
        .unwrap();
    std::fs::remove_file(&data).unwrap();
    let earlier = root.join("lib/data.tnt");
    std::fs::remove_file(&earlier).unwrap();
    assert!(interp.check_and_reload_lib_modules());
    std::fs::write(&earlier, "fn count() { 7 }").unwrap();
    assert!(interp.check_and_reload_lib_modules());
    for mtime in interp.routes_dir_mtimes.values_mut() {
        *mtime = std::time::UNIX_EPOCH;
    }
    assert!(interp.check_and_reload_routes_dir());
    let h = interp.server_state.find_route("GET", "/d").unwrap().0;
    assert!(capture(&h).borrow().get("data").is_none());
    std::fs::write(&data, "fn count() { 56 }").unwrap();
    assert!(interp.check_and_reload_lib_modules());
    assert_eq!(call_page(&mut interp, "/d"), 56);
}

#[test]
fn removed_imported_method_retains_the_files_dependencies() {
    let (dir, mut interp) = route_app();
    let handlers = dir.path().join("handlers.tnt");
    std::fs::write(&handlers, "fn get(req) { 1 }").unwrap();
    edit(
        &dir.path().join("routes/a.tnt"),
        "import * from \"../handlers\"",
    );
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 1);
    edit(&handlers, "fn other() { 1 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    edit(&handlers, "fn get(req) { 2 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 2);
}

#[test]
fn empty_last_mount_keeps_its_own_aliases_for_first_page() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    let pages = root.join("empty");
    std::fs::create_dir(&pages).unwrap();
    std::fs::create_dir(root.join("extras")).unwrap();
    std::fs::write(root.join("extras/item.tnt"), "fn n() { 9 }").unwrap();
    interp
        .load_libs_from_directory(root.join("extras").to_str().unwrap())
        .unwrap();
    interp
        .load_file_based_routes(pages.to_str().unwrap())
        .unwrap();
    std::fs::create_dir(root.join("later")).unwrap();
    std::fs::write(root.join("later/extra.tnt"), "fn n() { 4 }").unwrap();
    interp
        .load_libs_from_directory(root.join("later").to_str().unwrap())
        .unwrap();
    std::fs::write(
        pages.join("new.tnt"),
        "fn get(req) { item.n() + extra.n() }",
    )
    .unwrap();
    for stamp in interp.routes_dir_mtimes.values_mut() {
        *stamp = std::time::UNIX_EPOCH;
    }
    assert!(interp.check_and_reload_routes_dir());
    assert_eq!(call_page(&mut interp, "/new"), 13);
}

#[test]
fn failed_nested_libs_does_not_leave_aliases_or_watched_roots() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("extras")).unwrap();
    std::fs::write(root.join("extras/item.tnt"), "fn n() { 9 }").unwrap();
    std::fs::write(
        root.join("nested.tnt"),
        "libs(\"extras\")\nfn read() { n() }",
    )
    .unwrap();
    let roots = interp.libs_directories.clone();
    edit(
        &root.join("routes/a.tnt"),
        "import { read } from \"../nested\"\nlet n = missing()\nfn get(req) { read() }",
    );
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 3);
    assert_eq!(interp.libs_directories, roots);
    assert!(interp.libs_flat_directories.is_empty());
    assert!(!interp.lib_modules.contains_key("item"));
}

#[test]
fn helper_builtins_do_not_borrow_an_unrelated_callers_variant_list() {
    let (dir, mut interp) = route_app();
    std::fs::write(
        dir.path().join("classify.tnt"),
        "enum Unrelated { Marker }\nfn classify() { match Some(1) { Some(x) => x, None => 0 } }",
    )
    .unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&dir.path().join("routes/a.tnt"), "enum Option { Some(Int), None, Other }\nimport { classify } from \"../classify\"\nfn get(req) { classify() }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 1);
}

#[test]
fn rejected_or_nested_partial_setup_cannot_change_the_live_registry() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let page = dir.path().join("routes/a.tnt");
    edit(&page, "new_server()\nlet n = missing()\nfn get(req) { 0 }");
    edit(&dir.path().join("lib/data.tnt"), "fn count() { 12 }");
    interp.refresh_http_routes("GET", "/b", &routes);
    assert_eq!(call_page(&mut interp, "/b"), 12);
    assert_eq!(call_page(&mut interp, "/a"), 3);
    std::fs::create_dir(dir.path().join("other")).unwrap();
    std::fs::write(dir.path().join("other/x.tnt"), "fn get(req) { 77 }").unwrap();
    edit(&page, "routes(\"../other\")\nfn get(req) { 0 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert!(interp.server_state.find_route("GET", "/x").is_none());
}

#[test]
fn populated_mount_keeps_builtins_across_rescan_and_rejects_partial_roots() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("late")).unwrap();
    std::fs::write(root.join("late/len.tnt"), "fn size() { 2 }").unwrap();
    interp
        .load_libs_from_directory(root.join("late").to_str().unwrap())
        .unwrap();
    edit(&root.join("routes/a.tnt"), "fn get(req) { len([1]) }");
    for stamp in interp.routes_dir_mtimes.values_mut() {
        *stamp = std::time::UNIX_EPOCH;
    }
    assert!(interp.check_and_reload_routes_dir());
    assert_eq!(call_page(&mut interp, "/a"), 1);
    let independent = root.join("independent");
    std::fs::create_dir(&independent).unwrap();
    std::fs::write(independent.join("d.tnt"), "fn get(req) { len.size() }").unwrap();
    interp
        .load_file_based_routes(independent.to_str().unwrap())
        .unwrap();
    assert_eq!(call_page(&mut interp, "/d"), 2);
}

#[test]
fn rejected_rescan_discards_local_roots() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("rejected")).unwrap();
    edit(
        &root.join("routes/a.tnt"),
        "libs(\"../rejected\")\nfn get(req) { 3 }",
    );
    edit(&root.join("routes/c.tnt"), "fn bad(");
    for stamp in interp.routes_dir_mtimes.values_mut() {
        *stamp = std::time::UNIX_EPOCH;
    }
    assert!(!interp.check_and_reload_routes_dir());
    assert!(interp.watched_local_libs.is_empty());
}

#[test]
fn custom_option_passed_to_a_helper_still_requires_its_extra_variant() {
    let (dir, mut interp) = route_app();
    std::fs::write(
        dir.path().join("classify.tnt"),
        "fn classify(v) { match v { Some(x) => x, None => 0 } }",
    )
    .unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&dir.path().join("routes/a.tnt"), "import { classify } from \"../classify\"\nenum Option { Some(Int), None, Other }\nfn get(req) { classify(Option::Some(1)) }");
    interp.refresh_http_routes("GET", "/a", &routes);
    let handler = interp.server_state.find_route("GET", "/a").unwrap().0;
    assert!(interp
        .call_function(handler, vec![Value::Unit])
        .unwrap_err()
        .to_string()
        .contains("Other"));
}

#[test]
fn replaying_setup_keeps_middleware_and_refreshes_job_configured_helpers() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("jobs")).unwrap();
    let page = root.join("routes/a.tnt");
    let module = root.join("lib/data.tnt");
    let setup = "fn filter(req) { req }\nuse_middleware(filter)\n";
    edit(&page, &format!("{setup}fn get(req) {{ data.count() }}"));
    edit(&module, "jobs(\"../jobs\")\nfn count() { 3 }");
    edit(&root.join("app.tnt"), "routes(\"routes\")");
    assert!(interp.check_and_reload_main_source());
    assert_eq!(interp.server_state.middleware.len(), 1);
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(&page, &format!("{setup}fn get(req) {{ data.count() + 1 }}"));
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 4);
    edit(&module, "jobs(\"../jobs\")\nfn count() { 9 }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 10);
    assert_eq!(interp.server_state.middleware.len(), 1);
}

#[test]
fn route_enum_survives_capture_and_container_arguments() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    std::fs::write(
        dir.path().join("classify.tnt"),
        "fn classify(v) { return fn() { match v[0][\"key\"] { Mode::Ready => 7 } } }",
    )
    .unwrap();
    edit(&dir.path().join("routes/a.tnt"), "import { classify } from \"../classify\"\nenum Mode { Ready, Failed }\nfn get(req) { classify([map { \"key\": Mode::Ready }]) }");
    interp.refresh_http_routes("GET", "/a", &routes);
    let handler = interp.server_state.find_route("GET", "/a").unwrap().0;
    let nested = interp.call_function(handler, vec![Value::Unit]).unwrap();
    assert!(interp
        .call_function(nested, vec![])
        .unwrap_err()
        .to_string()
        .contains("Failed"));
}

#[test]
fn rejected_route_cannot_switch_the_job_watcher() {
    let (dir, mut interp) = route_app();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    std::fs::create_dir(dir.path().join("jobs")).unwrap();
    edit(
        &dir.path().join("routes/a.tnt"),
        "jobs(\"../jobs\")\nlet n = missing()\nfn get(req) { n }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 3);
    assert!(interp.jobs_dir.is_none());
    assert!(interp.jobs_dir_mtimes.is_empty());
}

#[test]
fn partial_setup_preserves_job_file_bindings_but_cannot_publish_a_new_job() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    let page = root.join("routes/a.tnt");
    std::fs::create_dir(root.join("jobs")).unwrap();
    std::fs::write(root.join("jobs/helpers.tnt"), "fn value() { 9 }").unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    edit(
        &page,
        "let count = jobs(\"../jobs\")\nfn get(req) { value() + count }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 10);
    assert!(interp.jobs_dir.is_none());
    edit(
        &page,
        "job UnregisteredPartialRouteJob on default { perform() { 1 } }\nfn get(req) { 99 }",
    );
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 10);
}

#[test]
fn callback_sees_later_declarations_and_helper_accepts_a_foreign_variant() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    std::fs::write(
        root.join("helper.tnt"),
        "enum Mode { Other }\nfn classify(v) { match v { Mode::Ready => 7, Mode::Failed => 8 } }",
    )
    .unwrap();
    edit(&root.join("routes/a.tnt"), "import { classify } from \"../helper\"\nenum Mode { Ready, Failed }\nfn get(req) { classify(Mode::Ready) }");
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 7);
    edit(&root.join("routes/b.tnt"), "enum First { A }\nfn make() { return fn() { match Later::Ready { Later::Ready => 7 } } }\nlet cb = make()\nenum Later { Ready, Failed }\nfn get(req) { cb() }");
    interp.refresh_http_routes("GET", "/b", &routes);
    let handler = interp.server_state.find_route("GET", "/b").unwrap().0;
    assert!(interp
        .call_function(handler, vec![Value::Unit])
        .unwrap_err()
        .to_string()
        .contains("Failed"));
}

#[test]
fn partial_job_setup_cannot_replay_enqueue_or_worker_start() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("jobs")).unwrap();
    // Exercise the real native gates without starting a pool or writing to a queue.
    for (name, capability) in [
        ("enqueue", RuntimeCapability::JobEnqueue),
        ("work_async", RuntimeCapability::JobWorkers),
    ] {
        let Value::NativeFunction { requires, func, .. } = interp
            .loaded_modules
            .get_mut("std/jobs")
            .unwrap()
            .get_mut(name)
            .unwrap()
        else {
            panic!("expected native job function")
        };
        assert_eq!(*requires, Some(capability));
        *func = |_| {
            Err(IntentError::runtime_error(
                "job side effect ran during replay",
            ))
        };
    }
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let page = root.join("routes/a.tnt");
    for (call, n) in [("enqueue(\"NeverSent\", map {})", 7), ("work_async()", 8)] {
        std::fs::write(
            root.join("jobs/one.tnt"),
            format!(
                "import {{ enqueue, work_async }} from \"std/jobs\"\n{call}\nfn value() {{ {n} }}"
            ),
        )
        .unwrap();
        edit(&page, "jobs(\"../jobs\")\nfn get(req) { value() }");
        interp.refresh_http_routes("GET", "/a", &routes);
        assert_eq!(call_page(&mut interp, "/a"), n);
    }
    assert!(interp.has_runtime_capability(RuntimeCapability::JobWorkers));
    assert!(interp.has_runtime_capability(RuntimeCapability::JobEnqueue));
}

#[test]
fn watched_job_is_registered_before_simultaneous_library_replay() {
    let _guard = crate::stdlib::jobs::tests::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::create_dir(root.join("jobs")).unwrap();
    edit(
        &root.join("routes/a.tnt"),
        "jobs(\"../jobs\")\nfn get(req) { data.count() }",
    );
    edit(&root.join("app.tnt"), "routes(\"routes\")");
    assert!(interp.check_and_reload_main_source());
    std::fs::write(
        root.join("jobs/new.tnt"),
        "job NewAlongsideRouteEdit on default { perform() { 1 } }",
    )
    .unwrap();
    edit(&root.join("lib/data.tnt"), "fn count() { 11 }");
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert!(crate::stdlib::jobs::JOB_RUNTIME
        .get_job("NewAlongsideRouteEdit")
        .unwrap()
        .is_some());
    assert_eq!(call_page(&mut interp, "/a"), 11);
}

#[test]
fn argument_does_not_redefine_its_helpers_own_enum() {
    let (dir, mut interp) = route_app();
    let root = dir.path();
    std::fs::write(
        root.join("helper.tnt"),
        r#"
        enum Mode { Ready, Done }
        fn inspect(arg) { match arg { Mode::Ready => 2, Mode::Failed => 3 } }
        fn classify(v) {
            let local = Mode::Ready
            let a = match local { Mode::Ready => 7, Mode::Done => 8 }
            a + inspect(v)
        }
    "#,
    )
    .unwrap();
    edit(&root.join("routes/a.tnt"), "import { classify } from \"../helper\"\nenum Mode { Ready, Failed }\nfn get(req) { classify(Mode::Ready) }");
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 9);
}

#[test]
fn builtin_and_custom_option_can_be_matched_in_the_same_helper() {
    let (dir, mut interp) = route_app();
    std::fs::write(
        dir.path().join("helper.tnt"),
        r#"
        fn classify(v) {
            let own = Some(1)
            let a = match own { Some(x) => x, None => 0 }
            let b = match v { Some(x) => x, None => 0, Other => 2 }
            a + b
        }
    "#,
    )
    .unwrap();
    edit(&dir.path().join("routes/a.tnt"), "import { classify } from \"../helper\"\nenum Option { Some(Int), None, Other }\nfn get(req) { classify(Option::Some(7)) }");
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/a", &routes);
    assert_eq!(call_page(&mut interp, "/a"), 8);
}

#[test]
fn new_sibling_library_overrides_an_inherited_alias_only_in_its_own_mount() {
    let (dir, mut interp) = route_app();
    let second = dir.path().join("second");
    let pages = second.join("routes");
    std::fs::create_dir_all(&pages).unwrap();
    std::fs::create_dir(second.join("lib")).unwrap();
    std::fs::write(pages.join("d.tnt"), "fn get(req) { data.count() }").unwrap();
    interp
        .load_file_based_routes(pages.to_str().unwrap())
        .unwrap();
    assert_eq!(call_page(&mut interp, "/d"), 3);
    std::fs::write(second.join("lib/data.tnt"), "fn count() { 22 }").unwrap();
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    interp.refresh_http_routes("GET", "/d", &routes);
    assert_eq!(call_page(&mut interp, "/d"), 22);
    assert_eq!(call_page(&mut interp, "/a"), 3);
}

fn assert_mixed(interpreter: &Interpreter, name: &str) {
    let error = interpreter.source_snapshot().unwrap_err().to_string();
    assert!(error.contains("mixed") && error.contains(name), "{error}");
}

#[test]
fn server_block_generation_includes_imports_from_handler_factories() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app.tnt");
    let helper = dir.path().join("helper.tnt");
    std::fs::write(
        &app,
        r#"
fn factory() {
    import { health } from "./helper.tnt"
    return health
}
server 0 { GET /health -> factory() }
"#,
    )
    .unwrap();
    let generation = |version: &str| {
        std::fs::write(&helper, format!("fn health(req) {{ text(\"{version}\") }}")).unwrap();
        let mut worker = Interpreter::new();
        worker.set_execution_mode(ExecutionMode::Worker);
        let source = SourceFile::read(&app).unwrap();
        worker.replay_http_setup(&source.parse().unwrap()).unwrap();
        worker.listen_source.unwrap().unwrap()
    };
    assert_ne!(generation("v1"), generation("v2"));
}

#[test]
fn main_reload_keeps_working_but_cannot_erase_old_source_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.tnt");
    std::fs::write(&main, "fn observed() { 1 }").unwrap();
    let mut interpreter = Interpreter::new();
    interpreter.set_main_source_file(main.to_str().unwrap());
    execute(&mut interpreter, &main);
    interpreter.server_state.hot_reload = true;
    interpreter.source_snapshot().unwrap();
    edit(&main, "fn observed() { 2 }");
    assert!(interpreter.check_and_reload_main_source());
    assert!(matches!(
        interpreter
            .call_function_by_name("observed", vec![])
            .unwrap(),
        Value::Int(2)
    ));
    assert_mixed(&interpreter, "main.tnt");
}

#[test]
fn partial_library_reload_records_changed_input_without_resetting_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    let module = dir.path().join("lib/helper.tnt");
    std::fs::write(&module, "fn observed() { 1 }").unwrap();
    let main = dir.path().join("main.tnt");
    std::fs::write(&main, "libs(\"lib\")").unwrap();
    let mut interpreter = Interpreter::new();
    execute(&mut interpreter, &main);
    interpreter.server_state.hot_reload = true;
    interpreter.source_snapshot().unwrap();
    edit(&module, "fn observed() { 2 }");
    assert!(interpreter.check_and_reload_lib_modules());
    assert!(matches!(
        interpreter
            .call_function_by_name("observed", vec![])
            .unwrap(),
        Value::Int(2)
    ));
    assert_mixed(&interpreter, "helper.tnt");
}

#[test]
fn route_reload_records_changed_input_despite_temporary_import_tracking() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("routes")).unwrap();
    let route = dir.path().join("routes/index.tnt");
    std::fs::write(&route, "fn get(req) { 1 }").unwrap();
    let main = dir.path().join("main.tnt");
    std::fs::write(&main, "routes(\"routes\")").unwrap();
    let mut interpreter = Interpreter::new();
    execute(&mut interpreter, &main);
    interpreter.source_snapshot().unwrap();
    edit(&route, "fn get(req) { 2 }");
    let read_mtime = std::fs::metadata(&route).unwrap().modified().unwrap();
    let parent = interpreter.route_globals[0].env.clone();
    let (_, _, handler, _, imports, _) = interpreter
        .process_route_file(&route, "/", &parent)
        .unwrap()
        .handlers
        .pop()
        .unwrap();
    edit(&route, "fn get(req) { 3 }");
    interpreter.server_state.hot_reload = true;
    interpreter
        .server_state
        .update_route_handler_at(0, handler.clone(), imports, Some(read_mtime));
    assert!(interpreter.server_state.needs_reload(0));
    let value = interpreter
        .call_function(handler, vec![Value::Map(HashMap::new())])
        .unwrap();
    assert!(matches!(value, Value::Int(2)));
    assert_mixed(&interpreter, "index.tnt");
}

#[tokio::test]
async fn incomplete_reload_refuses_upload_before_polling_body() {
    use crate::stdlib::http_bridge::InterpreterHandle;
    use crate::stdlib::http_server_async::{dispatch_request, AppState, AsyncServerState};
    use axum::{
        body::Body,
        extract::{ConnectInfo, State},
        http::Request,
    };
    use std::sync::Arc;
    let routes = Arc::new(AsyncServerState::new());
    let (tx, rx) = flume::bounded(1);
    let state = AppState {
        interpreter: Arc::new(
            InterpreterHandle::for_workers(tx, None, Default::default(), true).unwrap(),
        ),
        routes: routes.clone(),
        is_production: false,
        csp_header: None,
    };
    let mut interpreter = Interpreter::new();
    interpreter.main_source_reload_incomplete = true;
    let body = Body::from_stream(futures_util::stream::poll_fn(
        |_| -> std::task::Poll<Option<std::result::Result<String, std::io::Error>>> {
            panic!("read body after failed replay")
        },
    ));
    let request = dispatch_request(
        ConnectInfo("127.0.0.1:1234".parse().unwrap()),
        State(state),
        Request::post("/upload").body(body).unwrap(),
    );
    let worker = async {
        let work = rx.recv_async().await.unwrap();
        interpreter.handle_http_work(work, Some(&routes), None);
    };
    let (result, ()) = tokio::join!(request, worker);
    assert_eq!(result.status(), 503);
}

#[tokio::test]
async fn upload_cannot_cross_a_body_policy_reload() {
    use crate::stdlib::http_bridge::InterpreterHandle;
    use crate::stdlib::http_server_async::{dispatch_request, AppState, AsyncServerState};
    use axum::{
        body::Body,
        extract::{ConnectInfo, State},
        http::Request,
    };
    use std::{fs, sync::Arc};

    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("routes");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("index.tnt"),
        r#"export fn get(req) { return text("ready") }
        export fn post(req) {return text("released")}"#,
    )
    .unwrap();
    let load = || {
        let mut interpreter = Interpreter::new();
        interpreter.set_test_mode(0, 0, Default::default());
        interpreter
            .load_file_based_routes(dir.to_str().unwrap())
            .unwrap();
        interpreter
    };
    let mut interpreter = load();
    let mut stale = load();
    stale.server_state.hot_reload = false;
    let routes = Arc::new(AsyncServerState::new());
    routes.replace_from(&interpreter.server_state);
    let (shared, shared_rx) = flume::bounded(4);
    let (primary, rx) = flume::bounded(4);
    let state = AppState {
        interpreter: Arc::new(
            InterpreterHandle::for_workers(shared, Some(primary), Default::default(), true)
                .unwrap(),
        ),
        routes: routes.clone(),
        is_production: false,
        csp_header: None,
    };
    let worker = async {
        while let Ok(work) = rx.recv_async().await {
            interpreter.handle_http_work(work, Some(&routes), None);
        }
    };
    // Force the stale interpreter to win every race for the shared queue.
    let secondary = async {
        let work = shared_rx.recv_async().await.unwrap();
        assert!(matches!(&work,WorkerRequest::Handle(req,_) if req.request.method=="GET"));
        stale.handle_http_work(work, None, None);
        assert!(
            shared_rx.recv_async().await.is_err(),
            "unexpected shared work"
        );
    };
    let requests = async move {
        let index = dir.join("index.tnt");
        edit(
            &index,
            r#"
export let body_post="file"
export fn post(req) {return text(str(req.body_file["size"]))}
export fn get(req) {return text("ready")}"#,
        );
        let response = dispatch_request(
            ConnectInfo("127.0.0.1:1234".parse().unwrap()),
            State(state.clone()),
            Request::post("/").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 64)
                .await
                .unwrap(),
            "0"
        );
        // Create a route after startup. A new directory guarantees detection
        // even if the parent directory's timestamp has coarse resolution.
        fs::create_dir(dir.join("parts")).unwrap();
        let file = dir.join("parts/upload.tnt");
        fs::write(
            &file,
            r#"
export let body_post = "file"
export let max_body_post = "8B"
export fn post(req) {
    let size = req.body_file["size"]
    return text("size #{size}")
}
"#,
        )
        .unwrap();
        let post = |body| {
            dispatch_request(
                ConnectInfo("127.0.0.1:1234".parse().unwrap()),
                State(state.clone()),
                Request::post("/parts/upload").body(body).unwrap(),
            )
        };
        let response = post(Body::from("abcdefgh")).await;
        assert_eq!(response.status(), 200);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 64)
                .await
                .unwrap(),
            "size 8"
        );
        // Pause after routing, before any bytes arrive.
        let (send, wait) = tokio::sync::oneshot::channel::<&'static str>();
        let (started, reading) = tokio::sync::oneshot::channel();
        let upload = post(Body::from_stream(futures_util::stream::once(async move {
            started.send(()).unwrap();
            wait.await
        })));
        let change = async {
            reading.await.unwrap();
            let read = dispatch_request(
                ConnectInfo("127.0.0.1:1234".parse().unwrap()),
                State(state.clone()),
                Request::get("/").body(Body::empty()).unwrap(),
            )
            .await;
            assert_eq!(read.status(), 200);
            edit(
                &file,
                r#"
export let max_body_post = 2
export fn post(req) { return text(req.body) }
"#,
            );
            assert_eq!(post(Body::from("abc")).await.status(), 413);
            send.send("abcdefgh").unwrap();
        };
        let (response, ()) = tokio::join!(upload, change);
        assert_eq!(response.status(), 503);

        let read_file = dir.join("download.tnt");
        fs::create_dir(dir.join("another")).unwrap();
        let source = r#"export let body_get="file"
        export fn get(req){return text(str(req.body_file["size"]))}"#;
        fs::write(&read_file, source).unwrap();
        let _ = post(Body::empty()).await;
        for verb in ["HEAD", "GET"] {
            edit(&read_file, source);
            let response = dispatch_request(
                ConnectInfo("127.0.0.1:1234".parse().unwrap()),
                State(state.clone()),
                Request::builder()
                    .method(verb)
                    .uri("/download")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(response.status(), 200);
            if verb == "GET" {
                assert_eq!(
                    axum::body::to_bytes(response.into_body(), 64)
                        .await
                        .unwrap(),
                    "0"
                );
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(worker, requests, secondary);
    })
    .await
    .expect("upload or interpreter shutdown stalled");
}
