//! Hidden files left in a public folder are not served, except `.well-known`.
#[path = "support/system_fixture.rs"]
mod fixture;
use std::io::{Read, Write};

#[test]
fn hidden_files_are_not_served() {
    let dir = tempfile::tempdir().unwrap();
    // The folder itself may be inside a hidden one.
    let public = dir.path().join(".cache").join("public");
    for (path, text) in [
        ("ok.txt", "ok"),
        (".env", "secret"),
        (".git/config", "secret"),
        ("docs/.htpasswd", "secret"),
        (".well-known/security.txt", "ok"),
        (".well-known/.draft", "secret"),
        ("v1.2/notes.txt", "ok"),
    ] {
        let file = public.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let source = format!(
        r#"serve_static("/", r"{}")
listen(0, map {{ "fixture": true, "readiness": "json" }})"#,
        public.display()
    );
    let mut server = fixture::Fixture::start(&source, &["run"], &[]);
    let addr = server.ready();
    for (path, status) in [
        ("/ok.txt", 200),
        ("/.env", 404),
        ("//.env", 404),
        ("/.git/config", 404),
        ("/docs/.htpasswd", 404),
        ("/%2eenv", 404),
        ("/.well-known/security.txt", 200),
        ("/.well-known/.draft", 404),
        ("/v1.2/notes.txt", 200),
    ] {
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(fixture::HANG_GUARD)).unwrap();
        write!(stream, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let got = response.split_whitespace().nth(1).unwrap();
        assert_eq!(got, status.to_string(), "{path}: {response}");
        assert!(!response.contains("secret"), "{path}");
    }
}
