//! Drive the real response builder and layered router without a listener.
//! The gap between them lets us change the file at deterministic boundaries.
use super::*;
use crate::stdlib::http_bridge::{HandlerRequest, InterpreterHandle};
use crate::{interpreter::Interpreter, lexer::Lexer, parser::Parser};
use std::fs;
use std::path::Path;
use tower::Service;

fn describe(dir: &Path, args: &str) -> Result<BridgeResponse> {
    let source =
        format!("import {{ send_file as download }} from \"std/http/server\"\ndownload({args})");
    let program = Parser::new(Lexer::new(&source).collect()).parse()?;
    let mut interp = Interpreter::new();
    interp.set_current_file(dir.join("main.tnt").to_str().unwrap());
    Ok(BridgeResponse::from_value(&interp.eval(&program)?))
}

async fn app(response: BridgeResponse) -> Router {
    let (tx, rx) = flume::bounded::<HandlerRequest>(1);
    tokio::spawn(async move {
        while let Ok(request) = rx.recv_async().await {
            request.reply_tx.send(response.clone()).unwrap();
        }
    });
    let routes = Arc::new(AsyncServerState::new());
    routes.register_route("GET", "/file", "handler").await;
    build_app(
        &AsyncServerConfig::default(),
        Arc::new(InterpreterHandle::new(tx)),
        routes,
        true,
        Default::default(),
    )
}

async fn request(app: &mut Router, method: &str, headers: &[(&str, &str)]) -> Response<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri("/file")
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))))
        .header("accept-encoding", "gzip");
    for (key, value) in headers {
        req = req.header(*key, *value);
    }
    let response = app.call(req.body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert!(!response.headers().contains_key("content-encoding"));
    response
}

async fn body(response: Response<Body>) -> bytes::Bytes {
    axum::body::to_bytes(response.into_body(), 512 * 1024)
        .await
        .unwrap()
}

#[tokio::test]
async fn opens_at_send_and_streams_only_the_opened_file_and_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.bin");
    let response = describe(dir.path(), r#""data.bin""#).unwrap();
    assert!(response.body.is_empty());
    assert_eq!(Path::new(&response.file.as_ref().unwrap().path), path);
    let mut router = app(response).await;

    let bytes: Vec<u8> = (0..=255).cycle().take(200_000).collect();
    fs::write(&path, &bytes).unwrap();
    let whole = request(&mut router, "GET", &[]).await;
    assert_eq!(whole.status(), 200);
    assert_eq!(whole.headers()["content-type"], "application/octet-stream");
    assert_eq!(whole.headers()["content-length"], "200000");
    assert_eq!(whole.headers()["cache-control"], "private, no-cache");
    assert!(!whole.headers().contains_key("content-disposition"));
    // No body frames have been polled. Grow the opened file and replace its path.
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(210_000)
        .unwrap();
    fs::rename(&path, dir.path().join("old")).unwrap();
    fs::write(&path, b"replacement").unwrap();
    assert_eq!(body(whole).await, bytes);
    assert_eq!(
        body(request(&mut router, "GET", &[]).await).await,
        "replacement"
    );

    let pending = describe(dir.path(), r#""data.bin""#).unwrap();
    fs::remove_file(&path).unwrap();
    let mut router = app(pending).await;
    let missing = request(&mut router, "GET", &[]).await;
    assert_eq!(missing.status(), 404);
    assert_eq!(body(missing).await, "File not found");
    fs::create_dir(&path).unwrap();
    assert_eq!(request(&mut router, "GET", &[]).await.status(), 404);
}

#[tokio::test]
async fn validators_head_and_ranges_share_the_uncompressed_representation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.txt");
    fs::write(&path, "abcdef".repeat(1000)).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    let mut response = describe(dir.path(), r#""report.txt", map {
        "content_type": "text/plain; charset=utf-8", "download_name": "Café \"50%\".txt", "max_age": 60
    }"#).unwrap();
    for (key, value) in [
        ("Content-Encoding", "gzip"),
        ("Content-Length", "7"),
        ("Transfer-Encoding", "chunked"),
        ("X-Content-Type-Options", "off"),
        ("Set-Cookie", "a=1"),
        ("Set-Cookie", "b=2"),
    ] {
        response.headers.push((key.into(), value.into()));
    }
    let mut router = app(response).await;
    let head = request(&mut router, "HEAD", &[("range", "bytes=2-3")]).await;
    assert_eq!(head.status(), 200);
    let h = head.headers();
    assert_eq!(h["content-length"], "6000");
    assert_eq!(h["content-type"], "text/plain; charset=utf-8");
    assert_eq!(h["accept-ranges"], "bytes");
    assert_eq!(h["cache-control"], "private, max-age=60");
    assert_eq!(h.get_all("set-cookie").iter().count(), 2);
    assert!(!h.contains_key("transfer-encoding"));
    assert_eq!(
        h["content-disposition"],
        "attachment; filename=\"Caf_ _50__.txt\"; filename*=UTF-8''Caf%C3%A9%20%2250%25%22.txt"
    );
    let etag = h["etag"].to_str().unwrap().to_owned();
    let modified = "Sun, 13 Sep 2020 12:26:40 GMT";
    assert_eq!(h["last-modified"], modified);
    assert!(body(head).await.is_empty());

    let part = request(
        &mut router,
        "GET",
        &[("range", "bytes=-3"), ("if-range", &etag)],
    )
    .await;
    assert_eq!(part.status(), 206);
    assert_eq!(part.headers()["content-range"], "bytes 5997-5999/6000");
    assert_eq!(part.headers()["content-length"], "3");
    assert_eq!(part.headers()["etag"], etag);
    assert_eq!(part.headers()["last-modified"], modified);
    assert_eq!(body(part).await, "def");
    let past = request(&mut router, "GET", &[("range", "bytes=6000-")]).await;
    assert_eq!(past.status(), 416);
    assert_eq!(past.headers()["content-range"], "bytes */6000");

    for validator in [
        ("if-none-match", etag.as_str()),
        ("if-modified-since", modified),
    ] {
        let cached = request(&mut router, "GET", &[validator, ("range", "bytes=1-2")]).await;
        assert_eq!(cached.status(), 304);
        assert_eq!(cached.headers()["etag"], etag);
        assert_eq!(cached.headers()["last-modified"], modified);
        assert_eq!(cached.headers()["cache-control"], "private, max-age=60");
        assert!(body(cached).await.is_empty());
    }
    for headers in [
        [
            ("if-none-match", "\"old\""),
            ("if-modified-since", modified),
        ],
        [("range", "bytes=1-"), ("if-range", "\"old\"")],
        [("range", "bytes=1-2"), ("range", "bytes=4-5")],
    ] {
        let whole = request(&mut router, "GET", &headers).await;
        assert_eq!(whole.status(), 200);
        assert_eq!(body(whole).await, "abcdef".repeat(1000));
    }
}

#[test]
fn rejects_invalid_options_and_plain_maps_cannot_authorize_files() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        "1",
        r#""f", 1"#,
        r#""f", map { "max_age": -1 }"#,
        r#""f", map { "max_age": "5" }"#,
        r#""f", map { "content_type": "text/plain\r\nX-Extra: yes" }"#,
        r#""f", map { "download_name": "bad\nname" }"#,
        r#""f", map { "download_name": "../name" }"#,
        r#""f", map { "unknown": true }"#,
    ] {
        let error = describe(dir.path(), args).unwrap_err();
        assert!(error.to_string().contains("send_file()"), "{args}: {error}");
    }
    let plain = crate::stdlib::json::json_to_intent_value(&serde_json::json!({
        "status": 200, "_send_file": {"path": "private"}, "body": "ordinary"
    }));
    assert!(BridgeResponse::from_value(&plain).file.is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn descriptor_is_owned_by_the_body_and_released_on_cancellation() {
    use futures_util::StreamExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, vec![7; 200_000]).unwrap();
    let open_count = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target == &path)
            .count()
    };
    let response = describe(dir.path(), &serde_json::to_string(&path).unwrap()).unwrap();
    assert_eq!(open_count(), 0);
    let mut denied = response.clone();
    denied.status = 403;
    let mut blocked = app(denied).await;
    let denial = request(&mut blocked, "GET", &[]).await;
    assert_eq!(denial.status(), 403);
    assert_eq!(open_count(), 0);
    let mut router = app(response).await;
    for (method, header, status) in [
        ("GET", ("if-none-match", "*"), 304),
        ("GET", ("range", "bytes=200000-"), 416),
        ("HEAD", ("range", "bytes=0-"), 200),
    ] {
        let reply = request(&mut router, method, &[header]).await;
        assert_eq!(reply.status(), status);
        assert_eq!(open_count(), 0);
    }
    let mut pending = request(&mut router, "GET", &[])
        .await
        .into_body()
        .into_data_stream();
    assert_eq!(open_count(), 1);
    let first = pending.next().await.unwrap().unwrap();
    assert!(!first.is_empty() && first.len() < 200_000);
    assert_eq!(open_count(), 1);
    drop(pending);
    assert_eq!(open_count(), 0);
    assert_eq!(
        body(request(&mut router, "GET", &[]).await).await.len(),
        200_000
    );
    assert_eq!(open_count(), 0);
}
