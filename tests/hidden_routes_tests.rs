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
get("/{year: Int}/a/b/c", page)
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
            "[WARN] GET /about/x/y/z never runs: GET /{year: Int}/a/b/c is registered first and refuses it with a 400",
        ],
        "{err}"
    );
}

#[test]
fn a_hidden_file_route_is_named_with_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let blog = dir.path().join("routes").join("blog");
    std::fs::create_dir_all(&blog).unwrap();
    let page = "import { text } from \"std/http/server\"\nfn get(req) { return text(\"ok\") }\n";
    for name in ["[slug].tnt", "about.tnt", "index.tnt"] {
        std::fs::write(blog.join(name), page).unwrap();
    }
    let source = format!(
        "routes(r\"{}\")\nlisten(0, map {{ \"readiness\": \"json\" }})\n",
        dir.path().join("routes").display()
    );
    let mut server = fixture::Fixture::start(&source, &["run"], &[]);
    server.ready();
    let err = server.stderr();
    let hidden: Vec<_> = err.lines().filter(|l| l.contains("never runs")).collect();
    assert_eq!(hidden.len(), 1, "{err}");
    assert!(
        hidden[0].starts_with("[WARN] GET /blog/about (") && hidden[0].contains("about.tnt)"),
        "{err}"
    );
}
