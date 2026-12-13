# Unreleased

Return `send_file(path, options?)` from a handler to stream a file from disk with single byte ranges, HEAD, Last-Modified and weak ETag revalidation on Unix. Downloads default to private caching and are never gzipped. File errors use `private, no-store` (#526).

HTTP routes can set their own `max_body` and stream binary requests to a private temporary file with `body: "file"`. Read the path, byte count and SHA-256 from `req.body_file` and use `rename()` to keep the upload (#526).

`ntnt test` now exercises the same HTTP stack as `ntnt run`, with one interpreter worker and a loopback listener. In `ntnt test`, oversized requests now return 413 instead of a generic 500, and an unhandled `requires` failure returns 500 rather than 400. Both match the existing live server. Tests now use explicit static paths such as `/assets/index.html` instead of assuming a directory index, and `req.id` is server-generated; read the inbound `x-request-id` from `req.headers`. Rate limiting applies when enabled. Buffered requests decode HTTP framing and fail on truncated responses. Live streams and upgrades still require `ntnt run`. Rust embedders using the removed `tiny_http` adapters should use the async bridge or the test harness (#304).

`ntnt lint` now flags invalid literal `enable_auth` options, presets and provider configurations at their source. Local-only `[]` remains valid. Computed values still go through the runtime checks (#225).

Run `ntnt intent check examples/session_journey/server.intent --case "Send a message"` to try a cookie-backed session from login through logout. The example captures CSRF fields, checks redirects without following them, then reads a new message back by ID. Each `Journey:` starts a separate local app with its own temporary SQLite path. Keep ordinary HTTP tests in a separate file: checks refuse to start an ordinary app from a journey file. Native tests and glossary tables can share the file. Use trusted fixtures only; this is not an application sandbox (#226).

A failing native `ntnt intent check` now reports the scenario line, what failed and a focused rerun command when one name selects the case. JSON exposes `native_failures` and argument arrays. Native CLI reports omit raw call bindings, row values, and arbitrary expected/actual payloads. Rerunning selects a case in your checkout, not a saved environment (#436).

Set response defaults once before starting the server, for example `response_headers(map { "X-Robots-Tag": "noindex" })` on staging. Explicit response headers win. Restart the listener to apply changes (#499).

Assemble large files with `copy(from, to, map { "append": true })`, inspect a byte range with `read_bytes`, and hash files with `sha256_file`. `download` returns the SHA-256 of the saved bytes. The new file forms inherit the spawning script’s directory in tasks; legacy calls retain their existing base. `fetch` streams `body_file` with its length and refuses redirects that would resend it (#526).

Use `close(store)` before replacing a cached `std/kv` connection, or `with_store(url, callback)` for temporary work. Existing handles stay open until explicitly closed. Closing one copy invalidates all copies without retrying an operation (#320).

If the host sets `NTNT_ENV=production` but an app loads a `.env` that sets `NTNT_ENV=development`, `load_env` now writes one warning to stderr naming both values. The file still takes precedence. Hosts that leave `NTNT_ENV` unset, or set it to the same value as the file, stay quiet (#409).

Routes declared in a `server { }` block now reach their handlers under `ntnt test` and on secondary HTTP workers. Editing the application source in development rebuilds the block on the existing listener (#397).

Workers no longer report a brief job-store lock conflict as a failure. After two seconds of contention, a throttled warning shows which operation is retrying, the band, the storage label and retry count. Storage failures still log immediately under the existing throttle. Retry timing is unchanged (#415).

`ntnt db` now describes `intent_ids` limits in UTF-8 bytes, distinguishes oversized sidecars from SQL files, and no longer suggests truncated target names. The validation rules are unchanged (#449).

In multi-database projects `ntnt db new` suggests separate review files per database. When migration IDs are exhausted the diagnostic no longer suggests a higher ID, and refused flag combinations no longer read unrelated `--against` files (#449).

PostgreSQL migration refusals now show the same first 100 protected targets in the message and the object list, with the total when truncated (#449).

See [NTNT v0.6.7](v0.6.7.md) for the release announcement and upgrade guidance.
