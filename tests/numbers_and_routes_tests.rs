//! Numbers of both types together, and route parameters lint can name.
use std::process::{Command, Output};

fn ntnt(command: &str, mode: &str, files: &[(&str, &str)]) -> (Output, String) {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .arg(command)
        .arg(dir.path().join(files[0].0))
        .env("NTNT_TYPE_MODE", mode)
        .env("NTNT_LINT_MODE", "default")
        .output()
        .unwrap();
    let out = String::from_utf8(output.stdout.clone()).unwrap();
    (output, out)
}

#[test]
fn math_builtins_can_be_imported_with_the_rest_of_std_math() {
    let source = r#"
import { abs, ceil, clamp, floor, max, min, pow, round, sign, sqrt, trunc, sin, PI } from "std/math"
import "std/math" as math
print(str(abs(-2)) + " " + str(ceil(1.2)) + " " + str(clamp(5, 0.0, 3)) + " " + str(floor(1.8)))
print(str(max(1, 2)) + " " + str(min(1, 2)) + " " + str(pow(2, 3)) + " " + str(round(2.345, 1)))
print(str(sign(-3)) + " " + str(sqrt(9)) + " " + str(trunc(1.9)) + " " + str(math.sqrt(16)))
"#;
    let (output, out) = ntnt("run", "strict", &[("app.tnt", source)]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    let numbers: Vec<f64> = out.split_whitespace().map(|n| n.parse().unwrap()).collect();
    assert_eq!(
        numbers,
        [2.0, 2.0, 3.0, 1.0, 2.0, 1.0, 8.0, 2.3, -1.0, 3.0, 1.0, 4.0]
    );
    let (_, report) = ntnt("lint", "strict", &[("app.tnt", source)]);
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["summary"]["errors"], 0, "{report}");
}

#[test]
fn a_promotion_warning_names_each_place_and_its_types() {
    let files = [
        (
            "app.tnt",
            "import { half } from \"./lib\"\nlet n = 3\nfor i in [1, 2] { print(str(half(n) - n)) }\n",
        ),
        ("lib.tnt", "fn half(n) {\n    return n / 2.0\n}\n"),
    ];
    let (output, out) = ntnt("run", "warn", &files);
    let err = String::from_utf8(output.stderr).unwrap();
    assert_eq!(out, "-1.5\n-1.5\n", "{err}");
    let warnings: Vec<_> = err.lines().filter(|l| l.contains("promotion")).collect();
    assert_eq!(warnings.len(), 2, "each place once: {err}");
    assert!(
        warnings[0].contains("(Int / Float)") && warnings[0].contains("lib.tnt, line 2)"),
        "{err}"
    );
    assert!(
        warnings[1].contains("(Float - Int)") && warnings[1].contains("app.tnt, line 3)"),
        "{err}"
    );
    let (output, _) = ntnt("run", "strict", &files);
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(
        !output.status.success() && err.contains("(Int / Float)"),
        "{err}"
    );
}

#[test]
fn lint_names_colon_route_parameters() {
    let source = r#"
import { text } from "std/http/server"
import { get as fetch_key } from "std/kv"
fn page(req) { return text("ok") }
get("/dashboard/:id", page)
post("/teams/{team}/:member_id/edit", page)
get("/v1/jobs/{id}:cancel", page)
// get("/teams/:id", page)
get("/teams/:id", page)
post("/teams/:id", page)
get("/time/:30", page)
get("/users/{id}", page)
let stored = map { "/x/:id": 1 }
listen(8080)
"#;
    let (_, report) = ntnt("lint", "warn", &[("app.tnt", source)]);
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    let found: Vec<_> = report["files"][0]["issues"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|issue| issue["rule"] == "route_param_syntax")
        .collect();
    assert_eq!(found.len(), 4, "{report}");
    for (issue, (name, line)) in
        found
            .iter()
            .zip([("{id}", 5), ("{member_id}", 6), ("{id}", 9), ("{id}", 10)])
    {
        assert_eq!(issue["severity"], "warning");
        assert_eq!(issue["line"], line, "{issue}");
        assert!(issue["message"].as_str().unwrap().contains(name), "{issue}");
    }
}
