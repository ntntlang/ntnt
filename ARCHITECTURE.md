# NTNT Language Architecture

## Overview

NTNT is an agent-native programming language designed for AI-driven web development. It combines a tree-walking interpreter written in Rust with runtime contracts, an intent-driven testing framework, a language-native job system, and a full standard library for building web applications. ~93,000 lines of Rust, ~1,375 tests.

This document describes the current implementation architecture as of v0.4.7.

## Native system primitives (v0.5.4)

`std/net/tcp.rs` owns server-side socket descriptors through shared opaque owners.
Each open descriptor carries one of 128 RAII capacity permits; weak tracking exists
only for shutdown. Registry locks never enclose socket IO or owner-lock acquisition.
Nonblocking deadline loops use per-owner try-locks and a 16 MiB transient buffer
budget. Closed aliases remain closed; JSON, native-value serialization and task/channel
transfer cannot reconstruct or transport socket authority. `TcpServer` capability is
Normal-only and denied calls throw rather than returning fake handles.

`std/net/persistent.rs` owns ICMP `ProbeHandle` leases. It shares connected echo
socket setup, packet construction and parsing with `icmp.rs`; finite `ping` batches
retain their existing deadlines, address fallback and result contract. Persistent
probes use a random 128-bit session nonce and 64-bit logical counter in the payload;
full quoted correlation is mandatory, including after wire sequence rollover.
Truncated error quotes are ignored. Existing traceroute parsing remains unchanged.

A process-wide weak registry and one 100 ms sweeper reclaim unused sockets without
API activity. The 128 permits bound reserved/live resources and active bookkeeping.
Owner locks cover nonblocking sends and kernel-woken receives bounded to short
5 ms slices (subject to OS timeout rounding). Close signals cancellation before
locking, removes the sole socket, and releases capacity before returning; it cannot
race descriptor reuse. Rejected packets are drained without sleep polling or RTT
quantization. A flight guard invalidates on backend failure or
unwind. Every interpreter owns a probe scope outside its cyclic lexical environments;
native dispatch enters that scope with a restoring thread-local guard. Dropping the
interpreter closes its resources despite retained aliases; a validated full main-source
reload retires only that interpreter's discarded generation before resetting its environment.
Reused job interpreters
install temporary invocation scopes and restore them after caught errors/unwinds.
This is separate from TCP's Normal-only capability and from global runtime shutdown.

Filesystem helpers validate before mutation, create exclusively with Unix initial
permissions, and sync the descriptor they opened. Missing-path resolution expands
symlinks before processing dotdot. These operations require trusted ancestors and
are not a filesystem sandbox or a multi-operation authorization transaction.

HTTP uses one Axum/Tokio listener and interpreter bridge. Immutable
listener options resolve one effective bind address. Buffered-only apps retain the
listener-first startup handshake. A live setup broadcast bus or explicit realtime
listen map selects a worker-first path: all secondary interpreters must finish
initial setup within one 10-second deadline before listener bind/readiness. Initial
errors/panics are fatal; post-start supervision/backoff is shared and unchanged.
This initialization barrier does not establish source-generation or endpoint
compatibility, and cannot preempt blocked user/native setup. Readiness uses the
actual post-bind address. An outer Axum response filter removes selected fixture headers.

`ntnt test` and the Rust `run_intent_check` harness bind loopback, report the
bound address to the client and use one interpreter worker. Client completion
replaces OS shutdown signals; it also covers requests the router handles without
calling the interpreter. The CLI `ntnt intent check` runs HTTP apps in a separate
`ntnt run` process. Both clients use Hyper for HTTP framing.

## Native database management (#245)

`src/migrations/` owns immutable SQL/metadata capture, versioned results, history
validation, PostgreSQL and SQLite catalog fingerprints, applied-prefix drift and target-bound
plans. Named `[databases.<name>]` definitions separate logical stores from deployment
targets; selection, migration capture, credentials and scratch stay scoped to one
store, and plans bind the logical store/target labels plus physical identity.
`ntnt db status|plan|verify|migrate|reconcile` dispatches to that core without
invoking the interpreter or the existing source `ntnt migrate` command. Captured manifest
secret declarations reuse the existing native secrets providers without reopening
source policy or changing interpreter-global secret state. `ntnt db init|new`
(`scaffold.rs`) only write local files: a manifest section that names secrets,
validated with the same selection rules before it is written (an existing manifest
is replaced atomically), and new-only numbered migration files.

Two concrete native adapters own catalog/dialect coverage, connection identity,
locking and operation/version capabilities. The shared core owns immutable inputs,
plans/approval, history validation, transactional checks/execution and committed-prefix
recovery; it is not a plugin framework or portable-SQL translator. Both adapters use
owned physical connections, not application pools. Inspection releases the target
snapshot before rollback-only replay in explicitly disposable, distinct scratch.

Authorized execution uses one transaction per migration: requires, captured SQL,
ensures, expected-catalog verification and the success ledger commit together.
PostgreSQL keeps a database-local advisory lock across commits and acquires native
table locks before observation. SQLite reserves the writer with BEGIN IMMEDIATE
before each observation and revalidates on every acquisition. Its native authorizer
mediates resolved effects; an explicit guarded table-rebuild mode preserves named
dependencies, checks row counts/FKs, and restores FK enforcement before commit.
Uncertain commits trigger fresh locked inspection, never automatic SQL replay.
Native fresh/populated rehearsal tests exercise this same executor.

Catalog coverage and unknown effects remain explicit. Definitions are hashed, not
emitted, because stored SQL can contain credentials. Explicit adoption plans reuse
this same executor: a matching source-prefix baseline becomes one adopted checkpoint,
not fictional applied history. Recognized owned PostgreSQL v1 history can be imported
with unchanged source checksums and distinct imported states. Manifest adoption checks
run under ownership; normal inspect/verify never reruns historical transition checks.
The one non-transactional operation is a lone PostgreSQL `CREATE INDEX CONCURRENTLY`:
a committed `running` ledger row brackets the build, and `ntnt db reconcile` resolves
an interrupted attempt from observed catalog state without rerunning SQL. Other
non-transactional DDL, schema-aware query analysis and application/startup migration
integration remain later work. See [Database Migrations](docs/DATABASE_MIGRATIONS.md) for each
engine's exact coverage, authority boundary, deadlines and recovery limitations.

## Source Structure

```
src/
├── main.rs                  # CLI entry point and command routing
├── lib.rs                   # Library exports
├── lexer.rs                 # Tokenizer (1,710 lines)
├── parser.rs                # Recursive descent parser → AST (3,223 lines)
├── ast.rs                   # Abstract syntax tree definitions
├── interpreter.rs           # Tree-walking evaluator (14,901 lines)
├── contracts.rs             # Contract checking, old() value capture
├── typechecker.rs           # Static type checker — gradual typing, strict lint (7,041 lines)
├── types.rs                 # Type definitions and compatibility
├── config.rs                # Runtime config (TypeMode, LintMode from env vars)
├── error.rs                 # Error types and formatting
├── intent.rs                # Intent-Driven Development module
├── intent_studio_server.rs  # Async Axum server for Intent Studio UI
├── control_socket.rs        # Unix domain socket for live worker management
│
├── ial/                     # Intent Assertion Language engine
│   ├── mod.rs               # Public API: run_assertions(), run_scenario()
│   ├── vocabulary.rs        # Pattern matching and term storage
│   ├── resolve.rs           # Recursive term rewriting (Term → Primitives)
│   ├── execute.rs           # Primitive execution against Context
│   ├── primitives.rs        # Primitive types (Http, Cli, Check) + CheckOp enum
│   └── standard.rs          # Standard vocabulary definitions + glossary parsing
│
└── stdlib/                  # Standard library modules (21 modules)
    ├── mod.rs               # Module registry (auto-discovered by build.rs)
    ├── string.rs            # std/string — String manipulation (35+ functions)
    ├── math.rs              # std/math — Math functions and constants
    ├── collections.rs       # std/collections — Array/map utilities
    ├── env.rs               # std/env — Environment variables
    ├── fs.rs                # std/fs — File system operations
    ├── path.rs              # std/path — Path manipulation
    ├── json.rs              # std/json — JSON parse/stringify
    ├── csv.rs               # std/csv — CSV parse/stringify with headers
    ├── time.rs              # std/time — Time with IANA timezone support
    ├── crypto.rs            # std/crypto — SHA256, HMAC, bcrypt, AES-GCM, UUID
    ├── url.rs               # std/url — URL encoding/parsing
    ├── markdown.rs          # std/markdown — Markdown → HTML (pulldown-cmark)
    ├── log.rs               # std/log — Structured logging (JSON, levels, stderr)
    ├── http.rs              # std/http — HTTP client (fetch, download)
    ├── http_server.rs       # std/http/server — Response builders
    ├── http_server_async.rs # Async HTTP server (Axum + Tokio)
    ├── http_bridge.rs       # Bridge between async server and sync interpreter
    ├── auth.rs              # std/auth public registration/docs/tests (~11.5k lines)
    ├── auth/                # std/auth internals: local auth, sessions, storage, OAuth, guards
    ├── template.rs          # External template loading (Mustache-style)
    ├── postgres.rs          # std/db/postgres — PostgreSQL (deadpool connection pool)
    ├── sqlite.rs            # std/db/sqlite — SQLite (bundled via rusqlite)
    ├── kv.rs                # std/kv — Key-value store (SQLite + Redis backends)
    ├── concurrent.rs        # std/concurrent — Spawn, channels, select, scheduling
    └── jobs.rs              # std/jobs — Background job system (10,791 lines)
```

## CLI Commands

| Command | Description |
|---------|-------------|
| `ntnt run <file>` | Execute an NTNT file (hot-reload enabled by default) |
| `ntnt repl` | Interactive REPL with `:doc` and `:type` commands |
| `ntnt lint <file>` | Comprehensive linting (style, types, unused vars) |
| `ntnt check <file>` | Quick syntax check |
| `ntnt test <file>` | Test HTTP endpoints |
| `ntnt parse <file>` | Show AST |
| `ntnt inspect <file>` | JSON project structure (for agents and tools) |
| `ntnt validate <file>` | Syntax validation with JSON output |
| `ntnt intent check <file>` | Verify implementation against intent spec |
| `ntnt intent coverage <file>` | Show feature implementation coverage |
| `ntnt intent init <file>` | Generate code scaffolding from intent |
| `ntnt intent studio <file>` | Visual preview with live tests (Axum server) |
| `ntnt docs [query]` | Search stdlib documentation |
| `ntnt docs --generate` | Generate reference docs + sync agent files |
| `ntnt docs --validate` | Validate documentation completeness |
| `ntnt learn <platform>` | Generate agent config (claude-code, cursor, codex, copilot) |
| `ntnt migrate <path>` | Migrate `{expr}` → `#{expr}` interpolation |
| `ntnt worker <file>` | Start background job workers |
| `ntnt jobs [status\|list\|retry\|cancel]` | Manage job queue |
| `ntnt workers [status\|scale]` | Live worker management via control socket |
| `ntnt completions <shell>` | Generate shell completions |

## Core Components

### Lexer (`lexer.rs`)

Tokenizes NTNT source code including:
- Keywords, identifiers, literals
- String interpolation (`"Hello, #{name}!"` — Ruby-style `#{expr}` sigil)
- Raw strings (`r"..."`, `r#"..."#`)
- Triple-quoted template strings (`"""..."""` with `{{expr}}` for HTML templates)
- Range operators (`..`, `..=`)
- Pipe operator (`|>`)
- Null-coalescing (`??`)
- Contract keywords (`requires`, `ensures`, `invariant`)

### Parser (`parser.rs`)

Recursive descent parser producing an AST:
- Expressions with operator precedence
- Statements (let, if, for, match, defer)
- Functions with contracts and generic type parameters
- Structs, traits, and enums (Option, Result built-in)
- Imports and exports
- Job definitions (`Job Name on queue { ... }`)
- Batch definitions (`Batch Name { ... }`)

File loaders use `source::SourceFile` to resolve once, read that identity, and parse the exact buffered input with immutable declaring-file metadata on imports. `ParsedSource` binds the AST to its file input without modifying public `Program` construction or AST JSON. Existing AST clones carry import origins through functions, jobs and tasks. Explicit `./` and `../` imports use that origin; `current_file` resource-path behavior and source-less parser fallback remain unchanged.

Each interpreter records file-input digests separately from reload mtimes, including direct routes/libs/middleware/jobs and ordinary/transitive imports. A cache hit retains its original provenance; snapshots never reread current disk contents. Snapshot hashing is ordered, length-delimited and platform-local. Source-less `eval(&Program)` and public opaque block evaluation remain supported but cannot be attested by a separately supplied filename; internal blocks of already-tracked code do not lose their provenance. Readable virtual/pipe inputs remain executable without regular-file attestation. Conflicting versions of one identity are remembered with bounded per-file metadata, not silently overwritten, and make a source-only snapshot unavailable without disabling reload/evaluation. This records observed inputs, not complete/frozen generation identity or HTTP-worker eligibility: lazy imports, task provenance transfer, endpoint parity and coordinated reload still need their own generation protocol. Rust embedders using `eval_source` get the file's execution context; they must still call `set_main_source_file` explicitly to configure reload/HTTP-worker bootstrap.

### Interpreter (`interpreter.rs`)

Tree-walking evaluator (~14,900 lines) with:
- Lexical scoping with closures
- Contract enforcement at runtime (requires, ensures, invariant)
- Trait method dispatch with default methods
- Generic function instantiation (`identity<T>(42)`)
- Defer stack (LIFO cleanup)
- 60+ built-in functions
- HTTP server integration via bridge pattern
- Type safety modes (strict / warn / forgiving via `NTNT_TYPE_MODE`)

### Type Checker (`typechecker.rs`)

Static analysis pass (~7,000 lines):
- Gradual typing — runs before interpretation
- Real generics with type parameter unification
- `NTNT_LINT_MODE` controls lint-time behavior (warn-untyped, strict)
- Result/Option auto-unwrap detection with warnings

### Contract System (`contracts.rs`)

Runtime contract checking:
- `requires` — Preconditions checked on function entry
- `ensures` — Postconditions checked on function exit
- `old()` — Captures values at function entry for postconditions
- `invariant` — Struct invariants checked after mutations

### Configuration (`config.rs`)

Runtime modes from environment variables, cached via `OnceLock`:
- `NTNT_TYPE_MODE` — `strict` | `warn` (default) | `forgiving`
- `NTNT_LINT_MODE` — Controls lint strictness for missing annotations
- `NTNT_ENV` — `production` disables hot-reload
- `NTNT_TIMEOUT` — Request timeout in seconds (default: 30)

## HTTP Server Architecture

The HTTP server uses a bridge pattern to connect async Axum handlers to the synchronous interpreter:

```
┌─────────────────────────────────────────────────────────────────┐
│                     Tokio Async Runtime                         │
│  ┌─────────┐  ┌─────────┐  ┌─────────┐                        │
│  │ Task 1  │  │ Task 2  │  │ Task N  │  (Axum async handlers) │
│  └────┬────┘  └────┬────┘  └────┬────┘                        │
│       └────────────┼────────────┘                              │
│                    │                                           │
│              ┌─────▼─────┐                                     │
│              │  Channel   │  (mpsc + oneshot reply)            │
│              └─────┬─────┘                                     │
└────────────────────┼───────────────────────────────────────────┘
                     │
┌────────────────────▼───────────────────────────────────────────┐
│                  Interpreter Thread                             │
│  - Receives requests via channel                               │
│  - Finds and calls NTNT handler function                       │
│  - Sends response back via oneshot channel                     │
│  - Uses Rc<RefCell<>> (not thread-safe, hence single thread)   │
└────────────────────────────────────────────────────────────────┘
```

**Key files:**
- `http_server_async.rs` — Axum server setup, routes, middleware, static files, CORS, CSP
- `http_bridge.rs` — Request/response types, channel communication
- `http_server.rs` — Response builders (`json()`, `html()`, `redirect()`, `set_cookie()`, etc.)

**Server features:**
- Both HTTP modes apply rate limits before reading the body. The matched route sets the byte limit and can stream to a private temporary file. The bridge keeps the file alive through middleware and handler execution, even if the HTTP caller disconnects.
- `send_file()` passes an opaque path and options through `BridgeResponse`. The async server shares the static file sender, using one open file for metadata, range selection and streaming. Dropping the body releases the file.
- Hot-reload (enabled by default, disabled with `NTNT_ENV=production`)
- `enable_cors()` / `enable_csp()` — Security middleware
- `enable_auth()` — Full OAuth 2.0 / OIDC integration
- `use_middleware()` — Custom middleware chain
- `on_shutdown()` — Graceful shutdown hooks
- `serve_static()` — Static file serving with compression
- HEAD request support (RFC 9110 §9.3.2)
- Connection pooling via deadpool-postgres

## Concurrency Model

NTNT uses a task-and-channel model (no async/await syntax):

### Tasks
- `spawn(fn)` → `TaskHandle(id)` — runs function on a thread
- `await_task(handle)` — blocks until task completes, returns result
- `try_await(handle)` → `{status, value}` — non-blocking check (status: `"ok"`, `"pending"`, `"consumed"`, `"expired"`)
- `after(delay_ms, fn)` → `TaskHandle` — delayed one-shot execution
- `schedule(interval_ms, fn)` → `ScheduleHandle` — repeating timer

### Channels (Two-Handle Design)
Modeled after Rust's `mpsc` — `TxChannel` and `RxChannel` are separate value types:

```
channel() → [TxChannel(id), RxChannel(id)]

send(tx, value)              — send a value (blocks if needed)
recv(rx)                     — blocking receive
try_recv(rx)                 — non-blocking, returns Some/None
recv_timeout(rx, ms)         — receive with timeout
select([rx_a, rx_b], ms?)    — wait on multiple channels (crossbeam)
close(rx)                    — close receiver
```

When a `TxChannel` is dropped (goes out of scope), the `RxChannel` sees disconnected and `recv()` returns `Unit` — no sentinel injection needed.

## Job System (`std/jobs`)

Language-native background job processing (~10,800 lines):

### Job DSL
```ntnt
Job SendEmail on "email" {
    perform(args) {
        // job implementation
    }
}

Batch DailyReport {
    perform(args) {
        // batch implementation  
    }
}
```

### Architecture
- **Priority queues** — 0-99 (named: critical=5, high=25, normal=50, low=85)
- **Worker bands** — Independent thread pools per priority range
- **KV-backed** — Jobs stored in `std/kv` (SQLite or Redis)
- **Atomic dedup** — Content-hash deduplication with configurable TTL
- **Reconciliation inspection** — `jobs/reconciliation.rs` builds the same metadata view for `std/jobs` and the CLI. `kv/job_leases/reconciliation.rs` pairs each primary and lease in one SQLite query or read-only Redis script. Discovery pages are not global snapshots. Inspection neither invokes recovery nor interprets missing evidence as a known outcome.
- **Operator actions** — Setup replay rejects queue mutations. Revoking an executing lease records `outcome_unknown` without settling the batch. History cleanup removes only an unchanged, unleased terminal record.
- **Worker selection** — `kv/job_leases/dispatch.rs` indexes waiting jobs by queue, priority and readiness time. Redis uses disjoint member ranges in the existing ready set; SQLite uses ordered KV keys. The claim still checks the original pending entry and primary. Durable pauses fence both claim and execution authorization, not an already authorized body.
- **Tracked batches** — `jobs/batch.rs` prepares bounded sets. `kv/job_leases/batch.rs` commits membership, outcomes and closure against a single versioned summary using the same SQLite transaction or guarded Redis script as the jobs. Internal callback records do not execute application callbacks. Older split counters are not combined with the new format.
- **Control socket** — Owner-locked Unix endpoint in private runtime storage; stable project/group identity ([details](docs/worker-control.md))

### CLI
```bash
ntnt worker app.tnt                    # Start workers
ntnt jobs status                       # Queue stats
ntnt jobs list --status pending        # List jobs by status
ntnt workers status                    # Live worker status
ntnt workers scale low 8  # Dynamic scaling
```

### Control Socket Protocol
Newline-delimited JSON over Unix socket:
```bash
ntnt worker app.tnt --control-socket /run/user/1000/app/jobs.sock
echo '{"cmd":"status"}' | socat - UNIX-CONNECT:/run/user/1000/app/jobs.sock
echo '{"cmd":"scale","band":"low","count":8}' | socat - UNIX-CONNECT:/run/user/1000/app/jobs.sock
```

## Intent Assertion Language (IAL)

IAL is a term rewriting system that translates natural language assertions into executable tests.

```
┌─────────────────────────────────────────────────────────────────┐
│                         IAL ENGINE                              │
├─────────────────────────────────────────────────────────────────┤
│                                                                 │
│   ┌─────────────┐                                               │
│   │ VOCABULARY  │  ← Standard terms + glossary + components     │
│   │ term → def  │                                               │
│   └──────┬──────┘                                               │
│          │                                                      │
│          ▼                                                      │
│   ┌─────────────┐                                               │
│   │  RESOLVE    │  ← Recursive term rewriting                   │
│   │             │    (term → expanded terms → primitives)       │
│   └──────┬──────┘                                               │
│          │                                                      │
│          ▼                                                      │
│   ┌─────────────┐     ┌─────────────┐                          │
│   │ PRIMITIVES  │ ──▶ │  EXECUTE    │ ──▶ Pass/Fail            │
│   └─────────────┘     └─────────────┘                          │
│                                                                 │
│   Primitives:                                                   │
│   - Http(method, path, body?)     - FunctionCall(name, args)   │
│   - Cli(command)                  - PropertyCheck(fn, type)    │
│   - CodeQuality(path)             - Check(op, path, expected)  │
│   - ReadFile(path)                                              │
│                                                                 │
│   Check Operations:                                             │
│   Equals, NotEquals, Contains, NotContains, Matches,           │
│   Exists, NotExists, LessThan, GreaterThan, InRange,           │
│   StartsWith, EndsWith, IsType, HasLength                      │
│                                                                 │
└─────────────────────────────────────────────────────────────────┘
```

**Key design principle:** The engine is fixed; all new assertions are vocabulary entries.

**Intent Studio** (`intent_studio_server.rs`) provides a browser-based UI for writing and running intents with live test feedback via an Axum server.

## Auth System (`std/auth`)

`std/auth` is the shared authentication subsystem for OAuth/OIDC and local app auth. The public module registers the API surface; focused internal modules own OAuth, sessions, cookies, guards, request helpers, local identity/credential lifecycle, storage backends, and route handlers.

- **Flows:** Authorization Code, Authorization Code + PKCE, Client Credentials, Refresh Token
- **Providers:** Google, GitHub, or any custom OIDC provider (auto-discovery from issuer URL)
- **Features:** ID token validation, nonce replay protection, JWT encode/decode, CSRF, request-aware sessions, staged auth challenges, local credentials, password reset, TOTP, route/API protection, and app-owned claims/group handoff
- **Boundary:** Generic crypto helpers such as `hash_password`, `verify_password`, UUIDs, HMAC, and AES-GCM live in `std/crypto`; `std/auth` owns auth lifecycle primitives that compose through shared session/challenge storage.
- **Local enrollment QR:** `totp_qr_svg(uri)` renders validated TOTP enrollment URIs as bounded SVG geometry inside `auth/primitives.rs`, without auth initialization, network or filesystem access. Its output remains secret-bearing and belongs only in the enrollment response.

```ntnt
import { oauth, enable_auth, get_user } from "std/auth"

enable_auth(oauth("google", get_env("GOOGLE_CLIENT_ID"), get_env("GOOGLE_CLIENT_SECRET")))

fn dashboard(req) {
    let user = get_user(req) otherwise return redirect("/login")
    return html("<h1>Hello, #{user.name}!</h1>")
}
```

## Documentation System

Documentation is auto-generated from multiple sources:

```
src/stdlib/*.rs          → STDLIB_REFERENCE.md   (functions, via // @ntnt doc blocks)
src/interpreter.rs       → STDLIB_REFERENCE.md   (builtins, via // @ntnt doc blocks)
docs/syntax.toml         → SYNTAX_REFERENCE.md   (keywords, operators)
docs/ial.toml            → IAL_REFERENCE.md      (IAL primitives, terms)
docs/runtime.toml        → RUNTIME_REFERENCE.md  (CLI, environment, server)
docs/AI_AGENT_GUIDE.md   → CLAUDE.md, CODEX.md, .github/copilot-instructions.md
```

### Stdlib doc pipeline (`build.rs`)

`build.rs` auto-discovers all `src/stdlib/*.rs` files and scans `// @ntnt` comment blocks. It validates that every `NativeFunction` has a doc block and every doc block has a matching function — orphaned or undocumented functions **fail the build**. The result is embedded as `doc_data.json` in the binary via `include_str!()`.

```
build.rs scan → doc_data.json → binary (OnceLock) → REPL :doc / CLI ntnt docs / markdown
```

### Agent file sync

`ntnt docs --generate` syncs the coding guide from `docs/AI_AGENT_GUIDE.md` into `CLAUDE.md`, `CODEX.md`, and `.github/copilot-instructions.md` using `<!-- BEGIN/END NTNT CODING GUIDE -->` markers, rewriting doc links for each target's relative path.

`ntnt learn <platform>` generates complete agent configuration for Claude Code, Cursor, Codex, and Copilot.

CI validates that generated docs are up-to-date (build fails on drift).

## Standard Library

| Module | Description |
|--------|-------------|
| `std/string` | 35+ string functions (split, join, trim, replace, regex, chars) |
| `std/math` | Trig, log, exp, random, constants (PI, E) |
| `std/collections` | Array/map utilities (push, pop, keys, values, map, filter, reduce, sort, find, any, all) |
| `std/env` | Environment variables (get_env, load_env) |
| `std/fs` | File operations (read_file, write_file, append_file, mkdir, readdir, copy) |
| `std/path` | Path manipulation (join, dirname, basename, extension) |
| `std/json` | JSON parse/stringify |
| `std/csv` | CSV parse/stringify with headers |
| `std/time` | Time with IANA timezone support, is_after/is_before, add_days/add_months |
| `std/crypto` | SHA256, HMAC, bcrypt, argon2, AES-GCM, UUID, random bytes |
| `std/url` | URL encoding, query string parsing |
| `std/markdown` | Markdown → HTML (to_html, to_html_safe for untrusted input) |
| `std/log` | Structured logging with levels (debug/info/warn/error), JSON context |
| `std/http` | HTTP client (fetch with 1-arg and 2-arg forms, download) |
| `std/http/server` | Response builders (json, html, redirect, set_cookie) |
| `std/auth` | OAuth/OIDC, JWT, CSRF, sessions, local credentials, password reset, TOTP, staged challenges, route/API protection |
| `std/db/postgres` | PostgreSQL with connection pooling (deadpool), transactions |
| `std/db/sqlite` | SQLite (bundled, zero external deps) with transactions |
| `std/kv` | Unified key-value store (SQLite and Redis/Valkey backends) |
| `std/concurrent` | spawn, channels (Tx/Rx), select, schedule, after, sleep |
| `std/jobs` | Background job system (priority queues, batches, workers, dedup) |

## Built-in Functions

Available without import:

| Category | Functions |
|----------|-----------|
| Type conversion | `str`, `int`, `float`, `type` |
| Math | `abs`, `min`, `max`, `sqrt`, `pow`, `round`, `floor`, `ceil`, `trunc`, `sign`, `clamp` |
| Collections | `len`, `push`, `sort`, `reverse`, `keys`, `values`, `entries`, `has_key`, `get_key`, `filter`, `reduce`, `find`, `any`, `all`, `count` |
| I/O | `print`, `assert` |
| Option/Result | `Some`, `None`, `Ok`, `Err`, `unwrap`, `unwrap_or`, `is_some`, `is_none`, `is_ok`, `is_err` |
| HTTP Server | `get`, `post`, `put`, `patch`, `delete`, `head`, `options`, `listen`, `serve_static`, `routes`, `template`, `use_middleware`, `enable_cors`, `enable_csp`, `enable_auth`, `on_shutdown` |

## System Layers

```
┌─────────────────────────────────────────────────┐
│  Intent-Driven Development                      │
│  (.intent files, IAL assertions, Studio UI)     │
├─────────────────────────────────────────────────┤
│  Job System                                     │
│  Job DSL, priority queues, batches, workers     │
├─────────────────────────────────────────────────┤
│  HTTP Server (Axum + Tokio)                     │
│  Routes, middleware, OAuth/OIDC, static files   │
├─────────────────────────────────────────────────┤
│  Concurrency                                    │
│  spawn, Tx/Rx channels, select, scheduling      │
├─────────────────────────────────────────────────┤
│  Language Core                                  │
│  Lexer → Parser → AST → Type Checker →          │
│  Interpreter (contracts, generics, closures)    │
├─────────────────────────────────────────────────┤
│  Standard Library (21 modules)                  │
│  String, math, fs, http, postgres, sqlite,      │
│  kv, auth, crypto, jobs, concurrent, etc.       │
├─────────────────────────────────────────────────┤
│  Tooling                                        │
│  CLI, REPL, VS Code extension, doc generation,  │
│  agent config (learn), control socket           │
└─────────────────────────────────────────────────┘
```

## Key Dependencies

| Crate | Purpose |
|-------|---------|
| `axum` + `tokio` + `tower` | Async HTTP server and middleware |
| `deadpool-postgres` + `tokio-postgres` | PostgreSQL connection pooling |
| `rusqlite` (bundled) | SQLite with zero external deps |
| `redis` | Redis/Valkey client for KV and jobs |
| `reqwest` | HTTP client (blocking mode) |
| `crossbeam-channel` | Multi-channel `select()` |
| `jsonwebtoken` | JWT encode/decode for auth |
| `pulldown-cmark` | Markdown → HTML |
| `clap` | CLI argument parsing |
| `chrono` + `tzdb` | Date/time handling and bundled IANA timezone rules |

`std/time` uses the IANA rules bundled in `tzdb`, not the host's zoneinfo.
Updating those rules can change historical or future local times for a zone
without changing NTNT's timestamp or formatting API.

## Testing

- **~1,375 tests** across 5 integration test files and inline unit tests
- Integration tests: `tests/language_features_tests.rs`, `tests/concurrency_tests.rs`, `tests/cli_tests.rs`, `tests/intent_studio_tests.rs`, `tests/type_checker_tests.rs`
- CI uses `dorny/paths-filter` to skip heavy test jobs for docs-only changes
- Redis integration tests gated behind `--features redis-tests`

## Key Design Decisions

- **Tree-walking interpreter** — Simple, debuggable execution model. No bytecode (yet — on roadmap).
- **Single interpreter thread** — Uses `Rc<RefCell<>>` (not `Arc<Mutex<>>`). Thread safety via the bridge pattern: async handlers queue work for the single interpreter thread.
- **Two-handle channels** — `TxChannel`/`RxChannel` as separate value types (like Rust's `mpsc`). When Tx drops, Rx disconnects automatically. No sentinel injection.
- **KV-backed jobs** — Jobs use `std/kv` rather than a dedicated queue system, making them work with either SQLite (zero-dep) or Redis (production scale).
- **Build-enforced docs** — `build.rs` fails if any stdlib function lacks documentation. Docs are part of the binary, not external files.
- **Gradual typing** — Type checker runs before interpretation as a lint pass. Configurable strictness avoids the "all or nothing" problem.

---

_See [ROADMAP.md](ROADMAP.md) for implementation phases and planned features._
_See [docs/AI_AGENT_GUIDE.md](docs/AI_AGENT_GUIDE.md) for the comprehensive language and syntax reference._
