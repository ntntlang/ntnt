# Changelog

## Unreleased

- **Early returns:** `?` returns from the function wherever it is written. Inside a call, list, condition or other larger expression, the function carried on and used the error as data, and `if check()? { ... }` ran its block when the check failed. `return`, `break` and `continue` inside an expression had the same problem. [Upgrade notes](docs/release-notes/unreleased.md#early-returns-inside-expressions) · [#758](https://github.com/ntntlang/ntnt/issues/758)
- **Links and text:** `build_query`, `join` and `concat` use the value inside `Some` and `Ok`. `None` no longer adds the word "none", and an `Err` stops with an error instead of putting its message in a link. [Upgrade notes](docs/release-notes/unreleased.md#links-and-joined-text) · [#695](https://github.com/ntntlang/ntnt/issues/695)
- **HTTP responses:** `Some` and `Ok` in a status, header or body send the value inside, and numbers and Booleans in a header or body are sent as text. A response that can't be sent is a logged 500, not a 200 or a blank page. [Upgrade notes](docs/release-notes/unreleased.md#http-responses) · [#695](https://github.com/ntntlang/ntnt/issues/695)
- **OAuth sign-in:** This intermediate build disables browser completion and session token refresh. Do not deploy it for SSO. [Upgrade notes](docs/release-notes/unreleased.md#oauth-sign-in-transition)
- **OAuth:** Use direct HTTPS endpoints for discovery and provider requests. Redirects and unsuccessful responses fail. [Upgrade notes](docs/release-notes/unreleased.md#oauth-provider-requests)
- **KV stores:** Printing the store that `open()` returns, or turning it into JSON, no longer shows its address and password. [Upgrade notes](docs/release-notes/unreleased.md#kv-store-addresses)
- **Lint:** Check functions and variables declared with `export` like any other. Stop reporting correct uses of an imported variable, values of unknown type, values from mixed maps, arguments for parameters that default to `None`, and `a ?? b ?? c`. [Upgrade notes](docs/release-notes/unreleased.md#lint-checks-exported-functions-and-variables) · [#716](https://github.com/ntntlang/ntnt/issues/716), [#749](https://github.com/ntntlang/ntnt/issues/749)
- **Lint and None checks:** Warn about arithmetic and ordering on an Option or a Result, which stops the program. A `None` check no longer changes the variable's type. [Upgrade notes](docs/release-notes/unreleased.md#lint-and-none-checks) · [#763](https://github.com/ntntlang/ntnt/issues/763)
- **HTTP workers and reloads:** Routes registered in the arguments of `listen()` exist in every worker, and setup that runs again stops at the listener that serves. [Upgrade notes](docs/release-notes/unreleased.md#http-workers-and-reloads) · [#708](https://github.com/ntntlang/ntnt/issues/708)
- **Maps and lists:** Changing one item, or counting into a new key, no longer copies the whole map or list. 20,000 writes to a map of 20,000 keys take 0.04 seconds, not 32. [Upgrade notes](docs/release-notes/unreleased.md#changing-items-of-maps-and-lists) · [#696](https://github.com/ntntlang/ntnt/issues/696)
- **Imports:** Import structs, enums and type aliases from another file by name. Lint checks the fields of an imported struct and reports a name the other file doesn't export. [Upgrade notes](docs/release-notes/unreleased.md#importing-types) · [#744](https://github.com/ntntlang/ntnt/issues/744)
- **Intent:** `ntnt intent check` and `ntnt intent lint` reuse compiled built-in patterns instead of rebuilding them for each outcome. [Details](docs/release-notes/unreleased.md#faster-intent-checks)
- **Error locations:** An index out of bounds error shows its file and line. When a route calls a function in another file and it fails, the log and the development error page name that file, not the one with the route. [#417](https://github.com/ntntlang/ntnt/issues/417), [#257](https://github.com/ntntlang/ntnt/issues/257).
- **Relative file paths:** Every `std/fs` function starts in the script's folder. `write_bytes`, `write_file_atomic`, `file_stat`, `chmod` and ten others used the folder NTNT was started from. [Upgrade notes](docs/release-notes/unreleased.md#relative-file-paths) · [#699](https://github.com/ntntlang/ntnt/issues/699)
- **Task cleanup:** `remove`, `remove_dir` and `remove_dir_all` no longer fall back to a same-named working-directory entry. [Upgrade notes](docs/release-notes/unreleased.md#task-cleanup) · [#699](https://github.com/ntntlang/ntnt/issues/699)
- **Templates:** `None` renders blank, `Err` follows the template error policy without printing its contents, and loops accept collections wrapped in `Some` or `Ok`. [Upgrade notes](docs/release-notes/unreleased.md#template-output) · [#695](https://github.com/ntntlang/ntnt/issues/695)
- NTNT now targets PostgreSQL 17 and 18. CI no longer runs on 16, but `ntnt db` still accepts it during upgrades. [Upgrade guidance](docs/release-notes/unreleased.md#postgresql-versions)
- PostgreSQL `query` and `query_one` now return `Err` instead of silently substituting `()` for an unreadable column. SQL `NULL` returns `None` even for unsupported types. [Upgrade notes](docs/release-notes/unreleased.md) · [#709](https://github.com/ntntlang/ntnt/issues/709)

## 0.6.13

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.13.md).

- **Redis and Valkey counters:** `std/kv` keeps signed 64-bit integers exact and preserves expiry. Numeric text is no longer treated as a counter. Non-integers and overflow return `Err` without a write (#721).
- **Lint:** Warn about Option and Result comparisons that cannot match. The auth and WebSocket examples now honor `AUTH_COOKIE_SECURE=true` (#689).
- **OAuth and email:** Provider settings, SMTP configuration and message overrides use wrapped values instead of silently dropping them. Invalid settings report an error (#700).
- **Optional Booleans:** `Some(false)` counts as no in conditions. Use `is_some(answer)` to check presence, including a negative answer (#694).
- **Task contracts:** `old(x)` no longer captures an unrelated binding named `old`. Each schedule queues a best-effort warning on its first uncaught contract violation and continues running (#714).
- **`gather()`** no longer starts waiting callbacks after a child reports failure or the caller is cancelled (#714).
- **Task limits:** Concurrent callers can no longer take the same last `NTNT_MAX_TASKS` slot (#714).
- **Session data:** `set_session` returns `Err` and keeps saved preferences when a replacement contains unsupported data (#728).
- **Job batches:** `enqueue_batch` now rejects a payload nested too deeply for its queue before any job in the call is queued or captured (#726).
- **CSV:** Keep whitespace inside quoted fields and headers, and quote it on export so column names and values survive a round trip (#722).
- **Unique jobs:** Sealing a batch no longer rounds a Float to a neighboring value and lets the same job in twice (#719).
- **`gather()`** in `std/concurrent` [runs tasks together and returns plain values](docs/release-notes/v0.6.13.md#gather-run-tasks-together-and-get-plain-values) in order. It takes a list of functions, or a list of items with a function and an optional `limit`. `parallel()` still wraps each result in `Ok` (#602).
- **`return` in a task** [now works](docs/release-notes/v0.6.13.md#return-in-a-task) for `spawn`, `parallel`, `race` and `after`, and a named function's contract is checked there.
- **Values that arrive as they were sent:** Job payloads, `std/kv`, SQLite, PostgreSQL, CSV and JSON now [use what `Some` and `Ok` hold](docs/release-notes/v0.6.13.md#values-that-arrive-as-they-were-sent). Some of these used to lose the value or write internal text. All but JSON refuse an `Err`; JSON keeps its text and logs a warning (#601, #692, #693).
- **PostgreSQL numbers and Bools:** Parameters are sent as the type the query asks for. `2.5` for a `BIGINT` is an error instead of a wrong number, and `NUMERIC` works without a cast (#701).
- **PostgreSQL results:** Read large `NUMERIC` values without a crash. Keep nulls in one-dimensional lists, including `REAL[]`, `NUMERIC[]` and `UUID[]`.
- **`std/kv`:** `set(store, key, None)` deletes the key, as documented. `set` and `set_nx` reject maps and lists nested too deeply to read back (#724).

## 0.6.12

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.12.md).

- **Removed: Intent Studio.** `ntnt intent studio` [is gone](docs/release-notes/v0.6.12.md#intent-studio-is-removed). Intent files and every other `ntnt intent` command work as before.
- **Route defaults:** `req.path` now has repeated slashes collapsed, so middleware and handlers read the same path the router matches (`//api///items` arrives as `/api/items`). A trailing slash is kept, and `req.url` still holds the request target as sent.
- **Exact pages:** `routes/blog/about.tnt` now [answers before `routes/blog/[slug].tnt`](docs/release-notes/v0.6.12.md#exact-pages-and-hidden-routes). The server also names any route that can never answer when it starts.
- **Your own 404 page:** `on_not_found(handler)` answers [addresses that match no route and no file](docs/release-notes/v0.6.12.md#your-own-404-page). Without it, the built-in page is unchanged.
- **Middleware for static folders:** `serve_static("/members", "./members", map { "middleware": true })` runs middleware [before every file in the folder](docs/release-notes/v0.6.12.md#middleware-for-static-folders), so a sign-in check covers it. Other folders stay public, as before.
- **Restarted workers:** In production, a crashed worker no longer restarts [with code that changed on disk](docs/release-notes/v0.6.12.md#restarted-workers) while the others run the old code.
- **Results in conditions:** `Err(...)` and `Ok(false)` now [count as no](docs/release-notes/v0.6.12.md#results-in-conditions) in `if`, `while`, `!`, `&&` and `||`, and `ntnt lint` reports a `Result` used that way.
- **Sign-in:** OAuth sign-ins [finish only in the browser that started them](docs/release-notes/v0.6.12.md#sign-in), a TOTP code works once, ending all sessions reaches more of them, and the guide's examples ask for the second factor after a password reset.
- **CSRF tokens:** `csrf_generate` and `csrf_validate` in `std/crypto` can [tie a token to a session and expire it](docs/release-notes/v0.6.12.md#csrf-tokens-for-a-session).
- **Crashes from odd input:** `repeat`, `pad_left`, `pad_right`, `center`, `format`, `format_in`, `format_timestamp`, `random_range` and `with_extension` [return an error for impossible values](docs/release-notes/v0.6.12.md#crashes-from-odd-input) instead of ending the server. A crash in the main worker now ends one request, not the process.
- **Whole numbers:** A result too large for an Int is now [an error](docs/release-notes/v0.6.12.md#whole-numbers-that-dont-fit) instead of a wrong number, and lists sent to PostgreSQL keep every number.
- **Hidden files:** `serve_static` no longer [serves hidden files](docs/release-notes/v0.6.12.md#hidden-files) such as `.env`. The `.well-known` folder is still served.
- **Internal addresses:** `fetch()` and `std/net` [treat more addresses as private](docs/release-notes/v0.6.12.md#internal-addresses), including the 100.64-127.x range that Tailscale uses.
- **Busy servers and workers:** A request whose visitor has left [no longer runs](docs/release-notes/v0.6.12.md#busy-servers-and-workers), a job over its `rate` or `concurrency` no longer holds up other jobs, and very deep recursion fails one request or job instead of the process.
- **Live updates and stored data:** A client that stops reading loses its connection when event memory runs out, instead of stopping everyone's events, busy WebSocket servers make messages wait instead of disconnecting, and `list()` in `std/kv` [reads its prefix as plain text](docs/release-notes/v0.6.12.md#live-updates-and-stored-data).
- **Intent checks:** `Constraint:` rules are now checked, `status 2xx` accepts any 2xx code, and every built-in term in the reference [works](docs/release-notes/v0.6.12.md#intent-checks).
- **Tasks:** `parallel()` returns the first failure at once, and relative file paths mean [the same in a task](docs/release-notes/v0.6.12.md#tasks) as in the code around it.
- **Speed:** Templates and reads from lists and maps [no longer copy data they don't use](docs/release-notes/v0.6.12.md#speed), so apps with a lot of data in `lib/` respond several times faster.
- **Tools:** `ntnt lint` reports a change to a copy that is never used, and `ntnt intent init` writes handlers for scenarios. [Details](docs/release-notes/v0.6.12.md#lint-and-intent-init).
- **Connection limit:** A server with too many open connections now [closes the most silent ones](docs/release-notes/v0.6.12.md#connection-limit) instead of running out of files. No settings to change.
- **Unfinished transactions:** A request, task, job or WebSocket callback that ends with a database transaction still open now [rolls it back](docs/release-notes/v0.6.12.md#unfinished-transactions). Closing a PostgreSQL handle rolls back too.
- **Uploads:** All request bodies now [share a limited part of memory](docs/release-notes/v0.6.12.md#uploads), so unfinished uploads can't use all of it. A route's new `before_body` function can refuse an upload before it arrives.
- **Request values:** A handler can now parse up to [500,000 values from one request body](docs/release-notes/v0.6.12.md#values-in-a-request-body). Set `NTNT_MAX_BODY_VALUES` to allow more. The 10MB default body size is unchanged.
- **Failed sign-ins:** With `return_to_requested_url`, a cancelled or failed OAuth sign-in [keeps the page the visitor asked for](docs/release-notes/v0.6.12.md#failed-sign-ins).
- **Numbers and routes:** `clamp()` accepts Int and Float together, `std/math` exports the math builtins, and [warnings say more](docs/release-notes/v0.6.12.md#numbers-and-routes).
- **Lower memory use:** [Parsing JSON](docs/release-notes/v0.6.12.md#lower-memory-use) takes less than half the memory for typical records. Unwrapping a result with `otherwise`, `unwrap`, `??` or `?` no longer copies it, and each value is about half the size. Function calls are faster too.

## 0.6.11

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.11.md).

- **Breaking: [use a fresh job store for 0.6.11](docs/release-notes/v0.6.11.md#breaking-change-persistent-job-stores).** One transaction now owns batch membership, outcomes and notifications. Old queues are rejected, not converted.
- Add [optional connection, inactivity and command limits](docs/release-notes/v0.6.11.md#optional-redis-and-valkey-wait-limits) for Redis and Valkey `std/kv` stores. Existing calls keep their wait policy.
- Add [optional connection, inactivity and command limits](docs/release-notes/v0.6.11.md#queue-connection-setup) for Redis and Valkey job queues, including workers and CLI inspection.
- [Release a cancelled job’s worker](docs/release-notes/v0.6.11.md#cancellation-during-job-kv-calls) from a blocked Redis or Valkey call without replaying it or shortening ordinary waits.
- [Recheck the execution lease](docs/release-notes/v0.6.11.md#job-entry) after `job.started` so a force-stop or lease expiry during logging prevents `perform` from starting.
- [Keep a failed queue configuration from selecting the wrong store](docs/release-notes/v0.6.11.md#queue-controls-and-job-reads) during CLI and worker setup, even if an argument selected another queue before failing.
- Prevent automatic replay after [a job-state command timeout or unconfirmed job-control write](docs/release-notes/v0.6.11.md#queue-controls-and-job-reads). Surface failed rate-window and job-list reads instead of assuming missing data.
- [Expire job rate counters with the first charge](docs/release-notes/v0.6.11.md#queue-controls-and-job-reads), even when the worker never receives the reply.
- Let a [Redis or Valkey worker on a shared connection](docs/release-notes/v0.6.11.md#lease-renewal-on-a-shared-connection) renew a running job while a producer waits for a reply.
- Stop only the [running worker pool](docs/release-notes/v0.6.11.md#running-worker-pools) owned by a cancelled `work_jobs()` caller, including its scaled workers. Do not stop a replacement or wait for it to finish setup.
- Wait for [all initial job workers](docs/release-notes/v0.6.11.md#job-worker-initialization) to load the application before claiming jobs, without imposing a startup deadline. A cancelled or failed start cannot claim jobs.
- Keep late [job worker initialization](docs/release-notes/v0.6.11.md#job-worker-initialization) from redirecting the application's subsequent enqueues or clearing its test captures.
- Preserve [uncertain child admissions](docs/release-notes/v0.6.11.md#job-admission) and partially published bulk jobs for reconciliation without automatic parent replay.
- Keep [public KV interruptions](docs/release-notes/v0.6.11.md#public-kv-interruptions-in-jobs) in job bodies and failure handlers from triggering unsafe whole-job retries. Inspect the specific reason with `jobs reconciliation`.
- Record [explicit job timeouts](docs/release-notes/v0.6.11.md#explicit-job-timeouts) as `outcome_unknown` instead of retrying potentially completed work or running its failure handler.
- Bound [public Redis and Valkey KV connection setup](docs/release-notes/v0.6.11.md#redis-and-valkey-kv-deadlines) without imposing that deadline on later commands. A new operation can reconnect after a lost reply.
- Retire broken [Redis and Valkey job-store connections](docs/release-notes/v0.6.11.md#redis-and-valkey-job-store-reconnects) before another call can use them. Reconnect to the original store without repeating the failed command.
- Bound [Redis and Valkey sign-in storage](docs/release-notes/v0.6.11.md#redis-and-valkey-sign-in-deadlines) through the last byte of each command reply.
- Require [Redis and Valkey sign-in storage confirmation](docs/release-notes/v0.6.11.md#redis-and-valkey-auth-storage) when configured.
- [Bound Redis and Valkey auth startup](docs/release-notes/v0.6.11.md#redis-and-valkey-auth-startup) through connection setup, the health check and each legacy cleanup command.
- Let Redis and Valkey workers renew job leases while a claim or recovery waits on another connection.
- Read [shared queue status](docs/AI_AGENT_GUIDE.md#shared-queue-status) through `jobs_status()` or `ntnt jobs status --json`. Each metric distinguishes a complete count from a lower bound, unknown or unavailable.
- [Resolve an inspected job outcome](docs/AI_AGENT_GUIDE.md#resolving-an-uncertain-attempt) without replay through `std/jobs` or the CLI. Decision receipts expire independently of job history.
- Inspect unresolved job attempts without returning payloads or replaying work via `job_reconciliation()` in `std/jobs` and `ntnt jobs reconciliation`.
- Let workers reach eligible jobs behind excluded or paused queues. [Upgrade queue writers together](docs/release-notes/v0.6.11.md#worker-queue-selection).
- Commit new tracked batches, dynamic adds and member outcomes against one summary. Check [batch size, retention and upgrade requirements](docs/release-notes/v0.6.11.md#tracked-batches) before switching writers.
- Protect runnable jobs and unknown outcomes from history cleanup. Forced stops of active work now preserve uncertainty. [Move operator calls out of replayed setup](docs/release-notes/v0.6.11.md#queue-operations).
- Commit ordinary job enqueue, readiness and uniqueness together. Upgrade all queue writers together; [check rollback constraints](docs/release-notes/v0.6.11.md) before downgrading.
- Read live worker counts and execution statistics per process with `ntnt workers status --json` on Unix, without adding shared queue counts across workers.
- Correct the database module paths in `ntnt docs` and the standard library reference, plus HTTP, OAuth, job store and installer guidance.

## 0.6.10

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.10.md).

- Share parsed definitions of functions exported directly by implicit route libraries within a worker, without sharing route-local bindings (#591).
- Share plain data exported by implicit route libraries within each worker instead of copying it into every route file (#583).
- Reclaim discarded data and closures sooner after full setup attempts and route directory rescans in single-worker development servers (#583).

## 0.6.9

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.9.md).

- Bound PostgreSQL pool connection setup through startup, including TLS negotiation and session checks, without cutting off failover (#410).
- Give std/auth PostgreSQL store connections the same per-address deadline, including name lookup and login, instead of bounding only the TLS handshake (#410).
- Avoid copying the growing array on each `rows = push(rows, item)` in eligible loops, including conditional appends (#554).
- Count `ping()` and ICMP `traceroute()` replies only if they are read before the timeout. Near the end of a timeout, a wait could lose its limit and count a late reply (#382).
- Keep scheduled jobs and retries in backoff from blocking lower-priority work that is due in the same worker band.
- Handle SIGTERM on Unix even if it arrives immediately after the HTTP listener reports readiness (#382).
- Tie each job `concurrency` slot to its job's execution lease. A killed worker's slot frees when its lease expires, even while other jobs of that type keep retrying, and a long-running job keeps its slot. Stop older workers before starting upgraded ones (#209).
- Keep SSE subscribers connected if they resume delivery during a stalled-stream eviction pass (#382).
- Let `ntnt intent check --port 0` run ordinary HTTP checks on an OS-assigned loopback port (#382).
- Show due work in `ntnt jobs status`: queued jobs due now, the oldest wait since eligibility rather than creation, and expired claims that recovery has not processed yet, all at one sample of the store clock. Incomplete reads are shown as lower bounds.
- Prevent shutdown from missing a supervised child between launch and registration (#382).
- Reap supervised children on macOS even if they exit between a status check and a termination signal (#382).
- Add opt-in `return_to_requested_url` for OAuth. Return visitors to the requested local path and query, with `sign_in_url` and `safe_return_to` for custom flows (#545).
- Initialize SQLite auth tables, indexes and legacy reset tokens in one transaction so failed setup leaves no partial schema (#382).

## 0.6.8

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.8.md).

- Stream binary uploads to private temporary files with per-route limits, handle large files with bounded memory and stream private downloads with `send_file` (#526).
- Run `ntnt test` and Rust Intent HTTP checks on the production Axum server, including rate limiting and request body limits. Remove the `tiny_http` server and its Rust adapters (#304).
- Check literal `enable_auth` configuration in `ntnt lint` and point to invalid options before startup (#225).
- Check ordered login, form submission, readback and logout with isolated `Journey:` cases in `ntnt intent check` (#226).
- Show focused rerun commands and safe failure details for native Intent scenarios in text and JSON (#436).
- Add `response_headers(map)` for static listener-wide response defaults, including static assets and errors (#499).
- Add `std/kv.close` and `with_store` for explicit and scoped release of SQLite and Redis/Valkey connections (#320).
- `load_env` warns once when a `.env` file overrides the host's `NTNT_ENV`. The file's value still wins (#409).
- Register `server { }` routes in the HTTP router for `ntnt test`, secondary workers and application reloads (#397).
- Keep short job-store contention quiet and warn when claims or recovery stay blocked for two seconds (#415).
- Correct `ntnt db` advice for long target names, oversized metadata sidecars and the `intent_ids` byte limit (#449).
- Give each database a distinct suggested plan filename and avoid impossible migration advice and irrelevant `--against` errors (#449).
- Limit PostgreSQL protected-target diagnostics to the same first 100 entries in both the message and object list (#449).

## 0.6.7

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.7.md).

### PostgreSQL

- Prefer hybrid `X25519MLKEM768` key exchange with compatible TLS 1.3 peers, without changing certificate validation or compatibility with classical-only TLS peers. `ntnt db` reports the negotiated group separately from the plan binding (#491).

### Network tools

- `std/net.tls_info()` prefers hybrid `X25519MLKEM768` with compatible peers and reports its own negotiated `key_exchange_group` (#491).

### Security

- Update `serde_json` to 1.0.157 for RUSTSEC-2026-0649, RUSTSEC-2026-0650, and RUSTSEC-2026-0659 (#500–#502).
- Update `lettre` to 0.11.26 for RUSTSEC-2026-0665 through RUSTSEC-2026-0669.
- Update the OpenSSL statically linked into Linux ARMv7 binaries to 3.5.10.
- Refuse HTTP dispatch on the reloading development worker after an incomplete application setup (#394).

### Changed

- Update the Redis/Valkey client to `redis` 0.29.5, removing the unmaintained `rustls-pemfile` dependency (#438).
- `std/time` uses updated bundled IANA time-zone rules from `tzdb` instead of `chrono-tz` (#386). Local times for some zones may change; stored timestamps are unchanged.

### Fixed

- `std/env.load_env()` warns with a line number and skips assignments with an empty key or a NUL byte in the key or value instead of panicking. It does not print the skipped contents (#406).
- `ntnt lint` fails on an unreadable or malformed `ntnt.toml`; `std/secrets` distinguishes these errors from invalid secret declarations (#433).
- `serve_static` answers single byte-range requests for video (`.mp4`, `.m4v`, `.webm`, `.ogv` and `.mov`) and audio (`.mp3`, `.m4a`, `.aac`, `.flac`, `.ogg`, `.oga`, `.opus`, `.wav` and `.weba`) files: `206 Partial Content` for a satisfiable range, `416` for a range past the end, the whole file when `If-Range` no longer matches, and `Accept-Ranges: bytes`. Safari and iOS request video this way and showed only a still frame. Other files, including video formats outside that list such as `.mkv`, are still sent whole (#512).
- The HTTP server sends those video and audio files and `.vtt` captions with their media types (`video/mp4`, `audio/mpeg`, `text/vtt` and so on) instead of `application/octet-stream`. It now uses the same type table as the test server, which also adds `.md`, `.csv`, `.yaml`, `.otf`, `.eot`, `.zip`, `.gz` and `.tar` types and a UTF-8 charset on `.xml` (#512).
- Responses with a `video/` or `audio/` type are no longer gzip-compressed (#512).
- A static file's ETag and length come from the file actually sent, so a deploy that replaces the file mid-request can no longer pair one file's ETag with another file's bytes (#512).

## 0.6.6

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.6.md).

### Security

- OAuth bearer-token validation now requires the trusted issuer's public key and expected signing algorithm, in addition to issuer and audience. Update callers before upgrading.
- Multipart request and file bytes use compact storage without changing their integer-array APIs or lowering the default HTTP body-size limit.

### Added

- New PostgreSQL and SQLite migration plans make elapsed-work limits opt-in on scratch and target. Old approved plans keep their original limits.
- `ntnt db verify --require-no-pending` exits nonzero if a release still has
  unapplied migrations. Ordinary `verify` still checks the applied migrations
  and now shows the pending count on its verdict line (#432).

### Fixed

- `on_error` now handles route errors on secondary HTTP workers as well as the primary (#496).
- `ntnt run`: the HTTP server applies `NTNT_MAX_BODY_SIZE`. It used a fixed
  10 MB limit whatever the setting said. A request over the limit gets `413`
  with a JSON body instead of a `400` HTML page. A value that was being
  ignored, below or above 10MB, now takes effect (#494).
- PostgreSQL recovery after an interrupted replay uses named removals and individual privilege changes, not `DROP OWNED`. If it cannot establish what cleanup would remove—including large-object data or sequence state—it preserves the marker and directs the operator to fresh scratch. Uninterrupted replay is unchanged (#466).
- Operator-controlled migrations can connect to PostgreSQL servers running on Windows. Cancelling inspection before the required cross-schema snapshot no longer reports missing objects as drift.
- PostgreSQL plans can review a pending replacement of a supported table outside the managed schema. Approved execution checks the existing definition under lock; no manual drop is needed (#439).
- PostgreSQL scope analysis distinguishes a stored SQL-standard `RETURN` expression from an executed statement and reads complete literal search-path expressions (#443).
- Existing databases can be adopted at a matching release checkpoint even if a historical migration briefly left an unsupported catalog shape. Comment-only history entries retain their checksum and position, and PostgreSQL compares heap-backed materialized views instead of treating them as uncovered.
- SQLite `sqlite_rebuild` can create and populate new related tables in the same migration while preserving pre-existing table counts and checking foreign keys before commit.
- SQLite catalog inspection now keeps direct dependencies for chains of views instead of storing every indirect dependency for every view. Changing a base table still rechecks the views that depend on it (#442).
- SQLite checks the whole-script budget between short statements and reports whether the migration reached its limit in a statement or the final foreign-key check (#442, #459).
- SQLite migration `COMMIT` uses the reviewed `statement_seconds` instead of the five-second inspection limit (#459).
- SQLite hot-journal diagnostics now point to a recovery procedure when the approved migration plan is lost (#459).
- PostgreSQL `reconcile` can resolve an interrupted 0.6.3 index build, including histories spanning multiple schemas. Legacy plans with ambiguous catalog scope replay only already-applied migrations on disposable scratch; they cannot start new builds (#440).
- SQLite plans reject clock-dependent date expressions in indexes and constraints before they can break the first application write (#441).
- PostgreSQL plans distinguish a rejected migration (`fail`) from an interrupted rehearsal (`unknown`). SQL errors identify the statement when PostgreSQL supplies a position in the submitted file, without quoting server details (#424).
- PostgreSQL plans rehearse concurrent index builds unchanged on a job-owned private instance. A regular build can no longer stand in for a concurrent one; transactional histories need no new setup.
- `ntnt db`: when an applied migration is renamed to a different ID, a unique
  checksum match points back to its original filename and sidecar instead of
  suggesting that it be numbered as a new migration (#446).
- `ntnt db status`, `plan`, and `verify` show diagnostics and next steps before
  catalog details. Use `--object <text>` for matching entries or `--json` for
  the full report (#432).
- `ntnt db` (SQLite): migrations can use `IS NOT` in a trigger, `GLOB` in a
  `CHECK`, and `STRICT, WITHOUT ROWID` on the same table (#426).
- `ntnt db` (PostgreSQL): catch `CREATE SCHEMA AUTHORIZATION CURRENT_USER`
  during planning and suggest an explicit schema name, instead of discovering
  the name mismatch during deployment (#448).
- `ntnt db` (PostgreSQL): recheck incoming foreign keys after the migration SQL
  runs. A newly visible key from an untracked table rolls back the migration
  instead of letting it commit changes outside the approved scope (#447).
- `ntnt db` (PostgreSQL): reduce repeated catalog work when planning and
  applying long histories with similar tables. Existing plans still work;
  `migrate` still checks the live schema before and after each script (#421).
- A syntax error inside a string or template interpolation that contains
  non-ASCII text is reported as a parser error. The preview in the message was
  cut at 30 bytes, and `ntnt` panicked when that cut landed inside a multi-byte
  character. Intent check results that quote a long string value had the same
  panic at 100 bytes. Both previews are now cut at 30 and 100 characters, so
  non-ASCII text is shown at greater length than before; output for ASCII text
  is unchanged (#492).

## 0.6.5

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.5.md).

### Security

- Update `cookie` to 0.18.3 for RUSTSEC-2026-0594 (#456).

### Fixed

- `ntnt db` (PostgreSQL): a database restored with `pg_dump` and `pg_restore`
  verifies. The restore re-associates `AND` and `OR` expressions that
  `BETWEEN`, `NOT BETWEEN`, `IN` lists and row comparisons nest (in CHECK
  constraints, `EXCLUDE` and index predicates, index expressions, policies,
  defaults, generated columns, views, triggers' `WHEN`, domains, partition keys
  and SQL-standard routine bodies, also those naming an argument by position,
  `$1`), and sets `connoinherit` on partitions'
  PRIMARY KEY and UNIQUE constraints; inspection compares both as a restore
  leaves them, so neither is `DB_DRIFT`. Plans for histories with such values
  record `canonicalization_version` 2 and new fingerprints, so a new plan
  needs approving; other histories keep their fingerprints and plan digests,
  and plans saved by earlier versions still migrate (#460).
- `ntnt db` (PostgreSQL, review follow-ups): a check that compares a value it
  computes (`id + 1 = 2`, `count(*) = 0`) is refused, like a direct column
  comparison, when an operator outside `pg_catalog` could take the value's type;
  unquoted names in checks fold like PostgreSQL's (ASCII letters only in UTF-8),
  so a citext column named `Émail` is screened; checks may read columns of types
  the history created outside the managed scope; a domain whose constraints use
  an uninspected operator outside the scope is uncovered; only PostgreSQL's
  row-security refusal of a check's read is reported as `DB_CHECK_ROW_SECURITY`;
  `DB_EXTENSION_PRIVILEGE` names no statement for `CREATE EXTENSION ... VERSION`;
  declared-extension drift lists a relation under the extension that owns it.
- `ntnt db` (SQLite, review follow-ups): `sqlite_rebuild` also refuses a
  rebuild that lowers or removes another table's AUTOINCREMENT counter, and
  replay checks deferred foreign keys at the end of each migration, so `plan`
  refuses what the target's COMMIT would.
- `ntnt db` (PostgreSQL): enums, domains and composite types plan, migrate and
  verify, in the managed schema and in schemas the history creates; a change
  to one outside a migration is drift (#430).
- `ntnt db` (PostgreSQL): a trusted extension installed in the managed schema,
  such as pg_trgm or citext, covers its types, operators, operator classes and
  casts by its version, so indexes and columns that use them plan and migrate,
  and citext's casts no longer block later migrations; an out-of-band
  `ALTER EXTENSION ... UPDATE` is drift (#430).
- `ntnt db` (PostgreSQL): overloaded operators and operator classes with one
  name in two access methods no longer collide as catalog keys, and
  `DB_CATALOG_AMBIGUOUS` names the shared key and the migration (#430).
- `ntnt db` (PostgreSQL): `EXCLUDE` constraints plan, migrate and verify (#430).
- `ntnt db` (PostgreSQL): replay commits each migration on scratch in a
  transaction set up like the target's, instead of one rollback-only
  transaction, so an enum value added by one migration can be used by the next
  on PostgreSQL 16, and adding and using one in the same migration fails at
  plan with `DB_ENUM_VALUE_UNCOMMITTED` instead of at `migrate` on 17 and 18
  (#430).
- `ntnt db` (PostgreSQL): replay cleans scratch up afterwards, whatever its
  outcome: it commits a marker schema `_ntnt_replay` first, then drops what the
  scratch role owns (`DROP OWNED`), restores `public` and checks scratch is
  empty again (`DB_SCRATCH_CLEANUP` if not). A later plan cleans up the
  leftovers of a killed replay (`scratch.recovered`) only when it can prove
  they are that replay's: the marker was written in this database of this
  cluster, scratch holds no `_ntnt` ledger, only the scratch role owns objects
  there, and every catalog row there was last written by one of the
  transactions the marker records. Otherwise `DB_SCRATCH_NOT_EMPTY`, dropping
  nothing. A target that holds the marker is refused with
  `DB_TARGET_IS_SCRATCH` (#430).
- `ntnt db` (PostgreSQL): replay stops at its own deadline, cancels the
  statement it was running and still cleans scratch up within 30 more seconds;
  `scratch.cleanup` is `not_needed` when replay committed nothing, and cleanup
  drops nothing without the replay lock (#430).
- `ntnt db` (PostgreSQL): scratch cleanup keeps to its documented limits. Each
  of its locks waits at most 2 seconds, `DROP OWNED` runs at most 10 and the
  whole cleanup fits its 30 seconds, so a session holding a lock on a replayed
  table no longer holds a plan up to 90 seconds. Cleanup then fails with
  `DB_SCRATCH_CLEANUP` naming the sessions that hold locks (PID and role),
  the marker stays, and the next plan recovers once they are gone (#430).
- `ntnt db` (PostgreSQL): plans, statuses and verifies on one scratch database
  are serialized by an advisory lock; a second one waits up to
  `migrator_wait_seconds`, then fails with `DB_SCRATCH_BUSY`. A migration that
  releases that lock is refused, and a killed replay's leftovers are not cleaned
  up while another session of the scratch role is connected (`DB_SCRATCH_BUSY`)
  (#430).
- `ntnt db` (PostgreSQL): replay and scratch cleanup, from the 0.6.5 review.
  A migration that swaps the replay lock for a transaction-level lock on the
  same key is refused before it commits, and the lock is checked again after
  each commit. Recovering a killed replay's leftovers also proves who wrote
  the rows of the scratch role's tables: replay records each migration's
  transaction and those of its subtransactions that wrote rows, recovery locks
  those tables before it reads them, and a row another session wrote there
  refuses recovery (`DB_SCRATCH_NOT_EMPTY`, naming the table) and drops
  nothing. A marker whose transaction list holds a NULL or whose settings are
  not a snapshot is not NTNT's and is never cleaned. Refused before they
  commit (`DB_REPLAY_UNSUPPORTED`): a schema another role owns when the
  migration dropped `public` (cleanup could not drop it), a change of the
  scratch database's or `public`'s privileges while they hold a grant another
  role made with a grant option (cleanup grants as the owner, so it could not
  restore it), and `local_preload_libraries` or `session_preload_libraries`
  set for the scratch database or role (a library that does not load refuses
  every connection, so a replay stopped before cleanup could not be
  recovered). Cleanup restores setting values as escape string literals, and
  after a failed cleanup the advice to drop or recreate scratch applies only to
  a database nothing else uses. A failure to release the replay lock after
  cleanup finished is reported beside it, and no longer turns a finished
  cleanup into `unknown` or drops the replay's results; NTNT closes the scratch
  session, which releases the lock.
- `ntnt db` (PostgreSQL): cleanup restores the scratch database's privileges,
  connection limit, comment and settings, and the scratch role's settings, so
  histories that change them in a `DO` block still plan. Replay refuses, before
  they commit, changes cleanup cannot undo: passwords (also one an exception
  block rolled back), memberships, other databases, objects given to another
  role and a session left as another role (`DB_REPLAY_UNSUPPORTED`). So are a
  connection limit of 0 on scratch and a `REVOKE CONNECT` (from the scratch
  role, or from `PUBLIC` when the role connects through it) that leaves the
  scratch role unable to connect: cleanup would restore them, but a replay
  stopped before cleanup would leave scratch unrecoverable. `_ntnt_replay`, like
  `_ntnt`, cannot be the managed schema (`DB_CONFIG` names it as reserved). Scratch now also requires
  that its role hold no privileges on objects it does not own, other than on
  `public`, and `track_counts` on (`DB_SCRATCH_UNSAFE`), and that it own nothing
  in scratch but `public` before replay, such as a large object or a
  publication (`DB_SCRATCH_NOT_EMPTY`) (#430).
- `ntnt db` (PostgreSQL): `capabilities.operations.transactional_script_replay`
  is now `per_migration_commits_on_scratch` (was `rollback_only_scratch`).
  Capabilities feed no digest, so saved plans, plan digests and fingerprints of
  accepted histories are unchanged (#430).
- `ntnt db` (PostgreSQL): `requires`, `ensures` and adoption checks can read
  tables with columns of these types, and run while an extension's casts exist.
  They still run no routine the history wrote: `DB_CHECK_UNSUPPORTED` names a
  column whose type holds a domain below its top level (an array's element, a
  composite's attribute) whose constraint calls one or a volatile function,
  and a view that converts values to such a domain or uses such an operator
  (#430).
- `ntnt db` (PostgreSQL): a check that compares a column with an operator
  the application would resolve differently, such as `email = 'a@b'` on a
  `citext` column (checks resolve operators with `search_path=pg_catalog`, so
  it compared case-sensitive text and could pass where the application's
  comparison fails), is refused with `DB_CHECK_UNSUPPORTED` naming the check,
  table, column, type and operator before any check runs, and `plan` lists it
  in `plan.check_warnings` (#456).
- `ntnt db` (PostgreSQL): a check that reads a view calling a builtin that
  writes or takes locks (`nextval`, `setval`, advisory locks and the other
  builtins PostgreSQL marks parallel unsafe) is refused with
  `DB_CHECK_UNSUPPORTED` naming the check, view and function before it runs;
  `random()`, `clock_timestamp()` and `gen_random_uuid()` stay allowed (#456).
- `ntnt db` (PostgreSQL): a statement that uses an enum value added by
  `ALTER TYPE ... ADD VALUE` in the same transaction fails with
  `DB_ENUM_VALUE_UNCOMMITTED` naming the migration and statements, in replay
  and in `migrate`, instead of an opaque `DB_POSTGRES` SQLSTATE 55P04 (#456).
- `ntnt db` (PostgreSQL): a `requires`, `ensures` or adoption check that reads a
  table whose row-level security applies to the migration role, such as one with
  `FORCE ROW LEVEL SECURITY`, is listed in `plan.check_warnings`
  (`CHECK_ROW_SECURITY`), and `migrate` refuses it with `DB_CHECK_ROW_SECURITY`,
  naming the check, its phase and the table, and saying the role needs
  `BYPASSRLS`. It used to fail with a bare SQLSTATE 42501 after `plan` passed
  (#430).
- `ntnt db` (PostgreSQL): creating an untrusted extension such as `postgres_fdw`
  fails with `DB_EXTENSION_PRIVILEGE`, naming the statement and the extension and
  explaining that roles that are not superusers can create only trusted
  extensions. It used to fail with a bare SQLSTATE 42501 (#430).
- `ntnt db` (SQLite): migrations can call SQLite's built-in functions, the JSON
  functions, `hex` and `randomblob` included; `load_extension`, `sqlite_log`
  and extension or application functions stay refused, and the refusal says
  what a migration can use (#427).
- `ntnt db` (SQLite): AUTOINCREMENT tables plan, migrate and verify; the
  `sqlite_sequence` counters are outside coverage and drift (#427).
- `ntnt db` (SQLite): the planner statistics that `ANALYZE` and `PRAGMA
  optimize` write are outside coverage and drift, and a migration can run
  `ANALYZE` (#427).
- `ntnt db` (SQLite): `ALTER TABLE ... ADD COLUMN` on a STRICT table or with a
  CHECK constraint plans, and reads that name no column (`count(*) FROM t`)
  and `WITH RECURSIVE` are allowed (#427).
- `ntnt db` (SQLite): a `sqlite_rebuild` must keep the rebuilt table's
  AUTOINCREMENT counter in one `sqlite_sequence` row, so deleted ids are
  never reused; the refusal names the table and both values (or the number of
  rows), and gives the `UPDATE`, `DELETE` and `INSERT` lines that fix it
  (#427).
- `ntnt db` (SQLite): `DB_REBUILD_GUARD` names the rule and object a rebuild
  broke (a row count with both values, a missing or changed index, trigger or
  view, a changed table) and lists them in `objects` (#427).
- `ntnt db` (SQLite): an application function in DML is `DB_SQL_UNSUPPORTED`
  naming the function; `ADD COLUMN ... UNIQUE` reports `Cannot add a UNIQUE
  column` and suggests a unique index; ADD COLUMN defaults that fail on rows,
  and drops of referenced tables without the sidecar, get a `next_action`
  that says what to write instead (#427).
- `ntnt db`: `migrate --plan` with a saved plan that holds no plan (outcome
  `fail`, no `plan_digest`) says the plan is blocked instead of edited (#427).

### Added

- `ntnt db` (PostgreSQL): `[databases.<name>] extensions = [...]` declares
  extensions a superuser installs in both the target and the scratch database,
  in any schema but `_ntnt` and PostgreSQL's, `public` included. Each is compared
  by version and schema, scratch may hold it and what it owns, and migrations may
  keep `CREATE EXTENSION IF NOT EXISTS` for it. An undeclared extension outside
  the managed scope is still uncovered, and `DB_COVERAGE_INCOMPLETE` now says to
  declare it. Replay's cleanup and its recovery of an unfinished replay keep the
  declared extensions; a privilege a DBA grants the scratch role on what they
  install is refused by name (`DB_SCRATCH_UNSAFE`), since cleanup would revoke
  it, and the diagnostic says to grant it to `PUBLIC` in scratch instead.
  Manifests without the key keep their plan digests (#430).
- `ntnt db` (PostgreSQL): a foreign server a migration creates is covered as
  `server:<name>` (wrapper, owner, privileges and options, redacted to a
  digest), so an out-of-band `ALTER SERVER ... OPTIONS` or `OWNER TO` on the
  target is drift; a server no migration creates, and a foreign-data wrapper no
  extension installed, are uncovered by name instead of ignored. Histories
  without servers keep their digests (#430).
- `ntnt db` (PostgreSQL): `CREATE`, `ALTER` and `DROP USER MAPPING` are refused
  with their own reason (`USER_MAPPING`: credentials bound to a role) and a
  next action (a DBA step outside the history, credentials in the secrets
  provider) instead of as role DDL; user mappings are not inspected (#430).
- `ntnt db` (PostgreSQL): an undeclared extension in scratch is named in
  `DB_SCRATCH_NOT_EMPTY` (`extension:hstore`) with what to do, and a declared
  extension moved to another schema is one drift entry, its members listed
  under it (#430).

### Changed

- `ntnt db` (PostgreSQL): the `capabilities.inspection` keys of the JSON
  reports changed, with `format_version` still 1:
  `custom_types_external_dependencies_non_sql_routines` (`unknown`) is
  replaced by `enums_domains_composite_types_operators_exclusion_constraints`
  (`definition_fingerprints`) and
  `range_and_base_types_external_dependencies_non_sql_routines` (`unknown`),
  and `managed_schema_extensions` changed from `version` to
  `version_covers_members` (#430).

## 0.6.4

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.4.md).

### Security

- Update `url` to 2.5.9 for RUSTSEC-2026-0592 (#450).
- Keep exclusive access to a SQLite target until the verified old ledger is dropped (#451).

### Fixed

- `ntnt db` (SQLite): migrations can use the date and time functions, so timestamp
  defaults plan and migrate; a statement SQLite refuses names its number and the
  function or table it used (#414).
- `ntnt db` (SQLite): an empty scratch takes the target's journal mode, and a
  scratch settings mismatch names each setting with both values (#413).
- `ntnt db` (SQLite): partial and expression indexes plan, migrate and verify; a
  changed predicate or expression is drift (#411).
- `ntnt db`: `DB_COVERAGE_INCOMPLETE` names the uncovered objects (`objects`) and
  the migration whose replay produced them (`source`) (#411).
- `ntnt db new` holds the `ntnt.toml` lock while it numbers a migration, so
  concurrent runs cannot take the same ID; a run that finds the lock held fails
  with the new `DB_NEW_CONFLICT` and creates nothing (#388).
- `ntnt db` (SQLite): a drop that would run ON DELETE actions on child tables is
  refused with DB_REBUILD_REQUIRED unless the migration uses sqlite_rebuild
  (#419).
- `ntnt db` (SQLite): migrations on a target run under `statement_seconds` (90 s
  by default) instead of a fixed 5 s; DB_STATEMENT_LIMIT names the statement
  (#429).
- `ntnt db`: a migration with no statements fails with DB_MIGRATION_EMPTY
  (#428).
- `ntnt db` (PostgreSQL): inspection covers the schemas the history creates and
  the objects it creates in other schemas; statements outside the managed scope
  run as written and are flagged in the plan (OUTSIDE_MANAGED_SCOPE);
  DB_OUTSIDE_SCOPE refuses only changes to `_ntnt` and system schemas;
  DB_TARGET_CHANGED reports a target that changed between verify's two reads
  (#420).
- `ntnt db` (PostgreSQL): a foreign key from an untracked table into a table the
  history creates outside the managed schema blocks execution with
  DB_EXTERNAL_DEPENDENCY (#420).
- `ntnt db` (SQLite): replay inspection reuses unchanged work, so long
  histories, including ones dense in foreign keys, plan in seconds; SQLite
  operations get an 8 MiB stack (#421).
- `ntnt db` (PostgreSQL): contract checks are refused before they run when a view
  they can read reaches a non-builtin or volatile function through views in
  another schema (#420).
- `ntnt db` (PostgreSQL): a policy that calls a routine outside the managed scope
  is uncovered (#434).
- `ntnt db`: refusals name the file, secret, migration or flag they are about and
  the cause, with advice for that cause: `DB_INPUT_IO`, inventory and sidecar
  refusals, `DB_SECRET`, `DB_FILE_IDENTITY`, unknown `--target` and `--database`
  values, and `DB_ADOPTION_INPUT` (#422).
- `ntnt db`: dotfiles and `README` files in the migrations directory are ignored
  (#422).
- `ntnt db`: history refusals name the migration and how to restore it, and
  `DB_PLAN_STALE` names the binding that changed (#423).
- `ntnt db`: `DB_APPROVAL_REQUIRED` says how to approve the plan, or why the
  approval secret cannot be read; `DB_OUTPUT` names the file, an `--out` that
  exists, has no directory or passes through a file is refused before any
  work, and an incomplete report is removed (#425).
- `ntnt db`: each subcommand's `--help` lists only the flags it takes (#432).
- `ntnt db` (SQLite): failures name the result code and, where it holds only
  names, SQLite's message; an unwritable file is named by role and secret; the
  parser gate names the statement and the cause; `DB_BUSY` says who holds the
  lock and that nothing was committed (#424, #425).
- `ntnt db` (SQLite): an empty scratch also takes the target's page size,
  encoding and auto-vacuum (#425).
- `ntnt db`: an adoption plan refused because the target holds tables the history
  does not create names them, and says how to retire an application's previous
  migration ledger (#431).
- `ntnt db new` pads a new migration's ID to the width of the widest existing ID,
  or four digits in an empty directory (#431).
- `ntnt run`: a runtime error raised in an imported module names that module's
  file and line, shows its source, and lists the call sites that led there
  (#412).

## 0.6.3

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.3.md).

### Security

- `std/auth`: `require_auth()` and protected-path rules cover application handlers
  under the auth route prefix; only std/auth's own handlers there stay public. Auth
  matches the canonical path the router serves, so repeated slashes no longer
  bypass a rule.
- `std/auth`: protection rules stay in force while other workers start, restart or
  reload; while a server serves, `enable_auth()` adds rules instead of replacing them.
- Process-execution and `fetch()` network policy come from the environment that
  starts `ntnt`, captured before application code runs; `load_env` skips reserved
  policy keys with a warning.
- `fetch()` and `download()` block cloud metadata endpoints in any spelling and after
  DNS resolution, even when private or localhost addresses are allowed.
- `to_html_safe()` drops links and images whose scheme is not http, https or mailto,
  and ignores heading attributes.
- `std/email`: `lettre` 0.11.24 fixes six SMTP advisories (RUSTSEC-2026-0560 to
  RUSTSEC-2026-0565): STARTTLS response injection, SMTP command injection through
  missing dot-stuffing, delivery to a different address for quoted local parts,
  unbounded reply buffering, and two panics.
- `std/db/postgres` and the std/auth store use TLS for PostgreSQL: `sslmode`
  `verify-full`, `verify-ca`, `require` and `disable` are honoured, `prefer` and
  `allow` are rejected, and a connection string without `sslmode` uses verified TLS
  unless every host is local (loopback, a Unix socket, or a single-label name such
  as a Docker service) and it names no CA with `sslrootcert`.
- PostgreSQL TLS handshakes are bounded by `connect_timeout` (10 seconds when
  unset), and a target given only as `hostaddr=` is verified against its IP
  address.
- `std/kv`, `std/jobs` stores and the std/auth session store accept `rediss://` and
  `valkeys://` with verified TLS.
- Every Redis/Valkey connection bounds each wait for the server during the TCP
  connect, TLS handshake and setup commands (10 seconds for `std/kv` `open()`, job
  stores and the auth session store); one auth-store operation's connect no longer
  holds up the others.
- The `${...}` interpolation warning scans each string literal in one bounded pass.
- `install.ps1` verifies the release checksum before extracting and keeps the
  existing `ntnt.exe` until the new one runs; it no longer builds from source when
  the download fails, and never reuses or overwrites `.\ntnt`.

### Fixed

- `ntnt test` waits until the app's server is listening before sending requests,
  so slow-starting apps no longer fail their first requests; `--port 0` picks a free
  port.
- The Windows release's `.sha256` file ends its line with LF, so macOS
  `shasum -a 256 -c` accepts it.

## 0.6.2

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.2.md).

### Added

- `ntnt db init` declares a SQLite or PostgreSQL database and its secret names in
  `ntnt.toml` and creates `migrations/`; `ntnt db new <name>` creates the next
  numbered migration file. Neither writes secret values or overwrites a file (#348).
- `examples/database-dev`: tested local PostgreSQL (Docker Compose) and SQLite
  setups for `ntnt db`, with matching scratch databases (#345).
- `ntnt db` PostgreSQL TLS: `sslmode=verify-full` (host-store or `sslrootcert`
  trust), `verify-ca` (`sslrootcert` CA file only) and `require`, no plaintext
  fallback, and the transport bound into plans (#344).
- PostgreSQL `[databases.<name>.limits]` for `ntnt db`: configurable
  `statement_seconds` (scripts and concurrent index builds) and
  `migrator_wait_seconds`, bounded, bound into plans, with deadlines that fit
  them (#346).

### Changed

- `ntnt db` plans bind the PostgreSQL transport, so `migrate` needs a plan made by
  0.6.2: regenerate plans made by 0.6.1 (#344).
- A competing `ntnt db` migrator fails with `DB_LOCK_CONFLICT` instead of a
  statement timeout (#346).

### Fixed

- On macOS, `std/process` `run` and `start` could fail with `failed to configure
  process monitoring: No such process` when the command exited before NTNT began
  watching it. Such a child is now treated as exited (#381).

## 0.6.1

See the [versioned announcement and upgrade guidance](docs/release-notes/v0.6.1.md).

### Added

- Native WebSocket endpoints, explicit connection state, worker callbacks, shared
  broadcast sources, bounded queues, exact-Origin policy and finite lifetimes.
- Exact loaded-source snapshots and realtime startup source parity, with
  different-source restarted workers kept out of service.
- Broader PostgreSQL migration replay/catalog coverage, lock predictions and
  reporting, and guarded concurrent-index execution/reconciliation.

### Fixed

- Restore caller scope after match, invariant and `otherwise` evaluation errors;
  report integer division/remainder overflow and zero divisors without panicking.
- Count imports referenced by `otherwise` recovery blocks as used.
- Reclaim unreachable closure/environment cycles, including imported modules in
  completed tasks and local closures in persistent interpreters (#183). Escaped
  callbacks retain their lexical state until their final reachable owner releases it.
- Avoid lost worker wakeups across HTTP/callback queues; retain the full route
  prelude when reloading a route file edited in place.
- Respect static-mount path boundaries and serve async `.mjs` as JavaScript.
- Release WebSocket broadcast subscriptions before slow close teardown, report
  oversized broadcast delivery with 1009, and preserve complete finite upgrade
  refusals through proxies without disabling ordinary HTTP compression.
- Remove the final migration re-lock pass; allow already-current PostgreSQL auth
  schema startup with runtime DML privileges rather than redundant DDL.

### Native embedding

- `Value::Function::closure` now uses an Rc-compatible `Closure` release-notification
  wrapper. Native Rust constructors can convert their existing environment Rc with
  `.into()`; borrowing and Rc identity checks continue through `Deref`. NTNT source
  syntax and capture semantics are unchanged.

### Security

- Update `pulldown-cmark` to 0.13.6, fixing nested-wikilink parser denial of service
  (RUSTSEC-2026-0433).

## 0.6.0

See the [release announcement and upgrade guidance](docs/release-notes/v0.6.0.md).
The 0.5.7 version was used during development only; the previous published release
is 0.5.6.

### Added

- SQL-first `ntnt db status|plan|migrate|verify` for PostgreSQL and SQLite: immutable
  history, catalog drift, isolated replay, separately approved exact plans, named
  transition checks and committed-prefix/uncertain-commit recovery (#245).
- Explicit existing-database adoption and recognized PostgreSQL v1 history import,
  with distinct adopted/imported evidence rather than fictional applied rows.
- Native SSE through `broadcast`, `publish` and `sse`, shared across HTTP workers
  and in-process tasks, with bounded resources and explicit slow-client disconnects.
- Opt-in automatic HTTP rate limiting, per-route overrides, application-defined
  `check_limit` keys, and trusted `req.client_ip` resolution (#294).
- Optional `serve_static` extension allowlists. Configured mounts reject unlisted,
  extensionless and dotfiles, and re-check resolved symlink targets; default behavior
  is unchanged.

### Changed

- Explicit `./` and `../` imports retain their declaring-file origin through calls,
  callbacks, tasks and jobs. Bare imports remain CWD-relative (#296).
- Context-dependent builtins resolve through ordinary function bindings, including
  aliases and shadowing. Lint tracks imports that hide route functions (#293).
- Realtime listeners wait for initial worker setup before bind/readiness, with
  bounded startup failure and source-path diagnostics. Buffered-only startup is unchanged.

### Fixed

- Bound async graceful shutdown drain by the request timeout before continuing shutdown.
- Allow job enqueue from secondary HTTP-worker request handlers while retaining
  bootstrap suppression.

### Security

- Upgrade `pulldown-cmark` to 0.13.5 for RUSTSEC-2026-0414 and require the patched
  minimum. NTNT did not enable the affected wikilink option; rendering options are unchanged.

## 0.5.6

See the [complete release notes](docs/release-notes-v0.5.6.md) for upgrade guidance. TLS inspection, monitoring HTTPS probes and SMTP TLS now require a usable host/container CA store; update the NTNT binary for the security fixes, and restart after subsequent CA-only updates.

### Added

- `std/auth.totp_qr_svg(uri)` renders a validated TOTP enrollment URI as a local, deterministic QR SVG without sending enrollment secrets to an external service. The SVG remains secret-bearing; show it only during enrollment, never log or cache it (#283).
- `std/concurrent.task_stats()` returns bounded process-local task counts and estimated retained result/history bytes without exposing task contents or changing retention. Includes typed integer fields for lint and no new configuration (#267).
- Task closures passed to `spawn`, `after`, `schedule`, `parallel` and `race` can call your own NTNT functions, from the same file or imported, including helpers those functions call, recursion and mutual recursion (#186). Each function is copied into the task with the values it uses, so changes stay inside the task. Values that can't be copied still fail before the task starts, and the error now names the dependency path, e.g. `task -> outer -> call_a -> handlers`. Struct invariants are now enforced inside tasks when they read only the struct's own fields; a rule that calls a helper or reads a constant fails with a clear error when that struct is built in a task (previously tasks skipped invariants entirely).

### Security

- Updated `ctutils` to 0.4.4 and Tokio to 1.53.3 for RUSTSEC-2026-0385 (non-constant-time masks/comparisons) and RUSTSEC-2026-0386 (Unix `AsyncFd` I/O safety). Tokio's minimum is now 1.53.3 to avoid affected version lines in future resolutions. Rebuild NTNT binaries to obtain the fixes; TLS backends are unchanged.

- Updated Rust dependencies to resolve the currently reported RustSec advisories, including the older HTTP/2 and IDNA dependencies pulled in by reqwest 0.11. Migrated the DNS, JWT, and randomness adapters while retaining their NTNT APIs. JWT uses an explicit AWS-LC crypto provider; HTTP clients retain native/system TLS and the monitoring/SMTP clients retain ring-based Rust TLS. Rebuild NTNT binaries to obtain these dependency fixes.

- Updated the TLS certificate verifier to distrust compromised eMudhra intermediate keys, even when a host still trusts the issuing roots. Rebuild NTNT binaries to obtain the verifier fix for `std/net.tls_info`, `std/http.probe_fetch`, and SMTP TLS. Maintain the operating-system trust store (including container images) separately; root-only changes need a process restart, not a new binary. See the [incident advisory](https://emudhra.we-have-a-problem.com/) for platform-specific patched versions and test hosts.

### Fixed

- A function call that fails now restores its caller's state on every path (#183, part 1). Previously an error in a function body, default argument, destructured parameter, `requires`, `old()` capture or `ensures` left the interpreter in the callee's scope. A caller's `otherwise` handler could then lose its own variables (`Undefined variable`) and see the callee's.
- Each function call has its own `old()` context. Nested calls no longer wipe the caller's snapshot, so a correct `ensures result == old(x) + 1` no longer fails after a nested call. Callees no longer see the caller's snapshot.
- Task threads now have a 16 MiB stack instead of Rust's 2 MiB default. In release builds a task overflowed its stack in fewer than 200 nested calls, below the default recursion limit of 256, and the overflow aborted the whole process. Tasks now have about 950 calls of headroom, so they reach the normal "Maximum recursion depth" error. Debug builds overflow much earlier on every thread, including the main one.
- Copied task scopes are released even when evaluation panics, so a failed helper task cannot keep channel senders alive through its copied closure cycles. Dependency-path storage is linear in the captured names; full paths are formatted only for rejected captures.

### Changed

- `tls_info`, HTTPS `probe_fetch`, and SMTP TLS now use host CA roots instead of roots compiled into NTNT. No bundled fallback remains. Install/maintain the host or container CA store and restart NTNT after CA updates; root-only changes no longer require a new NTNT binary. Rustls/ring, hostname checking, and compromised-key protection are retained. Explicit `SSL_CERT_FILE` / `SSL_CERT_DIR` overrides are supported for these Rustls clients.
- A failing function's `defer` statements run when that function exits, in its own scope, before the caller's `otherwise` handler. Previously they ran later, in the wrong scope, or not at all. This includes errors that escape to the top level.
- `old()` read in a callee's defaults or `requires` now refers to the callee's own values, not the caller's snapshot. A caller reading `old(x)` in its body after a nested call now sees its real starting value.

## 0.5.5

See the [complete release notes](docs/release-notes-v0.5.5.md) for upgrade guidance. The Redis job backend now requires Redis 7.0+ or Valkey 7.2+, and workers sharing a queue must be upgraded together.

### Added

- `int_or(value, fallback)`: integer conversion that returns a fallback instead of a `Result`.
- Optional start deadlines for `ping`, `snmp_get` and `dns_lookup`, and a bounded monitoring `std/http.probe_fetch`. See [probe start deadlines](docs/probe-start-deadlines.md).
- Linux ARMv7 hard-float release archives; the Unix installer accepts `--version` / `NTNT_VERSION`.
- IAL `header {name} exists` and `header {name} equals {value}` resolve and execute in intent checks.
- Several `ntnt worker` processes can now share one project and worker group on a machine. Each process takes its own numbered control endpoint, and `ntnt workers` commands reach every live process in the group. `scale` applies per process, and `status` prints one table per process. An explicit `--control-socket` path is still single-owner. See [worker control](docs/worker-control.md#several-processes-in-one-group).

### Changed

- **Breaking:** the Redis job backend now requires Redis 7.0+ or Valkey 7.2+. Job state changes commit through one Lua script that re-checks the values it read and the credential's permission for every write before writing anything. Workers refuse to start on an older server. Redis credentials need EVAL, EVALSHA and SCRIPT; WATCH, MULTI and EXEC are no longer used. Stop all workers and upgrade them together.
- Redis job throughput: each state change is one read round trip plus one commit, and claims read 32 ready-index entries instead of 256.

### Fixed

- OAuth logins through the built-in auth routes in server mode no longer return 404 on the provider callback. Server mode registers the routes `std/auth` lists, under `route_prefix`; `/auth/health` works, and unknown providers return 404 instead of 500.
- Every `enable_auth` call form accepts the same options. Local-only auth (no OAuth provider), the preset form, and keys such as `cookie_same_site` and `route_prefix` work with one or two arguments.
- Windows DNS lookups retry once on an OS-assigned UDP port when Windows refuses the resolver's random port.
- The Unix-socket secrets provider reads a complete response from an agent that already closed the connection (macOS).
- Parse errors at string literals report the opening quote's column and show the literal as written.
- Redis workers no longer scan every pending key per claim, and scale across processes instead of slowing down.
- A job's lease keeper now retries a renewal that hit momentary store contention after 25ms instead of waiting a full renewal interval (a third of the lease). Before, a few unlucky collisions in a row could let a running job's lease expire.
- SQLite job state changes (claim, renew, recovery) no longer fail with a generic `job state storage operation failed` when another worker slot or lease keeper briefly holds the store, or another connection holds the write lock. These are now reported as retryable contention (`local_busy` / `busy`), which job recovery already retries.
- On macOS, a `std/process` run that timed out could fail with `failed to clean up process descendants: failed to inspect macOS process <pid>` instead of returning a timed-out result. A process that is partway through exiting can briefly be impossible to inspect; the check now retries for up to 250ms before failing.

## 0.5.4

See the [complete release notes](docs/release-notes-v0.5.4.md) for compatibility changes, storage requirements, and coordinated worker-upgrade guidance.

### Added

- Crash-recoverable durable job claims, renewable fenced execution leases, and inspectable `outcome_unknown` states. Only provably unstarted work is automatically requeued; general reconciliation remains follow-up work.
- Terminal job-history expiry through KV TTL: 30 days for completed/cancelled records and 90 days for dead/failed/expired records by default. No cleanup jobs or legacy-history backfill.
- Bounded process-local task-result/history retention and structured-concurrency cleanup.
- Owner-local persistent ICMP probe handles through `ping_open`, `ping_probe`, and `ping_close`.
- Native binary crypto, owned filesystem/temp resources, atomic file publication, monotonic timing, bounded TCP listeners/readers, and HTTP listener fixture options.
- SQLite transaction-mode and busy-timeout options.

### Fixed

- PostgreSQL temporal String parameter encoding and bounded shared-pool lifecycle.
- HTTP worker task capabilities, pre-spawn rejection of nested opaque captures, worker control-socket ownership/state preservation, and finite persistent ICMP receive deadlines.
- Partial job-worker scale-up publication and state-persistence acknowledgement recovery without re-executing job bodies.

### Compatibility

- Safe HTTP redirects are now followed by default. Use `redirect: "manual"` for terminal 3xx behavior; see the [fetch migration guide](docs/migration-v0.5.4-fetch.md).
- Magic-link response padding now defaults to zero; set `generic_response_floor_ms: 1200` to retain the previous floor.
- Job workers require Redis 6.2+ or compatible Valkey for the Redis backend. Upgrade writers/workers sharing each queue together; mixed old/new claim protocols are unsupported. Recovery requires durable, non-evicting storage and does not provide universal exactly-once execution.
- Shared PostgreSQL pools default to a process-local cap of 32; `NTNT_POSTGRES_MAX_SHARED_POOLS` configures the positive bound before first connect.
- `NTNT_TASK_REMOVAL_TTL` now controls compact task-history age and defaults to 86400 seconds. Task handles are not permanent history records.

## 0.5.3

The next published release after v0.5.1; v0.5.2 was an unpublished development version. This entry includes that work. See the [complete release notes](docs/release-notes/v0.5.3.md) for upgrade guidance, capability boundaries, and known limitations.

### Security

- HTTP requests no longer follow redirects by default. Explicit `follow_redirects: true` opts into bounded manual following with per-hop target validation/DNS pinning, credential isolation, downgrade rejection, and conservative body replay rules; `max_redirects` defaults to 5 (1–10). Opaque Secret-bearing requests cannot opt in.
- SSRF-protected HTTP connections use the validated DNS addresses and bypass system proxies to prevent rebinding and proxy-side re-resolution.

### Added

- Native `.intent` tests invoke ordinary `.tnt` functions through glossary `call:` / `source:` bindings without a paired server, with typed results and fail-closed native assertion observation.
- Native CLI test cases run in supervised isolated processes with deadlines and cleanup; this milestone is synchronous and is not a security sandbox or project-wide runner.
- Explicitly imported, capability-gated `std/netmon` supports bounded SNMPv2c numeric GET and GETNEXT subtree walks with opaque community secrets and strict protocol/resource validation.

- Added `std/markdown.parse_blocks` for semantic Markdown blocks with exact UTF-8 byte ranges and source slices.
- Extended `std/http.download` with fetch-compatible request maps, streaming binary writes, safe file options, and atomic promotion.
- Added capability-gated `std/process` APIs for bounded commands and supervised long-running child processes.

### Compatibility

- The legacy `download(url, path)` form still creates parent directories, overwrites an existing destination, and preserves Unix regular-file permissions.
- Process execution is disabled unless `NTNT_PROCESS_ENABLE=1`; `NTNT_PROCESS_ALLOW` can restrict execution to canonical executable paths.
- Active `run` and `start` commands are reaped on runtime shutdown and direct CLI exits, started processes enforce deadlines and capture limits without caller polling, detached descendants cannot hold capture finalization open indefinitely, and completed-result retention is bounded to 64 handles and 64 MiB; Unix launches supervise descendant process groups, while Windows rejects implicit `.bat`/`.cmd` shell execution.
- Unix process-group cleanup now signals descendants before reaping the exited group leader, preventing a reused PID from redirecting cleanup to an unrelated group. Windows capture now uses cancellable overlapped reads so zero buffered bytes cannot hide pipe EOF.
