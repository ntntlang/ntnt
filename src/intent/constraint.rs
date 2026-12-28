//! A `Constraint:` block is a rule for every HTTP scenario in the features it
//! lists. It is checked on the response each scenario already received, so it
//! never repeats a request. A rule that can't be applied is a problem, never a
//! pass.
use super::*;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Constraint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// IDs of the features this applies to.
    pub applies_to: Vec<String>,
    /// The `→` lines. Without any, the block only documents a rule.
    pub assertions: Vec<String>,
    /// Why this rule can't be checked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

impl Constraint {
    pub(super) fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            ..Self::default()
        }
    }

    /// Whether this line starts another section, which ends the block.
    pub(super) fn ends_at(line: &str) -> bool {
        line == "---"
            || line.starts_with("##")
            || [
                "Feature:",
                "Component:",
                "Invariant:",
                "Constraint:",
                "Test Cases:",
                "Test Data:",
                "Journey:",
            ]
            .iter()
            .any(|section| line.starts_with(section))
    }

    pub(super) fn read_line(&mut self, line: &str) {
        let value = |text: &str| text.trim().trim_matches('"').to_string();
        if line.starts_with("Scenario:") {
            self.problem = Some(
                "a constraint can't have its own Scenario; put the scenario in a Feature"
                    .to_string(),
            );
        } else if let Some(id) = line.strip_prefix("id:") {
            self.id = Some(value(id));
        } else if let Some(description) = line.strip_prefix("description:") {
            self.description = Some(value(description));
        } else if let Some(ids) = line.strip_prefix("applies_to:") {
            self.applies_to = ids
                .trim()
                .trim_matches(['[', ']'])
                .split(',')
                .map(value)
                .filter(|id| !id.is_empty())
                .collect();
        } else if let Some(check) = line.strip_prefix('→').or_else(|| line.strip_prefix("->")) {
            self.assertions.push(check.trim().to_string());
        }
    }

    pub fn covers(&self, feature: &Feature) -> bool {
        self.applies_to.iter().any(|id| names(id, feature))
    }
}

fn names(id: &str, feature: &Feature) -> bool {
    feature
        .id
        .as_deref()
        .is_some_and(|own| own == id || own.strip_prefix("feature.") == Some(id))
}

pub(super) fn is_http(test: &TestCase) -> bool {
    !matches!(test.method.as_str(), "FUNCTION_CALL" | "CODE_QUALITY")
}

/// Whether an HTTP response can pass or fail this check. The others belong to
/// commands, code quality and function calls, and an HTTP case refuses them.
fn checks_a_response(check: &Assertion) -> bool {
    !matches!(
        check,
        Assertion::CliRun(..)
            | Assertion::CliExitCode(_)
            | Assertion::CliOutputContains(_)
            | Assertion::CliOutputNotContains(_)
            | Assertion::CliErrorContains(_)
            | Assertion::CodeQualityPassed
            | Assertion::CodeQualityNoErrors
            | Assertion::CodeQualityNoWarnings
            | Assertion::CodeQualityErrorCount(_)
            | Assertion::NativeAssertions
            | Assertion::ResultEquals(_)
            | Assertion::IsLowercase
            | Assertion::IsNonEmpty
            | Assertion::UsesOnlyChars(_)
            | Assertion::StartsWith(_)
            | Assertion::EndsWith(_)
            | Assertion::AtLeast(_)
            | Assertion::AtMost(_)
            | Assertion::DoesNotStartWith(_)
            | Assertion::DoesNotEndWith(_)
            | Assertion::DoesNotContain(_)
            | Assertion::LengthAtMost(_)
            | Assertion::EndsWithEllipsisOrOriginal
            | Assertion::PropertyDeterministic
            | Assertion::PropertyIdempotent
    )
}

/// Add the checks of constraints to an HTTP case. A status they ask for takes
/// the place of the usual one, but not of one the scenario names.
pub(super) fn apply(test: &mut TestCase, checks: &[Assertion]) {
    let is_status = |check: &Assertion| {
        matches!(check, Assertion::Constraint { check, .. }
            if matches!(**check, Assertion::Status(_) | Assertion::StatusClass(_)))
    };
    if test.default_status && checks.iter().any(is_status) {
        test.assertions.remove(0);
        test.default_status = false;
    }
    test.assertions.extend(checks.iter().cloned());
}

impl IntentFile {
    /// Find the rules that can't be checked. Runs once, on the whole file:
    /// selecting one case later must not make a rule look wrong.
    pub(super) fn check_constraints(&mut self) {
        let mut constraints = std::mem::take(&mut self.constraints);
        let glossary = self.glossary.clone().unwrap_or_default();
        for constraint in &mut constraints {
            if constraint.problem.is_none() && !constraint.assertions.is_empty() {
                constraint.problem = self.constraint_problem(constraint, &glossary);
            }
        }
        self.constraints = constraints;
    }

    fn constraint_problem(&self, constraint: &Constraint, glossary: &Glossary) -> Option<String> {
        if constraint.applies_to.is_empty() {
            return Some(
                "list the features it applies to, for example `applies_to: [feature.home]`"
                    .to_string(),
            );
        }
        for id in &constraint.applies_to {
            let Some(feature) = self.features.iter().find(|f| names(id, f)) else {
                return Some(format!("no feature has the id `{id}`"));
            };
            let http = feature.tests.iter().any(is_http)
                || feature.scenarios.iter().any(|scenario| {
                    scenario.journey.is_none()
                        && matches!(
                            glossary.resolve_when_clause(&scenario.when_clause),
                            Some(WhenAction::Http { .. })
                        )
                });
            if !http {
                let journeys = feature.scenarios.iter().any(|s| s.journey.is_some());
                return Some(if journeys {
                    format!("`{id}` has only journeys; put the check in their steps instead")
                } else {
                    format!("`{id}` has no HTTP scenario for it to check")
                });
            }
        }
        constraint
            .assertions
            .iter()
            .find_map(|outcome| self.outcome_problem(outcome, glossary))
    }

    /// A check is applied whole or not at all. A scenario may drop the part of
    /// a glossary term it doesn't know; a rule must not.
    fn outcome_problem(&self, outcome: &str, glossary: &Glossary) -> Option<String> {
        let (components, invariants) = (&self.components, &self.invariants);
        let lines = match glossary.resolve_component_reference(outcome, components) {
            Some((component, params)) => component
                .inherent_behavior
                .iter()
                .map(|line| Glossary::substitute_params(line, &component.parameters, &params))
                .collect(),
            None => vec![outcome.to_string()],
        };
        let mut checks = Vec::new();
        for line in &lines {
            let (found, unknown) = glossary.resolve_outcome_parts(line, components, invariants);
            if found.is_empty() || !unknown.is_empty() {
                let part = unknown.first().unwrap_or(line);
                return Some(format!(
                    "`{part}` is not in the glossary or the built-in terms"
                ));
            }
            checks.extend(found);
        }
        if checks.is_empty() {
            return Some(format!("`{outcome}` checks nothing"));
        }
        (!checks.iter().all(checks_a_response))
            .then(|| format!("`{outcome}` can't be checked on an HTTP response"))
    }

    /// The checks that constraints add to every HTTP case of `feature`.
    pub(super) fn constraint_checks(&self, feature: &Feature) -> Vec<Assertion> {
        let glossary = self.glossary.clone().unwrap_or_default();
        self.constraints
            .iter()
            .filter(|constraint| constraint.problem.is_none() && constraint.covers(feature))
            .flat_map(|constraint| {
                let (checks, _, _) = glossary.resolve_outcomes_list(
                    &constraint.assertions,
                    &self.components,
                    &self.invariants,
                );
                checks.into_iter().map(|check| Assertion::Constraint {
                    name: constraint.name.clone(),
                    check: Box::new(check),
                })
            })
            .collect()
    }

    /// One failing entry for each rule that can't be checked.
    pub(super) fn constraint_failures(&self) -> Vec<LiveFeatureResult> {
        self.constraints
            .iter()
            .filter_map(|constraint| {
                let problem = constraint.problem.as_ref()?;
                Some(LiveFeatureResult {
                    feature_id: constraint.id.clone().unwrap_or_default(),
                    feature_name: format!("Constraint: {}", constraint.name),
                    description: constraint.description.clone(),
                    passed: false,
                    tests: vec![],
                    scenarios: vec![LiveScenarioResult {
                        journey: None,
                        name: constraint.name.clone(),
                        description: None,
                        given_clause: None,
                        when_clause: "the constraint applies".to_string(),
                        outcomes: constraint.assertions.clone(),
                        status: "warning".to_string(),
                        test_result: None,
                        unresolved_outcomes: vec![problem.clone()],
                        component_refs: vec![],
                    }],
                    has_implementation: true,
                })
            })
            .collect()
    }
}
