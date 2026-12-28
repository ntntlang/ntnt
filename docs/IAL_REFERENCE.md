# Intent Assertion Language (IAL) Reference

> **Auto-generated from [ial.toml](ial.toml)** - Do not edit directly.
>
> Last updated: v0.6.12

IAL is a term rewriting engine that translates natural language assertions into executable tests

## Table of Contents

- [Primitives](#primitives)
- [Check Operations](#check-operations)
- [Standard Terms](#standard-terms)
- [Context Paths](#context-paths)
- [Glossary System](#glossary-system)
- [Intent File Format](#intent-file-format)
- [Commands](#commands)

---

## Primitives

IAL primitives are the leaf nodes of term resolution - they execute directly

| Primitive | Description | Context Sets | Status |
|-----------|-------------|---------------|--------|
| **Http** | Execute an HTTP request and capture response in context | `response.status`, `response.body`, `response.headers.*`, `response.time_ms` | Implemented |
| **Cli** | Execute a CLI command and capture output | `cli.exit_code`, `cli.stdout`, `cli.stderr` | Rust API only: no `When` form runs a command yet |
| **CodeQuality** | Run lint/validation checks on source files | `code.quality.passed`, `code.quality.error_count`, `code.quality.warning_count`, `code.quality.errors` | Implemented |
| **ReadFile** | Read file contents into context | `file.content`, `file.exists` | Rust API only: no `When` form reads a file yet |
| **FunctionCall** | Call an NTNT function for unit testing | `result` | Implemented |
| **PropertyCheck** | Verify a function property (deterministic, idempotent, round-trips) | `property.passed`, `property.failures` | Implemented |
| **Check** | Universal assertion - compare context value against expected |  | Implemented |

---

## Check Operations

Operations available for the Check primitive

### Equality

| Operation | Description |
|-----------|-------------|
| `Equals` | Exact equality |
| `NotEquals` | Not equal |

### Containment

| Operation | Description |
|-----------|-------------|
| `Contains` | String contains substring, or array contains element |
| `NotContains` | Does not contain |

### Pattern Matching

| Operation | Description |
|-----------|-------------|
| `EndsWith` | String ends with suffix |
| `Matches` | Regex pattern match |
| `StartsWith` | String starts with prefix |

### Existence

| Operation | Description |
|-----------|-------------|
| `Exists` | Value exists (not null/None) |
| `NotExists` | Value does not exist |

### Comparison

| Operation | Description |
|-----------|-------------|
| `GreaterThan` | Numeric greater than |
| `InRange` | Value within numeric range (e.g., 200-299) |
| `LessThan` | Numeric less than |

### Type Checks

| Operation | Description |
|-----------|-------------|
| `HasLength` | Check length equals value |
| `IsType` | Check value type |

---

## Standard Terms

Built-in terms that resolve to primitives. Use these in intent file assertions.

### HTTP Status

_HTTP response status assertions_

| Term | Resolves To |
|------|-------------|
| `status 2xx` | `Check(InRange, response.status, 200-299)` |
| `status 3xx` | `Check(InRange, response.status, 300-399)` |
| `status 4xx` | `Check(InRange, response.status, 400-499)` |
| `status 5xx` | `Check(InRange, response.status, 500-599)` |
| `status: {code}` | `Check(Equals, response.status, {code})` |

### HTTP Body

_HTTP response body assertions_

| Term | Resolves To |
|------|-------------|
| `body contains {text}` | `Check(Contains, response.body, {text})` |
| `body has field {field}` | `Check(Contains, response.body, {field})` |
| `body is empty` | `Check(Equals, response.body, "")` |
| `body is not empty` | `Check(NotEquals, response.body, "")` |
| `body matches {pattern}` | `Check(Matches, response.body, {pattern})` |
| `body not contains {text}` | `Check(NotContains, response.body, {text})` |
| `response is valid JSON` | `Check(IsType, response.body, JSON)` |

### HTTP Headers

_HTTP header assertions_

| Term | Resolves To |
|------|-------------|
| `header {name} contains {value}` | `Check(Contains, response.headers.{name}, {value})` |
| `header {name} equals {value}` | `Check(Equals, response.headers.{name}, {value})` |
| `header {name} exists` | `Check(Exists, response.headers.{name})` |

### Content-Type Shortcuts

_Content-Type shorthand assertions_

| Term | Resolves To |
|------|-------------|
| `content-type is html` | `Check(Contains, response.headers.content-type, text/html)` |
| `content-type is json` | `Check(Contains, response.headers.content-type, application/json)` |
| `content-type is text` | `Check(Contains, response.headers.content-type, text/plain)` |

### Response Time

_Response time assertions_

| Term | Resolves To |
|------|-------------|
| `response time < {ms}ms` | `Check(LessThan, response.time_ms, {ms})` |
| `response time < {seconds}s` | `Check(LessThan, response.time_ms, {seconds}*1000)` |

### CLI

_For the Rust API only. No `When` form runs a command yet, so an `.intent` file can't use these._

| Term | Resolves To |
|------|-------------|
| `exit code is {code}` | `Check(Equals, cli.exit_code, {code})` |
| `exits successfully` | `Check(Equals, cli.exit_code, 0)` |
| `stderr contains {text}` | `Check(Contains, cli.stderr, {text})` |
| `stderr is empty` | `Check(Equals, cli.stderr, "")` |
| `stdout contains {text}` | `Check(Contains, cli.stdout, {text})` |

### Code Quality

_Code quality/lint assertions_

| Term | Resolves To |
|------|-------------|
| `code is valid` | `Check(Equals, code.quality.passed, true)` |
| `code passes lint` | `Check(Equals, code.quality.passed, true)` |
| `no lint warnings` | `Check(Equals, code.quality.warning_count, 0)` |
| `no syntax errors` | `Check(Equals, code.quality.error_count, 0)` |

### Unit Test Results

_Function result assertions_

| Term | Resolves To |
|------|-------------|
| `result equals {expected}` | `Check(Equals, result, {expected})` |
| `result is {expected}` | `Check(Equals, result, {expected})` |

### Function Properties

_Function property assertions_

| Term | Resolves To |
|------|-------------|
| `is deterministic` | `PropertyCheck(_, Deterministic)` |
| `is idempotent` | `PropertyCheck(_, Idempotent)` |
| `is predictable` | `PropertyCheck(_, Deterministic)` |
| `is stable` | `PropertyCheck(_, Idempotent)` |

### String/Value Checks

_General string and value assertions_

| Term | Resolves To |
|------|-------------|
| `does not contain {text}` | `Check(NotContains, result, {text})` |
| `does not end with {suffix}` | `Check(Not(EndsWith), result, {suffix})` |
| `does not start with {prefix}` | `Check(Not(StartsWith), result, {prefix})` |
| `ends with {suffix}` | `Check(EndsWith, result, {suffix})` |
| `is lowercase` | `Check(Matches, result, ^[^A-Z]*$)` |
| `is non-empty` | `Check(NotEquals, result, "")` |
| `starts with {prefix}` | `Check(StartsWith, result, {prefix})` |
| `uses only {pattern}` | `Check(Matches, result, ^{pattern}+$)` |

### Bounds

_Numeric and length bound assertions_

| Term | Resolves To |
|------|-------------|
| `is at least {min}` | `Check(GreaterThan, result, {min}-1)` |
| `is at most {max}` | `Check(LessThan, result, {max}+1)` |
| `length is at most {max}` | `Check(LessThan, result.length, {max}+1)` |

---

## Context Paths

Context stores values during test execution, accessed via dot-notation paths

### response

| Path | Description |
|------|-------------|
| `response.body` | HTTP response body (string) |
| `response.headers.*` | HTTP headers (map, lowercase keys) |
| `response.status` | HTTP status code (number) |
| `response.time_ms` | Response time in milliseconds |

### cli

| Path | Description |
|------|-------------|
| `cli.exit_code` | Process exit code (number) |
| `cli.stderr` | Standard error (string) |
| `cli.stdout` | Standard output (string) |

### code_quality

| Path | Description |
|------|-------------|
| `code.quality.error_count` | Number of errors found |
| `code.quality.errors` | Array of error messages |
| `code.quality.passed` | Whether lint/validation passed (bool) |
| `code.quality.warning_count` | Number of warnings found |

### result

| Path | Description |
|------|-------------|
| `result` | Return value from function calls (any type) |

### file

| Path | Description |
|------|-------------|
| `file.content` | File contents (string) |
| `file.exists` | Whether file exists (bool) |

---

## Glossary System

Define domain-specific terms in your .intent file

### Format

```intent
## Glossary

| Term | Means |
|------|-------|
| term name | human-readable description |
| term with {param} | description using {param} |

```

### Parameters

Use {param} syntax for dynamic values in terms

Example: `| they see {text} | body contains {text} |`

### Keyword Syntax for Unit Tests

Glossary call:/source: bindings select ordinary .tnt functions. A native-only .intent file needs no paired server. Direct calls use explicit result predicates; native assertions pass designates an assertion-bearing test entry.

```intent
## Glossary

| Term | Means |
|------|-------|
| rounding {value} | call: round_1dp({value}), source: utils.tnt |
| validating {email} | call: is_valid_email({email}), source: validators.tnt |
```

**Keywords:**

| Keyword | Description | Example |
|---------|-------------|---------|
| `call:` | Function to invoke | `call: my_function({param})` |
| `input:` | Test data reference for expansion | `input: test_data.examples` |
| `property:` | Property to verify | `property: deterministic` |
| `source:` | Source file containing the function (required) | `source: myfile.tnt` |

**Usage in Scenarios:**

```intent
Feature: Email Validation
  id: feature.unit_email

  Scenario: Valid email accepted
    When validating "user@example.com"
    → result is true

  Scenario: Invalid email rejected
    When validating "not-an-email"
    → result is false
```

Write `source:` relative to the .intent file. Modules execute normally once, including top-level statements; author import-safe modules with no autorun footer or ambient resource initialization. Use `./` or `../` imports relative to their source file. Bare import paths retain the language's cwd-relative meaning; native CLI cwd is a fresh disposable fixture directory, not your app directory.

`result is ...` and call arguments preserve native literal types: quoted strings, signed integers, finite floats, booleans, arrays, `map { ... }` with string keys, None, Some(...), Ok(...) and Err(...). Nesting is bounded at 32 and literal text at 64 KiB. Equality is structural/type-sensitive, not display-string equality (42, 42.0 and "42" differ). Bare legacy prose words are Strings; quote strings explicitly. Executable expressions, malformed literals, unbound placeholders and unsupported result types fail. Complex data construction belongs inside .tnt helpers.

`native assertions pass` requires at least one actual builtin assert during the selected invocation, no failed assertion (even if caught), no runtime error and no returned Result::Err. In contrast, a production function's Err is ordinary expected data: `result is Err("not found")`. Existing string predicates and deterministic/idempotent checks remain available; HTTP predicates on native results and the old approximate ellipsis/original heuristic are unsupported, not successful. Native Given setup is not implemented: put setup/actions/assertions in the named function. Unresolved Given/outcomes never count as executed.

Native CLI cases get separate clean processes, owned temporary working directories, a 30-second execution deadline and bounded capture/report size. No app environment, HOME, dotenv loading or std/process permission is inherited. Explicit absolute file/network access remains possible: this is trusted local testing, not a sandbox. The parent removes the fixture directory after success/failure/timeout; cleanup failures fail the case. In-process Rust/IAL callers use the same loader but do not receive process-global/resource isolation. Task-spawning and scheduling capabilities are rejected with a sticky failure, including aliases and caught errors: this milestone's test entries must remain synchronous. Utilities such as sleep_ms remain available.

A failed native scenario shows its declaration line and the failing check, including the captured assertion location when available. A unique scenario has a POSIX rerun command using `--case`. This selects the scenario in the local checkout; it does not recreate earlier inputs. Table failures identify the row by number, but rerun the entire scenario. Unknown, ambiguous and empty selections never pass. An ambiguous or unsafe selector has no command.

With `--json`, read `native_failures` when present. Each entry gives `case`, `scenario_line`, `kind`, `reason`, and available `row`, `step`, `location`, `expected` and `actual` evidence. Use `rerun.argv` directly (including the executable name) only for a trusted project. `rerun.from` is `working_directory` or, for an absolute path outside it, `suite_directory`. `rerun.posix` is for a POSIX shell only. If no command is available, see `unavailable`. A native CLI report omits glossary bindings, expanded row values, raw predicate text, child logs, and arbitrary returned values. Comparisons show booleans or differing types, not raw strings or numbers. Scenario names and filenames are public labels: do not put secrets in them.

See examples/native_testing/library.intent and its import-safe domain/case modules for pure and disposable in-memory SQLite cases. Use `--case` to run one scenario independently. Root-suite composition across .intent files, managed services and browser adapters are later milestones, not shipped prerequisites. The JSON report is intentionally small/unversioned; its overall passed field agrees with CLI exit, and annotation coverage is not execution evidence.


### Resolution Order

1. Check project glossary (defined in .intent file)
2. Check standard terms (built-in)
3. If not found, error with suggestions

---

## Intent File Format

Structure of .intent files

### Session journeys

Run `ntnt intent check examples/session_journey/server.intent --case 'Send a message'` from the repository root. Omit `--case` to also check a fresh session. The [paired fixture](../examples/session_journey/server.tnt) bootstraps a synthetic user in SQLite. The [full journey](../examples/session_journey/server.intent) checks login, an independent visitor, a protected form, readback by ID, logout and a final redirect. A POST success alone does not prove a write.

```intent
Feature: Access
  Journey: Log in
    GET /login
      → status 200
      capture token from form login _csrf
    POST /login
      field email = "reader@example.test"
      field password = "only-for-this-fixture"
      field _csrf = $token
      → status 302
      → header "Location" equals "/inbox"
    GET /inbox as visitor
      → status 302
      → header "Location" equals "/login"
```

- Keep ordinary HTTP tests in a separate `.intent` file from journeys. `intent lint` flags mixed files. `intent check` refuses to start the ordinary app from a journey file, even with `--case` selecting an ordinary HTTP case. You can still focus a journey or a native case. Native cases may share the file, and a `## Glossary` table can follow a journey directly. A table ends the journey; put every step before it or start a new `Journey:`.
- Each `Journey:` is a named CLI case, not a glossary expansion. `GET` and `POST` run in order, once each, without environment proxies or redirect following. Each client keeps its own cookie jar, including repeated Set-Cookie fields. Omit `as` for the default client. Captures are shared only within that journey.
- Require one exact status per request. Use `header` with `exists`, `equals` or `contains`, or `body contains` / `body not contains` on UTF-8 text. For repeated headers, any matching field satisfies the check once. A failed step blocks the rest. `--json` exposes `features[].scenarios[].journey.steps` with source lines, outcomes, HTTP status and assertion counts. Check overall `passed` as well: startup, interruption and teardown can fail independently. Case names are public; reports omit journey inputs, captures, response bodies and child output.
- POST fields use form encoding. Supply a double-quoted string or a prior `$capture`. `capture token from form login _csrf` requires one form with that ID and one matching descendant input by name with a value. `capture id from json /message/id` reads a non-null scalar via object keys only (up to 16). Missing, ambiguous, empty or over-4096-byte values fail. Names use ASCII letters, digits, underscores or hyphens (1–64). Use `{id}` only as a whole path segment. Paths start with `/` and use unreserved ASCII segments, not dot segments, URLs, queries, fragments or percent escapes.
- Each journey gets a separate supervised child, clean environment, temporary working directory, loopback port assigned at bind (not `--port`) and `NTNT_JOURNEY_DB` path. Use that path explicitly; the runner cannot redirect arbitrary file or network access. Use trusted local code, not real credentials or production state. This is not a sandbox or browser. Use the CLI for files containing journeys; embedded server checks do not run them.
- Limits: 32 steps, 32 directives per step, 64 KiB of plan text, 1 MiB per response, 10 seconds for startup, a 5-second HTTP timeout and 30 seconds for the child. Cleanup failure fails the case.


### Structure

```intent
# Project Name
# Run: ntnt intent check server.tnt

## Title
My Application

## Overview
Brief description of what this project does.

## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the home page | / |
| the about page | /about |
| the page loads | status 200 |
| they see {text} | body contains {text} |
| they don't see {text} | body not contains {text} |

---

Feature: Home Page
  id: feature.home_page
  description: "Display welcome message on home page"

  Scenario: Visitor sees welcome
    When a user visits the home page
    → the page loads
    → they see "Welcome"

---

Feature: About Page
  id: feature.about_page
  description: "About page with company info"

  Scenario: Visitor sees about info
    When a user visits the about page
    → the page loads
    → they see "About Us"

---

Constraint: No Errors
  description: "Pages should not show error messages"
  applies_to: [feature.home_page, feature.about_page]

  → they don't see "Internal Server Error"

```

### Constraints

A `Constraint:` is a rule for several features. Its `→` lines are checked on the response of every HTTP scenario in the features that `applies_to` lists, without sending a request again. The report shows each one under its scenario, marked with the constraint's name.

- It can stand anywhere outside a feature, with or without `---` around it.
- Scenarios that call a function or check code quality are left alone.
- A scenario that names no status is expected to return 200, or 201 for POST. A status in a constraint takes its place, so `status 2xx` also accepts 204.
- `intent lint` and `intent check` both fail if a constraint can't be checked: an unknown feature ID, no `applies_to`, a feature with no HTTP scenario, or a term that doesn't resolve. Constraints don't cover journeys, which check their own steps. A constraint can't have its own `Scenario:`.
- A constraint with no `→` lines only documents a rule. `intent lint` warns about it.

### File Linking

Intent files link to source files by filename

- `server.tnt ↔ server.intent`
- `crypto.tnt ↔ crypto.intent`

### Code Annotations

Link code to intent features with annotations

| Annotation | Purpose |
|------------|----------|
| `@implements: feature.X` | Links function to a feature |
| `@infrastructure` | Config/setup code |
| `@internal` | Internal implementation |
| `@supports: constraint.X` | Links function to a constraint |
| `@utility` | Marks helper functions |

---

## Output Symbols

Status icons in `ntnt intent check` output

| Symbol | Meaning |
|--------|--------|
| ✓ | Passed — scenario or assertion succeeded |
| ✗ | Failed — scenario or assertion failed |
| ⏭️ | Skipped — preconditions not met (Given clause failed) |
| ⧗ | Warning/Pending — scenario has unresolved outcomes (terms that couldn't be mapped to executable checks) or could not be resolved at all. Counts as failed in the summary. |

> **Tip:** If you see ⧗, check that all terms in your → outcome lines are defined in your Glossary or match a built-in assertion term. Unresolved outcomes often mean a term wasn't recognized — try rephrasing to use a built-in term like `body contains`, `body has field`, or `status 200`.

## POST Requests

Sending POST (and PUT/PATCH/DELETE) requests with bodies in intent scenarios

> Use the `body` keyword in glossary Means to separate the path from the JSON payload.

```yaml
## Glossary

| Term | Means |
|------|-------|
| a user creates a message with {body} | POST /messages body {body} |
| a user updates message {id} with {body} | PUT /messages/{id} body {body} |
| a user visits {path} | GET {path} |

---

Feature: Messages API
  id: feature.messages

  Scenario: Create a message
    When a user creates a message with {"text": "hello"}
    → status: 201
    → body has field "id"

  Scenario: List messages
    When a user visits /messages
    → status: 200
    → response is valid JSON
```

## Known Limitations

Known limitations and workarounds for assertion terms

| Assertion Term | Notes |
|----------------|-------|
| `response is valid JSON` | Uses regex matching on the response body. Works for single-line and multiline JSON. For more reliable JSON validation, prefer `content-type is json` (checks the Content-Type header) or `body has field "key"` (checks for a specific field). |

## Commands

CLI commands for IAL

| Command | Description |
|---------|-------------|
| `ntnt intent check <file>` | Run Intent checks. For ordinary HTTP cases, use `--port 0` to let the app bind an OS-assigned loopback port instead of the default 18081. |
| `ntnt intent lint <file>` | Statically validate glossary and scenarios without running tests: unresolved terms and when-clauses (with did-you-mean suggestions), definition cycles, and orphan glossary entries. Exit 1 on unresolved terms or cycles; orphans are warnings only. --json for CI |
| `ntnt intent coverage <file>` | Show which features have implementations |
| `ntnt intent init <file.intent> -o <output.tnt>` | Generate code scaffolding from intent file |

