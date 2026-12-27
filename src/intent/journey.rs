//! Opt-in ordered HTTP cases. Only the authored plan crosses into the child;
//! the result contains observations, never cookies, form values or bodies.
mod fixture;
mod http;

use super::{Assertion, IntentError, IntentFile};
pub(super) use fixture::run;
pub use fixture::{run_child, Fixture};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    steps: Vec<Step>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Step {
    line: usize,
    method: Method,
    path: String,
    client: String,
    fields: Vec<(String, Field)>,
    captures: Vec<(String, Capture)>,
    checks: Vec<Assertion>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Method {
    Get,
    Post,
}
impl Method {
    fn name(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Field {
    Literal(String),
    From(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Capture {
    Form(String, String),
    Json(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    MissingApp,
    Unsupported,
    Startup,
    StartupTimeout,
    InvalidReadiness,
    ChildExit,
    Timeout,
    Interrupted,
    Cleanup,
    Teardown,
    Transport,
    RequestTimeout,
    ResponseLimit,
    InvalidResponse,
    Capture,
    InvalidPath,
    Assertion,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Pass,
    Fail,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepResult {
    pub line: usize,
    method: Method,
    pub outcome: Outcome,
    pub status: Option<u16>,
    pub passed_assertions: usize,
    pub failed_assertions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub steps: Vec<StepResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

impl Report {
    fn pending(plan: &Plan) -> Self {
        Self {
            steps: plan
                .steps
                .iter()
                .map(|s| StepResult {
                    line: s.line,
                    method: s.method,
                    outcome: Outcome::Blocked,
                    status: None,
                    passed_assertions: 0,
                    failed_assertions: 0,
                    failure: None,
                })
                .collect(),
            failure: None,
        }
    }
    pub(super) fn failed(plan: &Plan, failure: Failure) -> Self {
        Self {
            failure: Some(failure),
            ..Self::pending(plan)
        }
    }
    pub fn passed(&self) -> bool {
        self.failure.is_none()
            && !self.steps.is_empty()
            && self.steps.iter().all(|s| {
                s.outcome == Outcome::Pass
                    && s.passed_assertions > 0
                    && s.failed_assertions == 0
                    && s.failure.is_none()
            })
    }
    pub fn display(&self, name: &str) {
        println!(
            "Journey: {name:?} ({})",
            if self.passed() { "pass" } else { "fail" }
        );
        if let Some(reason) = self.failure {
            println!("  Fixture: {reason:?}");
        }
        for (i, step) in self.steps.iter().enumerate() {
            let status = step
                .status
                .map(|s| format!(" HTTP {s}"))
                .unwrap_or_default();
            let reason = step.failure.map(|f| format!(": {f:?}")).unwrap_or_default();
            println!(
                "  Step {} (line {}): {}{} {:?}{} ({} passed, {} failed)",
                i + 1,
                step.line,
                step.method.name(),
                status,
                step.outcome,
                reason,
                step.passed_assertions,
                step.failed_assertions
            );
        }
    }
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn segment(s: &str) -> bool {
    !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b))
}

fn path_ref(part: &str) -> Option<&str> {
    part.strip_prefix('{')?.strip_suffix('}')
}

fn valid_path(path: &str, bound: &HashSet<String>) -> bool {
    path.len() <= 2048
        && path.starts_with('/')
        && !path.contains("//")
        && path
            .split('/')
            .all(|part| segment(part) || path_ref(part).is_some_and(|name| bound.contains(name)))
}

pub(super) fn is_directive(text: &str) -> bool {
    matches!(
        text.split_whitespace().next(),
        Some("GET" | "POST" | "field" | "capture")
    ) || text.starts_with('→')
        || text.starts_with("->")
}

pub(super) fn invalid(line: usize, message: &str) -> IntentError {
    IntentError::ParserError {
        line,
        column: 1,
        message: format!("Journey: {message}"),
    }
}

impl Plan {
    pub(super) fn parse<'a>(
        name: &str,
        start: usize,
        lines: &mut std::iter::Peekable<impl Iterator<Item = (usize, &'a str)> + Clone>,
    ) -> Result<Self, IntentError> {
        if name.is_empty() || name.len() > 160 || name.chars().any(char::is_control) {
            return Err(invalid(start, "expected a short case name"));
        }
        let mut steps: Vec<Step> = Vec::new();
        let mut bound = HashSet::new();
        let mut bytes = 0;
        while let Some(&(index, raw)) = lines.peek() {
            let text = raw.trim();
            // A Markdown comment such as "## Glossary checks" must not hide
            // the next request. Hand back only a table or binding section.
            if text.starts_with("## Glossary") {
                let next = lines
                    .clone()
                    .skip(1)
                    .map(|(_, line)| line.trim())
                    .find(|line| {
                        !line.is_empty()
                            && (!line.starts_with('#') || line.starts_with("## Glossary"))
                    });
                if next.is_some_and(|line| {
                    if text.contains("[Technical Bindings]") {
                        !line.starts_with('#') && line.ends_with(':')
                    } else {
                        line.starts_with('|')
                    }
                }) {
                    break;
                }
            }
            if text == "---"
                || [
                    "Feature:",
                    "Scenario:",
                    "Journey:",
                    "Component:",
                    "test:",
                    "Test Cases:",
                    "Test Data:",
                    "Invariant:",
                    "Constraint:",
                ]
                .iter()
                .any(|key| text.starts_with(key))
            {
                break;
            }
            lines.next();
            if text.is_empty() || text.starts_with('#') {
                continue;
            }
            let line = index + 1;
            bytes += text.len();
            if bytes > 65536 || text.len() > 4096 {
                return Err(invalid(line, "plan exceeds size limit"));
            }
            let words: Vec<_> = text.split_whitespace().collect();
            if matches!(words.first(), Some(&"GET" | &"POST")) {
                if steps.len() >= 32 {
                    return Err(invalid(line, "at most 32 steps"));
                }
                let (path, client) = match words.as_slice() {
                    [_, path] => (*path, "default"),
                    [_, path, "as", client] if identifier(client) => (*path, *client),
                    _ => return Err(invalid(line, "expected GET or POST /path [as client]")),
                };
                if !valid_path(path, &bound) {
                    return Err(invalid(
                        line,
                        "expected a local path with previously captured segments",
                    ));
                }
                let method = if words[0] == "GET" {
                    Method::Get
                } else {
                    Method::Post
                };
                steps.push(Step {
                    line,
                    method,
                    path: path.into(),
                    client: client.into(),
                    fields: vec![],
                    captures: vec![],
                    checks: vec![],
                });
                continue;
            }
            let step = steps
                .last_mut()
                .ok_or_else(|| invalid(line, "expected a request"))?;
            if step.fields.len() + step.captures.len() + step.checks.len() >= 32 {
                return Err(invalid(line, "too many directives in one step"));
            }
            if let Some(field) = text.strip_prefix("field ") {
                let Some((key, raw)) = field.split_once('=') else {
                    return Err(invalid(line, "expected field name = value"));
                };
                let key = key.trim();
                if !matches!(step.method, Method::Post)
                    || !identifier(key)
                    || step.fields.iter().any(|(k, _)| k == key)
                {
                    return Err(invalid(line, "expected a unique POST form field"));
                }
                let value = if let Some(var) = raw.trim().strip_prefix('$') {
                    if !bound.contains(var) || step.captures.iter().any(|(k, _)| k == var) {
                        return Err(invalid(line, "field needs a capture from an earlier step"));
                    }
                    Field::From(var.into())
                } else {
                    Field::Literal(
                        serde_json::from_str(raw.trim())
                            .map_err(|_| invalid(line, "expected a quoted field or $capture"))?,
                    )
                };
                step.fields.push((key.into(), value));
            } else if let ["capture", var, "from", rest @ ..] = words.as_slice() {
                if !identifier(var) || !bound.insert((*var).to_owned()) {
                    return Err(invalid(line, "expected a unique capture name"));
                }
                let capture = match rest {
                    ["form", form, field] if identifier(form) && identifier(field) => {
                        Capture::Form((*form).into(), (*field).into())
                    }
                    ["json", path]
                        if path.strip_prefix('/').is_some_and(|p| {
                            p.split('/').count() <= 16 && p.split('/').all(identifier)
                        }) =>
                    {
                        Capture::Json((*path).into())
                    }
                    _ => return Err(invalid(line, "expected form ID FIELD or json /path")),
                };
                step.captures.push(((*var).into(), capture));
            } else if let Some(check) = text.strip_prefix('→').or_else(|| text.strip_prefix("->"))
            {
                let check = check.trim();
                let assertion = if let Some(code) = check.strip_prefix("status ") {
                    code.parse().ok().map(Assertion::Status)
                } else if check.starts_with("header ") {
                    super::parse_header_assertion_text(check)
                } else if check.starts_with("status:")
                    || check.starts_with("body contains ")
                    || check.starts_with("body not contains ")
                {
                    IntentFile::parse_assertion(check)
                } else {
                    None
                };
                let valid = match &assertion {
                    Some(Assertion::Status(100..=599)) => true,
                    Some(Assertion::BodyContains(v) | Assertion::BodyNotContains(v)) => {
                        !v.is_empty()
                    }
                    Some(Assertion::HeaderEquals(k, v) | Assertion::HeaderContains(k, v)) => {
                        !v.is_empty() && k.parse::<reqwest::header::HeaderName>().is_ok()
                    }
                    Some(Assertion::HeaderExists(k)) => {
                        k.parse::<reqwest::header::HeaderName>().is_ok()
                    }
                    _ => false,
                };
                if !valid {
                    return Err(invalid(
                        line,
                        "unsupported assertion; use status, header or body contains",
                    ));
                }
                step.checks.push(assertion.unwrap());
            } else {
                return Err(invalid(line, "unrecognized step or directive"));
            }
        }
        if steps.is_empty() {
            return Err(invalid(start, "at least one step is required"));
        }
        for step in &steps {
            if step
                .checks
                .iter()
                .filter(|a| matches!(a, Assertion::Status(_)))
                .count()
                != 1
            {
                return Err(invalid(
                    step.line,
                    "each request requires exactly one status assertion",
                ));
            }
        }
        Ok(Self { steps })
    }
}
