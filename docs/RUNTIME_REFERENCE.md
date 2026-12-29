# NTNT Runtime & CLI Reference

> **Auto-generated from [runtime.toml](runtime.toml)** - Do not edit directly.
>
> Last updated: v0.6.13

Runtime configuration, environment variables, and CLI commands for NTNT

## Table of Contents

- [Environment Variables](#environment-variables)
- [Hot-Reload](#hot-reload)
- [HTTP Server](#http-server)
- [File-Based Routing](#file-based-routing)
- [Project Structure](#project-structure)
- [CLI Commands](#cli-commands)

---

## Environment Variables

Environment variables that control NTNT runtime behavior. Host security policy (`NTNT_PROCESS_ENABLE`, `NTNT_PROCESS_ALLOW`, the `fetch()` SSRF settings `NTNT_SSRF_PROTECTION`, `NTNT_ALLOW_LOCALHOST`, `NTNT_ALLOW_PRIVATE_IPS` and `NTNT_BLOCKED_HOSTS`, `NTNT_NET_ALLOW_PRIVATE`, `NTNT_NETMON_ENABLE` and every `NTNT_SECRETS_*` key) must be set in the environment that starts ntnt: process execution and `fetch()` SSRF policy are read before application code runs, and `load_env` skips these keys with a warning.

| Variable | Values | Default | Description |
|----------|--------|---------|-------------|
| `NTNT_ALLOW_PRIVATE_IPS` | `true` | unset (disabled — private IPs blocked) | Allow `fetch()` to connect to private/internal IP ranges, such as 10.x, 172.16-31.x, 192.168.x and 100.64-127.x (Tailscale). This machine needs `NTNT_ALLOW_LOCALHOST` instead. Required for Docker inter-container communication (e.g., calling a sidecar at 172.19.0.1). Disabled by default to prevent SSRF attacks. This does not enable `std/net` or `std/netmon` probes; use `NTNT_NET_ALLOW_PRIVATE=1` plus per-call `allow_private: true` for those. |
| `NTNT_CLIENT_IP_HEADER` | `header name` | X-Forwarded-For | Header read from trusted proxies for `req.client_ip`. `X-Forwarded-For` is walked right to left, skipping trusted hops; the first untrusted address is the client. Repeated `X-Forwarded-For` lines are read as one list in received order. Any other header (e.g. `CF-Connecting-IP`) is taken as a single address and must appear once; a repeated or unparseable value falls back to the peer and logs one warning per process. |
| `NTNT_CONTROL_SOCKET` | Unix socket path | private runtime directory plus project/group digest | Explicit worker control endpoint. Relative paths resolve from canonical project identity: nearest ntnt.toml ancestor of the main source directory (client: --dir or CWD), otherwise that directory itself. CLI --control-socket and embedded control_socket options win. Parent must be caller-owned and private (0700). Default sockets are outside the source tree. Explicit control configuration is unsupported on Windows. See worker-control.md. |
| `NTNT_DB_POOL_SIZE` | `any positive integer` | 5 | Maximum number of connections per shared PostgreSQL database pool. All workers of a server share one pool per connection string, so a server opens at most connection strings × pool size connections, however many workers there are. `std/auth` with PostgreSQL opens a connection of its own for each lookup. When more requests than this wait on the same database at once, the rest wait for a connection. |
| `NTNT_ENV` | `development`, `production`, `prod` | development (when unset) | Controls runtime mode. Production mode disables hot-reload for better performance. `load_env` warns once per process when a `.env` file changes this value from the value in the environment that starts ntnt, naming both values; an unset or matching host value stays quiet. |
| `NTNT_LINT_MODE` | `default`, `warn`, `strict` | default | Controls lint strictness for type annotations. `default`: only check annotated code. `warn`: also warn about missing annotations (non-fatal). `strict`: missing annotations are errors. CLI flags (`--strict`, `--warn-untyped`) override this. |
| `NTNT_MAX_BODY_SIZE` | size: bytes, or a number with a KB, MB or GB suffix | 10MB | Default request body limit for `ntnt run` and `ntnt test`. Suffixes are multiples of 1024. Set it before `listen()`. Invalid or overflowing environment values fall back to 10MB. A route can raise or lower the limit with `max_body`, including on buffered routes. Invalid route limits fail registration. Excess bodies get `413` with `{"error":"payload_too_large","max_body_size":<bytes>,"message":"..."}` before middleware or the handler runs. With `body: "file"` or an explicit limit, the server refuses an oversized Content-Length before reading and stops an undeclared body at the first excess chunk. Ordinary buffered routes can drain and discard up to twice the limit before responding. A timeout or a connection closed while the client is sending may prevent it from seeing the response. Use `Expect: 100-continue` with Content-Length to receive an early refusal on any route. |
| `NTNT_MAX_BODY_VALUES` | positive integer | 500000 | How many values a handler can parse from one request body. Each JSON value counts, including arrays, objects and what they contain, and so does each URL-encoded form field. Over the limit, `parse_json` returns `Err`, while `parse_form` and `parse_query` raise an error. The server logs a warning that names this setting. A long string or an uploaded file counts as one value. Text longer than the request body, such as a file or an API response, has no limit. Set it before `listen()`. Invalid values fall back to the default. |
| `NTNT_MAX_RECURSION` | integer | 256 | Maximum recursion depth for function calls. Prevents stack overflow from runaway recursion. |
| `NTNT_MAX_UPLOAD_MEMORY` | size: bytes, or a number with a KB, MB or GB suffix | a quarter of the container's or machine's memory, from 16MB to 512MB | Memory that all request bodies share while they arrive and are handled. The first 64KB of each body doesn't count. When the space is full, new uploads wait. One too slow to finish before `NTNT_TIMEOUT` is dropped with a 408, and one that finds no room gets a 503. The server logs a warning that names this setting. The oldest upload that needs room can go over the limit while complete bodies haven't filled it, so uploads never all wait for each other. Routes using `body: "file"` write to disk instead. Set it before `listen()`. Invalid values fall back to the default. |
| `NTNT_NETMON_ENABLE` | `1`, `true`, `yes`, `on` | unset (disabled — std/netmon protocol calls rejected) | Explicitly enables std/netmon protocol calls for the process. This gate is required for public and private targets. Private/internal targets additionally require NTNT_NET_ALLOW_PRIVATE=1 and per-call allow_private: true. |
| `NTNT_NET_ALLOW_PRIVATE` | `1`, `true`, `yes` | unset (disabled — private targets blocked) | Process-level opt-in for `std/net` probes (`ping`, `tcp_connect`, `reachable`, `port_scan`, `tls_info`, `traceroute`) and `std/netmon` protocol calls against private/internal targets. Each call must also pass `allow_private: true`; std/netmon independently requires `NTNT_NETMON_ENABLE=1`. Special-purpose targets such as cloud metadata, multicast, broadcast, unspecified, and documentation ranges remain blocked. This is separate from `NTNT_ALLOW_PRIVATE_IPS`, which only applies to `fetch()`. |
| `NTNT_POSTGRES_MAX_SHARED_POOLS` | `any positive integer` | 32 | Maximum shared PostgreSQL pools per process, including in-progress creation. Read once on first PostgreSQL connect; invalid values return Err. New targets evict the least-recently-connected unused pool. Live handles, operations and transactions prevent eviction; if all slots are in use, connect returns a recoverable capacity Err. Zero is invalid, not an unlimited mode. |
| `NTNT_PROCESS_ALLOW` | platform-path-delimited executable paths | unset (all executables allowed after NTNT_PROCESS_ENABLE opt-in) | Optional exact allowlist for `std/process`, separated with the platform path delimiter (`:` on Unix and `;` on Windows). Both configured entries and requested executables are canonicalized before comparison. On Windows, `.bat` and `.cmd` files are rejected because the OS invokes `cmd.exe` implicitly; explicitly allowlist and invoke `cmd.exe` only when shell authority is intentional. |
| `NTNT_PROCESS_ENABLE` | `1`, `true`, `yes`, `on` | unset (disabled — std/process calls rejected) | Explicitly enables native process execution through `std/process`. Arguments are passed directly to approved executables without an implicit shell. |
| `NTNT_RATE_LIMIT` | `on`, `off` | off (in every environment and version; never enabled implicitly) | Master switch for the built-in HTTP rate limiter. When on, every dynamic-route request is checked per `req.client_ip` before its body is read or the interpreter runs; over-limit requests get `429` with `Retry-After` and `RateLimit-Limit/Remaining/Reset`. In-process memory only: per process, resets on restart. Static files, OPTIONS and `NTNT_RATE_LIMIT_EXEMPT` paths are never limited. Set `NTNT_TRUSTED_PROXIES` first, or every visitor behind a tunnel shares one budget (startup warns). Invalid values fail startup. |
| `NTNT_RATE_LIMIT_BURST` | `integer 1..1000000` | the rate's count | Maximum burst for both classes. Default lets a client spend a full window's budget at once, then refills smoothly. |
| `NTNT_RATE_LIMIT_EXEMPT` | `comma-separated exact paths` | /health,/ready | Paths never limited (exact match). |
| `NTNT_RATE_LIMIT_HEADERS` | `all` | unset (headers only on 429) | Also send `RateLimit-Limit/Remaining/Reset` on allowed responses. |
| `NTNT_RATE_LIMIT_IPV6_PREFIX` | `1..128` | 64 | IPv6 clients are grouped by this prefix (one /64 is usually one subscriber). IPv4 is exact. |
| `NTNT_RATE_LIMIT_MAX_KEYS` | `integer >= 64` | 100000 | Upper bound on tracked clients (about 16 bytes each plus map overhead). When full, expired entries are dropped first; if still full, new clients share one overflow budget so a key-spraying attacker cannot evict real visitors' state. |
| `NTNT_RATE_LIMIT_READ` | `N/second`, `N/minute`, `N/hour`, `N/day` | 600/minute | Per-client budget for GET/HEAD on dynamic routes when `NTNT_RATE_LIMIT=on`. Reads and writes are counted separately. |
| `NTNT_RATE_LIMIT_WRITE` | `N/second`, `N/minute`, `N/hour`, `N/day` | 30/minute | Per-client budget for POST/PUT/PATCH/DELETE (and other non-GET methods) when `NTNT_RATE_LIMIT=on`. GCRA: smooth, no window-edge doubling. |
| `NTNT_SECRETS_AUTHORIZATION_SCOPE` | opaque ASCII deployment identifier | unset (required for unix-socket) | Trusted non-credential deployment scope expected in every secrets-agent response. It detects endpoint miswiring but is not authentication and is never rendered in diagnostics. Leading or trailing whitespace is rejected. |
| `NTNT_SECRETS_PROVIDER` | `env`, `unix-socket` | env | Selects the provider behind the opt-in `std/secrets` API. This setting does not affect `std/env`, `get_env`, `load_env`, or existing `.env` workflows. Provider configuration is evaluated only when an application calls `get_secret` or `require_secret`. The exact-name environment provider is development-only and is rejected when `NTNT_ENV` is `production` or `prod`; that restriction applies only to `std/secrets`. `unix-socket` is Unix-only and talks to any local secrets agent implementing the documented protocol, without depending directly on a secrets backend. |
| `NTNT_SECRETS_SOCKET_ENDPOINTS` | comma-separated absolute Unix socket paths | unset (required for unix-socket) | Ordered local secrets-agent endpoints for secret lookup. One through eight unique paths are allowed. Each endpoint is tried twice, and failover occurs only for bounded unavailable results. Production paths must be beneath the host-controlled `/run/ntnt-secrets` root; raw paths are never included in runtime diagnostics. |
| `NTNT_SECRETS_TIMEOUT_MS` | integer (milliseconds) | 1000 | Per-attempt Unix-socket connect, write, and read timeout. Values must be between 10 and 10000 milliseconds. |
| `NTNT_STRICT` | `1`, `true` | unset (disabled) | **Deprecated — use `NTNT_LINT_MODE=strict` instead.** Enable strict type checking. Still works but emits a deprecation warning. |
| `NTNT_TASK_REMOVAL_TTL` | `non-negative integer (seconds)` | 86400 | Advanced compatibility setting for compact process-local task history age, measured from consumption/expiration. Read when the concurrency runtime initializes. Zero disables history; invalid values use the default. Count (100000) and estimated-memory (64 MiB) caps still apply. This no longer retains heavy task entries or results for seven days; public unconsumed results have a separate fixed one-hour inactivity/100000-result/128 MiB policy. |
| `NTNT_TIMEOUT` | integer (seconds) | 30 | Request timeout for HTTP server in seconds. Also bounds how long async-server graceful shutdown waits for in-flight connections after SIGTERM/Ctrl+C before closing them. |
| `NTNT_TRUSTED_PROXIES` | `comma-separated CIDRs or addresses, IPv4 and IPv6` | unset (no proxy is trusted; req.client_ip is the TCP peer) | Proxies whose client IP header is believed when computing `req.client_ip`. Behind Cloudflare Tunnel or Docker, trust the tunnel/Docker network CIDR (e.g. `172.18.0.0/16`). No provider IP lists are built in. List only proxies you operate: each must set or overwrite the client IP header itself. IPv4-mapped networks (`::ffff:10.0.0.0/104`) are accepted. Parsed once at `listen()`; an invalid entry (bad address, prefix out of range, host bits set) fails startup. `req.ip` is unchanged. |
| `NTNT_TYPE_MODE` | `strict`, `warn`, `forgiving` | warn | Controls runtime behavior for type mismatches. `strict`: type mismatches crash (fail-closed, recommended for auth/payments). `warn`: log `[WARN]` and continue (default). `forgiving`: silent degradation (pre-v0.4 behavior). See [Type Safety Modes](#type-safety-modes). |
| `NTNT_UPLOAD_DIR` | directory path | system temporary directory | Existing writable directory for routes using `body: "file"`. Each request gets a new private file (0600 on Unix). Use a trusted directory outside public static mounts on the same filesystem as the final destination so `rename()` can keep the file. The server removes the temporary path after handling, on cancellation and on upload errors. A storage failure returns 500 before middleware or the handler runs. |
| `NTNT_WORKERS_MAX` | `any positive integer` | unset (the number of workers is fixed) | Production only. The most workers a server may have. A worker is added when a request is queued and every worker keeps waiting on slow calls: `fetch`, `download`, PostgreSQL, Redis, email, `sleep_ms`, a channel, a task or another program. Work that uses the processor adds none. Added workers stay until the server stops. Each has its own memory and runs the app's top-level code again, as a restarted worker does. A value no higher than the number of workers changes nothing. |
| `NTNT_WORKER_GROUP` | nonempty string | default | Stable worker group within a canonical project. CLI --worker-group and embedded worker_group options win. Different groups have different default endpoints; an explicit socket path overrides group-based path selection. Explicit groups are unsupported on Windows. |

### Examples

```bash
# Allow `fetch()` to connect to private/internal IP ranges, such as 10.x, 172.16-31.x, 192.168.x and 100.64-127.x (Tailscale)
NTNT_ALLOW_PRIVATE_IPS=true ntnt run server.tnt

# Header read from trusted proxies for `req.client_ip`
NTNT_CLIENT_IP_HEADER=CF-Connecting-IP

# Explicit worker control endpoint
NTNT_CONTROL_SOCKET=/run/user/1000/app/jobs.sock ntnt worker app.tnt

# Maximum number of connections per shared PostgreSQL database pool
NTNT_DB_POOL_SIZE=3 ntnt run server.tnt

# Controls runtime mode
NTNT_ENV=production ntnt run server.tnt

# Controls lint strictness for type annotations
NTNT_LINT_MODE=strict ntnt lint server.tnt

# Default request body limit for `ntnt run` and `ntnt test`
NTNT_MAX_BODY_SIZE=1MB ntnt run server.tnt

# How many values a handler can parse from one request body
NTNT_MAX_BODY_VALUES=2000000 ntnt run server.tnt

# Maximum recursion depth for function calls
NTNT_MAX_RECURSION=512 ntnt run server.tnt

# Memory that all request bodies share while they arrive and are handled
NTNT_MAX_UPLOAD_MEMORY=256MB ntnt run server.tnt

# Explicitly enables std/netmon protocol calls for the process
NTNT_NETMON_ENABLE=1 NTNT_NET_ALLOW_PRIVATE=1 ntnt run monitor.tnt

# Process-level opt-in for `std/net` probes (`ping`, `tcp_connect`, `reachable`, `port_scan`, `tls_info`, `traceroute`) and `std/netmon` protocol calls against private/internal targets
NTNT_NET_ALLOW_PRIVATE=1 ntnt run monitor.tnt

# Maximum shared PostgreSQL pools per process, including in-progress creation
NTNT_POSTGRES_MAX_SHARED_POOLS=64 ntnt run server.tnt

# Optional exact allowlist for `std/process`, separated with the platform path delimiter (`:` on Unix and `;` on Windows)
NTNT_PROCESS_ENABLE=1 NTNT_PROCESS_ALLOW=/usr/bin/ffmpeg:/usr/bin/sox ntnt run audio.tnt

# Explicitly enables native process execution through `std/process`
NTNT_PROCESS_ENABLE=1 NTNT_PROCESS_ALLOW=/usr/bin/ffmpeg ntnt run audio.tnt

# Master switch for the built-in HTTP rate limiter
NTNT_RATE_LIMIT=on NTNT_TRUSTED_PROXIES=172.18.0.0/16 NTNT_CLIENT_IP_HEADER=CF-Connecting-IP ntnt run server.tnt

# Maximum burst for both classes
NTNT_RATE_LIMIT_BURST=5

# Paths never limited (exact match).
NTNT_RATE_LIMIT_EXEMPT=/health,/ready,/webhooks/stripe

# Also send `RateLimit-Limit/Remaining/Reset` on allowed responses.
NTNT_RATE_LIMIT_HEADERS=all

# IPv6 clients are grouped by this prefix (one /64 is usually one subscriber)
NTNT_RATE_LIMIT_IPV6_PREFIX=56

# Upper bound on tracked clients (about 16 bytes each plus map overhead)
NTNT_RATE_LIMIT_MAX_KEYS=200000

# Per-client budget for GET/HEAD on dynamic routes when `NTNT_RATE_LIMIT=on`
NTNT_RATE_LIMIT_READ=1200/minute

# Per-client budget for POST/PUT/PATCH/DELETE (and other non-GET methods) when `NTNT_RATE_LIMIT=on`
NTNT_RATE_LIMIT_WRITE=10/minute

# Trusted non-credential deployment scope expected in every secrets-agent response
NTNT_SECRETS_AUTHORIZATION_SCOPE=deployment-a

# Selects the provider behind the opt-in `std/secrets` API
NTNT_SECRETS_PROVIDER=unix-socket ntnt run server.tnt

# Ordered local secrets-agent endpoints for secret lookup
NTNT_SECRETS_SOCKET_ENDPOINTS=/run/ntnt-secrets/secrets.sock

# Per-attempt Unix-socket connect, write, and read timeout
NTNT_SECRETS_TIMEOUT_MS=500

# **Deprecated — use `NTNT_LINT_MODE=strict` instead.** Enable strict type checking
NTNT_STRICT=1 ntnt run server.tnt

# Advanced compatibility setting for compact process-local task history age, measured from consumption/expiration
NTNT_TASK_REMOVAL_TTL=86400 ntnt run server.tnt

# Request timeout for HTTP server in seconds
NTNT_TIMEOUT=60 ntnt run server.tnt

# Proxies whose client IP header is believed when computing `req.client_ip`
NTNT_TRUSTED_PROXIES=172.18.0.0/16 NTNT_CLIENT_IP_HEADER=CF-Connecting-IP ntnt run server.tnt

# Controls runtime behavior for type mismatches
NTNT_TYPE_MODE=strict ntnt run server.tnt

# Existing writable directory for routes using `body: "file"`
NTNT_UPLOAD_DIR=/srv/app/incoming ntnt run server.tnt

# Production only
NTNT_ENV=production NTNT_WORKERS=2 NTNT_WORKERS_MAX=4 ntnt run server.tnt

# Stable worker group within a canonical project
NTNT_WORKER_GROUP=emails ntnt worker app.tnt

```

---

## Type Safety Modes

ntnt provides two independent axes for type control, configured via environment variables.

### Axis 1: Runtime Type Mode (`NTNT_TYPE_MODE`)

Controls what happens when types mismatch at runtime (e.g., bad data from a database, wrong API response type).

| Mode | Behavior | Use Case |
|------|----------|----------|
| `strict` | Type mismatches crash the request (fail-closed) | Apps with auth, payments, safety-critical logic |
| `warn` | Log `[WARN]` to stderr and continue **(default)** | Production apps with log monitoring |
| `forgiving` | Silent degradation, no warnings | Content sites where uptime > correctness |

```bash
# Crash on type mismatches (safest)
NTNT_TYPE_MODE=strict ntnt run server.tnt

# Log warnings and continue (default)
NTNT_TYPE_MODE=warn ntnt run server.tnt

# Silent degradation (pre-v0.4 behavior)
NTNT_TYPE_MODE=forgiving ntnt run server.tnt
```

**Affected operations:** index (`[]`) type mismatch, `for..in` on non-collections, field access on wrong types, template expression errors. Warnings are deduplicated per evaluation context — the same mismatch won't spam 50 times in a loop.

**Security note:** Apps with authentication, authorization, or financial logic should use `strict`. Forgiving mode is fail-open — a type mismatch on a permission check can silently bypass it.

### Axis 2: Lint Mode (`NTNT_LINT_MODE`)

Controls how the linter treats missing type annotations.

| Mode | Behavior | CI Exit Code |
|------|----------|--------------|
| `default` | Only report errors in annotated code | 0 (if no type conflicts) |
| `warn` | Also warn about missing annotations | 0 (warnings are non-fatal) |
| `strict` | Missing annotations are errors | Non-zero on missing annotations |

```bash
# Default: only check annotated code
ntnt lint app.tnt

# Warn about missing annotations (non-fatal)
ntnt lint --warn-untyped app.tnt
NTNT_LINT_MODE=warn ntnt lint app.tnt

# Require all annotations (CI-safe)
ntnt lint --strict app.tnt
NTNT_LINT_MODE=strict ntnt lint app.tnt
```

### Precedence

```
CLI flag > Environment variable > ntnt.toml > built-in default
```

### Docker Configuration

```yaml
# SaaS app with auth + payments
environment:
  - NTNT_TYPE_MODE=strict
  - NTNT_LINT_MODE=strict
  - NTNT_ENV=production

# Content site / blog
environment:
  - NTNT_TYPE_MODE=warn
  - NTNT_LINT_MODE=default
  - NTNT_ENV=production
```

---

## Hot-Reload

Automatic code reloading during development

**Default:** enabled

**Disable:** Set NTNT_ENV=production

### Tracked Files

- Main server file (.tnt)
- Imported local modules (import from "./...")
- File-based route files (routes/*.tnt)
- Route imported modules

### Behavior

- **Trigger:** Changes detected on next HTTP request
- **Action:** Full reload of main file and all imports
- **Output:** `[hot-reload] <file> changed, reloading...`

---

## HTTP Server

Built-in HTTP server runtime behavior. Global listen(port, options?) supports literal host, readiness (none/json), fixture (Bool), suppress_server_header and suppress_cache_control (Bool). Suppression requires fixture=true and loopback. NTNT_READY JSON is flushed once after bind/router initialization with actual host and ephemeral port. Startup errors propagate. Ordinary host defaults to 0.0.0.0; fixture defaults to 127.0.0.1. NTNT_LISTEN_PORT overrides the port; test mode retains test-port precedence and forced loopback. Both existing engines preserve auth/CSRF/CSP/CORS and request limits.

### Request Object Properties

| Property | Description |
|----------|-------------|
| `req.body` | Request body as text, empty for file uploads |
| `req.body_file` | Only for `body: "file"`. Map containing `path` (temporary filename), `size` (bytes) and `sha256` (lowercase hex). Move the file with `rename()` before returning to keep it. |
| `req.headers` | Request headers map |
| `req.id` | Server-generated request ID. Read a caller-supplied X-Request-ID separately from req.headers. |
| `req.ip` | Client IP address (supports X-Forwarded-For) |
| `req.method` | HTTP method (GET, POST, etc.) |
| `req.params` | Route parameters map (e.g., req.params["id"]) |
| `req.path` | URL path without query string |
| `req.query_params` | Query string parameters map |

### Defaults

- **connections:** 10,000, or on Unix three quarters of the open file limit (`ulimit -n`) if that is lower. When all are in use, a new connection replaces the one that has gone longest without sending or receiving data. Connections whose request a handler is working on are kept.
- **max_body_size:** 10MB (set NTNT_MAX_BODY_SIZE or override per route with `max_body`)
- **max_header_size:** 64KB for HTTP/1 request headers, including the request line
- **port:** 8080 (convention, set in listen() call)
- **send_file:** `application/octet-stream`, `Cache-Control: private, no-cache` and `X-Content-Type-Options: nosniff`. File errors use `private, no-store`. Downloads support single byte ranges and weak ETag revalidation on Unix. `If-Range` falls back to the full file. Downloads are never gzipped.
- **timeout:** 30 seconds (override with NTNT_TIMEOUT or --timeout)
- **upload_memory:** All bodies in memory share a quarter of the container's or machine's memory, from 16MB to 512MB (set NTNT_MAX_UPLOAD_MEMORY)

---

## File-Based Routing

Convention-based routing from directory structure

### Conventions

| Convention | Description |
|------------|-------------|
| `dynamic_segment` | [param].tnt maps to {param} (e.g., [id].tnt -> /{id}) |
| `index_file` | index.tnt maps to parent path (e.g., routes/index.tnt -> /) |
| `middleware_dir` | middleware/ |
| `nested_dynamic` | Supports nested dynamics (e.g., users/[id]/posts/[postId].tnt) |
| `order` | A file with fixed text answers before one with a parameter: blog/about.tnt before blog/[slug].tnt. The leftmost difference decides. |
| `routes_dir` | routes/ |

### Handler Functions

Export functions named after HTTP methods. Use `export let body = "file"` and `export let max_body = "64MB"` for the whole file. Append a supported lowercase method for an individual handler, as in `body_put` or `max_body_post`. Export a function named `before_body`, or `before_body_put` for one method, to refuse a request before its body is read. Only the exact value `"file"` opts in. Other body values and unrecognized suffixes such as `body_title` remain ordinary exports. Invalid limits on recognized names fail registration. In development, worker 0 normally refreshes upload policies before intake. While it runs application code, spare workers use the published policy and refuse stale uploads. Restart production listeners after changes.

**Supported methods:** `get`, `post`, `put`, `delete`, `patch`, `head`, `options`

### Middleware

Middleware files in middleware/ directory are auto-applied

- **Naming:** Files are applied in alphabetical order (e.g., 01_auth.tnt, 02_logging.tnt)
- **Function:** Export a function named 'middleware' that receives the request

---

## Project Structure

Recommended project layout for NTNT applications

### Recommended Layout

```
my-app/
├── server.tnt          # Main server file
├── server.intent       # Intent specification (matches server.tnt)
├── routes/             # File-based routes
│   ├── index.tnt       # GET /
│   ├── about.tnt       # GET /about
│   └── api/
│       ├── users.tnt   # GET/POST /api/users
│       └── [id].tnt    # GET /api/users/{id}
├── middleware/         # Auto-applied middleware
│   └── 01_logging.tnt
├── lib/                # Shared library code
│   └── utils.tnt
├── views/              # HTML templates
│   └── layout.html
└── public/             # Static assets (serve_static)
```

### Intent Files

Intent files are linked by filename

- **Convention:** `server.tnt <-> server.intent`
- **Recommendation:** Use a single .intent file per application for full context

---

## CLI Commands

NTNT command-line interface

### Run

```
ntnt run <FILE>
```

Execute an NTNT source file

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--timeout` | seconds | 30 | Request timeout for HTTP server (also: NTNT_TIMEOUT) |

**Example:**
```bash
ntnt run server.tnt
```

### Lint

```
ntnt lint <PATH>
```

Check source file(s) for syntax errors and common mistakes

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--quiet`, `-q` | flag | - | Show only errors, not warnings or suggestions |
| `--fix` | flag | - | Output auto-fix suggestions as JSON patch |
| `--warn-untyped` | flag | - | Enable strict typechecker warnings without failing the build: warns on missing type annotations and other strict-mode issues (e.g., Float→Int precision-loss, complex interpolation). Exit code remains 0. Also: `NTNT_LINT_MODE=warn`. |
| `--strict` | flag | - | Require type annotations on all functions — missing annotations are errors (non-zero exit). Also: `NTNT_LINT_MODE=strict`. Replaces deprecated `NTNT_STRICT`. |

**Example:**
```bash
ntnt lint server.tnt
```

### Validate

```
ntnt validate <PATH>
```

Validate source and output results as JSON (for tooling)

**Example:**
```bash
ntnt validate server.tnt
```

### Inspect

```
ntnt inspect <PATH>
```

Output project structure as JSON (for AI agents)

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--pretty`, `-p` | flag | - | Pretty-print the JSON output |

**Example:**
```bash
ntnt inspect server.tnt --pretty
```

### Test

```
ntnt test <FILE>
```

Run buffered HTTP tests on the normal async server with one interpreter worker. Use --port 0 for an OS-assigned loopback port. listen(port, options?) retains test-port precedence and forced loopback; explicitly exposed hosts are rejected. Optional readiness=json emits one flushed NTNT_READY JSON line after actual bind. Fixture options require loopback and may suppress Server/Cache-Control without changing security headers.

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--get` | PATH | - | Make a GET request to the specified path |
| `--post` | PATH | - | Make a POST request to the specified path |
| `--put` | PATH | - | Make a PUT request to the specified path |
| `--delete` | PATH | - | Make a DELETE request to the specified path |
| `--body` | JSON | - | Request body for POST/PUT requests |
| `--port` | number | 18080 | Port to run the test server on |
| `--verbose`, `-v` | flag | - | Show verbose output including headers |

**Example:**
```bash
ntnt test server.tnt --get / --get /api/users
```

### Docs

```
ntnt docs [QUERY]
```

Look up documentation for stdlib modules or functions

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--validate` | flag | - | Validate that all stdlib functions are documented |
| `--generate` | flag | - | Regenerate reference docs from source annotations and TOML, and sync agent instruction files (CLAUDE.md, copilot-instructions.md) from AI_AGENT_GUIDE.md |
| `--json` | flag | - | Output as JSON (for tooling) |

**Examples:**
```bash
ntnt docs std/string
ntnt docs split
ntnt docs --generate
```

### Completions

```
ntnt completions <SHELL>
```

Generate shell completions

**Example:**
```bash
ntnt completions zsh >> ~/.zshrc
```

### Worker

```
ntnt worker <FILE>
```

Start background job workers for jobs defined in a .tnt file. Loads the source file (registering all job definitions), then starts processing jobs from the queue until interrupted with Ctrl-C.

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--concurrency` | number | 1 | Number of concurrent worker threads |
| `--queues` | STRING | - | Comma-separated list of queues to process (default: all) |
| `--poll-interval` | number | 1000 | Poll interval in milliseconds |
| `--control-socket` | PATH | - | Unix endpoint path; overrides NTNT_CONTROL_SOCKET. Relative to canonical project identity; private parent required |
| `--worker-group` | NAME | - | Stable worker group; overrides NTNT_WORKER_GROUP (default: default) |

**Examples:**
```bash
ntnt worker server.tnt
ntnt worker server.tnt --concurrency 4
ntnt worker server.tnt --queues emails,payments
```

### Live Worker Management

```
ntnt workers <status|scale BAND COUNT|pause QUEUE|resume QUEUE> [OPTIONS]
```

Manage live workers over their owner-locked Unix control socket. Startup cannot steal a live endpoint. Unsupported on Windows.

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--dir` | DIR | - | Project/source directory for discovery (default: CWD) |
| `--control-socket` | PATH | - | Explicit endpoint; overrides NTNT_CONTROL_SOCKET. Relative to canonical project identity |
| `--worker-group` | NAME | - | Stable group; overrides NTNT_WORKER_GROUP (default: default) |
| `--json` | flag | - | Status only: one JSON object with per-process worker statistics, without shared queue data |

**Examples:**
```bash
ntnt workers status --dir /srv/app --worker-group emails
ntnt workers status --json
ntnt workers scale normal 4 --dir /srv/app --worker-group emails
```

### Jobs

```
ntnt jobs <SUBCOMMAND> <FILE> [OPTIONS]
```

Manage and inspect the job queue. Use a trusted configuration-only .tnt file. Queue operator calls are rejected during bootstrap, but other top-level code still runs.

### Jobs Status

```
ntnt jobs status <FILE>
```

Show job queue status with counts by status (including claimed and outcome_unknown), then due work: queued jobs that are due now, how long the oldest has waited since it became eligible (its scheduled or retry time, not its creation), and expired claims that recovery has not processed yet. Every time-dependent number uses one sample of the job store's clock (Redis/Valkey server time, or the local clock for SQLite). A count that could not be read completely is shown as `at least N` or `unknown`. The status report does not perform recovery or print payloads. The configuration file is evaluated, so keep unrelated side effects out of it.

**Example:**
```bash
ntnt jobs status server.tnt
```

### Jobs List

```
ntnt jobs list <FILE>
```

List individual jobs with optional status and queue filters. Results are sorted newest-first.

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--status` | STRING | - | Filter by status (pending/scheduled/active/completed/retrying/dead/cancelled) |
| `--queue` | STRING | - | Filter by queue name |
| `--limit` | number | 50 | Maximum number of jobs to show |
| `--format` | STRING | - | Output format: json (default: table) |

**Examples:**
```bash
ntnt jobs list server.tnt
ntnt jobs list server.tnt --status=dead --limit=20
ntnt jobs list server.tnt --queue=emails --format=json
```

### Jobs Inspect

```
ntnt jobs inspect <FILE> <JOB_ID>
```

Show full details of a single job: id, type, queue, status, payload, attempts, retry config, timestamps, and error message if any.

**Example:**
```bash
ntnt jobs inspect server.tnt abc12345
```

### Jobs Retry

```
ntnt jobs retry <FILE> <JOB_ID>
```

Re-queue a failed or dead job for another attempt. Resets attempts to 0, clears error fields, and creates a new pending key. Accepts jobs with status 'retrying', 'dead', or 'failed' (backward compat).

**Example:**
```bash
ntnt jobs retry server.tnt abc12345
```

### Jobs Cancel

```
ntnt jobs cancel <FILE> <JOB_ID>
```

Cancel pending, scheduled, retrying, legacy failed or still-owned claimed work. Use --force to fence active execution as outcome_unknown. Neither cancellation nor retry can resolve an unknown outcome.

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--force` | flag | - | Revoke the matching lease without settling the job. This cannot undo external effects. |

**Examples:**
```bash
ntnt jobs cancel server.tnt abc12345
ntnt jobs cancel server.tnt abc12345 --force
```

### Jobs Clear

```
ntnt jobs clear <FILE> --status=<STATUS>
```

Clear completed, cancelled, dead or expired history only. Each deletion requires an unchanged record without a lease. Age is measured from creation. A store failure can leave a partial clear.

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--status` | STRING | - | One of completed, cancelled, dead, expired (required) |
| `--older-than` | DURATION | - | Only clear jobs older than this duration (e.g., 7d, 24h, 30m) |
| `--yes` | flag | - | Skip confirmation prompt |

**Examples:**
```bash
ntnt jobs clear server.tnt --status=completed
ntnt jobs clear server.tnt --status=dead --older-than=7d --yes
```

### Intent Check

```
ntnt intent check <FILE>
```

Run Intent-selected native functions or HTTP tests. Native-only files need no paired server. Native cases run serially in clean, disposable child processes; this is local code execution, not a security sandbox. Failed, unresolved, skipped or empty runs exit nonzero in both human and JSON modes.

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--intent`, `-i` | PATH | - | Path to intent file (default: <name>.intent) |
| `--port` | number | 18081 | Port to run the test server on |
| `--case` | string | - | Select one exact, unique scenario name before deciding whether HTTP is needed; no match is non-green |
| `--verbose`, `-v` | flag | - | Show scenario pass/fail status |
| `-vv` | flag | - | Show all assertions and term resolution |
| `--json` | flag | - | Output results as JSON |

**Examples:**
```bash
ntnt intent check server.tnt
ntnt intent check server.tnt -v
ntnt intent check server.tnt -vv
ntnt intent check examples/native_testing/library.intent
ntnt intent check examples/native_testing/library.intent --case 'Complete one task in memory' --json
```

### Intent Coverage

```
ntnt intent coverage <FILE>
```

Show which features have implementations

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--intent`, `-i` | PATH | - | Path to intent file (default: <name>.intent) |

**Example:**
```bash
ntnt intent coverage server.tnt
```

### Intent Init

```
ntnt intent init <INTENT_FILE>
```

Generate code scaffolding from intent file

**Options:**

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `--output`, `-o` | PATH | - | Output file (default: prints to stdout) |

**Example:**
```bash
ntnt intent init project.intent -o server.tnt
```

