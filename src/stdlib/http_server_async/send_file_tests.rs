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
    let mut defaults = axum::http::HeaderMap::new();
    defaults.insert(
        header::CACHE_CONTROL,
        "public, max-age=86400".parse().unwrap(),
    );
    defaults.insert(header::ETAG, "\"default\"".parse().unwrap());
    defaults.insert(
        header::LAST_MODIFIED,
        "Sun, 13 Sep 2020 12:26:40 GMT".parse().unwrap(),
    );
    build_app(
        &AsyncServerConfig::default(),
        Arc::new(InterpreterHandle::new(tx)),
        routes,
        true,
        defaults,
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
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        app.call(req.body(Body::empty()).unwrap()),
    )
    .await
    .expect("download response timed out")
    .unwrap();
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert!(!response.headers().contains_key("content-encoding"));
    response
}

async fn body(response: Response<Body>) -> bytes::Bytes {
    tokio::time::timeout(
        Duration::from_secs(10),
        axum::body::to_bytes(response.into_body(), 512 * 1024),
    )
    .await
    .expect("download body timed out")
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
    assert_eq!(missing.headers()["cache-control"], "private, no-store");
    assert!(!missing.headers().contains_key("etag"));
    assert_eq!(body(missing).await, "File not found");
    fs::create_dir(&path).unwrap();
    let head = request(&mut router, "HEAD", &[]).await;
    assert_eq!(head.status(), 404);
    assert_eq!(head.headers()["cache-control"], "private, no-store");
    assert!(body(head).await.is_empty());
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
    let etag = h.get("etag").cloned();
    let not_a_wildcard = request(&mut router, "GET", &[("if-none-match", r#""a,*,b""#)]).await;
    assert_eq!(not_a_wildcard.status(), 200);
    if let Some(tag) = &etag {
        let cached = request(
            &mut router,
            "GET",
            &[
                ("if-none-match", r#""a,b""#),
                ("if-none-match", tag.to_str().unwrap()),
            ],
        )
        .await;
        assert_eq!(cached.status(), 304);
    }
    #[cfg(unix)]
    assert!(etag.as_ref().unwrap().as_bytes().starts_with(b"W/\""));
    #[cfg(not(unix))]
    assert!(etag.is_none());
    let modified = "Sun, 13 Sep 2020 12:26:40 GMT";
    assert_eq!(h["last-modified"], modified);
    assert!(body(head).await.is_empty());

    let part = request(&mut router, "GET", &[("range", "bytes=-3")]).await;
    assert_eq!(part.status(), 206);
    assert_eq!(part.headers()["content-range"], "bytes 5997-5999/6000");
    assert_eq!(part.headers()["content-length"], "3");
    assert_eq!(part.headers().get("etag"), etag.as_ref());
    assert_eq!(part.headers()["last-modified"], modified);
    assert_eq!(body(part).await, "def");
    let past = request(&mut router, "GET", &[("range", "bytes=6000-")]).await;
    assert_eq!(past.status(), 416);
    assert_eq!(past.headers()["content-range"], "bytes */6000");
    assert_eq!(past.headers()["cache-control"], "private, no-store");

    if let Some(etag) = etag {
        let weak = etag.to_str().unwrap();
        let opaque = weak.strip_prefix("W/").unwrap();
        for (method, tag) in [("GET", weak), ("HEAD", opaque)] {
            let cached = request(
                &mut router,
                method,
                &[("if-none-match", tag), ("range", "bytes=1-2")],
            )
            .await;
            assert_eq!(cached.status(), 304);
            assert_eq!(cached.headers()["etag"], etag);
            assert_eq!(cached.headers()["last-modified"], modified);
            assert_eq!(cached.headers()["cache-control"], "private, max-age=60");
            assert!(body(cached).await.is_empty());
        }
        for tag in [weak, opaque] {
            let whole = request(
                &mut router,
                "GET",
                &[("range", "bytes=1-2"), ("if-range", tag)],
            )
            .await;
            assert_eq!(whole.status(), 200);
            assert_eq!(body(whole).await, "abcdef".repeat(1000));
        }
    }
    for headers in [
        [("range", "bytes=1-"), ("if-range", modified)],
        [("range", "bytes=1-"), ("if-range", "\"old\"")],
        [("range", "bytes=1-2"), ("range", "bytes=4-5")],
    ] {
        let whole = request(&mut router, "GET", &headers).await;
        assert_eq!(whole.status(), 200);
        assert_eq!(body(whole).await, "abcdef".repeat(1000));
    }
}

#[tokio::test]
async fn same_length_and_mtime_cannot_validate_a_different_download() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    let time = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for (path, bytes) in [(&first, b"old"), (&second, b"new")] {
        fs::write(path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }
    // Both files exist before the first request, so identity differs even
    // when the filesystem clock hasn't advanced between operations.
    let mut original = app(describe(dir.path(), r#""first""#).unwrap()).await;
    let old = request(&mut original, "GET", &[]).await;
    let tag = old.headers().get("etag").cloned();
    assert_eq!(body(old).await, "old");
    let stale = tag
        .as_ref()
        .map_or("\"3_1600000000_0\"", |v| v.to_str().unwrap());
    async fn assert_fresh(router: &mut Router, stale: &str) {
        let reply = request(router, "GET", &[("if-none-match", stale)]).await;
        assert_eq!(reply.status(), 200);
        assert_ne!(
            reply.headers().get("etag").and_then(|v| v.to_str().ok()),
            Some(stale)
        );
        assert_eq!(body(reply).await, "new");
        let reply = request(
            router,
            "GET",
            &[("if-modified-since", "Sun, 13 Sep 2020 12:26:40 GMT")],
        )
        .await;
        assert_eq!(reply.status(), 200);
        assert_eq!(body(reply).await, "new");
        let reply = request(router, "GET", &[("range", "bytes=1-"), ("if-range", stale)]).await;
        assert_eq!(reply.status(), 200);
        assert_eq!(body(reply).await, "new");
    }
    let mut other = app(describe(dir.path(), r#""second""#).unwrap()).await;
    assert_fresh(&mut other, stale).await;
    fs::rename(&second, &first).unwrap();
    assert_fresh(&mut original, stale).await;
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
    assert_eq!(denial.headers()["cache-control"], "private, no-store");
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
