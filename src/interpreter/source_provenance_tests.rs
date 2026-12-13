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
    let (handler, _, _) = interpreter
        .reload_route_handler(route.to_str().unwrap(), "GET")
        .unwrap();
    let value = interpreter
        .call_function(handler, vec![Value::Map(HashMap::new())])
        .unwrap();
    assert!(matches!(value, Value::Int(2)));
    assert_mixed(&interpreter, "index.tnt");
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
        interpreter: Arc::new(InterpreterHandle::for_workers(shared, Some(primary), true).unwrap()),
        routes: routes.clone(),
        is_production: false,
        csp_header: None,
    };
    let worker = async {
        while let Ok(work) = rx.recv_async().await {
            interpreter.handle_http_work(work, Some(&routes));
        }
    };
    // Force the stale interpreter to win every race for the shared queue.
    let secondary = async {
        for method in ["POST", "GET"] {
            let work = shared_rx.recv_async().await.unwrap();
            assert!(matches!(&work,WorkerRequest::Handle(req,_) if req.request.method==method));
            stale.handle_http_work(work, None);
        }
        assert!(
            shared_rx.recv_async().await.is_err(),
            "unexpected shared work"
        );
    };
    let requests = async move {
        let response = dispatch_request(
            ConnectInfo("127.0.0.1:1234".parse().unwrap()),
            State(state.clone()),
            Request::post("/").body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(response.status(), 200);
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
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(worker, requests, secondary);
    })
    .await
    .expect("upload or interpreter shutdown stalled");
}
