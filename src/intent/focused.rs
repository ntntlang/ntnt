//! A focused rerun selects a declaration, not the inputs of an earlier run.
use super::*;
use crate::native_test::{NativeAssertion, NativeValue};
use crate::stdlib::process::NativeChildError;

#[derive(Debug, Clone, Serialize)]
pub struct NativeFailure {
    pub case: String,
    pub scenario_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row: Option<usize>,
    #[serde(flatten)]
    pub observation: Observation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerun: Option<Rerun>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Rerun {
    pub argv: Vec<String>,
    pub posix: String,
    pub from: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Observation {
    pub kind: &'static str,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<&'static str>,
}

impl Observation {
    pub(super) fn new(kind: &'static str, reason: &'static str) -> Self {
        Self {
            kind,
            reason,
            step: None,
            location: None,
            expected: None,
            actual: None,
        }
    }

    pub(super) fn child(error: NativeChildError) -> Self {
        match error {
            NativeChildError::Cleanup(_) => {
                Self::new("cleanup", "Native fixture or child cleanup failed")
            }
            NativeChildError::Interrupted => Self::new("interrupted", "Native test interrupted"),
            NativeChildError::Timeout => Self::new("execution", "Native test child timed out"),
            NativeChildError::Execution(_) => {
                Self::new("execution", "Native child could not complete")
            }
        }
    }

    pub(super) fn assertion(index: usize, evidence: &NativeAssertion) -> Self {
        Self {
            step: Some(index + 1),
            location: assertion_location(evidence),
            expected: Some("pass"),
            actual: Some("fail"),
            ..Self::new("assertion", "Native assertion failed")
        }
    }

    pub(super) fn comparison(expected: &NativeValue, actual: &NativeValue) -> Self {
        // Scalar strings, numbers and even nested values can contain application data.
        // Expose only booleans and the fixed type vocabulary, never Debug output.
        fn label(value: &NativeValue) -> &'static str {
            match value {
                NativeValue::Bool(true) => "true",
                NativeValue::Bool(false) => "false",
                NativeValue::Int(_) => "Int",
                NativeValue::Float(_) => "Float",
                NativeValue::Unit => "Unit",
                NativeValue::String(_) => "String",
                NativeValue::Array(_) => "Array",
                NativeValue::Map(_) => "Map",
                NativeValue::Enum { .. } => "Enum",
            }
        }
        let mut observation = Self::new(
            "predicate",
            "Returned value did not equal the expected value",
        );
        if label(expected) != label(actual) {
            observation.expected = Some(label(expected));
            observation.actual = Some(label(actual));
        }
        observation
    }
}

pub(super) fn assertion_location(assertion: &NativeAssertion) -> Option<String> {
    let name = Path::new(&assertion.source).file_name()?.to_str()?;
    (assertion.line > 0 && printable(name)).then(|| format!("{name}:{}", assertion.line))
}

fn printable(s: &str) -> bool {
    !s.is_empty()
        && !s.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn selector(path: &Path, name: &str) -> Option<Rerun> {
    if !printable(name)
        || path.extension()? != "intent"
        || path.to_str()?.contains(char::REPLACEMENT_CHARACTER)
    {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let (file, from) = if !path.is_absolute() {
        (path, "working_directory")
    } else if let Ok(local) = path.strip_prefix(cwd) {
        (local, "working_directory")
    } else {
        (Path::new(path.file_name()?), "suite_directory")
    };
    let file = file.to_str()?;
    if !printable(file) {
        return None;
    }
    let file = if file.starts_with('-') {
        format!("./{file}")
    } else {
        file.to_owned()
    };
    let mut argv = vec!["ntnt".into(), "intent".into(), "check".into(), file];
    if name.starts_with('-') {
        argv.push(format!("--case={name}"));
    } else {
        argv.extend(["--case".into(), name.into()]);
    }
    let posix = argv
        .iter()
        .map(|arg| {
            if arg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-./".contains(&b))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    Some(Rerun { argv, posix, from })
}

impl NativeFailure {
    pub(super) fn new(
        intent: &IntentFile,
        scenario: &Scenario,
        row: Option<usize>,
        observation: Observation,
    ) -> Self {
        let unique = intent.case_count(&scenario.name) == 1;
        let rerun = if unique {
            selector(Path::new(&intent.source_path), &scenario.name)
        } else {
            None
        };
        let unavailable = if !unique {
            Some("ambiguous scenario name")
        } else if rerun.is_none() {
            Some("no safe local selector")
        } else {
            None
        };
        Self {
            case: scenario.name.clone(),
            scenario_line: scenario.line,
            row,
            observation,
            rerun,
            unavailable,
        }
    }
}

impl LiveTestResults {
    // The legacy verbose and JSON views also contain expanded rows, raw call
    // bindings and assertion messages. Sanitize the shared CLI result once.
    pub(super) fn omit_native_data(&mut self, intent: &IntentFile) {
        let mut has_native = self
            .features
            .iter()
            .flat_map(|f| &f.tests)
            .any(|test| test.method == "FUNCTION_CALL");
        for scenario in self
            .features
            .iter_mut()
            .flat_map(|f| &mut f.scenarios)
            .chain(self.components.iter_mut().flat_map(|c| &mut c.scenarios))
        {
            let native = match &scenario.test_result {
                Some(test) => test.method == "FUNCTION_CALL",
                None => matches!(
                    intent
                        .glossary
                        .as_ref()
                        .and_then(|g| g.resolve_when_clause(&scenario.when_clause)),
                    Some(WhenAction::FunctionCall { .. })
                ),
            };
            if !native {
                continue;
            }
            has_native = true;
            scenario.when_clause = "native call".into();
            scenario.outcomes.clear();
            scenario.given_clause = None;
            let Some(test) = &mut scenario.test_result else {
                scenario.unresolved_outcomes =
                    vec!["Native setup, input or outcome could not be resolved".into()];
                continue;
            };
            if let Some(name) = &test.scenario_name {
                scenario.name.clone_from(name);
            }
            test.omit_native_data();
        }
        if has_native || intent.has_journeys() {
            // A focused journey must not publish unrelated native bindings.
            // A feature can also pull predicates from another component.
            self.glossary = None;
            for component in &mut self.components {
                component.inherent_behavior.clear();
            }
        }
    }
}

impl LiveTestResult {
    pub(super) fn omit_native_data(&mut self) {
        self.path = "native".into();
        for assertion in self.assertions.iter_mut().chain(&mut self.preconditions) {
            if !(assertion.passed && assertion.assertion_text == "native assertions pass") {
                assertion.message = None;
            }
            assertion.assertion_text = "native check".into();
            assertion.resolution_trace = None;
            assertion.checks.clear();
        }
    }
}

impl IntentFile {
    pub fn case_count(&self, name: &str) -> usize {
        self.features
            .iter()
            .flat_map(|f| &f.scenarios)
            .chain(self.components.iter().flat_map(|c| &c.scenarios))
            .filter(|s| s.name == name)
            .count()
    }
}
