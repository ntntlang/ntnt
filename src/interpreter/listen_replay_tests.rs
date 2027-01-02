//! Setup that runs again (another HTTP worker, a development reload) must end
//! where the main worker is serving, with the same routes.
use super::*;

/// An interpreter whose setup ran again in `mode`, and the folder of its app.
fn replay(source: &str, mode: ExecutionMode) -> Result<(tempfile::TempDir, Interpreter)> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.tnt");
    std::fs::write(&path, source).unwrap();
    let source = crate::source::SourceFile::read(&path).unwrap();
    let mut interpreter = Interpreter::new();
    interpreter.set_execution_mode(mode);
    if mode == ExecutionMode::Worker {
        interpreter.http_worker_phase = Some(HttpWorkerPhase::Setup);
    }
    interpreter.set_current_file(path.to_str().unwrap());
    interpreter.replay_http_setup(&source.parse().unwrap())?;
    Ok((dir, interpreter))
}

/// The routes setup leaves behind when it runs again in `mode`.
fn replayed_routes(source: &str, mode: ExecutionMode) -> Result<Vec<String>> {
    let (_dir, interpreter) = replay(source, mode)?;
    Ok(["/before", "/argument", "/after"]
        .into_iter()
        .filter(|route| interpreter.server_state.find_route("GET", route).is_some())
        .map(str::to_string)
        .collect())
}

const PRELUDE: &str = r#"
fn page(req) { text("page") }
fn port() { get("/argument", page) return 0 }
fn options() { get("/argument", page) return map { "readiness": "none" } }
get("/before", page)
"#;

#[test]
fn replay_keeps_routes_from_listen_arguments_and_stops_there() {
    let later = "new_server()\nget(\"/after\", page)\nassert(false)\n";
    for listener in [
        "listen(port())",
        "listen(0, options())",
        "let ended = listen(port())",
        "let ended = try { listen(port()) }",
        "let ended = listen(port()) otherwise { return }",
        "fn start() { defer new_server() listen(port()) new_server() }\nstart()",
        "server port() { GET /block -> page }",
    ] {
        for mode in [ExecutionMode::Worker, ExecutionMode::HotReload] {
            let routes = replayed_routes(&format!("{PRELUDE}{listener}\n{later}"), mode)
                .unwrap_or_else(|error| panic!("{listener} in {mode:?}: {error}"));
            assert_eq!(routes, ["/before", "/argument"], "{listener} in {mode:?}");
        }
    }
}

/// The main worker serves from the deferred listener and never gets to the
/// outer one, so nothing after it may run here either.
#[test]
fn replay_stops_at_a_listener_in_a_deferred_statement() {
    for source in [
        "fn inner() { defer listen(port()) return 0 }\nlisten(inner())",
        "fn inner() { defer new_server() defer listen(port()) return 0 }\ninner()",
        "if true { defer listen(port()) }",
        "fn inner() -> Int ensures result == 1 { defer listen(port()) return 0 }\ninner()",
        "let task = fn() { defer listen(port()) return 0 }\nlet ended = try { task() }",
    ] {
        for mode in [ExecutionMode::Worker, ExecutionMode::HotReload] {
            let routes = replayed_routes(
                &format!("{PRELUDE}{source}\nnew_server()\nassert(false)\n"),
                mode,
            )
            .unwrap_or_else(|error| panic!("{source} in {mode:?}: {error}"));
            assert_eq!(routes, ["/before", "/argument"], "{source} in {mode:?}");
        }
    }
}

/// An argument that fails is a failed setup, not a finished one.
#[test]
fn replay_reports_invalid_listen_arguments() {
    for (listener, expected) in [
        ("listen(-1)", "0..65535"),
        ("listen(\"8080\")", "integer port"),
        ("listen(0, map { \"unknown\": 1 })", "unknown"),
        ("listen(assert(false))", "ssert"),
    ] {
        for mode in [ExecutionMode::Worker, ExecutionMode::HotReload] {
            let error = replayed_routes(&format!("{PRELUDE}{listener}\n"), mode)
                .expect_err(listener)
                .to_string();
            assert!(error.contains(expected), "{listener} in {mode:?}: {error}");
        }
        // The main worker can also handle that error and go on.
        let handled = format!("{PRELUDE}let ended = try {{ {listener} }}\nlisten(port())\n");
        assert_eq!(
            replayed_routes(&handled, ExecutionMode::Worker).unwrap(),
            ["/before", "/argument"],
            "{listener}"
        );
    }
}

/// The app started on a fallback after its first port was taken. Reloads keep
/// that path, whichever listener an edit removes.
#[test]
fn reload_after_a_failed_listener_follows_the_edited_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.tnt");
    let mut interpreter = Interpreter::new();
    interpreter.set_main_source_file(path.to_str().unwrap());
    interpreter.server_state.hot_reload = true;
    interpreter.failed_listeners = vec![(1, IntentError::runtime_error("port 1 is taken"))];
    let fallback = "if is_err(first) { get(\"/argument\", page) }\n";
    for (source, expected) in [
        (
            format!("let first = try {{ listen(1) }}\n{fallback}listen(2)\n"),
            true,
        ),
        // Only one listener is left: the one that serves, one on a new port,
        // or the one that failed when the app started.
        ("listen(2)\n".to_string(), false),
        ("listen(3)\n".to_string(), false),
        ("listen(1)\n".to_string(), false),
        ("let only = try { listen(1) }\n".to_string(), false),
        // A new listener in front of it is where the next start would serve.
        (
            format!("let first = try {{ listen(4) }}\n{fallback}"),
            false,
        ),
    ] {
        std::fs::write(&path, format!("{PRELUDE}{source}new_server()\n")).unwrap();
        interpreter.main_source_mtime = Some(std::time::UNIX_EPOCH);
        assert!(interpreter.check_and_reload_main_source(), "{source}");
        let found = |route| interpreter.server_state.find_route("GET", route).is_some();
        assert!(found("/before"), "{source}");
        assert_eq!(found("/argument"), expected, "{source}");
    }
}

/// The first try had no routes to serve, so the app registered one and tried
/// the same port again. A reload must not stop at the first try.
#[test]
fn reload_follows_a_port_that_worked_the_second_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.tnt");
    let mut interpreter = Interpreter::new();
    interpreter.set_main_source_file(path.to_str().unwrap());
    interpreter.server_state.hot_reload = true;
    interpreter.failed_listeners = vec![(8080, IntentError::runtime_error("no routes"))];
    let retry = "let first = try { listen(8080) }\n";
    for first in [retry, ""] {
        let source = format!("{first}get(\"/health\", fn(req) {{ text(\"ok\") }})\nlisten(8080)\n");
        std::fs::write(&path, source).unwrap();
        interpreter.main_source_mtime = Some(std::time::UNIX_EPOCH);
        assert!(interpreter.check_and_reload_main_source(), "{first}");
        let route = interpreter.server_state.find_route("GET", "/health");
        assert!(route.is_some(), "{first}");
    }
    // An error of the app's own is still a failed reload.
    for first in ["", retry] {
        std::fs::write(&path, format!("{first}assert(false)\nlisten(8080)\n")).unwrap();
        interpreter.main_source_mtime = Some(std::time::UNIX_EPOCH);
        assert!(!interpreter.check_and_reload_main_source(), "{first}");
    }
}

/// A development worker that crashed starts again from the file as it is now.
#[test]
fn a_restarted_development_worker_follows_the_edited_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.tnt");
    let generation = Generation {
        failed_listeners: vec![(1, IntentError::runtime_error("port 1 is taken"))],
        ..Default::default()
    };
    // Port 1 failed and the app went on to port 2. An edit keeps one of them.
    for listener in ["listen(2)", "listen(1)", "let only = try { listen(1) }"] {
        std::fs::write(&path, format!("{PRELUDE}{listener}\nnew_server()\n")).unwrap();
        let (tx, rx) = flume::unbounded();
        let reply = tests::enqueue_worker_get(&tx, "/before");
        drop(tx);
        let path = path.to_str().unwrap();
        let exit = Interpreter::run_worker(1, rx, None, path, &mut None, &generation);
        assert_eq!(exit, WorkerExit::Shutdown, "{listener}");
        assert_eq!(reply.blocking_recv().unwrap().status, 200, "{listener}");
    }
}

/// An app can wait for its port for as long as it likes. Setup that runs again
/// must not wait again: a day of it would hang this test.
#[test]
fn replay_does_not_repeat_the_wait_for_a_busy_port() {
    let source = format!(
        "import {{ sleep_ms }} from \"std/concurrent\"\nimport {{ sleep }} from \"std/time\"\n\
         {PRELUDE}while true {{\n    let ended = try {{ listen(port()) }}\n    \
         sleep_ms(86400000)\n    sleep(86400000)\n}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.tnt");
    std::fs::write(&path, source).unwrap();
    let source = crate::source::SourceFile::read(&path).unwrap();
    for mode in [ExecutionMode::Worker, ExecutionMode::HotReload] {
        let mut interpreter = Interpreter::new();
        interpreter.set_execution_mode(mode);
        interpreter.failed_listeners = vec![(0, IntentError::runtime_error("taken")); 3];
        interpreter.replays_same_source = mode == ExecutionMode::Worker;
        assert!(interpreter
            .replay_http_setup(&source.parse().unwrap())
            .unwrap());
        assert_eq!(interpreter.replayed_listeners.len(), 4);
        // Handlers can sleep as usual.
        assert!(!crate::stdlib::concurrent::sleeps_skipped());
    }
}

/// A port can fail, then work when the app tries it again.
#[test]
fn workers_repeat_each_failed_listener_once() {
    let source = format!(
        "{PRELUDE}let mut tries = 0\nwhile tries < 5 {{\n    tries = tries + 1\n    \
         let ended = try {{ listen(0) }}\n    if tries == 2 {{ get(\"/argument\", page) }}\n    \
         if tries == 3 {{ get(\"/after\", page) }}\n}}\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.tnt");
    std::fs::write(&path, source).unwrap();
    let generation = Generation {
        failed_listeners: vec![(0, IntentError::runtime_error("taken")); 2],
        ..Default::default()
    };
    let (tx, rx) = flume::unbounded();
    let replies = ["/argument", "/after"].map(|path| tests::enqueue_worker_get(&tx, path));
    drop(tx);
    let exit = Interpreter::run_worker(1, rx, None, path.to_str().unwrap(), &mut None, &generation);
    assert_eq!(exit, WorkerExit::Shutdown);
    let status = replies.map(|reply| reply.blocking_recv().unwrap().status);
    assert_eq!(status, [200, 404]);
}

/// Every worker names the same file for a route that has none of its own.
#[test]
fn a_worker_knows_the_file_of_a_server_block_route() {
    let source =
        "// pad\nserver 0 {\n    GET /block -> fn(req) { return unwrap(Err(\"no\")) }\n}\n";
    let (dir, mut worker) = replay(source, ExecutionMode::Worker).unwrap();
    let (handler, _, route) = worker.server_state.find_route("GET", "/block").unwrap();
    let error = worker
        .call_function(handler, vec![Value::Unit])
        .unwrap_err();

    let app = dir.path().canonicalize().unwrap().join("app.tnt");
    let app = app.to_string_lossy();
    let file = worker.route_handler_file(route);
    assert_eq!(file, app);
    let frames = worker.route_error_frames(&error, &file);
    assert_eq!(
        frames.first().map(|(file, line)| (file.as_str(), *line)),
        Some((app.as_ref(), 3))
    );
    let page = worker.format_route_error_context(&error, &file, &frames);
    assert!(page.contains(&format!("Location: {app}:3 ")), "{page}");
}
