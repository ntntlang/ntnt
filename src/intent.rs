//! Intent-Driven Development (IDD) Module
//!
//! Parses `.intent` files and executes tests against NTNT programs.
//!
//! Intent files use the Intent Assertion Language (IAL) format with:
//! - A glossary defining domain terms and their technical meanings
//! - Natural language scenarios that reference glossary terms
//! - Technical bindings that map terms to HTTP requests and assertions
//!
//! # Example intent file (IAL format):
//! ```yaml
//! ## Glossary
//!
//! | Term | Means |
//! |------|-------|
//! | user | Someone accessing the application |
//! | visits | Makes a GET request to |
//! | homepage | The root path "/" |
//!
//! ---
//!
//! Feature: Homepage
//!   id: feature.homepage
//!   description: "Users can view the welcome page"
//!
//!   Scenario: View homepage
//!     When a user visits the homepage
//!     → they see "Welcome"
//! ```

mod constraint;
mod fixture_http;
mod focused;
pub mod journey;
mod terms;
use colored::*;
pub use constraint::Constraint;
pub use fixture_http::fixture_request;
pub use focused::{NativeFailure, Observation};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use crate::error::{safe_truncate, IntentError};
use crate::ial::{self, standard_vocabulary, Context as IalContext, Term, Vocabulary};
use crate::interpreter::Interpreter;

// ============================================================================
// GLOSSARY SYSTEM (IAL Core)
// ============================================================================

/// A glossary term with its human-readable meaning and optional technical binding
#[derive(Debug, Clone, Serialize)]
pub struct GlossaryTerm {
    /// The term as used in scenarios (e.g., "registered user")
    pub term: String,
    /// Human-readable meaning (e.g., "User with verified account")
    pub meaning: String,
    /// Optional type indicator (action, assertion, component, definition)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub term_type: Option<String>,
    /// Optional technical binding for test execution
    pub binding: Option<TechnicalBinding>,
}

/// Technical binding that maps a glossary term to executable test code
#[derive(Debug, Clone, Default, Serialize)]
pub struct TechnicalBinding {
    /// Setup code to run before the test (e.g., database insert, SQL)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,

    /// HTTP action: "METHOD /path" format (e.g., "POST /auth/login")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,

    /// Request body for the action (JSON, form data, etc.)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,

    /// Precondition that must be true before this term applies
    #[serde(skip_serializing_if = "Option::is_none")]
    pub precondition: Option<String>,

    /// Assertions to verify (e.g., "status 200", "body contains 'x'")
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assert: Vec<String>,

    /// Path value for substitution (for location terms)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// The glossary: a collection of domain terms
#[derive(Debug, Clone, Default, Serialize)]
pub struct Glossary {
    pub terms: HashMap<String, GlossaryTerm>,
}

/// Parsed keyword syntax from a glossary meaning
/// Keywords: call:, source:, input:, check:, property:
#[derive(Debug, Clone, Default)]
pub struct KeywordSyntax {
    /// Function to call: "call: function_name({args})"
    pub call: Option<FunctionCallSpec>,
    /// Source file for the function: "source: lib/text.tnt"
    pub source: Option<String>,
    /// Input source for test data: "input: test_data.name" or "input: corpus.strings"
    pub input: Option<String>,
    /// Invariant to check: "check: invariant.id"
    pub check: Option<String>,
    /// Property to verify: "property: deterministic" or "property: idempotent"
    pub property: Option<String>,
    /// Expected result pattern: "result is {expected}"
    pub result_check: Option<String>,
}

/// Specification for a function call
#[derive(Debug, Clone)]
pub struct FunctionCallSpec {
    pub function_name: String,
    pub args: Vec<String>, // Argument patterns like "{title}" or literal values
}

impl KeywordSyntax {
    /// Check if a meaning string contains keyword syntax
    pub fn is_keyword_syntax(meaning: &str) -> bool {
        meaning.contains("call:")
            || meaning.contains("source:")
            || meaning.contains("input:")
            || meaning.contains("check:")
            || meaning.contains("property:")
    }

    /// Parse keyword syntax from a meaning string
    /// Format: "call: func({arg1}, {arg2}), source: file, input: test_data, check: invariant, property: type"
    pub fn parse(meaning: &str) -> Option<Self> {
        if !Self::is_keyword_syntax(meaning) {
            return None;
        }

        let mut syntax = KeywordSyntax::default();

        // Smart split: split by comma but respect parentheses
        // This handles function calls like: call: func({arg1}, {arg2})
        let parts = Self::split_respecting_parens(meaning);

        for part in parts {
            let part = part.trim();

            if part.starts_with("call:") {
                let call_str = part.trim_start_matches("call:").trim();
                syntax.call = Self::parse_function_call(call_str);
            } else if part.starts_with("source:") {
                syntax.source = Some(part.trim_start_matches("source:").trim().to_string());
            } else if part.starts_with("input:") {
                syntax.input = Some(part.trim_start_matches("input:").trim().to_string());
            } else if part.starts_with("check:") {
                syntax.check = Some(part.trim_start_matches("check:").trim().to_string());
            } else if part.starts_with("property:") {
                syntax.property = Some(part.trim_start_matches("property:").trim().to_string());
            } else if part.starts_with("result is") || part.contains("is {expected}") {
                syntax.result_check = Some(part.to_string());
            }
        }

        Some(syntax)
    }

    /// Split a string by commas while respecting parentheses
    /// "call: func(a, b), source: file" -> ["call: func(a, b)", "source: file"]
    fn split_respecting_parens(s: &str) -> Vec<String> {
        let mut parts = Vec::new();
        let mut start = 0;
        let mut depth = 0usize;
        let mut quote = None;
        let mut escaped = false;
        for (index, ch) in s.char_indices() {
            if let Some(delimiter) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == delimiter {
                    quote = None;
                }
                continue;
            }
            match ch {
                '"' | '\'' => quote = Some(ch),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    parts.push(s[start..index].trim().to_string());
                    start = index + 1;
                }
                _ => {}
            }
        }
        if !s.trim().is_empty() {
            parts.push(s[start..].trim().to_string());
        }
        parts
    }

    /// Parse a function call specification: "function_name({arg1}, {arg2})"
    fn parse_function_call(call_str: &str) -> Option<FunctionCallSpec> {
        // Match: function_name({args}) or function_name(arg1, arg2)
        let paren_start = call_str.find('(')?;
        let paren_end = call_str.rfind(')')?;

        if paren_end <= paren_start || !call_str[paren_end + 1..].trim().is_empty() {
            return None;
        }

        let function_name = call_str[..paren_start].trim().to_string();
        let args_str = &call_str[paren_start + 1..paren_end];

        let args = Self::split_respecting_parens(args_str);
        if args.iter().any(String::is_empty) {
            return None;
        }

        Some(FunctionCallSpec {
            function_name,
            args,
        })
    }
}

/// Expanded scenario: test cases, unresolved outcomes, component references
/// and an optional input reference.
type ExpandedScenario = (Vec<TestCase>, Vec<String>, Vec<String>, Option<String>);

impl Glossary {
    pub fn new() -> Self {
        Self {
            terms: HashMap::new(),
        }
    }

    /// Add a term to the glossary
    pub fn add_term(&mut self, term: String, meaning: String) {
        self.add_term_with_type(term, meaning, None);
    }

    pub fn add_term_with_type(&mut self, term: String, meaning: String, term_type: Option<String>) {
        self.terms.insert(
            term.to_lowercase(),
            GlossaryTerm {
                term,
                meaning,
                term_type,
                binding: None,
            },
        );
    }

    /// Set a technical binding for a term
    pub fn set_binding(&mut self, term: &str, binding: TechnicalBinding) {
        if let Some(t) = self.terms.get_mut(&term.to_lowercase()) {
            t.binding = Some(binding);
        }
    }

    /// Look up a term (case-insensitive)
    pub fn get(&self, term: &str) -> Option<&GlossaryTerm> {
        self.terms.get(&term.to_lowercase())
    }

    /// Convert this glossary to an IAL Vocabulary for term resolution.
    ///
    /// This creates a vocabulary that combines:
    /// 1. Standard IAL vocabulary (status, body contains, etc.)
    /// 2. User-defined glossary terms from this glossary
    ///
    /// Glossary terms are converted to IAL terms:
    /// - Terms with "body contains" in meaning → body contains assertions
    /// - Terms with "they see" in meaning → body contains assertions  
    /// - Terms with HTTP actions → HTTP action primitives
    pub fn to_ial_vocabulary(&self) -> Vocabulary {
        self.to_ial_vocabulary_full(&[], &[])
    }

    /// Convert glossary, components, and invariants to an IAL Vocabulary.
    /// Invariants are added as vocabulary entries that expand to their assertions.
    pub fn to_ial_vocabulary_full(
        &self,
        components: &[Component],
        invariants: &[Invariant],
    ) -> Vocabulary {
        let mut vocab = self.to_ial_vocabulary_with_components(components);

        // Add invariants as vocabulary entries
        // Each invariant expands to its assertions
        for invariant in invariants {
            if invariant.id.is_empty() || invariant.assertions.is_empty() {
                continue;
            }

            // Convert invariant assertions to IAL terms
            let terms: Vec<Term> = invariant.assertions.iter().map(Term::new).collect();

            // Add both with and without "invariant." prefix
            vocab.add_terms(&invariant.id, terms.clone());

            // Also add without the "invariant." prefix if present
            if invariant.id.starts_with("invariant.") {
                let short_id = invariant.id.trim_start_matches("invariant.");
                vocab.add_terms(short_id, terms);
            }
        }

        vocab
    }

    /// Convert glossary and components to an IAL Vocabulary.
    ///
    /// Components are added as vocabulary entries that expand to their inherent behavior.
    /// When a component is referenced (e.g., "success response with {message}"),
    /// it expands to all assertions in the component's inherent_behavior.
    ///
    /// # Component Syntax in Glossary
    ///
    /// Glossary terms can reference components:
    /// ```text
    /// | success response with {text} | component.success_response(message: {text}) |
    /// ```
    ///
    /// # Parameter Substitution
    ///
    /// Component inherent behaviors use `$param` syntax which gets substituted:
    /// ```text
    /// Inherent Behavior:
    ///   → status 2xx
    ///   → body contains "$message"
    /// ```
    pub fn to_ial_vocabulary_with_components(&self, components: &[Component]) -> Vocabulary {
        let mut vocab = standard_vocabulary();

        // First, add all components as vocabulary entries
        // Component pattern: "component.id(param1: {param1}, param2: {param2})"
        for component in components {
            if component.id.is_empty() || component.inherent_behavior.is_empty() {
                continue;
            }

            // Build the pattern with parameters
            // E.g., "component.success_response(message: {message})"
            let pattern = if component.parameters.is_empty() {
                component.id.clone()
            } else {
                let params_str = component
                    .parameters
                    .iter()
                    .map(|p| format!("{}: {{{}}}", p, p))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}({})", component.id, params_str)
            };

            // Convert inherent behaviors to IAL terms
            // Replace $param with {param} for IAL substitution
            let terms: Vec<Term> = component
                .inherent_behavior
                .iter()
                .map(|behavior| {
                    let mut ial_behavior = behavior.clone();
                    // Replace $param with {param} for each parameter
                    for param in &component.parameters {
                        ial_behavior =
                            ial_behavior.replace(&format!("${}", param), &format!("{{{}}}", param));
                    }
                    Term::new(ial_behavior)
                })
                .collect();

            vocab.add_terms(&pattern, terms);
        }

        // Add glossary terms as vocabulary entries
        // Handle both parameterized terms ($param) and static terms
        for term in self.terms.values() {
            let meaning_lower = term.meaning.to_lowercase();

            // Convert $param to {param} for IAL compatibility
            let ial_pattern = Self::convert_params_to_ial(&term.term);
            let ial_meaning = Self::convert_params_to_ial(&term.meaning);

            // NEW: Check for keyword syntax (call:, input:, check:, property:)
            // If present, this term resolves to primitives, not other terms
            if KeywordSyntax::is_keyword_syntax(&ial_meaning) {
                if let Some(keyword_syntax) = KeywordSyntax::parse(&ial_meaning) {
                    // Convert keyword syntax to sub-terms that will resolve to primitives
                    let mut sub_terms: Vec<Term> = Vec::new();

                    // Handle "check: invariant.X" - this references an invariant
                    if let Some(ref invariant_ref) = keyword_syntax.check {
                        // Add as a term that will be resolved to the invariant's assertions
                        sub_terms.push(Term::new(invariant_ref));
                    }

                    // Handle "property: deterministic/idempotent"
                    if let Some(ref property) = keyword_syntax.property {
                        sub_terms.push(Term::new(format!("is {}", property)));
                    }

                    // Handle "result is {expected}" checks
                    if let Some(ref result_check) = keyword_syntax.result_check {
                        sub_terms.push(Term::new(result_check));
                    }

                    // Note: "call:" and "input:" are handled at scenario execution time,
                    // not during vocabulary resolution. They are stored in the term
                    // and used when running the test to set up the function call context.

                    if !sub_terms.is_empty() {
                        vocab.add_terms(&ial_pattern, sub_terms);
                    }
                }
                continue;
            }

            // Check if this term references a component
            if meaning_lower.contains("component.") {
                if let Some(comp_ref) = Self::extract_component_reference(&ial_meaning) {
                    vocab.add_terms(&ial_pattern, vec![Term::new(&comp_ref)]);
                }
                continue;
            }

            // Handle comma-separated meanings (compound assertions)
            // E.g., "status 200, returns HTML" → two separate terms
            let meaning_parts: Vec<&str> = ial_meaning.split(',').map(|s| s.trim()).collect();
            let mut sub_terms: Vec<Term> = Vec::new();

            for part in meaning_parts {
                let part_lower = part.to_lowercase();

                // Separate branches document each recognized assertion form;
                // "body not contains" must stay ahead of "body contains".
                #[allow(clippy::if_same_then_else)]
                // status N or status: N
                if part_lower.starts_with("status") {
                    sub_terms.push(Term::new(part));
                }
                // body not contains X (check before body contains to avoid false match)
                else if part_lower.contains("body not contains") {
                    sub_terms.push(Term::new(part));
                }
                // body contains X
                else if part_lower.contains("body contains") {
                    sub_terms.push(Term::new(part));
                }
                // header X contains Y
                else if part_lower.contains("header") && part_lower.contains("contains") {
                    sub_terms.push(Term::new(part));
                }
                // returns HTML / returns JSON
                else if part_lower.contains("returns html") {
                    sub_terms.push(Term::new("header \"Content-Type\" contains \"text/html\""));
                } else if part_lower.contains("returns json") {
                    sub_terms.push(Term::new(
                        "header \"Content-Type\" contains \"application/json\"",
                    ));
                }
                // Reference to another glossary term - add as-is for recursive resolution
                else if !part.is_empty()
                    && !part_lower.starts_with("get ")
                    && !part_lower.starts_with("post ")
                {
                    sub_terms.push(Term::new(part));
                }
            }

            if !sub_terms.is_empty() {
                vocab.add_terms(&ial_pattern, sub_terms);
            }
        }

        vocab
    }

    /// Convert $param syntax to {param} syntax for IAL
    /// E.g., 'they see "$text"' → 'they see "{text}"'
    fn convert_params_to_ial(s: &str) -> String {
        let re = regex::Regex::new(r"\$(\w+)").unwrap();
        re.replace_all(s, "{$1}").to_string()
    }

    /// Extract component reference from glossary meaning
    /// Example: "Displays component.success_message(message: {text})" → "component.success_message(message: {text})"
    fn extract_component_reference(meaning: &str) -> Option<String> {
        // Look for "component." followed by identifier and optional params
        if let Some(start) = meaning.find("component.") {
            let rest = &meaning[start..];

            // Find the end: either closing paren for params or whitespace/end
            if rest.contains('(') {
                // Has parameters - find closing paren
                if let Some(paren_end) = rest.find(')') {
                    return Some(rest[..paren_end + 1].to_string());
                }
            }

            // No parameters - find end by whitespace
            let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
        None
    }

    /// Resolve a scenario's when_clause to extract the action to perform.
    /// Returns WhenAction::Http for HTTP requests, WhenAction::CodeQuality for code quality checks,
    /// or WhenAction::FunctionCall for unit tests using the "call:" keyword syntax.
    pub fn resolve_when_clause(&self, when_clause: &str) -> Option<WhenAction> {
        let when_lower = when_clause.to_lowercase();

        // Check for code quality scenarios first
        if when_lower.contains("checking code quality")
            || when_lower.contains("running code quality")
            || when_lower.contains("validating code")
            || when_lower.contains("linting code")
        {
            return Some(WhenAction::CodeQuality {
                file: None,
                lint: true,
                validate: true,
            });
        }

        // Check for unit test scenarios using keyword syntax (call:)
        // Look for glossary terms that have call: in their meaning
        for term in self.terms.values() {
            if let Some(keyword_syntax) = KeywordSyntax::parse(&term.meaning) {
                if let Some(ref call_spec) = keyword_syntax.call {
                    // Check if the when_clause matches this term (with parameters)
                    if let Some(captured_params) = self.match_term_pattern(when_clause, &term.term)
                    {
                        // Substitute captured parameters into function args
                        let substituted_args: Vec<String> = call_spec
                            .args
                            .iter()
                            .map(|arg| {
                                let mut result = arg.clone();
                                for (param_name, param_value) in &captured_params {
                                    let placeholder = format!("{{{}}}", param_name);
                                    result = result.replace(&placeholder, param_value);
                                }
                                result
                            })
                            .collect();

                        // Get source file from source: keyword or use default
                        let source_file = keyword_syntax
                            .source
                            .clone()
                            .unwrap_or_else(|| "lib/text.tnt".to_string());

                        return Some(WhenAction::FunctionCall {
                            source_file,
                            function_name: call_spec.function_name.clone(),
                            args: substituted_args,
                        });
                    }
                }
            }
        }

        // First, try to match parameterized glossary terms
        // Example: "a visitor goes to $path" -> "GET $path"
        // Matching "a visitor goes to /" should expand to "GET /"
        for term in self.terms.values() {
            if let Some((method, path, body)) =
                self.match_parameterized_when_term(when_clause, term)
            {
                return Some(WhenAction::Http { method, path, body });
            }
        }

        // `When POST /tasks` says it all. No word of the path is looked up.
        if let Some((method, rest)) = when_clause.trim().split_once(' ') {
            let path = rest.split_whitespace().next().unwrap_or_default();
            if ["GET", "POST", "PUT", "DELETE", "PATCH"].contains(&method) && path.starts_with('/')
            {
                return Some(WhenAction::Http {
                    method: method.to_string(),
                    path: path.to_string(),
                    body: Self::extract_body_from_clause(when_clause),
                });
            }
        }

        // Fallback: identify action verb and path separately
        let mut method = "GET".to_string();

        for term in self.terms.values() {
            let term_lower = term.term.to_lowercase();
            if when_lower.contains(&term_lower) {
                // First check technical binding for action
                if let Some(ref binding) = term.binding {
                    if let Some(ref action) = binding.action {
                        let action_upper = action.to_uppercase();
                        if action_upper == "GET"
                            || action_upper == "POST"
                            || action_upper == "PUT"
                            || action_upper == "DELETE"
                            || action_upper == "PATCH"
                        {
                            method = action_upper;
                            continue;
                        }
                    }
                }

                // Fallback to meaning-based detection
                let meaning_lower = term.meaning.to_lowercase();

                // Check if this term defines an HTTP method
                if meaning_lower.contains("get request") || meaning_lower.contains("get ") {
                    method = "GET".to_string();
                } else if meaning_lower.contains("post request") || meaning_lower.contains("post ")
                {
                    method = "POST".to_string();
                } else if meaning_lower.contains("put request") || meaning_lower.contains("put ") {
                    method = "PUT".to_string();
                } else if meaning_lower.contains("delete request")
                    || meaning_lower.contains("delete ")
                {
                    method = "DELETE".to_string();
                } else if meaning_lower.contains("patch request")
                    || meaning_lower.contains("patch ")
                {
                    method = "PATCH".to_string();
                }
            }
        }

        // Then find the path from location terms
        let mut path: Option<String> = None;

        for term in self.terms.values() {
            let term_lower = term.term.to_lowercase();
            if when_lower.contains(&term_lower) {
                // First check technical binding for path
                if let Some(ref binding) = term.binding {
                    if let Some(ref bound_path) = binding.path {
                        path = Some(bound_path.clone());
                        continue;
                    }
                }

                // Fallback to extracting path from meaning
                if let Some(extracted) = Self::extract_path_from_meaning(&term.meaning) {
                    path = Some(extracted);
                }
            }
        }

        // Also check for inline paths in the when_clause like "visits /api/tasks"
        if path.is_none() {
            if let Some(p) = Self::extract_path_from_clause(when_clause) {
                path = Some(p);
            }
        }

        // Check for body content (e.g., "creates a task with title "Buy groceries"")
        let body = Self::extract_body_from_clause(when_clause);

        // Without an explicit action, `method` keeps its GET default.
        path.map(|path| WhenAction::Http { method, path, body })
    }

    /// Match a parameterized glossary term against a when clause
    /// Example: term "a visitor goes to {path}" with meaning "GET {path}"
    /// Input: "a visitor goes to /"
    /// Returns: Some(("GET", "/", None))
    ///
    /// Supports recursive glossary resolution:
    /// If glossary has "the home page" -> "/" and "a user visits {path}" -> "GET {path}"
    /// Then "a user visits the home page" resolves to "GET /"
    fn match_parameterized_when_term(
        &self,
        clause: &str,
        term: &GlossaryTerm,
    ) -> Option<(String, String, Option<String>)> {
        let term_text = &term.term;
        let meaning = &term.meaning;

        // Check if term has a parameter placeholder ($param or {param})
        if !term_text.contains('$') && !term_text.contains('{') {
            return None;
        }

        // Build a regex pattern from the term
        // "a visitor goes to {path}" -> "a visitor goes to (.+)"
        let pattern = Self::term_to_regex_pattern(term_text);
        let re = regex::Regex::new(&format!("(?i)^{}$", pattern)).ok()?;

        // Try to match the clause
        let caps = re.captures(clause)?;

        // Extract parameter values
        let mut params: HashMap<String, String> = HashMap::new();
        let param_names = Self::extract_param_names(term_text);

        for (i, name) in param_names.iter().enumerate() {
            if let Some(value) = caps.get(i + 1) {
                let captured_value = value.as_str().to_string();
                // Recursively resolve the captured value through the glossary
                let resolved_value = self.resolve_glossary_term(&captured_value);
                params.insert(name.clone(), resolved_value);
            }
        }

        // Substitute parameters in the meaning (handle both $param and {param} syntax)
        let mut expanded = meaning.clone();
        for (name, value) in &params {
            expanded = expanded.replace(&format!("${}", name), value);
            expanded = expanded.replace(&format!("{{{}}}", name), value);
        }

        // Parse the expanded meaning to extract method, path, and optional body
        // Expected formats:
        //   "GET /path"
        //   "POST /path"
        //   "POST /path body {\"key\":\"value\"}"
        //   "POST /path body {key}"  (where {key} was substituted from glossary param)
        let parts: Vec<&str> = expanded.trim().splitn(2, ' ').collect();
        if parts.len() == 2 {
            let method = parts[0].to_uppercase();
            if ["GET", "POST", "PUT", "DELETE", "PATCH"].contains(&method.as_str()) {
                // Check if the remainder contains " body " separator (case-insensitive)
                // Uses ASCII-safe lowercase comparison — " body " is pure ASCII so
                // byte indices from the lowercased string are valid on the original.
                let remainder = parts[1];
                if let Some(body_idx) = remainder.to_ascii_lowercase().find(" body ") {
                    let path = remainder[..body_idx].trim().to_string();
                    let body = remainder[body_idx + 6..].trim().to_string();
                    let body = if body.is_empty() { None } else { Some(body) };
                    return Some((method, path, body));
                }
                return Some((method, remainder.to_string(), None));
            }
        }

        None
    }

    /// Resolve a value through the glossary recursively
    /// If the value matches a glossary term, return its meaning
    /// Otherwise return the original value
    fn resolve_glossary_term(&self, value: &str) -> String {
        let trimmed = value.trim();

        // If value already looks like a path (starts with /), use it directly
        if trimmed.starts_with('/') {
            return trimmed.to_string();
        }

        let value_lower = trimmed.to_lowercase();

        // Look for an exact match in the glossary
        for term in self.terms.values() {
            if term.term.to_lowercase().trim() == value_lower {
                // Found a match - return the meaning
                // Don't recurse infinitely - just one level of resolution
                return term.meaning.clone();
            }
        }

        // No match found - return original value
        trimmed.to_string()
    }

    /// Convert a parameterized term to a regex pattern
    /// "a visitor goes to {path}" -> "a visitor goes to (.+)"
    /// Supports both $param and {param} syntax
    fn term_to_regex_pattern(term: &str) -> String {
        let mut pattern = regex::escape(term);
        // Replace escaped $param with capture group
        let re_dollar = regex::Regex::new(r"\\\$(\w+)").unwrap();
        pattern = re_dollar.replace_all(&pattern, "(.+)").to_string();
        // Replace escaped {param} with capture group
        let re_brace = regex::Regex::new(r"\\\{(\w+)\\\}").unwrap();
        pattern = re_brace.replace_all(&pattern, "(.+)").to_string();
        pattern
    }

    /// Extract parameter names from a term
    /// "a visitor goes to {path}" -> ["path"]
    /// Supports both $param and {param} syntax
    fn extract_param_names(term: &str) -> Vec<String> {
        let mut names = Vec::new();

        // Extract $param style
        let re_dollar = regex::Regex::new(r"\$(\w+)").unwrap();
        for cap in re_dollar.captures_iter(term) {
            if let Some(m) = cap.get(1) {
                names.push(m.as_str().to_string());
            }
        }

        // Extract {param} style
        let re_brace = regex::Regex::new(r"\{(\w+)\}").unwrap();
        for cap in re_brace.captures_iter(term) {
            if let Some(m) = cap.get(1) {
                let name = m.as_str().to_string();
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }

        names
    }

    /// Match a clause against a term pattern and return captured parameters
    /// Example: clause "slugify 'Hello World'" matches term "slugify {input}"
    /// Returns: Some(HashMap { "input": "Hello World" })
    fn match_term_pattern(
        &self,
        clause: &str,
        term_pattern: &str,
    ) -> Option<HashMap<String, String>> {
        // Build a regex pattern from the term
        let pattern = Self::term_to_regex_pattern(term_pattern);
        let re = regex::Regex::new(&format!("(?i)^{}$", pattern)).ok()?;

        // Try to match the clause
        let caps = re.captures(clause)?;

        // Extract parameter values
        let mut params = HashMap::new();
        let param_names = Self::extract_param_names(term_pattern);

        for (i, name) in param_names.iter().enumerate() {
            if let Some(value) = caps.get(i + 1) {
                let mut captured = value.as_str().to_string();
                // Remove surrounding quotes if present
                if (captured.starts_with('"') && captured.ends_with('"'))
                    || (captured.starts_with('\'') && captured.ends_with('\''))
                {
                    captured = captured[1..captured.len() - 1].to_string();
                }
                params.insert(name.clone(), captured);
            }
        }

        if params.is_empty() && !param_names.is_empty() {
            None
        } else {
            Some(params)
        }
    }

    /// Extract a path from a glossary term's meaning
    fn extract_path_from_meaning(meaning: &str) -> Option<String> {
        // Pattern: contains "/" followed by optional path
        // Examples: 'The root path "/"', 'endpoint /api/status', 'at /users'

        // Try to find quoted path first: "/path"
        if let Some(start) = meaning.find('"') {
            if let Some(end) = meaning[start + 1..].find('"') {
                let path = &meaning[start + 1..start + 1 + end];
                if path.starts_with('/') {
                    return Some(path.to_string());
                }
            }
        }

        // Try to find unquoted path: /path (word starting with /)
        for word in meaning.split_whitespace() {
            if word.starts_with('/') {
                // Clean up trailing punctuation
                let path = word.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '/');
                return Some(path.to_string());
            }
        }

        None
    }

    /// Extract path directly from the when clause (e.g., "visits /api/tasks")
    fn extract_path_from_clause(clause: &str) -> Option<String> {
        for word in clause.split_whitespace() {
            if word.starts_with('/') {
                let path = word.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '/');
                return Some(path.to_string());
            }
        }
        None
    }

    /// Extract body content from when clause (e.g., 'with title "Buy groceries"')
    fn extract_body_from_clause(clause: &str) -> Option<String> {
        // Look for patterns like: with title "value", with body {...}
        if let Some(with_idx) = clause.to_lowercase().find("with ") {
            let rest = &clause[with_idx + 5..];

            // Try to extract JSON if present
            if let Some(json_start) = rest.find('{') {
                if let Some(json_end) = rest.rfind('}') {
                    let json = &rest[json_start..=json_end];
                    return Some(json.to_string());
                }
            }

            // Try to extract quoted values for common patterns
            // "with title "Buy groceries"" -> {"title": "Buy groceries"}
            if let Some(title_idx) = rest.to_lowercase().find("title ") {
                let after_title = &rest[title_idx + 6..];
                if let Some(q1) = after_title.find('"') {
                    if let Some(q2) = after_title[q1 + 1..].find('"') {
                        let title = &after_title[q1 + 1..q1 + 1 + q2];
                        return Some(format!(r#"{{"title": "{}", "completed": false}}"#, title));
                    }
                }
            }
        }
        None
    }

    /// Resolve an outcome clause to an assertion using IAL vocabulary
    /// Examples: "they see 'Task Manager'" -> BodyContains("Task Manager")
    ///
    /// Resolution flow:
    /// 1. Build IAL vocabulary from glossary (handles parameterized terms)
    /// 2. Look up the outcome in vocabulary - this expands glossary terms
    /// 3. Recursively resolve to get final assertion terms
    /// 4. Convert to Assertion enum values
    pub fn resolve_outcome(&self, outcome: &str) -> Option<Assertion> {
        // Use resolve_outcomes and return the first result for backwards compatibility
        let assertions = self.resolve_outcomes(outcome);
        assertions.into_iter().next()
    }

    /// Resolve an outcome to ALL assertions it expands to (handles compound glossary terms)
    ///
    /// For example, "has proper layout" might expand to:
    /// - has site branding → body contains "NTNT"
    /// - has navigation → body contains "Learn", body contains "Blog"
    /// - body contains "footer"
    ///
    /// This returns all 4 assertions, not just the first one.
    pub fn resolve_outcomes(&self, outcome: &str) -> Vec<Assertion> {
        self.resolve_outcomes_with_context(outcome, &[], &[])
    }

    /// Resolve an outcome with full context (components and invariants).
    ///
    /// This version includes invariants in the vocabulary so that
    /// `check: invariant.url_slug` can expand to the invariant's assertions.
    pub fn resolve_outcomes_with_context(
        &self,
        outcome: &str,
        components: &[Component],
        invariants: &[Invariant],
    ) -> Vec<Assertion> {
        self.resolve_outcome_parts(outcome, components, invariants)
            .0
    }

    /// The checks of an outcome, and the parts of its glossary terms that
    /// resolve to nothing.
    fn resolve_outcome_parts(
        &self,
        outcome: &str,
        components: &[Component],
        invariants: &[Invariant],
    ) -> (Vec<Assertion>, Vec<String>) {
        // Build IAL vocabulary from glossary, components, and invariants
        if let Some(predicate) = self.native_predicate(outcome) {
            return (vec![predicate], vec![]);
        }
        let vocab = self.to_ial_vocabulary_full(components, invariants);

        // Convert outcome to IAL format ($param -> {param}) for lookup
        let ial_outcome = Self::convert_params_to_ial(outcome);

        // Initialize cycle detection state
        let mut visited = HashSet::new();
        let mut unknown = Vec::new();

        // Try to resolve through IAL vocabulary first
        let mut assertions =
            self.resolve_outcomes_via_ial(&ial_outcome, &vocab, &mut visited, &mut unknown, 0);

        // If no IAL resolution, fall back to direct pattern matching
        if assertions.is_empty() {
            if let Some(assertion) = self.resolve_outcome_direct(outcome) {
                assertions.push(assertion);
            }
        }

        (assertions, unknown)
    }

    /// Maximum recursion depth for glossary resolution (safety limit)
    const MAX_GLOSSARY_DEPTH: usize = 50;

    /// Normalize a term for cycle detection.
    /// Strips parameter values to detect cycles like: "a {x}" -> "b {x}" -> "a {y}"
    fn normalize_for_cycle(text: &str) -> String {
        // Simple normalization: replace quoted strings and {param} values with placeholders
        let mut result = String::new();
        let mut chars = text.chars().peekable();

        while let Some(c) = chars.next() {
            if c == '"' {
                // Skip quoted string content
                result.push_str("<P>");
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == '"' {
                        break;
                    }
                }
            } else if c == '{' {
                // Skip {param} content
                result.push_str("<P>");
                while let Some(&next) = chars.peek() {
                    chars.next();
                    if next == '}' {
                        break;
                    }
                }
            } else {
                result.push(c);
            }
        }

        result.to_lowercase()
    }

    /// Resolve an outcome through IAL vocabulary lookup and term expansion.
    /// Returns ALL assertions from compound terms (recursive).
    ///
    /// Includes cycle detection and max depth limits to prevent infinite loops
    /// from cyclic glossary definitions.
    fn resolve_outcomes_via_ial(
        &self,
        outcome: &str,
        vocab: &Vocabulary,
        visited: &mut HashSet<String>,
        unknown: &mut Vec<String>,
        depth: usize,
    ) -> Vec<Assertion> {
        // Safety: max depth check
        if let Some(predicate) = self.native_predicate(outcome) {
            return vec![predicate];
        }
        if depth > Self::MAX_GLOSSARY_DEPTH {
            // Graceful degradation: return empty rather than crash
            return vec![];
        }

        // Normalize term for cycle detection
        let normalized = Self::normalize_for_cycle(outcome);

        // Safety: cycle detection
        if visited.contains(&normalized) {
            // Cycle detected - return empty to avoid infinite loop
            return vec![];
        }

        // Mark as visiting
        visited.insert(normalized.clone());

        let mut assertions = Vec::new();

        // Look up in vocabulary - this handles parameterized terms
        let project_definition = self.project_term(outcome).and_then(|(pattern, params)| {
            vocab
                .lookup_exact(&pattern)
                .map(|definition| (params, definition))
        });
        if let Some((params, definition)) = project_definition.or_else(|| vocab.lookup(outcome)) {
            match definition {
                ial::Definition::Terms(sub_terms) => {
                    // Expand ALL sub-terms and collect ALL assertions
                    for sub_term in sub_terms {
                        // Substitute captured params
                        let substituted = sub_term.substitute(&params);

                        // Try to convert the substituted term to an assertion
                        if let Some(assertion) = self.term_text_to_assertion(&substituted.text) {
                            assertions.push(assertion);
                        } else {
                            // Recursively resolve through vocabulary (this handles nested terms)
                            let known = unknown.len();
                            let nested = self.resolve_outcomes_via_ial(
                                &substituted.text,
                                vocab,
                                visited,
                                unknown,
                                depth + 1,
                            );
                            if !nested.is_empty() {
                                assertions.extend(nested);
                            } else if let Some(assertion) =
                                // Try direct pattern matching as final fallback
                                self.resolve_outcome_direct(&substituted.text)
                            {
                                assertions.push(assertion);
                            } else if unknown.len() == known {
                                unknown.push(substituted.text.clone());
                            }
                        }
                    }
                }
                ial::Definition::Primitive(primitive) => {
                    // Convert IAL primitive to Assertion
                    if let Some(assertion) = self.primitive_to_assertion(primitive, &params) {
                        assertions.push(assertion);
                    }
                }
            }
        }

        // Unmark as visiting (allow term to be used in different branches)
        visited.remove(&normalized);

        assertions
    }

    /// Convert an IAL primitive to an Assertion enum value
    fn primitive_to_assertion(
        &self,
        primitive: &ial::Primitive,
        params: &HashMap<String, ial::Value>,
    ) -> Option<Assertion> {
        if let ial::Primitive::Check { op, path, expected } = primitive {
            // Handle code quality assertions first (they use Bool/Number values directly)
            match (op, path.as_str()) {
                (ial::CheckOp::Equals, "code.quality.passed") => {
                    if let ial::Value::Bool(true) = expected {
                        return Some(Assertion::CodeQualityPassed);
                    }
                    return None;
                }
                (ial::CheckOp::Equals, "code.quality.error_count") => {
                    if let ial::Value::Number(n) = expected {
                        if *n == 0.0 {
                            return Some(Assertion::CodeQualityNoErrors);
                        } else {
                            return Some(Assertion::CodeQualityErrorCount(*n as u32));
                        }
                    }
                    return None;
                }
                (ial::CheckOp::Equals, "code.quality.warning_count") => {
                    if let ial::Value::Number(n) = expected {
                        if *n == 0.0 {
                            return Some(Assertion::CodeQualityNoWarnings);
                        }
                    }
                    return None;
                }
                _ => {}
            }

            // Substitute params in path (for patterns like response.headers.{name})
            let substituted_path = {
                let mut result = path.clone();
                for (name, value) in params {
                    if let ial::Value::String(v) = value {
                        result = result.replace(&format!("{{{}}}", name), v);
                    }
                }
                result
            };

            // Header existence has no expected value; the name lives in the path.
            if let (ial::CheckOp::Exists, Some(header_name)) =
                (op, substituted_path.strip_prefix("response.headers."))
            {
                if !header_name.is_empty() && !header_name.contains('{') {
                    return Some(Assertion::HeaderExists(header_name.to_string()));
                }
                return None;
            }

            // Substitute params in expected value for HTTP assertions
            let expected_str = match expected {
                ial::Value::String(s) => {
                    let mut result = s.clone();
                    for (name, value) in params {
                        if let ial::Value::String(v) = value {
                            result = result.replace(&format!("{{{}}}", name), v);
                        }
                    }
                    result
                }
                ial::Value::Number(n) => format!("{}", n),
                ial::Value::Range(start, end) => format!("{}-{}", start, end),
                _ => return None,
            };

            match (op, substituted_path.as_str()) {
                (ial::CheckOp::Equals, "response.status") => {
                    if let Ok(code) = expected_str.parse::<u16>() {
                        return Some(Assertion::Status(code));
                    }
                }
                (ial::CheckOp::InRange, "response.status") => {
                    // Status range like 2xx
                    if let ial::Value::Range(start, _) = expected {
                        return Some(Assertion::StatusClass((*start / 100.0) as u16));
                    }
                }
                (ial::CheckOp::Contains, "response.body") => {
                    return Some(Assertion::BodyContains(expected_str));
                }
                (ial::CheckOp::NotContains, "response.body") => {
                    return Some(Assertion::BodyNotContains(expected_str));
                }
                (ial::CheckOp::Contains, p) if p.starts_with("response.headers.") => {
                    let header_name = p.trim_start_matches("response.headers.");
                    return Some(Assertion::HeaderContains(
                        header_name.to_string(),
                        expected_str,
                    ));
                }
                (ial::CheckOp::Equals, p) if p.starts_with("response.headers.") => {
                    let header_name = p.trim_start_matches("response.headers.");
                    return Some(Assertion::HeaderEquals(
                        header_name.to_string(),
                        expected_str,
                    ));
                }
                (ial::CheckOp::Exists, p) if p.contains("json") || p.contains("id") => {
                    return Some(Assertion::JsonPathExists(expected_str));
                }
                // Unit test result assertions
                (ial::CheckOp::Equals, "result") => {
                    return Some(Assertion::ResultEquals(expected_str));
                }
                _ => {}
            }
        }
        None
    }

    fn project_term(&self, text: &str) -> Option<(String, HashMap<String, ial::Value>)> {
        if let Some(term) = self.get(text.trim()) {
            return Some((Self::convert_params_to_ial(&term.term), HashMap::new()));
        }
        self.terms
            .values()
            .filter_map(|term| {
                let pattern = Self::convert_params_to_ial(&term.term);
                if !pattern.contains('{') {
                    return None;
                }
                let params = ial::Pattern::new(pattern.clone()).match_text(text)?;
                Some((pattern, params))
            })
            .max_by(|(a, _), (b, _)| a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
    }

    /// Keep native literals intact before IAL compatibility parsing loses types.
    fn native_predicate(&self, text: &str) -> Option<Assertion> {
        // Explicit project vocabulary retains priority over primitive spelling.
        if self.project_term(text).is_some() {
            return None;
        }
        let text = text.trim();
        let lower = text.to_ascii_lowercase();
        if lower == "native assertions pass" {
            return Some(Assertion::NativeAssertions);
        }
        if let Some(assertion) = terms::parse(text) {
            return Some(assertion);
        }
        for prefix in ["result is ", "result equals "] {
            if lower.starts_with(prefix) {
                let value = text[prefix.len()..].trim();
                if !matches!(
                    value.to_ascii_lowercase().as_str(),
                    "lowercase" | "non-empty" | "non empty" | "deterministic" | "idempotent"
                ) {
                    return Some(Assertion::ResultEquals(value.to_string()));
                }
            }
        }
        None
    }

    /// Convert a term text string to an assertion (for resolved IAL terms)
    fn term_text_to_assertion(&self, text: &str) -> Option<Assertion> {
        if self.project_term(text).is_some() {
            return None;
        }
        let text_lower = text.to_lowercase();
        if let Some(predicate) = self.native_predicate(text) {
            return Some(predicate);
        }

        // Status assertions
        if text_lower.starts_with("status") {
            // "status: 200" or "status 200"
            let num_str: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = num_str.parse::<u16>() {
                return Some(Assertion::Status(code));
            }
        }

        // Body assertions (check "not contains" first to avoid false match)
        if text_lower.contains("body not contains") {
            if let Some(content) = Self::extract_quoted_text(text) {
                return Some(Assertion::BodyNotContains(content));
            }
        }

        if text_lower.contains("body contains") {
            if let Some(content) = Self::extract_quoted_text(text) {
                return Some(Assertion::BodyContains(content));
            }
        }

        // Header assertions
        if let Some(assertion) = parse_header_assertion_text(text) {
            return Some(assertion);
        }
        if text_lower.contains("header") && text_lower.contains("contains") {
            // Pattern: header "X" contains "Y" or header X contains "Y"
            let re = regex::Regex::new(r#"header\s+"?([^"]+)"?\s+contains\s+"([^"]+)""#).ok()?;
            if let Some(caps) = re.captures(text) {
                let header = caps.get(1)?.as_str().trim_matches('"').to_string();
                let value = caps.get(2)?.as_str().to_string();
                return Some(Assertion::HeaderContains(header, value));
            }
        }

        // JSON path assertions
        if text_lower.contains("has an id") || text_lower.contains("has id") {
            return Some(Assertion::JsonPathExists("id".to_string()));
        }

        // CLI assertions
        // "run 'command'" or 'run "command"'
        if text_lower.starts_with("run ") {
            if let Some(cmd) = Self::extract_quoted_text(text) {
                // Split command into program and args
                let parts: Vec<&str> = cmd.split_whitespace().collect();
                if !parts.is_empty() {
                    let program = parts[0].to_string();
                    let args: Vec<String> = parts[1..].iter().map(|s| s.to_string()).collect();
                    return Some(Assertion::CliRun(program, args));
                }
            }
        }

        // "exits successfully" or "exits with code 0"
        if text_lower.contains("exits successfully")
            || text_lower.contains("exit code 0")
            || text_lower == "exit code is 0"
        {
            return Some(Assertion::CliExitCode(0));
        }
        if text_lower.contains("exits with code") || text_lower.contains("exit code") {
            let num_str: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = num_str.parse::<i32>() {
                return Some(Assertion::CliExitCode(code));
            }
        }

        // "output contains" (check "not contains" first)
        if text_lower.contains("output not contains") {
            if let Some(content) = Self::extract_quoted_text(text) {
                return Some(Assertion::CliOutputNotContains(content));
            }
        }
        if text_lower.contains("output contains") {
            if let Some(content) = Self::extract_quoted_text(text) {
                return Some(Assertion::CliOutputContains(content));
            }
        }

        // "error output contains" or "stderr contains"
        if text_lower.contains("error output contains") || text_lower.contains("stderr contains") {
            if let Some(content) = Self::extract_quoted_text(text) {
                return Some(Assertion::CliErrorContains(content));
            }
        }

        // === Unit Test Assertions ===

        // "result is X", "result equals X", or "is X" where X is expected value
        if text_lower.starts_with("result is ")
            || text_lower.starts_with("result equals ")
            || text_lower.starts_with("is ")
        {
            // Check for special patterns first
            if text_lower.contains("lowercase") {
                return Some(Assertion::IsLowercase);
            }
            if text_lower.contains("non-empty") || text_lower.contains("non empty") {
                return Some(Assertion::IsNonEmpty);
            }
            // Check for property-based assertions
            if text_lower.contains("deterministic") {
                return Some(Assertion::PropertyDeterministic);
            }
            if text_lower.contains("idempotent") {
                return Some(Assertion::PropertyIdempotent);
            }
            // Extract quoted expected value
            if let Some(expected) = Self::extract_quoted_text(text) {
                return Some(Assertion::ResultEquals(expected));
            }
            // Try unquoted value after "result is ", "result equals ", or "is "
            let value = if text_lower.starts_with("result is ") {
                text.get(10..).unwrap_or("").trim() // Skip "result is "
            } else if text_lower.starts_with("result equals ") {
                text.get(14..).unwrap_or("").trim() // Skip "result equals "
            } else if text_lower.starts_with("is ") {
                text.get(3..).unwrap_or("").trim() // Skip "is "
            } else {
                text.trim()
            };
            if !value.is_empty() && value != "lowercase" && value != "non-empty" {
                return Some(Assertion::ResultEquals(value.to_string()));
            }
        }

        // "is lowercase"
        if text_lower == "is lowercase" || text_lower.contains("is lowercase") {
            return Some(Assertion::IsLowercase);
        }

        // "is non-empty"
        if text_lower == "is non-empty"
            || text_lower == "is nonempty"
            || text_lower.contains("non-empty")
            || text_lower.contains("nonempty")
        {
            return Some(Assertion::IsNonEmpty);
        }

        // "uses only [chars]" - extract character class
        if text_lower.contains("uses only") {
            // Pattern: "uses only [a-z0-9-]" or "uses only a-z0-9-"
            if let Some(start) = text.find('[') {
                if let Some(end) = text.find(']') {
                    let chars = text[start + 1..end].to_string();
                    return Some(Assertion::UsesOnlyChars(chars));
                }
            }
            // Try without brackets
            let after_uses_only = text_lower.trim_start_matches("uses only").trim();
            if !after_uses_only.is_empty() {
                return Some(Assertion::UsesOnlyChars(after_uses_only.to_string()));
            }
        }

        // "does not start with X"
        if text_lower.contains("does not start with") || text_lower.contains("doesn't start with") {
            if let Some(char_str) = Self::extract_quoted_text(text) {
                return Some(Assertion::DoesNotStartWith(char_str));
            }
        }

        // "does not end with X" or "does not end with space before X"
        if text_lower.contains("does not end with") || text_lower.contains("doesn't end with") {
            if let Some(char_str) = Self::extract_quoted_text(text) {
                // Handle "space before" modifier - prepend space to the pattern
                let pattern = if text_lower.contains("space before") {
                    format!(" {}", char_str)
                } else {
                    char_str
                };
                return Some(Assertion::DoesNotEndWith(pattern));
            }
        }

        // "does not contain X" (for unit tests, not HTTP body)
        if text_lower.contains("does not contain") && !text_lower.contains("body") {
            if let Some(pattern) = Self::extract_quoted_text(text) {
                return Some(Assertion::DoesNotContain(pattern));
            }
        }

        // "length is at most N" or "length is at most {param}"
        if text_lower.contains("length is at most") || text_lower.contains("length at most") {
            // Extract the value after "at most" - could be a number or {placeholder}
            if let Some(idx) = text_lower.find("at most") {
                let after = text[idx + 7..].trim();
                if !after.is_empty() {
                    // Store as string - will be parsed at runtime after substitution
                    return Some(Assertion::LengthAtMost(after.to_string()));
                }
            }
            // Fallback: try to extract just digits
            let num_str: String = text.chars().filter(|c| c.is_ascii_digit()).collect();
            if !num_str.is_empty() {
                return Some(Assertion::LengthAtMost(num_str));
            }
        }

        // "ends with ... or equals original"
        if text_lower.contains("ends with") && text_lower.contains("or equals original") {
            return Some(Assertion::EndsWithEllipsisOrOriginal);
        }

        // === Property-Based Assertions ===
        // "property: deterministic" or "is deterministic"
        if text_lower.contains("deterministic") {
            return Some(Assertion::PropertyDeterministic);
        }

        // "property: idempotent" or "is idempotent"
        if text_lower.contains("idempotent") {
            return Some(Assertion::PropertyIdempotent);
        }

        None
    }

    /// Direct pattern matching for built-in assertion patterns (fallback)
    fn resolve_outcome_direct(&self, outcome: &str) -> Option<Assertion> {
        let outcome_lower = outcome.to_lowercase();

        // "they see 'X'" or 'they see "X"'
        if outcome_lower.contains("see ") || outcome_lower.contains("sees ") {
            if let Some(text) = Self::extract_quoted_text(outcome) {
                return Some(Assertion::BodyContains(text));
            }
        }

        // "has an ID" pattern
        if Self::matches_word_pattern(&outcome_lower, "has an id")
            || Self::matches_word_pattern(&outcome_lower, "has id")
        {
            return Some(Assertion::JsonPathExists("id".to_string()));
        }

        // "as JSON" pattern
        if outcome_lower.contains("as json") {
            return Some(Assertion::HeaderContains(
                "Content-Type".to_string(),
                "application/json".to_string(),
            ));
        }

        // Direct status pattern
        if outcome_lower.starts_with("status") {
            let num_str: String = outcome.chars().filter(|c| c.is_ascii_digit()).collect();
            if let Ok(code) = num_str.parse::<u16>() {
                return Some(Assertion::Status(code));
            }
        }

        // Direct body contains pattern (check "not contains" first)
        if outcome_lower.contains("body not contains") {
            if let Some(text) = Self::extract_quoted_text(outcome) {
                return Some(Assertion::BodyNotContains(text));
            }
        }

        if outcome_lower.contains("body contains") {
            if let Some(text) = Self::extract_quoted_text(outcome) {
                return Some(Assertion::BodyContains(text));
            }
        }

        // Direct header pattern
        if let Some(assertion) = parse_header_assertion_text(outcome) {
            return Some(assertion);
        }
        if outcome_lower.contains("header") && outcome_lower.contains("contains") {
            let re = regex::Regex::new(r#"header\s+"([^"]+)"\s+contains\s+"([^"]+)""#).ok()?;
            if let Some(caps) = re.captures(outcome) {
                let header = caps.get(1)?.as_str().to_string();
                let value = caps.get(2)?.as_str().to_string();
                return Some(Assertion::HeaderContains(header, value));
            }
        }

        None
    }

    /// Check if a pattern matches with word boundaries (not as a substring of a larger word)
    fn matches_word_pattern(text: &str, pattern: &str) -> bool {
        if let Some(idx) = text.find(pattern) {
            let end_idx = idx + pattern.len();
            // Check that the character after the pattern (if any) is not alphanumeric
            if end_idx < text.len() {
                let next_char = text[end_idx..].chars().next().unwrap_or(' ');
                if next_char.is_alphanumeric() {
                    return false; // Pattern is part of a larger word
                }
            }
            true
        } else {
            false
        }
    }

    /// Extract text from quotes (single or double)
    fn extract_quoted_text(s: &str) -> Option<String> {
        // Try double quotes first
        if let Some(start) = s.find('"') {
            if let Some(end) = s[start + 1..].find('"') {
                return Some(s[start + 1..start + 1 + end].to_string());
            }
        }
        // Try single quotes
        if let Some(start) = s.find('\'') {
            if let Some(end) = s[start + 1..].find('\'') {
                return Some(s[start + 1..start + 1 + end].to_string());
            }
        }
        // Try smart quotes
        if let Some(start) = s.find('"') {
            if let Some(end) = s[start + 1..].find('"') {
                return Some(s[start + '"'.len_utf8()..start + '"'.len_utf8() + end].to_string());
            }
        }
        None
    }

    /// Resolve a full scenario to a TestCase, expanding component references
    /// Returns (TestCase, unresolved_outcomes, component_refs)
    /// where unresolved_outcomes are outcomes that couldn't be mapped
    /// and component_refs are IDs of components used
    pub fn resolve_scenario(
        &self,
        scenario: &Scenario,
        components: &[Component],
    ) -> Option<(TestCase, Vec<String>, Vec<String>)> {
        self.resolve_scenario_with_base_dir(scenario, components, &[], None)
    }

    /// Resolve `→` lines, expanding components. Returns the checks, the
    /// components used and the lines that resolve to nothing.
    fn resolve_outcomes_list(
        &self,
        outcomes: &[String],
        components: &[Component],
        invariants: &[Invariant],
    ) -> (Vec<Assertion>, Vec<String>, Vec<String>) {
        let mut assertions = Vec::new();
        let mut component_refs = Vec::new();
        let mut unresolved = Vec::new();
        for outcome in outcomes {
            // First check if this outcome references a component
            if let Some((component, params)) = self.resolve_component_reference(outcome, components)
            {
                // Add component to refs
                component_refs.push(component.id.clone());

                // Expand component's inherent behavior with parameter substitution
                for behavior in &component.inherent_behavior {
                    let substituted =
                        Self::substitute_params(behavior, &component.parameters, &params);
                    // Use resolve_outcomes_with_context for full invariant resolution
                    let resolved =
                        self.resolve_outcomes_with_context(&substituted, components, invariants);
                    if !resolved.is_empty() {
                        assertions.extend(resolved);
                    } else {
                        unresolved.push(substituted);
                    }
                }
            } else {
                // Use resolve_outcomes_with_context for full invariant resolution
                let resolved = self.resolve_outcomes_with_context(outcome, components, invariants);
                if !resolved.is_empty() {
                    assertions.extend(resolved);
                } else {
                    // Track unresolved outcome
                    unresolved.push(outcome.clone());
                }
            }
        }
        (assertions, component_refs, unresolved)
    }

    /// Resolve a scenario to a TestCase with optional base directory for code quality checks.
    pub fn resolve_scenario_with_base_dir(
        &self,
        scenario: &Scenario,
        components: &[Component],
        invariants: &[Invariant],
        base_dir: Option<&str>,
    ) -> Option<(TestCase, Vec<String>, Vec<String>)> {
        // Resolve preconditions from Given clause if present
        let mut preconditions = Vec::new();
        let mut unresolved = Vec::new();
        if let Some(given) = &scenario.given_clause {
            // Try to resolve Given clause as an outcome (e.g., "no tasks exist")
            // This becomes precondition assertions to verify before the test
            // Use resolve_outcomes_with_context for full invariant resolution
            let resolved = self.resolve_outcomes_with_context(given, components, invariants);
            if resolved.is_empty() {
                unresolved.push(format!("Unresolved Given: {given}"));
            }
            preconditions.extend(resolved);
        }

        // Resolve the when clause to get the action
        let when_action = self.resolve_when_clause(&scenario.when_clause)?;
        if matches!(when_action, WhenAction::FunctionCall { .. }) {
            if let Some(given) = &scenario.given_clause {
                unresolved = vec![format!("Native Given setup is not supported; put setup inside the named .tnt function: {given}")];
                preconditions.clear();
            }
        }

        // Resolve each outcome to an assertion
        let mut assertions = Vec::new();

        // Determine method/path/body based on action type
        let (method, path, body, is_http) = match &when_action {
            WhenAction::Http { method, path, body } => {
                (method.clone(), path.clone(), body.clone(), true)
            }
            WhenAction::CodeQuality { file, .. } => {
                // Code quality scenarios use a special method marker
                // No default HTTP assertions for code quality
                // Use base_dir if provided, otherwise default to "."
                let quality_path = file.clone().unwrap_or_else(|| {
                    base_dir
                        .map(|d| d.to_string())
                        .unwrap_or_else(|| ".".to_string())
                });
                ("CODE_QUALITY".to_string(), quality_path, None, false)
            }
            WhenAction::FunctionCall {
                source_file,
                function_name,
                args,
            } => {
                // Unit test scenarios use FUNCTION_CALL method marker
                // Format: method="FUNCTION_CALL", path="source_file::function_name", body=args as JSON
                let fn_path = format!("{}::{}", source_file, function_name);
                let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
                ("FUNCTION_CALL".to_string(), fn_path, Some(args_json), false)
            }
        };

        let (resolved, component_refs, missing) =
            self.resolve_outcomes_list(&scenario.outcomes, components, invariants);
        assertions.extend(resolved);
        unresolved.extend(missing);

        // For HTTP requests, add default status only if no explicit status assertion was provided
        // This allows scenarios to explicitly test error responses (like 404) without conflict
        let default_status = is_http
            && !assertions
                .iter()
                .any(|a| matches!(a, Assertion::Status(_) | Assertion::StatusClass(_)));
        if default_status {
            // POST typically returns 201 (Created), others return 200
            let status = if method == "POST" { 201 } else { 200 };
            assertions.insert(0, Assertion::Status(status));
        }

        Some((
            TestCase {
                method,
                path,
                body,
                assertions,
                default_status,
                preconditions,
                scenario_name: Some(scenario.name.clone()),
            },
            unresolved,
            component_refs,
        ))
    }

    /// Resolve a scenario with test data or corpus expansion.
    ///
    /// If the scenario's when clause references test data via `input: test_data.X`,
    /// this returns one TestCase per row in the test data, with values substituted.
    /// If it references a corpus via `input: corpus.X`, it generates test cases from
    /// the built-in corpus (strings, numbers, edge).
    /// Otherwise, returns a single TestCase.
    ///
    /// Returns `(Vec<TestCase>, unresolved_outcomes, component_refs, input_ref)`.
    pub fn resolve_scenario_with_test_data(
        &self,
        scenario: &Scenario,
        components: &[Component],
        invariants: &[Invariant],
        test_data: &[TestDataSection],
        base_dir: Option<&str>,
    ) -> Option<ExpandedScenario> {
        // First, get the base resolution to understand the scenario structure
        let (base_test, unresolved, component_refs) =
            self.resolve_scenario_with_base_dir(scenario, components, invariants, base_dir)?;

        // Check if the when clause references test data or corpus
        let input_ref = self.extract_input_reference(&scenario.when_clause);

        // Get rows to expand - either from test_data sections or built-in corpus
        let rows: Vec<HashMap<String, String>> = if let Some(ref input_id) = input_ref {
            if input_id.starts_with("corpus.") {
                // Generate rows from built-in corpus
                Self::generate_corpus_rows(input_id)
            } else if input_id.starts_with("test_data.") {
                // Look up in test data sections
                test_data
                    .iter()
                    .find(|td| &td.id == input_id)
                    .map(|td| {
                        if base_test.method == "FUNCTION_CALL" && !td.literal_rows.is_empty() {
                            td.literal_rows.clone()
                        } else {
                            td.rows.clone()
                        }
                    })
                    .unwrap_or_default()
            } else {
                vec![]
            }
        } else {
            vec![]
        };

        // If we have rows to expand, create test cases for each
        if !rows.is_empty() {
            let mut test_cases = Vec::new();

            for row in &rows {
                // Create a new TestCase with substituted values
                let mut tc = base_test.clone();

                // Substitute row values into path, body, and assertions
                tc.path = self.substitute_row_values(&tc.path, row);
                if let Some(ref body) = tc.body {
                    // Use JSON-aware substitution for function call args
                    tc.body = Some(self.substitute_row_values_json(body, row));
                }

                // Substitute row values into assertions
                tc.assertions = tc
                    .assertions
                    .iter()
                    .map(|assertion| self.substitute_assertion_values(assertion, row))
                    .collect();

                // Update scenario name to include row info
                if let Some(ref name) = tc.scenario_name {
                    // Create a concise row description
                    let row_desc: Vec<String> = row
                        .iter()
                        .take(2) // Just first 2 columns for brevity
                        .map(|(k, v)| {
                            let v_short = safe_truncate(v, 20);
                            format!("{}={}", k, v_short)
                        })
                        .collect();
                    tc.scenario_name = Some(format!("{} [{}]", name, row_desc.join(", ")));
                }

                test_cases.push(tc);
            }

            return Some((test_cases, unresolved, component_refs, input_ref));
        }

        if let Some(ref input) = input_ref {
            let mut unresolved = unresolved;
            unresolved.push(format!(
                "Input data {input:?} is missing, empty or unsupported"
            ));
            return Some((vec![], unresolved, component_refs, input_ref));
        }
        // No test data expansion - return single test case
        Some((vec![base_test], unresolved, component_refs, input_ref))
    }

    /// Extract input reference from a when clause.
    ///
    /// Looks for glossary terms with `input: test_data.X` or `input: corpus.X` keyword syntax.
    /// Returns the input reference string (e.g., "test_data.examples" or "corpus.strings").
    fn extract_input_reference(&self, when_clause: &str) -> Option<String> {
        let when_lower = when_clause.to_lowercase();

        // Look for glossary terms that match the when clause
        for term in self.terms.values() {
            let term_pattern = Self::strip_param_placeholders(&term.term);
            let term_lower = term_pattern.to_lowercase();

            if when_lower.contains(term_lower.trim()) {
                // Check if this term has keyword syntax with input:
                if KeywordSyntax::is_keyword_syntax(&term.meaning) {
                    if let Some(syntax) = KeywordSyntax::parse(&term.meaning) {
                        if let Some(ref input) = syntax.input {
                            return Some(input.clone());
                        }
                    }
                }
            }
        }

        None
    }

    /// Extract test data reference from a when clause (backward compatibility).
    #[allow(dead_code)]
    fn extract_test_data_reference(&self, when_clause: &str) -> Option<String> {
        self.extract_input_reference(when_clause)
            .filter(|r| r.starts_with("test_data."))
    }

    /// Substitute test data row values into an assertion.
    ///
    /// Handles different assertion types and substitutes placeholders.
    fn substitute_assertion_values(
        &self,
        assertion: &Assertion,
        row: &HashMap<String, String>,
    ) -> Assertion {
        match assertion {
            Assertion::BodyContains(text) => {
                Assertion::BodyContains(self.substitute_row_values(text, row))
            }
            Assertion::BodyNotContains(text) => {
                Assertion::BodyNotContains(self.substitute_row_values(text, row))
            }
            Assertion::BodyMatches(pattern) => {
                Assertion::BodyMatches(self.substitute_row_values(pattern, row))
            }
            Assertion::HeaderContains(header, value) => Assertion::HeaderContains(
                self.substitute_row_values(header, row),
                self.substitute_row_values(value, row),
            ),
            Assertion::HeaderExists(header) => {
                Assertion::HeaderExists(self.substitute_row_values(header, row))
            }
            Assertion::HeaderEquals(header, value) => Assertion::HeaderEquals(
                self.substitute_row_values(header, row),
                self.substitute_row_values(value, row),
            ),
            Assertion::ResponseTimeUnder(limit) => {
                Assertion::ResponseTimeUnder(self.substitute_row_values(limit, row))
            }
            // Unit test assertions that may have parameter placeholders
            Assertion::StartsWith(s) => Assertion::StartsWith(self.substitute_row_values(s, row)),
            Assertion::EndsWith(s) => Assertion::EndsWith(self.substitute_row_values(s, row)),
            Assertion::AtLeast(s) => Assertion::AtLeast(self.substitute_row_values(s, row)),
            Assertion::AtMost(s) => Assertion::AtMost(self.substitute_row_values(s, row)),
            Assertion::ResultEquals(expected) => {
                Assertion::ResultEquals(self.substitute_row_values(expected, row))
            }
            Assertion::UsesOnlyChars(chars) => {
                Assertion::UsesOnlyChars(self.substitute_row_values(chars, row))
            }
            Assertion::DoesNotStartWith(s) => {
                Assertion::DoesNotStartWith(self.substitute_row_values(s, row))
            }
            Assertion::DoesNotEndWith(s) => {
                Assertion::DoesNotEndWith(self.substitute_row_values(s, row))
            }
            Assertion::DoesNotContain(s) => {
                Assertion::DoesNotContain(self.substitute_row_values(s, row))
            }
            Assertion::LengthAtMost(s) => {
                Assertion::LengthAtMost(self.substitute_row_values(s, row))
            }
            // Other assertion types don't have string fields that need substitution
            _ => assertion.clone(),
        }
    }

    /// Substitute test data row values into a string.
    ///
    /// Replaces `{column_name}` placeholders with values from the row.
    fn substitute_row_values(&self, s: &str, row: &HashMap<String, String>) -> String {
        let mut result = s.to_string();
        for (key, value) in row {
            let placeholder = format!("{{{}}}", key);
            result = result.replace(&placeholder, value);
        }
        result
    }

    /// Substitute row values in a JSON body string, properly escaping values for JSON.
    fn substitute_row_values_json(&self, s: &str, row: &HashMap<String, String>) -> String {
        let mut result = s.to_string();
        for (key, value) in row {
            let placeholder = format!("\"{{{}}}", key); // Look for "{key}" in JSON
                                                        // Escape the value for JSON (handle quotes, backslashes, newlines, tabs)
            let escaped = value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t");
            let replacement = format!("\"{}\"", escaped); // Replace with properly escaped JSON string
            result = result.replace(&format!("{}\"", placeholder), &replacement);

            // Also handle plain placeholder in JSON context
            let plain_placeholder = format!("{{{}}}", key);
            result = result.replace(&plain_placeholder, &escaped);
        }
        result
    }

    /// Generate corpus test data rows for built-in corpora.
    ///
    /// Supported corpora:
    /// - `corpus.strings` - Edge case strings (empty, whitespace, unicode, long, special chars)
    /// - `corpus.numbers` - Edge case numbers (0, -1, 1, MAX_INT, MIN_INT, floats)
    /// - `corpus.edge` - General edge cases (null-like values, empty collections)
    ///
    /// Returns rows with a single "input" column containing the test value.
    pub fn generate_corpus_rows(corpus_name: &str) -> Vec<HashMap<String, String>> {
        match corpus_name {
            "corpus.strings" | "strings" => Self::corpus_strings(),
            "corpus.numbers" | "numbers" => Self::corpus_numbers(),
            "corpus.edge" | "edge" => Self::corpus_edge(),
            _ => vec![], // Unknown corpus
        }
    }

    /// String corpus: edge case strings for testing text processing
    fn corpus_strings() -> Vec<HashMap<String, String>> {
        let values = vec![
            // Empty and whitespace
            "",
            "   ",
            "\t\n",
            // Normal cases
            "Hello World",
            "simple",
            // Case variations
            "UPPERCASE",
            "lowercase",
            "MixedCase",
            // Numbers in strings
            "123",
            "test123",
            "123test",
            // Special characters
            "!@#$%^&*()",
            "hello-world",
            "hello_world",
            "hello.world",
            // Punctuation
            "What's up?",
            "Hello, World!",
            "test...more",
            // Leading/trailing special chars
            "-leading",
            "trailing-",
            "--double--",
            // Long string
            "This is a very long string that goes on and on and might cause issues with truncation or buffer limits in some systems",
            // Single character
            "a",
            // Unicode (safe subset - no emoji to avoid boundary issues)
            "Cafe",
            "Nino",
            // Quotes
            "\"quoted\"",
            "'single'",
            // Path-like
            "path/to/file",
            "../parent",
            // URL-like
            "http://example.com",
            // SQL injection attempt (for robustness testing)
            "'; DROP TABLE posts;--",
            // HTML/script injection
            "<script>alert('xss')</script>",
        ];

        values
            .into_iter()
            .map(|v| {
                let mut row = HashMap::new();
                row.insert("input".to_string(), v.to_string());
                row
            })
            .collect()
    }

    /// Number corpus: edge case numbers for testing numeric processing
    fn corpus_numbers() -> Vec<HashMap<String, String>> {
        let values = vec![
            "0",
            "1",
            "-1",
            "42",
            "-42",
            "100",
            "1000",
            "999999",
            "-999999",
            "2147483647",  // i32::MAX
            "-2147483648", // i32::MIN
            "0.0",
            "0.5",
            "-0.5",
            "3.14159",
            "0.001",
            "1000.001",
            "-1000.001",
        ];

        values
            .into_iter()
            .map(|v| {
                let mut row = HashMap::new();
                row.insert("input".to_string(), v.to_string());
                row
            })
            .collect()
    }

    /// Edge corpus: general edge cases for testing robustness
    fn corpus_edge() -> Vec<HashMap<String, String>> {
        let values = vec![
            // Empty/null-like
            "",
            "null",
            "NULL",
            "nil",
            "None",
            "undefined",
            // Boolean-like strings
            "true",
            "false",
            "True",
            "False",
            "yes",
            "no",
            "0",
            "1",
            // Whitespace variants
            " ",
            "  ",
            "\t",
            "\n",
            "\r\n",
            // Special JSON values
            "[]",
            "{}",
            "\"\"",
        ];

        values
            .into_iter()
            .map(|v| {
                let mut row = HashMap::new();
                row.insert("input".to_string(), v.to_string());
                row
            })
            .collect()
    }

    /// Check if an outcome references a component and extract parameters
    /// Example: "success message with 'Welcome'" → (SuccessMessage component, ["Welcome"])
    fn resolve_component_reference<'a>(
        &self,
        outcome: &str,
        components: &'a [Component],
    ) -> Option<(&'a Component, Vec<String>)> {
        // Look for component references in glossary terms
        // Pattern: "success response with 'X'" where glossary maps "success response with $message" to component

        for term in self.terms.values() {
            // Check if the term's meaning references a component
            if !term.meaning.to_lowercase().contains("component.") {
                continue;
            }

            // Strip parameter placeholders from term for matching
            // "success response with \"$message\"" → "success response with"
            let term_pattern = Self::strip_param_placeholders(&term.term);
            let term_pattern_lower = term_pattern.to_lowercase().trim().to_string();
            let outcome_lower = outcome.to_lowercase();

            // Check if outcome contains this term pattern
            if outcome_lower.contains(&term_pattern_lower) {
                // Extract component ID from meaning
                if let Some(comp_id) = Self::extract_component_id(&term.meaning) {
                    // Find the component
                    if let Some(component) = components.iter().find(|c| c.id == comp_id) {
                        // Extract parameter values from the outcome
                        let params = Self::extract_component_params(outcome);
                        return Some((component, params));
                    }
                }
            }
        }

        None
    }

    /// Strip parameter placeholders from a term for matching
    /// Example: "success response with \"$message\"" → "success response with"
    fn strip_param_placeholders(term: &str) -> String {
        let mut result = term.to_string();

        // Remove $param patterns (with or without quotes)
        // Pattern: "$name" or '$name' or $name
        let re_quoted = regex::Regex::new(r#"["'""]\$\w+["'""]\s*"#).unwrap();
        result = re_quoted.replace_all(&result, "").to_string();

        let re_unquoted = regex::Regex::new(r#"\$\w+\s*"#).unwrap();
        result = re_unquoted.replace_all(&result, "").to_string();

        result.trim().to_string()
    }

    /// Extract component ID from a glossary meaning
    /// Example: "Displays component.success_message" → "component.success_message"
    fn extract_component_id(meaning: &str) -> Option<String> {
        // Look for "component." followed by identifier
        if let Some(start) = meaning.find("component.") {
            let rest = &meaning[start..];
            // Extract until whitespace or end
            let end = rest
                .find(|c: char| c.is_whitespace() || c == ')' || c == ',')
                .unwrap_or(rest.len());
            return Some(rest[..end].to_string());
        }
        None
    }

    /// Extract parameter values from outcome text
    /// Example: "success message with 'Welcome to the Test Server'" → ["Welcome to the Test Server"]
    fn extract_component_params(outcome: &str) -> Vec<String> {
        let mut params = Vec::new();

        // Extract all quoted strings as parameters
        let mut chars = outcome.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '"' || ch == '\'' {
                let quote = ch;
                let mut param = String::new();
                for next in chars.by_ref() {
                    if next == quote || next == '"' || next == '\'' {
                        break;
                    }
                    param.push(next);
                }
                if !param.is_empty() {
                    params.push(param);
                }
            }
        }

        params
    }

    /// Substitute parameters in a behavior string
    /// Example: "page contains \"$text\"" with params=["Welcome"] → "page contains \"Welcome\""
    fn substitute_params(
        behavior: &str,
        param_names: &[String],
        param_values: &[String],
    ) -> String {
        let mut result = behavior.to_string();

        for (i, name) in param_names.iter().enumerate() {
            if let Some(value) = param_values.get(i) {
                // Replace $param_name with actual value
                let pattern = format!("${}", name);
                result = result.replace(&pattern, value);
            }
        }

        result
    }
}

// ============================================================================
// COMPONENT SYSTEM (Reusable Intent Blocks)
// ============================================================================

/// A reusable component with inherent behavior and scenarios
#[derive(Debug, Clone, Serialize)]
pub struct Component {
    /// Component ID (e.g., "component.error_popup")
    pub id: String,
    /// Component name (e.g., "Error Popup")
    pub name: String,
    /// Optional description
    pub description: Option<String>,
    /// Parameters this component accepts (e.g., ["message"])
    pub parameters: Vec<String>,
    /// Assertions that always apply when component is referenced (Inherent Behavior)
    pub inherent_behavior: Vec<String>,
    /// Additional scenarios for this component
    pub scenarios: Vec<Scenario>,
}

// ============================================================================
// INVARIANT SYSTEM (Bundled Assertions)
// ============================================================================

/// An invariant is a bundle of assertions that can be referenced by ID
/// Example:
///   Invariant: URL Slug
///     id: invariant.url_slug
///     Assertions:
///       → uses only [a-z0-9-]
///       → is lowercase
#[derive(Debug, Clone, Serialize)]
pub struct Invariant {
    /// Invariant ID (e.g., "invariant.url_slug")
    pub id: String,
    /// Invariant name (e.g., "URL Slug")
    pub name: String,
    /// Optional description
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional parameters this invariant accepts
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<String>,
    /// Bundled assertions (e.g., ["uses only [a-z0-9-]", "is lowercase"])
    pub assertions: Vec<String>,
}

// ============================================================================
// SCENARIO SYSTEM (Natural Language Tests)
// ============================================================================

/// A natural language scenario that can be executed as a test
#[derive(Debug, Clone, Serialize)]
pub struct Scenario {
    #[serde(skip)]
    pub journey: Option<journey::Plan>,
    #[serde(skip)]
    pub line: usize,
    /// Scenario name (e.g., "Successful login")
    pub name: String,
    /// Optional description explaining why this scenario exists
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional "Given" clause describing preconditions
    #[serde(skip_serializing_if = "Option::is_none")]
    pub given_clause: Option<String>,
    /// The "When" clause describing the trigger
    pub when_clause: String,
    /// The outcome clauses (each "→" line)
    pub outcomes: Vec<String>,
    /// Resolved test case (after glossary term resolution)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_test: Option<TestCase>,
    /// Component references used in outcomes (for cascading verification)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub component_refs: Vec<String>,
}

// ============================================================================
// ASSERTIONS
// ============================================================================

/// Parse a built-in header assertion line:
/// `header NAME exists`, `header NAME equals VALUE`, `header NAME contains VALUE`.
/// NAME and VALUE may be double-quoted, single-quoted, or bare; quotes are stripped.
fn parse_header_assertion_text(text: &str) -> Option<Assertion> {
    let re = regex::Regex::new(
        r#"(?i)^header\s+(?:"([^"]*)"|'([^']*)'|([^\s"']+))\s+(exists|equals|contains)(?:\s+(?:"([^"]*)"|'([^']*)'|(.+?)))?\s*$"#,
    )
    .ok()?;
    let caps = re.captures(text.trim())?;
    let name = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))?
        .as_str()
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }
    let value = caps
        .get(5)
        .or_else(|| caps.get(6))
        .or_else(|| caps.get(7))
        .map(|m| m.as_str().to_string());
    match (caps.get(4)?.as_str().to_ascii_lowercase().as_str(), value) {
        ("exists", None) => Some(Assertion::HeaderExists(name)),
        ("equals", Some(value)) => Some(Assertion::HeaderEquals(name, value)),
        ("contains", Some(value)) => Some(Assertion::HeaderContains(name, value)),
        _ => None,
    }
}

/// A single assertion within a test
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub enum Assertion {
    /// Check HTTP status code: `status: 200`
    Status(u16),
    /// Check the class of the status code: `status 2xx`
    StatusClass(u16),
    /// `body is empty`
    BodyIsEmpty,
    /// `body is not empty`
    BodyIsNotEmpty,
    /// `response is valid JSON`
    BodyIsJson,
    /// `response time < 500ms` or `response time < 2s`
    ResponseTimeUnder(String),
    /// A check that a `Constraint:` block adds to a scenario
    Constraint { name: String, check: Box<Assertion> },
    /// Check body contains text: `body contains "text"`
    BodyContains(String),
    /// Check body matches regex: `body matches r"pattern"`
    BodyMatches(String),
    /// Check body does not contain: `body not contains "error"`
    BodyNotContains(String),
    /// Check header value: `header "Content-Type" contains "text/html"`
    HeaderContains(String, String),
    /// Check header is present (case-insensitive name): `header "Location" exists`
    HeaderExists(String),
    /// Check header value is exactly equal: `header "Location" equals "/login"`
    HeaderEquals(String, String),
    /// Check JSON path exists: `json path "token" exists`
    JsonPathExists(String),
    /// Check JSON path equals value: `json path "status" == "ok"`
    JsonPathEquals(String, String),
    /// Check redirect: `redirects to "/dashboard"`
    RedirectsTo(String),

    // === CLI Assertions ===
    /// Run a CLI command: `run "ntnt lint server.tnt"`
    CliRun(String, Vec<String>),
    /// Check exit code: `exits successfully` or `exits with code 0`
    CliExitCode(i32),
    /// Check stdout contains: `output contains "text"`
    CliOutputContains(String),
    /// Check stdout does not contain: `output not contains "error"`
    CliOutputNotContains(String),
    /// Check stderr contains: `error output contains "text"`
    CliErrorContains(String),

    // === Code Quality Assertions ===
    /// Check that code quality passed: `code is valid`
    CodeQualityPassed,
    /// Check that there are no errors: `no syntax errors`
    CodeQualityNoErrors,
    /// Check that there are no warnings: `no lint warnings`
    CodeQualityNoWarnings,
    /// Check that error count is below threshold: `error count < N`
    CodeQualityErrorCount(u32),

    // === Unit Test Assertions ===
    /// Check result equals expected value: `result is "expected"`
    ResultEquals(String),
    /// The selected function is an assertion-bearing native test entry.
    NativeAssertions,
    /// Check result is lowercase: `is lowercase`
    IsLowercase,
    /// Check result is non-empty: `is non-empty`
    IsNonEmpty,
    /// Check result uses only allowed characters: `uses only [a-z0-9-]`
    UsesOnlyChars(String),
    /// Check result starts with text: `starts with "http://"`
    StartsWith(String),
    /// Check result ends with text: `ends with ".json"`
    EndsWith(String),
    /// Check a number is no less than this: `is at least 0`
    AtLeast(String),
    /// Check a number is no more than this: `is at most 255`
    AtMost(String),
    /// Check result does not start with character: `does not start with "-"`
    DoesNotStartWith(String),
    /// Check result does not end with character: `does not end with "-"`
    DoesNotEndWith(String),
    /// Check result does not contain pattern: `does not contain "--"`
    DoesNotContain(String),
    /// Check length is at most N: `length is at most N` or `length is at most {param}`
    /// Stores the value as a String to support placeholder substitution from test data
    LengthAtMost(String),
    /// Check ends with ellipsis or equals original: `ends with "..." or equals original`
    EndsWithEllipsisOrOriginal,

    // === Property-Based Assertions ===
    /// Check function is deterministic: same input always produces same output
    PropertyDeterministic,
    /// Check function is idempotent: f(f(x)) == f(x)
    PropertyIdempotent,
}

// ============================================================================
// WHEN CLAUSE ACTIONS
// ============================================================================

/// Represents the action to perform from a When clause.
/// Scenarios can trigger HTTP requests or code quality checks.
#[derive(Debug, Clone)]
pub enum WhenAction {
    /// HTTP request: method, path, optional body
    Http {
        method: String,
        path: String,
        body: Option<String>,
    },
    /// Code quality check: lint and/or validate .tnt files
    CodeQuality {
        file: Option<String>,
        lint: bool,
        validate: bool,
    },
    /// Function call for unit testing
    FunctionCall {
        source_file: String,
        function_name: String,
        args: Vec<String>,
    },
}

// ============================================================================
// IAL BRIDGE - Connects Intent assertions to the IAL term rewriting engine
// ============================================================================

impl Assertion {
    /// Convert an Assertion to its IAL term text representation
    pub fn to_ial_term(&self) -> String {
        match self {
            Assertion::Status(code) => format!("status: {}", code),
            Assertion::Constraint { check, .. } => check.to_ial_term(),
            Assertion::StatusClass(class) => format!("status {}xx", class),
            Assertion::BodyIsEmpty => "body is empty".to_string(),
            Assertion::BodyIsNotEmpty => "body is not empty".to_string(),
            Assertion::BodyIsJson => "response is valid JSON".to_string(),
            Assertion::ResponseTimeUnder(limit) => format!("response time < {}", limit),
            Assertion::StartsWith(s) => format!("starts with \"{}\"", s),
            Assertion::EndsWith(s) => format!("ends with \"{}\"", s),
            Assertion::AtLeast(n) => format!("is at least {}", n),
            Assertion::AtMost(n) => format!("is at most {}", n),
            Assertion::BodyContains(text) => format!("body contains \"{}\"", text),
            Assertion::BodyMatches(pattern) => format!("body matches \"{}\"", pattern),
            Assertion::BodyNotContains(text) => format!("body not contains \"{}\"", text),
            Assertion::HeaderContains(name, value) => {
                format!("header \"{}\" contains \"{}\"", name, value)
            }
            Assertion::HeaderExists(name) => format!("header \"{}\" exists", name),
            Assertion::HeaderEquals(name, value) => {
                format!("header \"{}\" equals \"{}\"", name, value)
            }
            Assertion::JsonPathExists(path) => format!("json path \"{}\" exists", path),
            Assertion::JsonPathEquals(path, value) => {
                format!("json path \"{}\" == \"{}\"", path, value)
            }
            Assertion::RedirectsTo(path) => format!("redirects to \"{}\"", path),
            // CLI assertions
            Assertion::CliRun(cmd, args) => {
                if args.is_empty() {
                    format!("run \"{}\"", cmd)
                } else {
                    format!("run \"{}\" with args {:?}", cmd, args)
                }
            }
            Assertion::CliExitCode(code) => {
                if *code == 0 {
                    "exits successfully".to_string()
                } else {
                    format!("exits with code {}", code)
                }
            }
            Assertion::CliOutputContains(text) => format!("output contains \"{}\"", text),
            Assertion::CliOutputNotContains(text) => format!("output not contains \"{}\"", text),
            Assertion::CliErrorContains(text) => format!("error output contains \"{}\"", text),
            // Code quality assertions
            Assertion::CodeQualityPassed => "code is valid".to_string(),
            Assertion::CodeQualityNoErrors => "no syntax errors".to_string(),
            Assertion::CodeQualityNoWarnings => "no lint warnings".to_string(),
            Assertion::CodeQualityErrorCount(count) => format!("error count is {}", count),
            // Unit test assertions
            Assertion::ResultEquals(value) => format!("result equals {}", value),
            Assertion::NativeAssertions => "native assertions pass".to_string(),
            Assertion::IsLowercase => "is lowercase".to_string(),
            Assertion::IsNonEmpty => "is non-empty".to_string(),
            Assertion::UsesOnlyChars(chars) => format!("uses only [{}]", chars),
            Assertion::DoesNotStartWith(s) => format!("does not start with \"{}\"", s),
            Assertion::DoesNotEndWith(s) => format!("does not end with \"{}\"", s),
            Assertion::DoesNotContain(s) => format!("does not contain \"{}\"", s),
            Assertion::LengthAtMost(n) => format!("length at most {}", n),
            Assertion::EndsWithEllipsisOrOriginal => "ends with ellipsis or original".to_string(),
            // Property-based assertions
            Assertion::PropertyDeterministic => "property: deterministic".to_string(),
            Assertion::PropertyIdempotent => "property: idempotent".to_string(),
        }
    }
}

/// Run assertions using the IAL term rewriting engine
///
/// This is the new path that uses the IAL engine for assertion execution.
/// It provides better extensibility through vocabulary-based term resolution.
pub fn run_assertions_ial(
    assertions: &[Assertion],
    vocab: &Vocabulary,
    status: u16,
    body: &str,
    headers: &HashMap<String, String>,
) -> Vec<AssertionResult> {
    // Build the IAL context with response data
    let mut ctx = IalContext::new();
    ctx.set("response.status", ial::Value::Number(status as f64));
    ctx.set("response.body", ial::Value::String(body.to_string()));

    // Add headers to context
    for (name, value) in headers {
        ctx.set(
            format!("response.headers.{}", name.to_lowercase()),
            ial::Value::String(value.clone()),
        );
    }

    // Process each assertion through the IAL engine
    assertions
        .iter()
        .map(|assertion| {
            let term_text = assertion.to_ial_term();
            let term = Term::new(&term_text);

            // Try to resolve through IAL vocabulary
            match ial::resolve(&term, vocab) {
                Ok(primitives) => {
                    // Execute all primitives and collect results
                    let mut all_passed = true;
                    let mut message = None;

                    for primitive in &primitives {
                        let result = ial::execute::execute_check(primitive, &ctx);
                        if !result.passed {
                            all_passed = false;
                            message = result.message.clone();
                            break;
                        }
                    }

                    AssertionResult {
                        assertion: assertion.clone(),
                        passed: all_passed,
                        actual: ctx.get("response.body").map(|v| match v {
                            ial::Value::String(s) => safe_truncate(s, 100),
                            _ => v.to_string(),
                        }),
                        message,
                    }
                }
                Err(e) => {
                    // Fall back to direct execution if term not found in vocabulary
                    run_assertion_legacy(assertion, status, body, headers).unwrap_or_else(|| {
                        AssertionResult {
                            assertion: assertion.clone(),
                            passed: false,
                            actual: None,
                            message: Some(format!("IAL resolution error: {}", e)),
                        }
                    })
                }
            }
        })
        .collect()
}

/// Direct assertion execution (fallback when IAL vocabulary lookup fails)
fn run_assertion_legacy(
    assertion: &Assertion,
    status: u16,
    body: &str,
    headers: &HashMap<String, String>,
) -> Option<AssertionResult> {
    Some(match assertion {
        Assertion::Status(expected) => {
            let passed = status == *expected;
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(status.to_string()),
                message: if passed {
                    None
                } else {
                    Some(format!("Expected status {}, got {}", expected, status))
                },
            }
        }
        Assertion::BodyContains(text) => {
            let passed = body.contains(text);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(truncate_body(body)),
                message: if passed {
                    None
                } else {
                    Some(format!("Body does not contain \"{}\"", text))
                },
            }
        }
        Assertion::BodyNotContains(text) => {
            let passed = !body.contains(text);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(truncate_body(body)),
                message: if passed {
                    None
                } else {
                    Some(format!("Body contains \"{}\" (should not)", text))
                },
            }
        }
        Assertion::BodyMatches(pattern) => {
            let passed = match regex::Regex::new(pattern) {
                Ok(re) => re.is_match(body),
                Err(_) => false,
            };
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(truncate_body(body)),
                message: if passed {
                    None
                } else {
                    Some(format!("Body does not match pattern \"{}\"", pattern))
                },
            }
        }
        Assertion::HeaderExists(header_name) => {
            let actual = headers.get(&header_name.to_lowercase());
            let passed = actual.is_some();
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual.cloned(),
                message: if passed {
                    None
                } else {
                    Some(format!("Header \"{}\" is missing", header_name))
                },
            }
        }
        Assertion::HeaderEquals(header_name, expected_value) => {
            let actual = headers.get(&header_name.to_lowercase());
            let passed = actual.map(|v| v == expected_value).unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual.cloned(),
                message: if passed {
                    None
                } else {
                    Some(format!(
                        "Header \"{}\" expected \"{}\", got {:?}",
                        header_name, expected_value, actual
                    ))
                },
            }
        }
        Assertion::HeaderContains(header_name, expected_value) => {
            let actual = headers.get(&header_name.to_lowercase());
            let passed = actual.map(|v| v.contains(expected_value)).unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual.cloned(),
                message: if passed {
                    None
                } else {
                    Some(format!(
                        "Header \"{}\" does not contain \"{}\"",
                        header_name, expected_value
                    ))
                },
            }
        }
        Assertion::JsonPathExists(path) => {
            let passed = json_path_exists(body, path);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(truncate_body(body)),
                message: if passed {
                    None
                } else {
                    Some(format!("JSON path \"{}\" does not exist", path))
                },
            }
        }
        Assertion::JsonPathEquals(path, expected) => {
            let actual_value = json_path_value(body, path);
            let passed = actual_value
                .as_ref()
                .map(|v| v == expected)
                .unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual_value.clone(),
                message: if passed {
                    None
                } else {
                    Some(format!(
                        "JSON path \"{}\" expected \"{}\", got {:?}",
                        path, expected, actual_value
                    ))
                },
            }
        }
        Assertion::RedirectsTo(expected_path) => {
            let is_redirect = (300..400).contains(&status);
            let location = headers.get("location");
            let passed =
                is_redirect && location.map(|l| l.contains(expected_path)).unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: location.cloned(),
                message: if passed {
                    None
                } else if !is_redirect {
                    Some(format!("Expected redirect, got status {}", status))
                } else {
                    Some(format!(
                        "Expected redirect to \"{}\", got {:?}",
                        expected_path, location
                    ))
                },
            }
        }
        Assertion::StatusClass(_)
        | Assertion::BodyIsEmpty
        | Assertion::BodyIsNotEmpty
        | Assertion::BodyIsJson
        | Assertion::ResponseTimeUnder(_)
        | Assertion::Constraint { .. } => run_assertion(assertion, status, body, headers, None),
        // CLI assertions are not applicable in HTTP context
        Assertion::CliRun(_, _)
        | Assertion::CliExitCode(_)
        | Assertion::CliOutputContains(_)
        | Assertion::CliOutputNotContains(_)
        | Assertion::CliErrorContains(_) => {
            return None;
        }
        // Code quality assertions are not applicable in HTTP context
        Assertion::CodeQualityPassed
        | Assertion::CodeQualityNoErrors
        | Assertion::CodeQualityNoWarnings
        | Assertion::CodeQualityErrorCount(_) => {
            return None;
        }
        // Unit test assertions are handled in run_function_call_test
        Assertion::NativeAssertions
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
        | Assertion::PropertyIdempotent => {
            return None;
        }
    })
}

/// Truncate body for display
fn truncate_body(body: &str) -> String {
    safe_truncate(body, 100)
}

/// A single test case (HTTP request + assertions)
#[derive(Debug, Clone, Serialize)]
pub struct TestCase {
    pub method: String,
    pub path: String,
    pub body: Option<String>,
    pub assertions: Vec<Assertion>,
    /// The first assertion is the usual status, which the scenario didn't name.
    #[serde(skip)]
    pub default_status: bool,
    /// Preconditions that should be verified before running the test
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preconditions: Vec<Assertion>,
    /// Original scenario name if this test was generated from a scenario
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario_name: Option<String>,
}

/// A feature/requirement with tests and scenarios
#[derive(Debug, Clone, Serialize)]
pub struct Feature {
    pub id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    /// Traditional test cases (technical format)
    pub tests: Vec<TestCase>,
    /// Natural language scenarios (IAL format)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scenarios: Vec<Scenario>,
}

/// Parsed intent file with optional glossary
#[derive(Debug, Serialize)]
pub struct IntentFile {
    pub features: Vec<Feature>,
    pub source_path: String,
    /// Project title from ## Title section
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// IAL glossary (if present)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glossary: Option<Glossary>,
    /// Reusable components (IAL Components)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<Component>,
    /// Bundled assertion invariants
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<Invariant>,
    /// Rules for every HTTP scenario in the features they list
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<Constraint>,
    /// Test data sections (for unit testing)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub test_data: Vec<TestDataSection>,
}

/// A section of test data linked to a feature/scenario
#[derive(Debug, Clone, Serialize)]
pub struct TestDataSection {
    /// Test data ID (e.g., "test_data.slugify_examples")
    pub id: String,
    /// Name of this test data section
    pub name: String,
    /// Feature this data is for (e.g., "feature.text_utilities")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub for_feature: Option<String>,
    /// Scenario this data is for (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub for_scenario: Option<String>,
    /// Test cases as rows (each row is a map of column -> value)
    pub rows: Vec<HashMap<String, String>>,
    /// Exact cell spelling for native arguments; legacy HTTP rows remain text.
    #[serde(skip)]
    pub literal_rows: Vec<HashMap<String, String>>,
}

/// Result of running a single assertion
#[derive(Debug, Clone, Serialize)]
pub struct AssertionResult {
    pub assertion: Assertion,
    pub passed: bool,
    pub actual: Option<String>,
    pub message: Option<String>,
}

/// Result of running a test case
#[derive(Debug, Clone, Serialize)]
pub struct TestResult {
    #[serde(skip)]
    pub native_failure: Option<Observation>,
    pub test: TestCase,
    pub passed: bool,
    pub assertion_results: Vec<AssertionResult>,
    pub response_status: u16,
    pub response_body: String,
    pub response_headers: HashMap<String, String>,
}

/// Result of running a feature
#[derive(Debug, Serialize)]
pub struct FeatureResult {
    pub feature: Feature,
    pub passed: bool,
    pub test_results: Vec<TestResult>,
    pub has_implementation: bool, // Whether any @implements annotation links to this feature
}

/// Result of running all intent checks
#[derive(Debug)]
pub struct IntentCheckResult {
    pub intent_file: String,
    pub features_passed: usize,
    pub features_failed: usize,
    pub assertions_passed: usize,
    pub assertions_failed: usize,
    pub feature_results: Vec<FeatureResult>,
}

/// An annotation found in source code linking to intent
#[derive(Debug, Clone)]
pub struct Annotation {
    pub kind: AnnotationKind,
    pub id: String,
    pub file: String,
    pub line: usize,
    pub function_name: Option<String>,
}

/// Types of annotations
#[derive(Debug, Clone, PartialEq)]
pub enum AnnotationKind {
    /// @implements: feature.X - This code implements a feature
    Implements,
    /// @supports: constraint.X - This code supports a constraint
    Supports,
    /// @utility - Utility function
    Utility,
    /// @internal - Internal implementation detail
    Internal,
    /// @infrastructure - Infrastructure code
    Infrastructure,
}

/// Coverage report showing which features have implementations
#[derive(Debug)]
pub struct CoverageReport {
    pub intent_file: String,
    pub source_files: Vec<String>,
    pub features: Vec<FeatureCoverage>,
    pub total_features: usize,
    pub covered_features: usize,
    pub coverage_percent: f64,
}

/// Coverage for a single feature
#[derive(Debug)]
pub struct FeatureCoverage {
    pub feature_id: String,
    pub feature_name: String,
    pub covered: bool,
    pub implementations: Vec<Annotation>,
}

impl IntentFile {
    pub fn has_journeys(&self) -> bool {
        self.features
            .iter()
            .flat_map(|f| &f.scenarios)
            .any(|s| s.journey.is_some())
    }

    /// Parse an intent file from a path
    pub fn parse(path: &Path) -> Result<Self, IntentError> {
        let content = fs::read_to_string(path).map_err(|e| {
            IntentError::runtime_error(format!("Failed to read intent file: {}", e))
        })?;

        Self::parse_content(&content, path.to_string_lossy().to_string())
    }

    /// Look up test data by ID.
    ///
    /// Test data IDs are typically "test_data.name" format.
    /// Returns the test data section if found.
    pub fn get_test_data(&self, id: &str) -> Option<&TestDataSection> {
        self.test_data.iter().find(|td| td.id == id)
    }

    /// Find all test data sections linked to a feature.
    ///
    /// Returns test data sections where `for_feature` matches the given feature ID.
    pub fn get_test_data_for_feature(&self, feature_id: &str) -> Vec<&TestDataSection> {
        self.test_data
            .iter()
            .filter(|td| td.for_feature.as_ref().is_some_and(|f| f == feature_id))
            .collect()
    }

    /// Find test data linked to a specific scenario.
    ///
    /// Checks both `for_scenario` field and `for_feature` with scenario name match.
    pub fn get_test_data_for_scenario(
        &self,
        feature_id: &str,
        scenario_name: &str,
    ) -> Vec<&TestDataSection> {
        self.test_data
            .iter()
            .filter(|td| {
                // Match by for_scenario if present
                if let Some(ref for_scenario) = td.for_scenario {
                    if for_scenario == scenario_name
                        || for_scenario.to_lowercase() == scenario_name.to_lowercase()
                    {
                        return true;
                    }
                }
                // Match by for_feature if the scenario name is in the test data name
                if let Some(ref for_feature) = td.for_feature {
                    if for_feature == feature_id {
                        // Additional check if the test data is for this specific scenario
                        // based on name or other hints
                        return true;
                    }
                }
                false
            })
            .collect()
    }

    /// Parse intent file content
    pub fn parse_content(content: &str, source_path: String) -> Result<Self, IntentError> {
        let mut features = Vec::new();
        let mut components = Vec::new();
        let mut invariants: Vec<Invariant> = Vec::new();
        let mut test_data_sections: Vec<TestDataSection> = Vec::new();
        let mut glossary = Glossary::new();
        let mut has_glossary = false;
        let mut title: Option<String> = None;
        let mut expecting_title = false;
        let mut current_feature: Option<Feature> = None;
        let mut current_component: Option<Component> = None;
        let mut current_invariant: Option<Invariant> = None;
        let mut current_test_data: Option<TestDataSection> = None;
        let mut constraints: Vec<Constraint> = Vec::new();
        let mut in_constraint = false;
        let mut current_test: Option<TestCase> = None;
        let mut current_scenario: Option<Scenario> = None;
        let mut in_assertions = false;
        let mut in_glossary = false;
        let mut in_component_inherent = false;
        let mut in_invariant_assertions = false;
        let mut in_test_data_table = false;
        let mut test_data_columns: Vec<String> = Vec::new();
        let mut _in_glossary_bindings = false;
        // Technical bindings parsing state
        let mut current_binding_term: Option<(String, TechnicalBinding)> = None;
        let mut in_binding_assert_list = false;

        let mut lines = content.lines().enumerate().peekable();
        while let Some((index, line)) = lines.next() {
            let trimmed = line.trim();
            in_constraint = in_constraint && !Constraint::ends_at(trimmed);
            if in_constraint {
                if let Some(constraint) = constraints.last_mut() {
                    constraint.read_line(trimmed);
                }
                continue;
            }
            if let Some(name) = trimmed.strip_prefix("Constraint:") {
                // Save previous feature
                if let Some(mut feat) = current_feature.take() {
                    if let Some(test) = current_test.take() {
                        feat.tests.push(test);
                    }
                    if let Some(scenario) = current_scenario.take() {
                        feat.scenarios.push(scenario);
                    }
                    features.push(feat);
                }
                // Save previous component
                if let Some(mut comp) = current_component.take() {
                    if let Some(scenario) = current_scenario.take() {
                        comp.scenarios.push(scenario);
                    }
                    components.push(comp);
                }
                invariants.extend(current_invariant.take());
                test_data_sections.extend(current_test_data.take());
                if let Some((term, binding)) = current_binding_term.take() {
                    glossary.set_binding(&term, binding);
                }
                in_assertions = false;
                in_glossary = false;
                in_component_inherent = false;
                in_invariant_assertions = false;
                in_test_data_table = false;
                _in_glossary_bindings = false;
                in_constraint = true;
                constraints.push(Constraint::new(name.trim()));
                continue;
            }
            if let Some(name) = trimmed.strip_prefix("Journey:") {
                let feature = current_feature
                    .as_mut()
                    .ok_or_else(|| journey::invalid(index + 1, "declare inside a Feature"))?;
                if let Some(scenario) = current_scenario.take() {
                    feature.scenarios.push(scenario);
                }
                if let Some(test) = current_test.take() {
                    feature.tests.push(test);
                }
                let name = name.trim();
                let plan = journey::Plan::parse(name, index + 1, &mut lines)?;
                feature.scenarios.push(Scenario {
                    line: index + 1,
                    name: name.into(),
                    journey: Some(plan),
                    description: None,
                    given_clause: None,
                    when_clause: String::new(),
                    outcomes: vec![],
                    resolved_test: None,
                    component_refs: vec![],
                });
                in_assertions = false;
                continue;
            }

            // A binding name like `capture succeeds:` is a declaration, not
            // a leftover journey step. Use the binding parser's exact grammar.
            let binding_declaration =
                _in_glossary_bindings && !line.starts_with([' ', '\t']) && trimmed.ends_with(':');
            if !binding_declaration
                && current_scenario.is_none()
                && current_feature
                    .as_ref()
                    .and_then(|f| f.scenarios.last())
                    .is_some_and(|s| s.journey.is_some())
                && journey::is_directive(trimmed)
            {
                return Err(journey::invalid(
                    index + 1,
                    "step outside a journey; move it before the section or start a new Journey:",
                ));
            }

            // Skip empty lines
            if trimmed.is_empty() {
                continue;
            }

            // Skip pure comments (but not markdown headers)
            if trimmed.starts_with('#') && !trimmed.starts_with("##") {
                continue;
            }

            // Section separator (---)
            if trimmed == "---" {
                // Save current scenario to feature if any
                if let Some(mut feat) = current_feature.take() {
                    if let Some(test) = current_test.take() {
                        feat.tests.push(test);
                    }
                    if let Some(scenario) = current_scenario.take() {
                        feat.scenarios.push(scenario);
                    }
                    // Put feature back - will be saved when new Feature: or end of file
                    current_feature = Some(feat);
                }
                // Save current component if any
                if let Some(mut comp) = current_component.take() {
                    if let Some(scenario) = current_scenario.take() {
                        comp.scenarios.push(scenario);
                    }
                    components.push(comp);
                }
                // Save any pending binding term
                if let Some((term, binding)) = current_binding_term.take() {
                    glossary.set_binding(&term, binding);
                }
                // Reset scenario state since we just saved it
                current_scenario = None;
                current_test = None;
                in_glossary = false;
                in_component_inherent = false;
                _in_glossary_bindings = false;
                in_binding_assert_list = false;
                continue;
            }

            // Capture title from next line after ## Title header
            if expecting_title && title.is_none() {
                title = Some(trimmed.to_string());
                expecting_title = false;
                continue;
            }

            // Title section header: ## Title
            if trimmed.starts_with("## Title") {
                // The title can be on the same line after "## Title" or "## Title:"
                // Format: ## Title: My Project Title or ## Title My Project Title
                let title_text = trimmed
                    .trim_start_matches("## Title")
                    .trim_start_matches(':')
                    .trim();
                if !title_text.is_empty() {
                    title = Some(title_text.to_string());
                } else {
                    // Title is on the next line
                    expecting_title = true;
                }
                continue;
            }

            // Glossary section header: ## Glossary
            if trimmed.starts_with("## Glossary") {
                has_glossary = true;
                if trimmed.contains("[Technical Bindings]") {
                    _in_glossary_bindings = true;
                } else {
                    in_glossary = true;
                    _in_glossary_bindings = false;
                }
                continue;
            }

            // Parse glossary table rows: | term | meaning | or | term | type | meaning |
            if in_glossary && trimmed.starts_with('|') && !trimmed.contains("---") {
                let parts: Vec<&str> = trimmed.split('|').collect();
                // Filter out empty parts from leading/trailing pipes
                let non_empty: Vec<&str> = parts
                    .iter()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();

                if non_empty.len() >= 3 {
                    // 3-column format: | Term | Type | Means |
                    let term = non_empty[0];
                    let term_type = non_empty[1];
                    let meaning = non_empty[2];

                    // Skip header row
                    if term != "Term" && term != "---" && !term.is_empty() {
                        let type_opt = if term_type.is_empty() || term_type == "Type" {
                            None
                        } else {
                            Some(term_type.to_string())
                        };
                        glossary.add_term_with_type(
                            term.to_string(),
                            meaning.to_string(),
                            type_opt,
                        );
                    }
                } else if non_empty.len() >= 2 {
                    // 2-column format (no Type): | Term | Means |
                    let term = non_empty[0];
                    let meaning = non_empty[1];

                    // Skip header row
                    if term != "Term" && term != "---" && !term.is_empty() {
                        glossary.add_term(term.to_string(), meaning.to_string());
                    }
                }
                continue;
            }

            // Parse technical bindings section: YAML-like syntax
            // Format:
            //   term name:
            //     setup: SQL or code
            //     action: METHOD /path
            //     body: { "json": "data" }
            //     precondition: condition
            //     assert:
            //       - assertion 1
            //       - assertion 2
            //     path: /some/path
            if _in_glossary_bindings {
                if binding_declaration {
                    // Save previous binding term
                    if let Some((term, binding)) = current_binding_term.take() {
                        glossary.set_binding(&term, binding);
                    }

                    let term = trimmed.trim_end_matches(':').to_string();
                    current_binding_term = Some((term, TechnicalBinding::default()));
                    in_binding_assert_list = false;
                    continue;
                }

                // Binding property (indented)
                if let Some((ref _term, ref mut binding)) = current_binding_term {
                    // Check for assert list items
                    if in_binding_assert_list && trimmed.starts_with('-') {
                        let assertion = trimmed.trim_start_matches('-').trim().to_string();
                        binding.assert.push(assertion);
                        continue;
                    }

                    // Property declarations
                    if trimmed.starts_with("setup:") {
                        let value = trimmed.trim_start_matches("setup:").trim();
                        // Handle multi-line with | indicator
                        if value == "|" || value.is_empty() {
                            // Multi-line will be collected on subsequent lines
                            binding.setup = Some(String::new());
                        } else {
                            binding.setup = Some(value.to_string());
                        }
                        in_binding_assert_list = false;
                        continue;
                    }

                    if trimmed.starts_with("action:") {
                        let value = trimmed.trim_start_matches("action:").trim();
                        binding.action = Some(value.to_string());
                        in_binding_assert_list = false;
                        continue;
                    }

                    if trimmed.starts_with("body:") {
                        let value = trimmed.trim_start_matches("body:").trim();
                        binding.body = Some(value.to_string());
                        in_binding_assert_list = false;
                        continue;
                    }

                    if trimmed.starts_with("precondition:") {
                        let value = trimmed.trim_start_matches("precondition:").trim();
                        binding.precondition = Some(value.to_string());
                        in_binding_assert_list = false;
                        continue;
                    }

                    if trimmed.starts_with("path:") {
                        let value = trimmed.trim_start_matches("path:").trim();
                        binding.path = Some(value.to_string());
                        in_binding_assert_list = false;
                        continue;
                    }

                    if trimmed.starts_with("assert:") {
                        // Start of assert list - items follow with -
                        in_binding_assert_list = true;
                        continue;
                    }

                    // Multi-line content (continuation of setup with |)
                    if binding
                        .setup
                        .as_ref()
                        .map(|s| s.is_empty())
                        .unwrap_or(false)
                    {
                        binding.setup = Some(trimmed.to_string());
                        continue;
                    }
                }
                continue;
            }

            // Feature declaration
            if trimmed.starts_with("Feature:") {
                // Save previous component
                if let Some(mut comp) = current_component.take() {
                    if let Some(scenario) = current_scenario.take() {
                        comp.scenarios.push(scenario);
                    }
                    components.push(comp);
                }
                // Save previous feature
                if let Some(mut feat) = current_feature.take() {
                    if let Some(test) = current_test.take() {
                        feat.tests.push(test);
                    }
                    if let Some(scenario) = current_scenario.take() {
                        feat.scenarios.push(scenario);
                    }
                    features.push(feat);
                }
                // Save previous invariant — a stale one would otherwise
                // swallow this feature's `id:` and `→` outcome lines,
                // corrupting both and leaving scenarios vacuously green
                if let Some(inv) = current_invariant.take() {
                    invariants.push(inv);
                }

                let name = trimmed.trim_start_matches("Feature:").trim().to_string();
                current_feature = Some(Feature {
                    id: None,
                    name,
                    description: None,
                    tests: Vec::new(),
                    scenarios: Vec::new(),
                });
                current_test = None;
                current_scenario = None;
                current_component = None;
                in_assertions = false;
                in_glossary = false;
                in_component_inherent = false;
                in_invariant_assertions = false;
                _in_glossary_bindings = false;
                continue;
            }

            // Component declaration
            if trimmed.starts_with("Component:") {
                // Save previous component
                if let Some(mut comp) = current_component.take() {
                    if let Some(scenario) = current_scenario.take() {
                        comp.scenarios.push(scenario);
                    }
                    components.push(comp);
                }
                // Save previous feature
                if let Some(mut feat) = current_feature.take() {
                    if let Some(test) = current_test.take() {
                        feat.tests.push(test);
                    }
                    if let Some(scenario) = current_scenario.take() {
                        feat.scenarios.push(scenario);
                    }
                    features.push(feat);
                }

                // Save (not drop) a pending invariant
                if let Some(inv) = current_invariant.take() {
                    invariants.push(inv);
                }

                let name = trimmed.trim_start_matches("Component:").trim().to_string();
                current_component = Some(Component {
                    id: String::new(),
                    name,
                    description: None,
                    parameters: Vec::new(),
                    inherent_behavior: Vec::new(),
                    scenarios: Vec::new(),
                });
                current_test = None;
                current_scenario = None;
                current_feature = None;
                current_test_data = None;
                in_assertions = false;
                in_glossary = false;
                in_component_inherent = false;
                in_invariant_assertions = false;
                in_test_data_table = false;
                _in_glossary_bindings = false;
                continue;
            }

            // Invariant declaration
            if trimmed.starts_with("Invariant:") {
                // Save previous feature
                if let Some(mut feat) = current_feature.take() {
                    if let Some(test) = current_test.take() {
                        feat.tests.push(test);
                    }
                    if let Some(scenario) = current_scenario.take() {
                        feat.scenarios.push(scenario);
                    }
                    features.push(feat);
                }
                // Save previous component
                if let Some(mut comp) = current_component.take() {
                    if let Some(scenario) = current_scenario.take() {
                        comp.scenarios.push(scenario);
                    }
                    components.push(comp);
                }
                // Save previous invariant
                if let Some(inv) = current_invariant.take() {
                    invariants.push(inv);
                }
                // Save previous test data
                if let Some(td) = current_test_data.take() {
                    test_data_sections.push(td);
                }

                let name = trimmed.trim_start_matches("Invariant:").trim().to_string();
                current_invariant = Some(Invariant {
                    id: String::new(),
                    name,
                    description: None,
                    parameters: Vec::new(),
                    assertions: Vec::new(),
                });
                current_feature = None;
                current_component = None;
                current_scenario = None;
                current_test = None;
                current_test_data = None;
                in_invariant_assertions = false;
                in_test_data_table = false;
                continue;
            }

            // Inside an invariant
            if let Some(ref mut invariant) = current_invariant {
                // Invariant ID
                if trimmed.starts_with("id:") {
                    let id = trimmed.trim_start_matches("id:").trim();
                    invariant.id = id.to_string();
                    continue;
                }

                // Description
                if trimmed.starts_with("description:") {
                    let desc = trimmed.trim_start_matches("description:").trim();
                    let desc = desc.trim_matches('"').to_string();
                    invariant.description = Some(desc);
                    continue;
                }

                // Parameters
                if trimmed.starts_with("parameters:") {
                    let params_str = trimmed.trim_start_matches("parameters:").trim();
                    // Parse [param1, param2] or "- name: type" format
                    let params_str = params_str.trim_matches(|c| c == '[' || c == ']');
                    invariant.parameters = params_str
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    continue;
                }

                // Assertions section
                if trimmed.starts_with("Assertions:") {
                    in_invariant_assertions = true;
                    continue;
                }

                // Assertion lines (→ assertion or - assertion)
                if in_invariant_assertions && (trimmed.starts_with('→') || trimmed.starts_with('-'))
                {
                    let assertion = trimmed
                        .trim_start_matches('→')
                        .trim_start_matches('-')
                        .trim()
                        .to_string();
                    invariant.assertions.push(assertion);
                    continue;
                }
            }

            // Test Cases / Test Data declaration
            if trimmed.starts_with("Test Cases:") || trimmed.starts_with("Test Data:") {
                // Save previous test data
                if let Some(td) = current_test_data.take() {
                    test_data_sections.push(td);
                }
                // Save previous invariant
                if let Some(inv) = current_invariant.take() {
                    invariants.push(inv);
                }

                let name = trimmed
                    .trim_start_matches("Test Cases:")
                    .trim_start_matches("Test Data:")
                    .trim()
                    .to_string();
                current_test_data = Some(TestDataSection {
                    id: String::new(),
                    name,
                    for_feature: None,
                    for_scenario: None,
                    rows: Vec::new(),
                    literal_rows: Vec::new(),
                });
                current_invariant = None;
                in_invariant_assertions = false;
                in_test_data_table = false;
                test_data_columns.clear();
                continue;
            }

            // Inside a test data section
            if let Some(ref mut test_data) = current_test_data {
                // Test data ID
                if trimmed.starts_with("id:") {
                    let id = trimmed.trim_start_matches("id:").trim();
                    test_data.id = id.to_string();
                    continue;
                }

                // For feature
                if trimmed.starts_with("for:") {
                    let for_feature = trimmed.trim_start_matches("for:").trim();
                    test_data.for_feature = Some(for_feature.to_string());
                    continue;
                }

                // For scenario
                if trimmed.starts_with("scenario:") {
                    let for_scenario = trimmed.trim_start_matches("scenario:").trim();
                    test_data.for_scenario = Some(for_scenario.to_string());
                    continue;
                }

                // Parse table header or rows
                if trimmed.starts_with('|') && !trimmed.contains("---") {
                    let parts: Vec<&str> = trimmed.split('|').collect();
                    let cells: Vec<String> = parts
                        .iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();

                    if test_data_columns.is_empty() {
                        // This is the header row
                        test_data_columns = cells;
                        in_test_data_table = true;
                    } else if in_test_data_table && !cells.is_empty() {
                        // This is a data row
                        let mut row: HashMap<String, String> = HashMap::new();
                        let mut literal_row = HashMap::new();
                        for (i, cell) in cells.iter().enumerate() {
                            if i < test_data_columns.len() {
                                let col = &test_data_columns[i];
                                literal_row.insert(col.clone(), cell.clone());
                                // Remove surrounding quotes from cell value
                                let value = cell.trim_matches('"').to_string();
                                row.insert(col.clone(), value);
                            }
                        }
                        if !row.is_empty() {
                            test_data.rows.push(row);
                            test_data.literal_rows.push(literal_row);
                        }
                    }
                    continue;
                }
            }

            // Inside a component
            if let Some(ref mut component) = current_component {
                // Component ID
                if trimmed.starts_with("id:") {
                    let id = trimmed.trim_start_matches("id:").trim();
                    component.id = id.to_string();
                    continue;
                }

                // Description - only for component if not inside a scenario
                if trimmed.starts_with("description:") && current_scenario.is_none() {
                    let desc = trimmed.trim_start_matches("description:").trim();
                    let desc = desc.trim_matches('"').to_string();
                    component.description = Some(desc);
                    continue;
                }

                // Parameters
                if trimmed.starts_with("parameters:") {
                    let params_str = trimmed.trim_start_matches("parameters:").trim();
                    // Parse [param1, param2] or [param1] format
                    let params_str = params_str.trim_matches(|c| c == '[' || c == ']');
                    component.parameters = params_str
                        .split(',')
                        .map(|s| s.trim().trim_matches('"').to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    continue;
                }

                // Inherent Behavior section
                if trimmed.starts_with("Inherent Behavior:")
                    || trimmed.starts_with("inherent_behavior:")
                {
                    in_component_inherent = true;
                    continue;
                }

                // Scenario declaration inside component
                if trimmed.starts_with("Scenario:") {
                    in_component_inherent = false;
                    // Save previous scenario
                    if let Some(scenario) = current_scenario.take() {
                        component.scenarios.push(scenario);
                    }

                    let name = trimmed.trim_start_matches("Scenario:").trim().to_string();
                    current_scenario = Some(Scenario {
                        journey: None,
                        line: index + 1,
                        name,
                        description: None,
                        given_clause: None,
                        when_clause: String::new(),
                        outcomes: Vec::new(),
                        resolved_test: None,
                        component_refs: Vec::new(),
                    });
                    continue;
                }

                // Inside component scenario
                if let Some(ref mut scenario) = current_scenario {
                    // Description
                    if trimmed.starts_with("description:") {
                        let desc = trimmed.trim_start_matches("description:").trim();
                        let desc = desc.trim_matches('"');
                        scenario.description = Some(desc.to_string());
                        continue;
                    }

                    // Given clause
                    if trimmed.starts_with("Given ") || trimmed.starts_with("given ") {
                        scenario.given_clause = Some(trimmed[6..].to_string());
                        continue;
                    }

                    // When clause
                    if trimmed.starts_with("When ") || trimmed.starts_with("when ") {
                        scenario.when_clause = trimmed[5..].to_string();
                        continue;
                    }

                    // Outcome clause
                    if trimmed.starts_with("→") || trimmed.starts_with("->") {
                        let outcome = trimmed
                            .trim_start_matches("→")
                            .trim_start_matches("->")
                            .trim()
                            .to_string();
                        scenario.outcomes.push(outcome);
                        continue;
                    }
                }

                // Inherent behavior outcomes
                if in_component_inherent && (trimmed.starts_with("→") || trimmed.starts_with("->"))
                {
                    let outcome = trimmed
                        .trim_start_matches("→")
                        .trim_start_matches("->")
                        .trim()
                        .to_string();
                    component.inherent_behavior.push(outcome);
                    continue;
                }

                continue;
            }

            // Inside a feature
            if let Some(ref mut feature) = current_feature {
                // Feature ID
                if trimmed.starts_with("id:") {
                    let id = trimmed.trim_start_matches("id:").trim();
                    feature.id = Some(id.to_string());
                    continue;
                }

                // Description - only for feature if not inside a scenario
                if trimmed.starts_with("description:") && current_scenario.is_none() {
                    let desc = trimmed.trim_start_matches("description:").trim();
                    // Remove surrounding quotes if present
                    let desc = desc.trim_matches('"').to_string();
                    feature.description = Some(desc);
                    continue;
                }

                // Scenario declaration (IAL format)
                if trimmed.starts_with("Scenario:") {
                    // Save previous scenario
                    if let Some(scenario) = current_scenario.take() {
                        feature.scenarios.push(scenario);
                    }
                    // Save previous test if any
                    if let Some(test) = current_test.take() {
                        feature.tests.push(test);
                    }

                    let name = trimmed.trim_start_matches("Scenario:").trim().to_string();
                    current_scenario = Some(Scenario {
                        journey: None,
                        line: index + 1,
                        name,
                        description: None,
                        given_clause: None,
                        when_clause: String::new(),
                        outcomes: Vec::new(),
                        resolved_test: None,
                        component_refs: Vec::new(),
                    });
                    in_assertions = false;
                    continue;
                }

                // Inside a scenario
                if let Some(ref mut scenario) = current_scenario {
                    // Description
                    if trimmed.starts_with("description:") {
                        let desc = trimmed.trim_start_matches("description:").trim();
                        let desc = desc.trim_matches('"');
                        scenario.description = Some(desc.to_string());
                        continue;
                    }

                    // Given clause
                    if trimmed.starts_with("Given ") || trimmed.starts_with("given ") {
                        scenario.given_clause = Some(trimmed[6..].to_string());
                        continue;
                    }

                    // When clause
                    if trimmed.starts_with("When ") || trimmed.starts_with("when ") {
                        scenario.when_clause = trimmed[5..].to_string();
                        continue;
                    }

                    // Outcome clause (→ or ->)
                    if trimmed.starts_with("→") || trimmed.starts_with("->") {
                        let outcome = trimmed
                            .trim_start_matches("→")
                            .trim_start_matches("->")
                            .trim()
                            .to_string();
                        scenario.outcomes.push(outcome);
                        continue;
                    }
                }

                // Test section start
                if trimmed == "test:" {
                    // Save any current scenario first
                    if let Some(scenario) = current_scenario.take() {
                        feature.scenarios.push(scenario);
                    }
                    in_assertions = false;
                    continue;
                }

                // Request line (starts a new test case)
                if trimmed.starts_with("- request:") || trimmed.starts_with("request:") {
                    // Save previous test
                    if let Some(test) = current_test.take() {
                        feature.tests.push(test);
                    }

                    let request_str = if trimmed.starts_with("- request:") {
                        trimmed.trim_start_matches("- request:").trim()
                    } else {
                        trimmed.trim_start_matches("request:").trim()
                    };

                    // Parse "METHOD /path"
                    let parts: Vec<&str> = request_str.splitn(2, ' ').collect();
                    let method = parts.first().unwrap_or(&"GET").to_string();
                    let path = parts.get(1).unwrap_or(&"/").to_string();

                    current_test = Some(TestCase {
                        method,
                        path,
                        body: None,
                        default_status: false,
                        assertions: Vec::new(),
                        preconditions: Vec::new(),
                        scenario_name: None,
                    });
                    in_assertions = false;
                    continue;
                }

                // Assert section
                if trimmed == "assert:" {
                    in_assertions = true;
                    continue;
                }

                // Assertion lines
                if in_assertions {
                    if let Some(ref mut test) = current_test {
                        if let Some(assertion) = Self::parse_assertion(trimmed) {
                            test.assertions.push(assertion);
                        }
                    }
                    continue;
                }

                // Body for POST requests
                if trimmed.starts_with("body:") {
                    if let Some(ref mut test) = current_test {
                        let body = trimmed.trim_start_matches("body:").trim();
                        let body = body.trim_matches('"').to_string();
                        test.body = Some(body);
                    }
                    continue;
                }
            }
        }

        // Save final feature, test, scenario, or component
        if let Some(mut feat) = current_feature.take() {
            if let Some(test) = current_test.take() {
                feat.tests.push(test);
            }
            if let Some(scenario) = current_scenario.take() {
                feat.scenarios.push(scenario);
            }
            features.push(feat);
        } else if let Some(mut comp) = current_component.take() {
            if let Some(scenario) = current_scenario.take() {
                comp.scenarios.push(scenario);
            }
            components.push(comp);
        }

        // Save any remaining binding term
        if let Some((term, binding)) = current_binding_term.take() {
            glossary.set_binding(&term, binding);
        }

        // Save any remaining invariant
        if let Some(inv) = current_invariant.take() {
            invariants.push(inv);
        }

        // Save any remaining test data section
        if let Some(td) = current_test_data.take() {
            test_data_sections.push(td);
        }

        let mut intent = IntentFile {
            features,
            source_path,
            title,
            glossary: if has_glossary { Some(glossary) } else { None },
            components,
            invariants,
            constraints,
            test_data: test_data_sections,
        };
        intent.check_constraints();
        Ok(intent)
    }

    /// Parse a single assertion line
    fn parse_assertion(line: &str) -> Option<Assertion> {
        let line = line.trim().trim_start_matches('-').trim();

        // status: 200
        if line.starts_with("status:") {
            let code_str = line.trim_start_matches("status:").trim();
            if let Ok(code) = code_str.parse::<u16>() {
                return Some(Assertion::Status(code));
            }
        }

        // json path "field" exists
        if line.starts_with("json path") && line.contains("exists") {
            let rest = line.trim_start_matches("json path").trim();
            if let Some(idx) = rest.find("exists") {
                let path = rest[..idx].trim().trim_matches('"').to_string();
                return Some(Assertion::JsonPathExists(path));
            }
        }

        // json path "field" == "value" or json path "field" = "value"
        if line.starts_with("json path") && (line.contains("==") || line.contains(" = ")) {
            let rest = line.trim_start_matches("json path").trim();
            let delimiter = if rest.contains("==") { "==" } else { " = " };
            if let Some(idx) = rest.find(delimiter) {
                let path = rest[..idx].trim().trim_matches('"').to_string();
                let value = rest[idx + delimiter.len()..]
                    .trim()
                    .trim_matches('"')
                    .to_string();
                return Some(Assertion::JsonPathEquals(path, value));
            }
        }

        // redirects to "/path"
        if line.starts_with("redirects to") {
            let path = line.trim_start_matches("redirects to").trim();
            let path = path.trim_matches('"').to_string();
            return Some(Assertion::RedirectsTo(path));
        }

        // body contains "text"
        if line.starts_with("body contains") {
            let text = line.trim_start_matches("body contains").trim();
            let text = text.trim_matches('"').to_string();
            return Some(Assertion::BodyContains(text));
        }

        // body not contains "text"
        if line.starts_with("body not contains") {
            let text = line.trim_start_matches("body not contains").trim();
            let text = text.trim_matches('"').to_string();
            return Some(Assertion::BodyNotContains(text));
        }

        // body matches r"pattern" or body matches "pattern"
        if line.starts_with("body matches") {
            let pattern = line.trim_start_matches("body matches").trim();
            // Handle raw string r"..." or regular "..."
            let pattern = if pattern.starts_with("r\"") {
                pattern.trim_start_matches("r\"").trim_end_matches('"')
            } else {
                pattern.trim_matches('"')
            };
            return Some(Assertion::BodyMatches(pattern.to_string()));
        }

        // header "Name" exists / equals "value" / contains "value"
        if let Some(assertion) = parse_header_assertion_text(line) {
            return Some(assertion);
        }
        if line.starts_with("header") {
            // header "Content-Type" contains "text/html"
            let rest = line.trim_start_matches("header").trim();
            if let Some(idx) = rest.find("contains") {
                let header_name = rest[..idx].trim().trim_matches('"').to_string();
                let value = rest[idx..]
                    .trim_start_matches("contains")
                    .trim()
                    .trim_matches('"')
                    .to_string();
                return Some(Assertion::HeaderContains(header_name, value));
            }
        }

        terms::parse(line)
    }
}

/// Run intent checks against an NTNT file. A server error is an error even
/// when every HTTP assertion passed before the application failed.
pub fn run_intent_check(
    ntnt_path: &Path,
    intent_path: &Path,
    port: u16,
    _verbose: bool,
) -> Result<IntentCheckResult, IntentError> {
    let (report, teardown) = run_intent_check_with_teardown(ntnt_path, intent_path, port)?;
    teardown?;
    Ok(report)
}

/// As [`run_intent_check`], but retain completed responses if the app fails
/// after listening. Callers must also check the separate teardown result.
/// Parse and startup failures return an outer `Err` without a report.
pub fn run_intent_check_with_teardown(
    ntnt_path: &Path,
    intent_path: &Path,
    port: u16,
) -> Result<(IntentCheckResult, Result<(), IntentError>), IntentError> {
    // Parse intent file
    let intent = IntentFile::parse(intent_path)?;

    if intent.has_journeys() {
        return Err(IntentError::runtime_error(
            "Use ntnt intent check for isolated journeys",
        ));
    }
    if let Some((name, problem)) = intent
        .constraints
        .iter()
        .find_map(|c| Some((&c.name, c.problem.as_ref()?)))
    {
        return Err(IntentError::runtime_error(format!(
            "Constraint {name:?}: {problem}"
        )));
    }
    // Read NTNT source
    let source = crate::source::SourceFile::read(ntnt_path)
        .map_err(|e| IntentError::runtime_error(format!("Failed to read NTNT file: {}", e)))?;

    // Count total tests
    let total_tests: usize = intent.features.iter().map(|f| f.tests.len()).sum();

    if total_tests == 0 {
        return Err(IntentError::runtime_error(
            "No tests found in intent file".to_string(),
        ));
    }

    let parsed = source.parse()?;
    let tests = intent
        .features
        .iter()
        .enumerate()
        .flat_map(|(fi, feature)| {
            let checks = intent.constraint_checks(feature);
            feature.tests.iter().map(move |test| {
                let mut test = test.clone();
                if constraint::is_http(&test) {
                    test.assertions.extend(checks.iter().cloned());
                }
                (fi, test)
            })
        })
        .collect::<Vec<_>>();
    let run = |port| {
        tests
            .iter()
            .map(|(fi, test)| (*fi, run_single_test(test, port)))
            .collect::<Vec<_>>()
    };
    let (test_results, teardown) = if tests.iter().any(|(_, test)| constraint::is_http(test)) {
        Interpreter::run_http_test(&parsed, port, |addr| run(addr.port()))?
    } else {
        (run(port), Ok(()))
    };

    // Parse annotations from source to check for implementations
    let annotations = parse_annotations(source.text(), &ntnt_path.to_string_lossy());

    // Build feature results
    let mut feature_results: Vec<FeatureResult> = intent
        .features
        .iter()
        .map(|f| {
            let feature_id =
                f.id.clone()
                    .unwrap_or_else(|| f.name.to_lowercase().replace(' ', "_"));

            // Check if any annotation implements this feature
            let has_impl = annotations.iter().any(|a| {
                a.kind == AnnotationKind::Implements
                    && (a.id == feature_id || a.id == format!("feature.{}", feature_id))
            });

            FeatureResult {
                feature: f.clone(),
                passed: true,
                test_results: Vec::new(),
                has_implementation: has_impl,
            }
        })
        .collect();

    for (fi, result) in test_results.iter() {
        if !result.passed {
            feature_results[*fi].passed = false;
        }
        feature_results[*fi].test_results.push(result.clone());
    }

    // Calculate totals
    let mut features_passed = 0;
    let mut features_failed = 0;
    let mut assertions_passed = 0;
    let mut assertions_failed = 0;

    for fr in &feature_results {
        if fr.passed {
            features_passed += 1;
        } else {
            features_failed += 1;
        }
        for tr in &fr.test_results {
            for ar in &tr.assertion_results {
                if ar.passed {
                    assertions_passed += 1;
                } else {
                    assertions_failed += 1;
                }
            }
        }
    }

    Ok((
        IntentCheckResult {
            intent_file: intent.source_path,
            features_passed,
            features_failed,
            assertions_passed,
            assertions_failed,
            feature_results,
        },
        teardown,
    ))
}

/// Run a code quality test (lint/validate) without HTTP
fn run_code_quality_test(test: &TestCase) -> TestResult {
    use crate::ial::execute::{execute, Context as ExecuteContext};
    use crate::ial::primitives::Primitive;

    // Create IAL context and run code quality check
    let mut ctx = ExecuteContext::new();

    // Run the CodeQuality primitive to populate context
    let primitive = Primitive::CodeQuality {
        file: if test.path == "." {
            None
        } else {
            Some(test.path.clone())
        },
        lint: true,
        validate: true,
    };

    // Execute the code quality check (port is ignored for CodeQuality)
    let _exec_result = execute(&primitive, &mut ctx, 0);

    // Now run assertions against the populated context
    // We need to convert our Assertion enum to IAL checks and evaluate them
    let mut assertion_results = Vec::new();
    let mut all_passed = true;

    for assertion in &test.assertions {
        let (passed, actual, message) = evaluate_code_quality_assertion(assertion, &ctx);

        if !passed {
            all_passed = false;
        }

        assertion_results.push(AssertionResult {
            assertion: assertion.clone(),
            passed,
            actual,
            message,
        });
    }

    // Extract quality info from context for the response body
    let passed_value = ctx.get("code.quality.passed");
    let error_count = ctx.get("code.quality.error_count");
    let warning_count = ctx.get("code.quality.warning_count");
    let files_checked = ctx.get("code.quality.files_checked");

    let response_body = format!(
        "{{\"passed\": {}, \"error_count\": {}, \"warning_count\": {}, \"files_checked\": {}}}",
        passed_value.map_or("null".to_string(), |v| format!("{:?}", v)),
        error_count.map_or("null".to_string(), |v| format!("{:?}", v)),
        warning_count.map_or("null".to_string(), |v| format!("{:?}", v)),
        files_checked.map_or("null".to_string(), |v| format!("{:?}", v)),
    );

    TestResult {
        native_failure: None,
        test: test.clone(),
        passed: all_passed,
        assertion_results,
        response_status: if all_passed { 200 } else { 500 },
        response_body,
        response_headers: HashMap::new(),
    }
}

/// Evaluate a code quality assertion against the IAL context
fn evaluate_code_quality_assertion(
    assertion: &Assertion,
    ctx: &ial::execute::Context,
) -> (bool, Option<String>, Option<String>) {
    use crate::ial::primitives::Value;

    match assertion {
        // Code quality assertions (primary)
        Assertion::CodeQualityPassed => {
            let passed = ctx
                .get("code.quality.passed")
                .is_some_and(|v| matches!(v, Value::Bool(true)));

            let actual = ctx.get("code.quality.passed").map(|v| format!("{:?}", v));

            (
                passed,
                actual,
                if passed {
                    None
                } else {
                    Some("Code quality checks did not pass".to_string())
                },
            )
        }

        Assertion::CodeQualityNoErrors => {
            let passed = ctx.get("code.quality.error_count").is_some_and(|v| {
                if let Value::Number(n) = v {
                    *n == 0.0
                } else {
                    false
                }
            });

            let actual = ctx
                .get("code.quality.error_count")
                .map(|v| format!("{:?}", v));

            (
                passed,
                actual,
                if passed {
                    None
                } else {
                    let error_count = ctx
                        .get("code.quality.error_count")
                        .and_then(|v| {
                            if let Value::Number(n) = v {
                                Some(*n as u32)
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    Some(format!("Found {} syntax errors", error_count))
                },
            )
        }

        Assertion::CodeQualityNoWarnings => {
            let passed = ctx.get("code.quality.warning_count").is_none_or(|v| {
                if let Value::Number(n) = v {
                    *n == 0.0
                } else {
                    false
                }
            });

            let actual = ctx
                .get("code.quality.warning_count")
                .map(|v| format!("{:?}", v));

            (
                passed,
                actual,
                if passed {
                    None
                } else {
                    let warning_count = ctx
                        .get("code.quality.warning_count")
                        .and_then(|v| {
                            if let Value::Number(n) = v {
                                Some(*n as u32)
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    Some(format!("Found {} lint warnings", warning_count))
                },
            )
        }

        Assertion::CodeQualityErrorCount(expected) => {
            let actual_count = ctx.get("code.quality.error_count").and_then(|v| {
                if let Value::Number(n) = v {
                    Some(*n as u32)
                } else {
                    None
                }
            });

            let passed = actual_count == Some(*expected);

            (
                passed,
                actual_count.map(|n| n.to_string()),
                if passed {
                    None
                } else {
                    Some(format!(
                        "Expected {} errors, found {}",
                        expected,
                        actual_count.unwrap_or(0)
                    ))
                },
            )
        }

        // Handle CLI assertions that map to code quality checks (backward compatibility)
        Assertion::CliExitCode(expected) => {
            // Map exit code to code.quality.passed
            let passed = if *expected == 0 {
                // Exit code 0 means lint passed
                ctx.get("code.quality.passed")
                    .is_some_and(|v| matches!(v, Value::Bool(true)))
            } else {
                // Non-zero exit code means lint failed
                ctx.get("code.quality.passed")
                    .is_some_and(|v| matches!(v, Value::Bool(false)))
            };

            let actual = ctx.get("code.quality.passed").map(|v| format!("{:?}", v));

            (
                passed,
                actual,
                if passed {
                    None
                } else {
                    Some(format!(
                        "Expected exit code {}, code quality {}",
                        expected,
                        if *expected == 0 { "failed" } else { "passed" }
                    ))
                },
            )
        }

        Assertion::CliOutputContains(text) => {
            // Check if error messages contain the text
            let errors = ctx.get("code.quality.errors");
            let passed = errors.is_some_and(|v| {
                if let Value::Array(arr) = v {
                    arr.iter().any(|e| {
                        if let Value::String(s) = e {
                            s.contains(text)
                        } else {
                            false
                        }
                    })
                } else {
                    false
                }
            });

            (
                passed,
                errors.map(|v| format!("{:?}", v)),
                if passed {
                    None
                } else {
                    Some(format!("Output did not contain '{}'", text))
                },
            )
        }

        Assertion::CliOutputNotContains(text) => {
            // Check that error messages don't contain the text
            let errors = ctx.get("code.quality.errors");
            let passed = errors.is_none_or(|v| {
                if let Value::Array(arr) = v {
                    !arr.iter().any(|e| {
                        if let Value::String(s) = e {
                            s.contains(text)
                        } else {
                            false
                        }
                    })
                } else {
                    true
                }
            });

            (
                passed,
                errors.map(|v| format!("{:?}", v)),
                if passed {
                    None
                } else {
                    Some(format!("Output contained '{}'", text))
                },
            )
        }

        // For other assertions, mark as not applicable to code quality
        _ => (
            true,
            None,
            Some("Assertion not applicable to code quality tests".to_string()),
        ),
    }
}

/// Expand character range patterns like "a-z0-9-" to full character sets.
/// "a-z" becomes "abcdefghijklmnopqrstuvwxyz"
/// "0-9" becomes "0123456789"
/// Literal "-" at start/end is preserved.
fn expand_char_ranges(pattern: &str) -> String {
    let mut result = String::new();
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        // Check for range pattern (char-char)
        if i + 2 < chars.len() && chars[i + 1] == '-' {
            let start = chars[i];
            let end = chars[i + 2];

            // Expand alphabetic ranges
            if start.is_ascii_lowercase() && end.is_ascii_lowercase() && start <= end {
                for c in start..=end {
                    result.push(c);
                }
                i += 3;
                continue;
            }
            if start.is_ascii_uppercase() && end.is_ascii_uppercase() && start <= end {
                for c in start..=end {
                    result.push(c);
                }
                i += 3;
                continue;
            }
            // Expand numeric ranges
            if start.is_ascii_digit() && end.is_ascii_digit() && start <= end {
                for c in start..=end {
                    result.push(c);
                }
                i += 3;
                continue;
            }
        }

        // Not a range, add character literally
        result.push(chars[i]);
        i += 1;
    }

    result
}

#[derive(Clone, Copy)]
struct NativeRunner<'a> {
    executable: &'a Path,
    interrupted: &'a dyn Fn() -> bool,
}

/// Run a function call test (unit test)
/// path format: "source_file::function_name"
/// body format: JSON array of arguments
fn run_function_call_test(
    test: &TestCase,
    base_dir: Option<&Path>,
    runner: Option<NativeRunner<'_>>,
) -> TestResult {
    use crate::native_test::{self, NativeRequest, NativeValue};

    let mut assertion_results = Vec::new();

    // Helper to create error result
    let make_error = |failure: Observation| TestResult {
        native_failure: Some(failure.clone()),
        test: test.clone(),
        passed: false,
        assertion_results: vec![AssertionResult {
            assertion: Assertion::Status(500),
            passed: false,
            actual: None,
            message: Some(failure.reason.into()),
        }],
        response_status: 500,
        response_body: String::new(),
        response_headers: HashMap::new(),
    };

    // Parse source_file and function_name from path
    let parts: Vec<&str> = test.path.splitn(2, "::").collect();
    if parts.len() != 2 {
        return make_error(Observation::new("binding", "Invalid function call path"));
    }

    let source_file = parts[0];
    let function_name = parts[1];

    let args: Vec<String> = match serde_json::from_str(test.body.as_deref().unwrap_or("[]")) {
        Ok(args) => args,
        Err(_) => {
            return make_error(Observation::new(
                "binding",
                "Invalid native argument binding",
            ))
        }
    };

    // Resolve source file path
    let source_path = if let Some(base) = base_dir {
        base.join(source_file)
    } else {
        std::path::PathBuf::from(source_file)
    };

    let interpreter_args = match args
        .iter()
        .map(|arg| native_test::parse_literal(arg))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(args) => args,
        Err(_) => {
            return make_error(Observation::new(
                "binding",
                "Invalid native argument literal",
            ))
        }
    };
    let request = NativeRequest {
        source: source_path,
        function: function_name.to_string(),
        args: interpreter_args,
    };
    let call = |request: &NativeRequest| {
        let response = match runner {
            Some(runner) => {
                native_test::execute_for_report(runner.executable, request, runner.interrupted)
                    .map_err(Observation::child)?
            }
            None => native_test::execute(request),
        };
        // A failing builtin assert can also raise. Prefer its recorded location.
        if let Some((index, evidence)) = response
            .assertions
            .iter()
            .enumerate()
            .find(|(_, a)| !a.passed)
        {
            return Err(Observation::assertion(index, evidence));
        }
        if response.rejected {
            return Err(Observation::new(
                "execution",
                "Unsupported native test capability or entry setup",
            ));
        }
        if response.error.is_some() {
            // The child error may contain user-supplied values or captured output.
            return Err(Observation::new(
                "execution",
                "Native entry could not complete",
            ));
        }
        let value = response
            .value
            .ok_or_else(|| Observation::new("execution", "Native call produced no result"))?;
        Ok((value, response.assertions))
    };
    let (result, assertions) = match call(&request) {
        Ok(response) => response,
        Err(failure) => return make_error(failure),
    };
    let result_str = match &result {
        NativeValue::String(value) => value.clone(),
        _ => format!("{:?}", result),
    };
    if test.assertions.is_empty() {
        return make_error(Observation::new(
            "binding",
            "Native call requires an explicit predicate",
        ));
    }

    // Only predicate observations need to be retained across successful steps.
    let mut observed = None;
    let mut all_passed = true;
    for (index, assertion) in test.assertions.iter().enumerate() {
        if matches!(assertion, Assertion::NativeAssertions) {
            if assertions.is_empty() {
                return make_error(Observation::new(
                    "execution",
                    "Native test entry executed zero assertions",
                ));
            }
            if matches!(&result, NativeValue::Enum { enum_name, variant, .. } if enum_name == "Result" && variant == "Err")
            {
                return make_error(Observation::new(
                    "execution",
                    "Native test entry returned Err",
                ));
            }
            for evidence in &assertions {
                assertion_results.push(AssertionResult {
                    assertion: Assertion::NativeAssertions,
                    passed: evidence.passed,
                    actual: None,
                    message: focused::assertion_location(evidence)
                        .map(|at| format!("{at}: Assertion passed")),
                });
            }
            continue;
        }
        if !matches!(
            assertion,
            Assertion::NativeAssertions
                | Assertion::ResultEquals(_)
                | Assertion::AtLeast(_)
                | Assertion::AtMost(_)
                | Assertion::PropertyDeterministic
                | Assertion::PropertyIdempotent
        ) && !matches!(result, NativeValue::String(_))
        {
            return make_error(Observation {
                step: Some(index + 1),
                ..Observation::new(
                    "predicate",
                    "This native predicate requires a String result",
                )
            });
        }
        let (passed, actual, message) = match assertion {
            Assertion::BodyContains(expected) => {
                let passed = result_str.contains(expected);
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some(format!(
                            "Result '{}' does not contain '{}'",
                            result_str, expected
                        ))
                    },
                )
            }
            Assertion::BodyNotContains(text) => {
                let passed = !result_str.contains(text);
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some(format!("Result should not contain '{}'", text))
                    },
                )
            }

            // === Unit Test Assertions ===
            Assertion::ResultEquals(expected) => {
                let expected_value = match native_test::parse_literal(expected) {
                    Ok(value) => value,
                    Err(_) => {
                        return make_error(Observation::new("binding", "Invalid expected literal"))
                    }
                };
                let passed = result == expected_value;
                if !passed && observed.is_none() {
                    observed = Some(Observation::comparison(&expected_value, &result));
                }
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some(format!("Expected '{}', got '{}'", expected, result_str))
                    },
                )
            }
            Assertion::IsLowercase => {
                let passed = result_str == result_str.to_lowercase();
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some(format!("Result '{}' is not lowercase", result_str))
                    },
                )
            }
            Assertion::IsNonEmpty => {
                let passed = !result_str.is_empty();
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some("Result is empty".to_string())
                    },
                )
            }
            Assertion::UsesOnlyChars(allowed) => {
                // Expand character ranges like "a-z0-9-" to actual characters
                let allowed_expanded = expand_char_ranges(allowed);
                let allowed_set: std::collections::HashSet<char> =
                    allowed_expanded.chars().collect();
                let passed = result_str.chars().all(|c| allowed_set.contains(&c));
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        let invalid: Vec<char> = result_str
                            .chars()
                            .filter(|c| !allowed_set.contains(c))
                            .collect();
                        Some(format!("Result contains invalid characters: {:?}", invalid))
                    },
                )
            }
            Assertion::StartsWith(text) | Assertion::EndsWith(text) => {
                let start = matches!(assertion, Assertion::StartsWith(_));
                let passed = if start {
                    result_str.starts_with(text)
                } else {
                    result_str.ends_with(text)
                };
                let part = if start { "start" } else { "end" };
                (
                    passed,
                    Some(result_str.clone()),
                    (!passed).then(|| format!("Result should {part} with '{text}'")),
                )
            }
            Assertion::AtLeast(bound) | Assertion::AtMost(bound) => {
                let least = matches!(assertion, Assertion::AtLeast(_));
                let passed = match terms::compare(&result, bound) {
                    Ok(order) if least => order.is_some_and(|order| order.is_ge()),
                    Ok(order) => order.is_some_and(|order| order.is_le()),
                    Err(reason) => {
                        return make_error(Observation {
                            step: Some(index + 1),
                            ..Observation::new("predicate", reason)
                        })
                    }
                };
                let side = if least { "least" } else { "most" };
                (
                    passed,
                    Some(result_str.clone()),
                    (!passed).then(|| format!("Result should be at {side} {bound}")),
                )
            }
            Assertion::DoesNotStartWith(prefix) => {
                let passed = !result_str.starts_with(prefix);
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some(format!("Result should not start with '{}'", prefix))
                    },
                )
            }
            Assertion::DoesNotEndWith(suffix) => {
                let passed = !result_str.ends_with(suffix);
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some(format!("Result should not end with '{}'", suffix))
                    },
                )
            }
            Assertion::DoesNotContain(text) => {
                let passed = !result_str.contains(text);
                (
                    passed,
                    Some(result_str.clone()),
                    if passed {
                        None
                    } else {
                        Some(format!("Result should not contain '{}'", text))
                    },
                )
            }
            Assertion::LengthAtMost(max_len_str) => {
                // Parse the max length string (may have been substituted from test data)
                match max_len_str.parse::<usize>() {
                    Ok(max_len) => {
                        let passed = result_str.len() <= max_len;
                        (
                            passed,
                            Some(result_str.clone()),
                            if passed {
                                None
                            } else {
                                Some(format!(
                                    "Result length {} exceeds max {}",
                                    result_str.len(),
                                    max_len
                                ))
                            },
                        )
                    }
                    Err(_) => {
                        // Invalid max length value (likely unsubstituted placeholder)
                        (
                            false,
                            Some(result_str.clone()),
                            Some(format!("Invalid max length value: '{}'", max_len_str)),
                        )
                    }
                }
            }

            // === Property-Based Assertions ===
            Assertion::PropertyDeterministic | Assertion::PropertyIdempotent => {
                let mut repeat = request.clone();
                if matches!(assertion, Assertion::PropertyIdempotent) {
                    repeat.args = vec![result.clone()];
                }
                match call(&repeat) {
                    Ok((next, _)) => {
                        let passed = next == result;
                        (
                            passed,
                            Some(result_str.clone()),
                            (!passed).then(|| "Native property comparison failed".to_string()),
                        )
                    }
                    Err(failure) => return make_error(failure),
                }
            }
            // Unsupported work is never successful evidence.
            _ => (
                false,
                Some(result_str.clone()),
                Some("Assertion type not supported for native function tests".to_string()),
            ),
        };

        if !passed {
            all_passed = false;
            let failure = observed.get_or_insert_with(|| {
                Observation::new("predicate", "Native result did not satisfy the predicate")
            });
            failure.step.get_or_insert(index + 1);
        }

        assertion_results.push(AssertionResult {
            assertion: assertion.clone(),
            passed,
            actual,
            message,
        });
    }

    TestResult {
        native_failure: observed,
        test: test.clone(),
        passed: all_passed,
        assertion_results,
        response_status: if all_passed { 200 } else { 500 },
        response_body: result_str,
        response_headers: HashMap::new(),
    }
}

/// Run a single test case against the server
fn run_single_test(test: &TestCase, port: u16) -> TestResult {
    run_single_test_with_base_dir(test, port, None, None)
}

/// Run a single test case with optional base directory for unit tests
fn run_single_test_with_base_dir(
    test: &TestCase,
    port: u16,
    base_dir: Option<&Path>,
    runner: Option<NativeRunner<'_>>,
) -> TestResult {
    // Handle CODE_QUALITY tests separately (no HTTP needed)
    if test.method == "CODE_QUALITY" {
        return run_code_quality_test(test);
    }

    // Handle FUNCTION_CALL tests (unit tests)
    if test.method == "FUNCTION_CALL" {
        return run_function_call_test(test, base_dir, runner);
    }

    let started = std::time::Instant::now();
    let reason = match fixture_request(
        port,
        &test.method,
        &test.path,
        test.body.as_deref().unwrap_or_default(),
    ) {
        Ok(response) => {
            let elapsed = started.elapsed();
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.to_string(),
                        String::from_utf8_lossy(value.as_bytes()).into_owned(),
                    )
                })
                .collect();
            let body = response.into_body();
            let assertion_results =
                run_assertions(&test.assertions, status, &body, &headers, Some(elapsed));
            return TestResult {
                native_failure: None,
                test: test.clone(),
                passed: assertion_results.iter().all(|r| r.passed),
                assertion_results,
                response_status: status,
                response_body: body,
                response_headers: headers,
            };
        }
        Err(reason) => reason,
    };

    // Connection failed
    TestResult {
        native_failure: None,
        test: test.clone(),
        passed: false,
        assertion_results: vec![AssertionResult {
            assertion: Assertion::Status(0),
            passed: false,
            actual: None,
            message: Some(reason.to_owned()),
        }],
        response_status: 0,
        response_body: String::new(),
        response_headers: HashMap::new(),
    }
}

/// Run assertions against a response
fn run_assertions(
    assertions: &[Assertion],
    status: u16,
    body: &str,
    headers: &HashMap<String, String>,
    elapsed: Option<std::time::Duration>,
) -> Vec<AssertionResult> {
    assertions
        .iter()
        .map(|assertion| run_assertion(assertion, status, body, headers, elapsed))
        .collect()
}

fn run_assertion(
    assertion: &Assertion,
    status: u16,
    body: &str,
    headers: &HashMap<String, String>,
    elapsed: Option<std::time::Duration>,
) -> AssertionResult {
    match assertion {
        Assertion::StatusClass(_)
        | Assertion::BodyIsEmpty
        | Assertion::BodyIsNotEmpty
        | Assertion::BodyIsJson
        | Assertion::ResponseTimeUnder(_) => {
            let (passed, message) = terms::check_response(assertion, status, body, elapsed);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(match assertion {
                    Assertion::StatusClass(_) => status.to_string(),
                    _ => safe_truncate(body, 100),
                }),
                message: (!passed).then_some(message),
            }
        }
        Assertion::Constraint { check, .. } => AssertionResult {
            assertion: assertion.clone(),
            ..run_assertion(check, status, body, headers, elapsed)
        },
        Assertion::Status(expected) => {
            let passed = status == *expected;
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(status.to_string()),
                message: if passed {
                    None
                } else {
                    Some(format!("Expected status {}, got {}", expected, status))
                },
            }
        }
        Assertion::BodyContains(text) => {
            let passed = body.contains(text);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(safe_truncate(body, 100)),
                message: if passed {
                    None
                } else {
                    Some(format!("Body does not contain \"{}\"", text))
                },
            }
        }
        Assertion::BodyNotContains(text) => {
            let passed = !body.contains(text);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(safe_truncate(body, 100)),
                message: if passed {
                    None
                } else {
                    Some(format!("Body contains \"{}\" (should not)", text))
                },
            }
        }
        Assertion::BodyMatches(pattern) => {
            let (passed, message) = match regex::Regex::new(pattern) {
                Ok(re) => (
                    re.is_match(body),
                    format!("Body does not match pattern \"{}\"", pattern),
                ),
                Err(error) => (false, format!("Invalid pattern: {error}")),
            };
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(safe_truncate(body, 100)),
                message: (!passed).then_some(message),
            }
        }
        Assertion::HeaderExists(header_name) => {
            let actual = headers.get(&header_name.to_lowercase());
            let passed = actual.is_some();
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual.cloned(),
                message: if passed {
                    None
                } else {
                    Some(format!("Header \"{}\" is missing", header_name))
                },
            }
        }
        Assertion::HeaderEquals(header_name, expected_value) => {
            let actual = headers.get(&header_name.to_lowercase());
            let passed = actual.map(|v| v == expected_value).unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual.cloned(),
                message: if passed {
                    None
                } else {
                    Some(format!(
                        "Header \"{}\" expected \"{}\", got {:?}",
                        header_name, expected_value, actual
                    ))
                },
            }
        }
        Assertion::HeaderContains(header_name, expected_value) => {
            let actual = headers.get(&header_name.to_lowercase());
            let passed = actual.map(|v| v.contains(expected_value)).unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual.cloned(),
                message: if passed {
                    None
                } else {
                    Some(format!(
                        "Header \"{}\" does not contain \"{}\"",
                        header_name, expected_value
                    ))
                },
            }
        }
        Assertion::JsonPathExists(path) => {
            let passed = json_path_exists(body, path);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: Some(safe_truncate(body, 100)),
                message: if passed {
                    None
                } else {
                    Some(format!("JSON path \"{}\" does not exist", path))
                },
            }
        }
        Assertion::JsonPathEquals(path, expected) => {
            let actual_value = json_path_value(body, path);
            let passed = actual_value
                .as_ref()
                .map(|v| v == expected)
                .unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: actual_value.clone(),
                message: if passed {
                    None
                } else {
                    Some(format!(
                        "JSON path \"{}\" expected \"{}\", got {:?}",
                        path, expected, actual_value
                    ))
                },
            }
        }
        Assertion::RedirectsTo(expected_path) => {
            let is_redirect = (300..400).contains(&status);
            let location = headers.get("location");
            let passed =
                is_redirect && location.map(|l| l.contains(expected_path)).unwrap_or(false);
            AssertionResult {
                assertion: assertion.clone(),
                passed,
                actual: location.cloned(),
                message: if passed {
                    None
                } else if !is_redirect {
                    Some(format!("Expected redirect, got status {}", status))
                } else {
                    Some(format!(
                        "Expected redirect to \"{}\", got {:?}",
                        expected_path, location
                    ))
                },
            }
        }
        // CLI assertions are not applicable in HTTP context
        Assertion::CliRun(_, _)
        | Assertion::CliExitCode(_)
        | Assertion::CliOutputContains(_)
        | Assertion::CliOutputNotContains(_)
        | Assertion::CliErrorContains(_) => AssertionResult {
            assertion: assertion.clone(),
            passed: false,
            actual: None,
            message: Some("CLI assertion not applicable in HTTP test".to_string()),
        },
        // Code quality assertions are not applicable in HTTP context
        Assertion::CodeQualityPassed
        | Assertion::CodeQualityNoErrors
        | Assertion::CodeQualityNoWarnings
        | Assertion::CodeQualityErrorCount(_) => AssertionResult {
            assertion: assertion.clone(),
            passed: false,
            actual: None,
            message: Some("Code quality assertion not applicable in HTTP test".to_string()),
        },
        // Unit test assertions are handled in run_function_call_test
        Assertion::NativeAssertions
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
        | Assertion::PropertyIdempotent => AssertionResult {
            assertion: assertion.clone(),
            passed: false,
            actual: None,
            message: Some("Unit test assertion not applicable in HTTP test".to_string()),
        },
    }
}

/// Check if a JSON path exists in the body
fn json_path_exists(body: &str, path: &str) -> bool {
    // Simple JSON path implementation for MVP
    // Supports: "field", "field.nested", "field[0]"
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body) {
        navigate_json_path(&json, path).is_some()
    } else {
        false
    }
}

/// Get the value at a JSON path
fn json_path_value(body: &str, path: &str) -> Option<String> {
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(body) {
        navigate_json_path(&json, path).map(|v| match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Null => "null".to_string(),
            _ => v.to_string(),
        })
    } else {
        None
    }
}

/// Navigate a JSON value using a simple path notation
fn navigate_json_path<'a>(
    json: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let mut current = json;

    for part in path.split('.') {
        // Handle array index: field[0]
        if let Some(bracket_idx) = part.find('[') {
            let field = &part[..bracket_idx];
            let idx_str = &part[bracket_idx + 1..part.len() - 1];

            if !field.is_empty() {
                current = current.get(field)?;
            }

            if let Ok(idx) = idx_str.parse::<usize>() {
                current = current.get(idx)?;
            } else {
                return None;
            }
        } else {
            current = current.get(part)?;
        }
    }

    Some(current)
}

/// Results from running tests against a live server
#[derive(Debug, Clone, Serialize)]
pub struct LiveTestResults {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub native_failures: Vec<NativeFailure>,
    /// Overall execution success; unresolved/skipped/empty work is not success.
    pub passed: bool,
    pub features: Vec<LiveFeatureResult>,
    pub components: Vec<LiveComponentResult>,
    pub total_assertions: usize,
    pub passed_assertions: usize,
    pub failed_assertions: usize,
    pub linked_features: usize,
    pub total_features: usize,
    /// Project title from ## Title section
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Glossary terms if present (for IAL format)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glossary: Option<Vec<GlossaryTermDisplay>>,
    /// Summary statistics for quick overview
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<LiveTestSummary>,
}

impl LiveTestResults {
    /// One success decision for human output, JSON consumers and CLI exit.
    pub fn passed(&self) -> bool {
        !self.interrupted
            && self.total_assertions > 0
            && self.failed_assertions == 0
            && self.features.iter().all(|feature| {
                feature.passed
                    && (!feature.tests.is_empty() || !feature.scenarios.is_empty())
                    && feature
                        .tests
                        .iter()
                        .all(|test| test.passed && !test.assertions.is_empty())
                    && feature
                        .scenarios
                        .iter()
                        .all(|scenario| scenario.status == "pass")
            })
            && self.components.iter().all(|component| {
                component.passed
                    && component
                        .scenarios
                        .iter()
                        .all(|scenario| scenario.status == "pass")
            })
    }
}

/// Summary statistics for test results
#[derive(Debug, Clone, Serialize)]
pub struct LiveTestSummary {
    /// Total number of features
    pub total_features: usize,
    /// Total number of scenarios across all features
    pub total_scenarios: usize,
    /// Total number of assertions
    pub total_assertions: usize,
    /// Number of passing scenarios
    pub passing_scenarios: usize,
    /// Number of failing scenarios
    pub failing_scenarios: usize,
    /// Number of scenarios with warnings (unresolved outcomes)
    pub warning_scenarios: usize,
    /// Number of skipped scenarios (precondition not met)
    pub skipped_scenarios: usize,
    /// Number of features without @implements annotations
    pub unlinked_features: usize,
    /// Pass percentage (0.0 to 100.0)
    pub pass_percentage: f32,
}

/// A glossary term for display in the UI
#[derive(Debug, Clone, Serialize)]
pub struct GlossaryTermDisplay {
    pub term: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub term_type: Option<String>,
    pub meaning: String,
    /// Technical binding (if defined)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding: Option<TechnicalBinding>,
}

/// Result for a single feature in live testing
#[derive(Debug, Clone, Serialize)]
pub struct LiveFeatureResult {
    pub feature_id: String,
    pub feature_name: String,
    pub description: Option<String>,
    pub passed: bool,
    pub tests: Vec<LiveTestResult>,
    /// Natural language scenarios (IAL format)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scenarios: Vec<LiveScenarioResult>,
    pub has_implementation: bool,
}

/// Live test result for a component
#[derive(Debug, Clone, Serialize)]
pub struct LiveComponentResult {
    pub component_id: String,
    pub component_name: String,
    pub description: String,
    /// Inherent behaviors that always apply to this component
    pub inherent_behavior: Vec<String>,
    pub passed: bool,
    pub scenarios: Vec<LiveScenarioResult>,
}

/// Result for a scenario in live testing (IAL format)
#[derive(Debug, Clone, Serialize)]
pub struct LiveScenarioResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub journey: Option<journey::Report>,
    pub name: String,
    /// Optional description explaining why this scenario exists
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub given_clause: Option<String>,
    pub when_clause: String,
    pub outcomes: Vec<String>,
    /// Status: "pass", "fail", "warning", "pending", or "skip" (precondition not met)
    pub status: String,
    /// The test results from this scenario's resolved test
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_result: Option<LiveTestResult>,
    /// Outcomes that couldn't be resolved to assertions (warnings)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved_outcomes: Vec<String>,
    /// Component references used in this scenario
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub component_refs: Vec<String>,
}

/// Result for a single test in live testing
#[derive(Debug, Clone, Serialize)]
pub struct LiveTestResult {
    pub method: String,
    pub path: String,
    pub passed: bool,
    pub assertions: Vec<LiveAssertionResult>,
    /// Precondition assertion results (verified before main test)
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preconditions: Vec<LiveAssertionResult>,
    /// Scenario name if this test came from a scenario
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario_name: Option<String>,
}

/// Result for a single assertion in live testing
#[derive(Debug, Clone, Serialize)]
pub struct LiveAssertionResult {
    pub assertion_text: String,
    pub passed: bool,
    pub message: Option<String>,
    /// Resolution trace showing how this assertion was derived (optional, for debugging)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution_trace: Option<AssertionResolutionTrace>,
    /// Individual check results for this assertion
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<LiveCheckResult>,
}

/// Trace of how an assertion was resolved from natural language
#[derive(Debug, Clone, Serialize)]
pub struct AssertionResolutionTrace {
    /// The original outcome text (e.g., "success response")
    pub original_outcome: String,
    /// Steps in the resolution process
    pub steps: Vec<AssertionResolutionStep>,
    /// Final assertion texts
    pub final_assertions: Vec<String>,
}

/// A single step in assertion resolution
#[derive(Debug, Clone, Serialize)]
pub struct AssertionResolutionStep {
    /// The term being resolved
    pub term: String,
    /// What it expanded to
    pub expanded_to: Vec<String>,
    /// Nesting depth
    pub depth: usize,
}

/// Result for an individual check within an assertion
#[derive(Debug, Clone, Serialize)]
pub struct LiveCheckResult {
    /// Description of what was checked (e.g., "status equals 200")
    pub check: String,
    /// Whether this check passed
    pub passed: bool,
    /// Expected value (if applicable)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    /// Actual value (if applicable)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual: Option<String>,
}

pub const MIXED_HTTP_JOURNEY: &str = "Ordinary HTTP cases start the app outside Journey isolation. Use separate .intent files or convert the HTTP cases to journeys.";

/// Whether the selected declarations need the existing HTTP application runner.
/// Unresolved actions are reported by execution, not guessed to be HTTP.
pub fn requires_http(intent: &IntentFile) -> bool {
    intent
        .features
        .iter()
        .any(|feature| feature.tests.iter().any(constraint::is_http))
        || intent.glossary.as_ref().is_some_and(|glossary| {
            intent
                .features
                .iter()
                .flat_map(|f| &f.scenarios)
                .chain(intent.components.iter().flat_map(|c| &c.scenarios))
                .any(|scenario| {
                    scenario.journey.is_none()
                        && matches!(
                            glossary.resolve_when_clause(&scenario.when_clause),
                            Some(WhenAction::Http { .. })
                        )
                })
        })
}

fn unresolved_scenario(
    scenario: &Scenario,
    unresolved: Vec<String>,
    components: Vec<String>,
) -> LiveScenarioResult {
    LiveScenarioResult {
        journey: None,
        name: scenario.name.clone(),
        description: scenario.description.clone(),
        given_clause: scenario.given_clause.clone(),
        when_clause: scenario.when_clause.clone(),
        outcomes: scenario.outcomes.clone(),
        status: "warning".to_string(),
        test_result: None,
        unresolved_outcomes: unresolved,
        component_refs: components,
    }
}

/// Run against an already-running HTTP server. Source annotations are
/// display-only traceability, never execution evidence. The CLI uses
/// process-isolated native cases; without `native_exe` they run in process.
///
/// Journeys need the selected local app and a supervised CLI child. Embedded
/// runners without that context report them as unsupported, never as passed.
pub fn run_selected_tests(
    intent: &IntentFile,
    port: u16,
    source_files: &[(String, String)],
    native_exe: Option<&Path>,
    fixture: Option<&journey::Fixture>,
) -> LiveTestResults {
    let interrupted = || fixture.is_some_and(|f| (f.interrupted)());
    let runner = native_exe.map(|executable| NativeRunner {
        executable,
        interrupted: &interrupted,
    });
    let mut native_failures = Vec::new();
    let mut feature_results = Vec::new();
    let mut total_assertions = 0;
    let mut passed_assertions = 0;
    let mut failed_assertions = 0;

    // Get the base directory from the intent file path for code quality checks and unit tests
    let intent_base_dir = Path::new(&intent.source_path)
        .parent()
        .and_then(|p| p.to_str())
        .filter(|s| !s.is_empty());

    // Also get it as a Path for unit tests
    let base_path = Path::new(&intent.source_path).parent();

    // Parse annotations from all source files
    let mut annotations: Vec<Annotation> = Vec::new();
    for (path, content) in source_files {
        annotations.extend(parse_annotations(content, path));
    }

    for feature in &intent.features {
        if interrupted() {
            break;
        }
        let feature_id = feature.id.clone().unwrap_or_else(|| "unknown".to_string());
        let mut test_results = Vec::new();
        let mut scenario_results = Vec::new();
        let mut feature_passed = true;
        let constraint_checks = intent.constraint_checks(feature);

        // Check if any annotation implements this feature
        let has_impl = annotations.iter().any(|a| {
            a.kind == AnnotationKind::Implements
                && (a.id == feature_id || a.id == format!("feature.{}", feature_id))
        });

        // Process scenarios FIRST (IAL format) - these are the primary tests now
        // Resolve each scenario to a TestCase using the glossary
        // Test data binding: one scenario may expand to multiple test cases
        for scenario in &feature.scenarios {
            if interrupted() {
                break;
            }
            if let Some(plan) = &scenario.journey {
                let report = journey::run(plan, fixture);
                for step in &report.steps {
                    total_assertions += step.passed_assertions + step.failed_assertions;
                    passed_assertions += step.passed_assertions;
                    failed_assertions += step.failed_assertions;
                }
                let passed = report.passed();
                feature_passed &= passed;
                let mut result = unresolved_scenario(scenario, vec![], vec![]);
                result.status = if passed { "pass" } else { "fail" }.into();
                result.journey = Some(report);
                scenario_results.push(result);
            } else if let Some(ref glossary) = intent.glossary {
                // Use resolve_scenario_with_test_data which handles test data expansion
                if let Some((resolved_tests, unresolved_outcomes, component_refs, test_data_id)) =
                    glossary.resolve_scenario_with_test_data(
                        scenario,
                        &intent.components,
                        &intent.invariants,
                        &intent.test_data,
                        intent_base_dir,
                    )
                {
                    if !unresolved_outcomes.is_empty() {
                        feature_passed = false;
                        scenario_results.push(unresolved_scenario(
                            scenario,
                            unresolved_outcomes,
                            component_refs,
                        ));
                        continue;
                    }
                    // For test data scenarios, we may have multiple test cases
                    // Process each one
                    for (row_index, mut resolved_test) in resolved_tests.into_iter().enumerate() {
                        if interrupted() {
                            break;
                        }
                        if constraint::is_http(&resolved_test) {
                            constraint::apply(&mut resolved_test, &constraint_checks);
                        }
                        // First, check preconditions if any exist
                        let mut precondition_results = Vec::new();
                        let mut preconditions_passed = true;
                        let mut skip_test = false;

                        if !resolved_test.preconditions.is_empty() {
                            // Run precondition checks (typically on the same endpoint as the test)
                            let precondition_test = TestCase {
                                method: resolved_test.method.clone(),
                                path: resolved_test.path.clone(),
                                body: None,
                                assertions: resolved_test.preconditions.clone(),
                                default_status: false,
                                preconditions: vec![],
                                scenario_name: None,
                            };

                            let precond_result = run_single_test_with_base_dir(
                                &precondition_test,
                                port,
                                base_path,
                                runner,
                            );

                            for ar in &precond_result.assertion_results {
                                let assertion_text = format_assertion(&ar.assertion);
                                precondition_results.push(LiveAssertionResult {
                                    assertion_text,
                                    passed: ar.passed,
                                    message: ar.message.clone(),
                                    resolution_trace: None,
                                    checks: vec![],
                                });

                                if !ar.passed {
                                    preconditions_passed = false;
                                    // Precondition not met = SKIP test (not fail)
                                    skip_test = true;
                                }
                            }
                        }

                        // If preconditions not met, skip the test
                        if skip_test {
                            // Add scenario result as skipped
                            scenario_results.push(LiveScenarioResult {
                                journey: None,
                                name: scenario.name.clone(),
                                description: scenario.description.clone(),
                                given_clause: scenario.given_clause.clone(),
                                when_clause: scenario.when_clause.clone(),
                                outcomes: scenario.outcomes.clone(),
                                status: "skip".to_string(),
                                test_result: Some(LiveTestResult {
                                    method: resolved_test.method.clone(),
                                    path: resolved_test.path.clone(),
                                    passed: false,
                                    assertions: vec![],
                                    preconditions: precondition_results,
                                    scenario_name: Some(scenario.name.clone()),
                                }),
                                unresolved_outcomes: vec![],
                                component_refs: component_refs.clone(),
                            });
                            continue; // Skip to next test case
                        }

                        // Execute the resolved test
                        let result =
                            run_single_test_with_base_dir(&resolved_test, port, base_path, runner);
                        if let Some(failure) = result.native_failure {
                            native_failures.push(NativeFailure::new(
                                intent,
                                scenario,
                                test_data_id.as_ref().map(|_| row_index + 1),
                                failure,
                            ));
                        }
                        let mut assertion_results = Vec::new();
                        let mut test_passed = result.passed && preconditions_passed;

                        for ar in &result.assertion_results {
                            total_assertions += 1;
                            let assertion_text = format_assertion(&ar.assertion);

                            if ar.passed {
                                passed_assertions += 1;
                            } else {
                                failed_assertions += 1;
                                test_passed = false;
                                feature_passed = false;
                            }

                            assertion_results.push(LiveAssertionResult {
                                assertion_text,
                                passed: ar.passed,
                                message: ar.message.clone(),
                                resolution_trace: None,
                                checks: vec![],
                            });
                        }

                        let live_test_result = LiveTestResult {
                            method: resolved_test.method.clone(),
                            path: resolved_test.path.clone(),
                            passed: test_passed,
                            assertions: assertion_results,
                            preconditions: precondition_results,
                            scenario_name: Some(scenario.name.clone()),
                        };

                        // Note: Scenarios are tracked in scenario_results, not test_results
                        // test_results is for legacy test: blocks only

                        // Unresolved work has already returned without execution.
                        let status = if test_passed {
                            "pass".to_string()
                        } else {
                            "fail".to_string()
                        };

                        // Add scenario result with its test result
                        // Use resolved test's scenario name (includes row info for test data)
                        let scenario_display_name = resolved_test
                            .scenario_name
                            .clone()
                            .unwrap_or_else(|| scenario.name.clone());
                        scenario_results.push(LiveScenarioResult {
                            journey: None,
                            name: scenario_display_name,
                            description: scenario.description.clone(),
                            given_clause: scenario.given_clause.clone(),
                            when_clause: scenario.when_clause.clone(),
                            outcomes: scenario.outcomes.clone(),
                            status,
                            test_result: Some(live_test_result),
                            unresolved_outcomes: unresolved_outcomes.clone(),
                            component_refs: component_refs.clone(),
                        });
                    }
                } else {
                    // Could not resolve scenario - mark as pending
                    scenario_results.push(LiveScenarioResult {
                        journey: None,
                        name: scenario.name.clone(),
                        description: scenario.description.clone(),
                        given_clause: scenario.given_clause.clone(),
                        when_clause: scenario.when_clause.clone(),
                        outcomes: scenario.outcomes.clone(),
                        status: "pending".to_string(),
                        test_result: None,
                        unresolved_outcomes: vec![],
                        component_refs: vec![],
                    });
                }
            } else {
                // No glossary - scenarios can't be resolved
                scenario_results.push(LiveScenarioResult {
                    journey: None,
                    name: scenario.name.clone(),
                    description: scenario.description.clone(),
                    given_clause: scenario.given_clause.clone(),
                    when_clause: scenario.when_clause.clone(),
                    outcomes: scenario.outcomes.clone(),
                    status: "pending".to_string(),
                    test_result: None,
                    unresolved_outcomes: vec![],
                    component_refs: vec![],
                });
            }
        }

        // Process test: blocks (run in addition to scenario tests)
        for test in &feature.tests {
            if interrupted() {
                break;
            }
            let mut test = test.clone();
            if constraint::is_http(&test) {
                test.assertions.extend(constraint_checks.iter().cloned());
            }
            let result = run_single_test_with_base_dir(&test, port, base_path, runner);
            let mut assertion_results = Vec::new();
            let mut test_passed = result.passed;

            for ar in &result.assertion_results {
                total_assertions += 1;
                let assertion_text = format_assertion(&ar.assertion);

                if ar.passed {
                    passed_assertions += 1;
                } else {
                    failed_assertions += 1;
                    test_passed = false;
                    feature_passed = false;
                }

                assertion_results.push(LiveAssertionResult {
                    assertion_text,
                    passed: ar.passed,
                    message: ar.message.clone(),
                    resolution_trace: None,
                    checks: vec![],
                });
            }

            let mut legacy = LiveTestResult {
                method: test.method.clone(),
                path: test.path.clone(),
                passed: test_passed,
                assertions: assertion_results,
                preconditions: vec![],
                scenario_name: test.scenario_name.clone(),
            };
            if native_exe.is_some() && test.method == "FUNCTION_CALL" {
                legacy.omit_native_data();
                // Legacy blocks have no selectable scenario. Keep only the static
                // observation reason, never the original assertion message.
                if let (Some(failure), Some(first)) = (
                    result.native_failure,
                    legacy.assertions.iter_mut().find(|a| !a.passed),
                ) {
                    first.message = Some(failure.reason.into());
                }
            }
            test_results.push(legacy);
        }

        feature_passed &= (!test_results.is_empty() || !scenario_results.is_empty())
            && test_results
                .iter()
                .all(|test: &LiveTestResult| test.passed && !test.assertions.is_empty())
            && scenario_results
                .iter()
                .all(|scenario: &LiveScenarioResult| scenario.status == "pass");
        feature_results.push(LiveFeatureResult {
            feature_id,
            feature_name: feature.name.clone(),
            description: feature.description.clone(),
            passed: feature_passed,
            tests: test_results,
            scenarios: scenario_results,
            has_implementation: has_impl,
        });
    }

    feature_results.extend(intent.constraint_failures());

    // Calculate coverage stats
    let linked_features = feature_results
        .iter()
        .filter(|f| f.has_implementation)
        .count();
    let total_features = feature_results.len();

    // Extract glossary for display
    let glossary = intent.glossary.as_ref().map(|g| {
        g.terms
            .values()
            .map(|t| GlossaryTermDisplay {
                term: t.term.clone(),
                term_type: t.term_type.clone(),
                meaning: t.meaning.clone(),
                binding: t.binding.clone(),
            })
            .collect()
    });

    // Test component scenarios
    let mut component_results = Vec::new();

    if let Some(ref glossary_obj) = intent.glossary {
        for component in &intent.components {
            if interrupted() {
                break;
            }
            // Definitions remain available to resolve selected outcomes, but an
            // unselected/documentation-only component is not passing execution.
            if component.scenarios.is_empty() {
                continue;
            }
            let mut component_scenarios = Vec::new();
            let mut component_passed = true;

            for scenario in &component.scenarios {
                // Use resolve_scenario_with_test_data for test data expansion
                if let Some((resolved_tests, unresolved_outcomes, component_refs, test_data_id)) =
                    glossary_obj.resolve_scenario_with_test_data(
                        scenario,
                        &intent.components,
                        &intent.invariants,
                        &intent.test_data,
                        intent_base_dir,
                    )
                {
                    if !unresolved_outcomes.is_empty() {
                        component_passed = false;
                        component_scenarios.push(unresolved_scenario(
                            scenario,
                            unresolved_outcomes,
                            component_refs,
                        ));
                        continue;
                    }
                    // For test data scenarios, process each test case
                    for (row_index, resolved_test) in resolved_tests.into_iter().enumerate() {
                        if interrupted() {
                            break;
                        }
                        // Check preconditions
                        let mut precondition_results = Vec::new();
                        let mut preconditions_passed = true;

                        if !resolved_test.preconditions.is_empty() {
                            let precondition_test = TestCase {
                                method: resolved_test.method.clone(),
                                path: resolved_test.path.clone(),
                                body: None,
                                assertions: resolved_test.preconditions.clone(),
                                default_status: false,
                                preconditions: vec![],
                                scenario_name: None,
                            };

                            let precond_result = run_single_test_with_base_dir(
                                &precondition_test,
                                port,
                                base_path,
                                runner,
                            );
                            for ar in &precond_result.assertion_results {
                                let assertion_text = format_assertion(&ar.assertion);
                                precondition_results.push(LiveAssertionResult {
                                    assertion_text,
                                    passed: ar.passed,
                                    message: ar.message.clone(),
                                    resolution_trace: None,
                                    checks: vec![],
                                });
                                if !ar.passed {
                                    preconditions_passed = false;
                                }
                            }
                        }

                        // Execute component scenario test
                        let result =
                            run_single_test_with_base_dir(&resolved_test, port, base_path, runner);
                        if let Some(failure) = result.native_failure {
                            native_failures.push(NativeFailure::new(
                                intent,
                                scenario,
                                test_data_id.as_ref().map(|_| row_index + 1),
                                failure,
                            ));
                        }
                        let mut assertion_results = Vec::new();
                        let mut test_passed = result.passed && preconditions_passed;

                        for ar in &result.assertion_results {
                            total_assertions += 1;
                            let assertion_text = format_assertion(&ar.assertion);

                            if ar.passed {
                                passed_assertions += 1;
                            } else {
                                failed_assertions += 1;
                                test_passed = false;
                                component_passed = false;
                            }

                            assertion_results.push(LiveAssertionResult {
                                assertion_text,
                                passed: ar.passed,
                                message: ar.message.clone(),
                                resolution_trace: None,
                                checks: vec![],
                            });
                        }

                        let live_test_result = LiveTestResult {
                            method: resolved_test.method.clone(),
                            path: resolved_test.path.clone(),
                            passed: test_passed,
                            assertions: assertion_results,
                            preconditions: precondition_results,
                            scenario_name: Some(scenario.name.clone()),
                        };

                        let status = if !unresolved_outcomes.is_empty() {
                            component_passed = false;
                            "warning".to_string()
                        } else if test_passed {
                            "pass".to_string()
                        } else {
                            "fail".to_string()
                        };

                        // Use resolved test's scenario name (includes row info for test data)
                        let scenario_display_name = resolved_test
                            .scenario_name
                            .clone()
                            .unwrap_or_else(|| scenario.name.clone());
                        component_scenarios.push(LiveScenarioResult {
                            journey: None,
                            name: scenario_display_name,
                            description: scenario.description.clone(),
                            given_clause: scenario.given_clause.clone(),
                            when_clause: scenario.when_clause.clone(),
                            outcomes: scenario.outcomes.clone(),
                            status,
                            test_result: Some(live_test_result),
                            unresolved_outcomes: unresolved_outcomes.clone(),
                            component_refs: component_refs.clone(),
                        });
                    }
                }
            }

            component_passed &= component_scenarios
                .iter()
                .all(|scenario: &LiveScenarioResult| scenario.status == "pass");
            component_results.push(LiveComponentResult {
                component_id: component.id.clone(),
                component_name: component.name.clone(),
                description: component.description.clone().unwrap_or_default(),
                inherent_behavior: component.inherent_behavior.clone(),
                passed: component_passed,
                scenarios: component_scenarios,
            });
        }
    }

    // Calculate summary statistics
    let mut total_scenarios = 0;
    let mut passing_scenarios = 0;
    let mut failing_scenarios = 0;
    let mut warning_scenarios = 0;
    let mut skipped_scenarios = 0;

    for feature in &feature_results {
        for scenario in &feature.scenarios {
            total_scenarios += 1;
            match scenario.status.as_str() {
                "pass" => passing_scenarios += 1,
                "fail" => failing_scenarios += 1,
                "warning" => warning_scenarios += 1,
                "skip" => skipped_scenarios += 1,
                // "pending" or any unknown status counts as warning (incomplete).
                // JSON output tracks warning_scenarios separately for granularity;
                // the CLI summary counts these as failed for a clear pass/fail signal.
                _ => warning_scenarios += 1,
            }
        }
        // Also count tests that aren't scenarios
        total_scenarios += feature.tests.len();
        for test in &feature.tests {
            if test.passed {
                passing_scenarios += 1;
            } else {
                failing_scenarios += 1;
            }
        }
    }

    for component in &component_results {
        for scenario in &component.scenarios {
            total_scenarios += 1;
            match scenario.status.as_str() {
                "pass" => passing_scenarios += 1,
                "fail" => failing_scenarios += 1,
                "warning" => warning_scenarios += 1,
                "skip" => skipped_scenarios += 1,
                // "pending" or any unknown status counts as warning (incomplete).
                _ => warning_scenarios += 1,
            }
        }
    }

    // Note: warning_scenarios are tracked separately in JSON for granularity,
    // but the CLI (src/main.rs) counts them as failed for a clear pass/fail exit code.

    let pass_percentage = if total_assertions > 0 {
        (passed_assertions as f32 / total_assertions as f32) * 100.0
    } else {
        0.0
    };

    let summary = LiveTestSummary {
        total_features,
        total_scenarios,
        total_assertions,
        passing_scenarios,
        failing_scenarios,
        warning_scenarios,
        skipped_scenarios,
        unlinked_features: total_features - linked_features,
        pass_percentage,
    };

    let mut results = LiveTestResults {
        interrupted: interrupted(),
        native_failures,
        passed: false,
        features: feature_results,
        components: component_results,
        total_assertions,
        passed_assertions,
        failed_assertions,
        linked_features,
        total_features,
        title: intent.title.clone(),
        glossary,
        summary: Some(summary),
    };
    results.passed = results.passed();
    if native_exe.is_some() {
        results.omit_native_data(intent);
    }
    results
}

/// Print intent check results
pub fn print_intent_results(result: &IntentCheckResult) {
    println!();

    let mut unlinked_features: Vec<&str> = Vec::new();

    for fr in &result.feature_results {
        // Feature header
        let status_icon = if fr.passed {
            "✓".green()
        } else {
            "✗".red()
        };
        println!("{} Feature: {}", status_icon, fr.feature.name.bold());

        if let Some(ref desc) = fr.feature.description {
            println!("  {}", desc.dimmed());
        }

        // Show warning if no implementation linked
        if !fr.has_implementation {
            let feature_id = fr.feature.id.as_deref().unwrap_or("(no id)");
            unlinked_features.push(feature_id);
            println!(
                "  {} {}",
                "⚠".yellow(),
                "No code linked to this feature".yellow()
            );
        }

        // Test results
        for tr in &fr.test_results {
            println!();
            let test_icon = if tr.passed {
                "✓".green()
            } else {
                "✗".red()
            };
            println!("  {} {} {}", test_icon, tr.test.method.cyan(), tr.test.path);

            // Assertion results
            for ar in &tr.assertion_results {
                let assertion_icon = if ar.passed {
                    "✓".green()
                } else {
                    "✗".red()
                };
                let assertion_desc = format_assertion(&ar.assertion);

                if ar.passed {
                    println!("    {} {}", assertion_icon, assertion_desc);
                } else {
                    println!("    {} {}", assertion_icon, assertion_desc.red());
                    if let Some(ref msg) = ar.message {
                        println!("      {}", msg.yellow());
                    }
                }
            }
        }
        println!();
    }

    // Summary
    let total_features = result.features_passed + result.features_failed;
    let total_assertions = result.assertions_passed + result.assertions_failed;

    let summary = format!(
        "{}/{} features passing ({}/{} assertions)",
        result.features_passed, total_features, result.assertions_passed, total_assertions
    );

    println!();
    if result.features_failed == 0 {
        println!("{}", summary.green().bold());
    } else {
        println!("{}", summary.red().bold());
    }

    // Show unlinked features warning at the end
    if !unlinked_features.is_empty() {
        println!();
        println!(
            "{}",
            "⚠️  Warning: Some features have no linked code"
                .yellow()
                .bold()
        );
        println!(
            "{}",
            "   Add @implements annotations to link code to features:".dimmed()
        );
        for id in &unlinked_features {
            println!("     // @implements: {}", id);
        }
    }
}

/// Format an assertion for display
fn format_assertion(assertion: &Assertion) -> String {
    match assertion {
        Assertion::Status(code) => format!("status: {}", code),
        Assertion::Constraint { name, check } => {
            format!("{} (Constraint: {})", format_assertion(check), name)
        }
        Assertion::StatusClass(class) => format!("status {}xx", class),
        Assertion::BodyIsEmpty => "body is empty".to_string(),
        Assertion::BodyIsNotEmpty => "body is not empty".to_string(),
        Assertion::BodyIsJson => "response is valid JSON".to_string(),
        Assertion::ResponseTimeUnder(limit) => format!("response time < {}", limit),
        Assertion::StartsWith(s) => format!("starts with \"{}\"", s),
        Assertion::EndsWith(s) => format!("ends with \"{}\"", s),
        Assertion::AtLeast(n) => format!("is at least {}", n),
        Assertion::AtMost(n) => format!("is at most {}", n),
        Assertion::BodyContains(text) => format!("body contains \"{}\"", text),
        Assertion::BodyNotContains(text) => format!("body not contains \"{}\"", text),
        Assertion::BodyMatches(pattern) => format!("body matches \"{}\"", pattern),
        Assertion::HeaderContains(name, value) => {
            format!("header \"{}\" contains \"{}\"", name, value)
        }
        Assertion::HeaderExists(name) => format!("header \"{}\" exists", name),
        Assertion::HeaderEquals(name, value) => {
            format!("header \"{}\" equals \"{}\"", name, value)
        }
        Assertion::JsonPathExists(path) => format!("json path \"{}\" exists", path),
        Assertion::JsonPathEquals(path, value) => {
            format!("json path \"{}\" == \"{}\"", path, value)
        }
        Assertion::RedirectsTo(path) => format!("redirects to \"{}\"", path),
        // CLI assertions
        Assertion::CliRun(cmd, args) => format!("run {} {}", cmd, args.join(" ")),
        Assertion::CliExitCode(code) => {
            if *code == 0 {
                "exits successfully".to_string()
            } else {
                format!("exit code {}", code)
            }
        }
        Assertion::CliOutputContains(text) => format!("output contains \"{}\"", text),
        Assertion::CliOutputNotContains(text) => format!("output not contains \"{}\"", text),
        Assertion::CliErrorContains(text) => format!("stderr contains \"{}\"", text),
        // Code quality assertions
        Assertion::CodeQualityPassed => "code is valid".to_string(),
        Assertion::CodeQualityNoErrors => "no syntax errors".to_string(),
        Assertion::CodeQualityNoWarnings => "no lint warnings".to_string(),
        Assertion::CodeQualityErrorCount(count) => format!("error count is {}", count),
        // Unit test assertions
        Assertion::ResultEquals(value) => format!("result equals {}", value),
        Assertion::NativeAssertions => "native assertions pass".to_string(),
        Assertion::IsLowercase => "is lowercase".to_string(),
        Assertion::IsNonEmpty => "is non-empty".to_string(),
        Assertion::UsesOnlyChars(chars) => format!("uses only [{}]", chars),
        Assertion::DoesNotStartWith(s) => format!("does not start with \"{}\"", s),
        Assertion::DoesNotEndWith(s) => format!("does not end with \"{}\"", s),
        Assertion::DoesNotContain(s) => format!("does not contain \"{}\"", s),
        Assertion::LengthAtMost(n) => format!("length at most {}", n),
        Assertion::EndsWithEllipsisOrOriginal => "ends with ellipsis or original".to_string(),
        // Property-based assertions
        Assertion::PropertyDeterministic => "property: deterministic".to_string(),
        Assertion::PropertyIdempotent => "property: idempotent".to_string(),
    }
}

/// Find the intent file for a given NTNT file
/// Looks for `<name>.intent`, `<name>.tnt.intent`, or `intent.yaml` in the same directory.
pub fn find_intent_file(ntnt_path: &Path) -> Option<std::path::PathBuf> {
    let parent = ntnt_path.parent()?;
    let stem = ntnt_path.file_stem()?.to_string_lossy();

    // Try <name>.intent
    let intent_path = parent.join(format!("{}.intent", stem));
    if intent_path.exists() {
        return Some(intent_path);
    }

    // Try <name>.tnt.intent
    let intent_path = parent.join(format!("{}.tnt.intent", stem));
    if intent_path.exists() {
        return Some(intent_path);
    }

    // Try intent.yaml in same directory
    let intent_path = parent.join("intent.yaml");
    if intent_path.exists() {
        return Some(intent_path);
    }

    None
}

// ============================================================================
// INTENT LINT (static glossary/scenario validation, DD-063 Rec 4b)
// ============================================================================

/// A single finding from `ntnt intent lint`
#[derive(Debug, Clone, Serialize)]
pub struct IntentLintFinding {
    /// Diagnostic category, e.g. unresolved_term, cycle, mixed_http_journey.
    pub kind: String,
    /// Feature the finding belongs to (empty for glossary-wide findings)
    pub feature: String,
    /// Scenario the finding belongs to (empty for glossary-wide findings)
    pub scenario: String,
    /// The offending text (outcome, when-clause, or glossary term)
    pub text: String,
    /// Near-miss vocabulary patterns, best first (empty array when none)
    pub suggestions: Vec<String>,
    /// Human-readable explanation
    pub detail: String,
}

/// Report from statically validating an intent file's glossary and scenarios
#[derive(Debug, Serialize)]
pub struct IntentLintReport {
    /// Unresolved terms/when-clauses and cycles — these make `intent check`
    /// unable to execute the affected scenarios
    pub errors: Vec<IntentLintFinding>,
    /// Orphan glossary entries and other non-blocking findings
    pub warnings: Vec<IntentLintFinding>,
    pub terms_checked: usize,
    pub scenarios_checked: usize,
}

/// Statically resolve every scenario when-clause and outcome against the
/// glossary + standard vocabulary without executing any primitives, scan the
/// glossary for definition cycles, and report unused glossary entries.
///
/// Outcome resolution deliberately mirrors the execution fallback chain in
/// `resolve_scenario_with_base_dir` (component reference → IAL vocabulary →
/// direct pattern) — if that chain changes, update this to match, or lint
/// will drift from what `intent check` actually executes.
pub fn lint_intent_file(intent: &IntentFile) -> IntentLintReport {
    let glossary = intent.glossary.clone().unwrap_or_default();
    let vocab = glossary.to_ial_vocabulary_full(&intent.components, &intent.invariants);

    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut scenarios_checked = 0;
    if intent.has_journeys() && requires_http(intent) {
        errors.push(IntentLintFinding {
            kind: "mixed_http_journey".into(),
            feature: String::new(),
            scenario: String::new(),
            text: "Journey and ordinary HTTP cases".into(),
            suggestions: vec![],
            detail: MIXED_HTTP_JOURNEY.into(),
        });
    }

    for feature in &intent.features {
        for scenario in &feature.scenarios {
            scenarios_checked += 1;
            if scenario.journey.is_some() {
                continue;
            }

            // A scenario with no outcomes asserts nothing and passes
            // vacuously in intent check — usually a parse or authoring
            // mistake (this exact shape was how the invariant state-leak
            // bug hid: swallowed outcome lines left green scenarios)
            if scenario.outcomes.is_empty() {
                warnings.push(IntentLintFinding {
                    kind: "vacuous_scenario".to_string(),
                    feature: feature.name.clone(),
                    scenario: scenario.name.clone(),
                    text: scenario.when_clause.clone(),
                    suggestions: Vec::new(),
                    detail: "scenario has no outcome (→) lines — it verifies nothing and will pass vacuously".to_string(),
                });
            }

            if glossary
                .resolve_when_clause(&scenario.when_clause)
                .is_none()
            {
                errors.push(IntentLintFinding {
                    kind: "unresolved_when".to_string(),
                    feature: feature.name.clone(),
                    scenario: scenario.name.clone(),
                    text: scenario.when_clause.clone(),
                    suggestions: crate::ial::resolve::suggest_similar_terms(
                        &Glossary::convert_params_to_ial(&scenario.when_clause),
                        &vocab,
                    ),
                    detail: "when-clause matches no known action pattern".to_string(),
                });
            }

            // Given-clauses are skipped: execution treats them as descriptive

            for outcome in &scenario.outcomes {
                // Mirror the execution fallback chain
                if glossary
                    .resolve_component_reference(outcome, &intent.components)
                    .is_some()
                {
                    continue;
                }
                if !glossary
                    .resolve_outcomes_with_context(outcome, &intent.components, &intent.invariants)
                    .is_empty()
                {
                    continue;
                }

                // Unresolvable at execution time — classify via the IAL
                // resolver (cycle vs unknown term, with suggestions)
                let ial_outcome = Glossary::convert_params_to_ial(outcome);
                let err = match crate::ial::resolve(&Term::new(&ial_outcome), &vocab) {
                    Err(e) => e,
                    // Resolvable as raw IAL but not through the execution
                    // chain — still report, without classification detail
                    Ok(_) => {
                        errors.push(IntentLintFinding {
                            kind: "unresolved_term".to_string(),
                            feature: feature.name.clone(),
                            scenario: scenario.name.clone(),
                            text: outcome.clone(),
                            suggestions: Vec::new(),
                            detail: "outcome does not resolve to executable assertions".to_string(),
                        });
                        continue;
                    }
                };
                match err.kind {
                    crate::ial::ResolveErrorKind::Cycle => errors.push(IntentLintFinding {
                        kind: "cycle".to_string(),
                        feature: feature.name.clone(),
                        scenario: scenario.name.clone(),
                        text: outcome.clone(),
                        suggestions: Vec::new(),
                        detail: err.message,
                    }),
                    _ => errors.push(IntentLintFinding {
                        kind: "unresolved_term".to_string(),
                        feature: feature.name.clone(),
                        scenario: scenario.name.clone(),
                        text: outcome.clone(),
                        suggestions: err.suggestions,
                        detail: "term not found in glossary or standard vocabulary".to_string(),
                    }),
                }
            }
        }
    }

    for constraint in &intent.constraints {
        let finding = |kind: &str, detail: String| IntentLintFinding {
            kind: kind.to_string(),
            feature: "Constraint".to_string(),
            scenario: constraint.name.clone(),
            text: constraint.name.clone(),
            suggestions: Vec::new(),
            detail,
        };
        if let Some(problem) = &constraint.problem {
            errors.push(finding("constraint", problem.clone()));
        } else if constraint.assertions.is_empty() {
            warnings.push(finding(
                "vacuous_constraint",
                "constraint has no outcome (→) lines, so it checks nothing".to_string(),
            ));
        }
    }

    // Component scenarios pass vacuously without outcomes for the same
    // reason feature scenarios do — warn symmetrically
    for component in &intent.components {
        for scenario in &component.scenarios {
            scenarios_checked += 1;
            if scenario.outcomes.is_empty() {
                warnings.push(IntentLintFinding {
                    kind: "vacuous_scenario".to_string(),
                    feature: component.name.clone(),
                    scenario: scenario.name.clone(),
                    text: scenario.when_clause.clone(),
                    suggestions: Vec::new(),
                    detail: "scenario has no outcome (→) lines — it verifies nothing and will pass vacuously".to_string(),
                });
            }
        }
    }

    // Glossary-wide cycle scan: catches cycles in entries no scenario touches.
    // Substitute dummy values for {param} placeholders so patterns resolve.
    // Dedup on the set of participating terms, not the path message —
    // scanning "a" and "b" yields "a → b → a" and "b → a → b" for the SAME
    // cycle, so message keys would report each cycle once per participant.
    fn cycle_identity(message: &str) -> String {
        let mut nodes: Vec<String> = message
            .lines()
            .find(|l| l.contains(" → "))
            .map(|l| {
                l.split(" → ")
                    .map(|n| Glossary::normalize_for_cycle(n.trim()))
                    .collect()
            })
            .unwrap_or_default();
        nodes.sort();
        nodes.dedup();
        nodes.join(" | ")
    }

    // Cycles already reported through a scenario outcome count as seen
    let mut seen_cycles: HashSet<String> = errors
        .iter()
        .filter(|f| f.kind == "cycle")
        .map(|f| cycle_identity(&f.detail))
        .collect();
    let param_re = regex::Regex::new(r"\{[^}]+\}").unwrap();
    for term in glossary.terms.values() {
        let ial_term = Glossary::convert_params_to_ial(&term.term);
        let dummy = param_re.replace_all(&ial_term, "\"x\"").to_string();
        if let Err(e) = crate::ial::resolve(&Term::new(&dummy), &vocab) {
            if e.kind == crate::ial::ResolveErrorKind::Cycle
                && seen_cycles.insert(cycle_identity(&e.message))
            {
                errors.push(IntentLintFinding {
                    kind: "cycle".to_string(),
                    feature: String::new(),
                    scenario: String::new(),
                    text: term.term.clone(),
                    suggestions: Vec::new(),
                    detail: e.message,
                });
            }
        }
    }

    // Orphan detection: a glossary term is used if any scenario clause,
    // other term's meaning part, component behavior, or invariant assertion
    // matches its pattern (via the same matcher execution uses) or contains
    // it as a phrase.
    let mut usage_corpus: Vec<String> = Vec::new();
    for feature in &intent.features {
        for scenario in &feature.scenarios {
            usage_corpus.push(scenario.when_clause.clone());
            if let Some(given) = &scenario.given_clause {
                usage_corpus.push(given.clone());
            }
            for outcome in &scenario.outcomes {
                usage_corpus.push(outcome.clone());
            }
        }
    }
    for component in &intent.components {
        usage_corpus.extend(component.inherent_behavior.iter().cloned());
        // Component scenarios use glossary terms exactly like feature ones
        for scenario in &component.scenarios {
            usage_corpus.push(scenario.when_clause.clone());
            if let Some(given) = &scenario.given_clause {
                usage_corpus.push(given.clone());
            }
            usage_corpus.extend(scenario.outcomes.iter().cloned());
        }
    }
    for invariant in &intent.invariants {
        usage_corpus.extend(invariant.assertions.iter().cloned());
    }
    for constraint in &intent.constraints {
        usage_corpus.extend(constraint.assertions.iter().cloned());
    }

    for (key, term) in &glossary.terms {
        // Meaning parts of OTHER terms also count as usage
        let other_meanings: Vec<String> = glossary
            .terms
            .iter()
            .filter(|(k, _)| *k != key)
            .flat_map(|(_, t)| t.meaning.split(','))
            .map(|part| part.trim().to_string())
            .collect();

        let term_lower = term.term.to_lowercase();
        let used = usage_corpus
            .iter()
            .chain(other_meanings.iter())
            .any(|usage| {
                glossary.match_term_pattern(usage, &term.term).is_some()
                    || usage.to_lowercase().contains(&term_lower)
            });

        if !used {
            warnings.push(IntentLintFinding {
                kind: "orphan_term".to_string(),
                feature: String::new(),
                scenario: String::new(),
                text: term.term.clone(),
                suggestions: Vec::new(),
                detail:
                    "glossary term is never used by a scenario, component, invariant, or other term"
                        .to_string(),
            });
        }
    }

    IntentLintReport {
        errors,
        warnings,
        terms_checked: glossary.terms.len(),
        scenarios_checked,
    }
}

/// Resolve both .intent and .tnt paths from either extension
///
/// This function accepts either a .tnt or .intent file and resolves both paths.
/// Returns (intent_path, tnt_path) where:
/// - intent_path is always the .intent file (if found)
/// - tnt_path is always the .tnt file (if found)
///
/// This allows commands like `ntnt intent check` and `ntnt intent coverage`
/// to work consistently with either file extension.
pub fn resolve_intent_tnt_pair(
    input_path: &Path,
) -> (Option<std::path::PathBuf>, Option<std::path::PathBuf>) {
    let parent = match input_path.parent() {
        Some(p) => p,
        None => return (None, None),
    };

    let ext = input_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let stem = match input_path.file_stem() {
        Some(s) => s.to_string_lossy().to_string(),
        None => return (None, None),
    };

    let (intent_path, tnt_path) = if ext == "tnt" {
        // Input is .tnt, look for .intent
        let intent = parent.join(format!("{}.intent", stem));
        let tnt = input_path.to_path_buf();
        (intent, tnt)
    } else if ext == "intent" {
        // Input is .intent, look for .tnt
        let intent = input_path.to_path_buf();
        let tnt = parent.join(format!("{}.tnt", stem));
        (intent, tnt)
    } else {
        // Unknown extension, try both
        let intent = parent.join(format!("{}.intent", stem));
        let tnt = parent.join(format!("{}.tnt", stem));
        (intent, tnt)
    };

    let intent_exists = intent_path.exists();
    let tnt_exists = tnt_path.exists();

    (
        if intent_exists {
            Some(intent_path)
        } else {
            None
        },
        if tnt_exists { Some(tnt_path) } else { None },
    )
}

/// Parse annotations from NTNT source code
///
/// Looks for comments like:
/// - `// @implements: feature.site_selection`
/// - `// @supports: constraint.valid_email`
/// - `// @utility`
/// - `// @internal`
/// - `// @infrastructure`
pub fn parse_annotations(source: &str, file_path: &str) -> Vec<Annotation> {
    let mut annotations = Vec::new();
    let lines: Vec<&str> = source.lines().collect();

    for (line_num, line) in lines.iter().enumerate() {
        let trimmed = line.trim();

        // Look for annotation comments
        if trimmed.starts_with("// @") {
            let annotation_str = trimmed.trim_start_matches("// @");

            // Look ahead to find the next function declaration
            let mut function_name: Option<String> = None;
            for future_line in lines.iter().skip(line_num + 1) {
                let future_trimmed = future_line.trim();
                // Skip empty lines, comments
                if future_trimmed.is_empty() || future_trimmed.starts_with("//") {
                    continue;
                }
                // Found a function declaration
                if future_trimmed.starts_with("fn ") {
                    let rest = future_trimmed.trim_start_matches("fn ");
                    if let Some(paren_idx) = rest.find('(') {
                        function_name = Some(rest[..paren_idx].trim().to_string());
                    }
                }
                // Stop looking after first non-comment/empty line
                break;
            }

            if let Some(ann) =
                parse_single_annotation(annotation_str, file_path, line_num + 1, &function_name)
            {
                annotations.push(ann);
            }
        }
    }

    annotations
}

/// Parse a single annotation from its string content
fn parse_single_annotation(
    annotation_str: &str,
    file_path: &str,
    line: usize,
    function_name: &Option<String>,
) -> Option<Annotation> {
    // @implements: feature.X
    if annotation_str.starts_with("implements:") {
        let id = annotation_str
            .trim_start_matches("implements:")
            .trim()
            .to_string();
        return Some(Annotation {
            kind: AnnotationKind::Implements,
            id,
            file: file_path.to_string(),
            line,
            function_name: function_name.clone(),
        });
    }

    // @supports: constraint.X
    if annotation_str.starts_with("supports:") {
        let id = annotation_str
            .trim_start_matches("supports:")
            .trim()
            .to_string();
        return Some(Annotation {
            kind: AnnotationKind::Supports,
            id,
            file: file_path.to_string(),
            line,
            function_name: function_name.clone(),
        });
    }

    // @utility
    if annotation_str == "utility" || annotation_str.starts_with("utility ") {
        return Some(Annotation {
            kind: AnnotationKind::Utility,
            id: String::new(),
            file: file_path.to_string(),
            line,
            function_name: function_name.clone(),
        });
    }

    // @internal
    if annotation_str == "internal" || annotation_str.starts_with("internal ") {
        return Some(Annotation {
            kind: AnnotationKind::Internal,
            id: String::new(),
            file: file_path.to_string(),
            line,
            function_name: function_name.clone(),
        });
    }

    // @infrastructure
    if annotation_str == "infrastructure" || annotation_str.starts_with("infrastructure ") {
        return Some(Annotation {
            kind: AnnotationKind::Infrastructure,
            id: String::new(),
            file: file_path.to_string(),
            line,
            function_name: function_name.clone(),
        });
    }

    None
}

/// Generate a coverage report for an intent file against source files
pub fn generate_coverage_report(
    intent: &IntentFile,
    source_files: &[(String, String)], // (path, content)
) -> CoverageReport {
    // Parse all annotations from all source files
    let mut all_annotations: Vec<Annotation> = Vec::new();
    let mut file_paths: Vec<String> = Vec::new();

    for (path, content) in source_files {
        let annotations = parse_annotations(content, path);
        all_annotations.extend(annotations);
        file_paths.push(path.clone());
    }

    // Build coverage for each feature
    let mut features: Vec<FeatureCoverage> = Vec::new();
    let mut covered_count = 0;

    for feature in &intent.features {
        let feature_id = feature.id.clone().unwrap_or_else(|| {
            // Generate ID from name if not specified
            feature.name.to_lowercase().replace(' ', "_")
        });

        // Find all annotations that implement this feature
        let implementations: Vec<Annotation> = all_annotations
            .iter()
            .filter(|a| {
                a.kind == AnnotationKind::Implements
                    && (a.id == feature_id || a.id == format!("feature.{}", feature_id))
            })
            .cloned()
            .collect();

        let covered = !implementations.is_empty();
        if covered {
            covered_count += 1;
        }

        features.push(FeatureCoverage {
            feature_id,
            feature_name: feature.name.clone(),
            covered,
            implementations,
        });
    }

    let total = intent.features.len();
    let coverage_percent = if total > 0 {
        (covered_count as f64 / total as f64) * 100.0
    } else {
        0.0
    };

    CoverageReport {
        intent_file: intent.source_path.clone(),
        source_files: file_paths,
        features,
        total_features: total,
        covered_features: covered_count,
        coverage_percent,
    }
}

/// Print coverage report
pub fn print_coverage_report(report: &CoverageReport) {
    println!();
    println!("{}", "=== Intent Coverage Report ===".cyan().bold());
    println!();
    println!("Intent: {}", report.intent_file.green());
    println!("Source files: {}", report.source_files.len());
    println!();

    for fc in &report.features {
        let status = if fc.covered {
            "✓".green()
        } else {
            "✗".red()
        };

        println!(
            "{} {} ({})",
            status,
            fc.feature_name.bold(),
            fc.feature_id.dimmed()
        );

        if fc.covered {
            for ann in &fc.implementations {
                let func_info = ann
                    .function_name
                    .as_ref()
                    .map(|f| format!(" in fn {}", f))
                    .unwrap_or_default();
                println!(
                    "    {} {}:{}{}",
                    "└─".dimmed(),
                    ann.file,
                    ann.line,
                    func_info.dimmed()
                );
            }
        } else {
            println!(
                "    {} {}",
                "└─".dimmed(),
                "No implementation found".yellow()
            );
        }
    }

    println!();

    // Summary bar
    let bar_width = 30;
    let filled = (report.coverage_percent / 100.0 * bar_width as f64) as usize;
    let empty = bar_width - filled;
    let bar = format!("[{}{}]", "█".repeat(filled), "░".repeat(empty));

    let summary = format!(
        "{} {:.1}% coverage ({}/{} features)",
        bar, report.coverage_percent, report.covered_features, report.total_features
    );

    if report.coverage_percent >= 80.0 {
        println!("{}", summary.green().bold());
    } else if report.coverage_percent >= 50.0 {
        println!("{}", summary.yellow().bold());
    } else {
        println!("{}", summary.red().bold());
    }
}

/// Generate initial code scaffolding from an intent file
pub fn generate_scaffolding(intent: &IntentFile) -> String {
    let mut output = String::new();

    output.push_str("// Auto-generated from intent file\n");
    output.push_str(&format!("// Intent: {}\n", intent.source_path));
    output.push_str("// \n");
    output.push_str("// TODO: Implement the features defined in the intent file\n\n");

    output.push_str("import { html, json, text, status } from \"std/http/server\"\n\n");

    // A route can be used by several features, but has one handler.
    let cases = scaffolding_cases(intent);
    let names = handler_names(&cases);
    let mut seen_routes = HashSet::new();

    // The handler names every feature that uses its route.
    let mut implements: HashMap<String, Vec<String>> = HashMap::new();
    for (feature, cases) in intent.features.iter().zip(&cases) {
        let id = feature
            .id
            .clone()
            .unwrap_or_else(|| feature.name.to_lowercase().replace(' ', "_"));
        for test in cases {
            let ids = implements
                .entry(format!("{} {}", test.method, test.path))
                .or_default();
            if !ids.contains(&id) {
                ids.push(id.clone());
            }
        }
    }

    // Generate stubs for each feature
    for (feature, cases) in intent.features.iter().zip(&cases) {
        // Add feature comment block
        output.push_str(
            "// =============================================================================\n",
        );
        output.push_str(&format!("// Feature: {}\n", feature.name));
        if let Some(ref desc) = feature.description {
            output.push_str(&format!("// {}\n", desc));
        }
        output.push_str(
            "// =============================================================================\n\n",
        );

        // Generate handler for each test's route
        for test in cases {
            let route_key = format!("{} {}", test.method, test.path);
            if seen_routes.contains(&route_key) {
                continue;
            }
            let fn_name = &names[&route_key];
            for id in &implements[&route_key] {
                output.push_str(&format!("// @implements: {id}\n"));
            }
            seen_routes.insert(route_key);

            output.push_str(&format!("fn {}(req) {{\n", fn_name));
            output.push_str("    // TODO: Implement this handler\n");

            // Add hints from assertions
            output.push_str("    // Expected:\n");
            for assertion in &test.assertions {
                match assertion {
                    Assertion::Status(code) => {
                        output.push_str(&format!("    //   - Return status {}\n", code));
                    }
                    Assertion::StatusClass(_)
                    | Assertion::BodyIsEmpty
                    | Assertion::BodyIsNotEmpty
                    | Assertion::BodyIsJson
                    | Assertion::ResponseTimeUnder(_)
                    | Assertion::Constraint { .. } => {
                        output.push_str(&format!("    //   - {}\n", format_assertion(assertion)));
                    }
                    Assertion::BodyContains(text) => {
                        output.push_str(&format!("    //   - Body should contain: \"{}\"\n", text));
                    }
                    Assertion::BodyNotContains(text) => {
                        output.push_str(&format!(
                            "    //   - Body should NOT contain: \"{}\"\n",
                            text
                        ));
                    }
                    Assertion::BodyMatches(pattern) => {
                        output
                            .push_str(&format!("    //   - Body should match: r\"{}\"\n", pattern));
                    }
                    Assertion::HeaderContains(name, value) => {
                        output.push_str(&format!(
                            "    //   - Header \"{}\" should contain: \"{}\"\n",
                            name, value
                        ));
                    }
                    Assertion::HeaderExists(name) => {
                        output.push_str(&format!("    //   - Header \"{}\" should exist\n", name));
                    }
                    Assertion::HeaderEquals(name, value) => {
                        output.push_str(&format!(
                            "    //   - Header \"{}\" should equal: \"{}\"\n",
                            name, value
                        ));
                    }
                    Assertion::JsonPathExists(path) => {
                        output.push_str(&format!(
                            "    //   - JSON response should have \"{}\" field\n",
                            path
                        ));
                    }
                    Assertion::JsonPathEquals(path, value) => {
                        output.push_str(&format!(
                            "    //   - JSON \"{}\" should equal \"{}\"\n",
                            path, value
                        ));
                    }
                    Assertion::RedirectsTo(path) => {
                        output.push_str(&format!("    //   - Should redirect to \"{}\"\n", path));
                    }
                    // CLI assertions are not applicable for HTTP handlers
                    Assertion::CliRun(_, _)
                    | Assertion::CliExitCode(_)
                    | Assertion::CliOutputContains(_)
                    | Assertion::CliOutputNotContains(_)
                    | Assertion::CliErrorContains(_) => {
                        // Skip CLI assertions in HTTP handler generation
                    }
                    // Code quality assertions are not applicable for HTTP handlers
                    Assertion::CodeQualityPassed
                    | Assertion::CodeQualityNoErrors
                    | Assertion::CodeQualityNoWarnings
                    | Assertion::CodeQualityErrorCount(_) => {
                        // Skip code quality assertions in HTTP handler generation
                    }
                    // Unit test assertions are not applicable for HTTP handlers
                    Assertion::NativeAssertions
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
                    | Assertion::PropertyIdempotent => {
                        // Skip unit test assertions in HTTP handler generation
                    }
                }
            }

            output.push_str("    return text(\"Not implemented\")\n");
            output.push_str("}\n\n");
        }
    }

    // Generate route registrations
    output.push_str(
        "// =============================================================================\n",
    );
    output.push_str("// Routes\n");
    output.push_str(
        "// =============================================================================\n\n",
    );

    let mut seen_routes: std::collections::HashSet<String> = std::collections::HashSet::new();

    for cases in &cases {
        for test in cases {
            let route_key = format!("{} {}", test.method, test.path);
            if seen_routes.contains(&route_key) {
                continue;
            }
            let fn_name = &names[&route_key];
            seen_routes.insert(route_key);
            let method_fn = test.method.to_lowercase();

            // Use raw string for paths with parameters
            let path_str = if test.path.contains('{') {
                format!("r\"{}\"", test.path)
            } else {
                format!("\"{}\"", test.path)
            };

            output.push_str(&format!("{}({}, {})\n", method_fn, path_str, fn_name));
        }
    }

    output.push_str("\nlisten(8080)\n");

    output
}

/// The HTTP cases of each feature: its `test:` blocks and its scenarios.
fn scaffolding_cases(intent: &IntentFile) -> Vec<Vec<TestCase>> {
    let glossary = intent.glossary.clone().unwrap_or_default();
    let cases = |feature: &Feature| {
        let scenarios = feature.scenarios.iter().filter_map(|scenario| {
            let (test, _, _) = glossary.resolve_scenario_with_base_dir(
                scenario,
                &intent.components,
                &intent.invariants,
                None,
            )?;
            Some(test)
        });
        let mut cases: Vec<_> = feature.tests.iter().cloned().chain(scenarios).collect();
        cases.retain(constraint::is_http);
        for case in &mut cases {
            // The route has no query string.
            let path = case.path.split(['?', '#']).next().unwrap_or_default();
            case.path = path.to_string();
        }
        cases
    };
    intent.features.iter().map(cases).collect()
}

/// One handler name for each route. `/Users` and `/users` are two routes, and
/// their words give the same name.
fn handler_names(cases: &[Vec<TestCase>]) -> HashMap<String, String> {
    let (mut names, mut taken) = (HashMap::new(), HashSet::new());
    for test in cases.iter().flatten() {
        names
            .entry(format!("{} {}", test.method, test.path))
            .or_insert_with(|| {
                let first = generate_function_name(&test.path, &test.method);
                let mut name = first.clone();
                let mut number = 2;
                while !taken.insert(name.clone()) {
                    name = format!("{first}_{number}");
                    number += 1;
                }
                name
            });
    }
    names
}

/// A name for the handler of a route. The ending keeps `/status` apart from
/// the imported `status`.
fn generate_function_name(path: &str, method: &str) -> String {
    let words: Vec<_> = path
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let base = match words.join("_") {
        name if name.is_empty() => "index".to_string(),
        name if name.starts_with(|c: char| c.is_ascii_digit()) => format!("page_{name}"),
        name => name.to_lowercase(),
    };
    match method {
        "GET" => format!("{base}_page"),
        _ => format!("{base}_{}", method.to_lowercase()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invariants_before_features_do_not_swallow_feature_lines() {
        // Regression: a pending invariant used to stay active across a
        // Feature: declaration, eating the feature's `id:` and the
        // scenarios' `→` outcomes — corrupting both and making scenarios
        // pass vacuously (DD-063 Rec 5)
        let content = r#"
## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the slug is url-safe | check: invariant.url_slug |

---

Invariant: URL Slug
  id: invariant.url_slug

  Assertions:
    → uses only [a-z0-9-]
    → is lowercase

---

Feature: Slugs
  id: feature.slugs

  Scenario: Simple title
    When a user visits /posts
    → the slug is url-safe
"#;
        let intent = IntentFile::parse_content(content, "test.intent".to_string()).unwrap();

        // The invariant is intact: right id, exactly its own assertions
        assert_eq!(intent.invariants.len(), 1);
        assert_eq!(intent.invariants[0].id, "invariant.url_slug");
        assert_eq!(
            intent.invariants[0].assertions,
            vec![
                "uses only [a-z0-9-]".to_string(),
                "is lowercase".to_string()
            ]
        );

        // The feature keeps its id and the scenario keeps its outcome
        assert_eq!(intent.features.len(), 1);
        assert_eq!(intent.features[0].id.as_deref(), Some("feature.slugs"));
        let scenario = &intent.features[0].scenarios[0];
        assert_eq!(scenario.outcomes, vec!["the slug is url-safe".to_string()]);
    }

    #[test]
    fn invariant_before_component_is_saved_not_dropped() {
        let content = r#"
Invariant: URL Slug
  id: invariant.url_slug

  Assertions:
    → is lowercase

Component: Error Popup
  id: component.error_popup
  Inherent Behavior:
    → status 200
"#;
        let intent = IntentFile::parse_content(content, "test.intent".to_string()).unwrap();
        assert_eq!(intent.invariants.len(), 1);
        assert_eq!(intent.invariants[0].id, "invariant.url_slug");
        assert_eq!(intent.components.len(), 1);
    }

    #[test]
    fn invariant_outcomes_resolve_to_executable_assertions() {
        // End-to-end resolution: check: invariant.id expands through the
        // vocabulary into concrete unit-test assertions
        let content = r#"
## Glossary

| Term | Means |
|------|-------|
| the slug is url-safe | check: invariant.url_slug |

---

Invariant: URL Slug
  id: invariant.url_slug

  Assertions:
    → uses only [a-z0-9-]
    → is lowercase
    → is non-empty
"#;
        let intent = IntentFile::parse_content(content, "test.intent".to_string()).unwrap();
        let glossary = intent.glossary.clone().unwrap();
        let assertions = glossary.resolve_outcomes_with_context(
            "the slug is url-safe",
            &intent.components,
            &intent.invariants,
        );
        assert_eq!(
            assertions.len(),
            3,
            "all three invariant assertions should resolve: {assertions:?}"
        );
    }

    #[test]
    fn test_parse_simple_intent() {
        let content = r#"
Feature: Site Selection
  id: feature.site_selection
  description: "Users can select sites"
  test:
    - request: GET /
      assert:
        - status: 200
        - body contains "Bear Lake"
"#;

        let intent = IntentFile::parse_content(content, "test.intent".to_string()).unwrap();
        assert_eq!(intent.features.len(), 1);

        let feature = &intent.features[0];
        assert_eq!(feature.name, "Site Selection");
        assert_eq!(feature.id, Some("feature.site_selection".to_string()));
        assert_eq!(feature.tests.len(), 1);

        let test = &feature.tests[0];
        assert_eq!(test.method, "GET");
        assert_eq!(test.path, "/");
        assert_eq!(test.assertions.len(), 2);
    }

    #[test]
    fn test_parse_assertions() {
        assert!(matches!(
            IntentFile::parse_assertion("status: 200"),
            Some(Assertion::Status(200))
        ));

        assert!(matches!(
            IntentFile::parse_assertion("body contains \"test\""),
            Some(Assertion::BodyContains(s)) if s == "test"
        ));

        assert!(matches!(
            IntentFile::parse_assertion("body not contains \"error\""),
            Some(Assertion::BodyNotContains(s)) if s == "error"
        ));

        assert!(matches!(
            IntentFile::parse_assertion("body matches r\"\\d+\""),
            Some(Assertion::BodyMatches(s)) if s == "\\d+"
        ));
    }

    #[test]
    fn test_multiple_features() {
        let content = r#"
Feature: Home Page
  test:
    - request: GET /
      assert:
        - status: 200

Feature: API
  test:
    - request: GET /api/status
      assert:
        - status: 200
"#;

        let intent = IntentFile::parse_content(content, "test.intent".to_string()).unwrap();
        assert_eq!(intent.features.len(), 2);
        assert_eq!(intent.features[0].name, "Home Page");
        assert_eq!(intent.features[1].name, "API");
    }

    #[test]
    fn test_header_exists_and_equals_resolve_via_glossary_and_direct_forms() {
        let content = r#"## Glossary

| Term | Means |
|------|-------|
| a visitor opens {path} | GET {path} |

---

Feature: Redirect
  id: feature.redirect

  Scenario: Redirect
    When a visitor opens /
    → header location exists
"#;
        let intent = IntentFile::parse_content(content, "test.intent".to_string()).unwrap();
        let glossary = intent.glossary.clone().unwrap();
        let resolve = |text: &str| {
            glossary.resolve_outcomes_with_context(text, &intent.components, &intent.invariants)
        };
        let exists = Assertion::HeaderExists("location".to_string());
        let equals = Assertion::HeaderEquals("location".to_string(), "/login".to_string());
        for (text, expected) in [
            ("header location exists", &exists),
            ("header \"location\" exists", &exists),
            ("header location equals /login", &equals),
            ("header \"location\" equals \"/login\"", &equals),
        ] {
            let got = resolve(text);
            assert_eq!(got.len(), 1, "{text}: {got:?}");
            assert_eq!(format!("{:?}", got[0]), format!("{:?}", expected), "{text}");
        }
        assert_eq!(
            format!(
                "{:?}",
                IntentFile::parse_assertion("header \"Location\" equals \"/login\"")
            ),
            format!(
                "{:?}",
                Some(Assertion::HeaderEquals(
                    "Location".to_string(),
                    "/login".to_string()
                ))
            )
        );
        assert_eq!(
            format!(
                "{:?}",
                IntentFile::parse_assertion("header 'Location' exists")
            ),
            format!(
                "{:?}",
                Some(Assertion::HeaderExists("Location".to_string()))
            )
        );
        // The standard-vocabulary primitive path must itself produce the
        // assertion (not only the direct-text fallback).
        let vocab = glossary.to_ial_vocabulary_full(&intent.components, &intent.invariants);
        for (text, expected) in [
            ("header location exists", &exists),
            ("header \"location\" exists", &exists),
            ("header location equals /login", &equals),
            ("header \"location\" equals \"/login\"", &equals),
        ] {
            let (params, definition) = vocab.lookup(text).expect(text);
            let ial::Definition::Primitive(primitive) = definition else {
                panic!("{text} should resolve to a primitive");
            };
            let got = glossary.primitive_to_assertion(primitive, &params);
            assert_eq!(
                format!("{got:?}"),
                format!("{:?}", Some(expected)),
                "{text}"
            );
        }
        assert!(parse_header_assertion_text("header location equals").is_none());
        assert!(parse_header_assertion_text("header location exists now").is_none());
    }

    #[test]
    fn test_assertion_to_ial_term() {
        // Test conversion from Assertion to IAL term text
        let a = Assertion::Status(200);
        assert_eq!(a.to_ial_term(), "status: 200");

        let a = Assertion::BodyContains("hello".to_string());
        assert_eq!(a.to_ial_term(), "body contains \"hello\"");

        let a = Assertion::BodyNotContains("error".to_string());
        assert_eq!(a.to_ial_term(), "body not contains \"error\"");

        let a = Assertion::HeaderContains("Content-Type".to_string(), "text/html".to_string());
        assert_eq!(
            a.to_ial_term(),
            "header \"Content-Type\" contains \"text/html\""
        );

        let a = Assertion::RedirectsTo("/dashboard".to_string());
        assert_eq!(a.to_ial_term(), "redirects to \"/dashboard\"");
    }

    #[test]
    fn test_run_assertions_ial_basic() {
        // Test running assertions through the IAL engine
        let vocab = standard_vocabulary();
        let assertions = vec![
            Assertion::Status(200),
            Assertion::BodyContains("Hello".to_string()),
        ];

        let mut headers = HashMap::new();
        headers.insert("content-type".to_string(), "text/html".to_string());

        let results = run_assertions_ial(&assertions, &vocab, 200, "Hello, World!", &headers);

        assert_eq!(results.len(), 2);
        assert!(results[0].passed, "Status assertion should pass");
        assert!(results[1].passed, "Body contains assertion should pass");
    }

    #[test]
    fn test_run_assertions_ial_failing() {
        // Test that assertions fail correctly
        let vocab = standard_vocabulary();
        let assertions = vec![
            Assertion::Status(404),
            Assertion::BodyContains("Error".to_string()),
        ];

        let headers = HashMap::new();
        let results = run_assertions_ial(&assertions, &vocab, 200, "Success", &headers);

        assert_eq!(results.len(), 2);
        assert!(
            !results[0].passed,
            "Status assertion should fail (expected 404, got 200)"
        );
        assert!(!results[1].passed, "Body contains assertion should fail");
    }

    #[test]
    fn test_glossary_to_ial_vocabulary() {
        // Test that glossary terms get converted to IAL vocabulary
        let mut glossary = Glossary::new();
        glossary.add_term(
            "welcome message".to_string(),
            "body contains \"Welcome to our app\"".to_string(),
        );
        glossary.add_term(
            "error displayed".to_string(),
            "They see \"Error occurred\"".to_string(),
        );

        let vocab = glossary.to_ial_vocabulary();

        // Should find the custom terms
        assert!(
            vocab.lookup("welcome message").is_some(),
            "Should find 'welcome message' term"
        );
        assert!(
            vocab.lookup("error displayed").is_some(),
            "Should find 'error displayed' term"
        );

        // Should also have standard vocabulary
        assert!(
            vocab.lookup("status: 200").is_some(),
            "Should have standard status term"
        );
        assert!(
            vocab.lookup("body contains \"test\"").is_some(),
            "Should have standard body contains term"
        );
    }

    #[test]
    fn test_component_to_ial_vocabulary() {
        // Test that components get added to IAL vocabulary
        let components = vec![Component {
            id: "component.success_response".to_string(),
            name: "Success Response".to_string(),
            description: None,
            parameters: vec!["message".to_string()],
            inherent_behavior: vec![
                "status 2xx".to_string(),
                "body contains \"ok\"".to_string(),
                "body contains \"$message\"".to_string(),
            ],
            scenarios: vec![],
        }];

        let glossary = Glossary::new();
        let vocab = glossary.to_ial_vocabulary_with_components(&components);

        // Should find the component
        let result = vocab.lookup("component.success_response(message: {message})");
        assert!(result.is_some(), "Should find component pattern");
    }

    #[test]
    fn test_glossary_component_reference() {
        // Test that glossary terms referencing components get resolved
        let components = vec![Component {
            id: "component.success_response".to_string(),
            name: "Success Response".to_string(),
            description: None,
            parameters: vec!["message".to_string()],
            inherent_behavior: vec![
                "status 2xx".to_string(),
                "body contains \"ok\"".to_string(),
                "body contains \"$message\"".to_string(),
            ],
            scenarios: vec![],
        }];

        let mut glossary = Glossary::new();
        glossary.add_term(
            "success response with {text}".to_string(),
            "component.success_response(message: {text})".to_string(),
        );

        let vocab = glossary.to_ial_vocabulary_with_components(&components);

        // Should find the glossary term
        let result = vocab.lookup("success response with {text}");
        assert!(
            result.is_some(),
            "Should find glossary term with component reference"
        );
    }

    #[test]
    fn test_component_resolution_chain() {
        // Test that a term resolves through glossary → component → assertions
        use crate::ial;

        let components = vec![Component {
            id: "component.success_response".to_string(),
            name: "Success Response".to_string(),
            description: None,
            parameters: vec!["message".to_string()],
            inherent_behavior: vec![
                "status 2xx".to_string(),
                "body contains \"ok\"".to_string(),
                "body contains \"$message\"".to_string(),
            ],
            scenarios: vec![],
        }];

        let mut glossary = Glossary::new();
        glossary.add_term(
            "success response with {text}".to_string(),
            "component.success_response(message: {text})".to_string(),
        );

        let vocab = glossary.to_ial_vocabulary_with_components(&components);

        // Resolve a concrete term through the chain
        let term = Term::new("success response with \"Hello\"");
        let result = ial::resolve(&term, &vocab);

        // Should resolve to 3 primitives (status 2xx, body contains "ok", body contains "Hello")
        assert!(result.is_ok(), "Resolution should succeed");
        let primitives = result.unwrap();
        assert_eq!(
            primitives.len(),
            3,
            "Should have 3 assertions from component"
        );
    }

    #[test]
    fn test_invariant_resolution_in_vocabulary() {
        // Test that invariants get added to vocabulary and can be resolved
        let glossary = Glossary::new();

        // Create an invariant with assertions
        let invariant = Invariant {
            id: "invariant.url_slug".to_string(),
            name: "URL Slug".to_string(),
            description: Some("A URL-safe slug string".to_string()),
            parameters: vec![],
            assertions: vec!["is lowercase".to_string(), "is non-empty".to_string()],
        };

        // Build vocabulary with invariants
        let vocab = glossary.to_ial_vocabulary_full(&[], &[invariant]);

        // Should find the invariant term
        let result = vocab.lookup("invariant.url_slug");
        assert!(
            result.is_some(),
            "Should find 'invariant.url_slug' in vocabulary"
        );

        // Resolve the invariant to primitives
        let term = Term::new("invariant.url_slug");
        let resolved = ial::resolve(&term, &vocab);

        assert!(resolved.is_ok(), "Invariant resolution should succeed");
        let primitives = resolved.unwrap();
        assert_eq!(
            primitives.len(),
            2,
            "Invariant should expand to 2 assertions (is lowercase, is non-empty)"
        );
    }

    #[test]
    fn test_glossary_check_invariant_resolution() {
        // Test that "check: invariant.X" in glossary resolves correctly
        let mut glossary = Glossary::new();
        glossary.add_term(
            "result is valid slug".to_string(),
            "check: invariant.url_slug".to_string(),
        );

        let invariant = Invariant {
            id: "invariant.url_slug".to_string(),
            name: "URL Slug".to_string(),
            description: None,
            parameters: vec![],
            assertions: vec!["is lowercase".to_string(), "is non-empty".to_string()],
        };

        let vocab = glossary.to_ial_vocabulary_full(&[], &[invariant]);

        // The glossary term should resolve through to the invariant's assertions
        let term = Term::new("result is valid slug");
        let resolved = ial::resolve(&term, &vocab);

        assert!(
            resolved.is_ok(),
            "Glossary term with invariant check should resolve"
        );
        let primitives = resolved.unwrap();
        assert_eq!(
            primitives.len(),
            2,
            "Should expand to invariant's 2 assertions"
        );
    }

    #[test]
    fn test_scenario_with_test_data_expansion() {
        // Test that a scenario with test data expands to multiple test cases
        let mut glossary = Glossary::new();
        glossary.add_term(
            "testing slugify".to_string(),
            "call: slugify({title}), input: test_data.slugify_examples".to_string(),
        );
        glossary.add_term("result is valid".to_string(), "is non-empty".to_string());

        // Create test data
        let mut row1 = HashMap::new();
        row1.insert("title".to_string(), "Hello World".to_string());
        row1.insert("expected".to_string(), "hello-world".to_string());

        let mut row2 = HashMap::new();
        row2.insert("title".to_string(), "Test Post".to_string());
        row2.insert("expected".to_string(), "test-post".to_string());

        let test_data = vec![TestDataSection {
            id: "test_data.slugify_examples".to_string(),
            name: "Slugify Examples".to_string(),
            for_feature: Some("feature.text_utilities".to_string()),
            for_scenario: None,
            rows: vec![row1, row2],
            literal_rows: Vec::new(),
        }];

        let scenario = Scenario {
            journey: None,
            line: 1,
            name: "Test slugify function".to_string(),
            description: None,
            given_clause: None,
            when_clause: "testing slugify".to_string(),
            outcomes: vec!["result is valid".to_string()],
            resolved_test: None,
            component_refs: vec![],
        };

        // Resolve with test data expansion
        let result =
            glossary.resolve_scenario_with_test_data(&scenario, &[], &[], &test_data, None);

        assert!(result.is_some(), "Should resolve scenario with test data");
        let (test_cases, _, _, td_id) = result.unwrap();

        // Should expand to 2 test cases (one per row)
        assert_eq!(
            test_cases.len(),
            2,
            "Should have 2 test cases from test data rows"
        );

        // Check test data was referenced
        assert_eq!(td_id, Some("test_data.slugify_examples".to_string()));
    }

    #[test]
    fn test_scenario_description_parsing() {
        let content = r#"# Test App

## Glossary
| Term | Means |
|------|-------|
| user requests home | GET / |
| welcome message | body contains "Welcome" |

---

Feature: Home Page
  id: feature.home

  Scenario: View home page
    description: "Tests the landing page experience for new visitors"
    When user requests home
    → welcome message
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let feature = &intent.features[0];
        let scenario = &feature.scenarios[0];

        assert_eq!(scenario.name, "View home page");
        assert_eq!(
            scenario.description,
            Some("Tests the landing page experience for new visitors".to_string())
        );
    }

    #[test]
    fn test_scenario_description_in_component() {
        let content = r#"# Test App

Component: Auth Flow
  id: component.auth
  parameters: []
  
  Scenario: User logs in
    description: "Happy path login flow"
    When user provides credentials
    → success
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let component = &intent.components[0];
        let scenario = &component.scenarios[0];

        assert_eq!(scenario.name, "User logs in");
        assert_eq!(
            scenario.description,
            Some("Happy path login flow".to_string())
        );
    }

    // ============================================================================
    // PHASE 3: COMPREHENSIVE IAL TESTS
    // ============================================================================

    #[test]
    fn test_glossary_parameter_substitution() {
        // Test that {param} placeholders in glossary terms are extracted correctly
        let mut glossary = Glossary::new();
        glossary.add_term(
            "user {name} sees {count} items".to_string(),
            "GET /api/users/{name}/items returns body contains \"{count}\"".to_string(),
        );

        // The glossary should store the term with placeholders
        assert!(glossary.get("user {name} sees {count} items").is_some());
    }

    #[test]
    fn test_glossary_multiple_terms() {
        let mut glossary = Glossary::new();
        glossary.add_term("home page".to_string(), "GET /".to_string());
        glossary.add_term("api status".to_string(), "GET /api/status".to_string());
        glossary.add_term("create user".to_string(), "POST /api/users".to_string());

        assert!(glossary.get("home page").is_some());
        assert!(glossary.get("api status").is_some());
        assert!(glossary.get("create user").is_some());
        assert!(glossary.get("nonexistent").is_none());
    }

    #[test]
    fn test_component_with_multiple_parameters() {
        let content = r#"# Test App

Component: API Response
  id: component.api_response
  parameters: [status, message]
  Inherent Behavior:
    → status $status
    → body contains "$message"
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let component = &intent.components[0];
        assert_eq!(component.parameters, vec!["status", "message"]);
        assert_eq!(component.inherent_behavior.len(), 2);
    }

    #[test]
    fn test_scenario_with_given_clause() {
        let content = r#"# Test App

## Glossary
| Term | Means |
|------|-------|
| user is logged in | GET /api/me returns status: 200 |
| home page | GET / |
| welcome | body contains "Welcome" |

---

Feature: Dashboard
  id: feature.dashboard

  Scenario: View dashboard
    Given user is logged in
    When home page
    → welcome
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let scenario = &intent.features[0].scenarios[0];
        assert_eq!(scenario.given_clause, Some("user is logged in".to_string()));
        assert_eq!(scenario.when_clause, "home page");
        assert_eq!(scenario.outcomes, vec!["welcome"]);
    }

    #[test]
    fn test_ial_vocabulary_standard_assertions() {
        use crate::ial;

        let vocab = ial::standard_vocabulary();

        // Test various standard assertions are present
        assert!(vocab.lookup("status: 200").is_some());
        assert!(vocab.lookup("status 2xx").is_some());
        assert!(vocab.lookup("status 4xx").is_some());
        assert!(vocab.lookup("body contains \"test\"").is_some());
        assert!(vocab.lookup("body not contains \"error\"").is_some());
    }

    #[test]
    fn test_ial_resolve_status_range() {
        use crate::ial::{self, CheckOp, Primitive, Term, Value};

        let vocab = ial::standard_vocabulary();
        let term = Term::new("status 2xx");

        let result = ial::resolve(&term, &vocab);
        assert!(result.is_ok());

        let primitives = result.unwrap();
        assert_eq!(primitives.len(), 1);

        match &primitives[0] {
            Primitive::Check { op, path, expected } => {
                assert!(matches!(op, CheckOp::InRange));
                assert_eq!(path, "response.status");
                if let Value::Range(min, max) = expected {
                    assert_eq!(*min, 200.0);
                    assert_eq!(*max, 299.0);
                } else {
                    panic!("Expected Range value");
                }
            }
            _ => panic!("Expected Check primitive"),
        }
    }

    #[test]
    fn test_feature_description_separate_from_scenario() {
        let content = r#"# Test App

Feature: User Management
  id: feature.users
  description: "All user-related features"

  Scenario: List users
    description: "Tests the user listing endpoint"
    When users requested
    → user list shown
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let feature = &intent.features[0];
        let scenario = &feature.scenarios[0];

        // Both should have their own descriptions
        assert_eq!(
            feature.description,
            Some("All user-related features".to_string())
        );
        assert_eq!(
            scenario.description,
            Some("Tests the user listing endpoint".to_string())
        );
    }

    #[test]
    fn test_component_inherent_behavior_parsing() {
        let content = r#"# Test App

Component: Success Response
  id: component.success
  parameters: []
  Inherent Behavior:
    → status 2xx
    → body contains "ok"
    → body contains "success"
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let component = &intent.components[0];
        assert_eq!(component.inherent_behavior.len(), 3);
        assert_eq!(component.inherent_behavior[0], "status 2xx");
        assert_eq!(component.inherent_behavior[1], "body contains \"ok\"");
        assert_eq!(component.inherent_behavior[2], "body contains \"success\"");
    }

    #[test]
    fn test_empty_intent_file() {
        let content = "";
        let intent = IntentFile::parse_content(content, "empty.intent".to_string())
            .expect("Should parse empty");

        assert!(intent.features.is_empty());
        assert!(intent.components.is_empty());
        assert!(intent.glossary.is_none());
    }

    #[test]
    fn test_intent_file_only_glossary() {
        let content = r#"# Test App

## Glossary
| Term | Means |
|------|-------|
| home | GET / |
| about | GET /about |
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        assert!(intent.glossary.is_some());
        let glossary = intent.glossary.unwrap();
        assert!(glossary.get("home").is_some());
        assert!(glossary.get("about").is_some());
    }

    #[test]
    fn test_scenario_without_given() {
        let content = r#"# Test App

Feature: Simple
  id: feature.simple

  Scenario: Basic test
    When home page requested
    → success
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let scenario = &intent.features[0].scenarios[0];
        assert!(scenario.given_clause.is_none());
        assert_eq!(scenario.when_clause, "home page requested");
    }

    #[test]
    fn test_multiple_scenarios_in_feature() {
        let content = r#"# Test App

Feature: API
  id: feature.api

  Scenario: Get status
    When status requested
    → status ok

  Scenario: Get health
    When health requested
    → health ok

  Scenario: Get version
    When version requested
    → version shown
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        assert_eq!(intent.features[0].scenarios.len(), 3);
        assert_eq!(intent.features[0].scenarios[0].name, "Get status");
        assert_eq!(intent.features[0].scenarios[1].name, "Get health");
        assert_eq!(intent.features[0].scenarios[2].name, "Get version");
    }

    #[test]
    fn test_component_scenarios() {
        let content = r#"# Test App

Component: Auth
  id: component.auth
  parameters: []

  Scenario: Valid login
    When credentials provided
    → token returned

  Scenario: Invalid login
    When bad credentials provided
    → error returned
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let component = &intent.components[0];
        assert_eq!(component.scenarios.len(), 2);
        assert_eq!(component.scenarios[0].name, "Valid login");
        assert_eq!(component.scenarios[1].name, "Invalid login");
    }

    #[test]
    fn test_glossary_cycle_detection() {
        // Create a glossary with a cycle: a -> b -> a
        let content = r#"# Test App

## Glossary
| Term | Means |
|------|-------|
| term a | term b |
| term b | term a |

---

Feature: Test
  id: feature.test

  Scenario: Cycle test
    When testing
    → term a
"#;
        let intent =
            IntentFile::parse_content(content, "test.intent".to_string()).expect("Should parse");

        let glossary = intent.glossary.unwrap();

        // This should NOT hang - cycle detection should kick in
        // and return empty vec (graceful degradation)
        let assertions = glossary.resolve_outcomes("term a");

        // With cycle detection, this should return empty (cycle detected)
        // rather than infinite loop
        assert!(
            assertions.is_empty(),
            "Cyclic glossary should return empty due to cycle detection"
        );
    }

    #[test]
    fn test_glossary_max_depth_protection() {
        // Create a deeply nested glossary (but not cyclic)
        // This tests the max depth limit
        let mut glossary_content = String::from("| Term | Means |\n|------|-------|\n");
        for i in 0..60 {
            glossary_content.push_str(&format!("| level {} | level {} |\n", i, i + 1));
        }
        glossary_content.push_str("| level 60 | status 200 |\n");

        let content = format!(
            r#"# Test App

## Glossary
{}

---

Feature: Test
  id: feature.test

  Scenario: Deep test
    When testing
    → level 0
"#,
            glossary_content
        );

        let intent =
            IntentFile::parse_content(&content, "test.intent".to_string()).expect("Should parse");

        let glossary = intent.glossary.unwrap();

        // This should NOT stack overflow - max depth should kick in
        let assertions = glossary.resolve_outcomes("level 0");

        // With max depth of 50, this should return empty after hitting the limit
        // (60 levels deep exceeds the 50 max depth limit)
        assert!(
            assertions.is_empty(),
            "Deep nesting beyond MAX_DEPTH should return empty"
        );
    }

    #[test]
    fn test_glossary_normalize_for_cycle() {
        // Test the normalization function
        // Note: normalize_for_cycle lowercases the output
        assert_eq!(
            Glossary::normalize_for_cycle("they see \"Hello\""),
            "they see <p>"
        );
        assert_eq!(
            Glossary::normalize_for_cycle("user visits {path}"),
            "user visits <p>"
        );
        assert_eq!(
            Glossary::normalize_for_cycle("a \"quoted\" {param} test"),
            "a <p> <p> test"
        );
    }

    #[test]
    fn test_safe_truncate_ascii() {
        assert_eq!(safe_truncate("hello", 10), "hello");
        assert_eq!(safe_truncate("hello", 5), "hello");
        assert_eq!(safe_truncate("hello world", 5), "hello...");
        assert_eq!(safe_truncate("", 5), "");
    }

    #[test]
    fn test_safe_truncate_emoji() {
        // Each emoji is 4 bytes — byte slicing at position 3 would panic
        let emoji = "😀😁😂🤣😃";
        assert_eq!(safe_truncate(emoji, 3), "😀😁😂...");
        assert_eq!(safe_truncate(emoji, 5), emoji);
        assert_eq!(safe_truncate(emoji, 10), emoji);
    }

    #[test]
    fn test_safe_truncate_cjk() {
        // CJK characters are 3 bytes each — byte slicing at 17 would panic
        let cjk = "你好世界这是一个测试字符串";
        assert_eq!(safe_truncate(cjk, 4), "你好世界...");
        assert_eq!(safe_truncate(cjk, 100), cjk);
    }

    #[test]
    fn test_safe_truncate_mixed() {
        let mixed = "Hello 🌍 世界!";
        assert_eq!(safe_truncate(mixed, 8), "Hello 🌍 ...");
    }
}
