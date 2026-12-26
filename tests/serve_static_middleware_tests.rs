//! `serve_static(prefix, dir, map { "middleware": true })` runs middleware
//! before every file, by the name middleware was asked about.
#[path = "support/system_fixture.rs"]
mod fixture;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;

fn request(addr: SocketAddr, line: &str, headers: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, fixture::HANG_GUARD).unwrap();
    stream.set_read_timeout(Some(fixture::HANG_GUARD)).unwrap();
    stream.set_write_timeout(Some(fixture::HANG_GUARD)).unwrap();
    write!(
        stream,
        "{line} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, raw)
}

const MEMBER: &str = "Cookie: member\r\n";
const MODES: [&[(&str, &str)]; 2] = [&[], &[("NTNT_ENV", "production"), ("NTNT_WORKERS", "2")]];

/// Signs visitors in for `/members` except `/members/logo.svg`.
const SOURCE: &str = r#"
import { text, response } from "std/http/server"
fn check(req) {
    if starts_with(req.path, "/members") && req.path != "/members/logo.svg" && (req.headers["cookie"] ?? "") != "member" {
        return response(401, map { "x-seen": req.path }, "sign in")
    }
    return req
}
use_middleware(check)
get("/members/route", fn(req) { text("route") })
serve_static("/", "./public")
serve_static("/members", "./public/members", map { "middleware": true })
serve_static("/typed", "./public/members", map { "middleware": true, "extensions": ["css"] })
listen(0, map { "fixture": true, "readiness": "json" })
"#;

fn start(source: &str, env: &[(&str, &str)]) -> (fixture::Fixture, SocketAddr) {
    let source = source.replacen(
        "\nfn check",
        "\nimport { starts_with } from \"std/string\"\nfn check",
        1,
    );
    let mut server = fixture::Fixture::start(&source, &["run"], env);
    populate(server.dir.path());
    let addr = server.ready();
    (server, addr)
}

fn populate(dir: &Path) {
    let members = dir.join("public/members");
    fs::create_dir_all(members.join("sub")).unwrap();
    fs::write(dir.join("public/open.txt"), "open").unwrap();
    fs::write(members.join("list.txt"), "SECRET list").unwrap();
    fs::write(members.join("sub/a.css"), "SECRET css").unwrap();
    fs::write(members.join("logo.svg"), "<svg/>").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(members.join("list.txt"), dir.join("public/link.txt")).unwrap();
        symlink(members.join("sub"), members.join("alias")).unwrap();
    }
}

#[test]
fn middleware_decides_for_every_file_in_the_folder() {
    for env in MODES {
        let (_server, addr) = start(SOURCE, env);
        // A refusal is the same whether or not the file exists.
        for path in ["/members/list.txt", "/members/sub/a.css", "/members/none"] {
            let (status, text) = request(addr, &format!("GET {path}"), "");
            assert_eq!(status, 401, "{env:?} {path}: {text}");
            assert!(!text.contains("SECRET"), "{text}");
        }
        assert_eq!(request(addr, "HEAD /members/list.txt", "").0, 401);

        let (status, text) = request(addr, "GET /members/list.txt", MEMBER);
        assert_eq!(status, 200, "{env:?}: {text}");
        assert!(text.ends_with("SECRET list"), "{text}");
        let lower = text.to_lowercase();
        assert!(lower.contains("content-type: text/plain"), "{text}");
        assert!(lower.contains("cache-control: private, no-cache"), "{text}");
        let (status, text) = request(addr, "GET /members/none", MEMBER);
        assert_eq!(status, 404);
        let private = "cache-control: private, no-cache";
        assert!(text.to_lowercase().contains(private), "{text}");
        let part = format!("{MEMBER}Range: bytes=7-10\r\nAccept-Encoding: gzip\r\n");
        let (status, text) = request(addr, "GET /members/list.txt", &part);
        assert!(status == 206 && text.ends_with("list"), "{text}");
        let (status, text) = request(addr, "HEAD /members/list.txt", MEMBER);
        assert!(status == 200 && !text.contains("SECRET"), "{text}");

        // The rest of the app is unchanged.
        assert_eq!(request(addr, "GET /open.txt", "").0, 200);
        assert_eq!(request(addr, "GET /members/logo.svg", "").0, 200);
        let (status, text) = request(addr, "GET /members/route", MEMBER);
        assert!(status == 200 && text.contains("route"), "{text}");
        assert_eq!(request(addr, "GET /typed/sub/a.css", "").0, 200);
        assert_eq!(request(addr, "GET /typed/list.txt", "").0, 404);
    }
}

#[test]
fn no_other_name_reaches_a_file_middleware_protects() {
    for env in MODES {
        let (_server, addr) = start(SOURCE, env);
        for path in [
            "//members/list.txt",
            "/./members/list.txt",
            "/members//list.txt",
            "/members/./list.txt",
            "/members/sub/../list.txt",
            "/members/%6cist.txt",
            "/MEMBERS/list.txt",
            "/members/LIST.txt",
            "/members/logo.svg/../list.txt",
            "/link.txt",
        ] {
            let (status, text) = request(addr, &format!("GET {path}"), "");
            assert!(
                [401, 404].contains(&status) && !text.contains("SECRET"),
                "{env:?} {path}: {text}"
            );
        }
        // Middleware saw the name of the file it refused.
        let (_, text) = request(addr, "GET /members//list.txt", "");
        assert!(text.contains("x-seen: /members/list.txt"), "{text}");
        // Even a signed-in visitor can't use a name middleware can't recognize.
        for path in [
            "/members/./list.txt",
            "/members/list.txt/",
            "/members/alias/a.css",
        ] {
            assert_eq!(
                request(addr, &format!("GET {path}"), MEMBER).0,
                404,
                "{path}"
            );
        }
        assert_eq!(request(addr, "GET /members//list.txt", MEMBER).0, 200);
    }
}

#[test]
fn a_failing_check_refuses_and_requests_are_rate_limited() {
    let source = SOURCE.replace("return req\n", "return missing\n");
    let (_server, addr) = start(&source, MODES[1]);
    let (status, text) = request(addr, "GET /members/list.txt", MEMBER);
    assert!(status == 500 && !text.contains("SECRET"), "{text}");

    let mut env = MODES[1].to_vec();
    env.extend([
        ("NTNT_RATE_LIMIT", "on"),
        ("NTNT_RATE_LIMIT_READ", "1/hour"),
    ]);
    let (_server, addr) = start(SOURCE, &env);
    assert_eq!(request(addr, "GET /members/list.txt", "").0, 401);
    assert_eq!(request(addr, "GET /members/list.txt", MEMBER).0, 429);
    assert_eq!(request(addr, "GET /open.txt", "").0, 200);
}

/// A folder that runs middleware owns its prefix, in any mount order. Public
/// folders answer there only with a longer prefix.
#[test]
fn a_protected_folder_owns_its_prefix() {
    let mounts = [
        r#"serve_static("/", "./public", map { "extensions": ["css"] })"#,
        r#"serve_static("/members", "./public/members", map { "middleware": true, "extensions": ["txt"] })"#,
        r#"serve_static("/members", "./extra")"#,
        r#"serve_static("/members/shared", "./shared")"#,
        // Also protected, further out, and holding the same files.
        r#"serve_static("/", "./public", map { "middleware": true })"#,
    ];
    let first = SOURCE.find("serve_static").unwrap();
    let listen = SOURCE.find("listen(").unwrap();
    for order in [[0, 1, 2, 3, 4], [4, 3, 2, 1, 0]] {
        let mounts = order.map(|i| mounts[i]).join("\n");
        let source = format!("{}{mounts}\n{}", &SOURCE[..first], &SOURCE[listen..]);
        for env in MODES {
            let (server, addr) = start(&source, env);
            for name in [
                "extra/more.txt",
                "extra/shared/open.css",
                "public/site.css",
                "shared/open.css",
            ] {
                let file = server.dir.path().join(name);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, name).unwrap();
            }
            for (path, signed_out, member) in [
                ("/members/list.txt", 401, 200),
                ("//members/list.txt", 401, 200),
                ("/members/more.txt", 401, 404),
                ("/members/sub/a.css", 401, 404),
                ("/members/sub", 401, 404),
                ("/members/shared/none.css", 401, 404),
                ("/members/shared/open.css", 200, 200),
                ("/site.css", 200, 200),
            ] {
                let get = format!("GET {path}");
                assert_eq!(request(addr, &get, "").0, signed_out, "{order:?} {path}");
                assert_eq!(request(addr, &get, MEMBER).0, member, "{order:?} {path}");
            }
            let (_, text) = request(addr, "GET /members/shared/open.css", "");
            assert!(
                text.contains("\r\n\r\nshared/open.css"),
                "{order:?}: {text}"
            );
        }
    }
}

fn edit(file: &Path, text: &str) {
    let previous = fs::metadata(file).unwrap().modified().unwrap();
    fs::write(file, text).unwrap();
    let later = previous + std::time::Duration::from_secs(2);
    fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(later))
        .unwrap();
}

/// A library edit reloads code without registering any folder again.
#[test]
fn a_library_edit_keeps_files_available_under_the_new_check() {
    let source = SOURCE
        .replace("use_middleware(check)", "libs(\"lib/\")\nuse_middleware(fn(req) {\n    if req.path == \"/members/list.txt\" && !allowed() { return response(403, map {}, \"no\") }\n    return check(req)\n})");
    let source = source.replacen(
        "\nfn check",
        "\nimport { starts_with } from \"std/string\"\nfn check",
        1,
    );
    let dir_ready = |dir: &Path| {
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::write(
            dir.join("lib/rule.tnt"),
            "export fn allowed() { return true }\n",
        )
        .unwrap();
    };
    let mut server = fixture::Fixture::start_with_command(&source, &[], |file| {
        dir_ready(file.parent().unwrap());
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command.arg("run").arg(file);
        command
    });
    populate(server.dir.path());
    let addr = server.ready();
    let get = || request(addr, "GET /members/list.txt", MEMBER);
    assert_eq!(get().0, 200);
    let rule = server.dir.path().join("lib/rule.tnt");
    edit(&rule, "export fn allowed() { return false }\n");
    assert_eq!(get().0, 403);
    edit(&rule, "export fn allowed() { return 1 == 1 }\n");
    assert_eq!(get().0, 200);
}

#[test]
fn a_development_edit_applies_to_the_next_request() {
    let (server, addr) = start(SOURCE, &[("NTNT_WORKERS", "2")]);
    fs::create_dir(server.dir.path().join("moved")).unwrap();
    fs::write(server.dir.path().join("moved/list.txt"), "moved").unwrap();
    let get = || request(addr, "GET /members/list.txt", MEMBER);
    assert!(get().1.ends_with("SECRET list"));

    let app = server.dir.path().join("fixture.tnt");
    let edited = fs::read_to_string(&app).unwrap().replace(
        r#""/members", "./public/members""#,
        r#""/members", "./moved""#,
    );
    edit(&app, &edited);
    let (status, text) = get();
    assert!(status == 200 && text.ends_with("moved"), "{text}");
}
