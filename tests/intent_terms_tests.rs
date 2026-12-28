//! Every built-in `.intent` term the reference lists has to resolve, pass when
//! it holds and fail when it doesn't. The same goes for `Constraint:` blocks.
use ntnt::intent::{lint_intent_file, IntentFile};
use serde_json::Value;
use std::process::Command;

const GLOSSARY: &str = r#"## Glossary

| Term | Means |
|------|-------|
| a visitor opens {path} | GET {path} |
| a visitor posts to {path} | POST {path} |
| calling {name} | call: value({name}), source: values.tnt |
| the request succeeds | status 2xx |
| safe page | status 2xx, looks nice |
| empty panel | component.empty_panel |
| nested page | safe page, content-type is html |
| loose page | status 2xx, page as json |
| page as json | looks nice |
| created | GET /missing |

---
"#;

const APP: &str = r#"
import { response, text, json } from "std/http/server"
fn page(status, body) { response(status, map { "content-type": "text/html" }, body) }
get("/ok", fn(req) { page(200, "<p class=\"user_42\">hi</p>") })
get("/created", fn(req) { page(201, "made") })
post("/created", fn(req) { page(202, "made") })
get("/moved", fn(req) { response(302, map { "location": "/ok" }, "") })
get("/missing", fn(req) { page(404, "no") })
get("/down", fn(req) { page(503, "down") })
get("/empty", fn(req) { page(200, "") })
get("/json", fn(req) { response(200, map { "content-type": "application/json" }, "[1, {\"a\": null}]") })
get("/nearly-json", fn(req) { page(200, "{not json}") })
listen(0, map { "readiness": "json", "host": "127.0.0.1" })
"#;

const VALUES: &str = r#"
fn value(name) {
    match name {
        "slug" => "hello-world",
        "shout" => "Hello World_",
        "empty" => "",
        "five" => 5,
        "half" => 5.5,
        _ => "?"
    }
}
"#;

/// Run `ntnt intent check --json` and return each scenario by name.
fn check(features: &str) -> (Value, bool) {
    check_with(features, &[])
}

fn check_with(features: &str, args: &[&str]) -> (Value, bool) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("server.tnt"), APP).unwrap();
    std::fs::write(dir.path().join("values.tnt"), VALUES).unwrap();
    std::fs::write(
        dir.path().join("server.intent"),
        format!("{GLOSSARY}{features}"),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["intent", "check", "server.tnt", "--port", "0", "--json"])
        .args(args)
        .current_dir(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("{e}: {stdout}{}", String::from_utf8_lossy(&output.stderr)));
    (report, output.status.success())
}

/// `(when, outcome)` pairs, one scenario each.
fn scenarios(cases: &[(&str, &str)]) -> String {
    let mut text = "\nFeature: Terms\n  id: feature.terms\n".to_string();
    for (when, outcome) in cases {
        text += &format!("\n  Scenario: {when} {outcome}\n    When {when}\n    → {outcome}\n");
    }
    text
}

fn statuses(report: &Value) -> Vec<(String, String)> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    report["features"][0]["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (text(&s["name"]), text(&s["status"])))
        .collect()
}

#[test]
fn every_documented_term_resolves() {
    let docs: toml::Value = include_str!("../docs/ial.toml").parse().unwrap();
    let mut examples = Vec::new();
    for (section, terms) in docs["standard_terms"].as_table().unwrap() {
        // No intent syntax runs a command yet, and the reference says so.
        if section == "cli" || !terms.is_table() {
            continue;
        }
        for (_, term) in terms.as_table().unwrap().iter() {
            if let Some(example) = term.get("example") {
                examples.push(("a visitor opens /ok", example.as_str().unwrap()));
            }
        }
    }
    assert!(examples.len() > 35, "{}", examples.len());
    let file = format!("{GLOSSARY}{}", scenarios(&examples));
    let intent = IntentFile::parse_content(&file, "server.intent".into()).unwrap();
    let report = lint_intent_file(&intent);
    assert!(report.errors.is_empty(), "{:#?}", report.errors);
}

#[test]
fn terms_pass_when_they_hold() {
    let cases = [
        ("a visitor opens /created", "status 2xx"),
        ("a visitor posts to /created", "status 2xx"),
        ("a visitor posts to /created", "the request succeeds"),
        ("a visitor opens /moved", "status 3xx"),
        ("a visitor opens /missing", "status 4xx"),
        ("a visitor opens /down", "status: 5xx"),
        ("a visitor opens /empty", "body is empty"),
        ("a visitor opens /ok", "body is not empty"),
        ("a visitor opens /ok", r#"body matches "user_\d+""#),
        ("a visitor opens /ok", r#"body matches r"class="user_\d+"""#),
        ("a visitor opens /json", "response is valid JSON"),
        ("a visitor opens /ok", "response time < 600s"),
        ("a visitor opens /ok", "response time < 600000ms"),
        ("checking code quality", "code passes lint"),
        ("calling \"slug\"", "starts with \"hello\""),
        ("calling \"slug\"", "ends with \"world\""),
        ("calling \"slug\"", "does not start with \"-\""),
        ("calling \"slug\"", "does not end with \"-\""),
        ("calling \"slug\"", "does not contain \"--\""),
        ("calling \"slug\"", "is lowercase"),
        ("calling \"slug\"", "is non-empty"),
        ("calling \"slug\"", "uses only [a-z-]"),
        ("calling \"slug\"", "length is at most 11"),
        ("calling \"five\"", "is at least 5"),
        ("calling \"five\"", "is at most 5"),
        ("calling \"half\"", "is at least 5"),
        ("calling \"half\"", "is at most 5.5"),
    ];
    let (report, success) = check(&scenarios(&cases));
    for (name, status) in statuses(&report) {
        assert_eq!(status, "pass", "{name}: {report:#}");
    }
    assert_eq!(statuses(&report).len(), cases.len());
    assert!(success);
}

#[test]
fn terms_fail_when_they_do_not_hold() {
    let cases = [
        ("a visitor opens /down", "status 2xx"),
        ("a visitor opens /ok", "status 3xx"),
        ("a visitor opens /down", "status 4xx"),
        ("a visitor opens /missing", "the request succeeds"),
        ("a visitor opens /ok", "body is empty"),
        ("a visitor opens /empty", "body is not empty"),
        ("a visitor opens /ok", r#"body matches "user_[a-z]+""#),
        ("a visitor opens /ok", r#"body matches "user_(""#),
        ("a visitor opens /nearly-json", "response is valid JSON"),
        ("a visitor opens /ok", "response time < 0.000001ms"),
        ("calling \"shout\"", "starts with \"hello\""),
        ("calling \"shout\"", "ends with \"world\""),
        ("calling \"shout\"", "does not start with \"H\""),
        ("calling \"shout\"", "does not end with \"_\""),
        ("calling \"shout\"", "does not contain \" \""),
        ("calling \"shout\"", "is lowercase"),
        ("calling \"empty\"", "is non-empty"),
        ("calling \"shout\"", "uses only [a-z]"),
        ("calling \"shout\"", "length is at most 11"),
        ("calling \"five\"", "is at least 6"),
        ("calling \"half\"", "is at most 5"),
        ("calling \"slug\"", "is at least 1"),
    ];
    let (report, success) = check(&scenarios(&cases));
    for (name, status) in statuses(&report) {
        assert_eq!(status, "fail", "{name}: {report:#}");
    }
    assert_eq!(statuses(&report).len(), cases.len());
    assert!(!success);
}

const SITE: &str = r#"
Feature: Home
  id: feature.home

  Scenario: Home loads
    When a visitor opens /ok
    → status 200

Feature: API
  id: feature.api

  Scenario: API loads
    When a visitor opens /json
    → status 200

  Scenario: Slugs
    When calling "slug"
    → is lowercase
"#;

fn rule(applies_to: &str, checks: &str) -> String {
    format!("Constraint: House rule\n  description: \"d\"\n  applies_to: [{applies_to}]\n\n  {checks}\n")
}

#[test]
fn a_constraint_checks_every_http_scenario_it_lists() {
    // With and without a separator, and before or after the features.
    let html = rule("feature.home", "→ content-type is html");
    for file in [
        format!("{SITE}\n---\n\n{html}"),
        format!("{SITE}\n{html}"),
        format!("{html}{SITE}"),
    ] {
        let (report, success) = check(&file);
        assert!(success, "{report:#}");
        let checks = |feature: usize, scenario: usize| {
            report["features"][feature]["scenarios"][scenario]["test_result"]["assertions"]
                .to_string()
                .matches("(Constraint: House rule)")
                .count()
        };
        assert_eq!((checks(0, 0), checks(1, 0)), (1, 0), "{report:#}");
    }

    let both = rule("feature.home, feature.api", "→ content-type is html");
    let (report, success) = check(&format!("{SITE}\n{both}"));
    assert!(!success);
    let status = |feature: usize, scenario: usize| {
        report["features"][feature]["scenarios"][scenario]["status"].clone()
    };
    assert_eq!(status(0, 0), "pass");
    assert_eq!(status(1, 0), "fail", "{report:#}");
    // It is a rule about responses, so a function scenario is left alone.
    assert_eq!(status(1, 1), "pass", "{report:#}");
}

#[test]
fn a_constraint_on_the_status_replaces_only_the_usual_one() {
    let site = "\nFeature: Pages\n  id: feature.pages\n\n  Scenario: Unnamed\n    When GET /created\n    → body contains \"made\"\n\n  Scenario: Named\n    When GET /created\n    → status 200\n";
    for (rule_status, unnamed) in [("status 2xx", "pass"), ("status 3xx", "fail")] {
        let rule = rule("feature.pages", &format!("→ {rule_status}"));
        let (report, _) = check(&format!("{site}\n{rule}"));
        let expected = [("Unnamed", unnamed), ("Named", "fail")];
        let expected = expected.map(|(name, status)| (name.to_string(), status.to_string()));
        assert_eq!(statuses(&report), expected, "{rule_status}: {report:#}");
    }
}

#[test]
fn a_constraint_that_cannot_apply_is_never_a_pass() {
    let native = SITE.replace("feature.api", "feature.pages")
        + "\nFeature: Library\n  id: feature.library\n\n  Scenario: More slugs\n    When calling \"slug\"\n    → is lowercase\n\n";
    let component = SITE.to_string()
        + "\nComponent: Empty Panel\n  id: component.empty_panel\n  description: \"Not described yet\"\n";
    for (site, constraint, reason) in [
        (SITE, rule("feature.typo", "→ status 2xx"), "feature.typo"),
        (SITE, rule("", "→ status 2xx"), "applies_to"),
        (SITE, rule("feature.home", "→ looks nice"), "looks nice"),
        // One part of a term is unknown, however deep it is.
        (SITE, rule("feature.home", "→ safe page"), "looks nice"),
        (SITE, rule("feature.home", "→ nested page"), "looks nice"),
        // The file defines `page as json`, so a loose match is no substitute.
        (SITE, rule("feature.home", "→ loose page"), "looks nice"),
        (
            SITE,
            rule("feature.home", "→ code passes lint"),
            "on an HTTP response",
        ),
        (
            component.as_str(),
            rule("feature.home", "→ status 2xx\n  → empty panel"),
            "checks nothing",
        ),
        (
            native.as_str(),
            rule("feature.library", "→ status 2xx"),
            "no HTTP scenario",
        ),
        (
            SITE,
            rule(
                "feature.home",
                "Scenario: Own\n    When a visitor opens /ok",
            ),
            "its own Scenario",
        ),
    ] {
        let file = format!("{site}\n{constraint}");
        let intent =
            IntentFile::parse_content(&format!("{GLOSSARY}{file}"), "server.intent".into())
                .unwrap();
        let lint = lint_intent_file(&intent);
        assert_eq!(lint.errors.len(), 1, "{:#?}", lint.errors);
        assert!(lint.errors[0].detail.contains(reason), "{:?}", lint.errors);
        // Also when only one case runs, one the rule may not list.
        for args in [&[][..], &["--case", "Slugs"]] {
            let (report, success) = check_with(&file, args);
            assert!(!success, "{args:?} {report:#}");
            assert!(report.to_string().contains(reason), "{report:#}");
        }
    }
    // A sound rule about another feature doesn't affect the case.
    let file = format!("{SITE}\n{}", rule("feature.home", "→ status 404"));
    let (report, success) = check_with(&file, &["--case", "Slugs"]);
    assert!(success, "{report:#}");

    // A rule that only documents something is allowed, with a warning.
    let prose = format!("{SITE}\n{}", rule("feature.home", ""));
    let intent =
        IntentFile::parse_content(&format!("{GLOSSARY}{prose}"), "server.intent".into()).unwrap();
    let lint = lint_intent_file(&intent);
    assert!(lint.errors.is_empty(), "{:#?}", lint.errors);
    assert!(lint.warnings.iter().any(|w| w.kind == "vacuous_constraint"));
    assert!(check(&prose).1);
}

#[test]
fn the_reason_a_constraint_cannot_apply_is_printed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("server.tnt"), APP).unwrap();
    std::fs::write(dir.path().join("values.tnt"), VALUES).unwrap();
    let rule = rule("feature.typo", "→ status 2xx");
    let file = format!("{GLOSSARY}{SITE}\n{rule}");
    std::fs::write(dir.path().join("server.intent"), file).unwrap();
    for verbosity in [&[][..], &["-v"], &["-vv"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["intent", "check", "server.tnt", "--port", "0"])
            .args(verbosity)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!output.status.success(), "{text}");
        let reason = "no feature has the id `feature.typo`";
        assert_eq!(text.matches(reason).count(), 1, "{verbosity:?} {text}");
    }
}

#[test]
fn a_scenario_can_name_its_method() {
    let cases = [
        ("GET /created", "status 201"),
        ("POST /created", "status 202"),
    ];
    let (report, success) = check(&scenarios(&cases));
    assert!(success, "{report:#}");
}
