//! The async HTTP server's request body limit (`NTNT_MAX_BODY_SIZE`).
//!
//! A body of up to twice the limit is sent whole: the server reads a refused
//! body of that size to its end before it answers. Past twice the limit it
//! stops reading, and a server that closes a connection with request data
//! still unread can reset it, which on some systems discards the reply the
//! client was about to read. Those requests are sent so that the server has
//! read every byte by the time it answers: a declared length with no body, or
//! a chunk cut off one byte past twice the limit.

#[path = "support/system_fixture.rs"]
mod fixture;

use fixture::{Fixture, HANG_GUARD};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Command;

const MIB: usize = 1024 * 1024;

/// Echoes the body and records on stdout that the handler ran.
const APP: &str = r##"
import { text } from "std/http/server"
post("/echo", fn(req) {
    print("handled #{len(req.body)}")
    return text(req.body)
})
listen(0, map { "fixture": true, "readiness": "json" })
"##;

/// Start `APP` with `NTNT_MAX_BODY_SIZE` set to `setting`, or unset.
fn start(setting: Option<&str>, more_env: &[(&str, &str)]) -> (Fixture, SocketAddr) {
    // The request timeout is a competing deadline that no test here is about:
    // at its default of 30 seconds a stalled runner could reach it, and a
    // correct server would then answer 408. The server has no way to switch it
    // off, so it is set beyond any run. `more_env` comes later, so a test can
    // still choose its own.
    let mut env = vec![("NTNT_TIMEOUT", "86400")];
    env.extend_from_slice(more_env);
    if let Some(setting) = setting {
        env.push(("NTNT_MAX_BODY_SIZE", setting));
    }
    let mut server = Fixture::start_with_command(APP, &env, |file| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        // A value inherited from the caller's shell must not pass for the default.
        command
            .arg("run")
            .arg(file)
            .env_remove("NTNT_MAX_BODY_SIZE");
        command
    });
    let addr = server.ready();
    (server, addr)
}

struct Reply {
    status: u16,
    /// Status line and headers, lowercased.
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == name).then_some(value.trim())
        })
    }
}

/// Open a connection and send the head of a POST whose body is framed by `framing`.
fn begin_post(addr: SocketAddr, path: &str, framing: &str) -> TcpStream {
    begin_request(addr, "POST", path, framing)
}

fn begin_request(addr: SocketAddr, method: &str, path: &str, framing: &str) -> TcpStream {
    let mut stream = TcpStream::connect_timeout(&addr, HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(HANG_GUARD)).unwrap();
    let content_type = if method == "PUT" {
        "application/octet-stream"
    } else {
        "text/plain"
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {content_type}\r\nConnection: close\r\n{framing}\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream
}

/// The reply, read until the server closes the connection.
fn reply(stream: TcpStream) -> Reply {
    let mut raw = Vec::new();
    stream.take(64 * MIB as u64).read_to_end(&mut raw).unwrap();
    let end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a complete response head");
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status code");
    let mut reply = Reply {
        status,
        head,
        body: raw[end + 4..].to_vec(),
    };
    if reply.header("transfer-encoding") == Some("chunked") {
        reply.body = unchunk(&reply.body);
    }
    reply
}

/// The body inside chunked framing.
fn unchunk(mut framed: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let line = framed
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("a chunk size line");
        let size = std::str::from_utf8(&framed[..line])
            .ok()
            .and_then(|size| usize::from_str_radix(size, 16).ok())
            .expect("a chunk size");
        if size == 0 {
            return body;
        }
        let data = &framed[line + 2..];
        body.extend_from_slice(&data[..size]);
        framed = &data[size + 2..];
    }
}

/// POST `body` with its length declared.
fn post(addr: SocketAddr, path: &str, body: &[u8]) -> Reply {
    let mut stream = begin_post(addr, path, &format!("Content-Length: {}", body.len()));
    stream.write_all(body).unwrap();
    reply(stream)
}

/// POST `body` chunked, so the server learns its length only by reading it.
fn post_chunked(addr: SocketAddr, path: &str, body: &[u8]) -> Reply {
    let mut stream = begin_post(addr, path, "Transfer-Encoding: chunked");
    for chunk in body.chunks(64 * 1024) {
        stream
            .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
            .unwrap();
        stream.write_all(chunk).unwrap();
        stream.write_all(b"\r\n").unwrap();
    }
    stream.write_all(b"0\r\n\r\n").unwrap();
    reply(stream)
}

/// Declare a body of `length` bytes and send none of it: enough for a length
/// the server refuses unread.
fn declare(addr: SocketAddr, path: &str, length: usize) -> Reply {
    reply(begin_post(addr, path, &format!("Content-Length: {length}")))
}

/// Declare a body of `length` bytes with `Expect: 100-continue` and send none
/// of it, as a client does while it waits to be told to go on.
fn declare_and_wait(addr: SocketAddr, path: &str, length: usize) -> Reply {
    reply(begin_post(
        addr,
        path,
        &format!("Content-Length: {length}\r\nExpect: 100-continue"),
    ))
}

/// Send `length` bytes of one chunk and stop, ending neither chunk nor body:
/// for a body the server gives up on at that byte.
fn begin_chunk(addr: SocketAddr, path: &str, length: usize) -> Reply {
    let mut stream = begin_post(addr, path, "Transfer-Encoding: chunked");
    stream
        .write_all(format!("{length:x}\r\n").as_bytes())
        .unwrap();
    stream.write_all(&vec![b'x'; length]).unwrap();
    reply(stream)
}

/// `len` bytes of text in which every 16-byte line differs, so a lost,
/// repeated or reordered piece changes the result.
fn numbered_lines(len: usize) -> Vec<u8> {
    let mut text = Vec::with_capacity(len + 16);
    let mut line = 0u64;
    while text.len() < len {
        writeln!(text, "{line:015}").unwrap();
        line += 1;
    }
    text.truncate(len);
    text
}

/// Body sizes the handler has reported, in order.
fn handled(server: &Fixture) -> Vec<usize> {
    server
        .stdout()
        .lines()
        .filter_map(|line| line.strip_prefix("handled ")?.parse().ok())
        .collect()
}

fn assert_echoed(reply: &Reply, sent: &[u8]) {
    assert_eq!(reply.status, 200, "{}", reply.head);
    // Not assert_eq: a failure would print both bodies.
    assert!(
        reply.body == sent,
        "echoed {} of {} bytes; first difference at {:?}",
        reply.body.len(),
        sent.len(),
        reply
            .body
            .iter()
            .zip(sent)
            .position(|(got, want)| got != want)
    );
}

/// The 413 for a body over `limit`; `declared` is the Content-Length, if one gave it away.
fn assert_refused(reply: &Reply, limit: usize, declared: Option<usize>) {
    assert_eq!(reply.status, 413, "{}", reply.head);
    assert_eq!(
        reply.header("content-type"),
        Some("application/json"),
        "{}",
        reply.head
    );
    let message = match declared {
        Some(declared) => {
            format!("Request body too large: {declared} bytes exceeds limit of {limit} bytes")
        }
        None => format!("Request body too large: exceeds limit of {limit} bytes"),
    };
    let json: serde_json::Value = serde_json::from_slice(&reply.body).expect("a JSON body");
    assert_eq!(
        json,
        serde_json::json!({
            "error": "payload_too_large",
            "message": message,
            "max_body_size": limit,
        })
    );
}

#[test]
fn raised_limit_lets_an_11_mb_body_reach_the_handler_intact() {
    let (server, addr) = start(Some("12MB"), &[]);
    let body = numbered_lines(11 * MIB);
    assert_echoed(&post(addr, "/echo", &body), &body);
    assert_echoed(&post_chunked(addr, "/echo", &body), &body);

    let limit = 12 * MIB;
    let over = vec![b'x'; limit + 1];
    assert_refused(&post(addr, "/echo", &over), limit, Some(limit + 1));
    assert_refused(&post_chunked(addr, "/echo", &over), limit, None);
    assert_eq!(handled(&server), [11 * MIB, 11 * MIB]);
}

#[test]
fn default_limit_accepts_10_mb_and_refuses_one_byte_more() {
    let (server, addr) = start(None, &[]);
    let limit = 10 * MIB;
    let body = numbered_lines(limit);
    assert_echoed(&post(addr, "/echo", &body), &body);
    assert_echoed(&post_chunked(addr, "/echo", &body), &body);

    let over = vec![b'x'; limit + 1];
    assert_refused(&post(addr, "/echo", &over), limit, Some(limit + 1));
    assert_refused(&post_chunked(addr, "/echo", &over), limit, None);
    assert_eq!(handled(&server), [limit, limit]);
}

#[test]
fn body_past_twice_the_limit_is_refused_without_reading_it_all() {
    let (server, addr) = start(None, &[]);
    let limit = 10 * MIB;
    // Nothing of this body is sent, so the reply shows the server did not wait for it.
    let declared = declare(addr, "/echo", 2 * limit + 1);
    assert_refused(&declared, limit, Some(2 * limit + 1));
    assert_refused(&begin_chunk(addr, "/echo", 2 * limit + 1), limit, None);
    assert!(handled(&server).is_empty());
}

#[test]
fn client_waiting_for_100_continue_is_refused_before_it_uploads() {
    let (server, addr) = start(Some("1KB"), &[]);
    // Within twice the limit, where a body sent without `Expect` is read to its
    // end. The first status line the client gets is the refusal, so the server
    // never told it to go on, and none of the body was sent or waited for.
    let waiting = declare_and_wait(addr, "/echo", 1500);
    assert_refused(&waiting, 1024, Some(1500));
    assert!(handled(&server).is_empty());
}

#[test]
fn refusal_is_413_json_in_development_and_production_and_skips_the_app() {
    for env in [
        vec![],
        vec![("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")],
    ] {
        let (server, addr) = start(Some("1KB"), &env);
        let refused = post(addr, "/echo", &[b'x'; 1025]);
        assert_refused(&refused, 1024, Some(1025));
        // The server may have left part of a refused body unread, so it never
        // offers the connection for another request.
        assert_eq!(refused.header("connection"), Some("close"));
        assert_eq!(refused.header("x-content-type-options"), Some("nosniff"));
        assert_refused(&post_chunked(addr, "/echo", &[b'x'; 1025]), 1024, None);

        assert_echoed(&post(addr, "/echo", &[b'x'; 1024]), &[b'x'; 1024]);
        assert_eq!(handled(&server), [1024]);

        // The log tells the operator which setting to change.
        let log = server.stderr();
        assert!(
            log.contains(
                "[WARN] POST /echo | Request body too large: 1025 bytes exceeds limit of 1024 bytes. \
                 Configure with NTNT_MAX_BODY_SIZE environment variable."
            ),
            "{log}"
        );
    }
}

/// A route still missing after development reload uses the server limit.
#[test]
fn unknown_route_in_development_gets_the_same_refusal() {
    let (_server, addr) = start(Some("1KB"), &[]);
    assert_refused(&post(addr, "/missing", &[b'x'; 1025]), 1024, Some(1025));
    assert_eq!(post(addr, "/missing", b"small").status, 404);
}

/// A `.env` file loaded before `listen()` sets the limit like the environment does.
#[test]
fn setting_loaded_from_dotenv_at_startup_applies() {
    const APP_WITH_DOTENV: &str = r##"
import { text } from "std/http/server"
import { load_env } from "std/env"
load_env(".env")
post("/echo", fn(req) { return text(req.body) })
listen(0, map { "fixture": true, "readiness": "json" })
"##;
    let mut server = Fixture::start_with_command(APP_WITH_DOTENV, &[], |file| {
        let dir = file.parent().unwrap();
        std::fs::write(dir.join(".env"), "NTNT_MAX_BODY_SIZE=1KB\n").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command
            .arg("run")
            .arg(file)
            .current_dir(dir)
            .env_remove("NTNT_MAX_BODY_SIZE");
        command
    });
    let addr = server.ready();
    assert_refused(&post(addr, "/echo", &[b'x'; 1025]), 1024, Some(1025));
    assert_echoed(&post(addr, "/echo", &[b'x'; 1024]), &[b'x'; 1024]);
}

#[test]
fn setting_is_parsed_as_the_rest_of_the_runtime_parses_it() {
    for (setting, limit) in [
        ("1KB", 1024),
        ("2mb", 2 * MIB),
        ("1GB", 1024 * MIB),
        ("4096", 4096),
        ("512B", 512),
        // Not a size in the accepted form: ignored, and the default applies.
        ("64MiB", 10 * MIB),
    ] {
        let (_server, addr) = start(Some(setting), &[]);
        let declared = 2 * limit + 1;
        assert_refused(&declare(addr, "/echo", declared), limit, Some(declared));
    }
}

const UPLOAD_APP: &str = r#"
import { get_env } from "std/env"
import { exists, rename, write_file } from "std/fs"
import { json, status, text } from "std/http/server"
routes("routes")
use_middleware(fn(req: Request) {
    unwrap(write_file("entered", req.path))
    if req.path == "/reject" {
        if exists(req.body_file["path"]) { return status(403, "denied") }
        return status(500, "missing upload")
    }
    return req
})
put("/keep/{id}", fn(req: Request) {
    let part = req.body_file
    unwrap(rename(part["path"], "saved.bin"))
    return json(map { "part": part, "body": req.body, "raw": len(req.body_bytes) })
}, map { "body": "file", "max_body": get_env("PART_LIMIT") ?? "1KB", "rate": "off" })
post("/reject", fn(req: Request) { return text("unexpected") }, map { "body": "file" })
post("/limited", fn(req: Request) { return json(req.body_file) }, map { "body": "file", "max_body": 8 })
post("/text", fn(req: Request) { return text(req.body) }, map { "max_body": 4 })
post("/default", fn(req: Request) { return text(req.body) })
post("/once", fn(req: Request) { return json(req.body_file) }, map { "body": "file", "max_body": 0, "rate": "1/day" })
listen(0, map { "fixture": true, "readiness": "json" })
"#;

const FILE_ROUTE: &str = r#"
import { json, text } from "std/http/server"
export let max_body = "4B"
export let max_body_post = "8B"
export let body_post = "file"
export fn post(req: Request) { return json(req.body_file) }
export fn put(req: Request) { return text(req.body) }
"#;

#[test]
fn development_handler_can_post_to_a_spare_worker() {
    // An upload takes the reload worker. That handler stays occupied until
    // the other worker has served the nested request, even under a pause.
    let mut server = Fixture::start(
        r#"
import { fetch } from "std/http"
import { text } from "std/http/server"
post("/echo",fn(req){return text(req.body)})
post("/outer",fn(req){
    let reply=unwrap(fetch(req.body,map {"method":"POST", "body":"nested", "timeout":15}))
    return text(reply["body"])
})
listen(0,map {"fixture":true,"readiness":"json"})
"#,
        &["run"],
        &[
            ("NTNT_WORKERS", "2"),
            ("NTNT_ALLOW_PRIVATE_IPS", "true"),
            ("NO_PROXY", "127.0.0.1"),
            ("NTNT_TIMEOUT", "86400"),
        ],
    );
    let addr = server.ready();
    let result = post(addr, "/outer", format!("http://{addr}/echo").as_bytes());
    assert_eq!(result.status, 200, "{}", server.stderr());
    assert_eq!(result.body, b"nested");
}

#[test]
fn development_reload_applies_body_policy_to_the_first_request() {
    check_development_reload(1);
}

#[test]
fn development_reload_with_two_workers_uses_the_reloaded_handler() {
    check_development_reload(2);
}

fn check_development_reload(workers: usize) {
    use std::fs;
    use std::time::Duration;

    let mut server = Fixture::start_with_command(
        r#"
routes("routes")
print("routes loaded")
listen(0, map { "fixture": true, "readiness": "json" })
"#,
        &[
            ("NTNT_MAX_BODY_SIZE", "4B"),
            ("NTNT_WORKERS", &workers.to_string()),
        ],
        |file| {
            let root = file.parent().unwrap();
            fs::create_dir(root.join("routes")).unwrap();
            fs::create_dir(root.join("incoming")).unwrap();
            fs::create_dir(root.join("middleware")).unwrap();
            fs::write(
                root.join("middleware/check.tnt"),
                r#"export fn middleware(req) {
                    print("middleware #{req.path}")
                    return req
                }"#,
            )
            .unwrap();
            fs::write(
                root.join("routes/index.tnt"),
                r#"export fn get(req) { text("ready") }"#,
            )
            .unwrap();
            let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
            command
                .arg("run")
                .arg(file)
                .current_dir(root)
                .env("NTNT_UPLOAD_DIR", root.join("incoming"));
            command
        },
    );
    let addr = server.ready();
    // Buffered listeners can announce readiness before secondary workers
    // discover routes. Ensure every interpreter loaded the original tree.
    wait_until(|| server.stdout().matches("routes loaded").count() == workers);
    // Each new subdirectory changes the directory count, even on filesystems
    // where creation doesn't advance the parent mtime.
    for (name, body) in [("large", &b"abcdefgh"[..]), ("small", &b"abc"[..])] {
        let dir = server.dir.path().join("routes").join(name);
        fs::create_dir(&dir).unwrap();
        let file = dir.join("[id].tnt");
        fs::write(
            &file,
            r#"
import { json } from "std/http/server"
export let body_post = "file"
export let max_body_post = "8B"
export fn post(req: Request) {
    let size = req.body_file["size"]
    print("handled #{size}")
    return json([req.params.id, size, req.body])
}
"#,
        )
        .unwrap();
        let path = format!("/{name}/42");
        let first = post(addr, &path, body);
        assert_eq!(first.status, 200, "{} {}", first.head, server.stderr());
        let data: serde_json::Value = serde_json::from_slice(&first.body).unwrap();
        assert_eq!(data, serde_json::json!(["42", body.len(), ""]));

        // An in-place edit does not change the directory. Advance the file
        // timestamp explicitly so the first request must see the tighter cap.
        let previous = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(
            &file,
            r#"
export let max_body_post = 2
export fn post(req) { return text(req.body) }
"#,
        )
        .unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(previous + Duration::from_secs(2)))
            .unwrap();
        assert_refused(&post(addr, &path, b"abc"), 2, Some(3));
        assert_echoed(&post(addr, &path, b"ok"), b"ok");
        assert_eq!(
            server
                .stdout()
                .matches(&format!("middleware {path}"))
                .count(),
            2
        );
    }
    assert_eq!(handled(&server), [8, 3]);
}

fn put(addr: SocketAddr, path: &str, body: &[u8]) -> Reply {
    let mut stream = begin_request(
        addr,
        "PUT",
        path,
        &format!("Content-Length: {}", body.len()),
    );
    stream.write_all(body).unwrap();
    reply(stream)
}

fn wait_until(condition: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + HANG_GUARD;
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "upload event timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn exercise_uploads(addr: SocketAddr, root: &std::path::Path) {
    use sha2::{Digest, Sha256};
    use std::fs;

    let incoming = root.join("incoming");
    let entered = root.join("entered");
    let empty = || fs::read_dir(&incoming).unwrap().next().is_none();

    // Byte values include NUL and invalid UTF-8. Distinct blocks expose
    // dropped, repeated and reordered data across write boundaries.
    let mut binary = vec![0u8; 20 * MIB];
    for (i, block) in binary.chunks_mut(4).enumerate() {
        block.copy_from_slice(&(i as u32).to_le_bytes());
    }
    let kept = put(addr, "/keep/42", &binary);
    assert_eq!(kept.status, 200, "{}", String::from_utf8_lossy(&kept.body));
    let json: serde_json::Value = serde_json::from_slice(&kept.body).unwrap();
    assert_eq!(json["body"], "");
    assert_eq!(json["raw"], 0);
    assert_eq!(json["part"]["size"], binary.len());
    assert_eq!(json["part"]["sha256"], hex::encode(Sha256::digest(&binary)));
    let path = std::path::Path::new(json["part"]["path"].as_str().unwrap());
    assert_eq!(
        path.parent().unwrap().canonicalize().unwrap(),
        incoming.canonicalize().unwrap()
    );
    assert!(!path.exists() && empty());
    let saved = root.join("saved.bin");
    assert!(fs::read(&saved).unwrap() == binary);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(saved).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(fs::read_to_string(&entered).unwrap(), "/keep/42");
    fs::remove_file(&entered).unwrap();

    // Never send the remainder of these requests. A refusal that waits to
    // drain, or sends 100 Continue first, fails the test.
    assert_refused(&declare(addr, "/limited", 9), 8, Some(9));
    assert_refused(&declare_and_wait(addr, "/limited", 9), 8, Some(9));
    assert_refused(&begin_chunk(addr, "/limited", 9), 8, None);
    assert_refused(&declare(addr, "/text", 5), 4, Some(5));
    assert_refused(&begin_chunk(addr, "/text", 5), 4, None);
    assert_refused(
        &declare_and_wait(addr, "/default", MIB + 1),
        MIB,
        Some(MIB + 1),
    );
    assert_refused(
        &declare_and_wait(addr, "/reject", MIB + 1),
        MIB,
        Some(MIB + 1),
    );
    assert!(empty() && !entered.exists());

    // Observe an actual partial write before disconnecting. Cleanup must
    // happen without needing a subsequent successful upload.
    let mut partial = begin_post(addr, "/reject", "Content-Length: 1048576");
    partial.write_all(&binary[..256 * 1024]).unwrap();
    wait_until(|| {
        // Windows directory entries can report a stale length while the
        // writer is open. Observe the upload itself before disconnecting.
        fs::read_dir(&incoming).unwrap().any(|entry| {
            let mut file = fs::File::open(entry.unwrap().path()).unwrap();
            let mut prefix = [0u8; 8];
            match file.read_exact(&mut prefix) {
                Ok(()) => {
                    assert_eq!(prefix, binary[..prefix.len()]);
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => false,
                Err(e) => panic!("reading partial upload: {e}"),
            }
        })
    });
    assert!(!entered.exists());
    drop(partial);
    wait_until(empty);
    assert!(!entered.exists());

    fs::remove_dir(&incoming).unwrap();
    assert_refused(&declare(addr, "/limited", 9), 8, Some(9));
    assert_eq!(declare_and_wait(addr, "/limited", 1).status, 500);
    assert!(!entered.exists());
    fs::create_dir(&incoming).unwrap();

    assert_echoed(&post(addr, "/text", b"abcd"), b"abcd");
    assert_eq!(post(addr, "/reject", b"abc").status, 403);
    assert!(empty());
    let uploaded = post_chunked(addr, "/parts", b"\0\xff123456");
    assert_eq!(uploaded.status, 200);
    let info: serde_json::Value = serde_json::from_slice(&uploaded.body).unwrap();
    assert_eq!(info["size"], 8);
    assert_eq!(info["sha256"], hex::encode(Sha256::digest(b"\0\xff123456")));
    assert!(!std::path::Path::new(info["path"].as_str().unwrap()).exists());
    assert!(empty());
    // The ninth byte triggers 413. Writing the chunk trailer after that
    // races the server closing the connection on a correct early refusal.
    assert_refused(&begin_chunk(addr, "/parts", 9), 8, None);
    assert_echoed(&put(addr, "/parts", b"text"), b"text");
    assert_refused(
        &reply(begin_request(addr, "PUT", "/parts", "Content-Length: 5")),
        4,
        Some(5),
    );

    let first = post(addr, "/once", b"");
    let info: serde_json::Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(info["size"], 0);
    assert_eq!(info["sha256"], hex::encode(Sha256::digest([])));
    // Rate limiting runs before the route limit (which would give 413).
    assert_eq!(declare_and_wait(addr, "/once", 1).status, 429);
    assert!(empty());
}

#[test]
fn streamed_uploads_run_and_test() {
    // Run the exact ntnt test listener in its own process so environment
    // settings and OnceLocks cannot race other tests. Its CLI body flag
    // carries text, so drive the listener directly for binary and aborts.
    if let Some(file) = std::env::var_os("NTNT_TEST_UPLOAD_SOURCE") {
        let file = ntnt::source::SourceFile::read(file).unwrap();
        let ((), shutdown) =
            ntnt::interpreter::Interpreter::run_http_test(&file.parse().unwrap(), 0, |addr| {
                exercise_uploads(addr, file.path().parent().unwrap())
            })
            .unwrap();
        shutdown.unwrap();
        return;
    }
    for test_mode in [false, true] {
        let mut server = Fixture::start_with_command(
            UPLOAD_APP,
            &[
                ("NTNT_MAX_BODY_SIZE", "1MB"),
                ("PART_LIMIT", "20MB"),
                ("NTNT_TIMEOUT", "86400"),
                ("NTNT_RATE_LIMIT", "on"),
                ("NTNT_RATE_LIMIT_WRITE", "100/minute"),
                ("NTNT_RATE_LIMIT_HEADERS", "all"),
                ("NTNT_WORKERS", "1"),
            ],
            |file| {
                let root = file.parent().unwrap();
                std::fs::create_dir(root.join("incoming")).unwrap();
                std::fs::create_dir(root.join("routes")).unwrap();
                std::fs::write(root.join("routes/parts.tnt"), FILE_ROUTE).unwrap();
                let mut command = if test_mode {
                    let mut child = Command::new(std::env::current_exe().unwrap());
                    child
                        .args(["--exact", "streamed_uploads_run_and_test", "--nocapture"])
                        .env("NTNT_TEST_UPLOAD_SOURCE", file);
                    child
                } else {
                    let mut child = Command::new(env!("CARGO_BIN_EXE_ntnt"));
                    child.arg("run").arg(file);
                    child
                };
                command
                    .current_dir(root)
                    .env_remove("NTNT_RATE_LIMIT_BURST")
                    .env_remove("NTNT_RATE_LIMIT_EXEMPT")
                    .env("NTNT_UPLOAD_DIR", root.join("incoming"));
                command
            },
        );
        if test_mode {
            assert!(
                server.wait().success(),
                "{} {}",
                server.stdout(),
                server.stderr()
            );
            assert!(server.dir.path().join("saved.bin").is_file());
        } else {
            exercise_uploads(server.ready(), server.dir.path());
        }
    }
}
