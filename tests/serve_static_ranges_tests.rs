//! Video and audio over the async production server: single byte ranges
//! (206, 416, If-Range, HEAD), media types, and no gzip. Safari and iOS only
//! play `<video>` from a server that answers byte ranges.
//! Handler downloads use the same sender for all types, in both HTTP modes.
#[path = "support/system_fixture.rs"]
mod fixture;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const SOURCE: &str = r#"
serve_static("/media", "./public")
listen(0, map { "fixture": true, "readiness": "json" })
"#;

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// One raw HTTP/1.1 exchange, so the test sees exactly the bytes and headers
/// the server sent (an HTTP client library would undo compression).
fn send(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request =
        format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("status line");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

#[test]
fn send_file_streams_binary_ranges_in_run_and_test() {
    const APP: &str = r#"
import { send_file } from "std/http/server"
import { remove } from "std/fs"
response_headers(map {
    "Cache-Control": "public, max-age=86400",
    "ETag": "\"default\"",
    "Last-Modified": "Sun, 13 Sep 2020 12:26:40 GMT",
    "X-Default": "applied"
})
get("/file", fn(req: Request) { return send_file("data.bin") })
get("/download", fn(req: Request) {
    return send_file("data.bin", map {
        "content_type": "text/plain", "download_name": "Café.txt", "max_age": 90
    })
})
get("/gone", fn(req: Request) {
    let reply = send_file("gone.txt")
    unwrap(remove("gone.txt"))
    return reply
})
listen(0, map { "fixture": true, "readiness": "json" })
"#;
    let data: Vec<u8> = (0..=255).cycle().take(200_000).collect();
    let prepare = |dir: &std::path::Path| {
        fs::write(dir.join("data.bin"), &data).unwrap();
        fs::write(dir.join("gone.txt"), "removed by handler").unwrap();
    };
    let exercise = |addr| {
        let gzip = ("Accept-Encoding", "gzip");
        let whole = send(addr, "GET", "/file", &[gzip]);
        assert_eq!(whole.status, 200);
        assert_eq!(
            whole.header("content-type"),
            Some("application/octet-stream")
        );
        assert_eq!(whole.header("content-length"), Some("200000"));
        assert_eq!(whole.header("content-encoding"), None);
        assert_eq!(whole.header("cache-control"), Some("private, no-cache"));
        assert_eq!(whole.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(whole.body, data);
        let etag = whole.header("etag");
        #[cfg(unix)]
        assert!(etag.unwrap().starts_with("W/\""));
        #[cfg(not(unix))]
        assert_eq!(etag, None);
        let modified = whole.header("last-modified").unwrap();
        assert_ne!(modified, "Sun, 13 Sep 2020 12:26:40 GMT");
        let range = ("Range", "bytes=150000-150010");
        let part = send(addr, "GET", "/download", &[gzip, range]);
        assert_eq!(part.status, 206);
        assert_eq!(
            part.header("content-range"),
            Some("bytes 150000-150010/200000")
        );
        assert_eq!(part.header("content-type"), Some("text/plain"));
        assert_eq!(part.header("content-encoding"), None);
        assert_eq!(part.header("cache-control"), Some("private, max-age=90"));
        assert_eq!(
            part.header("content-disposition"),
            Some("attachment; filename=\"Caf_.txt\"; filename*=UTF-8''Caf%C3%A9.txt")
        );
        assert_eq!(part.body, &data[150000..=150010]);
        let head = send(addr, "HEAD", "/download", &[gzip, range]);
        assert_eq!(head.status, 200);
        assert_eq!(head.header("accept-ranges"), Some("bytes"));
        assert_eq!(head.header("content-length"), Some("200000"));
        assert_eq!(head.header("last-modified"), Some(modified));
        assert_eq!(head.header("etag"), etag);
        assert!(head.body.is_empty());
        let cached = send(
            addr,
            "GET",
            "/file",
            &[range, ("If-None-Match", etag.unwrap_or("*"))],
        );
        assert_eq!(cached.status, 304);
        assert_eq!(cached.header("cache-control"), Some("private, no-cache"));
        assert_eq!(cached.header("etag"), etag);
        assert!(cached.body.is_empty());
        let resume = send(
            addr,
            "GET",
            "/file",
            &[range, ("If-Range", etag.unwrap_or("\"default\""))],
        );
        assert_eq!(resume.status, 200);
        assert_eq!(resume.body, data);
        let past = send(addr, "GET", "/download", &[("Range", "bytes=200000-")]);
        assert_eq!(past.status, 416);
        assert_eq!(past.header("content-range"), Some("bytes */200000"));
        let gone = send(addr, "GET", "/gone", &[gzip]);
        assert_eq!(gone.status, 404);
        for error in [gone, past] {
            assert_eq!(error.header("x-default"), Some("applied"));
            assert_eq!(error.header("cache-control"), Some("private, no-store"));
            assert_eq!(error.header("x-content-type-options"), Some("nosniff"));
            assert_eq!(error.header("etag"), None);
            assert_eq!(error.header("last-modified"), None);
        }
    };

    // Both listeners start outside the script directory.
    let mut server = fixture::Fixture::start(
        APP,
        &["run"],
        &[
            ("NTNT_ENV", "production"),
            ("NTNT_WORKERS", "2"),
            ("NTNT_SECURITY_HEADERS", "false"),
        ],
    );
    prepare(server.dir.path());
    exercise(server.ready());
    drop(server);

    let dir = tempfile::tempdir().unwrap();
    prepare(dir.path());
    let script = dir.path().join("main.tnt");
    fs::write(&script, APP).unwrap();
    let file = ntnt::source::SourceFile::read(&script).unwrap();
    let ((), shutdown) =
        ntnt::interpreter::Interpreter::run_http_test(&file.parse().unwrap(), 0, exercise).unwrap();
    shutdown.unwrap();
}

#[test]
fn failed_reload_keeps_published_temporary_mount_until_replacement() {
    const APP: &str = r#"
import { temp_dir, temp_path, mkdir, write_file } from "std/fs"
let owned = unwrap(temp_dir(map { "parent": ".", "prefix": "assets-" }))
let root = unwrap(temp_path(owned))
fn populate() {
    unwrap(mkdir(root + "/public"))
    unwrap(write_file(root + "/public/test.txt", "original"))
    text("ready")
}
serve_static("/assets", root + "/public")
fn ping(req) { populate() }
get("/ping", ping)
listen(0, map { "fixture": true, "readiness": "json" })
"#;
    let mut server = fixture::Fixture::start_with_command(
        APP,
        &[("NTNT_WORKERS", "1"), ("NTNT_TYPE_MODE", "warn")],
        |file| {
            let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
            cmd.current_dir(file.parent().unwrap()).arg("run").arg(file);
            cmd
        },
    );
    let addr = server.ready();
    // The mount's parent already exists at publication; the contents arrive later.
    assert_eq!(send(addr, "GET", "/ping", &[]).status, 200);
    let file = server.dir.path().join("fixture.tnt");
    let save = |source: &str| {
        let time = file.metadata().unwrap().modified().unwrap() + Duration::from_secs(2);
        fs::write(&file, source).unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(time)
            .unwrap();
    };
    let roots = || {
        fs::read_dir(server.dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("assets-")
            })
            .collect::<Vec<_>>()
    };
    let [original]: [_; 1] = roots().try_into().unwrap();
    let asset = "/assets/test.txt";
    assert_eq!(send(addr, "GET", asset, &[]).status, 200);
    save(
        &APP.replace("original", "unpublished")
            .replace("listen(0", "unwrap(Err(\"broken\"))\nlisten(0"),
    );
    for _ in 0..3 {
        assert_eq!(send(addr, "GET", "/ping", &[]).status, 503);
        let reply = send(addr, "GET", asset, &[]);
        assert_eq!(reply.status, 200);
        assert!(reply.body.windows(8).any(|s| s == b"original"));
        assert_eq!(send(addr, "HEAD", asset, &[]).status, 200);
        assert_eq!(roots().len(), 2, "published and current failed setup only");
    }
    save(&APP.replace("original", "repaired"));
    assert_eq!(send(addr, "GET", "/ping", &[]).status, 200);
    let repaired = send(addr, "GET", asset, &[]);
    assert_eq!(repaired.status, 200);
    assert!(repaired.body.windows(8).any(|s| s == b"repaired"));
    assert_eq!(roots().len(), 1);
    assert!(
        !original.exists(),
        "obsolete mount stayed pinned after publication"
    );
}

#[test]
fn video_and_audio_answer_single_byte_ranges() {
    let clip: Vec<u8> = (0..100u8).collect();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    for env in [
        vec![("NTNT_WORKERS", "1")],
        vec![("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    ] {
        let mut server = fixture::Fixture::start(SOURCE, &["run"], &env);
        let public = server.dir.path().join("public");
        fs::create_dir(&public).unwrap();
        fs::write(public.join("clip.mp4"), &clip).unwrap();
        fs::write(public.join("big.webm"), &big).unwrap();
        fs::write(public.join("empty.mp4"), b"").unwrap();
        let addr = server.ready();

        let whole = send(addr, "GET", "/media/clip.mp4", &[]);
        assert_eq!(whole.status, 200, "{env:?}");
        assert_eq!(whole.header("content-type"), Some("video/mp4"));
        assert_eq!(whole.header("accept-ranges"), Some("bytes"));
        assert_eq!(whole.header("content-length"), Some("100"));
        assert_eq!(whole.header("content-range"), None);
        assert_eq!(whole.body, clip);
        let etag = whole.header("etag").expect("etag").to_owned();

        for (range, content_range, bytes) in [
            // Safari's first probe.
            ("bytes=0-1", "bytes 0-1/100", 0..2),
            ("bytes=10-", "bytes 10-99/100", 10..100),
            ("bytes=-5", "bytes 95-99/100", 95..100),
            ("bytes=90-500", "bytes 90-99/100", 90..100),
            ("bytes=-500", "bytes 0-99/100", 0..100),
            ("Bytes=7-7", "bytes 7-7/100", 7..8),
        ] {
            let part = send(addr, "GET", "/media/clip.mp4", &[("Range", range)]);
            assert_eq!(part.status, 206, "{env:?} {range}");
            assert_eq!(part.header("content-range"), Some(content_range), "{range}");
            let length = bytes.len().to_string();
            assert_eq!(
                part.header("content-length"),
                Some(length.as_str()),
                "{range}"
            );
            assert_eq!(part.header("content-type"), Some("video/mp4"), "{range}");
            assert_eq!(part.header("accept-ranges"), Some("bytes"), "{range}");
            assert_eq!(part.header("etag"), Some(etag.as_str()), "{range}");
            assert_eq!(part.body, &clip[bytes], "{range}");
        }

        // Past the first read buffer: the seek lands on the right byte.
        let part = send(
            addr,
            "GET",
            "/media/big.webm",
            &[("Range", "bytes=200000-200015")],
        );
        assert_eq!(part.status, 206, "{env:?}");
        assert_eq!(part.header("content-type"), Some("video/webm"));
        assert_eq!(
            part.header("content-range"),
            Some("bytes 200000-200015/300000")
        );
        assert_eq!(part.body, &big[200_000..200_016]);

        for (file, range, total) in [
            ("clip.mp4", "bytes=100-", 100),
            ("clip.mp4", "bytes=-0", 100),
            ("empty.mp4", "bytes=0-", 0),
        ] {
            let reply = send(addr, "GET", &format!("/media/{file}"), &[("Range", range)]);
            assert_eq!(reply.status, 416, "{env:?} {file} {range}");
            let content_range = format!("bytes */{total}");
            assert_eq!(
                reply.header("content-range"),
                Some(content_range.as_str()),
                "{file} {range}"
            );
        }

        // A matching If-Range keeps the range.
        let reply = send(
            addr,
            "GET",
            "/media/clip.mp4",
            &[("Range", "bytes=0-1"), ("If-Range", etag.as_str())],
        );
        assert_eq!(reply.status, 206, "{env:?}");
        assert_eq!(reply.body, [0, 1]);

        // Anything the server cannot or should not split gets the whole file.
        for headers in [
            vec![("Range", "bytes=5-2")],
            vec![("Range", "bytes=0-1,5-6")],
            vec![("Range", "items=0-1")],
            vec![("Range", "bytes=0-1"), ("If-Range", "\"stale\"")],
            vec![
                ("Range", "bytes=0-1"),
                ("If-Range", "Wed, 21 Oct 2015 07:28:00 GMT"),
            ],
        ] {
            let reply = send(addr, "GET", "/media/clip.mp4", &headers);
            assert_eq!(reply.status, 200, "{env:?} {headers:?}");
            assert_eq!(reply.header("content-range"), None, "{headers:?}");
            assert_eq!(reply.body, clip, "{headers:?}");
        }

        // HEAD describes the whole file and advertises ranges.
        let head = send(addr, "HEAD", "/media/clip.mp4", &[("Range", "bytes=0-1")]);
        assert_eq!(head.status, 200, "{env:?}");
        assert_eq!(head.header("content-length"), Some("100"));
        assert_eq!(head.header("accept-ranges"), Some("bytes"));
        assert!(head.body.is_empty());

        // A cached copy still wins over a range (RFC 9110 §13.2.2).
        let cached = send(
            addr,
            "GET",
            "/media/clip.mp4",
            &[("Range", "bytes=0-1"), ("If-None-Match", etag.as_str())],
        );
        assert_eq!(cached.status, 304, "{env:?}");
        drop(server);
    }
}

#[test]
fn media_keeps_its_type_and_is_never_gzipped() {
    let mut server = fixture::Fixture::start(SOURCE, &["run"], &[("NTNT_WORKERS", "1")]);
    let public = server.dir.path().join("public");
    fs::create_dir(&public).unwrap();
    let text = "body { color: black; }\n".repeat(20);
    let media = vec![7u8; 4096];
    fs::write(public.join("site.css"), &text).unwrap();
    for name in [
        "clip.mp4",
        "clip.m4v",
        "clip.webm",
        "clip.mov",
        "song.mp3",
        "song.m4a",
        "song.ogg",
        "captions.vtt",
    ] {
        fs::write(public.join(name), &media).unwrap();
    }
    let addr = server.ready();
    let gzip = ("Accept-Encoding", "gzip");

    // Text is still compressed, so the checks below mean something.
    let css = send(addr, "GET", "/media/site.css", &[gzip]);
    assert_eq!(css.status, 200);
    assert_eq!(css.header("content-encoding"), Some("gzip"));

    for (name, mime) in [
        ("clip.mp4", "video/mp4"),
        ("clip.m4v", "video/mp4"),
        ("clip.webm", "video/webm"),
        ("clip.mov", "video/quicktime"),
        ("song.mp3", "audio/mpeg"),
        ("song.m4a", "audio/mp4"),
        ("song.ogg", "audio/ogg"),
    ] {
        let reply = send(addr, "GET", &format!("/media/{name}"), &[gzip]);
        assert_eq!(reply.status, 200, "{name}");
        assert_eq!(reply.header("content-type"), Some(mime), "{name}");
        assert_eq!(reply.header("content-encoding"), None, "{name}");
        assert_eq!(reply.header("content-length"), Some("4096"), "{name}");
        assert_eq!(reply.header("accept-ranges"), Some("bytes"), "{name}");
        assert_eq!(reply.body, media, "{name}");
    }
    let captions = send(addr, "GET", "/media/captions.vtt", &[]);
    assert_eq!(
        captions.header("content-type"),
        Some("text/vtt; charset=utf-8")
    );

    // Text is never split: its gzip response carries the same ETag as the
    // plain file, so a resumed download could mix encoded and plain bytes.
    for headers in [
        vec![("Range", "bytes=0-3")],
        vec![gzip, ("Range", "bytes=0-3")],
    ] {
        let reply = send(addr, "GET", "/media/site.css", &headers);
        assert_eq!(reply.status, 200, "{headers:?}");
        assert_eq!(reply.header("content-range"), None, "{headers:?}");
        assert_eq!(reply.header("accept-ranges"), None, "{headers:?}");
    }
    let plain = send(addr, "GET", "/media/site.css", &[("Range", "bytes=0-3")]);
    assert_eq!(plain.body, text.as_bytes());
}
