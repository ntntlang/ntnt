//! Startup names routes that an earlier parameter route always answers.
#[path = "support/system_fixture.rs"]
mod fixture;

const SOURCE: &str = r#"
import { text } from "std/http/server"
import { broadcast } from "std/concurrent"
// Makes readiness wait until every worker has run this file.
let bus = broadcast("ready")
fn page(req) { return text("ok") }
get("/blog/{slug}", page)
get("/blog/about", page)
post("/blog/new", page)
get("/teams/me", page)
get("/teams/{id}", page)
get("/teams/{id}/{tab}", page)
get("/teams/{id}/edit", page)
get("/{area}/{page}/x", page)
get("/{area}/list/{id}", page)
get("/items/{id}", page)
get("/items/{name}", page)
get("/orders/{id: Int}", page)
get("/orders/new", page)
get("/orders/7", page)
// This one refuses only addresses that end in /a/b/c.
get("/{year: Int}/a/b/c", page)
get("/about/a/b/c", page)
get("/about/x/y/z", page)
get("/2026/x/y/z", page)
listen(0, map { "readiness": "json" })
"#;

#[test]
fn startup_names_each_hidden_route_once() {
    let env = [("NTNT_ENV", "production"), ("NTNT_WORKERS", "3")];
    let mut server = fixture::Fixture::start(SOURCE, &["run"], &env);
    server.ready();
    let err = server.stderr();
    // Leave out the file, whose directory changes from run to run.
    let hidden: Vec<_> = err
        .lines()
        .filter_map(|line| line.split_once(" never runs"))
        .map(|(route, reason)| {
            let (route, file) = route.split_once(" (").unwrap();
            assert!(file.ends_with("fixture.tnt)"), "{err}");
            format!("{route} never runs{reason}")
        })
        .collect();
    assert_eq!(
        hidden,
        [
            "[WARN] GET /blog/about never runs: GET /blog/{slug} is registered first and answers it",
            "[WARN] GET /teams/{id}/edit never runs: GET /teams/{id}/{tab} is registered first and answers it",
            "[WARN] GET /orders/new never runs: GET /orders/{id: Int} is registered first and refuses it with a 400",
            "[WARN] GET /orders/7 never runs: GET /orders/{id: Int} is registered first and answers it",
            "[WARN] GET /about/a/b/c never runs: GET /{year: Int}/a/b/c is registered first and refuses it with a 400",
        ],
        "{err}"
    );
}

/// Write route files that each answer with their own name, and serve them.
fn serve(files: &[&str], before: &str) -> (tempfile::TempDir, fixture::Fixture) {
    let dir = tempfile::tempdir().unwrap();
    let routes = dir.path().join("routes");
    for name in files {
        let file = routes.join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let handlers: String = ["get", "put"]
            .map(|method| format!("fn {method}(req) {{ return text(\"{method} {name}\") }}\n"))
            .concat();
        let page = format!("import {{ text }} from \"std/http/server\"\n{handlers}");
        std::fs::write(file, page).unwrap();
    }
    let source = format!(
        "import {{ text }} from \"std/http/server\"\n{before}\nroutes(r\"{}\")\nlisten(0, map {{ \"readiness\": \"json\", \"host\": \"127.0.0.1\" }})\n",
        routes.display()
    );
    let server = fixture::Fixture::start(&source, &["run"], &[]);
    (dir, server)
}

#[test]
fn a_page_with_fixed_text_answers_before_a_parameter() {
    let (_dir, mut server) = serve(
        &[
            "[page].tnt",
            "about.tnt",
            "blog/[slug].tnt",
            "blog/about.tnt",
            "blog/feed.xml.tnt",
            "blog/index.tnt",
            "[area]/list.tnt",
            "teams/[id]/[tab].tnt",
            "teams/[id]/edit.tnt",
            "teams/mine/[tab].tnt",
        ],
        "",
    );
    let addr = server.ready();
    let client = reqwest::blocking::Client::new();
    for (path, file) in [
        ("about", "about.tnt"),
        ("other", "[page].tnt"),
        ("blog", "blog/index.tnt"),
        ("blog/about", "blog/about.tnt"),
        ("blog/feed.xml", "blog/feed.xml.tnt"),
        ("blog/a-post", "blog/[slug].tnt"),
        // The leftmost difference decides.
        ("blog/list", "blog/[slug].tnt"),
        ("shop/list", "[area]/list.tnt"),
        ("teams/7/edit", "teams/[id]/edit.tnt"),
        ("teams/7/files", "teams/[id]/[tab].tnt"),
        ("teams/mine/edit", "teams/mine/[tab].tnt"),
    ] {
        for method in ["get", "put"] {
            let verb = method.to_uppercase().parse().unwrap();
            let url = format!("http://{addr}/{path}");
            let body = client.request(verb, url).send().unwrap().text().unwrap();
            assert_eq!(body, format!("{method} {file}"), "{path}");
        }
    }
    let err = server.stderr();
    assert!(!err.contains("never runs"), "{err}");
}

#[test]
fn a_typed_parameter_refuses_only_its_own_addresses() {
    // In code, because Windows allows no colon in a file name.
    let typed = "get(\"/{year: Int}/edit\", fn(req) { return text(\"typed\") })";
    let (_dir, mut server) = serve(&["[any]/[page].tnt"], typed);
    let addr = server.ready();
    for (path, status, body) in [
        ("foo/view", 200, "get [any]/[page].tnt"),
        ("2026/view", 200, "get [any]/[page].tnt"),
        ("2026/edit", 200, "typed"),
        ("foo/edit", 400, ""),
    ] {
        let response = reqwest::blocking::get(format!("http://{addr}/{path}")).unwrap();
        assert_eq!(response.status(), status, "{path}");
        assert!(response.text().unwrap().contains(body), "{path}");
    }
}

#[test]
fn a_hidden_file_route_is_named_with_its_file() {
    // Routes registered in code still come first, in the order they are written.
    let (_dir, mut server) = serve(
        &["blog/about.tnt"],
        "get(\"/blog/{slug}\", fn(req) { return text(\"code\") })",
    );
    server.ready();
    let err = server.stderr();
    let hidden: Vec<_> = err.lines().filter(|l| l.contains("never runs")).collect();
    assert_eq!(hidden.len(), 1, "{err}");
    assert!(
        hidden[0].starts_with("[WARN] GET /blog/about (") && hidden[0].contains("about.tnt)"),
        "{err}"
    );
}
