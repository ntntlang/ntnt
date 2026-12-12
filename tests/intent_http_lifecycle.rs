//! Exercise the public Rust runner, not the CLI's separate subprocess runner.
#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;

#[test]
fn untracked_test_mode_accepts_realtime_setup_without_serving_upgrades() {
    let source = r#"import { ws_endpoint, websocket } from "std/http/server"
let echo = ws_endpoint("embedded", fn(conn, message, state) { state })
get("/ws", fn(req) { websocket(echo) })
listen(0)"#;
    let ast = ntnt::parser::Parser::new(ntnt::lexer::Lexer::new(source).collect())
        .parse()
        .unwrap();
    let mut interpreter = ntnt::interpreter::Interpreter::new();
    interpreter.set_test_mode(
        0,
        0,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    );
    let (tx, rx) = std::sync::mpsc::channel();
    interpreter.report_test_server_address(tx);
    interpreter.eval(&ast).unwrap();
    let bound = rx.try_recv().unwrap().unwrap();
    assert!(bound.ip().is_loopback());
    assert_ne!(bound.port(), 0);
    let (tx, rx) = std::sync::mpsc::channel();
    drop(rx);
    let mut another = ntnt::interpreter::Interpreter::new();
    another.set_test_mode(
        0,
        0,
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    );
    another.report_test_server_address(tx);
    let ast = ntnt::parser::Parser::new(
        ntnt::lexer::Lexer::new("get(\"/\", fn(req) { text(\"ok\") })\nlisten(0)").collect(),
    )
    .parse()
    .unwrap();
    another.eval(&ast).unwrap();
}

#[test]
fn intent_uses_its_bound_address_and_the_async_limiter() {
    // Keep the limiter configuration and the server's process globals isolated.
    if std::env::var_os("NTNT_INTENT_HTTP_FIXTURE").is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "intent_uses_its_bound_address_and_the_async_limiter",
                "--nocapture",
            ])
            .env("NTNT_INTENT_HTTP_FIXTURE", "1")
            .env("NTNT_RATE_LIMIT", "on")
            .env("NTNT_RATE_LIMIT_READ", "17/minute")
            .env("NTNT_RATE_LIMIT_HEADERS", "all")
            .env_remove("NTNT_RATE_LIMIT_EXEMPT")
            .env_remove("NTNT_RATE_LIMIT_BURST")
            .bounded_output();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app.tnt");
    let suite = dir.path().join("app.intent");
    std::fs::write(&app, "import { text } from \"std/http/server\"\nget(\"/\", fn(req) { text(\"ready\") })\nlisten(0)").unwrap();
    std::fs::write(&suite, "Feature: Ready\n  test:\n    - request: GET /\n      assert:\n        - status: 200\n        - body contains \"ready\"\n").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for _ in 0..2 {
        let result = runtime
            .block_on(async { ntnt::intent::run_intent_check(&app, &suite, 0, false) })
            .unwrap();
        assert_eq!(result.assertions_passed, 2);
        let response = &result.feature_results[0].test_results[0];
        assert_eq!(response.response_headers["ratelimit-limit"], "17");
        assert_eq!(response.response_headers["ratelimit-remaining"], "16");
        assert_eq!(response.response_body, "ready");
    }
    let source = std::fs::read_to_string(&app).unwrap();
    std::fs::write(&app, format!("{source}\nunwrap(Err(\"after-listen\"))")).unwrap();
    let error = ntnt::intent::run_intent_check(&app, &suite, 0, false).unwrap_err();
    assert!(error.to_string().contains("after-listen"), "{error}");
    let (report, teardown) = ntnt::intent::run_intent_check_with_teardown(&app, &suite, 0).unwrap();
    assert!(teardown.unwrap_err().to_string().contains("after-listen"));
    assert_eq!(report.assertions_passed, 2);
    assert_eq!(
        report.feature_results[0].test_results[0].response_status,
        200
    );
    assert!(
        ntnt::stdlib::rate_limit::limiter().is_none(),
        "embedded test initialized the live budget"
    );
}
