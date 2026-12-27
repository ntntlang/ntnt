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

#[test]
fn implicit_route_data_is_not_copied_into_each_page() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::create_dir(root.join("routes")).unwrap();
    std::fs::write(
        root.join("lib/data.tnt"),
        r#"
        let ITEMS = [map { "id": 1 }, map { "id": 2 }]
        let INDEX = map { "first": [1, 2] }
        fn count() { len(ITEMS) }
        let callbacks = [map { "call": count }]
    "#,
    )
    .unwrap();
    let page = "fn get(req) { data.count() + len(data.ITEMS) }";
    for file in ["a", "b"] {
        std::fs::write(root.join(format!("routes/{file}.tnt")), page).unwrap();
    }
    let main = root.join("app.tnt");
    std::fs::write(&main, "routes(\"routes\")").unwrap();
    let mut i = Interpreter::new();
    i.set_main_source_file(main.to_str().unwrap());
    execute(&mut i, &main);
    i.server_state.hot_reload = true;
    let route = |i: &Interpreter, name: &str| {
        let Value::Function { closure, .. } = i.server_state.find_route("GET", name).unwrap().0
        else {
            panic!()
        };
        Rc::clone(&closure)
    };
    let check = |env: &Rc<RefCell<Environment>>| {
        for v in [
            env.borrow().get("data").unwrap(),
            Environment::resolve_owned(env, "data").unwrap().1,
            env.borrow().all_bindings().remove("data").unwrap(),
        ] {
            let Value::Struct { fields, .. } = v else {
                panic!()
            };
            assert!(matches!(&fields["ITEMS"], Value::Array(a) if a.len()==2));
            assert!(matches!(&fields["INDEX"], Value::Map(m) if m.contains_key("first")));
            assert!(
                matches!(&fields["count"], Value::Function {body,..} if !body.statements.is_empty())
            );
        }
        let scope = env.borrow();
        let Value::Struct { fields, .. } = &scope.values["data"] else {
            panic!()
        };
        assert!(
            !fields.contains_key("count") && fields.contains_key("callbacks"),
            "only direct function exports use shared syntax"
        );
        assert!(
            !fields.contains_key("ITEMS") && !fields.contains_key("INDEX"),
            "page retained private data"
        );
    };
    let a = route(&i, "/a");
    let b = route(&i, "/b");
    check(&a);
    check(&b);
    let backing = |env: &Rc<RefCell<Environment>>| {
        Rc::clone(&env.borrow().route_data.as_ref().unwrap()["data"].data)
    };
    assert!(Rc::ptr_eq(&backing(&a), &backing(&b)));
    edit(
        &root.join("routes/a.tnt"),
        "fn get(req) { data.ITEMS = [9]; data.count() + len(data.ITEMS) }",
    );
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    // A fixture reload must not invalidate WebSockets in other tests.
    i.set_test_mode(0, 0, Default::default());
    i.refresh_http_routes("GET", "/a", &routes);
    let changed = route(&i, "/a");
    check(&changed);
    assert!(Rc::ptr_eq(&backing(&changed), &backing(&b)));
    for (path, n) in [("/a", 3), ("/b", 4)] {
        let f = i.server_state.find_route("GET", path).unwrap().0;
        assert!(matches!(i.call_function(f,vec![Value::Unit]).unwrap(), Value::Int(x) if x==n));
    }
    check(&b);
    assert!(!changed
        .borrow()
        .route_data
        .as_ref()
        .unwrap()
        .contains_key("data"));
    // A new library revision must not update the backing of a still-live reader.
    edit(
        &root.join("lib/data.tnt"),
        "let ITEMS = [1,2,3]\nfn count() { len(ITEMS) }",
    );
    i.refresh_http_routes("GET", "/b", &routes);
    let new_page = route(&i, "/b");
    assert!(!Rc::ptr_eq(&backing(&b), &backing(&new_page)));
    check(&b);
    let f = i.server_state.find_route("GET", "/b").unwrap().0;
    assert!(matches!(
        i.call_function(f, vec![Value::Unit]).unwrap(),
        Value::Int(6)
    ));
}

#[test]
fn implicit_route_functions_share_code_but_keep_distinct_captures() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("lib")).unwrap();
    std::fs::create_dir(root.join("routes")).unwrap();
    std::fs::write(
        root.join("lib/math.tnt"),
        r#"
        fn make(n) { fn read() { n } return read }
        let one = make(1)
        let two = make(2)
        fn checked<T>(x: T) -> T requires x > 0 ensures result == x { x }
        "#,
    )
    .unwrap();
    std::fs::write(root.join("lib/other.tnt"), "fn checked(x) { x + 20 }").unwrap();
    for file in ["a", "b"] {
        std::fs::write(
            root.join(format!("routes/{file}.tnt")),
            r#"
            import { spawn, await_task } from "std/concurrent"
            fn get(req) {
                let f = math.two
                let pair = math.one() * 10 + unwrap(await_task(spawn(f)))
                other.checked(math.checked(pair))
            }
        "#,
        )
        .unwrap();
    }
    let mut i = Interpreter::new();
    i.load_file_based_routes(root.join("routes").to_str().unwrap())
        .unwrap();
    let mut scopes = Vec::new();
    for path in ["/a", "/b"] {
        let handler = i.server_state.find_route("GET", path).unwrap().0;
        let Value::Function { ref closure, .. } = handler else {
            panic!()
        };
        scopes.push(Rc::clone(closure));
        assert!(matches!(
            i.call_function(handler, vec![Value::Unit]).unwrap(),
            Value::Int(32)
        ));
    }
    let shared = i.lib_modules["math"].route_data();
    assert!(shared
        .functions
        .iter()
        .any(|f| f.key == "checked" && !f.body.statements.is_empty()));
    for scope in &scopes {
        assert!(Rc::ptr_eq(
            &scope.borrow().route_data.as_ref().unwrap()["math"].data,
            shared
        ));
        let Value::Struct { fields, .. } = Environment::resolve_owned(scope, "math").unwrap().1
        else {
            panic!()
        };
        let Value::Function {
            body,
            params,
            type_params,
            contract: Some(contract),
            ..
        } = &fields["checked"]
        else {
            panic!()
        };
        assert!(!body.statements.is_empty());
        assert_eq!(
            (
                params.len(),
                type_params.len(),
                contract.requires.len(),
                contract.ensures.len()
            ),
            (1, 1, 1, 1)
        );
        let env = scope.borrow();
        let Value::Struct { fields, .. } = &env.values["math"] else {
            panic!()
        };
        assert!(
            !fields.contains_key("checked"),
            "route retained a private function definition"
        );
    }
}

#[test]
fn route_data_stays_with_the_resolved_module_and_detaches_on_rebinding() {
    let mut i = Interpreter::new();
    let d = tempfile::tempdir().unwrap();
    for (name, n) in [("first", 1), ("second", 2)] {
        let root = d.path().join(name);
        let pages = root.join("routes");
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::create_dir(root.join("lib")).unwrap();
        std::fs::write(root.join("lib/data.tnt"), format!("let n = {n}")).unwrap();
        std::fs::write(pages.join(format!("{name}.tnt")), "fn get(req) { data.n }").unwrap();
        i.load_file_based_routes(pages.to_str().unwrap()).unwrap();
    }
    for (name, expected) in [("/first", 1), ("/second", 2)] {
        let f = i.server_state.find_route("GET", name).unwrap().0;
        assert!(
            matches!(i.call_function(f.clone(), vec![Value::Unit]).unwrap(), Value::Int(n) if n==expected)
        );
        let Value::Function { closure, .. } = f else {
            panic!()
        };
        let mut env = closure.borrow_mut();
        let local = Value::Struct {
            name: "local".into(),
            fields: HashMap::new(),
        };
        if expected == 1 {
            env.define_mutable("data".into(), local);
        } else {
            env.undefine("data");
            env.define("data".into(), local);
        }
        assert!(matches!(env.get("data"),Some(Value::Struct{fields,..}) if fields.is_empty()));
    }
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
fn route_directory_rediscovery_reclaims_retired_pages() {
    let dir = tempfile::tempdir().unwrap();
    let pages = dir.path().join("routes");
    let middleware = dir.path().join("middleware/first.tnt");
    std::fs::create_dir(dir.path().join("middleware")).unwrap();
    std::fs::write(&middleware, "fn middleware(req) { req }").unwrap();
    std::fs::create_dir(&pages).unwrap();
    std::fs::write(pages.join("a.tnt"), "fn get(req) { 1 }").unwrap();
    let mut i = Interpreter::new();
    i.set_test_mode(0, 0, Default::default());
    i.collect_after_reload = true;
    i.load_file_based_routes(pages.to_str().unwrap()).unwrap();
    let page = |i: &Interpreter| match i.server_state.find_route("GET", "/a").unwrap().0 {
        Value::Function { closure, .. } => Rc::downgrade(&closure),
        _ => panic!("expected a page"),
    };
    let old = page(&i);
    std::fs::write(pages.join("b.tnt"), "fn get(req) { 2 }").unwrap();
    for stamp in i.routes_dir_mtimes.values_mut() {
        *stamp = std::time::UNIX_EPOCH;
    }
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    i.refresh_http_routes("GET", "/b", &routes);
    assert!(i.server_state.find_route("GET", "/b").is_some());
    assert!(old.upgrade().is_none());

    let old = page(&i);
    edit(&middleware, "fn middleware(req) { return req }");
    assert!(i.check_and_reload_middleware());
    assert!(!old.ptr_eq(&page(&i)));
    assert!(old.upgrade().is_none());
}

#[test]
fn full_reload_releases_discarded_pages_but_keeps_escaped_captures() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.tnt");
    let lib = dir.path().join("lib/data.tnt");
    let pages = dir.path().join("routes");
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    std::fs::create_dir(&pages).unwrap();
    std::fs::write(&lib, "fn value() { 1 }").unwrap();
    for page in ["first.tnt", "second.tnt"] {
        std::fs::write(pages.join(page), "fn get(req) { data.value() }").unwrap();
    }
    std::fs::write(
        &main,
        "import { value } from \"./lib/data.tnt\"\nroutes(\"routes\")",
    )
    .unwrap();
    let mut i = Interpreter::new();
    i.set_main_source_file(main.to_str().unwrap());
    execute(&mut i, &main);
    i.server_state.hot_reload = true;
    i.collect_after_reload = true;
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    let handler = |i: &Interpreter, path| i.server_state.find_route("GET", path).unwrap().0;
    let capture = |f: &Value| {
        let Value::Function { closure, .. } = f else {
            panic!("expected function")
        };
        Rc::downgrade(closure)
    };
    i.set_test_mode(0, 0, Default::default());
    let scans = cycles::stats().2;
    i.refresh_http_routes("GET", "/first", &routes);
    edit(&pages.join("second.tnt"), "fn get(req) { 9 }");
    i.refresh_http_routes("GET", "/second", &routes);
    assert_eq!(
        cycles::stats().2,
        scans,
        "unchanged and partial requests must not force a sweep"
    );
    let escaped = handler(&i, "/first");
    let first = capture(&escaped);
    let second = capture(&handler(&i, "/second"));
    let library = capture(&i.lib_modules["data"].exports["value"]);
    let syntax = Rc::downgrade(i.lib_modules["data"].route_data());

    edit(&lib, "fn value() { 2 }");
    i.refresh_http_routes("GET", "/first", &routes);
    assert!(second.upgrade().is_none());
    assert!(syntax.upgrade().is_some());
    let current = handler(&i, "/first");
    assert!(matches!(
        i.call_function(current, vec![Value::Unit]).unwrap(),
        Value::Int(2)
    ));
    assert!(matches!(
        i.call_function(escaped, vec![Value::Unit]).unwrap(),
        Value::Int(1)
    ));

    edit(&lib, "fn value() { 3 }");
    i.refresh_http_routes("GET", "/first", &routes);
    assert!(first.upgrade().is_none() && library.upgrade().is_none());
    assert!(syntax.upgrade().is_none());
}

#[test]
fn full_reload_retains_rollback_callbacks_only_until_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.tnt");
    std::fs::write(&main, "fn callback(conn, msg, state) { state }").unwrap();
    let mut i = Interpreter::new();
    i.set_main_source_file(main.to_str().unwrap());
    execute(&mut i, &main);
    i.server_state.hot_reload = true;
    i.collect_after_reload = true;
    let original = Rc::downgrade(&i.environment);
    // Exercise the worker's rollback snapshot without a global endpoint registration.
    i.ws_endpoints.insert(
        "echo".into(),
        WsEndpointFns {
            on_message: i.environment.borrow().get("callback").unwrap(),
            on_open: None,
            on_close: None,
        },
    );
    let scans = cycles::stats().2;
    edit(&main, "fn broken(");
    assert!(!i.check_and_reload_main_source());
    assert_eq!(
        cycles::stats().2,
        scans,
        "parse rejection discarded nothing"
    );
    edit(&main, "fn failed() { 2 }\nunwrap(Err(\"incomplete\"))");
    assert!(!i.check_and_reload_main_source());
    let failed = Rc::downgrade(&i.environment);
    assert!(!i.check_and_reload_main_source());
    assert!(i.main_source_reload_incomplete && failed.upgrade().is_none());
    assert!(original.upgrade().is_some() && i.ws_endpoints.contains_key("echo"));
    let last_attempt = Rc::downgrade(&i.environment);
    edit(&main, "let repaired = 1");
    assert!(i.check_and_reload_main_source());
    assert!(!i.main_source_reload_incomplete && i.ws_endpoints.is_empty());
    assert!(original.upgrade().is_none() && last_attempt.upgrade().is_none());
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
fn automatic_module_setup_propagates_worker_replay_errors() {
    for subdir in ["middleware", "lib"] {
        let dir = tempfile::tempdir().unwrap();
        let pages = dir.path().join("routes");
        std::fs::create_dir(&pages).unwrap();
        std::fs::write(pages.join("index.tnt"), "fn get(req) { 1 }").unwrap();
        let modules = dir.path().join(subdir);
        std::fs::create_dir(&modules).unwrap();
        std::fs::write(
            modules.join("example.tnt"),
            r#"import { pause_queue } from "std/jobs"
unwrap(pause_queue("setup"))
fn middleware(req) { req }"#,
        )
        .unwrap();
        let mut i = Interpreter::new();
        i.set_execution_mode(ExecutionMode::Worker);
        let err = i
            .load_file_based_routes(pages.to_str().unwrap())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("pause_queue is unavailable during queue bootstrap"),
            "{subdir}: {err}"
        );
        assert_eq!(i.server_state.route_count(), 0);
    }
}

#[test]
fn partial_reload_rejects_queue_mutations_but_restores_handler_access() {
    let _jobs = crate::stdlib::jobs::tests::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let runtime = &crate::stdlib::jobs::JOB_RUNTIME;
    runtime.reset();
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.tnt");
    let module = dir.path().join("lib/helper.tnt");
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    std::fs::write(&module, "fn observed() { 1 }").unwrap();
    std::fs::write(
        &main,
        r#"import { configure_queue, pause_queue } from "std/jobs"
unwrap(configure_queue(map { "store":"sqlite::memory:" }))
libs("lib")
get("/pause", fn(req) { unwrap(pause_queue("handler")) })"#,
    )
    .unwrap();
    let mut i = Interpreter::new();
    i.set_main_source_file(main.to_str().unwrap());
    execute(&mut i, &main);
    i.server_state.hot_reload = true;
    i.set_test_mode(0, 0, Default::default());
    edit(
        &module,
        r#"import { pause_queue } from "std/jobs"
unwrap(pause_queue("setup"))
fn observed() { 2 }"#,
    );
    let routes = crate::stdlib::http_server_async::AsyncServerState::new();
    i.refresh_http_routes("GET", "/pause", &routes);
    let handle = runtime.get_or_init_kv().unwrap();
    let paused = |name| crate::stdlib::kv::kv_get(&handle, name).unwrap();
    assert!(matches!(paused("jobs:paused:setup"), Value::Unit));
    assert!(matches!(
        i.call_function_by_name("observed", vec![]).unwrap(),
        Value::Int(1)
    ));
    let handler = i.server_state.find_route("GET", "/pause").unwrap().0;
    i.call_function(handler, vec![Value::Unit]).unwrap();
    assert!(matches!(paused("jobs:paused:handler"), Value::String(_)));
    runtime.reset();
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
    let (handler, imports, _) = interpreter
        .reload_route_handler(route.to_str().unwrap(), "GET")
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
        uploads: crate::stdlib::upload_space::UploadSpace::from_env(
            std::time::Duration::from_secs(30),
        ),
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
    routes.replace_from(&interpreter.server_state, 0);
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
        uploads: crate::stdlib::upload_space::UploadSpace::from_env(
            std::time::Duration::from_secs(30),
        ),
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
