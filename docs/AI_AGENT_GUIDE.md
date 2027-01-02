# NTNT AI Agent Guide

Critical syntax rules and patterns for AI agents generating NTNT code. For complete reference documentation, see:

- **[STDLIB_REFERENCE.md](STDLIB_REFERENCE.md)** - All functions and modules
- **[SYNTAX_REFERENCE.md](SYNTAX_REFERENCE.md)** - Keywords, operators, types, templates
- **[IAL_REFERENCE.md](IAL_REFERENCE.md)** - Intent Assertion Language

---

## Quick Start

### Installation

On supported macOS and Linux systems, the installer downloads a release archive, verifies its SHA-256 checksum and installs the prebuilt binary at `~/.local/bin/ntnt`. You don't need Rust.

```bash
curl -sSf https://raw.githubusercontent.com/ntntlang/ntnt/main/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"  # If ~/.local/bin isn't already on PATH
ntnt --version
```

### TLS Trust and Host Certificates

`std/net.tls_info`, HTTPS `std/http.probe_fetch`, SMTP TLS, PostgreSQL `verify-full` (`ntnt db`, `std/db/postgres`, the auth store) and Redis/Valkey `rediss://` use the host's CA certificates instead of a root bundle compiled into NTNT. Ordinary `fetch`/`download` already use native/system TLS. TLS transports, hostname checking, and the patched verifier's compromised-key protection remain enabled; importing host roots does not reproduce every OS/browser revocation or distrust policy.

- Maintain the operating system's CA store. Linux runtime/container images need a CA package such as `ca-certificates`; a container does not automatically inherit its physical host's certificates. Windows/macOS use their platform certificate stores.
- The Rustls paths above honor `SSL_CERT_FILE` and `SSL_CERT_DIR`. Set them before first TLS use if you need a specific PEM file/directory; explicit paths replace native discovery rather than silently supplement it with bundled public roots.
- Trust discovery (including a failure) is cached at first TLS use. **Restart NTNT after updating the CA store or overrides; CA-only updates do not require rebuilding the binary.** Initial local OS/filesystem discovery is synchronous and is not interruptible by network timeouts.
- Missing/unusable trust returns a clear local setup error, with no bundled fallback. HTTP without TLS, email log transport, and explicitly plaintext SMTP do not require a CA store. TLS-library security fixes can still require an NTNT update.

### Your First App (60 seconds)

Create `hello.tnt`:

```ntnt
import { html } from "std/http/server"

fn home(req) {
    let name = req.query_params["name"] ?? "World"
    return html("<h1>Hello, #{name}!</h1>")
}

get("/", home)
listen(3000)
```

Create `hello.intent`:

```yaml
## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| page loads | status 200 |
| they see "{text}" | body contains "{text}" |

---

Feature: Greeting
  id: feature.greeting

  Scenario: Default greeting
    When a user visits /
    → page loads
    → they see "Hello, World!"

  Scenario: Named greeting
    When a user visits /?name=Alice
    → page loads
    → they see "Hello, Alice!"
```

Verify and run:

```bash
ntnt lint hello.tnt              # Check for errors
ntnt intent check hello.tnt -v   # Verify intent specs pass
ntnt run hello.tnt               # Visit http://localhost:3000
```

For a failed native Intent scenario, use the printed `ntnt intent check … --case …` selector in a POSIX shell, or use `native_failures[].rerun.argv` from `--json` without invoking a shell. Check `rerun.from` for the working directory. This runs trusted code in the current checkout; it is not a portable replay. A case using table data reruns all its rows. See [native Intent checks](IAL_REFERENCE.md) for the failure fields and privacy limits.

### Set Up Your Agent for NTNT Development

After trying NTNT, set up persistent agent knowledge so every future session writes correct code. Add the following to your project's agent configuration (`CLAUDE.md`, `.cursor/rules/*.mdc`, `AGENTS.md`, or equivalent):

~~~markdown
# NTNT Language Rules

## Critical Syntax (memorize these — every rule prevents a real mistake)
- Maps REQUIRE `map` keyword: `map { "key": "val" }` — bare `{}` is a code block
- String interpolation: `#{expr}` — hash-brace syntax, never `${expr}` or bare `{expr}`
- Template strings: `"""..{{expr}}.."""` — double braces inside triple quotes
- Semicolons are supported as statement separators, but newlines are still the normal style.
- Free functions are canonical; dot-call sugar also works: `s.len()` ≡ `len(s)` (UFCS)
- Dot notation reads properties: `req.params.id`, `user.name`
- Mutable variables: `let mut x = 0`
- Ranges: `0..10` — `range()` doesn't exist
- Null coalescing: `expr ?? default`
- Route params auto-detect: `get("/users/{id}", handler)` — no raw strings needed
- HTTP routing functions are GLOBAL builtins — never import get/post/listen/serve_static
- `otherwise` blocks MUST diverge: `otherwise { return x }` ✅ — `otherwise { x }` ❌
- Module-level `let` doesn't support `map {}` literals — use arrays or move map inside a function
- `for..in` skips non-collection values silently — use `chars(s)` to iterate string characters

## Workflow
1. `ntnt lint file.tnt` — ALWAYS lint first
2. `ntnt intent check file.tnt` — verify code matches intent specs
3. `ntnt run file.tnt` — run after lint + intent check pass

## IDD (Intent-Driven Development)
- Write `.intent` files describing features in plain English
- Annotate code with `// @implements: feature.id`
- Verify with `ntnt intent check` — automated testing from natural language specs

## Full Reference
- Syntax & patterns: `docs/AI_AGENT_GUIDE.md`
- All stdlib functions: `docs/STDLIB_REFERENCE.md`
- Language syntax: `docs/SYNTAX_REFERENCE.md`
~~~

**For agent systems that support skill files** (OpenClaw, Claude Code skills, etc.), create a skill containing the full Critical Syntax Rules and Quick Reference sections from this guide. The more context your agent has, the fewer mistakes it will make on the first try.

---

## Mandatory Workflow

**Always lint before run:**

```bash
ntnt lint myfile.tnt        # Catches 90% of errors
ntnt run myfile.tnt         # Only after lint passes

# For HTTP servers - automated testing
ntnt test server.tnt --get /health --post /users --body 'name=Alice'
```

**Multi-error lint:** `ntnt lint` recovers at statement boundaries and reports
up to 5 syntax errors per file in one pass (rule `parse_error`, each with its
own line), so fix them as a batch instead of re-linting after each one. Each
parse error counts individually in the JSON `summary.errors` total, matching
how semantic errors are counted. When a file has parse errors, lint/type
findings for that file are suppressed until it parses — re-lint after fixing.
`ntnt run` still stops at the first syntax error.

---

## Type Safety Modes (v0.4.0+)

Two independent axes for type control:

**Runtime (`NTNT_TYPE_MODE`):** Controls behavior on type mismatches at runtime.
- `strict` — crash on mismatch (use for auth/payment apps)
- `warn` — log `[WARN]` and continue **(default for `ntnt run`)**
- `forgiving` — silent degradation

**Verification runs strict by default:** `ntnt test` and `ntnt intent check`
use `strict` when `NTNT_TYPE_MODE` is unset, so degradations that warn mode
tolerates (out-of-bounds → None, implicit conversions) fail verification
instead of slipping through it. Set `NTNT_TYPE_MODE=warn` explicitly to
verify at run-mode tolerance.

**Lint (`NTNT_LINT_MODE`):** Controls annotation requirements.
- `default` — only check annotated code **(default)**
- `warn` — also warn about missing annotations (`--warn-untyped`)
- `strict` — missing annotations are errors (`--strict`)

```bash
# Recommended for production apps with auth:
NTNT_TYPE_MODE=strict NTNT_LINT_MODE=strict ntnt run server.tnt

# Development:
NTNT_TYPE_MODE=warn ntnt run server.tnt
```

**Type syntax (v0.4.0+):**
- Optional shorthand: `fn find(id: Int) -> User?` (equivalent to `Optional<User>`)
- Type aliases: `type UserId = Int`, `type Handler = (Request) -> Response`
- Array types: `fn sum(nums: [Int]) -> Int`
- Generics: `fn identity<T>(x: T) -> T` — type checker infers concrete types from call args

**Error messages** include file:line, source snippets, expected/got context, and fix hints.

`NTNT_STRICT` is deprecated — use `NTNT_LINT_MODE=strict`.

---

## Intent-Driven Development (IDD)

IDD is **the core workflow** for NTNT development. Write requirements as `.intent` files, implement with annotations, verify automatically.

### Workflow

1. **Draft** a `.intent` file from user requirements
2. **Present** to user for approval — **do NOT implement before approval**
3. **Implement** with `@implements: feature.id` annotations
4. **Verify** with `ntnt intent check`

### Intent File Format

```yaml
# server.intent

## Glossary

| Term | Means |
|------|-------|
| a user visits {path} | GET {path} |
| the home page | / |
| the page loads | status 200 |
| they see "{text}" | body contains "{text}" |

---

Feature: Home Page
  id: feature.home
  description: "Welcome page for visitors"

  Scenario: Shows welcome message
    When a user visits the home page
    → the page loads
    → they see "Welcome"

---

Constraint: Security Headers
  description: "All pages include security headers"
  applies_to: [feature.home]

  → header "X-Content-Type-Options" equals "nosniff"
```

A `Constraint:` checks its `→` lines on every HTTP scenario in the features it lists. If it can't, for example because an ID is misspelled, `intent lint` and `intent check` fail.

### Code Annotations

```ntnt
// @implements: feature.home
fn home_handler(req) { return html("<h1>Welcome</h1>") }

// @utility — helper, not a feature
fn hash_password(pw) { ... }
```

### Function Unit Testing (call: syntax)

Test individual functions without an HTTP server. Add `call:` and `source:` keywords in the glossary:

```intent
## Glossary

| Term | Means |
|------|-------|
| slugifying {text} | call: to_slug({text}), source: utils.tnt |
| validating email {email} | call: is_valid_email({email}), source: validators.tnt |

---

Feature: URL Slugs
  id: feature.slugs

  Scenario: Basic slug conversion
    When slugifying "Hello World"
    → result is "hello-world"
    → is lowercase
    → does not contain " "

  Scenario: Slug is deterministic
    When slugifying "Hello World"
    → is deterministic
```

**Required keywords:** `call:` (function with `{param}` placeholders) and `source:` (`.tnt` file containing the function).

### POST Requests in Intent Scenarios

To test POST endpoints with a request body, define glossary terms using the `body` keyword:

```yaml
## Glossary

| Term | Means |
|------|-------|
| a user creates a message with {body} | POST /messages body {body} |
| a user visits {path} | GET {path} |

---

Feature: Messages API
  id: feature.messages

  Scenario: Create a message
    When a user creates a message with {"text": "hello"}
    → status: 201
    → body has field "id"
    → body has field "text"
```

The `body` keyword in the Means column separates the path from the JSON body: `POST /path body {json}`.

Single-request glossary actions send JSON. For form posts and session cookies use a [Journey](IAL_REFERENCE.md#session-journeys) inside a feature. Run `ntnt intent check examples/session_journey/server.intent --case "Send a message"` to see a login, protected write, independent readback and logout. The paired test app must explicitly use `NTNT_JOURNEY_DB` for disposable SQLite state. Use synthetic data in a trusted test fixture, never production credentials or storage.

### Built-in Assertion Terms

These work in `→` lines without needing glossary entries:

| Category | Examples |
|----------|---------|
| **HTTP status** | `status: 200`, `status 2xx`, `status 3xx`, `status 4xx`, `status 5xx` |
| **HTTP body** | `body contains {text}`, `body not contains {text}`, `body matches {pattern}`, `body is empty`, `body has field {name}`, `response is valid JSON` |
| **Headers** | `header {name} exists`, `header {name} equals {value}`, `content-type is json` |
| **Function result** | `result is {expected}`, `is lowercase`, `is non-empty`, `starts with {prefix}`, `ends with {suffix}`, `does not contain {text}` |
| **Properties** | `is deterministic`, `is idempotent` |
| **Code quality** | `code passes lint`, `no syntax errors`, `no lint warnings` |
| **Response time** | `response time < 500ms`, `response time < 2s` |
| **Bounds** | `is at least {min}`, `is at most {max}`, `length is at most {max}` |

For the complete list, see [IAL_REFERENCE.md](IAL_REFERENCE.md).

### Output Symbols

| Symbol | Meaning |
|--------|---------|
| ✓ | Passed |
| ✗ | Failed |
| ⏭️ | Skipped (precondition not met) |
| ⧗ | Warning/Pending — unresolved outcome terms or unresolvable scenario. Counts as failed in summary. Check that all `→` outcome terms are in your Glossary or match a built-in assertion term. |

### Tips

- Prefer `body has field "key"` or `content-type is json` over `response is valid JSON` for checking JSON responses — they're more reliable and specific.
- If a scenario shows ⧗, an outcome term wasn't recognized. Rephrase using built-in terms like `body contains`, `status 200`, `body has field`.

### Commands

```bash
ntnt intent check server.tnt       # Verify code matches intent
ntnt intent check server.tnt --port 0  # Ordinary HTTP checks on a fresh loopback port
ntnt intent lint server.intent     # Static glossary/scenario validation (no server)
ntnt intent coverage server.tnt    # Feature coverage report
ntnt intent init server.intent     # Generate scaffolding from intent
```

Run `ntnt intent lint` after editing a `.intent` file and before
`intent check`: it catches unresolved terms (with did-you-mean
suggestions), glossary cycles, and unused glossary entries in
milliseconds, without starting a server. Exit 1 means at least one
scenario cannot execute as written.

---

## Critical Syntax Rules (Common Mistakes)

### 1. Map Literals Require `map` Keyword

```ntnt
// CORRECT
let user = map { "name": "Alice", "age": 30 }
let empty = map {}

// Nested maps are inferred automatically
let config = map {
    "server": { "host": "localhost", "port": 8080 }
}

// WRONG - {} is a block, not a map
let user = { "name": "Alice" }
```

### 2. String Interpolation Uses `#{expr}` NOT `${expr}` or `{expr}`

```ntnt
// CORRECT
let msg = "Hello, #{name}!"

// WRONG
let msg = "Hello, ${name}!"
let msg = "Hello, {name}!"
let msg = `Hello, ${name}!`
```

A `${...}` in a regular string is output literally — it is not interpolation.
When the identifier inside `${...}` is a variable in scope, the mistake is
caught two ways:

- `ntnt lint` reports rule `javascript_style_interpolation` (a warning; an
  error under `lint --strict`)
- `ntnt run` prints a deduplicated runtime `[WARN]` next to the literal output

If you genuinely want literal `${...}` output (generating shell or JavaScript
code), either build it with concatenation (`"$" + "{HOME}"`) or use a
`"""template string"""` — template strings are never scanned for this rule.
References to names that are *not* in scope (e.g. `"echo ${HOME}"`) are also
left alone.

### 3. Route Patterns Auto-Detect `{param}`

```ntnt
// Route builtins auto-detect {param} as route parameters — no raw strings needed
get("/users/{id}", handler)
post("/api/{category}/items/{id}", handler)

// Raw strings still work (backward compatible)
get(r"/users/{id}", handler)
```

### 4. Contracts Go AFTER Return Type, BEFORE Body

```ntnt
// CORRECT
fn divide(a: Int, b: Int) -> Int
    requires b != 0
    ensures result * b == a
{
    return a / b
}

// WRONG - contracts in wrong position
fn divide(a: Int, b: Int) -> Int {
    requires b != 0  // Inside body - wrong!
}
```

### 5. Range Syntax (Not Function)

```ntnt
// CORRECT
for i in 0..10 { }     // 0-9 exclusive
for i in 0..=10 { }    // 0-10 inclusive

// WRONG
for i in range(10) { }  // range() doesn't exist
```

### 6. Dot Reads, Functions Transform (Use Pipe for Chaining)

NTNT uses a consistent two-part access model:

- **Dot notation** reads properties and fields (accessing what's already there)
- **Free functions** transform data (computing new values)
- **Pipe operator** chains transformations left-to-right

```ntnt
// READING data → dot notation
req.method              // read a property
req.path                // read a property
req.params.id           // read a map key (static key)
req.params["id"]        // read a map key (bracket form — required for dynamic keys or keys with special chars)
req.headers["content-type"]  // bracket form for hyphenated keys
user.name               // read a struct field
config.port             // read a struct field

// TRANSFORMING data → free functions
len("hello")            // compute a value from input
split(text, ",")        // create a new array from a string
trim(input)             // create a new string
push(arr, item)         // create a new array with item added
int_or(form.age, 0)     // convert to Int with a local fallback
int(form.age)           // preserve parse failure as Result<Int, String>
```

**Dot-call sugar (UFCS):** `x.f(a)` resolves to `f(x, a)` for any builtin,
imported, or user-defined function, so method-style calls also work:

```ntnt
"hello".len()           // ≡ len("hello") — works
text.split(",")         // ≡ split(text, ",") — works
5.double()              // works for user-defined fn double(x) too
```

Two rules to know:

- **Parens always mean a call.** `m.keys` (no parens) reads the map key
  `"keys"` (None if missing); `m.keys()` always calls `keys(m)`, even when a
  `"keys"` key exists in the map.
- **Closures stored in map values are not dot-callable.** `m.f(10)` fails with
  E007 `Undefined function: f` because the parens make it a UFCS lookup for a
  function named `f`. Bind first: `let f = m.f` then `f(10)`.

**Unknown methods are caught early with a bridge back to the real function.**
`ntnt lint` warns (rule `unknown_method`; error in strict mode) when a
dot-call names a method that no defined or imported function backs, and the
runtime E007 shows the closest match plus the free-function form:

```text
error[E007]
  = Undefined function: length
  help: Did you mean 'len'?
  hint: NTNT methods resolve to free functions — try len(s)
```

Common method names from other languages are mapped directly: `length`,
`size`, `count` → `len`; `to_string`/`to_str` → `str`; `append` → `push`;
`upper`/`lower` → `to_upper`/`to_lower`.

**When to use dot vs brackets on maps:**
- **Dot notation** for static keys known at write time: `req.params.id`
- **Bracket notation** for dynamic keys or keys with special characters: `req.headers["content-type"]`, `row[column_name]`

Use the pipe operator `|>` for readable left-to-right data transformations:

```ntnt
import { split, join, trim, to_lower } from "std/string"

// Pipe passes left side as FIRST argument to right side
let result = "  Hello World  " |> trim |> to_lower |> split(" ") |> join("-")
// Equivalent to: join(split(to_lower(trim("  Hello World  ")), " "), "-")

// Works with any function (builtin or user-defined)
fn double(x) { return x * 2 }
let n = 5 |> double  // 10

// Extra arguments: x |> f(a, b) becomes f(x, a, b)
let parts = "a,b,c" |> split(",")  // split("a,b,c", ",")
```

### 7. Mutable Variables Need `mut`

```ntnt
// CORRECT
let mut counter = 0
counter = counter + 1

// WRONG
let counter = 0
counter = 1  // ERROR: immutable
```

Lists and maps are copied when you assign or pass them. Changing the copy leaves the original alone:

```ntnt
let mut players = [map { "x": 1 }]
let mut p = players[0]
p["x"] = 42                 // changes only p
players[0] = p              // store it back,
players[0]["x"] = 42        // or change the original directly
```

`ntnt lint` warns when a function changes a copy and never uses it.

### 8. Anonymous Functions / Closures

Use `fn(params) { body }` in expression position for inline callbacks:

```ntnt
// Single-expression body (implicit return)
let double = fn(x) { x * 2 }

// Multi-statement body
let process = fn(item) {
    let cleaned = trim(item)
    return to_lower(cleaned)
}

// With type annotations
let multiply = fn(a: Int, b: Int) -> Int { a * b }

// Inline with higher-order functions
let evens = filter(nums, fn(x) { x % 2 == 0 })
let doubled = transform(nums, fn(x) { x * 2 })

// Closures capture enclosing variables
let threshold = 10
let above = filter(nums, fn(x) { x > threshold })

// Nested closures (currying)
let make_adder = fn(x) { fn(y) { x + y } }
let add5 = make_adder(5)
print(add5(10))  // 15

// Immediate invocation
let result = fn(x) { x + 1 }(5)  // 6

// WRONG - pipe-style lambdas don't exist
let f = |x| x * 2               // Use fn(x) { x * 2 }
```

Closures retain their lexical bindings, including mutable captures and functions
declared later in the same scope. Unreachable closure/environment cycles are
reclaimed automatically, both in long-lived interpreters and when a task or
interpreter exits; no application cleanup call or GC setting is required. Escaped
callbacks, registered routes and module exports keep their captures alive. General
cross-scope collection is allocation-budgeted, not an immediate-finalizer promise;
continue to close resources explicitly when their API requires it.

### 9. No Semicolons — Use Newlines

NTNT uses newlines as statement separators. **Never use semicolons** — `;` silently corrupts parser state and causes errors on unrelated lines.

```ntnt
// CORRECT — newlines separate statements
let x = 1
let y = 2
print(x + y)

// WRONG — semicolons corrupt the parser
let x = 1; let y = 2; print(x + y)
```

### 10. `otherwise` Blocks MUST Diverge

The `otherwise` block must use `return`, `break`, or `continue` — it cannot yield a value directly.

```ntnt
// CORRECT — block diverges with return
let data = parse_json(req) otherwise {
    return status(400, "Bad JSON: #{err}")
}

// CORRECT — single-expression form with return
let user = find(id) otherwise return not_found()

// WRONG — yielding a value without return
let data = parse_json(req) otherwise {
    status(400, "Bad JSON")  // Missing return!
}

// WRONG — return-then-otherwise is a parse error
return parse_json(req) otherwise { return status(400, "err") }
// FIX: use let binding
let data = parse_json(req) otherwise { return status(400, "err") }
return data
```

### 11. Module-Level `let` Doesn't Support `map {}` Literals

Top-level `let` bindings in lib files cannot use `map {}`. Use arrays instead, or move the map inside a function.

```ntnt
// WRONG — fails at module level
let CONFIG = map { "timeout": 30, "retries": 3 }

// CORRECT — use an array of pairs or a function
let CONFIG_KEYS = ["timeout", "retries"]

fn get_config() {
    return map { "timeout": 30, "retries": 3 }
}
```

### 12. `for..in` Skips Non-Collections Silently

Iterating over a non-collection value (string, nil, number) does zero iterations instead of crashing. Use `chars()` for string character iteration.

```ntnt
// WRONG — does nothing, no error
for c in "hello" { print(c) }

// CORRECT — use chars() for string iteration
import { chars } from "std/string"
for c in chars("hello") { print(c) }
```

### 13. Default Parameter Values

Functions and lambdas support default values for parameters. Parameters with defaults must come after all required parameters:

```ntnt
// Basic default
fn greet(name = "World") {
    return "Hello, #{name}!"
}
greet()        // "Hello, World!"
greet("Alice") // "Hello, Alice!"

// Multiple defaults — required params first
fn paginate(items, page = 1, per_page = 25) {
    // items is required, page and per_page are optional
}
paginate("users")           // page=1, per_page=25
paginate("users", 2)        // page=2, per_page=25
paginate("users", 3, 10)    // page=3, per_page=10

// With type annotations
fn add(a: Int, b: Int = 10) -> Int {
    return a + b
}

// Defaults can reference earlier parameters
fn make_range(start = 0, end = start + 10) {
    return "#{start}..#{end}"
}
make_range()     // "0..10"
make_range(5)    // "5..15"

// Works with contracts
fn divide(a, b = 1)
    requires b != 0
{
    return a / b
}

// WRONG - required params after defaults
fn bad(a = 1, b) { }  // Parse error!
```

The type checker infers parameter types from default expressions when no type annotation is provided.

### 14. If-Expressions (Conditional Values)

`if`/`else` can be used in expression position to return a value. Both branches are single expressions, and `else` is required:

```ntnt
// Basic if-expression
let x = if a > b { a } else { b }

// In function arguments
print(if debug { "verbose" } else { "summary" })

// In return statements
return if found { json(data) } else { not_found() }

// Else-if chains
let label = if x > 0 { "positive" } else if x == 0 { "zero" } else { "negative" }

// Nested
let result = if outer { if inner { 1 } else { 2 } } else { 3 }

// WRONG - else is required for if-expressions
let x = if true { 1 }  // ERROR: If-expressions require an else branch

// Block expressions in branches (v0.4.6+) — multi-statement, last expression is the value
let result = if condition {
    let temp = compute()
    let adjusted = temp * 2
    adjusted + 1
} else {
    default_value()
}
```

### 15. Destructuring Assignment

Map, array, and nested destructuring in `let` bindings, `match`, `for` loops, and function parameters:

```ntnt
// Map destructuring
let { name, age } = map { "name": "Alice", "age": 30 }

// Rename fields
let { name: n } = map { "name": "Alice" }

// Nested destructuring
let { user: { name } } = map { "user": { "name": "Bob" } }

// Works with structs
struct User { name: String }
let u = User { name: "Eve" }
let { name } = u

// Array destructuring
let [a, b, c] = [1, 2, 3]

// Rest patterns with ...
let [first, ...rest] = [1, 2, 3, 4]    // first=1, rest=[2,3,4]
let { name, ...other } = map { "name": "A", "age": 30 }  // other={"age": 30}

// For-loop destructuring
import { entries } from "std/collections"
for [k, v] in entries(data) {
    print("#{k}=#{v}")
}
for { name } in users {
    print(name)
}

// Map destructuring in match
match data {
    { name, age } => print("#{name} is #{age}"),
    _ => print("no match")
}

// Function parameter destructuring
fn greet({ name, email }) {
    print("Hello #{name} (#{email})")
}

fn first_two([a, b, ...rest]) {
    print("#{a}, #{b}")
}

// With type annotation
fn process({ name, email }: Map) {
    print("#{name}: #{email}")
}
```

### 16. Regex Capture Groups

Extract capture groups from regex matches:

```ntnt
import { capture_pattern, capture_all_pattern, capture_named_pattern } from "std/string"

// Single match with groups (index 0 = full match)
let groups = capture_pattern("Bear Lake (1042)", r"(.+) \((\d+)\)")
// groups = Some(["Bear Lake (1042)", "Bear Lake", "1042"])

// All matches with groups
let all = capture_all_pattern("2024-01 and 2025-02", r"(\d{4})-(\d{2})")
// all = [["2024-01", "2024", "01"], ["2025-02", "2025", "02"]]

// Named groups as map keys (use (?P<name>...) syntax)
let m = capture_named_pattern("2024-01-15", r"(?P<year>\d{4})-(?P<month>\d{2})-(?P<day>\d{2})")
// m = Some({"0": "2024-01-15", "year": "2024", "month": "01", "day": "15"})
```

### 17. `??` Precedence: Lower Than `[]`

The null-coalescing operator has lower precedence than bracket access. This is a common footgun:

```ntnt
// WRONG — when query_params exists, returns the entire map (not the "status" value);
// when query_params is None, silently falls through to "all" and hides the problem:
let x = req["query_params"] ?? map {}["status"] ?? "all"

// RIGHT — split into two lines:
let params = req["query_params"] ?? map {}
let status_filter = params["status"] ?? "all"
```

### 18. `[]` Returns None on Type Mismatch

Index access on a non-collection returns `None` instead of crashing (v0.3.17+):

```ntnt
42["key"]          // → None (not TypeError)
true["field"]      // → None
```

Use `??` as a universal safety net: `val["key"] ?? default`.

### 19. `for..in` Skips Non-Collections Silently

Iterating over a non-collection (string, int, None) does zero iterations with a dev-mode warning:

```ntnt
for c in "hello" { print(c) }   // Does nothing — use chars("hello") instead
for x in None { print(x) }      // Does nothing — no crash
```

### 20. Module-Level `let` Doesn't Support `map {}` Literals

`let X = map { ... }` at the top level of a library file fails. Use arrays or move maps inside functions:

```ntnt
// WRONG — at module top level:
let CONFIG = map { "timeout": 30 }

// RIGHT — wrap in a function:
fn get_config() { return map { "timeout": 30 } }

// RIGHT — arrays work at top level:
let ALLOWED = ["admin", "editor"]
```

---

## HTTP Server Pattern

**CRITICAL:** Routing functions are GLOBAL BUILTINS. Only response builders need importing.

Builtins are ordinary bindings, so a same-named definition or import shadows them (higher-order helpers, templates, routes, `std/fs` functions). If you need `std/kv` `get`, import it as `get as kv_get`; otherwise `get("/path", h)` calls the KV function. `ntnt lint` reports this as `import_shadows_route`. Builtins are also values: `let f = filter`, `xs.filter(p)`, passing `transform` to a function and using them inside `spawn` all work.

```ntnt
// ONLY import response builders
import { json, html, parse_form, parse_json } from "std/http/server"

// Handler function (named functions recommended for routes)
// Use Request/Response types for fully typed handlers
fn get_user(req: Request) -> Response {
    let id = req.params["id"]
    return json(map { "id": id })
}

// Routes - global builtins, {param} auto-detected
get("/users/{id}", get_user)
post("/users", create_user)

// Static files
serve_static("/static", "./public")

// Server lifecycle
on_shutdown(fn() {
    print("Cleaning up...")
})

listen(8080)  // Starts with hot reload enabled
```

**Request object properties** (type `Request` — all fields typed):
```ntnt
req.method        // String: "GET", "POST"
req.path          // String: "/users/123"
req.params        // Map<String, String>: route params
req.query_params  // Map<String, String>: query string params
req.headers       // Map<String, String>: headers map
req.body          // String: raw body
req.ip            // String: legacy client IP (first X-Forwarded-For hop; spoofable)
req.client_ip     // String: trusted client IP (forwarded header only from NTNT_TRUSTED_PROXIES)
req.peer_ip       // String: TCP peer address
req.id            // String: server-generated request ID; inbound X-Request-ID is in req.headers
```

**Accessing request data** (dot reads properties, brackets for dynamic/special keys):
```ntnt
req.params.id              // dot for static keys
req.params["id"]           // bracket form also works
req.query_params.page      // dot for simple keys
req.headers["content-type"] // brackets required (hyphenated key)
```

**Common mistakes:**
```ntnt
// WRONG - Do NOT import routing functions
import { listen, get, post } from "std/http/server"

// WRONG - Pipe-style lambdas don't exist; use fn() syntax
get("/users/{id}", |req| { ... })
// OK (but named handlers preferred for routes for readability)
get("/health", fn(req) { json(map { "ok": true }) })

// WRONG - These don't exist as properties
req.json       // Use parse_json(req) — a transform function
req.form       // Use parse_form(req) — a transform function
```

### Declarative Server Block Syntax

For cleaner route definitions, use the `server` block syntax:

```ntnt
import { json, html } from "std/http/server"

fn home(req) { return html("<h1>Welcome</h1>") }
fn get_user(req) { return json(map { "id": req.params.id }) }
fn create_user(req) { return json(map { "created": true }, 201) }
fn admin_dashboard(req) { return html("<h1>Admin</h1>") }
fn logger(req) { print("Request: #{req.method} #{req.path}") }

server 8080 {
    static "/assets" from "./public"
    cors map { "origins": ["*"] }
    middleware [logger]

    GET / -> home
    GET /users/{id: Int} -> get_user
    POST /users -> create_user

    group "/admin" {
        middleware [require_admin]
        GET / -> admin_dashboard
    }
}
```

**Key features:**
- **Typed route parameters**: `{id: Int}` validates the parameter is an integer, returning 400 Bad Request on type mismatch
- **Route groups**: `group "/prefix" { ... }` groups routes with a common prefix
- **Directives**: `static`, `cors`, `middleware` configure server behavior
- **Route conflict detection**: Ambiguous routes like `GET /users/{id}` and `GET /users/{name}` are detected at startup

**Typed parameters:**
| Type | Validation |
|------|------------|
| `Int` | Must be a valid integer |
| `Float` | Must be a valid float |
| (none) | String (no validation) |

### Environment Variables

| Variable | Values | Description |
|----------|--------|-------------|
| `NTNT_ENV` | `production`, `prod` | Disables hot-reload for better performance |
| `NTNT_STRICT` | `1`, `true` | Blocks execution on type errors (runs type checker before `ntnt run`) |
| `NTNT_ALLOW_PRIVATE_IPS` | `true` | Allows `fetch()` to connect to private/internal IPs (see below) |
| `NTNT_NETMON_ENABLE` | `1`, `true`, `yes`, `on` | Explicitly enables `std/netmon` protocol calls for the process |
| `NTNT_NET_ALLOW_PRIVATE` | `1`, `true`, `yes` | Process-level opt-in for `std/net` and `std/netmon` calls to private/internal targets; calls still need `allow_private: true` |
| `NTNT_PROCESS_ENABLE` | `1`, `true`, `yes`, `on` | Explicitly enables native `std/process` execution |
| `NTNT_PROCESS_ALLOW` | platform-delimited paths | Optionally restricts `std/process` to exact canonical executable paths |
| `NTNT_WORKERS` | `1` (dev) / CPU cores, up to 8 (prod) | Number of interpreter worker threads. Each runs one request at a time, so if handlers wait on slow services, set more. Each worker uses its own memory. |

Host security policy comes from the environment that starts `ntnt`, read before application code runs: `NTNT_PROCESS_ENABLE`, `NTNT_PROCESS_ALLOW`, the `fetch()` SSRF settings (`NTNT_SSRF_PROTECTION`, `NTNT_ALLOW_LOCALHOST`, `NTNT_ALLOW_PRIVATE_IPS`, `NTNT_BLOCKED_HOSTS`), `NTNT_NET_ALLOW_PRIVATE`, `NTNT_NETMON_ENABLE` and every `NTNT_SECRETS_*` key. `load_env` skips these keys with a warning, so put them in the shell, service unit or container environment, not in `.env`.

```bash
# Development (default) - hot-reload enabled, single worker
ntnt run server.tnt

# Production - hot-reload disabled, multi-worker
NTNT_ENV=production ntnt run server.tnt

# Custom worker count
NTNT_WORKERS=4 ntnt run server.tnt
ntnt run server.tnt --workers 4     # same, via CLI flag
```

**Workers parallelize blocking I/O.** Each worker is an independent
interpreter consuming the shared request queue: while one worker waits on a
DB query or `fetch()`, the others keep handling requests. A DB-heavy app that
serializes on one worker gets near-linear gains from more (8 concurrent
200ms-blocking requests: 1.6s on 1 worker, 0.4s on 4). Crashed workers are
respawned automatically; the main worker ends only the request that crashed it.
In production, a worker starts only with the code the
server started with. If those `.tnt` files changed on disk, it stays out of service
and the log names the file. The other workers keep serving; restart the server to
run the new code. Files that a handler imports later are not compared, so restart
the server after any edit. With `NTNT_WORKERS>1` outside production, only
worker 0 hot-reloads — restart to propagate edits to all workers. A reload
adds std/auth path rules (`require_auth(path)`, `protected_paths`) but never
removes one; restart to remove a rule.

**Hot-reload** watches your `.tnt` files and imported modules for changes, automatically reloading on the next request. Disable in production for zero filesystem overhead per request.
If an edit fails validation before setup starts, the last complete setup can
still serve requests. If setup starts and fails, requests reaching the
reloading worker return HTTP 503 until setup succeeds again. Check the server
log and fix the source; you do not need to restart a single-worker server.

### SSRF Protection (`fetch()` Private IP Blocking)

By default, `fetch()` blocks requests to private/internal IP ranges (`10.x`, `172.16-31.x`, `192.168.x`, `100.64-127.x` for Tailscale, `127.x`, `localhost`). This prevents Server-Side Request Forgery attacks.

**In Docker**, this blocks inter-container HTTP calls made with `fetch()` (e.g., calling a sidecar service at `172.19.0.1:8889`). Set `NTNT_ALLOW_PRIVATE_IPS=true` to allow `fetch()` to call those targets:

```yaml
# docker-compose.yml
services:
  ntnt:
    environment:
      - NTNT_ALLOW_PRIVATE_IPS=true
```

⚠️ Only enable this when your app needs to call internal services. Keep disabled in public-facing apps that don't need internal network access.

### Response Builder Functions

All response builders are imported from `std/http/server`:

| Function | Description | Example |
|----------|-------------|---------|
| `json(data, status?)` | JSON response (default 200) | `json(map { "ok": true })` |
| `html(content, status?)` | HTML response | `html("<h1>Hello</h1>")` |
| `text(content, status?)` | Plain text response | `text("OK")` |
| `send_file(path, options?)` | Stream a file from disk | `send_file("files/archive.zip")` |
| `redirect(url, status?)` | Redirect (default 302) | `redirect("/login")` |
| `status(code, body)` | Custom status with body | `status(404, "Not found")` |
| `not_found()` | 404 response with the text `Not Found`. For your own text, use `status(404, body)` | `not_found()` |
| `error(body?)` | 500 response | `error("Server error")` |

**Low-level response function:**

For full control, use `response(status, headers, body)`:

```ntnt
import { response } from "std/http/server"

fn custom_handler(req) {
    return response(
        201,
        map { "Content-Type": "application/json", "X-Custom": "value" },
        "{\"created\": true}"
    )
}
```

### Serving a file from a handler

Use `send_file` when a route needs to choose a file or check access before serving it. Choose a trusted path on the server. Passing a request parameter directly to `send_file` can expose files outside the intended directory.

```ntnt
import { send_file } from "std/http/server"

get("/report", fn(req: Request) {
    return send_file("reports/latest.pdf", map {
        "content_type": "application/pdf",
        "download_name": "Résumé.pdf",
        "max_age": 60
    })
})
```

Paths resolve relative to the server script, just like `std/fs`. Absolute paths also work. The handler returns a description. Both `ntnt run` and `ntnt test` open the file when sending the response, so a file removed before then gets a 404.

The default type is `application/octet-stream`. Set `download_name` to a filename without directory separators or control characters to request an attachment. The server sends a UTF-8 filename and an ASCII fallback. Caching defaults to `private, no-cache`. Set `max_age` to a non-negative integer to allow private caching for that many seconds.

Every file type supports a single GET byte range (206, or 416 past the end). HEAD returns the full length without a body. The server sends `X-Content-Type-Options: nosniff` and never gzips a file response. File errors, including 404 and 416, use `private, no-store` even with a public `response_headers` default.

On Unix, clients can revalidate with `If-None-Match` using a weak ETag derived from the open file's device, inode, change time, size and modification time. Publish updates by renaming a new file over the old one. In-place edits can escape detection if all those values stay the same. The server omits the ETag when file identity or change time is unavailable, including on non-Unix platforms.

`Last-Modified` reports the file timestamp when available. A handler can serve different files at the same URL, so `send_file` does not return 304 on `If-Modified-Since` alone. A weak ETag cannot verify byte-for-byte identity. A GET with `Range` and `If-Range` falls back to the full file.

### HTTP Client (`std/http`)

`fetch()` accepts one or two arguments:

```ntnt
import { fetch, download } from "std/http"

// Simple GET (string argument)
let resp = fetch("https://api.example.com/data")

// POST with options map (url inside the map)
let resp = fetch(map {
    "url": "https://api.example.com/users",
    "method": "POST",
    "json": map { "name": "Alice", "age": 30 }
})

// Two-argument form: URL + options (v0.4.4+)
let resp = fetch("https://api.example.com/users", map {
    "method": "POST",
    "json": map { "name": "Alice", "age": 30 }
})

// POST with form body
let resp = fetch(map {
    "url": "https://api.example.com/submit",
    "method": "POST",
    "form": map { "field": "value" }
})

// Custom headers
let resp = fetch("https://api.example.com/data", map {
    "headers": map { "Authorization": "Bearer #{token}" }
})
```

Both `fetch(map { "url": url, ... })` and `fetch(url, map { ... })` work. The two-argument form is typically more natural.

### Network/IPAM Helpers (`std/net`)

`std/net` provides deterministic IPv4/IPv6 CIDR helpers, protocol-honest ICMP ping, TTL-stepped traceroute, explicit TCP connect probes, bounded port scans, high-level reachability, DNS lookups, and TLS certificate inspection:

```ntnt
import { ip_parse, subnet_contains, subnet_split, subnet_summarize, tcp_connect, port_scan, reachable, dns_lookup, dns_reverse } from "std/net"

let info = unwrap(ip_parse("192.168.1.0/24"))
let contains = unwrap(subnet_contains("10.0.0.0/8", "10.42.0.0/16"))
let children = unwrap(subnet_split("192.168.1.0/24", 28))
let summary = unwrap(subnet_summarize(["10.0.0.0/25", "10.0.0.128/25"]))
let tcp = unwrap(tcp_connect("example.com", 443))
let ports = unwrap(port_scan("example.com", [80, 443], map { "timeout_ms": 500 }))
let reachability = unwrap(reachable("example.com", map { "tcp_ports": [8080] }))
let records = unwrap(dns_lookup("example.com", "A"))
let ptr_names = unwrap(dns_reverse("8.8.8.8"))
// TLS inspection performs a network connection; use it in opt-in examples.
// let cert = unwrap(tls_info("example.com"))
```

These helpers return `Result<..., String>`; use `unwrap(...)` for quick scripts/examples, or `match`/`otherwise` when the app should handle invalid input or policy denial.

`ip_parse()` supports IPv4 and IPv6. Large IPv6 address counts are returned as strings so `/64` and larger networks do not overflow integer values.

`ping()` is ICMP-only and does **not** silently fall back to TCP ports. It uses native ICMP sockets (unprivileged datagram ICMP when the OS allows it, raw ICMP as fallback); when no ICMP socket can be opened (e.g. missing permissions) it returns `Err(String)`, while unreachable targets return `Ok` with failed attempts. Defaults: `count` 1 (max 10), `timeout_ms` 2000, `interval_ms` 0 (max 5000). If an app intentionally wants a single TCP port check, use `tcp_connect(host, port, opts?)`. If it wants a high-level “is this host reachable somehow?” check, use `reachable(host, opts?)`; it probes ICMP plus TCP ports 80 and 443 by default, and `tcp_ports` adds more explicit TCP ports.

For repeated measurements in a running task or worker, use `ping_open(target, options?)`,
`ping_probe(handle, timeout_ms?)`, and `ping_close(handle)`. Each returns a `Result`.
See [the complete task example](../examples/persistent-icmp.tnt) for error handling,
cleanup, and explicit recovery from expiry. Open **inside** the task/worker; captured
handles, channel values and JSON/job payloads cannot carry this authority.

`ProbeHandle` is opaque. Aliases in one owner share a socket and a logical counter;
`ping_probe` sends one request, with no retries, using the next 16-bit wire sequence.
Open sends nothing and pins the first address in resolver order after checking **all**
resolved addresses against target policy. If that address cannot be opened, open fails;
there is no address fallback, re-resolution or automatic reopen. IPv4/IPv6 use the
same native datagram-first/raw-fallback setup as `ping`; raw normally needs `CAP_NET_RAW`.

Open options are `idle_timeout_ms` (1000–86400000, default 60000) and `allow_private`
(Bool, also requiring `NTNT_NET_ALLOW_PRIVATE=1`). Batch options are rejected.
The probe timeout is 50–30000 ms, default 1000, for the whole send/wait operation.
A successful result has `status` (`reply`, `timeout`, `target_error`), `probe_id`,
`seq`, `target_addr`, and `reachable`. `from`, `ttl`, `latency_ms`, and `error` appear
only when applicable; non-replies have no latency. Kernel/local errors return
`Err("backend: ...")` and close the session instead of fabricating a timeout.
Full per-probe payload correlation prevents stale replies across sequence rollover.
Error quotations without the full correlation payload are ignored; on platforms
that surface only uncorrelated kernel errors these become backend errors.

The idle lease renews after a reply, timeout or target error. An active probe is
protected from idle expiry. A shared reaper closes unused sockets even if aliases
or closure cycles remain, within one second of expiry subject to runtime scheduling.
Probe entry also checks expiry atomically, so a late call cannot revive a handle.
There are at most 128 live/reserved sockets per process. Closed/expired handles do
not consume capacity. Stable error prefixes are `invalid_argument:`, `policy:`,
`capacity:`, `backend:`, `ownership:`, `expired:`, `closed:`, `busy:`, and `cancelled:`.
Denied execution modes raise `capability:` errors.

Close is idempotent across aliases and cancels an active probe. Socket calls are
nonblocking; close does not wait for the probe deadline (normally within 50 ms,
subject to OS scheduling), and the probe observes cancellation at its next 5 ms
checkpoint. Last-owner drop, owning interpreter/task/worker teardown and runtime
shutdown also release sockets. Each job invocation has its own scope, cleaned on
success, error and unwind without closing another job's or worker's resources.
Normal, Worker and Job modes are supported; HotReload and UnitTest/native assertion
execution are denied explicitly. Handles are process-local and never survive worker
replacement. Applications own scheduling, storage and the decision to reopen.

`net_capabilities()` reports which probe paths the current process can use without sending any traffic — useful to check whether `ping()` can work before probing:

```ntnt
import { net_capabilities } from "std/net"

let caps = net_capabilities()
if caps.ping {
    print("ICMP echo available")
} else {
    print("use tcp_connect()/reachable(), or grant CAP_NET_RAW")
}
```

The map contains `ping` (true when any ICMP echo path is available), `traceroute` (true when a raw ICMP path is available for either family; ICMP traceroute is cross-platform), `traceroute_udp` and `traceroute_tcp` (Linux only — their probe send/reply handling is validated there; `traceroute_tcp` also needs a raw TCP socket), `icmpv4_datagram`, `icmpv4_raw`, `icmpv6_datagram`, `icmpv6_raw`, and `tcp` booleans. It returns a plain `Map` rather than a `Result` because detection itself cannot fail. The `ping`/`traceroute` flags are convenience aggregates; if you target a specific family check the per-family flag (e.g. `icmpv6_raw`), since a host may resolve only to a family whose raw socket is unavailable — the probe call then returns a clear `Err` naming the missing capability.

`traceroute(host, opts?)` traces the network path to a host with TTL-stepped native probes. The `method` option selects the protocol: `"icmp"` (default, echo requests, cross-platform), `"udp"` (datagrams to an unused port; reached on ICMP Port Unreachable), or `"tcp"` (SYNs to a real port; reached on SYN-ACK/RST — the variant most likely to pass firewalls). All methods **require a raw ICMP socket** for intermediate hops (usually `CAP_NET_RAW`; in Docker add `cap_add: [NET_RAW]`); `"udp"` and `"tcp"` are **Linux-only** (and `"tcp"` additionally needs a raw TCP socket). When the required capability is missing the call returns `Err(String)` rather than degrading — check the matching `net_capabilities()` flag first. Options: `method` (default `"icmp"`), `port` (default TCP 80 / UDP 33434), `max_hops` (default 30, max 64), `timeout_ms` (default 8000, a global budget across all hops), `allow_private`.

```ntnt
import { net_capabilities, traceroute } from "std/net"

let caps = net_capabilities()
if caps.traceroute_tcp {
    // TCP-SYN trace — best for paths that drop ICMP/UDP
    let trace = unwrap(traceroute("example.com", map { "method": "tcp", "port": 443, "max_hops": 16 }))
    // trace.reached, trace.target_addr, trace.method, trace.hop_count
    for hop in trace.hops {
        // hop.hop, hop.reached, hop.timed_out, and optional hop.from / hop.latency_ms / hop.error
        print(hop)
    }
} else if caps.traceroute {
    let trace = unwrap(traceroute("example.com", map { "max_hops": 16 }))
    print(trace.hops)
}
```

Each hop reports the responding router (`from`, `latency_ms`), a timeout (`timed_out: true`), or a terminal ICMP error (`error`); the trace stops at the destination (`reached: true`), on a terminal error, or at `max_hops`.

```ntnt
let tcp = tcp_connect("example.com", 443, map { "count": 5 })

let reachability = reachable("example.com", map {
    "tcp_ports": [8080],
    "count": 5
})
```

`tcp_connect()` and `reachable()` support optional `count` (1-10), `timeout_ms`, and `interval_ms`, returning per-attempt results plus `sent`, `received`, `failed`, and `loss_percent` summary fields. For `reachable()`, `timeout_ms` is a per-TCP-port budget across that port's resolved addresses, so a multi-port check can spend up to `timeout_ms × number_of_tcp_ports` before declaring all TCP fallbacks failed.

`port_scan(host, ports, opts?)` scans an explicit `Array<Int>` of TCP ports. It rejects duplicate, invalid, or overly large port lists, clamps `concurrency`, applies the same private-target safety policy as `tcp_connect()`, and returns results sorted by port. Its `timeout_ms` is also a per-port budget across that port's resolved addresses; `concurrency` controls how many ports are probed at once, not how many resolved addresses get independent timeout budgets:

```ntnt
let scan = port_scan("example.com", [22, 80, 443], map {
    "timeout_ms": 500,
    "concurrency": 20
})
// Ok([map { "port": 22, "open": false, "reason": "connection refused" }, ...])
```

`dns_lookup(name, record_type?, opts?)` supports common data-bearing DNS record types, including `A`, `AAAA`, `MX`, `TXT`, `NS`, `CNAME`, `SOA`, `SRV`, `CAA`, `TLSA`, `HTTPS`, and `SVCB`. It returns `Ok([])` for ordinary no-answer DNS responses and `Err(String)` for invalid record types, invalid options, resolver configuration failures, or DNS transport failures. Record maps use the actual returned DNS type, so a resolver response that includes related records reports those records honestly instead of relabeling everything as the requested type. `dns_reverse(ip, opts?)` returns all PTR names as an array because PTR can legitimately have zero, one, or multiple names.

```ntnt
let a_records = dns_lookup("example.com", "A", map { "timeout_ms": 1000 })
let mx_records = dns_lookup("example.com", "MX", map { "timeout_ms": 1000 })
let txt_records = dns_lookup("example.com", "TXT", map { "timeout_ms": 1000 })
let ptr_names = dns_reverse("8.8.8.8", map { "timeout_ms": 1000 })
```

When passing `dns_lookup` options, include the record type explicitly: `dns_lookup(name, "A", opts)`. The shorter `dns_lookup(name)` form defaults to `A`; `dns_lookup(name, opts)` is intentionally rejected so the call shape stays unambiguous.

`tls_info(host, opts?)` opens a bounded TLS connection, returns the peer certificate metadata, and separately reports validation status. The result includes `subject`, `issuer`, common names, RFC3339 `not_before`/`not_after`, `days_left`, `san`, `serial`, `signature_algorithm`, `protocol`, `cipher`, `key_exchange_group`, `chain_len`, `valid`, and `validation_error`. The probe prefers `X25519MLKEM768` with compatible TLS 1.3 peers and also connects to classical-only peers. `key_exchange_group` is the name negotiated on this connection, or `None` when unavailable; it doesn't attest to what `fetch()`, PostgreSQL, or another client negotiated. Use `server_name` to override SNI/hostname verification when connecting by IP, and `port` for non-443 services:

```ntnt
let cert = tls_info("example.com", map { "timeout_ms": 1000 })
let by_ip = tls_info("93.184.216.34", map {
    "server_name": "example.com",
    "port": 443,
    "timeout_ms": 1000
})
```

Private/internal targets are denied by default. Monitoring apps must opt in at process scope **and** call scope:

```bash
NTNT_NET_ALLOW_PRIVATE=1 ntnt run monitor.tnt
```

```ntnt
let result = tcp_connect("10.0.0.5", 443, map { "allow_private": true })
```

Special-purpose and high-risk targets such as cloud metadata endpoints, multicast, broadcast, unspecified, and documentation ranges remain blocked even with private-network opt-in.

Do not pipe user-controlled hostnames directly into `std/net` calls in public web apps. `std/netmon` Slice 1 accepts literal IPv4/IPv6 targets only. The stdlib blocks the worst SSRF targets by default, but app-level validation is still required.

### Network Monitoring (`std/netmon`)

`std/netmon` begins with a gated, bounded SNMPv2c GET primitive. Every call requires `NTNT_NETMON_ENABLE=1`; Slice 1 accepts literal IPv4 and IPv6 targets only. Authentication and options are strict maps; the community must be an opaque `Secret`, never a plaintext string. NTNT's strict codec verifies the complete BER message, response version, community, request ID, PDU type, varbind count, and exact OID order before returning telemetry. Credential-bearing request and response buffers are zeroized after use. Those controls protect application handling and diagnostics, not the wire: SNMPv2c is unencrypted and lacks cryptographic integrity or peer authentication, so it belongs on trusted management networks or protected tunnels.

```bash
export NTNT_NETMON_ENABLE=1
export NTNT_NET_ALLOW_PRIVATE=1 # private/internal targets only
```

```ntnt
import { require_secret } from "std/secrets"
import { snmp_get } from "std/netmon"

let auth = map {
    "version": "2c",
    "community": require_secret("ROUTER_SNMP_COMMUNITY")
}

match snmp_get(
    "10.0.50.1",
    auth,
    [
        "1.3.6.1.2.1.1.1.0", // sysDescr.0
        "1.3.6.1.2.1.1.5.0"  // sysName.0
    ],
    map {
        "timeout_ms": 2000,
        "retries": 1,
        "allow_private": true
    }
) {
    Ok(result) => print(result["values"]),
    Err(error) => print("SNMP poll failed: " + error)
}
```

`snmp_get(target, auth, oids, opts?)` accepts 1–64 unique numeric OIDs and a literal IP target. Options are `port`, `timeout_ms`, `retries`, and `allow_private`; unknown fields are rejected. The timeout is one global budget covering request encoding, UDP send/receive, and retries. Requests are capped at 8 KiB and responses at 8 KiB. The result identifies both the requested `target` and checked `address`. Returned varbinds use stable `oid`, `type`, `value`, and optional `encoding` fields. `Counter64` values are decimal strings to avoid signed-integer overflow; binary values are hex encoded.

Private agents require `NTNT_NETMON_ENABLE=1`, `NTNT_NET_ALLOW_PRIVATE=1`, and `allow_private: true`. Special-purpose targets remain blocked, and transport is connected directly to the policy-checked literal address. Keep polling in jobs/workers rather than HTTP request handlers.

### JSON Body Parsing

Use `"json": map{...}` for JSON POST or `"form": map{...}` for form POST — auto-encodes and sets Content-Type.

### CORS (Cross-Origin Resource Sharing)

Configure CORS with `enable_cors()` — the same middleware runs in `ntnt run` and `ntnt test`:

```ntnt
// Allow all origins (default)
enable_cors()

// Restrict to specific origins
enable_cors(map {
    "origins": ["https://example.com", "https://app.example.com"],
    "methods": ["GET", "POST", "PUT", "DELETE"],
    "headers": ["Content-Type", "Authorization"],
    "credentials": true,
    "max_age": 86400
})
```

Also available as a directive in server blocks: `cors map { "origins": ["*"] }`.

### Default response headers

Call `response_headers` during application setup, before `listen()` or a `server` block. For example, keep a staging site and its assets out of search results:

```ntnt
import { get_env } from "std/env"
if (get_env("SITE_NOINDEX") ?? "") == "true" {
    response_headers(map { "X-Robots-Tag": "noindex, nofollow" })
}
response_headers(map { "Permissions-Policy": "camera=(), microphone=()" })
```

Defaults apply to dynamic responses, early middleware replies, static files, redirects and errors in both run and test modes. Existing response headers win, including a helper's own cache policy. Names match without regard to case. Later calls replace earlier defaults; conflicting spellings in one map are rejected. Values must be ASCII strings without CR or LF. The combined limit is 16 KiB including names and separators. Use cookie helpers for `Set-Cookie`; framing, connection and WebSocket handshake headers are reserved. The listener takes a snapshot at startup. Restart it to change these defaults; there is no per-request callback.

### Content Security Policy (CSP)

Configure CSP with `enable_csp()` (v0.4.4+):

```ntnt
// Sensible defaults (restrictive but practical)
enable_csp()

// Custom directives
enable_csp(map {
    "default-src": "'self'",
    "script-src": "'self' 'unsafe-inline'",
    "style-src": "'self' 'unsafe-inline' https://fonts.googleapis.com",
    "font-src": "'self' https://fonts.gstatic.com",
    "img-src": "'self' data: https:",
    "connect-src": "'self'",
    "frame-ancestors": "'none'"
})

// Disable CSP
enable_csp(false)
```

Default directives: `default-src 'self'`, `script-src 'self'`, `style-src 'self' 'unsafe-inline'`, `img-src 'self' data: https:`, `font-src 'self'`, `connect-src 'self'`, `frame-ancestors 'none'`, `base-uri 'self'`, `form-action 'self'`.

CSP is applied independently of `NTNT_SECURITY_HEADERS` — disabling security headers does not affect CSP configured via `enable_csp()`.

---

## Design by Contract

Use contracts to specify function behavior - they become automatic validation in HTTP routes:

```ntnt
// In HTTP routes:
// - Unhandled contract failures return 500. For a client error,
//   validate the request explicitly and return a 400 response.

fn create_user(req)
    requires len(req.body) > 0
    ensures result.status == 201 || result.status == 400
{
    let form = parse_form(req)
    let name = form["name"]

    if len(name) < 2 {
        return json(map { "error": "Name too short" }, 400)
    }

    return json(map { "created": true }, 201)
}
```

**Type Checking:** Contract expressions are statically checked by `ntnt lint`:
- `requires` and `ensures` clauses must evaluate to `Bool`
- In `ensures`, `result` is typed to the function's return type
- `old(expr)` returns the same type as `expr`
- Struct invariants are checked with field types in scope
- **Calls with literal arguments are checked against `requires` clauses**
  (rule `static_contract_violation`, error in strict mode): `divide(10, 0)`
  against `requires b != 0` is flagged at lint time as a guaranteed E004 —
  dynamic arguments and non-constant clauses are skipped, never guessed

**Contract violation diagnostics (E004):** when a contract fails at runtime,
the error points at the failing clause and shows the actual values it saw —
use them to fix the caller or the contract without re-running with prints:

```text
error[E004]
  --> server.tnt:2
  = Contract violation: Precondition failed in 'divide': b != 0
  --> Source context
   |
   1 | fn divide(a: Int, b: Int) -> Int
   2 |     requires b != 0
   3 |     ensures result * b == a
   |
  where: b = 0
  note: contract checked for call at line 7
```

- `-->` names the file and the line of the failing `requires`/`ensures` clause
- `where:` lists the current values of the variables the clause references
  (parameters, and `result` for `ensures`)
- `note:` gives the call site that triggered the check

This is the output of `ntnt run`. When a contract fails inside an HTTP handler, the log and the development error page leave out the `where:` values, because they can hold request data.

---

## Error Handling with Result/Option

### Compare the value inside

`get_env("MODE")` returns an Option. With `MODE=worker`, the answer is `Some("worker")`, not `"worker"`. Use `(get_env("MODE") ?? "") == "worker"` or `get_env("MODE") == Some("worker")`. A check like `mode != None` tests presence; it does not unwrap `mode`.

`ntnt lint` warns when it can prove this mistake in `==`, `!=`, a literal `match` arm or `includes()`. For a Result, handle `Err` with `otherwise` or match both variants. For `std/kv`'s `get`, the value inside `Ok` is itself an Option.

### The `?` Operator (Error Propagation)

The `?` operator unwraps `Ok`/`Some` values or early-returns `Err`/`None` from the enclosing function:

```ntnt
// ? flattens nested match pyramids into linear code
fn process_request(req) {
    let data = parse_json(req)?          // Err → early-return Err
    let valid = validate(data)?          // Err → early-return Err
    let result = save_to_db(valid)?      // Err → early-return Err
    return Ok(json(result))
}

// Also works with Option
fn find_user_email(id) {
    let user = find_user(id)?            // None → early-return None
    let email = user_email(user)?        // None → early-return None
    return Some(email)
}
```

**Behavior:**
- `Ok(v)?` → evaluates to `v`
- `Err(e)?` → early-returns `Err(e)` from the enclosing function
- `Some(v)?` → evaluates to `v`
- `None?` → early-returns `None` from the enclosing function

It works anywhere in an expression: in `save(load(text)?)`, `save` isn't called if `load` fails. In a contract clause or a template slot, `?` gives the `Err` or `None` itself, which counts as no.
- Non-Result/Option values pass through unchanged (gradual typing)

### The `??` Operator (Null Coalescing)

The `??` operator provides a default value when the left side is `None`:

```ntnt
// Map access returns None for missing keys — ?? provides a default
let name = user["name"] ?? "Anonymous"
let port = get_env("PORT") ?? "8080"

// Replaces verbose get_or() pattern:
// Before: let name = get_or(user, "name", "Anonymous")
// After:  let name = user["name"] ?? "Anonymous"

// Chain with ? for Result<Option<T>> (e.g., database queries):
// pg_query_one returns Result<Option<Map>>
// First ? unwraps Result (early-returns Err)
// Second ? unwraps Option (early-returns None)
fn get_user(id) {
    let row = pg_query_one(pg, "SELECT * FROM users WHERE id = $1", [id])? ?
    return Some(row)
}
```

### Indexing Semantics (out-of-bounds is loud)

Array and string indexing past the end is almost always a bug (off-by-one,
short `split()` result, missing regex group), so it is loud by type mode:

| Access | warn (default) | strict | forgiving |
|--------|----------------|--------|-----------|
| `arr[99]` / `"hi"[99]` out of bounds | `[WARN]` + `None` | error `E010` | silent `None` |
| `m["missing"]` map key absent | silent `None` | silent `None` | silent `None` |

Map missing-key stays silent by design — "optional key" is a legitimate idiom
(`req.params`, config maps); use `has_key()` to check existence.

Guarded access never warns or errors — the guard says None is expected:

```ntnt
let third = arr[2] ?? 0                       // suppressed: ?? is the safety net
let item = arr[i] otherwise { return None }   // suppressed: otherwise handles it
if len(arr) > 2 { print(arr[2]) }             // in bounds: nothing to report
```

**Behavior:**
- `Some(v) ?? default` → `v` (unwrapped)
- `None ?? default` → `default`
- Non-Option values pass through unchanged

### The `otherwise` Keyword (Inline Error Handling)

`otherwise` unwraps `Ok`/`Some` or runs a diverging block for `Err`/`None`. It also catches runtime errors (type mismatches, arithmetic errors, etc.) from the expression, converting them to `Err` values so the otherwise block can handle them. Unlike `?`, it handles errors at the call site with custom recovery logic:

```ntnt
// Block form — err is automatically bound to the error value
fn create_user(req) {
    let data = parse_json(req) otherwise {
        return status(400, "Invalid JSON: #{err}")
    }

    let saved = execute(db, "INSERT INTO users (name) VALUES ($1)", [data["name"]]) otherwise {
        return status(500, "Database error: #{err}")
    }

    return json(map { "created": true }, 201)
}

// Single-expression form (no braces needed)
fn get_user(req) {
    let user = find_user(req.params.id) otherwise return status(404, "User not found")
    return json(user)
}

// Catches runtime errors too — no more unhandled crashes
fn safe_compute(req) {
    let result = (some_value * 33) otherwise {
        return json(map { "error": "Computation failed: #{err}" }, 400)
    }
    return json(map { "result": result })
}

// In loops — use continue to skip, break to stop
for line in lines {
    let value = parse_line(line) otherwise {
        print("Skipping bad line: #{err}")
        continue
    }
    process(value)
}
```

**Behavior:**
- `Ok(v)` / `Some(v)` → binds `v` to the variable
- `Err(e)` / `None` → runs the otherwise block with `err` bound to `e` (or `Unit` for None)
- Runtime errors (type mismatches, etc.) → caught and converted to `Err`, then handled by the otherwise block with `err` bound to the error message
- The otherwise block **must diverge**: `return`, `break`, `continue`, or call a function that doesn't return
- Non-Result/Option values bind as-is (gradual typing)
- In dev mode, caught runtime errors emit a `[WARN]` to stderr for visibility

### When to Use Each

| Pattern | Use When |
|---------|----------|
| `?` operator | Propagating errors to the caller (library/internal code) |
| `otherwise` | Handling errors with specific recovery at the call site |
| `match` | Complex branching on multiple variants |
| `unwrap()` | Quick prototyping (panics on error) |

### Match for Explicit Handling

```ntnt
import { connect, query } from "std/db/postgres"

// Using match for explicit handling
let result = connect("postgres://...")
match result {
    Ok(db) => {
        // Use the connection
        let users = query(db, "SELECT * FROM users", [])
        match users {
            Ok(rows) => print("Found #{len(rows)} users"),
            Err(e) => print("Query failed: #{e}")
        }
    },
    Err(e) => print("Connection failed: #{e}")
}

// Using unwrap for quick prototyping (panics on error)
let db = unwrap(connect("postgres://..."))
let users = unwrap(query(db, "SELECT * FROM users", []))
```

---

## Validation (`std/validate`)

Declarative schema validation for form submissions, API payloads, and query
params. `validate()` returns `Ok(cleaned)` with coerced values (only schema
fields — unknown keys are dropped) or `Err(errors)` with one human-readable
message per failing field.

```ntnt
import { schema, validate, required, optional, email, min_value, max_value, min_length, one_of, matches, default } from "std/validate"
import { trim } from "std/string"
import { json, parse_form } from "std/http/server"

let user_schema = schema(map {
    "email": [required, email],
    "age": [required, int, min_value(13), max_value(120)],  // "25" is coerced to 25
    "name": [required, trim, min_length(1)],
    "role": [default("user"), one_of(["admin", "user", "editor"])],
    "phone": [optional, matches("^\\+?[0-9]{10,15}$")],
    "invite": [optional, fn(code) { code != "BANNED" }]     // bare fn = custom predicate
})

post("/users", fn(req) {
    match validate(user_schema, parse_form(req)) {
        Ok(user) => json(map { "created": true, "name": user["name"] }, 201),
        Err(errors) => json(map { "errors": errors }, 400)
    }
})
```

Rules run left to right per field; the first failure wins. Three kinds of
values compose in a rule list:

- **Validators from `std/validate`**: `required`, `optional`, `string`,
  `email`, `url`, `min_value(n)`, `max_value(n)`, `min_length(n)`,
  `max_length(n)`, `one_of([...])`, `matches(pattern)`, `default(value)`
- **Global conversion functions used directly** — `int`, `float`, `bool`,
  `str`, and `trim` from `std/string` — as coercion rules. Nothing needs to
  be imported from `std/validate` under those names, so the globals are
  never shadowed (this is why the bound validators are named `min_value`/
  `max_value`, not `min`/`max`).
- **Bare functions** as custom predicates: return `true`/`false`, a `String`
  error message, `Ok(transformed_value)`, or `Err(message)`.

Key semantics:

- **Fields are required by default** — absent fields error with "Required"
  unless the rules include `optional` (field omitted from output) or
  `default(v)` (value supplied, then remaining rules run on it)
- `required` also rejects `None` and empty strings (form fields submit `""`)
- Coercions accept form-style strings: `int` turns `"25"` into `25`, `bool`
  accepts `"true"/"1"/"yes"/"on"`
- Order matters: put `trim` before `min_length`, coercions before bounds

---

## Type System

NTNT uses **gradual typing** — type annotations are optional, and untyped code continues to work as before. When annotations are present, the type checker catches errors at lint time.

### Type Annotations

```ntnt
// Variable annotations
let name: String = "Alice"
let age: Int = 30
let scores: Array<Float> = [9.5, 8.2, 7.8]

// Function parameter and return types
fn greet(name: String) -> String {
    return "Hello, #{name}!"
}

// Default parameter values (with or without type annotations)
fn connect(host: String = "localhost", port: Int = 5432) -> String {
    return "#{host}:#{port}"
}

// No annotations required — these work fine
let x = 42
fn add(a, b) { return a + b }
```

### Available Types

| Type | Description | Example |
|------|-------------|---------|
| `Int` | Integer | `let x: Int = 42` |
| `Float` | Floating-point | `let x: Float = 3.14` |
| `Bool` | Boolean | `let x: Bool = true` |
| `String` | String | `let x: String = "hi"` |
| `Unit` | No value | Return type of `print()` |
| `Array<T>` | Array of type T | `let x: Array<Int> = [1, 2, 3]` |
| `Map<K, V>` | Map with typed keys/values | `let m: Map<String, Int>` |
| `Option<T>` | Optional value | `Some(42)` or `None` |
| `Result<T, E>` | Success or error | `Ok(value)` or `Err(msg)` |
| `Request` | HTTP request object | `fn handler(req: Request)` |
| `Response` | HTTP response object | `fn handler(req: Request) -> Response` |
| `T1 \| T2` | Union type | `Int \| String` |

### Generic-Aware Type Inference

The type checker tracks types through common operations:

- **`unwrap()`** — `unwrap(Optional<T>)` → `T`, `unwrap(Result<T, E>)` → `T`
- **Collection functions preserve element types** — `filter()`, `sort()`, `reverse()`, `slice()`, `concat()`, `push()` return `Array<T>` when given `Array<T>`
- **Element accessors return element type** — `first()`, `last()`, `pop()` on `Array<T>` return `T`
- **`flatten()`** — `flatten(Array<Array<T>>)` → `Array<T>` (unwraps one level)
- **Math functions preserve numeric type** — `abs()`, `min()`, `max()`, `clamp()` return `Int` or `Float` based on input
- **Map accessors return typed results** — `keys(Map<K, V>)` → `Array<K>`, `values(Map<K, V>)` → `Array<V>`, `get_key(Map<K, V>, key)` → `V`
- **Map index access** — `map["key"]` on `Map<K, V>` returns `V`
- **`transform()` infers callback return** — `transform(Array<T>, fn(T)->R)` → `Array<R>` when callback is a typed named function
- **`html()`, `json()`, `text()`, `redirect()`** — all return `Response`
- **`parse_json()`** — returns `Result<Map<String, Any>, String>` (unwrap gives a map). JSON `null` becomes `None`.
- **`json()` and `stringify()`** — write `Some(x)` and `Ok(x)` as `x`, and `None` as `null`. An `Err` is written as its text, with a warning.
- **`fetch()`** — returns `Result<Response, String>` (unwrap gives `Response`)
- **`parse_datetime()`** — returns `Result<Int, String>`
- **`parse_csv()`** — returns `Array<Array<String>>`
- **Match arm narrowing** — `Ok(data)` on `Result<T, E>` binds `data` as `T`; `Some(x)` on `Option<T>` binds `x` as `T`; struct patterns bind field types
- **Cross-file imports** — `import { foo } from "./lib/utils"` resolves function signatures from the imported `.tnt` file
- **Circular import detection** — if files form an import cycle (e.g. `a.tnt → b.tnt → a.tnt`), a warning is emitted showing the exact chain

### What the Type Checker Catches

The type checker runs during `ntnt lint` and `ntnt validate`, and reports:

- **Argument type mismatches**: passing `Int` where `String` is expected
- **Wrong argument count**: calling `f(a, b)` with one argument
- **Return type mismatches**: returning `String` from a function declared `-> Int`
- **Let binding mismatches**: `let x: Int = "hello"`

```ntnt
fn greet(name: String) -> String {
    return "Hello, #{name}!"
}

greet(42)  // Type error: expected String, got Int
```

### What It Does NOT Catch (Gradual Typing)

- Untyped parameters default to `Any` — compatible with everything
- Functions without return type annotations skip return checking
- Cross-file types from imported `.tnt` modules use `Any`
- No flow-sensitive narrowing (e.g., checking `None` before access)

**This means existing untyped code produces zero type errors.**

Type checking strictness is controlled by `NTNT_TYPE_MODE` and `NTNT_LINT_MODE` — see [Type Safety Modes](#type-safety-modes-v040) above.

---

## Database Pattern

### SQL-first catalog, plans and execution (`ntnt db`)

For an explicitly configured PostgreSQL or SQLite target, use:

```bash
ntnt db status --target development --json
ntnt db plan --target development --json --out review.json
ntnt db verify --target development --against review.json --json
```

**New project?** Run `ntnt db init --engine sqlite` (or `--engine postgresql`) to
declare `[databases.app]` with its secret names (never values) in `ntnt.toml` and
create `migrations/`, then `ntnt db new initial` to create
`migrations/0001_initial.sql`. Neither command needs a secret or a connection, and
neither overwrites a file. Then follow
[Database Migrations → Quick start](DATABASE_MIGRATIONS.md#quick-start) for local
target/scratch provisioning and the `status` → `plan` → approve the `plan_digest` →
`migrate` → `verify` loop for SQLite and PostgreSQL. PostgreSQL connection secrets
need an explicit `sslmode`: `verify-full` for any network path (host CA store, or
`sslrootcert=/absolute/ca.pem`), `disable` only on a trusted local transport. See
[TLS](DATABASE_MIGRATIONS.md#tls).

Configure logical stores under `[databases.<name>]`, each with its own migration
directory, named targets, and disposable scratch database using declared
`std/secrets` references. Select `--database app --target development`; omit
`--database` only when exactly one store is declared. `--target` is required by
every command except `init` and `new`.
Only the selected store is inspected, and its logical name is bound into plans.
These commands never initialize or mutate
the target, execute SQL checks, or adopt an existing database. They compare the live
catalog to replay at the **applied prefix**, not the pending repository head. Read
`catalog.uncovered`, `diagnostics`, and `assertions`: unknown coverage is not no drift,
and zero executed SQL assertions is `not_run`, not a business-verification pass.
`DB_COVERAGE_INCOMPLETE` lists the uncovered catalog keys in `objects` and, when
replaying a migration produced them, names that migration in `source`. SQLite
covers partial and expression indexes by definition, like PostgreSQL. SQLite
migrations can call SQLite's built-in functions (JSON, `hex`, `randomblob` and
window functions included; not `load_extension`, `sqlite_log`, or extension and
application functions) and use AUTOINCREMENT, `WITH RECURSIVE` and `ANALYZE`;
`sqlite_sequence` and the `sqlite_stat*` planner statistics are outside coverage
and drift. A `sqlite_rebuild` must keep an AUTOINCREMENT table's counter (before
the DROP, run the `UPDATE`, `DELETE` and `INSERT` in docs/DATABASE_MIGRATIONS.md,
Explicit one-table rebuild: they leave the replacement one counter row, the one
SQLite reads, with the highest counter of both tables, whether it had none, one
or more), recreate
indexes, triggers and views with their stored SQL text exactly, and is needed on
populated targets for any rebuild of a table other tables reference by foreign key;
`DB_REBUILD_GUARD` names the rule and object it broke. SQLite's ADD COLUMN cannot
add a UNIQUE or PRIMARY KEY column (add the column, then CREATE UNIQUE INDEX) and,
on a table with rows, accepts only a constant default. INSTEAD OF triggers are
unsupported. SQLite adoption compares stored CREATE text exactly, so write
baselines from the database's own `sqlite_master.sql`. Approve a saved plan only
when its outcome is `pass` and it has a `plan_digest`.
Plans are not executable or authorizing; unsupported SQL/metadata stays blocked.
On PostgreSQL 17 and 18, replay commits each migration on scratch just as
`migrate` does on the target. When you extend an existing enum with
`ALTER TYPE ... ADD VALUE`, use the new value in a later migration. Using it
in the same migration fails at plan with `DB_ENUM_VALUE_UNCOMMITTED`.
Afterwards replay drops what the scratch role owns and restores `public`; never put
anything you need in scratch. A second plan on the same scratch waits for the first, up to
`migrator_wait_seconds`, then fails with `DB_SCRATCH_BUSY`: rerun it. A plan
after a killed one cleans up NTNT's marker schema `_ntnt_replay` and what that
replay committed (`scratch.recovered`), but only what it can prove that replay
committed in that very database. `DB_SCRATCH_NOT_EMPTY` means scratch holds
something NTNT did not create there (another project's `_ntnt` ledger, say);
never point a scratch at a database anything else uses, and recreate it yourself
if it is only a scratch. `DB_TARGET_IS_SCRATCH` means the target holds
`_ntnt_replay`: some configuration uses it as its scratch; fix that first.
Settings, grants and comments a migration puts on the scratch database or its
role are restored afterwards. `DB_REPLAY_UNSUPPORTED` from a `DO` block that
changes a password (even one rolled back), memberships or another database means:
move that statement out of the migration history.
On PostgreSQL, `plan.check_warnings` lists pending checks that `migrate` will
refuse, several per check if need be: `CHECK_OPERATOR_MISMATCH`,
`CHECK_VIEW_WRITES` and `CHECK_MATERIALIZED_VIEW_LOCK` (`DB_CHECK_UNSUPPORTED`), and, since checks read with
`row_security=off`, `CHECK_ROW_SECURITY` for one that would read a
`FORCE ROW LEVEL SECURITY` table as a migration role without `BYPASSRLS`
(`DB_CHECK_ROW_SECURITY`). Migrations can create only trusted extensions; an
untrusted one such as `postgres_fdw` fails with `DB_EXTENSION_PRIVILEGE`. A
superuser can install one in both the target and scratch, at one version and in
one schema (`public` is fine), and `[databases.<name>] extensions = ["postgres_fdw"]`
declares it: it is then compared by version and schema, and migrations may keep
`CREATE EXTENSION IF NOT EXISTS`. See
[Checks and row-level security](DATABASE_MIGRATIONS.md#checks-and-row-level-security)
and [Extensions](DATABASE_MIGRATIONS.md#extensions).

`ntnt db migrate --database app --target development --plan review.json --json`
(and `ntnt db reconcile` with the same plan after an interrupted
`CREATE INDEX CONCURRENTLY`, reported as `DB_ATTEMPT_UNRESOLVED`)
executes only after the separate `approval_secret` provider resolves that exact
reviewed digest. PostgreSQL and SQLite share one transactional execution/recovery
core, but retain native SQL, identities, coverage and locking. SQLite uses existing
local files, a native authorizer, BEGIN IMMEDIATE and an explicit guarded rebuild
mode. Rehearse populated upgrades through the same executor; empty replay and row
counts do not prove mappings or deployed-client compatibility. Existing databases
can be explicitly adopted with `plan --adopt-through <id>`, named manifest
`adoption_checks`, then independently approved `migrate --plan`. This records an
observed source-prefix checkpoint, not old SQL execution; unknown or unsafe legacy
history is never repaired. If you cannot reproduce the old runner's historical SQL, [use a reviewed release baseline](DATABASE_MIGRATIONS.md#taking-over-from-another-migration-runner) built from an independent install of that release. Keep one writer after handoff. Existing application-owned runners and the `ntnt migrate` source
interpolation command are unchanged. See [Database Migrations](DATABASE_MIGRATIONS.md)
for the precise authority, file/transport, contract and recovery boundaries before
configuring a deployment.

If `ntnt db migrate --out` reports `DB_OUTPUT`, do not assume the database rolled
back: saving the report can fail after a migration commits. Check `progress` on
stdout and run `ntnt db status` with the same manifest, database and target before
deciding whether to retry. Do not edit the ledger to recreate a missing report.

### SQLite (bundled, no server needed)

```ntnt
import { connect, query, execute, close } from "std/db/sqlite"

let db = unwrap(connect("app.db"))        // File-based
let db = unwrap(connect(":memory:"))      // In-memory

// Create tables
execute(db, "CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)", [])

// Parameterized queries (? placeholders)
execute(db, "INSERT INTO users (name, age) VALUES (?, ?)", ["Alice", 30])
let users = unwrap(query(db, "SELECT * FROM users WHERE age > ?", [18]))
for user in users {
    print("Name: #{user[\"name\"]}")
}

close(db)
```

**Transaction modes and lock waiting:**

```ntnt
import { connect, begin, commit, rollback, close } from "std/db/sqlite"
let db = unwrap(connect("studio.db", map { "busy_timeout_ms": 5000 }))
unwrap(begin(db, map { "mode": "immediate" }))
// Check the migration ledger and apply any required DDL inside this transaction.
commit(db)
close(db)
```

`connect(path)` and `connect(path, map {})` preserve the bundled driver's existing **5000 ms** busy timeout. Set `busy_timeout_ms` to an integer from **0 through 2147483647**; `0` disables lock waiting. This is SQLite's per-lock busy-handler budget, not an overall request deadline or an application retry loop. SQLite can still return `SQLITE_BUSY` immediately in situations where waiting cannot resolve contention.

`begin(conn)` and an omitted `mode` remain **deferred**. The optional `mode` is one of:
- `"deferred"`: acquires the relevant locks when the transaction first reads or writes.
- `"immediate"`: acquires the write reservation before returning. Use this **before reading** a migration ledger when multiple processes may initialize the same database.
- `"exclusive"`: also excludes readers in rollback-journal mode; in WAL mode it behaves like `immediate`.

Unknown options, non-map options, unknown modes, and invalid timeout values return descriptive `Err` values without echoing supplied values. With an explicit `busy_timeout_ms`, timeout/WAL/foreign-key setup errors are returned before publishing a connection handle; release conflicting locks or choose a suitable timeout before retrying. Calls without that option retain legacy best-effort setup. WAL is attempted where SQLite supports it; in-memory databases retain memory journal mode. A failed `begin` must not be treated as a successful transaction. Check query/DDL/commit results and roll back an active transaction on failure before retrying or closing; do not merely catch a migration error and continue inside the same transaction. Applications still own the migration ledger, DDL, and retry policy.

### Unfinished transactions

A request, task, job or WebSocket callback that ends with a transaction still open rolls it back, whether it failed or just missed a `commit()`. This applies to `begin()` on SQLite and PostgreSQL, and to SQLite transactions started with SQL such as `execute(db, "BEGIN")`. The server logs a warning that names the request or job. The response is unchanged, so a handler that forgets `commit()` can still report success: check the log.

Finish each transaction in the request, task or job that opened it. If tasks share it, wait for them first: once it ends, their later statements on that handle are ordinary, separate ones. Transactions opened in startup code are left alone.

### PostgreSQL (Connection Pooled)

`connect()` returns a fresh logical handle backed by a process-local shared pool (via deadpool-postgres). Repeated calls with the same normalized connection target reuse the verified pool; module-scope handles and request-local `connect → query → close` both keep this fast path.

**Shared-pool limit:** `NTNT_POSTGRES_MAX_SHARED_POOLS` defaults to **32 per process**, including pools currently being opened. Set a positive integer before the first PostgreSQL `connect()`; the setting is read once per process. Zero, invalid text, and integer overflow produce a recoverable `Err` without echoing the value. Restart the process after changing this setting.

When admitting a new target at capacity, the registry closes the least-recently-connected unused pool. Live logical handles, in-flight operations, and pinned transaction clients prevent eviction. If every slot is in use or being opened, `connect()` returns a recoverable capacity `Err`; it does not exceed the cap. Concurrent calls for the same new target share one creation attempt, and a failed attempt releases its slot. A slow new target does not block cached connections to other targets.

`NTNT_DB_POOL_SIZE` separately controls connections per pool (default **5**). Both settings are per process/worker; budget database connections across workers. Idle connection teardown may take a short time to become visible in PostgreSQL's server activity view.

**Migration:** applications using more than 32 simultaneously live targets must set a larger positive cap intentionally. Prefer stable, trusted, env-backed URLs rather than request-supplied connection strings. Always close logical handles when finished; this pool cap does not bound leaked logical handles. `close()` rolls back an open transaction. Registry metadata uses hashed keys, never raw credential-bearing URLs.

### Runtime TLS (PostgreSQL, Redis/Valkey)

`std/db/postgres` `connect()` and every PostgreSQL auth-store connection read libpq's `sslmode` and `sslrootcert` from the connection string. The certificate is checked against the host CA store (see [TLS Trust and Host Certificates](#tls-trust-and-host-certificates)) or, with `sslrootcert=/absolute/path/ca.pem`, against exactly the CAs in that file:

| `sslmode` | Transport |
|-----------|-----------|
| `verify-full` | TLS; certificate chain **and** host name verified (recommended for any network path) |
| `verify-ca` | TLS; chain only, for a host name the certificate cannot match. Requires `sslrootcert=/absolute/path/ca.pem` |
| `require` | TLS without server verification (explicit opt-in: encrypted, but not authenticated) |
| `disable` | Plaintext, for a trusted local transport |
| `prefer`, `allow` | Rejected with `Err`: they can fall back to plaintext |
| *(absent)* | Plaintext only when **every** host is local: `127.0.0.1`/`::1` (any loopback address), `localhost`, a Unix socket (`host=/var/run/postgresql`), or a single-label name such as a Docker Compose service (`db`, `postgres`). Any other host (`db.example.com`, `10.0.0.5`) gets `verify-full` against the host CA store. `sslrootcert` without `sslmode` selects `verify-full` for every host, local ones included (over a Unix socket that is an error). |

Every TLS mode requires TLS from the server: a server that refuses TLS is an error (`The server does not accept TLS connections. No plaintext fallback was attempted.`), never a plaintext retry. Errors never echo the connection string. Client certificates (`sslcert`/`sslkey`) are not supported, and TLS over a Unix socket is rejected (PostgreSQL serves sockets in plaintext). The shared pool's identity includes the TLS policy, so the same server reached with a different `sslmode` or CA file gets its own pool. Trust is read when a pool (or the auth store) is first opened; restart after changing the CA store or the `sslrootcert` file.

For `std/db/postgres` and the PostgreSQL auth store, `connect_timeout` is the per-address connection budget in seconds (10 if unset or zero). A name lookup counts against the first address. Opening the socket, the SSLRequest exchange, TLS, startup, authentication and any `target_session_attrs` check share the remaining time. This covers initial pool verification, later physical pool connections and the connection each auth-store operation opens; closing that connection afterwards waits at most the same budget. A stalled attempt is closed; each remaining address or host gets a fresh budget. When the last one fails, the call returns the error and nothing is retried. Total failover time can therefore exceed `connect_timeout`. This setting does not bound waiting for a free pool slot or executing SQL. Positive `connect_timeout` values must fit a signed 32-bit count of seconds. When several hosts fail, the error identifies the last host by its position in the configured list, not its name.

PostgreSQL DNS lookups, for pools and the auth store alike, have 32 worker slots per process, at most 8 for one configured host list. A lookup that outlives the caller keeps its slots until the operating system returns. Waiting for a slot consumes the lookup budget; a late answer cannot start a connection.

A target given only as an address (`hostaddr=10.0.0.5`, no `host`) is named by that address: `verify-full` needs a certificate for the IP address (an IP SAN), exactly as `host=10.0.0.5` would. When both are set, `host` names the certificate and `hostaddr` only decides where to connect.

```ntnt
// Managed PostgreSQL with a provider CA bundle
let db = unwrap(connect("postgres://app:secret@db.example.com/app?sslmode=verify-full&sslrootcert=/etc/ssl/certs/provider-ca.pem"))
// Public CA: the host CA store is enough
let db = unwrap(connect("postgres://app:secret@db.example.com/app?sslmode=verify-full"))
// Docker Compose service on a private network: plaintext by default; say so explicitly if you like
let db = unwrap(connect("postgres://app:secret@db/app?sslmode=disable"))
```

**Upgrading from 0.6.2 or earlier:** connections used to be plaintext whatever the URL said. A connection string without `sslmode` whose host is a fully qualified name or a non-loopback IP now requires verified TLS. If such a server has no TLS (or a certificate the host store does not trust), either enable TLS (and add `sslrootcert=` for a private CA) or add `sslmode=disable` for a trusted private network, removing any `sslrootcert` (it works only with `verify-full` and `verify-ca`). `sslmode=prefer`/`allow` must be replaced by an explicit mode. `ntnt db` keeps its stricter rule: its connection secrets must name `sslmode` explicitly.

Redis/Valkey URLs (`std/kv` `open()`, `std/jobs` `configure_queue` stores and auth `session_store`) choose the transport by scheme: `redis://` and `valkey://` are plaintext; `rediss://` and `valkeys://` use TLS, verifying the chain against the host CA store (`SSL_CERT_FILE`/`SSL_CERT_DIR` select a private CA) and the certificate against the URL's host name. There is no unverified mode: a `#insecure` fragment is rejected. A TLS URL never falls back to plaintext.

**During `enable_auth()`**, Redis and Valkey count host trust, DNS, TCP, TLS and setup against a 10-second deadline. A lookup timeout stops startup. As in live auth, TLS uses the first address that accepts TCP. A refused TCP connection can give way to another address within the same budget, but NTNT never skips a connected TLS peer after the handshake or setup stalls. Scoped IPv6 addresses also use the driver's shared budget. For ordinary plaintext hosts, each additional address gets a fresh 10 seconds after a transport failure. A rejection or an incomplete setup reply stops startup rather than risk hiding a refused login or database choice.

Each startup `PING`, `SCAN` page and legacy cleanup `DEL` has its own 10 seconds through the final reply byte. This is not a 10-second limit on the whole migration. A timeout closes the connection and fails initialization without switching stores or retrying the command. A deletion may have committed even if its reply was lost. A later explicit startup scans for remaining legacy keys.

**Live sign-in storage** uses the same setup policy for individual session lookups, session creation and rotation, OAuth state, challenge creation, lookup and consumption, and magic-link rate counters. Each command gets its own 10 seconds, including writes and the last reply byte. A script cache miss or an unsupported `GETDEL` can require additional commands, each with a fresh budget. A timeout closes the connection without resending the command. It does not prove a write or consume failed. A later independent operation opens a new connection.

**Public `std/kv` stores** opened by `open()` or `with_store()` use the same setup budgets by default. On ordinary plaintext connections, a transport failure can advance to the next address even after a partial reply if setup consists only of optional client metadata (RESP2, no password, database 0). A rejected or partially answered setup involving `AUTH`, `HELLO` or `SELECT` stops the attempt. The setup limit does not apply to later commands or pipelines. [KV recovery](#redis-and-valkey-deadlines) explains how to handle an uncertain result.

These are not deadlines for an entire request. Session listing (`user_sessions`), refresh writes, revocation, cleanup, local identity storage and job stores retain their previous timeout policy. During setup, the timeout applies to individual socket waits, not the entire attempt. The default is 10 seconds; workers use shorter budgets. For these connections each plaintext address gets a fresh TCP budget, but TLS addresses share one. DNS and slowly arriving bytes can still delay these callers (#410).

```ntnt
let cache = unwrap(open("rediss://:secret@cache.example.com:6380/0"))   // verified TLS
let local = unwrap(open("redis://localhost:6379"))                       // plaintext
```

```ntnt
import { connect, query, execute, close } from "std/db/postgres"

let db = unwrap(connect("postgres://user:pass@localhost/mydb"))

// Parameterized queries ($1, $2 placeholders)
let users = unwrap(query(db, "SELECT * FROM users WHERE active = $1", [true]))
for user in users {
    print("Name: #{user[\"name\"]}")
}

let age = int(age_str) otherwise { return Err("age must be an integer") }
execute(db, "INSERT INTO users (name, age) VALUES ($1, $2)", [name, age])

close(db)  // Invalidates this handle; leaves the unused pool cached until eviction
```

**Type conversion for database:**
```ntnt
let form = parse_form(req)
let age = int(form["age"]) otherwise { return status(400, "age must be an integer") }
let price = float(form["price"]) ?? 0.0
execute(db, "INSERT INTO users (age, price) VALUES ($1, $2)", [age, price])
```

PostgreSQL parameters are sent as the type the query asks for, so an `Int` fits a `SMALLINT`, `BIGINT`, `REAL`, `NUMERIC` or `TEXT` column without a cast. A value that doesn't fit returns an `Err` that names both types: `2.5` for a `BIGINT`, a number for a `TIMESTAMP`, a `Bool` for an `INTEGER`. Lists follow the same rule for each item, and `None` in a list is NULL, in both directions.

SQLite and PostgreSQL both send `Some(x)` and `Ok(x)` as `x`. An `Err` in the parameters makes the query return an `Err`:
```ntnt
let owner = find_owner(id)                          // Err("lookup failed")
query(db, "SELECT * FROM pets WHERE owner = $1", [owner])
// Err: Parameter 1 is an Err; handle it before the query
```

**JSONB and UUID bind parameters** (v0.4.4+): Strings are automatically coerced to the correct binary format when the target column is JSONB, JSON, or UUID. NTNT validates JSON text without rounding its numbers before sending it. To read a large number exactly, select the column as text. No manual casting is needed for these writes:
```ntnt
// JSONB — string is parsed as JSON automatically
let json_str = "{\"key\": \"value\"}"
execute(db, "INSERT INTO settings (data) VALUES ($1)", [json_str])  // Just works

// UUID — string is parsed as UUID automatically
let id = uuid()
execute(db, "INSERT INTO users (id) VALUES ($1)", [id])  // Just works

// No need for ::text::jsonb or ::text::uuid double casts
```

**Temporal bind parameters:** Strings bound to `DATE`, `TIME`, `TIMESTAMP`, or `TIMESTAMPTZ` are parsed and encoded in PostgreSQL's binary format. This applies to `query`, `query_one`, and `execute`, including transactions and cached statements.

- `DATE`: `YYYY-MM-DD` (for example, `2024-02-29`).
- `TIME`: `HH:MM:SS` with optional fractional seconds, without a timezone.
- `TIMESTAMP`: `YYYY-MM-DDTHH:MM:SS` or a space instead of `T`, with optional fractional seconds and no timezone.
- `TIMESTAMPTZ`: RFC 3339 with an explicit `Z` or numeric offset, for example `2026-07-29T06:54:21.123456-06:00`. The instant is normalized to UTC; no machine or database-session timezone is guessed.

Fractions are stored at PostgreSQL's microsecond precision (sub-microsecond digits are truncated). Invalid dates/times, timezone-less `TIMESTAMPTZ` strings, leap seconds, and PostgreSQL-specific text forms such as `now`, `infinity`, or named timezones return a descriptive `Err`. These errors do not echo the bound value. Pass `None` for SQL NULL, not an empty string. When PostgreSQL's own text parser is desired, `$1::text::timestamptz` remains available.

```ntnt
let row = unwrap(query_one(db,
    "SELECT $1::timestamptz AS cursor_time",
    ["2026-07-29T12:54:21.123456Z"]))
```

**Reading PostgreSQL results:** If NTNT cannot decode a column, `query` and `query_one` return `Err` with its name and PostgreSQL type, not its value. You get no partial rows. For example, `SELECT ARRAY[[1,2],[3,4]] AS cells` fails to decode `cells` (`int4[]`); use `SELECT ARRAY[[1,2],[3,4]]::text AS cells` to read it as `{{1,2},{3,4}}` instead. A supported list such as `ARRAY[1,NULL,3]` keeps its `None` element. Only non-NULL `void` results return `()`; a `void` function that sends SQL NULL returns `None`. If you renamed a type, the driver may still report its previous name. Use the type OID in the error to identify it in `pg_type`.

Decoding happens **after** PostgreSQL runs the statement. A write with `RETURNING` may already have committed. Do not retry it blindly. Use an explicit transaction and roll back on `Err` if you need the returned data to accept the write.

**NULL handling:** SQL NULL values are returned as `None` (not `Unit`) in query results. Use `None` when inserting NULL values:
```ntnt
// Reading NULL from database
let user = unwrap(query_one(db, "SELECT * FROM users WHERE id = ?", [1]))
match user["middle_name"] {
    None => print("No middle name"),
    Some(name) => print(name),
    name => print(name)  // also works with gradual typing
}

// Inserting NULL
execute(db, "INSERT INTO users (name, age) VALUES (?, ?)", ["Alice", None])

// query_one returns Ok(None) when no row matches
let result = query_one(db, "SELECT * FROM users WHERE id = ?", [999])
match result {
    Ok(Some(row)) => print("Found: #{row}"),
    Ok(None) => print("No row found"),
    Err(e) => print("Query error: #{e}")
}
```

---

## Template Strings

Triple-quoted with `{{expr}}` interpolation (CSS-safe):

```ntnt
let page = """
<style>h1 { color: blue; }</style>
<h1>Hello, {{name}}!</h1>

{{! This is a comment — not rendered }}

{{#for item in items}}
<p>{{@index1}}. {{item.name}}: ${{item.price}}</p>
{{#empty}}
<p>No items found.</p>
{{/for}}

{{#if status == "active"}}
<span class="active">Active</span>
{{#elif status == "draft"}}
<span class="draft">Draft</span>
{{#else}}
<span>Unknown</span>
{{/if}}
"""
```

**Output modes:**
- `{{expr}}` — HTML-escaped output
- `{{{expr}}}` — Raw/unescaped output (use for HTML content like layout slots)

**Optional values:** Both output forms display what `Some` and `Ok` hold. `None` renders blank; `false` and `0` stay visible. Use `{{name | default("Anonymous")}}` to supply text or `{{name | json}}` to render `None` as `null`. Undefined variables render blank in unfiltered output and are falsy in `{{#if}}`.

**Failed results:** Handle `Err` before rendering. `default` handles absence, not failure. An `Err` reaching output (even inside a collection printed as text or JSON) triggers the template error policy instead of showing the error payload. `NTNT_TYPE_MODE=strict` stops rendering, `warn` logs a warning and inserts an HTML comment the first time a slot fails in an evaluation or HTTP request, and `forgiving` leaves the slot blank. This cannot protect error text you already converted to a string.

**Loops:** `{{#for item in items}}` accepts arrays and maps inside `Some` or `Ok`. `None` selects `{{#empty}}` like an empty collection. A failed iterable follows the error policy first, then uses the empty branch if rendering continues.

**Comparisons in conditions:** `{{#if x == "val"}}`, `{{#if count > 0}}` — full expression support.

**Filters:** `uppercase`/`upper`, `lowercase`/`lower`, `capitalize`, `trim`, `truncate(n)`, `replace(old, new)`, `escape`, `raw`/`safe`, `default(val)`, `length`, `first`, `last`, `reverse`, `join(sep)`, `slice(start, end)`, `json`, `number(decimals)`, `url_encode`

Filter args use parens or spaces: `{{var | truncate(100)}}` or `{{var | default "N/A"}}`

**Loop metadata:** `@index` (0-based), `@index1` (1-based), `@length`, `@first`, `@last`, `@even`, `@odd`

**Partials:** Include reusable template fragments with `{{> name}}`:

```ntnt
{{! Include a partial — inherits current scope variables }}
{{> header}}

{{! Include with explicit data }}
{{> card map { "title": item.name, "desc": item.summary } }}
```

Partial resolution order (relative to project root):
1. `views/partials/{name}.html`
2. `views/partials/{name}` (if name includes extension)
3. `views/{name}.html`
4. `{name}.html` (relative to script)
5. `{name}` (exact path relative to script)

Without a data expression, partials inherit all variables from the current scope. With a data expression (must be a map), only that data is available inside the partial.

---

## External Templates

```ntnt
let page = template("views/home.html", map {
    "title": "Welcome",
    "items": items
})
return html(page)
```

### Path Resolution

Template paths resolve relative to the **entry-point `.tnt` file** (the file passed to `ntnt run`), NOT the file containing the `template()` call. If `server.tnt` is your entry point and `lib/helpers.tnt` calls `template("views/page.html", data)`, the path resolves from `server.tnt`'s directory.

```ntnt
// In lib/helpers.tnt, called from server.tnt in project root:
template("views/page.html", data)    // CORRECT — resolves from project root
template("../views/page.html", data) // WRONG — don't use relative paths from lib/
```

### Template Strings vs template() — Key Difference

Template strings in `.tnt` code (`"""...{{expr}}..."""`) and external templates rendered with `template()` share the same NTNT template syntax: `{{expr}}` emits HTML-escaped output and `{{{expr}}}` emits trusted raw HTML.

If you need to inject pre-rendered HTML (like from another template call), use `{{{var}}}` triple-braces in the template file:

```html
<!-- views/layout.html -->
<div class="content">{{{body}}}</div>  <!-- Raw HTML, not escaped -->
<p>User: {{username}}</p>              <!-- Escaped (safe for user input) -->
```

### Conditionals: Use `{{#if}}`, NOT `{{#var}}`

NTNT uses `{{#if var}}` syntax for conditionals — NOT Mustache-style section syntax `{{#var}}...{{/var}}`:

```html
<!-- CORRECT -->
{{#if error}}<p class="error">{{error}}</p>{{/if}}
{{#if user}}Welcome, {{user.name}}!{{#else}}Please log in.{{/if}}

<!-- WRONG — Mustache section syntax is NOT supported -->
{{#error}}<p>{{error}}</p>{{/error}}
```

Loops use `{{#for}}`: `{{#for item in items}}...{{/for}}`

### Reserved Names — Don't Shadow Builtins

These names are built-in functions. Don't use them for your own functions:

`render`, `compile`, `template`, `sort`, `filter`, `reduce`, `find`, `any`, `all`, `count`, `transform`, `flat_map`

If you name a function `render()`, you'll get a confusing error like "render() first argument must be a compiled template" instead of calling your function. Use names like `render_page()`, `render_layout()`, etc.

**Important:** External template files (`.html`) are rendered internally by wrapping their content in `"""..."""` triple quotes. This means template HTML **must not contain literal `"""`** anywhere in the content — the lexer will interpret it as the closing delimiter and truncate the output. If you need to display triple quotes (e.g., in code examples showing Elixir's `@doc """`), use HTML entities `&quot;&quot;&quot;` instead. They render identically in the browser.

### Cache Busting for Static Assets

Use `file_stat` to automatically bust browser/CDN caches based on actual file modification time. Compute it once at module load in your layout lib, then pass it to templates:

```ntnt
// lib/layout.tnt
import { file_stat } from "std/fs"
import { now } from "std/time"

// Computed once at server start — every deploy/restart = new value
// Handles: file missing, mtime unavailable (returns 0), strict type mode
let stat_result = file_stat("public/css/styles.css")
let CACHE_BUST = if is_ok(stat_result) {
    let m = unwrap(stat_result)["modified"]
    if m > 0 { m } else { int(now()) ?? 0 }
} else { int(now()) ?? 0 }

fn render_page(options) {
    // ... build nav, footer, etc.
    return template("views/layout.html", map {
        "title": options["title"] ?? "My App",
        "content": options["content"] ?? "",
        "cache_bust": CACHE_BUST
    })
}
```

```html
<!-- views/layout.html -->
<link rel="stylesheet" href="/assets/css/styles.css?v={{cache_bust}}">
<script src="/assets/js/app.js?v={{cache_bust}}"></script>
```

This eliminates manual `?v=N` bumping. The timestamp changes on every server restart, which in Docker deployments happens on every build.

### Template Filters

Apply filters with `|` inside `{{}}`:

```html
{{name | uppercase}}                   <!-- ALICE -->
{{title | truncate(50)}}               <!-- First 50 chars... -->
{{description | escape}}               <!-- HTML-escaped -->
{{data | json}}                        <!-- JSON serialized -->
{{url | url_encode}}                   <!-- URL-encoded -->
{{name | default("Anonymous")}}        <!-- Default if empty/None -->
```

**Available filters:** `uppercase`/`upper`, `lowercase`/`lower`, `capitalize`, `trim`, `truncate(n)`, `replace(old, new)`, `escape`, `json`, `url_encode`, `safe`/`raw`, `default(val)`, `length`, `first`, `last`, `reverse`, `join(sep)`, `slice(start, end)`, `number(decimals)`

### Template Loop Metadata

Inside `{{#for item in items}}` blocks:

| Variable | Description |
|----------|-------------|
| `@index` | 0-based index |
| `@index1` | 1-based index |
| `@length` | Total items |
| `@first` | true if first item |
| `@last` | true if last item |
| `@even` | true if even index |
| `@odd` | true if odd index |

```html
{{#for item in items}}
<div class="item {{#if @last}}last{{/if}}">
    {{@index1}}. {{item.name}}
</div>
{{/for}}
```

---

## File-Based Routing

```ntnt
routes("routes")   // Auto-discover from directory
listen(8080)
```

```
routes/
├── index.tnt          # GET /
├── api/
│   ├── users.tnt      # GET/POST /api/users
│   └── [id].tnt       # GET /api/{id} (dynamic segment)
```

Route files export `get`, `post`, etc. functions. A file with fixed text answers before one with a parameter, so `api/users.tnt` comes before `api/[id].tnt`. Routes registered in code answer in the order you write them, so put `/blog/about` before `/blog/{slug}`. The server warns at startup about a route that can never answer.

> File-based route handlers return whatever your function returns. If you return `json(...)`, it's a JSON endpoint. If you return `html(template(...))`, it's a page. There is no auto-template-loading in this routing model. `routes/api/` is still a useful organizational convention for JSON endpoints, but not a runtime special case.

---

## Stdlib Prelude (Auto-Available Functions)

The most-used stdlib functions are auto-injected — no import needed:

| Module | Auto-available functions |
|--------|------------------------|
| `std/string` | `split`, `trim`, `contains`, `replace`, `join`, `starts_with`, `ends_with`, `to_lower`, `to_upper` |
| `std/json` | `parse_json` (also re-exported by `std/http/server`), `stringify` |
| `std/collections` | `keys`, `values`, `entries`, `has_key`, `get_key`, `reverse`, `sort` |
| `std/http/server` | `json`, `html`, `text`, `redirect`, `status`, `not_found`, `error`, `parse_form` |
| `std/env` | `get_env`, `load_env` |
| `std/time` | `now`, `format` |
| `std/crypto` | `uuid`, `sha256` |

**NOT in prelude** (still need explicit import): `fetch` (std/http), `get_secret`/`require_secret` (std/secrets), `std/net` IPAM/probe helpers, `std/netmon` monitoring protocol helpers, `connect`/`query`/`execute` (database modules), `set_cookie`/`get_cookie`/`with_cookie` (std/http/server), `sort_by`/`first`/`last`/`push`/`pop` (std/collections), KV, jobs, fs, csv, concurrent.

Explicit imports still work — prelude just makes them unnecessary for common functions.

---

## libs() — Auto-Import Directory

```ntnt
libs("lib/")   // All exports from lib/*.tnt injected flat into current scope
```

Replaces verbose per-file imports:
```ntnt
// Instead of:
import { SITES, TZ_OFFSET } from "./lib/config.tnt"
import { parse_data } from "./lib/parser.tnt"
import { round_1dp } from "./lib/helpers.tnt"

// Just use:
libs("lib/")
// All exported names from all .tnt files in lib/ are now available
```

> **⚠️ `libs()` only affects the calling file's scope.** Route files loaded by `routes()` have isolated scopes and do NOT see `libs()` exports. Route files must use explicit imports: `import { helper } from "../lib/module.tnt"`

---

## Middleware

```ntnt
// Global middleware applied to all routes
use_middleware(fn(req) {
    print("Request: #{req.method} #{req.path}")
    // Return nothing to continue, return response to short-circuit
})

// Middleware for authentication
use_middleware(fn(req) {
    if starts_with(req.path, "/api/") {
        let token = req.headers["authorization"]
        if !is_valid_token(token) {
            return json(map { "error": "Unauthorized" }, 401)
        }
    }
})
```

### Middleware Request Context

Every request includes an empty `context` map that middleware can populate. Use `merge()` to pass data (like the authenticated user) to downstream handlers — this avoids re-fetching in every route.

```ntnt
import { merge, get_or } from "std/collections"

// middleware/01_auth.tnt
fn middleware(req) {
    let session = get_session(req)
    if is_none(session) {
        return merge(req, map { "context": map { "user": None } })
    }
    let user = get_user_by_session(unwrap(session))
    return merge(req, map { "context": map { "user": user } })
}
```

```ntnt
// routes/admin/index.tnt — handler reads from context
fn get(req) {
    let user = get_or(req.context, "user", None)
    if is_none(user) {
        return redirect("/login")
    }
    // user is available — no need to re-fetch from session
    template("views/admin.html", map { "user": unwrap(user) })
}
```

**Rules:**
- Middleware must `return merge(req, map { "context": ... })` to pass context forward
- `serve_static` folders are public: middleware runs for one only with `serve_static("/members", "./members", map { "middleware": true })`
- Returning a map with `"status"` key short-circuits (treated as HTTP response)
- Returning `Unit` (nothing) passes the original request unchanged
- Returning an `Err` or `None`, for example by `?`, refuses the request with a 403
- Context keys are convention-based — use `"user"`, `"permissions"`, `"feature_flags"`, etc.

---

## Authentication (`std/auth`)

Boundary rule: use `std/auth` for auth flows, sessions, CSRF, current-user helpers, and TOTP. Use `std/crypto` for generic crypto helpers like `uuid`, `hash_password`, and `verify_password`.

Local sign-in, sessions, CSRF, JWT, TOTP, credential bootstrap, password reset, OAuth discovery, machine grants and access-token verification. This build does not complete browser OAuth sign-in or refresh session tokens.

Persistent `session_store` URLs follow the [Runtime TLS](#runtime-tls-postgresql-redisvalkey) rules: `postgres://` stores honor `sslmode` (verify-full by default for non-local hosts), `rediss://` and `valkeys://` use verified TLS, and `redis://`/`valkey://` are plaintext. Session rows can hold retained OAuth tokens, so use TLS for any store reached over a network.

### PostgreSQL auth bootstrap and runtime privileges

Initialize a new or older PostgreSQL auth store once through `enable_auth` using
its schema/table owner (or a controlled bootstrap identity with equivalent DDL
authority). Then run the application with a separate login granted `CONNECT`,
schema `USAGE`, and `SELECT, INSERT, UPDATE, DELETE` on the auth tables. Auth's
current tables use text keys and do not require sequence privileges. The runtime
login does **not** need schema `CREATE`, table ownership, owner-role membership,
or superuser privileges.

On an already-current store, initialization checks the resolved auth tables,
columns/types/defaults, required constraints and indexes through PostgreSQL's
catalogs without issuing DDL or changing auth records, ownership or ACLs. Schema
lookup follows the connection's search path, like the auth queries themselves.
Missing tables, supported legacy columns/indexes, and legacy password-reset-token
migration still require bootstrap authority. Initialization reports the affected
object and PostgreSQL permission error rather than silently choosing memory.
Bootstrap and token migration are serialized and transactional; a failed upgrade
is rolled back. Unsupported schema shapes fail with an incompatible-schema error
and must be repaired by the schema owner before runtime startup. No public API,
SQLite or Redis bootstrap contract is changed by this PostgreSQL separation.

### Local Auth Quickstart

Set `SESSION_SECRET` to a strong random secret before running this example. `get_env` returns an option, so unwrap the required secret before passing it to `enable_auth`. The example sends users to `/dashboard` after sign-in. To return them to the page they asked for, [carry the destination through the login form](#returning-to-the-requested-page).

`ntnt lint` checks direct `enable_auth(...)` calls. An `auth_config` error gives the line, column and a correction for a literal option, preset or provider. Empty provider arrays select local-only auth. Both direct options and preset overrides accept the same cookie keys. Computed values are checked at runtime; lint does not run your app, open session storage or validate credentials.

The local-auth path is intentionally explicit: `std/auth` owns credentials, reset and magic-link tokens, TOTP state, sessions, cookies, CSRF, and route protection; the app owns forms, email delivery, request throttling, roles, and policy copy. Local credentials and one-time tokens are stored by the configured auth backend: memory, SQLite, PostgreSQL, or Redis/Valkey.

Supported local identifier kinds are:

- `email` — default; normalized case-insensitively.
- `phone` — accepts digits plus common separators and stores a normalized E.164-ish string.
- `username` — lowercase 3-64 character usernames using letters, digits, `_`, `-`, and `.`.
- `custom` — app-defined opaque identifiers, trimmed and rejected if empty/control-bearing.

```ntnt
import {
    bootstrap_local_user,
    consume_password_reset,
    enable_auth,
    issue_password_reset,
    logout_all,
    require_auth,
    sign_in_session,
    update_local_user_metadata,
    verify_local_password
} from "std/auth"
import { get_env } from "std/env"
import { parse_form, redirect } from "std/http/server"

enable_auth([], map {
    "session_secret": unwrap(get_env("SESSION_SECRET")),
    "session_store": get_env("AUTH_STORE") ?? "sqlite:./auth.db",
    "logout_url": "/"
})

fn create_invited_user(email, temporary_password) {
    // Server-side/admin code. Apps decide who may call this.
    let user = bootstrap_local_user(email, temporary_password, map {
        "identifier_kind": "email"
    })?
    update_local_user_metadata(email, map {
        "app": map { "group_ids": ["users"] }
    })?
    return user
}

fn post_login(req) {
    let form = parse_form(req)
    let verified = verify_local_password(form["email"] ?? "", form["password"] ?? "")?

    return sign_in_session(redirect("/dashboard"), req, map {
        "subject_id": verified["subject_id"],
        "email": verified["email"],
        "data": map { "group_ids": app_group_ids_for_local_user(verified) }
    })
}

fn post_password_reset_request(req) {
    let form = parse_form(req)
    let reset = issue_password_reset(form["email"] ?? "")?

    if reset["token"] != None {
        // App-owned delivery. Do not log or persist the token.
        send_reset_email(form["email"] ?? "", reset["token"])
    }

    return redirect("/password-reset/sent")
}

fn post_password_reset(req) {
    let form = parse_form(req)
    consume_password_reset(
        form["token"] ?? "",
        form["new_password"] ?? "",
        map { "revoke_sessions": form["logout_all_devices"] == "on" }
    )?

    // Not signed in yet: the login page also asks for a TOTP code, if set up.
    return redirect("/login")
}

fn post_logout_all(req) {
    let auth_response = require_auth(req)
    if typeof(auth_response) == "Map" { return auth_response }

    // Use this behind UI like “log me out of all active sessions”.
    return logout_all(req, false)
}
```

Password reset does **not** revoke sessions by default. If the reset form has a “log me out of all active sessions” checkbox, pass `map { "revoke_sessions": true }` to `consume_password_reset(...)`. For a standalone account-security page, use `logout_all(req, keep_current)`; pass `false` to revoke every active session including the current one, or `true` to keep the current session and revoke the rest.

### Passwordless Magic Links

Use `magic_link_flow(req, options)` for the common passwordless email flow. Mount the same helper on the request route and consume route. `std/auth` owns the default request page, fragment-clearing confirmation page, bounded form parsing, generic request outcomes with best-effort padding, generic replay handling, delivery cleanup, rate limiting, token consumption order, and request-aware session creation. The app still owns policy through three closures:

```ntnt
import { local_user, magic_link_flow } from "std/auth"
import { get_env } from "std/env"

fn email_login_options() {
    return map {
        "request_path": "/email-login",
        "consume_path": "/email-login/consume",
        "base_url": get_env("SITE_URL") ?? "",
        // Behind Cloudflare. Leave this out if visitors connect directly.
        "trusted_client_ip_header": "CF-Connecting-IP",
        "success_url": "/dashboard",
        "failure_url": "/email-login",
        "eligible": fn(email) { is_ok(local_user(email)) },
        "deliver": fn(message) {
            // Send message.url by email. Do not log or persist it.
            return send_login_email(message.to, message.url, message.budget_hint_seconds)
        },
        "authorize": fn(identity) {
            // Re-read app policy here; identity possession alone is not authorization.
            return Ok(map { "claims": map { "role": "member" } })
        }
    }
}

fn email_login(req) {
    return magic_link_flow(req, email_login_options())
}

get("/email-login", email_login)
post("/email-login", email_login)
get("/email-login/consume", email_login)
post("/email-login/consume", email_login)
```

For administrator or tenant-specific sign-in, keep that policy in `authorize(identity)`: re-read your app tables after token consumption and return app-owned session extensions only if the user is still allowed. A valid local identity must not imply application role, organization, group, or administrator access. `eligible(identifier)` must return `bool` or `Result<bool>`; returning a user or policy record is rejected rather than treated as implicit approval. `magic_link_flow` forces `provider`, `subject_id`, and canonical email from the consumed identity, so the hook cannot replace the authenticated principal. The delivery callback receives `budget_hint_seconds` and must honor that budget in its own provider call. Prefer a fast enqueue callback: public response content and status remain generic, but timing can still reveal differences between outcomes. Delivery remains synchronous and a slow provider can remain observable while occupying an HTTP worker; the runtime does not preempt callbacks. If the queue persists message payloads, protect them as bearer credentials and expire them no later than the magic-link TTL.

**Migration — response padding is now opt-in.** `generic_response_floor_ms` defaults to **0** and accepts non-negative integers; an explicit `0` also disables padding. Applications that relied on the previous default can retain it with `"generic_response_floor_ms": 1200` in the options map. Positive values request best-effort minimum response timing, not a constant-time guarantee. Removing padding does not make delivery asynchronous or guarantee immediate acknowledgement: callback time still contributes to response latency. Generic public responses and client/identity rate limits remain unchanged; choose optional padding according to the application's threat model.

Requests are limited per client address, 10 every 15 minutes by default. Behind a proxy or tunnel, every visitor shares the proxy's address, so ten requests from one person would stop email sign-in for everyone. Name the header your proxy sets in `trusted_client_ip_header`. Use only a header the proxy always overwrites, such as Cloudflare's `CF-Connecting-IP`, and only when nothing can reach the app without the proxy.

Set `base_url` to a trusted site origin, or configure `SITE_URL`; `magic_link_flow` does not derive emailed link origins from request `Host` or forwarded headers.

Use `issue_magic_link(...)` and `consume_magic_link(...)` only when you need the low-level token lifecycle directly. ntnt stores only verifier hashes, applies a 15-minute default TTL (one-hour maximum), replaces older links on issuance, and atomically rejects expiry and replay.

```ntnt
import { consume_magic_link, issue_magic_link, sign_in_session } from "std/auth"

let issued = issue_magic_link(email)?
// Deliver issued["token"] out of band. Do not put it in request logs.

let identity = consume_magic_link(submitted_token)?
return sign_in_session(redirect("/dashboard"), req, map {
    "subject_id": identity["id"],
    "email": identity["identifier_normalized"]
})
```

`consume_magic_link(...)` verifies identity only; it does not create a session or grant roles. If you use the low-level APIs, the app must authorize the identity, send the email (prefer `std/email`), throttle requests, use a scanner-safe confirmation step, and call `sign_in_session(...)`. Keep bearer tokens out of URL paths and query strings; a fragment-to-POST confirmation flow avoids normal server and proxy URL logs. Leave `provider` out for local users. `user_sessions`, `revoke_sessions` and `logout_all` also cover a session whose `subject_id` is a local user's ID and that names another provider.

### Local Credential Bootstrap and Setup Completion

`std/auth` owns local identity/credential lifecycle state. Use `bootstrap_local_user(...)` to provision a setup credential, then call `set_local_password(...)` with that current setup/forced-change credential plus a different replacement password to rotate it and clear setup-required state before granting regular access. Both helpers return only safe local-user metadata; they never expose passwords, password hashes, hash parameters, tokens, or raw credential records.

```ntnt
import { bootstrap_local_user, set_local_password } from "std/auth"
import { parse_form, redirect } from "std/http/server"

fn provision_first_admin(email, setup_password) {
    return bootstrap_local_user(email, setup_password)?
}

fn complete_setup(req) {
    let form = parse_form(req)
    set_local_password(
        form["email"] ?? "",
        form["setup_password"] ?? "",
        form["new_password"] ?? ""
    )?

    // Not signed in yet: the login page also asks for a TOTP code, if set up.
    return redirect("/login")
}
```

`set_local_password(...)` accepts any active user's current password, not only a setup password. So don't sign the user in after it, or after `consume_password_reset(...)`, without checking `totp_status(...)`. Other sessions stay active; call `logout_all(req, keep_current)` to end them.

### Local Credential Verification

`std/auth` owns the local credential verification path; `std/crypto` remains the place for generic password hash helpers. After a local identity/credential has been provisioned by auth-owned setup/bootstrap flows, custom login UI should verify credentials, derive app-owned claims, then complete the session through the shared request-aware session primitive.

```ntnt
import { verify_local_password, sign_in_session } from "std/auth"
import { parse_form, redirect } from "std/http/server"

fn login(req) {
    let form = parse_form(req)
    let verified = verify_local_password(form["email"] ?? "", form["password"] ?? "")?

    return sign_in_session(redirect("/admin"), req, map {
        "subject_id": verified["subject_id"],
        "email": verified["email"],
        "claims": app_claims_for_local_user(verified)
    })
}
```

Session claims, roles, profiles, and organization membership stay app-owned; local auth only owns credential lifecycle state and safe verification/setup results.

### Local Password Reset

Use `issue_password_reset(...)` and `consume_password_reset(...)` for reset links instead of storing reset state in app metadata or generic auth challenges. Issuance stores only a hashed verifier plus selector in auth-owned reset-token storage for resettable local identities. The raw `selector.verifier` token is returned once so the app can email it or render a setup link; syntactically valid requests receive the same response shape whether or not a matching account exists. A known account can still take measurably longer. If that matters, issue and send the reset from a background job, so the page answers first. Missing, malformed, disabled, locked, and expired accounts/tokens use generic responses/errors to avoid account enumeration.

```ntnt
import { consume_password_reset, issue_password_reset } from "std/auth"
import { parse_form, redirect } from "std/http/server"

fn request_password_reset(req) {
    let form = parse_form(req)
    let reset = issue_password_reset(form["email"] ?? "")?

    // `token` is present for valid-shaped requests, not as an account-existence signal.
    // Keep the same UI either way; send the link out-of-band if configured.
    if reset["token"] != None {
        send_reset_email(form["email"] ?? "", reset["token"])
    }

    return redirect("/password-reset/sent")
}

fn finish_password_reset(req) {
    let form = parse_form(req)
    consume_password_reset(
        form["token"] ?? "",
        form["new_password"] ?? "",
        map { "revoke_sessions": form["logout_all_devices"] == "on" }
    )?

    // Not signed in yet: the login page also asks for a TOTP code, if set up.
    return redirect("/login")
}
```

Reset tokens are one-time records. Never log the returned token, store it in `local_user.metadata`, or echo it through unrelated API responses. If a token is missing, expired, malformed, replayed, or has a wrong verifier, `consume_password_reset(...)` returns the same `Err("Invalid password reset token")`. Existing sessions are preserved unless the app explicitly passes `map { "revoke_sessions": true }`; use that option for a reset-page checkbox like “log me out of all active sessions.”

### Local TOTP Enrollment and Verification

Use the local TOTP helpers when an app needs MFA without maintaining its own TOTP table. `begin_totp_enrollment(...)` stores pending secret material under the reserved `auth.totp` metadata namespace and returns an `otpauth://` setup URI for QR-code display. `confirm_totp_enrollment(...)`, `verify_local_totp(...)`, `totp_status(...)`, and `reset_totp(...)` return secret-free status maps; safe user payloads never expose pending or confirmed TOTP secrets.

The setup URI is secret-bearing because authenticator apps need it to enroll. Render it only in the setup response; do not log it, persist it in app metadata, cache it, or expose it through API responses unrelated to setup.

Use `totp_qr_svg(setup["uri"])?` to create the QR image locally—never send enrollment URIs to a third-party QR service. `totp_qr_svg(uri: String) -> Result<String, String>` also accepts `totp_uri(...)` output and needs no auth initialization. It encodes the original URI bytes as black-on-white SVG geometry with Q-level error correction and a four-module quiet zone; no label, URI or seed is interpolated into XML. Inputs must be valid TOTP `otpauth://totp/` URIs of at most 2048 UTF-8 bytes; invalid input or QR capacity overflow returns a secret-free `Err`. Preserve the white border when resizing, and treat the SVG itself as secret-bearing too. In an NTNT template, render only this helper's returned SVG with `{{{qr_svg}}}` (ordinary interpolation escapes XML); never raw-render the input URI or arbitrary user SVG. See `examples/totp_qr.tnt` for a standalone, no-network example.

Offer setup only to users who signed in with a local account, as below. An OAuth provider may report an email address it never verified, and looking the local account up by that address would let its owner replace someone else's second factor.

For login, keep password-verified users in a staged auth challenge until TOTP verification succeeds. Do not call `sign_in_session(...)` for a TOTP-required account until the second factor is complete. Pair TOTP routes with the app's normal rate limiting/backoff; `verify_local_totp(...)` verifies the code but does not own account lockout policy. Each code works once, so call it only once per submitted code.

Staged auth challenges are not authenticated sessions, so session CSRF helpers (`csrf_field`, `verify_csrf`) are intentionally not enough for pre-session forms. `begin_auth_challenge(...)` creates a challenge-bound CSRF nonce automatically. Render it with `auth_challenge_csrf_field(req, kind)` and verify submissions with `verify_auth_challenge_csrf(req, form["_csrf"], kind)` before mutating credentials, MFA state, or sessions.

```ntnt
import {
    auth_challenge_csrf_field,
    begin_auth_challenge,
    begin_totp_enrollment,
    complete_auth_challenge,
    confirm_totp_enrollment,
    current_auth_challenge,
    current_user,
    sign_in_session,
    totp_qr_svg,
    totp_status,
    verify_auth_challenge_csrf,
    verify_local_password,
    verify_local_totp
} from "std/auth"
import { html, parse_form, redirect } from "std/http/server"

fn start_totp_setup(req) {
    let user = current_user(req) otherwise return redirect("/login")
    if user["provider"] != "local" { return redirect("/login") }
    let setup = begin_totp_enrollment(user["email"], map { "issuer": "Admin" })?
    let qr_svg = totp_qr_svg(setup["uri"])?
    return html(template("totp_setup.html", map { "qr_svg": qr_svg }))
}

fn finish_totp_setup(req) {
    let user = current_user(req) otherwise return redirect("/login")
    if user["provider"] != "local" { return redirect("/login") }
    let form = parse_form(req)
    confirm_totp_enrollment(user["email"], form["code"] ?? "")?
    return redirect("/admin/security")
}

fn login(req) {
    let form = parse_form(req)
    let verified = verify_local_password(form["email"] ?? "", form["password"] ?? "")?
    let mfa = totp_status(form["email"] ?? "")?

    if mfa["enabled"] {
        return begin_auth_challenge(redirect("/login/totp"), map {
            "subject_id": verified["subject_id"],
            "kind": "mfa_pending",
            "data": map { "email": verified["email"] }
        })
    }

    return sign_in_session(redirect("/admin"), req, map {
        "subject_id": verified["subject_id"],
        "email": verified["email"]
    })
}

fn totp_login_page(req) {
    return html("""
<form method="post" action="/login/totp">
  {{{auth_challenge_csrf_field(req, "mfa_pending")}}}
  <input name="code" inputmode="numeric" autocomplete="one-time-code">
  <button type="submit">Verify</button>
</form>
""")
}

fn finish_totp_login(req) {
    let challenge = current_auth_challenge(req) otherwise return redirect("/login")
    if challenge["kind"] != "mfa_pending" { return redirect("/login") }
    let form = parse_form(req)
    if !verify_auth_challenge_csrf(req, form["_csrf"] ?? "", "mfa_pending") {
        return html("CSRF token missing or invalid", 403)
    }
    let email = challenge["data"]["email"] ?? ""
    verify_local_totp(email, form["code"] ?? "")?

    return complete_auth_challenge(redirect("/admin"), req, map {
        "subject_id": challenge["subject_id"],
        "email": email
    })
}
```

### Local Metadata and Group Authorization

Use `local_user(...)` and `update_local_user_metadata(...)` from trusted server-side code to read/update app-owned local identity metadata without creating a parallel auth model. Metadata is namespaced: `auth.*` is reserved for `std/auth` lifecycle helpers, while app data should live under namespaces such as `app` or `template`. Safe local-user payloads omit reserved auth metadata so TOTP/reset internals do not leak into templates or API responses.

For authorization, attach app-owned group IDs or claims during request-aware session completion, then use `has_group(...)` to gate pages and JSON/API endpoints. `std/auth` does not define RBAC policy; it only provides the session-data convention and helper.

```ntnt
import { has_group, require_auth, sign_in_session, update_local_user_metadata, verify_local_password } from "std/auth"
import { json, parse_form, redirect } from "std/http/server"

fn set_admin_group(email) {
    return update_local_user_metadata(email, map {
        "app": map { "group_ids": ["admins"] }
    })?
}

fn login(req) {
    let form = parse_form(req)
    let verified = verify_local_password(form["email"] ?? "", form["password"] ?? "")?
    let group_ids = app_group_ids_for_local_user(verified["subject_id"])

    return sign_in_session(redirect("/admin"), req, map {
        "subject_id": verified["subject_id"],
        "email": verified["email"],
        "data": map { "group_ids": group_ids }
    })
}

fn admin_api(req) {
    let auth_response = require_auth(req)
    if typeof(auth_response) == "Map" { return auth_response }
    if !has_group(req, "admins") {
        return json(map { "error": "forbidden" }, 403)
    }
    return json(map { "ok": true })
}
```

### Basic OAuth Setup

**Intermediate build: do not deploy for browser SSO.** Provider configuration and request-aware starts are available for integration tests, but callbacks cannot sign in. Hiding a sign-in button is not enough: with one provider, the default `/auth` page redirects to that provider’s start route automatically. Keep browser providers out of `enable_auth` and use your own local login page during the transition.

`oauth_start`, `oauth_exchange` and `create_session_from_oauth` are retired and return `Err`. Do not pass provider data to `sign_in_session` as a replacement. `oauth_refresh` returns `Err`; session reads do not contact providers.

Configure the final HTTPS URLs, not redirectors. Provider requests go directly to checked addresses and do not use proxy settings. For a loopback test provider only, set `APP_ENV=development` before starting NTNT. Keep credentials out of URLs and source. Handle a failed exchange without automatically resending a code or refresh token.

Provider map fields accept `Some(x)` and `Ok(x)`. `None` leaves a field out; an `Err` or a wrong type stops setup instead of selecting a default. For example, `"use_pkce": Some(true)` requests PKCE. Pass all custom settings in `oauth(name, config)`. Built-in `prompt` and `access_type` and custom `extra_params` appear in the browser URL. Never put credentials there.

With Redis or Valkey configured, `std/auth` uses that store alone for sessions, OAuth state, exchange records and staged challenges. An unavailable store is not a reason to switch to memory. A failed write may already have committed. Wait for the service to recover and start a fresh sign-in rather than resubmitting a one-time operation.

OAuth attempts use only the configured store, including SQLite and PostgreSQL. If a start cannot confirm the write or a callback cannot confirm consumption, the route returns HTTP 503 without issuing a cookie or redirecting. Do not retry an uncertain operation. Local sign-in and challenges keep their existing storage policies. Optional session lookups can report no session. `memory` remains an explicit single-process choice.

### Protecting Routes

Use the [Local Auth Quickstart](#local-auth-quickstart) to set up local authentication and mount your own form at `GET /login`. Initialize auth only once. These handlers redirect to `/login` without a destination. To keep the requested page, [use `sign_in_url` and forward the destination through the form](#returning-to-the-requested-page).

```ntnt
import { enable_auth, get_user, validate_csrf } from "std/auth"
import { get_env } from "std/env"
import { html, redirect, status } from "std/http/server"

enable_auth([], map {
    "session_secret": unwrap(get_env("SESSION_SECRET")),
    "session_store": get_env("AUTH_STORE") ?? "sqlite:./auth.db",
    "logout_url": "/"
})

fn dashboard(req: Request) -> Response {
    let user = get_user(req) otherwise { return redirect("/login") }
    return html(template("dashboard.html", map { "user": user }))
}

fn update_settings(req: Request) -> Response {
    let user = get_user(req) otherwise { return redirect("/login") }
    let csrf_ok = validate_csrf(req)
    if typeof(csrf_ok) == "Map" { return status(403, "Invalid CSRF token") }
    // Validate and save the settings here.
    return redirect("/dashboard")
}
```

### Session Data

```ntnt
import { set_session, session_data } from "std/auth"
import { response, text } from "std/http/server"

// In a handler, replace the whole map, not just the fields that changed.
fn save_theme(req: Request) -> Response {
    let result = set_session(req, map { "theme": "dark" })
    if is_err(result) { return response(400, map {}, "Could not save preferences") }
    let data = session_data(req) ?? map {}
    return text(data.theme ?? "default")
}
```

`set_session` stores `Some(x)` and `Ok(x)` as `x`, and `None` as JSON null.
An empty map clears custom data. If a field contains an `Err`, a secret, a
function, a runtime handle or a non-finite number, the call returns `Err`
without changing the saved map. The same applies beyond 127 nested maps or
lists (including the outer map), or if a map's first sorted key is the JSON
reader's reserved `$serde_json::private::RawValue` marker.

Handle maps include those with a string `_batch_id` or an integer
`_kv_store_id`, `_sqlite_connection_id`, `_pg_connection_id`, `_cache_id` or
`_template_id`. Use other names for application IDs.

### CSRF Protection in Forms

```html
<form method="POST" action="/settings">
    <input type="hidden" name="_csrf_token" value="{{user.csrf_token}}">
    <!-- form fields -->
</form>
```

### JWT (Stateless Tokens)

```ntnt
import { jwt_sign, jwt_verify } from "std/auth"

let token = unwrap(jwt_sign(map { "user_id": 42, "role": "admin" }, "secret", map { "exp": 3600 }))
let claims = unwrap(jwt_verify(token, "secret"))
// claims = { "user_id": 42, "role": "admin", "exp": ..., "iat": ... }
```

### Built-in Auth Routes

With the default `route_prefix` of `/auth`, `enable_auth()` registers these sign-in and sign-out routes:

- `GET /auth` — Built-in provider chooser. With a single provider and the default login page enabled, this redirects to `/auth/{provider}`. It does not serve your local login form.
- `GET /auth/{provider}` — Start the OAuth flow for one provider
- `GET /auth/{provider}/callback` — Refuse completion without issuing a session cookie; a bound attempt can preserve its page on the failure redirect.
- `POST /auth/logout` — Clear the session and redirect to `logout_url`

There is no `login_url` option. Local-only apps pass an empty provider array and mount their own login form (see the Local Auth Quickstart). Every call form (`enable_auth(providers)`, `enable_auth(providers, options)`, `enable_auth(providers, "preset")`, `enable_auth(providers, "preset", overrides)`) accepts the same option keys.

### Returning to the Requested Page

Return destinations are opt-in for both local sign-in and OAuth. The [Local Auth Quickstart](#local-auth-quickstart) and [Protecting Routes](#protecting-routes) examples leave `return_to_requested_url` off. Turning it on lets `sign_in_url` build a link with a destination. It does not change a fixed `redirect("/login")` or `redirect("/dashboard")`.

For OAuth integration tests with the option enabled, the built-in guard redirects a signed-out visitor from `/reports/42?view=history` to `/auth?return_to=/reports/42%3Fview%3Dhistory`. The provider receives opaque state, not the page. During the transition, the callback can pass that destination once to a local `after_failure` page, not sign the visitor in.

Off-site targets, paths under the auth route prefix, dot segments, control characters and targets over 2048 bytes are rejected. Destinations grant no access: the page still checks the session and authorization. Browsers never send a URL fragment (`#section`).

For local sign-in, set `"return_to_requested_url": true` in the existing `enable_auth` options. The example uses one flag for that option and the form handler. Merge the imports and option into your existing setup; do not initialize auth twice.

```ntnt
import { enable_auth, get_user, safe_return_to, sign_in_session, sign_in_url } from "std/auth"
import { get_env } from "std/env"
import { redirect, text } from "std/http/server"
import { html_escape, split } from "std/string"

let keep_destination = true
enable_auth([], map {
    "session_secret": unwrap(get_env("SESSION_SECRET")),
    "session_store": get_env("AUTH_STORE") ?? "sqlite:./auth.db",
    "return_to_requested_url": keep_destination,
    "logout_url": "/"
})

fn members(req: Request) -> Response {
    let user = get_user(req) otherwise { return redirect(sign_in_url(req, "/login")) }
    return text("Members area")
}

fn local_destination(value: String) -> String {
    if !keep_destination { return "/dashboard" }
    let page = safe_return_to(value) ?? "/dashboard"
    let path = split(split(page, "?")[0], "#")[0]
    if path == "/members" || path == "/dashboard" { return page }
    return "/dashboard"
}

fn return_field(req: Request) -> String {
    let page = local_destination(req.query_params["return_to"] ?? "")
    return "<input type=\"hidden\" name=\"return_to\" value=\"#{html_escape(page)}\">"
}

fn finish_login(req: Request, form: Map<String, String>, session: Map<String, Any>) -> Response {
    let page = local_destination(form["return_to"] ?? "")
    return sign_in_session(redirect(page), req, session)
}
```

1. Use the `members` guard instead of a fixed redirect. A signed-out GET or HEAD for `/members?tab=history` now goes to `/login?return_to=/members%3Ftab%3Dhistory`. A POST goes to `/login` and is never replayed.
2. On `GET /login`, include the HTML from `return_field(req)` inside your existing `<form method="post" action="/login">` alongside the login and CSRF fields. The hidden field carries the destination, not proof of identity.
3. In `post_login`, after CSRF and all required authentication checks, replace the fixed `sign_in_session(redirect("/dashboard"), req, …)` with `finish_login(req, form, session)`. Pass the parsed form and the **same server-built session map** as before, never a session supplied by the form. For a multi-step login, keep the destination with the pending challenge until the last step.

The hidden field can be edited, so `finish_login` checks it again. Adapt the allowed paths to your app, excluding login and logout routes. Missing, unsafe or unlisted destinations fall back to `/dashboard`. Setting `keep_destination` to `false` also ignores a submitted destination. The built-in `magic_link_flow` still uses `success_url`; it does not copy page URLs into email.

A PostgreSQL store needs a nullable `auth_oauth_states.return_to` column for this option. New stores have it. An existing store gets it when the app first starts with the option as the schema owner; a runtime login without DDL rights reports the missing column until then. Apps without the option start as before on stores without the column.

---

## Key-Value Store (`std/kv`)

Redis/Valkey or SQLite-backed key-value store with TTL support. `rediss://` and `valkeys://` URLs use verified TLS; `redis://` and `valkey://` are plaintext (see [Runtime TLS](#runtime-tls-postgresql-redisvalkey)).

```ntnt
import { open, close, get as kv_get, set, del, has, list, expire, ttl } from "std/kv"
// Rename `get`: a plain `get` import would shadow the route builtin get("/path", handler)

// Choose one: a SQLite path, or a URL such as redis://localhost:6379.
let kv = unwrap(open("./cache.db"))

// Basic operations
set(kv, "user:1", map { "name": "Alice", "role": "admin" })
let user = unwrap(kv_get(kv, "user:1")) // Option<Any> — returns None if missing

// TTL (time-to-live)
set(kv, "session:abc", "active", map { "ttl": 3600 })  // Expires in 1 hour
expire(kv, "user:1", 86400)                         // Set TTL on existing key
let remaining = unwrap(ttl(kv, "session:abc"))       // Seconds remaining

// Check and list
let exists = unwrap(has(kv, "user:1"))               // Bool
let keys = unwrap(list(kv, "user:"))                  // All keys with prefix "user:"

// Delete
del(kv, "session:abc")
unwrap(close(kv))
```

Values are automatically serialized — maps and arrays are stored as JSON.

### Redis and Valkey deadlines

`open(url)` and `with_store(url, callback)` retain the [default setup budgets](#runtime-tls-postgresql-redisvalkey). An established connection has no command or inactivity timeout by default. A silent peer can block an ordinary caller and others sharing its handle. A [cancelled job](#public-kv-interruptions) can leave its own wait.

Pass an optional final map to limit waits on **this Redis or Valkey store**, including after reconnect:

```ntnt
import { open, with_store, close, get_int } from "std/kv"
let limits = map { "connect_timeout_ms": 3000, "idle_timeout_ms": 500, "operation_timeout_ms": 2000 }
let cache = unwrap(open("redis://localhost", limits))
unwrap(close(cache))
let count = with_store("valkey://localhost", fn(db) { get_int(db, "count", 0) }, limits)
```

- `connect_timeout_ms` sets a **single** budget for trust loading, DNS, all address attempts, TCP, TLS and setup. It does not limit later commands or stop a native DNS lookup already underway. Back off before retrying setup; native lookups share bounded process-wide capacity.
- `idle_timeout_ms` limits the gap between Redis reads or writes during a command or pipeline, starting when the exchange begins. Only bytes transferred at the Redis protocol layer restart this clock. It does not close an unused connection. A slow stream can keep going indefinitely with this setting alone.
- `operation_timeout_ms` sets a fresh budget per command or whole pipeline through the last reply byte, including `EXEC`. A partial reply does not restart it. Each `SCAN` page, script load or follow-up command has its own budget. This does not bound waiting for the shared handle, running the callback or completing a multi-command workflow.

In this example, a 500 ms pause ends the exchange. Even if bytes keep arriving, the entire exchange still has to finish within 2000 ms.

Each setting is optional. Use integer milliseconds from 1 to 4294967295. Unknown keys, invalid values and timeout settings on SQLite raise an error before opening the store. These limits do not configure job queues or authentication. Invalid settings and connection failures raise errors rather than returning `Err` from `open`. Use `try { unwrap(open(url, limits)) }` to catch them.

Connection loss or timeout raises a runtime error. Use `try` to catch it. The client discards the broken socket without resending the command. A later independent operation on the same handle can reconnect. A write may already have committed. When a public KV interruption escapes a persistent job, the worker [preserves the attempt for reconciliation](#public-kv-interruptions) instead of retrying the entire body. Application code can still repeat a write. Check durable effects before retrying; make repeatable work idempotent.

For legacy records, a connection lost during type lookup is an error, not a string or a missing value. If a `set` or `del` error says `primary reply confirmed`, the primary command replied and the separate legacy type cleanup was interrupted. Do not repeat the primary write just to retry cleanup. These errors identify the primary key by `key_sha256` (the first 16 hex digits of its UTF-8 SHA-256 digest), not its raw text. SQLite and the internal job store have separate policies.

### Store lifetime

Keep a long-lived store per HTTP worker. Dropping or reassigning a handle does not close it. `close(kv)` returns `Ok(true)` for the first close and `Ok(false)` when the entry is already gone. It invalidates every copy immediately for new calls (`Invalid or closed KV store`); operations that already acquired the connection may finish. It does not delete persistent data. Treat handles as opaque, process-local values: never log, serialize, or edit them. They may contain credentials and carry close authority.

Use `with_store` for temporary work. It returns exactly what the callback returns and propagates errors. The runtime closes the handle on normal or early return and on unwinding, including cancellation that unwinds the callback. It does not interrupt an operation that is still running. A copy that escapes the callback is no longer usable.

```ntnt
import { with_store, set, get_int } from "std/kv"
let answer = with_store(":memory:", fn(db) {
    unwrap(set(db, "answer", 42))
    return get_int(db, "answer")
})
assert(answer == 42)
```

If you choose to replace the handle instead of letting the next operation reconnect, probe with a read, clear the worker's cached slot, close the failed handle, then open a replacement. Publish only a successful replacement. If opening fails, leave the slot empty and report unavailable. Never replay a write whose outcome is unknown.

```ntnt
import { open, close, has as kv_has } from "std/kv"
let mut cached = None
fn ensure_cache(url) {
    if is_some(cached) {
        let old = unwrap(cached)
        let checked = try { unwrap(kv_has(old, "probe")) }
        if is_ok(checked) { return true }
        cached = None
        unwrap(close(old))
    }
    let next = try { unwrap(open(url)) }
    if is_err(next) { return false }
    cached = Some(unwrap(next))
    return true
}
```

### What KV Stores

`set` and `set_nx` store text, numbers, Bools, maps and lists. `Some(x)` and
`Ok(x)` are stored as `x`, at any depth. `set(store, key, None)` deletes the key.
KV refuses `Err`, functions and opaque values such as TCP sockets. NaN and
infinity inside a map or list are invalid JSON. Never store a handle: a KV
handle is itself a map, so its fields can be saved as data, including the
store URL. For a rejected field, the error can identify the path:
`KV key "cart:7" can't store "total": it is an Err (...)`.

Maps and lists can nest up to 127 levels on SQLite or 126 on Redis/Valkey,
which uses one level for the type tag. Count the outermost map or list, but
not `Some` or `Ok`. Both writes reject deeper values before changing the key
or its expiry.

### Integer counters

`incr`, `decr`, `incr_by` and `decr_by` start a missing key at zero. Each
operation atomically returns the new `Int` and keeps any existing expiry.
Use `set(cache, "visits", 42)`, not `set(cache, "visits", "42")`. A non-integer
value or signed 64-bit overflow returns `Err` without changing the key or its
expiry. `decr_by` must also be able to negate its amount. Redis counters
require Redis 6.0 or newer (`SET KEEPTTL`) or Valkey. On legacy stores, check
for a leftover `:__type` hint before reusing a key for text. The public writers
protect numeric strings that fit a signed 64-bit integer, not larger identifiers.

### KV Typed Helpers

Typed helpers use defaults for missing or unparseable values. A transport timeout raises an error instead of returning the default:

```ntnt
import { open, get_int, get_float, get_json, get_str } from "std/kv"

let count = get_int(kv, "stats:visits", 0)          // Int, default 0
let rate = get_float(kv, "config:rate", 1.0)         // Float, default 1.0
let data = get_json(kv, "cache:user:1", map {})      // Parsed JSON, default empty map
let name = get_str(kv, "user:name", "Anonymous")     // String, default "Anonymous"
```

---

## Email (`std/email`)

SMTP email for signup confirmations, password resets, and notifications.
Configure once at startup; `send_email()` returns
`Ok(map { "message_id", "transport" })` or `Err(message)` — bad addresses
and SMTP failures are `Err` values, never crashes.

```ntnt
import { configure_email, send_email, send_email_batch } from "std/email"
import { get_env } from "std/env"

configure_email(map {
    "host": get_env("SMTP_HOST") ?? "smtp.example.com",
    "port": 587,                    // 587 STARTTLS (default), 465 implicit TLS
    "username": get_env("SMTP_USER") ?? "",
    "password": get_env("SMTP_PASS") ?? "",
    "from": "hello@myapp.com",
    "from_name": "My App"
})

let result = send_email(map {
    "to": "user@example.com",       // string or array of strings
    "subject": "Welcome!",
    "html": template("emails/welcome.html", map { "name": name }),
    "text": "Welcome, #{name}!"     // both = multipart with plain-text fallback
}) otherwise { return status(500, "Email failed: #{err}") }
```

- **Development/CI**: `configure_email(map { "transport": "log", "from": "dev@localhost" })`
  prints emails to stderr and reports them as sent — no SMTP server needed.
  `NTNT_EMAIL_MODE=log` forces log mode over any config.
- Options: `to` (required), `subject` (required), `text` and/or `html`,
  `cc`, `bcc`, `reply_to`, per-message `from`/`from_name` overrides.
- Mail settings and message fields accept `Some(x)` and `Ok(x)`. Use `None` to omit a field, not a recipient list entry. Supply both SMTP credentials or neither. `configure_email()` checks the default sender before replacing the current settings. If configuration fails, the old settings stay in place. SMTP setup and delivery can still fail at send time. An invalid message returns `Err` without being sent.
- `send_email_batch([...])` reuses one connection and returns
  `Ok(array of per-email results)` — one bad email doesn't stop the rest.

---

## Logging (`std/log`)

Structured logging with configurable levels.

```ntnt
import { log_info, log_warn, log_error, log_debug, set_log_level, request_logger } from "std/log"

set_log_level("info")  // "debug", "info", "warn", "error"

log_info("Server started", map { "port": 8080 })
log_warn("Rate limit approaching", map { "current": 95, "max": 100 })
log_error("Database connection failed", map { "host": "localhost", "error": err })
log_debug("Cache hit", map { "key": "user:42" })

// Request logging middleware
use_middleware(request_logger())  // Logs method, path, status, duration for every request
```

---

## Concurrency (`std/concurrent`)

Structured concurrency: tasks, channels, schedules, and cooperative cancellation.

### Channels

```ntnt
import { channel, send, recv, recv_timeout, try_recv, close } from "std/concurrent"

// channel() returns [TxChannel, RxChannel] — always destructure
let [tx, rx] = channel()
send(tx, "hello")                // Returns true (false if receiver closed)
let msg = recv(rx)               // Blocks until value available; returns Unit on disconnect
let msg = recv_timeout(rx, 5000) // Option — None on timeout or disconnect
let msg = try_recv(rx)           // Option — None if no message waiting
close(rx)                        // Removes receiver from registry; future send() → false
```

**Two-handle design:** `tx` (TxChannel) is the sender; `rx` (RxChannel) is the receiver. When all `tx` clones drop (e.g. a spawned task exits), `recv(rx)` automatically returns `Unit` — no sentinel needed. Mirrors Rust's own channel ownership semantics.

Channels are single-consumer: only one task should call `recv()` at a time.

**Serializable types for send/recv:** Int, Float, Bool, String, Array, Map, Struct, Enum.

### Tasks (spawn/await)

```ntnt
import { spawn, await_task, try_await, cancel_task, sleep_ms } from "std/concurrent"

// Handler must be zero-parameter (no params, including no defaults)
let task = spawn(fn() {
    sleep_ms(100)
    42
})

// await_task blocks and returns Result, then marks the task as consumed
// While its bounded recent-history record remains, try_await returns {status: "consumed"}
let result = await_task(task)  // Ok(42) or Err("message")
match result {
    Ok(val) => print("got: " + str(val)),
    Err(e) => print("error: " + str(e))
}

// try_await peeks without removing (returns Map with status + result)
let status = try_await(task)
// { "status": "running"|"completed"|"failed"|"panicked"|"consumed"|"expired", "result": Ok(val)|Err(msg)|None }

// cancel_task sets cooperative cancellation flag (checked at yield points)
cancel_task(task)  // Task exits at next recv/recv_timeout/sleep_ms/fetch call
```

**What a task can use.** A task runs in its own interpreter on its own thread. It gets a *copy* of everything its body uses:

- serializable values (Int, Float, Bool, String, Array, Map, Struct, Enum), native functions and enum constructors (including aliases);
- your own NTNT functions, from the same file or imported, including the helpers *they* call, recursion and mutual recursion. Each function is copied along with the values it uses.

Changes a task makes to those copies (for example `counter = counter + 1` inside a helper) stay inside the task; send results back with the return value or a channel. If anything reachable from the task can't be copied (secrets, process or TCP handles, closures stored in maps), `spawn()` fails before the task starts and names the path, e.g. `task -> outer -> call_a -> handlers`. The same rule applies to `spawn`, `after`, `schedule`, `parallel` and `race`.

Task capture follows the argument of `old(x)` without copying an unrelated binding named `old`. Copying a value into a task does not guarantee that `old()` can snapshot it. For example, `old(xs)[0]` can read a body-local `xs`, and a map snapshot becomes `Unit` ([#322](https://github.com/ntntlang/ntnt/issues/322)).

Capture analysis is conservative around early returns: a local declared after control flow or a potentially returning initializer may still require a serializable outer binding with the same name, even when a particular call shadows it.

Struct invariants are enforced inside tasks. A rule that reads only the struct's own fields (`invariant value >= 0`) works as it does outside a task. A rule that calls a helper or reads a constant isn't supported in tasks yet: building that struct in a task fails with a clear error (it is never skipped), so build it outside the task.

```ntnt
fn normalize(value) { return value + 1 }
let task = spawn(fn() { normalize(41) })   // Ok(42)
```

### Task retention and recent history

No retention configuration is required for normal use. `std/concurrent` keeps execution/results separate from compact, bounded **process-local RAM history**:

- Running tasks are not evicted to satisfy a retention budget. Cancellation remains cooperative.
- Completed, unconsumed public task results are retained for up to **one hour of inactivity**, subject to **100,000 results** and **128 MiB of estimated serialized storage**. Oldest eligible results expire when a limit is reached. Successful peeks refresh result recency, but cannot bypass count/byte limits.
- `await_task()` consumes the result/error and releases the registry's heavy execution entry. The returned value belongs to the caller; consuming a task does not invalidate that value.
- Compact history retains task ID, kind, state/outcome, timing and duration—not captures, full results, arbitrary error text, or synchronization objects. Its defaults are **24 hours after retirement**, **100,000 records**, and **64 MiB of conservatively estimated record/index storage**, whichever limit is reached first.
- `try_await()` reports `consumed` or `expired` with `result: None` while that compact record remains. Once history is pruned, the handle is invalid; history is best-effort, not permanent.
- `gather()`/`parallel()`/`race()` children belong to their enclosing operation. They do not become public recent history and are removed on collection or cleanup. Their actively owned results are not subject to the public unconsumed-result retention budget. A cancelled, non-cooperative loser may keep running until it exits; cleanup does not block a successful `race()` winner waiting for that loser.

These budgets cover runtime-retained task state, not all process RSS: active execution, caller-owned values, separately owned channel buffers and allocator overhead have their own lifetimes. History disappears when the process restarts. Use the existing KV-backed `std/jobs` abstraction for durable/cross-process job status; this task-retention change does not modify durable job retention or add a global task-list API.

**Advanced compatibility setting:** `NTNT_TASK_REMOVAL_TTL` now controls only compact-history age, in seconds from consumption/expiration; the default is **86400**, not the former seven-day heavy-entry lifetime. Set it before the concurrency runtime initializes (normally before starting the process). Zero disables compact-history retention; an unparseable value falls back to the default. Count/byte bounds still apply, so a longer TTL does not guarantee a handle remains available. Result and count/byte defaults are fixed in this slice; no additional tuning knobs are required or introduced.

### Process-local task inspection

```ntnt
import { task_stats } from "std/concurrent"

let stats = task_stats()
print(stats.active_tasks)
print(stats.retained_results)
print(stats.retained_result_bytes)
```

`task_stats()` returns a fixed six-key map of nonnegative `Int` values:

- `active_tasks`: slots reserved against the process-wide `NTNT_MAX_TASKS` limit (default 1024). Registration reserves a slot before the thread starts. Delayed tasks count during the delay, job workers count while running, and cancelled children count until they finish. A failed thread start gives its slot back.
- `tracked_tasks`: heavy task-registry entries, including running tasks and unconsumed completions (also structured children); excludes compact history.
- `retained_results`: unconsumed public task outcomes, including failures and panics; excludes structured-operation child results.
- `retained_result_bytes`: the existing estimated serialized-result and error-string storage charge for those public outcomes.
- `history_records`: retained compact consumed/expired records.
- `history_bytes`: the existing conservative compact-record/index storage charge; zero when history is empty.

A completed task frees its slot even if you haven't read the result. Do not expect `active_tasks` to equal `tracked_tasks - retained_results`: forgotten work may still be running, and structured children have separate result ownership. These are current gauges, not lifetime totals.

Inspection is constant-time, contains no task IDs, payloads, error text or captured values, and does not consume results, refresh their inactivity clocks, or trigger eviction. Normal reaping/completion/observation still enforces retention. Byte counts are **not total process memory**: they exclude active captures, structured child results, separately owned channels, caller-owned values and allocator scratch. Statistics cover the whole process, not just the calling interpreter or HTTP request; they reset when that process restarts. There are no new retention settings or task-list API.

### Delayed Execution

```ntnt
import { after, await_task } from "std/concurrent"

let task = after(1000, fn() { "delayed" })       // 1000ms delay
let task = after("5s", fn() { "five seconds" })  // String interval: ms, s, m, h
let result = await_task(task)                     // Result<Any, String>
```

### Scheduled Execution

```ntnt
import { schedule, cancel_schedule, sleep_ms } from "std/concurrent"

// Zero-duration intervals are rejected
let sched = schedule("5s", fn() {
    print("tick")
})

sleep_ms(30000)
cancel_schedule(sched)  // Sets flag AND removes from registry
```

Schedule ticks run in separate threads with `catch_unwind` — panics don't kill the schedule.
Overlap prevention: a new tick won't start until the previous one finishes.

On the first uncaught contract violation per schedule, NTNT queues a warning
with the schedule ID and source line when known, not the expression or values.
Later ticks don't wait for stderr. Delivery is best effort: a full queue,
unavailable writer or process exit can drop the warning. Use a channel if the
caller needs an outcome for every tick.

### Cancellation Yield Points

These functions check the cooperative cancellation flag:
- `recv()`, `recv_timeout()` — from `std/concurrent`
- `sleep_ms()` — from `std/concurrent`
- `fetch()` — from `std/http`

**Important:** `sleep()` from `std/time` is NOT cancellation-aware. Use `sleep_ms()` from `std/concurrent` in spawned tasks.

### Timing

```ntnt
import { sleep_ms, thread_count } from "std/concurrent"

sleep_ms(1000)         // Cancelling the task interrupts the sleep
let cpus = thread_count()  // Available CPU threads
```

### Composition: gather and race

`gather` runs tasks at the same time and gives their values in the order you
listed them:

```ntnt
import { gather, race } from "std/concurrent"

// Different tasks, all at once
let [user, orders] = gather([
    fn() { get_user(id) },
    fn() { get_orders(id) }
]) otherwise { return json(map { "error": str(err) }, 503) }

// One task for each item, 5 at a time (8 unless you set a limit)
let pages = gather(urls, fn(url) { fetch(url) }, map { "limit": 5 }) otherwise { return [] }
```

A task that returns `Ok(x)` gives `x`, so `user` above is the user and not
`Ok(user)`. If several children fail, `gather` returns the first failure
they report, not the first in the input list. If the caller observes its own
cancellation while collecting results, it raises `Task cancelled` instead.
Either event stops waiting callbacks from starting. Running callbacks are
asked to stop; cancellation can't undo earlier writes or other effects.

To keep the results of the tasks that worked, handle the error inside the task,
where it becomes an ordinary value:

```ntnt
let pages = gather(urls, fn(url) { fetch(url) ?? None })
```

`parallel(fns)` is the older form. It wraps every result in `Ok`, so a task that
returns `Ok(x)` gives `Ok(Ok(x))`. Existing code keeps working; use `gather` in
new code.

```ntnt
// Race N functions — first Ok wins, cancel the rest
// Tasks that fail or return Err are skipped; all fail → returns last Err
let winner = race([fn() { fetch(primary) }, fn() { fetch(fallback) }])
```

---

## Background Jobs (`std/jobs`)

Persistent background job processing with retry, backoff, priority queues, rate limiting, concurrency limits, deduplication, and scheduled execution.

### Defining Jobs

```ntnt
job SendEmail on emails (retry: 5, backoff: "exponential") {
    perform(to: String, subject: String) {
        print("Sending to #{to}: #{subject}")
    }
    on_failure(error, attempt) {
        print("Failed (attempt #{attempt}): #{error}")
    }
}
```

**Syntax:** `job Name on queue_name (options) { perform(params) { body } on_failure(params) { body } }`

- `on queue_name` — assigns the job to a named queue (optional, defaults to `"default"`)
- `on_failure` is optional. An ordinary failure invokes it with the error message and attempt number after the worker confirms ownership. An explicit job timeout, unresolved public KV interruption or uncertain child admission in a failing `perform` skips it. A later force-stop or lease loss cannot undo a handler that already ran.

### Job Options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `retry` | Int | 3 | Max retry attempts before marking dead |
| `backoff` | String | `"exponential"` | `"exponential"`, `"linear"`, or `"constant"` |
| `timeout` | Int | none | Positive seconds, checked after `perform` returns. Reaching the limit leaves the attempt `outcome_unknown`. |
| `priority` | String or Int | `"normal"` (50) | `"critical"` (5), `"high"` (25), `"normal"` (50), `"low"` (85), or raw 0-99 |
| `rate` | String | none | Rate limit: `"100/minute"`, `"5/second"`, `"1000/hour"` |
| `concurrency` | Int | none | Max simultaneous instances of this job type, held by execution leases (see [Durable Claims](#durable-claims-and-crash-recovery)) |
| `unique` | Int | none | Dedup window in seconds (SHA-256 hash of type + args) |
| `expires` | Int | none | Seconds — job skipped if older than this when claimed |

There is no default job runtime limit. A persistent worker checks the stored
`timeout` **after** the body finishes, even if it returns successfully. It does
not interrupt a blocked call. At or beyond the limit, the worker records
`outcome_unknown` with reason `job_timeout` instead of calling `on_failure`,
retrying or declaring the job dead. This also applies with `retry: 0`. The
attempt does not count as a saved failure or settle a batch member. Check the
external effect before [resolving the attempt](#resolving-an-uncertain-attempt).
An error from an individual operation is not itself a job timeout.

```ntnt
// Full example with all options
job ProcessPayment on payments (
    retry: 3,
    backoff: "exponential",
    timeout: 120,
    priority: "critical",
    rate: "100/minute",
    concurrency: 5,
    unique: 3600,
    expires: 7200
) {
    perform(payment_id: String) {
        charge(payment_id)
    }
}
```

`rate` limits admission, not how long `perform` may run. A job over its `rate`
or `concurrency` goes back in the queue with a later start time, and the worker
takes the next job. So jobs of a limited type may not run in the order they were
queued. The rate counter expires after two windows. If the charge reply is lost, the worker skips `perform`
and tries to requeue the job while it still owns the lease. If the execution
lease expires first, recovery records `outcome_unknown`. A later admission
can consume another slot, so the counter does not tell you how many times
the job ran.

### Public KV interruptions

When a persistent worker observes cancellation or lease loss, it stops its own
synchronous Redis/Valkey wait in `perform` or `on_failure`. This applies to
`open()`, `with_store()`, waiting for a shared handle and commands in progress.
A cancelled waiter leaves the current owner's connection alone. If the job was
already using the connection, an interrupted exchange drops the socket without
resending the command. A later operation can reconnect.

A remote force-stop takes effect locally when the worker detects it, not
necessarily when the CLI returns. A command the server already accepted can
still finish, including a bulk deletion such as `flush()`. The stored force-stop
or lease recovery outcome still governs reconciliation. This is not a timeout
on healthy work or a way to interrupt arbitrary code or spawned tasks.

Suppose `perform` increments a counter, then loses the reply to a read. Retrying
the **job** could increment the counter again, even though the last command was
read-only. For synchronous public Redis/Valkey calls through `open()` or
`with_store()`, a persistent worker records `outcome_unknown` with a reason:

- `kv_reply_lost`: an established exchange was interrupted. A write may have committed.
- `kv_cleanup_interrupted`: the primary `set` or `del` replied; the separate legacy
  type cleanup did not. Do not repeat the primary just to finish cleanup.
- `kv_setup_timeout`: setup failed and at least one address or preparation step
  timed out. The new command did not start. Earlier effects may still need
  verification. Successful failover does not count as a setup failure.

A Redis or Valkey queue command can time out inside a job, even during a
read such as `jobs_status()`. If `perform` then fails, the worker records
`outcome_unknown` instead of running the handler or repeating the job.
`job_store_timeout` identifies the wait, not a failed write or an expired
job lease. Check earlier effects too. A timeout in `on_failure` blocks replay
even if caught there (`on_failure_job_store_timeout`). More specific evidence,
such as an unconfirmed child admission, takes precedence over this reason.
A receipt that settles the same operation clears only that timeout. A failed
batch event report after a confirmed cancellation does not block retry.

A lost Redis or Valkey job-control write reply can also make replay unsafe.
`job_control_unconfirmed` or `on_failure_job_control_unconfirmed` means a
pause, resume, retry, cancellation, history deletion or resolution may have
committed. Check the target and any newer changes before deciding what to do.
For example, repeating `resume_queue` could remove a newer pause. Confirmed
rejections and lost replies to cleanup after a confirmed pause or resume do not
set this reason. A matching resolution receipt confirms the decision.

If `perform` fails after an interruption, changing the error message or making
another successful call does not make the earlier effect safe to repeat. The
reason describes an observed interruption, not a list of all effects. Catching
the error and returning normally remains application-controlled. A returned
language `Err` is still a value. If a `defer` raises an error after a KV
interruption, the worker cannot tell whether cleanup re-raised the original
error. It preserves the attempt for verification even if the body otherwise
succeeded. The job's own timeout takes precedence if it fired.

The `on_failure_` prefix identifies an interruption in the authorized handler,
for example `on_failure_kv_reply_lost`. Even catching it there cannot authorize
another run of the failed body. `on_failure_panic` identifies a handler panic
without a recorded KV interruption. Verify both blocks. No new failed attempt is
counted, no automatic replay occurs, and a tracked member remains outstanding.

A complete server refusal or ordinary application error alone follows the existing
failure policy. Child publication has [separate rules](#child-admission-in-a-persistent-job).
This is not a guarantee for arbitrary external I/O or work outside the synchronous
invocation. No new deadline is imposed.

### Job Contracts (requires/ensures)

Jobs support ntnt's contract system for argument validation:

```ntnt
job ProcessPayment on payments (retry: 3)
    requires payment_id != ""
    ensures result != None
{
    perform(payment_id: String) {
        let charge = process_charge(payment_id)
        return charge
    }
}
```

- `requires` — checked before perform runs; violation fails the job immediately
- `ensures` — checked after perform completes; violation fails the job

### Multi-File Job Organization

Jobs follow the same progressive disclosure pattern as routes:

**Small app — everything in one file:**
```ntnt
// server.tnt
import { fetch } from "std/http"

job SendEmail on emails {
    perform(to, body) { fetch("https://api.mailgun.net/...", map { ... }) }
}

listen(8080)
```

**Medium app — jobs in a separate file, explicitly imported:**
```ntnt
// server.tnt
import "./lib/jobs.tnt"
listen(8080)
```

```ntnt
// lib/jobs.tnt
import { fetch } from "std/http"

job SendEmail on emails {
    perform(to, body) { fetch("https://api.mailgun.net/...", map { ... }) }
}
```

**Large app — auto-discovered job directory:**
```
my-app/
├── server.tnt
├── lib/
│   └── notifications.tnt
└── jobs/
    ├── send_email.tnt
    ├── process_order.tnt
    └── generate_report.tnt
```

```ntnt
// server.tnt
jobs("jobs/")          // auto-discover and register all jobs
routes("routes/")      // auto-discover and register all routes
listen(8080)
```

Each job file has its own imports (evaluated in the shared interpreter context):
```ntnt
// jobs/send_email.tnt
import { fetch } from "std/http"
import { notify } from "../lib/notifications.tnt"

job SendEmail on emails (retry: 3) {
    perform(to, subject, body) {
        fetch("https://api.mailgun.net/v3/...", map { ... })
        notify("Email sent to #{to}")
    }
}
```

`jobs()` works exactly like `routes()`:
- Recursively scans for `.tnt` files
- Evaluates each file (registering `job` declarations)
- Files sorted alphabetically for deterministic order
- Hot-reload picks up new/changed job files automatically (dev mode)
- Workers re-discover jobs on startup via the same `jobs()` call

### Breaking change: persistent job stores in 0.6.11

Keep the `std/jobs` calls. **Do not point 0.6.11 at a populated 0.6.10 job store.**
Stop producers and schedules, drain ready, delayed and retry work on the old
runtime, investigate unfinished effects, then stop workers and queue tools.
Back up the store and keep its matching runtime. Start every writer together on
a fresh SQLite file or a dedicated, empty Redis/Valkey database. Draining alone
may leave history, reservations and indexes. Do not copy `jobs:*` keys, add a
marker by hand, or mix versions. For rollback, stop new writers, reconcile any
new effects, then use the old snapshot and binary together.

The first writer initializes `jobs:format` only in an empty `jobs:` namespace.
An incompatible store is rejected, not converted, cleared or replayed. Keep
that namespace exclusively for NTNT. Redis/Valkey need `GET` and `PTTL` on the
marker, `SCAN` to check an unmarked store, and `SET` for initialization. Cold
read-only inspection never installs the marker. CLI reads (including text
status, list and batch detail) require an existing SQLite store; they do not
create one. `std/kv` data outside the
queue namespace does not need conversion.

### Enqueueing Jobs

```ntnt
import { enqueue, enqueue_in, enqueue_at } from "std/jobs"

// Immediate
let id = unwrap(enqueue("SendEmail", map { "to": "alice@example.com", "subject": "Hello" }))

// Delayed (seconds)
enqueue_in("SendEmail", 3600, map { "to": "bob@example.com", "subject": "Reminder" })

// At specific time (nanosecond timestamp)
enqueue_at("SendEmail", future_nanos, map { "to": "eve@example.com", "subject": "Scheduled" })
```

For a persistent queue, `enqueue`, `enqueue_in` and `enqueue_at` commit the
job, its ready entry and any `unique` reservation together. A duplicate returns
the original ID without resetting the window or rescheduling the job. That ID
can outlive the job's completed history. A new ID is not proof of execution.

If the store loses the acknowledgement, NTNT checks the original job or receipt
without submitting it again. On `admission unconfirmed`, inspect the candidate
and downstream effects before deciding whether to retry. See [child admission](#child-admission-in-a-persistent-job)
when the producer is itself a job. Use stable application keys for non-repeatable effects.

The `v1:` prefix in stored uniqueness receipts is not part of a public job ID.
A bare reservation is not proof of admission. Never strip or edit the tag.
Job options cannot shadow queue fields such as `id`, `status`, `payload`,
`pending_key`, `batch_id`, `child_admissions`, or names beginning with `_`. Use positive
integer seconds for `unique` or omit it. For ordinary unique jobs, pass JSON
data (finite numbers, strings, booleans, null, maps and arrays).

In job payloads, `Some(x)` and `Ok(x)` arrive as `x`. Jobs refuse `Err`,
functions, NaN, infinity and opaque values such as TCP sockets. A field error
can name the path, as in `A job can't store "order.total": it is an Err (...)`.
Some checks, such as the one for TCP sockets, run first and omit the path.
Pass an application ID, not a handle. A KV handle is a map: its fields can
reach the queue, including the store URL. Open the store in the worker.

### Running Workers

Unix workers use an owner-locked control socket outside the source tree. Use
`--worker-group NAME` / `NTNT_WORKER_GROUP` for independent groups (several
processes may share a group; `ntnt workers` commands reach each of them), or
`--control-socket PATH` / `NTNT_CONTROL_SOCKET` for an explicit endpoint.
Clients share the same resolver; `ntnt workers status --dir /path/to/project`
selects a project from another directory. See [worker control sockets](worker-control.md)
for discovery, embedded options, permissions, and Windows behavior.

```ntnt
import { work_async, work_jobs } from "std/jobs"

// Background workers (returns Array<TaskHandle>)
let workers = work_async(map { "concurrency": 4, "poll_interval": 500 })

// Blocking worker (for CLI scripts — exits on Ctrl-C)
work_jobs()
```

Cancelling a task during initial worker setup stops that unpublished pool. `work_jobs()` returns Unit unless an initializer failure is already queued, in which case it raises that failure. `work_async()` raises a startup error and returns no handles. A late initializer cannot claim jobs. After `work_async()` succeeds, use the individual handles to stop its workers.

Starting a replacement changes which pool responds to status and scaling commands. It does not stop the previous pool. Cancelling an earlier `work_jobs()` caller signals its own workers, including ones added by scaling, not the replacement. The old caller can return before the replacement finishes setup. `work_async()` handles cover only the initial workers. Workers added by scaling have no returned handles and can keep consuming the old queue after replacement. Use a dedicated worker process or host shutdown if you need to stop them all.

**CLI — Workers:**
```bash
ntnt worker server.tnt                          # Single worker
ntnt worker server.tnt --concurrency 4          # 4 parallel workers
ntnt worker server.tnt --queues emails,payments # Specific queues
```

**CLI — Observability & Management:**
```bash
ntnt jobs status server.tnt                              # Counts, due work, lag, expired claims
ntnt jobs status queue.tnt --json                        # Shared queue report, schema version 1
ntnt jobs list server.tnt                                # List all jobs (newest first)
ntnt jobs list server.tnt --status=dead --limit=20       # Filter by status
ntnt jobs list server.tnt --queue=emails --format=json   # Filter by queue, JSON output
ntnt jobs inspect server.tnt <JOB_ID>                    # Full job details
ntnt jobs reconciliation queue.tnt                      # Unresolved attempts, JSON
ntnt jobs reconciliation queue.tnt --job-id <JOB_ID>    # One unresolved job
ntnt jobs retry server.tnt <JOB_ID>                      # Re-queue a dead/retrying job
ntnt jobs cancel server.tnt <JOB_ID>                     # Cancel pending/scheduled job
ntnt jobs cancel server.tnt <JOB_ID> --force             # Fence active work as outcome_unknown
ntnt jobs clear server.tnt --status=completed            # Bulk delete by status
ntnt jobs clear server.tnt --status=dead --older-than=7d --yes  # Age filter, skip prompt
```

### Shared queue status

Use `jobs_status()` or `ntnt jobs status queue.tnt --json` to check a shared
store **once**, not once per worker. `workers status --json` measures a running
process. `queue_status("mail")` checks a named queue's pause state. Neither
is a substitute for the shared counts.

```ntnt
import { configure_queue, jobs_status } from "std/jobs"
import { stringify } from "std/json"
unwrap(configure_queue(map { "store": "sqlite:./jobs.db" }))
let report = unwrap(jobs_status())
let due = report["due"]["now"]
if due["quality"] == "exact" {
    print(due["value"])
} else {
    print(stringify(due))
}
```

The CLI returns one JSON object. A native call returns `Result<Map, String>`.
Version 1 has `schema_version: 1`, `scope: "shared_queue"`, `sampled_at_ms`
(Unix milliseconds from the store clock), `complete` and three sections:

- `counts.total` includes the observed job records, including `counts.unreadable`.
  The remaining fields are metrics named for each job state. `failed` covers
  legacy runnable failures. `outcome_unknown` includes missing leases and legacy
  forced cancellations with evidence of possible execution. A resolved non-success
  counts as `resolved_non_success`, not `dead` or `cancelled`.
- `due.now` and `due.oldest_wait_ms` measure scheduling eligibility and the
  longest wait since eligibility, rounded down to milliseconds. They do not
  promise a ready entry, free worker, unpaused queue or successful execution.
  `due.unclassified` includes unreadable jobs and unknown eligibility times.
- `recovery.expired` counts expired claims awaiting recovery, divided into
  `unstarted` and `executing`. These are not additional jobs. An expired
  execution awaiting recovery is not yet a recorded unknown outcome.
  `recovery.unreadable` counts bad lease entries. `recovery.truncated` means
  more than 256 entries were due. Both are null if the index read failed.

Each metric pairs `value` with `quality`. `exact` means no gaps in that
measurement. `lower_bound` means at least the stated value. `unknown` means
there are gaps and no known value. `unavailable` means the recovery read
failed. The last two have null values. An **exact** null `oldest_wait_ms`
means nothing is due. In NTNT, test null with `is_none`. `complete: false`
means at least one measurement is incomplete; do not turn missing values into
zeros. A failure to sample the clock or walk the store returns `Err` (CLI:
nonzero exit, no report). Testing mode does not substitute a persistent store.

This walks all retained job records, including internal jobs. Each job and
lease is read together; the bounded lease-index read is separate. Even a
complete report is **not** an atomic snapshot across jobs. Fetch it on demand,
not in a hot request path. Reports exclude payloads, IDs, raw errors and
receipts. Authorize access to aggregate counts before exposing them remotely.

Use a trusted configuration-only CLI file with no stdout. Both text and JSON
status open an existing SQLite queue read-only. Neither initializes a store.
Native calls take no arguments and use the application's configured store,
including ordinary expiry maintenance. A cold read needs an existing default
store. An options expression can read the current queue while computing a new
selection. After a failed `configure_queue` call during CLI or worker setup,
select a store explicitly before reading or operating the queue. Catching the
error does not accept a store selected inside the failed call’s arguments.
Redis/Valkey need `TIME`, `SCAN`, script support, job and lease
reads with type hints and due-index reads. Allow the no-writes script on job
and lease keys with `EVAL` or `EVAL_RO`, plus the recovery-index reads.
CLI readers do not need the writer’s setup probe. Status does not read audit receipts.

**Before upgrading a restricted Redis/Valkey reader**, use its actual role on
an isolated queue containing a known job. Check the job's count with both
`ntnt jobs status queue.tnt` and `ntnt jobs status queue.tnt --json` and verify
recovery quality. An empty queue never exercises the pair script. Grant `GET`
and `PTTL` on `jobs:format`. A reader with only direct `GET` on job and lease
keys can lose **text status too**. Allow
key-scoped `EVAL_RO` for those keys and their type hints rather than granting
broader write access. Retest before switching monitoring to the new binary.
No recovery, retry, resolution or repair runs during inspection.

### Read-only reconciliation

Use `job_reconciliation` when an operator or agent needs to investigate an
interrupted execution without receiving its payload. Both interfaces return
schema version 1. Use a trusted `queue.tnt` that **only** configures the queue
and writes nothing to stdout: loading it still evaluates top-level code.
The CLI opens an **existing** SQLite queue read-only, without schema setup or
expiry maintenance. An unconfigured native call also needs an existing default
store. Within a running application the function reads the configured handle;
normal `configure_queue` initialization and background cleanup of already
expired records still apply. Testing mode has no durable attempts and returns
an error rather than inspecting a different queue.

```ntnt
import { configure_queue, job_reconciliation } from "std/jobs"
import { stringify } from "std/json"
unwrap(configure_queue(map { "store": "sqlite:./jobs.db" }))
let page = unwrap(job_reconciliation(map { "queue": "mail" }))
print(stringify(page))
```

- Omit options to start a scan. `queue` is an exact filter. Pass the returned
  `next_cursor` as `cursor` with the same store and filter until it is null,
  **even when `items` is empty**. In NTNT use `is_none(page["next_cursor"])`
  to detect the end. The CLI uses `--queue` and `--cursor`.
  SQLite walks up to 64 KV rows per page; Redis/Valkey use one `SCAN` with a
  count hint of 64. Keys can repeat across pages. Deduplicate observations by
  job and attempt, not by page. Never use a cursor as an authorization check.
- For a known job, use `job_id` (`--job-id`) instead of a cursor. An absent,
  unreadable or nonmatching job returns `Err` (CLI: nonzero exit). A storage
  failure is an error, not an empty result. A page with `unreadable` above zero
  has records that could not be classified. Do not infer a clean queue.
- `sampled_at_ms` is the page's initial store clock sample. Each job and lease
  are read together, not the entire page. `source: stored` means NTNT recorded
  `outcome_unknown` after lease loss, force-stop, a job timeout, a
  [worker interruption](#public-kv-interruptions) or an [admission problem](#child-admission-in-a-persistent-job).
  `source: projected` means
  a claimed or active record has no lease, or a legacy force-cancellation
  retained an executing or unknown phase (`legacy_force_cancel`).
  `stored_status` preserves the original state, including `cancelled`.
  An expired lease still present awaits worker recovery.
- Items identify the job, type, queue, batch, worker and reason. `attempt_id`
  is a correlation fingerprint, not the raw claim token or permission to act.
  `recorded_failures` counts saved failures since the last manual retry, not
  all executions. `manual_retries`, `created_at_ms` and `last_failed_at_ms`
  report retained facts, not a reconstructed history. Missing fields are null.
  `unknown_since_ms` records when uncertainty was observed, not when the
  external effect occurred. Worker decisions use the worker's clock and force-stop
  uses the operator's clock. `age_ms` is null when that time is absent or ahead
  of the sample. Timestamps are Unix milliseconds.
- `next_action: verify_external_effects` means check the downstream system.
  `can_replay` is always false. When `can_resolve` is true, `observation_id`
  identifies the exact stored job snapshot, even without an attempt token.
  Inspection withholds that ID and reports `can_resolve: false` for an invalid
  member or a live active, authorization or recorded pending marker.
  A `true` value proves neither the effect nor that a later write will
  succeed. Inspection changes no job, lease, reservation
  or batch. It returns no payload, raw error or ownership token.

No network endpoint is installed. Applications exposing this view must
check caller access to queue metadata separately from any permission to
modify jobs. A filter is not tenant isolation. Redis/Valkey need `TIME`,
`EVAL_RO` and `GET` for job, lease and type-hint keys, `EXISTS` for
`jobs:active:*`, `jobs:lease_auth:*` and `jobs:pending:*`, plus `SCAN` for discovery,
in addition to normal queue setup permissions.

### Resolving an uncertain attempt

First verify that the original operation has stopped and establish its outcome
in the downstream system. A timeout, lease loss or missing reply proves neither
success nor failure. If the result is still uncertain, **leave it unresolved**.
Use the original `observation_id`, not `attempt_id` or an attempt count. Never
apply an old decision to a fresh observation without checking the evidence again.

```sh
ntnt jobs reconciliation queue.tnt --job-id "$id"
# After checking the effect associated with that observation:
ntnt jobs resolve queue.tnt "$id" --observation-id "$observed" \
  --outcome success --actor ops:7 --reason 'Delivery confirmed' --evidence-ref case-8
ntnt jobs resolution queue.tnt "$id"
```

```ntnt
import { resolve_job, job_resolution } from "std/jobs"
// id and observed come from the inspected row, not a new lookup on submit.
let receipt = unwrap(resolve_job(id, map {
    "observation_id": observed, "outcome": "success", "actor": "ops:7",
    "reason": "Delivery confirmed", "evidence_ref": "case-8"
}))
let saved = unwrap(job_resolution(id))
assert(saved["decision_id"] == receipt["decision_id"])
```

- `success` records `completed`, counts one success and preserves the original
  uniqueness deadline. `non_success` records `resolved_non_success`, counts a
  separate terminal outcome and releases only the matching reservation. It is
  not a dead job or a cancellation. Neither outcome enables retry or runs
  the job, its failure handler or an application callback. A returning worker
  needs a fresh ownership check before starting `on_failure`. If it cannot
  confirm ownership, it skips the handler. A stop cannot undo a handler
  already authorized.
- The job, receipt, reservation change, tracked batch counts and any internal
  completion records commit together. A changed job, lease, live authorization,
  legacy active marker or live entry at the recorded pending key blocks the
  decision. Unreferenced old positions cannot authorize execution: workers
  recheck the primary status before claiming.
  Use the original runtime to inspect a pre-cutover queue.
- The caller supplies a nonblank single-line `actor` (up to 128 UTF-8 bytes),
  `reason` (1024) and optional `evidence_ref` (512). Pass a reference, not
  the underlying evidence. Use no secrets: arguments may appear in process
  listings and receipts include these fields. Authorize decision and receipt
  access separately from inspection. An actor label is not authentication.
- Both commands return one JSON receipt on success; native calls return
  `Result<Map, String>`. The version 1 receipt includes the decision fields,
  `job_id`, `decision_id`, `resolved_at_ms`, `prior_status` and nullable
  `attempt_id`. After an uncertain reply, read the receipt or submit the
  **identical** decision. While retained, a repeat returns the same receipt
  without refreshing its expiry. Conflicting decisions fail. A missing receipt
  proves nothing about external effects and never authorizes replay.
- Receipts expire after **90 days** by default. Set `retention.resolution_days`
  independently, even when ordinary history retention is disabled. Clearing or
  expiring job history leaves the receipt alone. Keep longer audit records
  in the application. Redis/Valkey operators need access to `jobs:resolution:*`
  and type hints, the job, lease, authorization, active and pending keys, and
  applicable uniqueness, batch and notification keys using the normal guarded
  write commands. Receipt lookup alone needs read access to the receipt and
  type hint in addition to normal setup permissions.

### Job Status & Control

Use a trusted, configuration-only entry point for `ntnt jobs`. Loading the file
still executes application code. During CLI, worker and hot-reload setup,
`cancel_job`, `retry_job`, `resolve_job`, `delete_jobs`, `pause_queue` and `resume_queue` raise a
bootstrap error, even through an alias. Move these calls into an explicit script,
request handler or job body. This guard does not sandbox other I/O. Normal
`ntnt run` setup still runs once before a worker pool is requested. `ntnt worker`,
`work_async()` and `work_jobs()` wait for every initial worker to load the source
before any can claim a job. `work_async()` returns handles only after setup.
There is no fixed deadline for this wait. If an initializer never returns, the
start can remain pending until cancellation, shutdown or another worker’s failure.
Keep blocking work out of top-level setup.

```ntnt
import { job_status, cancel_job, retry_job, list_jobs, delete_jobs } from "std/jobs"

let status = unwrap(job_status(id))   // Map with status, attempts, timestamps
cancel_job(id)                         // Cancel a pending/scheduled/retrying job
cancel_job(id, map { "force": true })  // Fence active work; its outcome stays unknown
retry_job(id)                          // Re-queue a dead or retrying job
list_jobs()                            // List all jobs (up to 100)
list_jobs(map { "status": "dead", "queue": "emails", "limit": 10 })
delete_jobs(map { "status": "completed" })              // Bulk delete
delete_jobs(map { "status": "dead", "older_than_secs": 604800 })  // 7 days
```

`delete_jobs` and `ntnt jobs clear` remove only **completed, cancelled, dead,
expired or resolved_non_success** history. Legacy `failed` jobs may still run. Old `cancelled` records
with an executing or unknown phase are skipped. The age filter uses creation
time and skips records of unknown age. Each deletion checks the exact record and
absence of a lease; a concurrent retry wins over stale cleanup. Counts include
only actual deletions. An error can leave earlier deletions committed.

### Job History Expiration

Job records already live in KV. Terminal-state writes now include a TTL:
**30 days** for completed/cancelled and **90 days** for dead/failed/expired/resolved_non_success.
Live jobs have no history TTL; retrying a job clears its TTL in the same write
that makes it live again. Expiration removes the history key only, not separate
uniqueness reservations or batch coordination. Existing inspection APIs remain.

```ntnt
configure_queue(map {
    "store": "sqlite:./jobs.db",
    "retention": map { "completed_days": 30, "failed_days": 90, "resolution_days": 90 }
})
// Optional: retention: map { "enabled": false } disables future job-history TTLs only.
```

Settings are process-local; use the same configuration in every writer.
Omitting `retention` uses defaults. Days must be integers from 1 through 365000.
Changing settings does **not** rewrite existing expiry dates, and disabling does
not revoke TTLs already assigned. Legacy job records without TTL remain until
explicitly deleted with the existing management tools; there is no automatic
migration/backfill, count/byte quota, or history-maintenance job.

Redis/Valkey expires keys natively. SQLite uses one generic KV maintenance thread
per process, deleting up to 256 expired rows per registered store each second,
including while callers are idle. Busy stores are skipped until a later tick;
large backlogs take multiple ticks. Deleted SQLite pages are reusable, but the
file need not shrink. SQLite cleanup stops with the process; Redis expiration
continues independently in the Redis server.

Job-state persistence retries retain one prepared mutation; they do not rerun
`perform` or `on_failure`. State, TTL and queue publication commit together
(SQLite transaction / one Redis Lua commit script). Retrying a write after a lost acknowledgement
does not republish claimed work or refresh its TTL. A concurrent state
change wins over a stale writer. The Redis commit script checks every value it
read and the credential's permission for every write before writing anything, so
a conflict or a denied command leaves all keys unchanged. Redis credentials need
EVAL, EVALSHA and SCRIPT in addition to the usual KV commands. Upgrade all writers
together; direct KV mutations bypass these job-state safeguards.

Death/cancellation/expiration retain their existing early-release semantics for
their **own** uniqueness reservation, never a subsequent owner's reservation.
Automatic expiry and explicit history deletion do not shorten uniqueness TTLs.
Redis and Valkey job stores discard the connection on an I/O failure or
malformed protocol reply. Both ordinary and conditional operations on that
handle fail while its single background connector is running. If setup fails,
a later operation starts a fresh attempt and fails without sending its command.
Only subsequent operations can use a successful replacement. A missing reply
does not mean the write failed. Inspect durable state before deciding to retry.

### Durable Claims and Crash Recovery

Workers atomically remove a ready entry and persist a `claimed` record, unique
`claim_token`, worker identity, lease and indexed deadline. Nothing is erased
merely because its lease expires. Redis additionally uses an expiring, watched
**authorization** key, so expiry itself aborts a delayed ownership transaction;
the durable lease/index still preserve recovery evidence. Before acquiring execution resources or
calling `perform`, the worker durably authorizes execution (`active`, phase
`executing`). This means **may have executed**, not proof that the body ran.

Leases default to **300 seconds**, renewed every 30 seconds by one supervisor
per worker (not another job or job-history entry). Advanced `configure_queue`
option `lease_seconds` accepts integers 10–86400; renewal is every one-third of
the lease, capped at 30 seconds. A monotonic child cancellation deadline stops
cooperative execution if renewal cannot be confirmed; it does not stop the
whole worker pool. Before ready/terminal persistence and post-requeue backoff,
the attempt scope detaches; the worker token governs prepared-receipt retries
and backoff. Backend fences still govern the first state commit, while an exact
already-committed receipt remains acknowledgeable after its lease is removed.
Stale attempt tokens cannot overwrite recovered state.
Cancellation cannot retract an external request already in flight.

A Redis or Valkey worker that could not open its private connection shares the
producer connection. If renewal cannot acquire that connection during `perform`
or `on_failure`, the supervisor can try one temporary connection per attempt.
It renews only the same live lease. Setup does not block shared renewal retries,
shorten a producer wait or replay a command. Allow for this temporary connection
when sizing a server. If it is unavailable, the existing expiry rules apply.

On startup and between jobs, workers attempt recovery at most every five seconds,
reading up to 64 due lease-index entries per pass, not scanning job history:
- Expired `claimed` work is restored to its original ready state/key without
  incrementing attempts. It had not been authorized to execute.
- Expired executing work becomes **`outcome_unknown`**, with recovery reason,
  worker/token/phase and lease deadline. It is not automatically retried, counted
  as a batch completion, or given a history TTL. Its uniqueness window remains.
- A lost claim acknowledgement leaves discoverable unstarted work for recovery.
  Ordinary failure retries still apply while a valid worker owns execution.

`job_status`, `list_jobs` and CLI `jobs inspect/list` perform one bounded
refresh if ownership changes; a sustained race returns an explicit retry
error. [Shared status](#shared-queue-status) reads each pair together.
`ntnt jobs status` also shows **due work**: queued jobs due now and the oldest
wait since eligibility (scheduled or retry time, not creation), plus expired
claims awaiting recovery, split into unstarted claims and executions that will
need reconciliation. It reads up to 256 due lease-index entries in one
consistent read at one sample of the store clock, and recovers nothing.
Incomplete reads print `at least N` or `unknown`.
`cancel_job` returns `Ok(true)` for a cancellation before execution or a successful
force-stop of an active attempt. A force-stop revokes the lease and records
`outcome_unknown` with reason `operator_force_stop`. It cannot undo an effect,
release uniqueness early or settle the batch. `claimed` or `active` jobs without
a lease are also treated as unknown. Neither retry nor cancellation (even with
force) can resolve them. Check external effects before considering any replay.
Use [explicit resolution](#resolving-an-uncertain-attempt) only after verification. Recovery does not replay callbacks.

**Concurrency slots** belong to execution leases. An attempt takes a slot of
its job type after it is authorized to execute, and lease renewal keeps the
slot for as long as the job runs. The worker frees it when the job body
returns. If the worker dies or loses its lease, the slot frees when the lease
expires, at most `lease_seconds` after its last renewal; the attempt still
becomes `outcome_unknown` and is never replayed. A refused attempt is requeued
without extending any lease, and an attempt that lost its lease cannot free a
slot another attempt now holds. The limit counts jobs with a live lease: a body
that ignores cancellation and keeps running after its lease is lost no longer
counts, and revoking an execution lease frees its slot at once. If the store
cannot read or update a type's slot record, no job of that type runs; each
requeued attempt emits a `job.concurrency_error` event with the job, type and
error.

**Upgrade:** [start with a fresh job store](#breaking-change-persistent-job-stores-in-0611).
Workers do not import old ready jobs. Within a supported store, `active` or
`claimed` records without a lease are shown as `outcome_unknown` and never
automatically replayed. Inspection does not start workers or perform recovery.

**Durability:** use file-backed SQLite (not `:memory:`) or Redis/Valkey with
persistence and a `noeviction` policy appropriate to the required loss window.
Recovery cannot restore evicted/lost backend data. Redis **7.0+** (or Valkey 7.2+) is
required: job commits use `redis.acl_check_cmd`, and workers refuse to start on an
older server. Redis also needs TIME, TYPE, ZADD, ZREM, ZRANGEBYSCORE and PERSIST,
plus existing KV and scripting permissions.
Ready-key discovery retains the existing Redis SCAN behavior; the new recovery
pass uses its due index. This provides recoverable ownership, **not exactly-once
external effects**.

### Testing Mode

```ntnt
import { configure_queue, enqueue, assert_enqueued, assert_not_enqueued, drain_jobs, clear_jobs } from "std/jobs"

configure_queue(map { "mode": "testing" })  // No KV writes — jobs collected in memory

enqueue("SendEmail", map { "to": "test@example.com" })

// Assertions (partial match — extra keys OK)
assert_enqueued("SendEmail", map { "to": "test@example.com" })
assert_not_enqueued("ProcessPayment")

// Execute all queued jobs synchronously
let count = unwrap(drain_jobs())

// Reset between tests
clear_jobs()
```

### Priority Queues and Worker Bands

Each priority band gets its own independent thread pool. Within a band, workers choose the highest priority (lowest number) among eligible due jobs. A `queues` filter excludes other queues before claim, without rewriting their jobs. Omit the filter to serve all queues; `queues: []` selects none. A scheduled job or a retry in backoff keeps its priority, but does not block other work before its scheduled time. Manually requeuing a retry resets its attempts without shortening that wait. A plain enqueue is immediately eligible even if the producer's clock runs ahead of the worker's. Use `scheduled_at` for the not-before time; `pending_key` is an opaque internal ordering key.

```ntnt
job ResetPassword on auth (priority: "critical") {
    perform(user_id: String) { ... }
}

job WeeklyDigest on notifications (priority: "low") {
    perform(user_id: String) { ... }
}
```

Set a target per band at runtime (no restart needed). Scale-up returns before new workers finish setup. Check worker stderr and the running count after initialization:
```ntnt
import { scale_workers, worker_status } from "std/jobs"

scale_workers("critical", 4)
scale_workers("low", 1)

let status = worker_status()
// { "bands": [...], "pending": 42 }
```

**CLI (via control socket):**
```bash
ntnt workers status --dir /path/to/project
ntnt workers scale critical 4
ntnt workers scale low 1
```

### Batch Enqueue

```ntnt
import { enqueue_batch } from "std/jobs"

// Enqueue up to 10,000 jobs, one commit per item
let ids = unwrap(enqueue_batch("SendEmail", [
    map { "to": "alice@example.com" },
    map { "to": "bob@example.com" },
    map { "to": "charlie@example.com" }
]))
```

`enqueue_batch` checks every argument map before it queues or captures the
first job. Count the outer map as one level, and each nested map or list as
another. SQLite allows 126 levels and Redis/Valkey allows 125. Testing mode
stores just the payload, so it allows 127 levels and captures each item
without deduplication. `Some` and `Ok` don't add a level.

If a map's first key in sorted order is `$serde_json::private::RawValue`,
the JSON reader treats it as a special marker. `enqueue_batch` rejects such
maps, even inside a list, rather than changing their contents.

An invalid payload leaves the batch unqueued. A storage failure during
publication can still leave earlier jobs queued. Check the failing item's
zero-based index before resubmitting.

### Child admission in a persistent job

A parent can fail after a child is already runnable. For example, if item 0 is
published and item 1 fails, retrying the parent could create a second copy of
item 0. The worker records `outcome_unknown` rather than automatically running
`on_failure`, retrying or settling the parent. This includes `retry: 0`.

`jobs reconciliation` and `job_reconciliation()` report a specific `reason`
and, when recorded, a `child_admissions` array. `jobs inspect` and `job_status`
also show the evidence. Verify the IDs in the queue and downstream system:

- `child_admission_unconfirmed`: `kind: unconfirmed` and `candidate_id` identify
  a possibly committed `enqueue`, `enqueue_in`, `enqueue_at`, bulk item or
  `enqueue_into`. Lookup did not prove the original admission.
- `child_seal_unconfirmed`: `kind: seal_unconfirmed` and `batch_id` identify an
  uncertain tracked seal. Check that batch instead of sealing a new buffer.
- `child_admission_partial`: `kind: partial` includes the zero-based `failed_index`
  and `created_ids` of new jobs already published in this `enqueue_batch`, in
  input order. Prior duplicates are not new children. An unconfirmed failing
  item can add its own candidate record alongside the partial result.

A reason prefixed with `on_failure_` identifies the failure handler. An
interrupted handler blocks replay of both blocks even if it catches the error.
A deliberate normal `perform` return remains under application control. A
rethrow or a failing `defer` after the interruption does not erase the evidence.
The job's explicit timeout still takes precedence. Inspect the array even when
`reason` names another interruption. A competing stop or lost lease can prevent
the worker from saving these details. Their absence is not proof of no effects.

Evidence is bounded to 10,000 IDs per invocation, enough for one maximum bulk
call. A final `kind: truncated` means more observations did not fit. Leave the
parent unresolved unless you can establish the outcome independently. Resolving
the parent does not cancel, replay or resolve its children.

A failed prefetch or rejected first insert, a duplicate-only prefix and an
in-memory capture alone do not trigger this protection. Separate successful
submissions followed by an unrelated application failure can still be repeated.
Use application idempotency.

### Job Batches

`batch` buffers up to 256 JSON inputs in memory. `seal` publishes the batch and its distinct members together. Both the buffered JSON and the encoded seal must fit in 1 MiB. Split large imports before buffering. `on_complete`, `on_success` and `on_death` do **not** invoke application code, even when internal callback jobs appear as completed.

```ntnt
import { batch, enqueue, seal, batch_status, batch_id, enqueue_into } from "std/jobs"

let b = batch("import-users")

// Buffer jobs (not written to KV yet)
enqueue(b, "ImportUser", map { "id": 1 })
enqueue(b, "ImportUser", map { "id": 2 })

// Seal flushes jobs to KV and starts processing
seal(b)
```

**Dynamic additions** — add jobs to a sealed batch from within a running job:

```ntnt
job ImportUser on imports {
    perform(id) {
        let children = fetch_children(id)
        let bid = unwrap(batch_id())  // Get current batch ID (panics if not in a batch)
        for child in children {
            enqueue_into(bid, "ImportChild", map { "child_id": child })
        }
    }
}
```

`enqueue_into()` either admits a job with its membership or loses to closure. A live duplicate returns the original ID without changing counts. The member result, batch summary and any internal notification records commit together. If a seal or addition is unconfirmed, inspect the batch, candidate and downstream effects before retrying. The runtime does not reconstruct old split counters.

Testing mode captures each buffered call, even for identical unique inputs. Repeating `seal` in the same capture session does not capture more jobs. On Redis/Valkey, workers and cancelling operators need summary and notification publication permissions across all ready-key timestamps. Activation preflights publication with a sample timestamp; settlement checks the actual keys. Processing notification jobs separately requires ordinary claim and lease permissions. A rejected cancellation does not stop execution.

**Batch status:**

```ntnt
let s = unwrap(batch_status(b))  // Includes status, pending, succeeded, dead, cancelled, expired, resolved_non_success, total
```

**Batch retention:** New summaries stay until every admitted member settles, including any unknown outcome that needs reconciliation. Completed summaries expire after 24 hours. An expired job counts toward completion, not success. A manual retry of a dead member runs outside its old batch.

### Queue Pause and Resume

```ntnt
import { pause_queue, resume_queue } from "std/jobs"

unwrap(pause_queue("webhooks"))   // Block new execution authorizations
unwrap(resume_queue("webhooks"))  // Eligible at the next matching poll
```

Pauses survive restarts. A pause that wins between claim and authorization returns the unstarted attempt to the queue. Already authorized jobs can finish. Matching due work can still expire without running. A paused queue does not block other eligible queues. The CLI also supports pause and resume:
```bash
ntnt workers pause webhooks
ntnt workers resume webhooks
```

### Scaling: Separate Web and Worker Processes

For production, run web servers and workers as separate processes:

```bash
# Web server — handles HTTP, enqueues jobs
ntnt run server.tnt

# Workers — process jobs, no HTTP (same file, different entry point)
ntnt worker server.tnt --concurrency 10
ntnt worker server.tnt --concurrency 5 --queues emails
```

Or use a dedicated worker file:
```ntnt
// worker.tnt — jobs only, no HTTP
import "./lib/helpers.tnt"
jobs("jobs/")
configure_queue(map { "store": "redis://redis:6379" })
work_jobs(map { "concurrency": 10 })  // blocks until Ctrl-C
```

`ntnt worker` evaluates the source in Worker mode — `listen()`, `work_async()`, and `serve_static()` are automatically suppressed. See the [Deployment Guide](DEPLOYMENT_GUIDE.md) for full Docker Compose examples with web + worker + Redis + PostgreSQL.

### Queue Configuration

Configure the queue before starting workers. Each job worker, including one added by `scale_workers`, runs setup again to load the application's helpers. Its final store string, connection limit, lease, retention and testing mode must agree with the configuration selected at startup or scale-up. A mismatch fails that worker's initialization. This pass does not reconfigure the host or clear test captures. Keep other top-level code safe to run more than once.

```ntnt
import { configure_queue } from "std/jobs"

// SQLite (default, zero-config)
configure_queue(map { "store": "sqlite:./jobs.db" })

// Redis (optional, independent limits)
configure_queue(map {
    "store": "redis://localhost:6379",
    "connect_timeout_ms": 5000,
    "operation_timeout_ms": 3000,
    "idle_timeout_ms": 750
})

// Testing mode for application tests (not ntnt worker or ntnt jobs)
configure_queue(map { "mode": "testing" })
```

Each limit is optional and accepts an integer from **1 to 4294967295 milliseconds**, only for persistent Redis and Valkey queues. Omit all three to keep the existing driver and waits. Upgrade each worker and CLI before relying on the limits: older versions may ignore the new fields.

- `connect_timeout_ms` shares one setup budget across host trust loading, DNS, all addresses, TCP, TLS and protocol setup. A native DNS lookup may finish later. A private worker opening or probing a replacement may give up sooner. Setting only command limits keeps the existing setup waits: ordinary plaintext names resolve before each address gets its own budget, and the time left after connecting bounds individual socket waits, not their sum.
- `operation_timeout_ms` caps one command or pipeline through the last reply, even if data keeps arriving. `idle_timeout_ms` limits silence during that exchange. Only positive Redis protocol reads and writes reset the idle clock. Neither runs between commands.
- The command limits apply to queue checks after connection, producer and inspection calls, controls and rate charges. Guarded operations keep their existing inactivity ceiling if it is shorter. Worker claims, execution authorization, renewal, recovery and lease-protected result writes keep their own policies, even on a shared connection.

These are not deadlines for a lock, a multi-command workflow, a whole `configure_queue` call or job execution. The store retains the settings on reconnect. Repeat the same settings (including omission) when selecting the current URL again or replaying worker setup. A conflict fails rather than silently changing another caller's policy.

A timeout retires the connection. It does not undo a committed write, and reconnecting does not replay the command. Check the [recorded outcome](#public-kv-interruptions) and any child admission evidence before deciding what to do. `worker_status()` remains a best-effort process snapshot; use `jobs_status()` for shared queue counts.

### Lifecycle & Retry

Jobs follow this state machine:
```
Pending   → Active → Completed
Scheduled → Active → Completed
                 ├→ Retrying (retries left, waiting for backoff) → Active (retry)
                 ├→ Dead (retries exhausted)
                 └→ Outcome unknown (timeout, worker interruption, lease loss or force-stop)
```
- `pending` — ready to run immediately
- `scheduled` — enqueued for the future (`enqueue_at`/`enqueue_in`)
- `active` — currently being processed by a worker
- `completed` — finished successfully
- `retrying` — execution failed, waiting for retry backoff (will auto-retry)
- `dead` — all retries exhausted (final failure state)
- `cancelled` — cancelled before authorization; older runtimes also used this for forced stops
- `outcome_unknown` — execution may have had effects; no automatic retry or history expiry
- `resolved_non_success` — confirmed non-success; settled, not retryable

Backoff strategies:
- `"exponential"` (default): 5s base, doubles each retry, capped at 1 hour
- `"linear"`: 5s × attempt
- `"constant"`: 5s fixed

### Streaming Logs

Workers emit structured JSON events to stderr:
```json
{"event":"job.started","job_id":"abc","type":"SendEmail","queue":"emails","attempt":1,"timestamp":"..."}
{"event":"job.completed","job_id":"abc","type":"SendEmail","timestamp":"..."}
{"event":"job.failed","job_id":"abc","type":"SendEmail","error":"...","attempt":1,"will_retry":true,"timestamp":"..."}
{"event":"job.outcome_unknown","job_id":"xyz","type":"SendEmail","attempt":1,"reason":"job_timeout","will_retry":false,"timestamp":"..."}
```

`job.started` records an active attempt, not proof that `perform` ran.
After writing the event, the worker checks the live execution lease again.
It checks separately before `on_failure`. A stop that wins either check
prevents that invocation. A later stop cannot retract an authorized effect.

Custom event handling via `on_job_event(handler)` is planned for a future release.

---

## CSV (`std/csv`)

```ntnt
import { parse_csv, parse_with_headers, stringify, stringify_with_headers } from "std/csv"

let rows = parse_csv("a,b\n1,2\n3,4")
// [["a", "b"], ["1", "2"], ["3", "4"]]

let maps = parse_with_headers("name,age\nAlice,30\nBob,25")
// [{"name": "Alice", "age": "30"}, {"name": "Bob", "age": "25"}]

let csv_str = stringify([["a", "b"], [1, 2]])
let csv_str = stringify_with_headers(maps, ["name", "age"])
```

`Some(x)` and `Ok(x)` are written as `x`, and `None` leaves the field empty. An
`Err`, a function or a TCP socket is refused with its row and column. Don't
export handles: a map-backed handle can expose its fields as text.
Parsing trims unquoted fields but keeps spaces, tabs and line breaks inside
quotes. The writers quote leading or trailing whitespace, including in headers.
Parsing skips blank lines, so a single empty field or header is written as `""`.

---

## URL Handling (`std/url`)

```ntnt
import { parse_url, encode, encode_component, decode, build_query, parse_query } from "std/url"

let parts = unwrap(parse_url("https://example.com/path?q=hello"))
// { "scheme": "https", "host": "example.com", "path": "/path", "query": "q=hello", ... }

let encoded = encode_component("hello world & more")  // "hello%20world%20%26%20more"
let decoded = unwrap(decode("hello%20world"))          // "hello world"

let qs = build_query(map { "q": "search", "page": "1" })  // "page=1&q=search"
let params = parse_query("q=search&page=1")                // { "q": "search", "page": "1" }
```

---

## Path Manipulation (`std/path`)

```ntnt
import { join_path, dirname, basename, extension, stem, resolve, is_absolute } from "std/path"

join_path(["src", "lib", "utils.tnt"])  // "src/lib/utils.tnt"
dirname("src/lib/utils.tnt")            // Some("src/lib")
basename("src/lib/utils.tnt")           // Some("utils.tnt")
extension("utils.tnt")                  // Some("tnt")
stem("utils.tnt")                       // Some("utils")
is_absolute("/usr/bin")                 // true
```

---

## Markdown (`std/markdown`)

```ntnt
import { to_html, to_html_safe } from "std/markdown"

let html_str = to_html("# Hello\n\nThis is **bold**")
// "<h1>Hello</h1>\n<p>This is <strong>bold</strong></p>\n"

let safe_html = to_html_safe("<script>alert('xss')</script> **bold**")
// Script tags stripped, only safe HTML output
```

---

## Cryptography (`std/crypto`)

```ntnt
import { sha256, uuid, hash_password, verify_password } from "std/crypto"
import { aes_encrypt, aes_decrypt, aes_generate_key } from "std/crypto"
import { base64_encode, base64_decode, hmac_sha256 } from "std/crypto"
import { argon2_hash, argon2_verify } from "std/crypto"

let hash = sha256("data")                          // SHA-256 hex string
let id = uuid()                                     // Random UUID v4
let pw_hash = hash_password("secret", 12)           // bcrypt (cost 12)
let valid = verify_password("secret", pw_hash)      // true

let key = aes_generate_key()                        // 256-bit AES key (hex)
let encrypted = aes_encrypt("plaintext", key)?      // AES-256-GCM
let decrypted = aes_decrypt(encrypted, key)?        // "plaintext"

let encoded = base64_encode("hello")                // "aGVsbG8="
let decoded = base64_decode(encoded)?               // "hello"
let sig = hmac_sha256("message", "secret-key")      // HMAC signature
```

---

## Environment Configuration and Optional Secrets

Existing environment-variable configuration remains the default compatibility path:

```ntnt
import { get_env, load_env } from "std/env"

load_env(".env")?
let database_url = get_env("DATABASE_URL") ?? "sqlite:./app.db"
```

`std/env` is unchanged in v0.5.1. `get_env`, `load_env`, and `.env` files continue to work when `NTNT_ENV=production`. The optional `std/secrets` subsystem does not intercept, migrate, disable, or reinterpret those values.

`load_env` does not change host security policy. It skips `NTNT_PROCESS_ENABLE`, `NTNT_PROCESS_ALLOW`, `NTNT_SSRF_PROTECTION`, `NTNT_ALLOW_LOCALHOST`, `NTNT_ALLOW_PRIVATE_IPS`, `NTNT_BLOCKED_HOSTS`, `NTNT_NET_ALLOW_PRIVATE`, `NTNT_NETMON_ENABLE` and every `NTNT_SECRETS_*` key (one stderr warning per key) and loads the rest of the file. `NTNT_ENV` still loads; selecting production that way can tighten `fetch()` loopback blocking but never relaxes the policy the host started with. When a `.env` file changes `NTNT_ENV` away from the value in the environment that starts `ntnt`, `load_env` warns once per process on stderr and names both values. If the host leaves `NTNT_ENV` unset, or the file sets the same value, it stays quiet across repeated loads.

Use `std/secrets` only when the application deliberately wants opaque values with restricted sinks:

```ntnt
import { require_secret } from "std/secrets"
import { fetch } from "std/http"

let authorization = require_secret("PAYMENTS_AUTHORIZATION")
let response = fetch(map {
    "url": "https://payments.example.com/v1/account",
    "headers": map { "Authorization": authorization }
})?
```

When an `ntnt.toml` exists, declare each logical name without storing its value:

```toml
[secrets.PAYMENTS_AUTHORIZATION]
required = true
description = "Complete payments Authorization header value"
```

`NTNT_SECRETS_PROVIDER` is consulted only by `get_secret(...)` and `require_secret(...)`. Applications that do not call those functions require no provider or deployment changes. The development `env` provider performs exact-name lookup and is intentionally unavailable through `std/secrets` in production; this does **not** affect ordinary `std/env` access. Production Unix deployments can select the generic local-agent protocol:

```text
NTNT_SECRETS_PROVIDER=unix-socket
NTNT_SECRETS_SOCKET_ENDPOINTS=/run/ntnt-secrets/agent.sock
NTNT_SECRETS_AUTHORIZATION_SCOPE=deployment-a
```

A `Secret` can enter approved `fetch()` header, cookie, auth, body, JSON-leaf, or form sinks. Secret-bearing requests require HTTPS and may follow same-origin redirects; cross-origin hops strip credentials and reject body replay. `str(secret)`, logging, diagnostics, display, and error rendering emit `[REDACTED]`. Templates, public responses, JSON/CSV serialization, URL query construction, caches, databases, KV, jobs, and task/channel payloads reject secret-bearing values. There is no general plaintext reveal function.

See [the secrets-agent protocol](secrets-agent-protocol.md) and the [`std/secrets` reference](STDLIB_REFERENCE.md#stdsecrets) for the full provider and sink contracts.

---

## File System (`std/fs`)

```ntnt
import { read_file, write_file, append_file, exists, is_dir, is_file } from "std/fs"
import { list_dir, create_dir, remove, copy, file_size, file_stat } from "std/fs"

let content = read_file("config.json")?
write_file("output.txt", "hello")?
append_file("log.txt", "new entry\n")?

if exists("data/") && is_dir("data/") {
    let files = list_dir("data/")?
    for f in files { print(f) }
}

create_dir("uploads")?
copy("a.txt", "b.txt")?
let size = file_size("data.db")?
```

### File paths in tasks

A task running `remove`, `remove_dir` or `remove_dir_all` uses its script directory for relative paths. If the target is missing, the call returns `Err` even when a file with that name exists in the working directory. Don't use `exists` to predict the target: it still has a compatibility fallback.

`write_bytes`, `write_file_atomic` and `write_file_exclusive` still start in the process working directory. Use the same absolute path for writing, reading, changing permissions, syncing and deleting. For example, in a trusted working directory on Unix, resolve the parent, not the final entry:

```ntnt
import { resolve_missing } from "std/path"
import { write_file_exclusive, read_bytes, remove, sync_dir } from "std/fs"
let dir = unwrap(resolve_missing("."))
let scratch = dir + "/scratch.bin"
unwrap(write_file_exclusive(scratch, [1, 2]))
assert(unwrap(read_bytes(scratch))[0] == 1)
unwrap(remove(scratch))
unwrap(sync_dir(dir))
```

`resolve_missing(".")` returns an error if the directory can't be represented as UTF-8. Use a trusted absolute directory from configuration instead if the launch directory isn't where the file belongs.

### Assemble and upload a large file

Start with a fresh destination. Each append returns the number of bytes added.
The first append publishes a new file only after success. A later append can
leave an existing file partially written; restart the assembly before retrying.

```ntnt
import { copy, read_bytes } from "std/fs"
import { sha256_file } from "std/crypto"
import { fetch } from "std/http"

for part in ["part-1", "part-2"] {
    copy(part, "whole.bin", map { "append": true })?
}
let prefix = read_bytes("whole.bin", map { "offset": 0, "length": 16 })?
let digest = sha256_file("whole.bin")?
let response = fetch("https://example.com/object", map {
    "method": "PUT",
    "body_file": "whole.bin",
    "timeout": 600
})?
```

The range starts at a zero-based byte offset (default 0) and returns up to
`length` bytes. Omitting the options map reads the whole file. The other
operations stream the file. Relative paths in this example start from the script's folder, also in a task.
In a task, whole-file reads and two-argument `copy` still use a file found only in
the working directory, with a warning.
Imports keep their own rules. Keep files unchanged while hashing. Hashing has a
one-hour caller deadline and supports task cancellation. A blocked OS call can
outlive the caller and occupies one of 32 reader slots until it returns.

Keep the file unchanged while `fetch` sends it. NTNT sets `Content-Length`.
Omit `Transfer-Encoding` and the other body options (`body`, `json`, `form`).
Redirects can switch to a bodyless GET, but replaying the file fails even on
the same origin.

---

## Math (`std/math`)

Built-in: `abs`, `min`, `max`, `sqrt`, `pow`, `round`, `floor`, `ceil`, `trunc`, `sign`, `clamp`. These need no import, but you can import them from `std/math` with the rest.

```ntnt
import { sin, cos, tan, asin, acos, atan, atan2, log, log2, log10, exp, cbrt } from "std/math"

let x = sin(3.14159 / 2)   // ~1.0
let y = log(100)            // natural log
let z = atan2(1, 1)         // π/4
```

`round(value, decimals?)` — round to N decimal places: `round(3.14159, 2)` → `3.14`

---

## Time (`std/time`)

```ntnt
import { now, now_millis, format, parse_datetime, diff } from "std/time"
import { add_days, add_hours, add_months, to_timezone } from "std/time"
import { year, month, day, hour, minute, weekday, month_name, day_name } from "std/time"

let ts = now()                                      // Unix timestamp (seconds)
let formatted = format(ts, "%Y-%m-%d %H:%M:%S")    // "2026-04-02 18:30:00"
let parsed = parse_datetime("2026-04-02", "%Y-%m-%d")?  // Unix timestamp

let tomorrow = add_days(ts, 1)
let next_month = add_months(ts, 1)
let hours_diff = diff(start, end, "hours")

let mountain = to_timezone(ts, "America/Denver")
let wd = weekday(ts)                                // 0=Mon ... 6=Sun
let name = day_name(ts)                             // "Wednesday"
```

---

> **Complete function listings:** For every function signature, parameter, and example across all 26 modules, see [STDLIB_REFERENCE.md](STDLIB_REFERENCE.md) or run `ntnt docs <module>` (e.g., `ntnt docs std/time`).

---

## Testing with `ntnt test`

`ntnt test` uses the same Axum server and request handling as `ntnt run`, with one interpreter worker on loopback. Use `--port 0` to let the OS assign a port. The client waits for that actual listener, sends each request once, prints the results and shuts the server down. It does not follow redirects. The built-in limiter applies when `NTNT_RATE_LIMIT=on`.

`ntnt test` and HTTP Intent checks buffer each response (15 seconds per request, `NTNT_MAX_RESPONSE_SIZE` bytes, 50 MiB by default). Incomplete or oversized responses fail the check. Use a streaming client against `ntnt run` for live SSE or WebSocket tests.

```bash
# Simple GET
ntnt test server.tnt --get /api/status

# POST with body
ntnt test server.tnt --post /users --body '{"name":"Alice"}'

# Multiple requests in one run
ntnt test server.tnt --get /health --get /api/users --post /api/users --body '{"name":"Bob"}'

# Verbose (show headers)
ntnt test server.tnt -v --get /api/status

# Custom port
ntnt test server.tnt --port 9090 --get /
```

---

## Common Patterns

Patterns agents will need frequently. Copy these — they work as-is.

### Database: Check if Row Exists

```ntnt
import { connect, query_one } from "std/db/postgres"

let db = unwrap(connect(get_env("DATABASE_URL")))

// query_one returns Result<Map | None, String>
// After `otherwise`, the value is Map (row found) or None (no match)
let user = query_one(db, "SELECT * FROM users WHERE email = $1", [email]) otherwise {
    return status(500, "Database error")
}

// Check for no match — use is_none() or == None
if is_none(user) {
    return status(404, "User not found")
}

// user is now a Map — access fields directly
let name = user["name"]
```

### Sessions: Login with Cookies

```ntnt
import { html, json, redirect, parse_form, set_cookie, get_cookie, with_cookie } from "std/http/server"
import { connect, query_one, execute } from "std/db/postgres"

let db = unwrap(connect(get_env("DATABASE_URL")))

fn login(req) {
    let form = parse_form(req)
    let user = query_one(db, "SELECT * FROM users WHERE username = $1", [form["username"]]) otherwise {
        return status(500, "Database error")
    }
    if is_none(user) {
        return html("<p>Invalid credentials</p>")
    }
    // Set session cookie and redirect
    let resp = redirect("/dashboard")
    return with_cookie(resp, "session", user["id"], map { "httpOnly": true, "path": "/" })
}

fn dashboard(req) {
    let session_id = get_cookie(req, "session") ?? redirect("/login")
    let user = query_one(db, "SELECT * FROM users WHERE id = $1", [session_id]) otherwise {
        return redirect("/login")
    }
    if is_none(user) {
        return redirect("/login")
    }
    return html(template("views/dashboard.html", map { "user": user }))
}

post("/login", login)
get("/dashboard", dashboard)
```

### Parse JSON POST Body

```ntnt
import { json, parse_json } from "std/http/server"

fn create_item(req) {
    let data = parse_json(req) otherwise {
        return status(400, "Invalid JSON: #{err}")
    }
    // data is a Map — access fields
    let name = data["name"]
    let price = data["price"]
    return json(map { "created": true, "name": name }, 201)
}

post("/items", create_item)
```

### Templates + Static Files

```ntnt
import { html } from "std/http/server"

// Serve CSS/JS/images from ./public/ at /assets/, restricted to known content
// types. Anything else under the prefix (.sh, .tnt, .exe, .html, dotfiles,
// extensionless files) answers 404, so a stray or uploaded file can never be
// served or executed by the site. Use ONE mount per prefix; an earlier
// unrestricted serve_static("/assets", "./public") would serve files first.
serve_static("/assets", "./public", map {
    "extensions": ["css", "js", "mjs", "map", "png", "jpg", "jpeg", "gif", "webp", "avif",
                   "svg", "ico", "woff", "woff2", "ttf", "pdf", "txt", "xml", "json", "webmanifest"]
})

fn home(req) {
    // template() loads views/home.html and renders with data
    // Templates use {{var}} for escaped output, {{{var}}} for raw HTML
    return html(template("views/home.html", map {
        "title": "Home",
        "items": query(db, "SELECT * FROM items", [])
    }))
}

get("/", home)
listen(8080)
```

### Built-in rate limiting (off by default)

No code is needed. Enable with environment variables; it is never on implicitly.

```bash
NTNT_RATE_LIMIT=on \
NTNT_TRUSTED_PROXIES=172.18.0.0/16 NTNT_CLIENT_IP_HEADER=CF-Connecting-IP \
NTNT_RATE_LIMIT_WRITE=10/minute ntnt run server.tnt
```

- Budgets are per `req.client_ip`: writes (`NTNT_RATE_LIMIT_WRITE`, default `30/minute`) and dynamic GET/HEAD (`NTNT_RATE_LIMIT_READ`, default `600/minute`). Over limit: `429`, `Retry-After`, `RateLimit-*` headers, before your handler runs.
- Static files, addresses that match nothing, OPTIONS and `/health`, `/ready` (`NTNT_RATE_LIMIT_EXEMPT`) are never limited, with two exceptions: every address in a static folder with `"middleware": true`, and unmatched addresses when the app uses `on_not_found`.
- Set `NTNT_TRUSTED_PROXIES` behind a tunnel or proxy, or every visitor shares one budget.
- Memory only, per process, resets on restart. Not DDoS protection; keep edge rules for volumetric floods.

Per-route budgets replace the global one for that route (counted per route and client), and only apply when `NTNT_RATE_LIMIT=on`:

```ntnt
// routes/contact/index.tnt
export let rate = "5/minute"        // every method in this file
export let rate_post = "3/minute"   // or one method; "off" exempts the route
export fn post(req) { ... }
```

```ntnt
// server.tnt: explicit routes take an options map
post("/subscribe", subscribe_handler, map { "rate": "2/minute" })
```

For keys the server cannot see (email, account), call `check_limit`. It always works, whether or not the built-in limiter is on:

```ntnt
import { check_limit, too_many_requests } from "std/http/server"

let r = check_limit("contact-email:" + email, "3/day")
if !r["allowed"] { return too_many_requests(r) }   // 429 + Retry-After
```

`check_limit` returns `map { allowed, limit, remaining, retry_after, reset }`, is shared by all HTTP workers in the process, and hashes keys. Each rate remembers up to `NTNT_RATE_LIMIT_MAX_KEYS` keys. Past 32 different rates, the rest share that room, but still count separately. When a visitor chooses the key, as with an email address, they can fill that with made-up ones, and new visitors are then refused. So check a limit on the client first, such as `check_limit("contact:" + req.client_ip, "20/hour")`. An invalid `rate` (route export, option or `check_limit`) is an error.

### Request Object Fields

| Field | Type | Description |
|-------|------|-------------|
| `req.method` | String | HTTP method (GET, POST, etc.) |
| `req.path` | String | Request path (e.g. "/users/42"), with repeated slashes collapsed so it names the route that matched. A trailing slash is kept. `req.url` has the request target as sent |
| `req.params` | Map | Route parameters (e.g. `req.params["id"]` for `/users/{id}`) |
| `req.query_params` | Map | Query string parameters (e.g. `?page=2`) |
| `req.headers` | Map | Request headers (lowercase keys) |
| `req.body` | String | Body as text, empty on file routes |
| `req.body_file` | Map | Only on file routes. Contains `path`, `size` in bytes and lowercase hex `sha256` |
| `req.json` | Map \| None | Parsed JSON body (if Content-Type is JSON) |
| `req.form` | Map \| None | Parsed form body (if Content-Type is form) |
| `req.ip` | String | Legacy client IP: first `X-Forwarded-For` hop, which any client can spoof. Do not use for limits or auth. |
| `req.client_ip` | String | Trusted client IP. Reads `NTNT_CLIENT_IP_HEADER` (default `X-Forwarded-For`, right to left, skipping trusted hops) only when the TCP peer is in `NTNT_TRUSTED_PROXIES`; otherwise the peer address. Use this for rate limits, audit logs and abuse checks. List only proxies you operate in `NTNT_TRUSTED_PROXIES`; a trusted proxy must set or overwrite the single-address header (e.g. Cloudflare's `CF-Connecting-IP`) itself, or append to `X-Forwarded-For`. Repeated `X-Forwarded-For` lines are read as one list; a repeated single-address header falls back to the peer. |
| `req.peer_ip` | String | TCP peer address (the proxy, behind a tunnel) |
| `req.id` | String | Unique request ID |
| `req.context` | Map | Middleware-injected context |

### Request limits and binary uploads

`ntnt run` and `ntnt test` default to 10MB per request. Set `NTNT_MAX_BODY_SIZE` to change the default. A route can raise or lower it with `max_body`, even when reading text. Use a byte count or a size such as `"512KB"`, `"64MB"` or `"2GB"` (multiples of 1024).

A handler can parse up to 500,000 values from one request body, enough for about 8MB of ordinary JSON records. Every JSON value and every form field counts; a long string or an uploaded file is one value. Over the limit, `parse_json` returns `Err`, so an `otherwise` that returns 400 handles it. `parse_form` and `parse_query` raise an error. Set `NTNT_MAX_BODY_VALUES` to allow more. Parsing a file or an API response longer than the request body has no limit.

All request bodies in memory share a quarter of the container's or machine's memory, from 16MB to 512MB. The first 64KB of each body doesn't count, so ordinary forms never wait. When the space is full, new uploads wait for room, and one too slow to finish before the request timeout is dropped with a 408. If no room opens up, or too many uploads are waiting, the client gets a 503 with `Retry-After`. Set `NTNT_MAX_UPLOAD_MEMORY` to change the size. Routes with `body: "file"` write to disk and don't use this space.

```ntnt
import { get_env } from "std/env"
import { rename } from "std/fs"
import { json, status, text } from "std/http/server"

post("/notes", fn(req: Request) { return text(req.body) }, map { "max_body": 4096 })

put("/original", fn(req: Request) {
    let part = req.body_file
    // Choose a trusted destination before keeping the file.
    if is_err(rename(part["path"], "private/" + req.id)) {
        return status(500, "Could not store upload")
    }
    return json(map { "size": part["size"], "sha256": part["sha256"] })
}, map {
    "body": "file",
    "max_body": get_env("UPLOAD_PART_LIMIT") ?? "64MB",
    "before_body": fn(req: Request) {
        if !signed_in(req) { return status(401, "Sign in first") }
    }
})
```

`before_body` runs as soon as the headers arrive, so use it to check sign-in on any route that takes large uploads. Without it, the whole upload arrives before middleware or the handler can refuse it. The function gets the request with its headers, params and query, and an empty body:

- Return a response to refuse. The rest of the upload is not read, and the connection closes.
- Return `false`, `Err` or `None` to refuse with a 403, or anything else that counts as no in a condition, such as an empty string. If the function fails, the client gets a 500.
- Return anything else, or nothing at all, to accept. The upload then arrives, and middleware and the handler run as usual. A changed request map is ignored.

It runs on every request to the route, with or without a body, and before middleware. In a route file, write `export fn before_body(req)`, or `before_body_put` for one method.

Send the original bytes as the request body. The server writes them to a private file (0600 on Unix) and computes SHA-256 as they arrive. A multipart request stores the whole envelope. Both `req.body` and `req.body_bytes` stay empty. Set `NTNT_UPLOAD_DIR` to an existing writable directory on the same filesystem as the destination for `rename()`. It defaults to the system temp directory. Keep both directories outside public static mounts.

The built-in rate limiter runs first, then `before_body`. Middleware and the handler run after the file is complete. Returning without moving it discards the upload. Aborted uploads and storage failures skip middleware and the handler and remove partial files. An oversized body gets 413. With `Content-Length` and `Expect: 100-continue`, the client can get that refusal before sending any data. Allow enough time in `NTNT_TIMEOUT` for the upload.

In a route file, export `body`, `max_body` or `before_body` for every method, or use a suffix like `body_put` and `max_body_put` for one method. Method settings take precedence independently. Only `"file"` enables file storage. Other values of `body` and `body_put` remain application data. Check suffix spelling because unknown methods such as `max_body_pots` are ordinary exports too. A recognized `max_body` setting must be valid. Inline option maps reject invalid `body` and `max_body` values.

In development, worker 0 normally checks for route changes before reading an upload and runs its middleware and handler. While it runs application code, other workers can serve concurrent requests using the published policy, including a POST back to the same listener. A stale worker refuses the upload with 503. If the route or its body policy changes during the upload, you may get a 503 and need to retry. Restart production listeners after changes.

```ntnt
// routes/check.tnt
import { json } from "std/http/server"
export let max_body = "4KB"
export let body_put = "file"
export let max_body_put = "64MB"
export fn put(req: Request) {
    return json(map { "sha256": req.body_file["sha256"] })
}
```

### Response Helpers

```ntnt
import { html, json, redirect, status, text, with_cookie, with_header } from "std/http/server"

html("<h1>Hello</h1>")             // 200 HTML
html("<h1>Hello</h1>", 201)        // Custom status code
json(map { "ok": true })           // 200 JSON
json(map { "ok": true }, 201)      // Custom status code
text("plain text")                 // 200 text/plain
redirect("/login")                 // 302 redirect
status(404, "Not found")           // Custom status + body
with_cookie(resp, "k", "v", map { "httpOnly": true })  // Add cookie
with_header(resp, "X-Custom", "value")                  // Add header
```

A status is a whole number from 100 to 999, and a body and header values are text. `Some` and `Ok` send the value inside, numbers and Booleans become text, and `None` leaves out the header or body. Anything else, such as an `Err` or a map, is a logged 500. If `on_not_found` returns a response like that, the visitor gets the built-in 404 page instead. A header with a line break in it is left out, with a warning in the log. Return data with `json(...)`, not as a plain map.

---

## Quick Reference Tables

### Global Builtins (No Import)

**Conversion & Output:**

| Function | Description |
|----------|-------------|
| `print(x)` | Output to stdout |
| `str(x)` | Convert to string |
| `int(x)` | Convert to integer → `Result<Int, String>` |
| `float(x)` | Convert to float → `Result<Float, String>` |
| `type(x)` | Get type name as string |
| `typeof(x)` | Get type name (alias for `type`) |

**Collections:**

| Function | Description |
|----------|-------------|
| `len(x)` | Length of string, array, or map |
| `push(arr, item)` | Add to array |
| `filter(arr, fn)` | Filter array with predicate |
| `transform(arr, fn)` | Transform (map) array elements |
| `find(arr, fn)` | First element matching predicate → `Option` |
| `sort(arr)`, `sort(arr, key)` | Sort array (key: string field name or function) |
| `sort_by(arr, fn)` | Sort with custom comparator: `sort_by(arr, fn(a, b) { a - b })` |
| `sort_desc(arr)`, `sort_desc(arr, key)` | Sort descending |
| `any(arr, fn)` | True if any element matches |
| `all(arr, fn)` | True if all elements match |
| `reduce(arr, init, fn)` | Reduce array to single value |
| `flat_map(arr, fn)` | Map + flatten results |

**Math:**

| Function | Description |
|----------|-------------|
| `abs(n)`, `min(a,b)`, `max(a,b)` | Basic math |
| `round(n)`, `round(n, decimals)` | Round to integer or decimal places |
| `floor(n)`, `ceil(n)`, `trunc(n)` | Floor, ceiling, truncate |
| `clamp(n, min, max)` | Clamp value to range |
| `pow(base, exp)`, `sqrt(n)`, `sign(n)` | Power, square root, sign |

**Error Handling:**

| Function | Description |
|----------|-------------|
| `Ok(value)`, `Err(value)` | Construct Result values |
| `Some(value)` | Construct Option value |
| `unwrap(result)` | Extract value or panic on error |
| `unwrap_or(result, default)` | Extract value or use default |
| `assert(cond)` | Assert condition (panics on false) |

**Type Checks:**

| Function | Description |
|----------|-------------|
| `is_string(x)`, `is_int(x)`, `is_float(x)`, `is_bool(x)` | Type checks |
| `is_array(x)`, `is_map(x)` | Collection type checks |
| `is_some(x)`, `is_none(x)` | Option checks |
| `is_ok(x)`, `is_err(x)` | Result checks |

**HTTP Server:**

| Function | Description |
|----------|-------------|
| `get/post/put/patch/delete(pattern, handler)` | HTTP routes |
| `listen(port)` | Start server |
| `serve_static(prefix, dir, options?)` | Static files; `map { "extensions": [...] }` serves only listed types, `"middleware": true` runs middleware (sign-in checks) first |
| `routes(dir)` | File-based routing |
| `libs(dir)` | Auto-import all exports from directory (flat injection into scope) |
| `jobs(dir)` | Auto-discover and register all jobs from directory |
| `template(path, vars)` | Load template |
| `use_middleware(fn)` | Add middleware |
| `enable_cors(options?)` | Configure CORS |
| `enable_csp(options?)` | Configure Content Security Policy |
| `response_headers(headers)` | Register default response headers before startup |
| `on_shutdown(fn)` | Cleanup handler on server stop |
| `on_error(fn)` | Custom error handler |
| `on_not_found(fn)` | Your own 404 page for addresses no route or file matches; return `response(404, headers, body)` |

### Common Imports

```ntnt
import { split, join, trim, replace, contains, chars, capture_pattern } from "std/string"
import { json, html, text, redirect, status, not_found, error, response, parse_form, parse_json } from "std/http/server"
import { connect, query, query_one, execute, begin, commit, rollback, close } from "std/db/postgres"
import { connect, query, query_one, execute, begin, commit, rollback, close } from "std/db/sqlite"
import { fetch, download } from "std/http"
import { read_file, write_file, exists } from "std/fs"
import { parse_json, stringify } from "std/json"
import { get_env, load_env } from "std/env"
import { get_secret, require_secret } from "std/secrets"
import { now, format } from "std/time"
import { sha256, uuid } from "std/crypto"
import { first, last, keys, values, entries, has_key, get_key, get_index } from "std/collections"
import { oauth, enable_auth, get_user, get_session, validate_csrf } from "std/auth"
import { open, get as kv_get, set, del, list } from "std/kv"
import { log_info, log_warn, log_error, set_log_level, request_logger } from "std/log"
import { parse_url, encode_component, build_query, parse_query } from "std/url"
import { parse_csv, parse_with_headers } from "std/csv"
import { to_html } from "std/markdown"
import { join_path, dirname, basename, extension } from "std/path"
import { channel, send, recv, sleep_ms, spawn, await_task, schedule, cancel_schedule, parallel, race } from "std/concurrent"
import { enqueue, enqueue_in, enqueue_at, enqueue_batch, enqueue_into, batch, seal, batch_id, batch_status, configure_queue, work_async, work_jobs } from "std/jobs"
import { job_status, cancel_job, retry_job, list_jobs, delete_jobs } from "std/jobs"
import { scale_workers, worker_status, pause_queue, resume_queue } from "std/jobs"
import { assert_enqueued, assert_not_enqueued, drain_jobs, clear_jobs } from "std/jobs"
```

### CLI Commands

```bash
ntnt run <file>              # Run a .tnt file (hot-reload in dev mode)
ntnt repl                    # Interactive REPL
ntnt lint <file>             # Check for errors and style issues
ntnt lint --strict <file>    # Strict type warnings
ntnt check <file>            # Quick syntax check
ntnt validate <file>         # Validate with JSON output (for tools)
ntnt inspect <file>          # Project structure as JSON
ntnt test <file> --get /     # Test HTTP server (start, request, shutdown)
ntnt test <file> --post /api --body '{"key":"val"}'  # POST with body
ntnt intent check <file>     # Verify code matches intent
ntnt intent coverage <file>  # Show feature coverage
ntnt intent init <intent>    # Generate scaffolding from intent
ntnt docs [query]            # Search stdlib documentation
ntnt docs --generate         # Regenerate reference docs from source
ntnt docs --validate         # Check documentation coverage
ntnt completions bash|zsh|fish  # Shell completions
```

---

## Troubleshooting

NTNT error messages include error codes (E001-E012), source snippets, line numbers, and "did you mean?" suggestions for typos.

An error raised inside an imported module (a function, a closure it returned,
or its top-level code while it is imported) names that module's file and line
and shows its source. `note:` lines then list the call sites back to the entry
file, outermost last:

```text
error[E005]
  --> lib/checks.tnt:9
  = Runtime error: Called unwrap() on Err(startup refused)
  --> Source context
   |
   8 | fn refuse_startup() {
   9 |     return unwrap(Err("startup refused"))
     | ^ approximate failing statement (expression span unavailable)
  10 | }
   |
  note: called from main.tnt:3
```

### Common Parse Errors

| Error | Cause | Fix |
|-------|-------|-----|
| `unexpected token '{'` | Using `{}` for map literal | Add `map` keyword: `map { "key": "value" }` |
| `unexpected token '$'` | Using `${expr}` interpolation | Use `#{expr}` — hash-brace syntax |
| `expected identifier` | Inline lambda in route | Use named function: `fn handler(req) { ... }` |
| `E007 Undefined function: f` on `m.f(x)` | Dot-calling a closure stored in a map value | Parens make `.f()` a UFCS function lookup. Bind the closure to a local first: `let f = m.f` then `f(x)`. |
| `Required parameter 'x' cannot follow a parameter with a default value` | Non-default param after default | Move all required params before defaulted ones: `fn f(a, b = 1)` not `fn f(a = 1, b)` |

### Common Runtime Errors

| Error | Cause | Fix |
|-------|-------|-----|
| `requires clause failed` | Precondition not met | Check input values meet contract requirements |
| `ensures clause failed` | Postcondition not met | Fix function to return correct values |
| `key not found` | Missing map key | Use `has_key()` to check, or `get_key()` for Option |
| `index out of bounds` | Array index invalid | Check `len()` before accessing |
| `db error` | Type mismatch in query | Convert and handle parse failures: `let age = int(form["age"]) otherwise { return status(400, "invalid age") }` |

### Contract Violations in HTTP Routes

Unhandled `requires` and `ensures` failures return 500 in both `ntnt run` and `ntnt test`. Return 400 explicitly for a client input error, or use an `on_error` handler.

### Intent Check Failures

| Issue | Meaning | Fix |
|-------|---------|-----|
| `unresolved term` | Glossary term not defined | Add term to `## Glossary` section |
| `feature not implemented` | Missing `@implements` | Add `// @implements: feature.id` to function |
| `assertion failed` | Test didn't pass | Fix implementation to match expected behavior |
| `status mismatch` | Wrong HTTP status | Check route returns correct status code |

### Type Check Errors

When using `ntnt lint` or `NTNT_STRICT=1`, you may see type diagnostics:

| Error | Cause | Fix |
|-------|-------|-----|
| `expected String, got Int` | Wrong argument type | Convert with `str(x)` or fix the call |
| `expected 2 args, got 1` | Wrong argument count | Check function signature |
| `returns Int, expected String` | Return type mismatch | Fix return value or annotation |
| `expected Int, got String` | Let binding mismatch | Fix the assigned value or annotation |

### Debugging Tips

1. `ntnt lint file.tnt` — catches 90% of issues
2. `print("Debug: #{variable}")` / `print("Type: #{type(variable)}")`
3. Add type annotations and contracts for precise error locations

## Common Patterns & Gotchas

### Imports Are Per-File

Each `.tnt` file has its own import scope. Importing `std/collections` in `lib/data.tnt` does NOT make `get_or` or `merge` available in `routes/admin/index.tnt`. Every file that uses a stdlib function must import it explicitly.

```ntnt
// routes/admin/index.tnt
import { get_or } from "std/collections"  // Required even if lib/data.tnt also imports it
```

This is intentional — explicit imports make dependencies clear and prevent hidden coupling between files.

**Types:** import structs, enums and type aliases by name, like functions:

```ntnt
import { User, new_user } from "./lib/user.tnt"

fn greet(user: User) -> String {
    return "Hello, " + user.name
}
```

`ntnt lint` then checks the fields of an imported struct. A type can't be renamed with `as`. All files in a program share one set of type names, so don't declare two different types with the same name.

**File paths:** `./` and `../` imports resolve relative to the file containing the import, including imports inside functions, callbacks, jobs, and concurrent tasks. Running from another working directory or invoking a helper from another module does not change that base. Imports remain lazy: an import inside a function or branch runs only when execution reaches it.

Bare imports such as `"lib/helper.tnt"` remain relative to the process working directory; absolute paths and `std/*` imports are unchanged. Filesystem calls have [their own path rules](#file-paths-in-tasks).

**Compatibility (#296):** older runtimes used the caller's file for deferred imports in ordinary functions, and CWD inside concurrent tasks. Code relying on that behavior must use an intentional path before upgrading. A deliberate CWD lookup like `"./lib/helper.tnt"` can use `"lib/helper.tnt"`; caller-relative imports and `../` paths need an explicit migration rather than an automatic rewrite.

### Shared State Across Files (Singleton Pattern)

Module-level variables are not accessible across files. Use the function-wrapper pattern for shared resources like database connections:

```ntnt
// lib/data.tnt — shared database module
import { connect } from "std/db/sqlite"

let db = connect("app.db")

fn get_db() {
    return db
}

fn get_users() {
    return query(get_db(), "SELECT * FROM users", [])
}
```

```ntnt
// routes/api/users.tnt — uses the shared module
import { get_users } from "../lib/data"

fn handle(req) {
    let users = get_users()
    return json(users)
}
```

The `get_db()` function pattern is the idiomatic way to share state. The module's `let db = connect(...)` runs once when first imported, and the function provides access to it from any file.

### Map Access Returns None for Missing Keys

Map bracket and dot access return `None` for missing keys instead of throwing errors:

```ntnt
let m = map { "name": "Alice" }
m["name"]     // "Alice" (raw value, NOT wrapped in Some)
m["missing"]  // None
m.name        // "Alice"
m.missing     // None
```

**Important:** Use `has_key()` to check key existence, NOT `is_some()`:

```ntnt
import { has_key } from "std/collections"

// ✅ Correct — use has_key()
if has_key(m, "name") { ... }

// ❌ Wrong — is_some() won't work because existing keys return raw values, not Some
if is_some(m["name"]) { ... }
```

**Edge case:** If a map contains an explicit `None` value, bracket access returns `None` for both the key-with-None-value and missing keys. Use `has_key()` to distinguish:

```ntnt
let m = map { "a": None }
m["a"]            // None (key exists, value is None)
m["b"]            // None (key doesn't exist)
has_key(m, "a")   // true
has_key(m, "b")   // false
```

### Truthy/Falsy Values

⚠️ **`0` is truthy** — unlike JS/Python. All numbers (including 0) are truthy. Falsy values include `false`, `""`, `None`, `[]`, `map {}`, `Err(...)`, `Ok(false)` and `Some(false)`. Check zero explicitly: `if value == 0 { ... }`.

An optional Boolean can be **present but false**. Use `if (answer ?? false) { ... }` to check for yes, and `if is_some(answer) { ... }` to check whether anyone answered. Both work in strict mode. Keep the parentheses when combining checks: `if (answer ?? false) && allowed { ... }`. A template's `{{#if answer}}` tests the answer, not presence.

Nested `Some` and `Ok` pass through a Boolean or an `Err`: `Ok(Some(false))` and `Some(Err("failed"))` count as no. Other wrapped values, including `Some("")` and `Ok(None)`, still count as yes.

Don't use a `Result` as a condition. An error counts as no and is only logged, and strict mode refuses it. Unwrap it first:

```ntnt
let ok = verify_password(password, user["password_hash"]) otherwise { return None }
if !ok { return None }
```

### Map Iteration

`for k in map` iterates over **keys**, not entries. Use `entries()` for key-value pairs, `values()` for values only:

```ntnt
import { entries, values } from "std/collections"

for name in users { print("#{name}: #{users[name]}") }         // keys
for entry in entries(users) { print("#{entry[\"key\"]}") }    // key-value
for age in values(users) { print(age) }                      // values only
```

## Source-Mapped Markdown

Use `parse_blocks` when an editor must preserve the manuscript exactly while changing one semantic block. Ranges are UTF-8 byte offsets, not character indexes. Keep the original string and replace only `source[start..end]`; bytes between blocks, including blank lines, remain untouched.

```ntnt
import { parse_blocks } from "std/markdown"

let manuscript = "# Chaptér\n\nMara *paused*."
let blocks = parse_blocks(manuscript)
print(blocks[1]["source"])
print(blocks[1]["text"])
```

## HTTP Redirects

`fetch`, cache misses, and both `download` forms follow redirects by default in 0.5.4.
Use `redirect: "manual"` to inspect a 3xx response or `redirect: "error"` to reject a redirect.

```ntnt
import { fetch } from "std/http"

let response = fetch("https://example.com")
let manual = fetch("https://example.com", map { "redirect": "manual" })
let strict = fetch(map { "url": "https://example.com", "redirect": "error" })
```

`follow_redirects: true` aliases follow; false aliases manual. Contradictions fail before contact or cache lookup. `max_redirects` counts followed edges, defaults to 5, accepts 1..10, and does not override the mode. Cache identity includes normalized mode and hop limit; deleting a URL removes every variant. Secret-bearing requests remain forbidden in the cache. Existing method/header cache identity limitations remain.

Every protected hop validates all resolved addresses and connects to that exact set without proxies. Follow/error reject URL userinfo, controls and explicit Host headers. Follow rejects HTTPS downgrades, cycles and malformed/multiple/oversized Location. Only 301/302/303/307/308 are redirect statuses; follow returns a response with missing Location, while error rejects it. Fetch still returns HTTP 4xx/5xx as `Ok(response)` with `ok: false`.

Same-origin credentials, including Secret values, survive. Cross-origin hops permanently strip auth, cookies and caller headers except non-Secret Accept, Accept-Language and User-Agent. Removed credentials never return on A→B→A; response cookies are not forwarded. POST on 301/302 and methods other than GET/HEAD on 303 become bodyless GET. Other replayable bodies may follow only on the same origin. Secret-bearing loopback HTTP may follow on the same origin under the existing `APP_ENV=development` transport exception and independent SSRF grant.

Follow/error use one 30-second default timeout budget and cap both received bytes and decoded UTF-8 at `NTNT_MAX_RESPONSE_SIZE` (50 MiB by default). Text preserves Content-Type charset, BOM and replacement semantics. Downloads cap streamed bytes. Explicit manual retains legacy budgets and cancellation behavior. Synchronous DNS and filesystem calls cannot be interrupted, so the deadline is not a hard wall-clock return guarantee. A denied next request does not undo an earlier POST or imply a safe retry.

Downloads preserve existing file options and atomic promotion. Non-success diagnostics report status without reflecting response bodies. A committed no-overwrite download with failed temporary cleanup returns `Ok` with `cleanup_warning` and `temporary_path`. See [0.5.4 migration notes](migration-v0.5.4-fetch.md).

## Server-Sent Events (live updates)

Push live data to browsers with a broadcast bus and `sse()`. Use `ntnt run` for live streams; the buffered `ntnt test` client returns 501 for `sse()`.

```ntnt
import { json, parse_json, status, sse } from "std/http/server"
import { broadcast, publish } from "std/concurrent"

let metrics = broadcast("metrics")

get("/events", fn(req) {
    // Middleware/auth run first; a denial or redirect opens no stream.
    return sse(metrics)
})

post("/report", fn(req) {
    let data = parse_json(req) otherwise { return status(400, "bad json") }
    let queued = publish(metrics, data, map { "event": "metrics" }) otherwise { return status(503, err) }
    return json(map { "ok": true })
})
```

Browser: `new EventSource("/events").addEventListener("metrics", e => render(JSON.parse(e.data)))`.

- `broadcast(name, options?)` returns the shared bus for `name` across all HTTP workers and in-process tasks (not across OS processes). The handle is the authority; never build a bus name from client input to grant access. Option `capacity` (default 64): how far a slow client may fall behind before it is disconnected.
- `publish(bus, value, options?)` returns `Result<Unit, String>`. The value is JSON-encoded once and shared by all subscribers. `Ok` means queued for current subscribers, not delivered; zero subscribers is `Ok`. `Err` for Secret values, functions/handles, NaN, an oversized frame (64 KiB default), or an exhausted process budget. Options: `event`, `id`.
- `sse(bus, options?)` returns a normal response map; add headers/cookies before returning. `content-type`, `cache-control`, `content-length` and `x-accel-buffering` are fixed by the runtime. Options: `heartbeat_ms` (default 15000), `retry_ms`, `max_lifetime_ms` (1000-86400000, no limit by default).
- **Access is checked once, when the stream opens.** Signing out or losing access doesn't end it. For private events set `max_lifetime_ms`, for example 300000: the stream ends, EventSource reconnects by itself, and middleware and sign-in run again. Events published while it reconnects are missed, so refetch state.
- An open stream holds no worker or thread. Only events published after it opens are delivered: there is no replay, and `id`/`Last-Event-ID` are plain wire fields. Treat events as invalidations or deltas and refetch authoritative state on connect and reconnect.
- A client that falls behind is disconnected, with a best-effort `event: ntnt.overflow`; EventSource reconnects automatically. If clients that stopped reading fill the payload budget, their connections are closed to make room. Streams end on shutdown. Default: 1024 open streams per process (503 beyond).
- `Broadcast` can be captured by `spawn`/`schedule` tasks. It cannot be sent through channels, stored in KV/DB/jobs, or returned as JSON.

Configure resource caps once at startup, retaining existing defaults for omitted keys:

```ntnt
listen(8080, map { "realtime": map {
    "max_connections": 1024,
    "max_topics": 256,
    "max_event_bytes": 65536,
    "max_payload_bytes": 33554432
} })
```

All values must be positive `Int`s that fit the platform; unknown keys fail startup.
`max_event_bytes` covers the complete encoded SSE frame, including metadata, JSON
escaping and framing, and must not exceed `max_payload_bytes`. The payload budget
covers retained/in-flight shared event bytes until their final reference drops,
not total RSS, transient encoding allocations or downstream HTTP/kernel buffers.
Exhaustion returns `Err` from `publish` after trying to evict stalled receivers.

Limits are **process-wide**, shared across workers, tasks and buses, not per route
or per user. Primary setup before the first `listen` uses the defaults; startup rejects
a topic cap below the number of live setup buses rather than discarding their handles.
Secondary workers initialize afterward under the configured caps. Size `max_topics`
for their transient setup buses **alongside already-live process buses**, not just
the final retained names. With a live setup bus or an explicit `realtime` map,
all configured workers must finish initial setup **before the async listener binds
or reports readiness**. An undersized cap now fails startup rather than silently
serving with missing workers. Read/parse/evaluation errors and initialization panics
are fatal on this initial path; a shared 10-second deadline bounds the startup
decision. If buses are created only inside request handlers, use `"realtime": map {}`
to opt into this barrier. Buffered-only apps without an explicit realtime map keep
their existing listener-first startup behavior.

On this realtime path every worker must also have loaded **the same source** as the
primary, compared where setup first reaches `listen` (imports, routes, libs and
middleware included). A mismatch, for example files edited while workers start,
fails startup with `realtime worker N loaded different source`; restart once the
files stop changing. A worker that crashes and restarts after files changed on disk
stays out of service until its source matches the running generation again (or the
process restarts), instead of serving new code next to old.

## WebSockets

A complete runnable app is in [`examples/websocket_demo/`](../examples/websocket_demo/server.tnt):
a public echo socket with per-connection state, and a signed-in feed that forwards
a broadcast bus, with a CSRF-protected publish form and a browser client that
reconnects after lifetime (1001), reload (1012) and falling behind (1013) closes.

Two-way messages with `ws_endpoint()` and `websocket()`. Use `ntnt run` for upgrades;
the buffered `ntnt test` client returns 501 for `websocket()`. Prefer SSE plus ordinary
POST requests unless clients really send frequent messages.

```ntnt
import { redirect, ws_endpoint, websocket, ws_send, ws_close } from "std/http/server"
import { get_user } from "std/auth"

fn on_message(conn, message, state) {
    if message["kind"] != "text" {
        ws_close(conn, 4000, "text only")
        return state
    }
    let next = map { "user": state["user"], "count": state["count"] + 1 }
    ws_send(conn, "#" + str(next["count"]) + ": " + message["data"])
    return next
}

// Setup only, like a route. Calling it from a handler is an error.
let chat = ws_endpoint("chat", on_message)

get("/ws", fn(req) {
    // Middleware/auth run first; a denial or redirect opens nothing.
    // Take identity from the authenticated session, never a client header.
    let user = get_user(req) otherwise { return redirect("/login") }
    return websocket(chat, map { "state": map { "user": user["id"], "count": 0 } })
})
```

- `on_message(conn, message, state)` runs on an HTTP worker, **one message at a time
  per connection, in order**. `message` is `map { "kind": "text"|"binary", "data": ... }`
  (binary data is an Array of 0-255 Ints). Return the next state, or `Ok(state)`.
  Returning `Err(..)` or a runtime error closes the connection with 1011; state is
  not updated. Side effects already done (sends, DB writes) are not undone.
- **State is explicit**: JSON data only (no functions, handles or secrets), at most
  16 KiB, passed in and returned by each callback. Module globals are per worker and
  are not shared between connections or workers.
- `ws_send(conn, data)` returns `Result<Unit, String>`. `Ok` means queued, not
  delivered. Each connection queues at most 16 messages / 256 KiB; it never waits.
- `ws_close(conn, code?, reason?)` closes after queued messages are written. Codes:
  1000 or 3000-4999.
- Options: `on_open(conn, state) -> state`, `on_close(state, info)` (best effort,
  after the socket is gone), `origins`, `allow_missing_origin`,
  `callback_timeout_ms` (default 30000).
- `callback_timeout_ms` counts from when a callback is next on its connection,
  including any wait for a free worker, so under load it can time out before it
  starts (it is then skipped). Past the limit the
  connection closes with 1011; a callback already running is not interrupted and
  runs to completion. `on_close` never runs at the same time as another callback
  for that connection: it is skipped if an earlier callback is still running when
  the connection has finished closing.
- **Origins** are matched exactly; CORS does not apply. Default: the origin of
  `SITE_URL`. In development without `SITE_URL`, localhost origins are allowed. In
  production with neither `SITE_URL` nor `origins`, startup fails. `null` origins
  are always refused; requests without an Origin need `allow_missing_origin: true`.
- Limits: messages up to `max_event_bytes` (64 KiB default, at most 256 KiB); at most
  4 unprocessed messages / 256 KiB per connection (more closes with 1008); 64 queued
  callbacks per process. When those places are taken, a message waits its turn, first
  come, first served. With several workers serving, at
  most all but one start callbacks at once, so one is normally free for HTTP. The
  limit follows the workers actually running: once a worker stops, no new callback
  starts until fewer run than the remaining workers allow. Callbacks already
  running are not interrupted, so if they occupy every surviving worker when one
  crashes, HTTP waits until one finishes or the worker restarts (about a second).
  With one worker (the development default), a long callback delays HTTP requests. The receive backlog is a per-connection limit, not part of the
  realtime payload budget. Server pings
  every 30 s; WebSocket connections count against `max_connections`.
- **Broadcasts:** `websocket(endpoint, map { "source": bus })` forwards every
  `publish(bus, value)` made after the upgrade as one text message containing the
  JSON value (no SSE `event`/`id`; put a type field in the value if you need one).
  The value is encoded once for all sockets and SSE streams. If its JSON exceeds
  the connection's message limit (`max_event_bytes`, capped at 256 KiB), that
  socket closes with 1009; the publish and other subscribers are unaffected.
  A socket that falls more than the bus `capacity` behind is closed with 1013:
  reconnect and refetch state. There is no replay. The broadcast subscription is
  released before the close handshake and `on_close`, so neither can retain unread
  events. The handle is the authority; never build bus names from client input.
- **Lifetime:** every connection closes after `max_lifetime_ms` (default 300000,
  i.e. 5 minutes; 1000-86400000, never unlimited) with 1001 "connection lifetime
  reached". Reconnect in the client; the new handshake runs middleware and auth
  again, so an expired session stops getting a socket.
- **Development reload** (main file, route file, middleware or lib) closes open
  sockets with 1012 "server code reloaded" so old state never runs against new
  callbacks: their queued messages and `on_close` are not run on the reloaded
  code. Reconnect to get the new code. With `NTNT_WORKERS>1` only worker 0
  reloads: until the server restarts, the other workers (even one that restarts
  after a crash) run no WebSocket callbacks, and a socket they accept closes with
  1012 at once so the client reconnects.
- **Handshake auth is not ongoing authorization.** Recheck permissions inside
  `on_message` for sensitive commands; `state["user"]` is only what you stored.

The 0.6.1 runtime records the exact file inputs parsed by each interpreter,
rather than reconstructing source identity from mtimes or rereading files later.
The realtime startup check above consumes that provenance at the corresponding
`listen` boundary and quarantines different-source restarted workers. Endpoint
registration also checks its native configuration, but this is not full
callback/captured-value identity or a frozen snapshot of every later import.
Imports remain lazy; task interpreters do not inherit the source ledger.
See [ARCHITECTURE.md](../ARCHITECTURE.md) for the Rust embedding boundary.

Setup success/source parity does not make arbitrary native setup preemptible or
provide coordinated development reload. Established workers retain the existing
restart/backoff policy, and callback admission separately follows live serving
workers. The CLI exits on startup failure; a Rust embedder must not treat an error
as proof that blocked setup/native work has been forcibly interrupted.
Limits are fixed before binding/readiness and require a process restart to change;
hot reload does not reconfigure them. Standalone scripts retain the default caps.
The buffered test harness validates the configuration but still returns 501 for
SSE; use a real `ntnt run` process to test streaming behavior.

## Streaming HTTP Downloads

`download` accepts the same request map as `fetch` except for `body_file` and writes response bytes to a sibling temporary file before atomic promotion. The success map includes `sha256`, the lowercase hex digest computed as the bytes were written. Request-map downloads do not overwrite or create parents unless explicitly enabled.

```ntnt
import { download } from "std/http"

let result = download(map {
    "url": "http://127.0.0.1:8000/v1/audio/speech",
    "method": "POST",
    "headers": map { "content-type": "application/json" },
    "body": "{\"text\":\"Mara paused.\"}",
    "timeout": 600
}, "./takes/segment-001.wav", map {
    "overwrite": true,
    "create_parent": true
})
```

Failed statuses, cancellation, truncated responses, and write errors preserve an existing destination. The legacy two-string form retains its original overwrite and parent-creation behavior and preserves Unix regular-file permissions when replacing a destination.

## Native Processes

`std/process` invokes an executable directly with a structured argument array. It never interprets shell syntax. Process execution requires `NTNT_PROCESS_ENABLE=1`; when `NTNT_PROCESS_ALLOW` is set, every executable must match one of its canonical paths. Both are read from the environment that starts `ntnt` before application code runs; `load_env` cannot set them. The allowlist uses the platform path delimiter (`:` on Unix and `;` on Windows).

```ntnt
import { run, start, try_wait, wait, terminate, kill } from "std/process"

match run("/usr/bin/ffmpeg", ["-version"]) {
    Ok(result) => print(result["stdout"]),
    Err(error) => print(error)
}

match start("mlx_audio.server", [], map {
    "termination_grace_ms": 5000
}) {
    Ok(process_handle) => {
        match try_wait(process_handle) {
            Ok(None) => print("running"),
            Ok(Some(result)) => print(result["exit_code"]),
            Err(error) => print(error)
        }
        terminate(process_handle)
        wait(process_handle)
    },
    Err(error) => print(error)
}
```

`run` defaults to captured stdout/stderr and enforces an 8 MiB limit per stream. `start` defaults to inherited output to avoid unbounded service logs. A supervisor monitors every started process even when application code never calls `wait` or `try_wait`; deadlines and output limits are therefore enforced autonomously and final results remain available through the handle. The runtime bounds that terminal cache to the newest 64 handles and 64 MiB of captured output; once evicted, an older handle returns the normal invalid-handle error. All active `run` and `start` commands are registered with the process runtime so runtime shutdown and direct CLI exit paths cannot leave an untracked child behind. Captured-stream finalization is bounded: a detached descendant that retains an inherited pipe produces an `Err` instead of blocking handle operations or shutdown indefinitely. Timeouts request graceful termination, wait for `termination_grace_ms`, force-kill survivors, and reap the child. On Unix each launch gets a process group so termination also closes descendants that could otherwise keep captured pipes open. Windows uses the closest supported child termination operation and rejects `.bat`/`.cmd` targets because the OS would invoke `cmd.exe` implicitly.

Process options are a closed top-level map:

- `cwd: String`, `env: Map<String, String | Secret>`, and `clear_env: Bool`
- `stdin: map { "mode": "null" | "inherit" | "file" | "string" | "bytes", ... }`
- `stdout` / `stderr: map { "mode": "capture" | "inherit" | "null" | "file", ... }`
- `timeout_ms: Int`, `termination_grace_ms: Int`, and `max_output_bytes: Int`

File stdio maps use `path`; output files also accept `append`. String/byte input maps use `data`. `run` has no default deadline, so set `timeout_ms` whenever execution must be time-bounded.

Invoking a shell explicitly, such as `run("/bin/sh", ["-c", command])`, grants access to everything that shell can execute under the NTNT process account. Only allowlist a shell when that authority is intentional.

## Native system primitives (v0.5.4)

For SRI over raw assets, import `sha384_bytes` and `base64_encode_bytes` from
`std/crypto`: `"sha384-" + base64_encode_bytes(sha384_bytes(raw_bytes))`.
`sha384` returns lowercase hex. Strings use exact UTF-8; new byte APIs reject
non-integers and values outside 0..255. Valid SHA256 text/byte and legacy string
Base64 results are preserved; SHA256 now rejects out-of-range integers instead of
truncating them. `sha256_bytes`, `sha512`, `sha512_bytes`, `hmac_sha256` and
`hmac_sha256_bytes` accept text or checked bytes. `hmac_sha256_verify(key, data, tag)`
returns `Result<Bool, String>`: exactly 32 raw bytes or 64 hex digits are required;
malformed tags return Err and valid mismatches return Ok(false), using RustCrypto
MAC verification. `base64_decode_bytes`, `base64url_encode_bytes`,
`base64url_decode_bytes`, `utf8_encode` and `utf8_decode` complete binary/text
conversion. Standard Base64 uses padding; URL-safe Base64 omits it. New Base64
decoders cap decoded payload at 16 MiB before allocation; materialized Value arrays
use substantially more heap. UTF-8 decoding rejects invalid sequences without loss.

`std/time.monotonic_now()` returns nondecreasing process-local milliseconds, not
Unix time. `monotonic_elapsed(start)`, `monotonic_deadline(timeout_ms)` and
`monotonic_remaining(deadline)` return `Result<Int, String>`. Negative/malformed
inputs, future starts and overflowing deadlines return Err. Zero timeout is
immediate, remaining time saturates at zero. Do not persist or exchange these
values between processes; wall-clock `now` and `elapsed` are unchanged.

`std/fs.write_file_exclusive(path, content, options?)` accepts UTF-8 or bytes and
only `mode` (0..511, default 384/0600) and `sync` (Bool, default true). It never
replaces an existing entry, including a dangling terminal symlink. The initial mode
is restricted by inherited umask and ACL rules; the runtime never changes umask.
`mkdir_private(path, mode?)` creates one directory (default 448/0700), requires an
existing parent and fails on an existing entry. Both are Unix-only and fail before
mutation on unsupported platforms. `write_bytes` and `write_file_exclusive` cap
content at 16 MiB and validate first.

`write_file_atomic(path, content, options?)` validates text/checked bytes and options
before mutation, stages in the same parent, and uses atomic rename/replace. Unix
mode defaults to 0600 under umask; an explicit broader mode also relaxes staging
confidentiality. Default sync:true syncs both file and parent. Non-Unix supports
atomic visibility with explicit sync:false and no requested POSIX mode, and rejects
unsupported options before mutation. Filesystems must honor the underlying rename
contract. This publishes a new inode, replaces terminal symlinks, and does not
preserve owner/ACL metadata. Errors distinguish unpublished failure (with any
owned-temp cleanup failure) from published-but-durability-uncertain failure; a
published destination is never deleted by error cleanup.

`temp_file(options?)` / `temp_dir(options?)` create opaque `TempFile` / `TempDir`
resources, with optional trusted `parent` and separator/NUL-free `prefix`.
`temp_path(resource)` returns the open UTF-8 path; `temp_close(resource)` invalidates
all aliases. Successful cleanup is idempotent; a failed consuming close preserves
its terminal error and does not promise automatic retry. The live resource limit
is 128, reserved before creation. Unix modes are 0600/0700 at creation under umask;
non-Unix confidentiality follows OS ACL rules. Last-owner Drop is best-effort;
closure cycles require explicit close or runtime shutdown (a weak registry releases
retained resources), and crashes can leave paths behind. Callers must not replace
owned paths or ancestors; TempDir cleanup does not follow interior symlinks. Handles
cannot cross JSON, cache serialization, task snapshots or channels.

`lstat(path)` reports size, is_file, is_dir, is_symlink and modified/created timestamps
without following the terminal link; unavailable times use 0 as in `file_stat`.
`read_link(path)` returns the exact UTF-8 target, without canonicalization.
`symlink(target, path, kind?)` never replaces an entry; kind is file (default) or dir,
with Windows privilege failures returned honestly. Trusted ancestors remain required.

For trusted-parent publication, use absolute paths throughout: exclusive unique temporary file with sync enabled,
then same-filesystem `rename`, then `sync_dir(parent)` (both parents if moving).
After a rename succeeds, a directory-sync failure means publication occurred but
its durability is uncertain. Exclusive write errors report `write_failed:
file_created=true; content_may_be_partial=true` or `durability_uncertain:
file_created=true; write_completed=true`; no pathname cleanup risks deleting a
replacement. `sync_file` opens an existing regular file and syncs that descriptor;
Unix rejects terminal links and special files without blocking on FIFOs. Non-Unix
file sync follows ordinary OS terminal-link semantics. Directory sync is Unix-only.

`file_permissions` uses Unix lstat and reports mode (07777 mask), uid/gid and kind
flags. `chmod` and `chown` follow terminal links; IDs must fit OS types and exclude
the all-ones sentinel. `access(path, "rwx")` uses real UID/GID and supplementary
credentials, accepts nonrepeating r/w/x subsets or empty for existence, and returns
false for missing/denied/read-only paths. It is advisory and TOCTOU-prone, never
safe-open authorization. These POSIX operations are explicitly unsupported elsewhere.
New errors begin `invalid_argument:`, `already_exists:`, `unsupported:` or `io:`.

`std/path.resolve_missing` resolves existing components and symlinks before `..`,
then allows truly missing suffixes. It resumes inspection after missing/.., rejects
loops/non-directory/permission errors and non-UTF-8 output, and caps symlink expansion
at 40 and path data at 64 KiB. `resolve` and `normalize` retain their distinct old
contracts. No path helper defends against hostile concurrent ancestor replacement.

`std/net.tcp_listen(port, options?)` defaults to literal 127.0.0.1, accepts only a
literal `host` option and reports the actual port through `tcp_local_addr`. Port 0
selects a free port; bind/close is an availability check, not a future reservation.
Explicit non-loopback hosts expose a server. No raw outgoing connect is provided;
`tcp_connect` remains the old policy-checked diagnostic.

Use `tcp_accept`, `tcp_read`, `tcp_write`, `tcp_peer_addr`, `tcp_shutdown` and
`tcp_close` with genuine opaque handles. Timeouts default to 5000 ms (1..60000).
Read size is 1..65536; writes cap at 65536, accept text or checked bytes, and empty
writes return 0. Reads return `Ok(Some(bytes))`, `Ok(None)` on EOF, or `Err` with a
`timeout:` prefix. Writes complete or invalidate the stream with `write_failed:
stream_closed=true; bytes_written=N`; never blindly replay an uncertain prefix.
Shutdown accepts read/write/both and retains the descriptor; close releases it and
is idempotent. Copies share socket identity; closing a listener leaves accepted
streams independent. Per-owner concurrent operations return `busy:`.

`tcp_reader(stream, options?)` attaches a `TcpReader` to the actual shared socket;
`max_buffer_bytes` is 1..65536 (default 65536). One reader owns reading: raw
`tcp_read` and second attachments fail. Reader aliases share identity; last-reader
Drop closes the socket even if stream aliases remain. `tcp_read_exact(reader, count,
timeout_ms?)` and `tcp_read_until(reader, delimiter, max_bytes, timeout_ms?)` preserve
read-ahead bytes for the next call. Exact count is positive; delimiters are nonempty
UTF-8/checked bytes and included in output; delimiter length <= max_bytes <= cap.
Matching is linear and never accepts a delimiter beyond the current max_bytes.
Timeout (default 5000, range 1..60000 ms) covers the entire synchronous call, even
with continuous progress. Timeout, EOF, oversize and I/O errors preserve bytes and
report buffered_bytes; a smaller exact read can drain them. Invalid arguments never
consume bytes. Local read/both shutdown preserves buffered frames and marks local
EOF; explicit close, fatal write failure and global shutdown dispose framing state.
Already-complete buffered frames can succeed after peer EOF, but explicit close fails.
There is no detach or cancellation API, and same-owner calls may return busy.

The process caps live/reserved sockets at 128 and runtime-owned reserved TCP buffers
plus active matcher/output construction at 16 MiB. Caller-retained arrays are not
covered by that ceiling. No per-socket I/O threads exist. Explicit close is recommended
for sockets/readers in closure cycles; global shutdown uses the shared weak registry. A bounded native event loop can poll several clients so an idle
one cannot monopolize the fixture. Sockets cannot cross spawn/parallel/channels or
public JSON, and require Normal execution mode; denied modes and native Intent
observers raise capability errors. Use ordinary strict run children for server tests.

Global `listen(port, options?)` accepts `host` (literal IP), `readiness` (none/json),
`fixture` (Bool), `suppress_server_header` and `suppress_cache_control` (Bool).
Suppression requires fixture=true, which defaults to loopback and rejects exposed
hosts. Ordinary omitted host remains 0.0.0.0. `NTNT_LISTEN_PORT` overrides the port;
HTTP test mode retains test-port precedence and forced IPv4 loopback. JSON readiness
is exactly one flushed `NTNT_READY {"host":"127.0.0.1","port":12345}` line after bind
and router initialization, including actual ephemeral port 0 selection. Scan for the
prefix; unrelated app logs may precede it. Bind/init failures cannot announce ready.
Fixture suppression applies to helper/dependency headers on both engines and never
disables auth, CSRF, CSP, CORS, other security headers, or request limits. Valid 204
responses have no body; incidental Date/reason/framing differences remain.
