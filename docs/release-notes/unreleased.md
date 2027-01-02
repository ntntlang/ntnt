# Unreleased

## PostgreSQL: unreadable columns now fail the query

`query` and `query_one` used to return `()` for a column NTNT could not read. They now return `Err` naming the column and its PostgreSQL type, without the field data or partial results. SQL `NULL` comes back as `None` even for unsupported types. This includes SQL `NULL` from a `void` function; only non-NULL `void` results still return `()`. After a type rename the driver may report the old name, so the error includes the PostgreSQL type OID.

If you used `SELECT *` and ignored those fields, select only the columns you need. To read a multidimensional array as text, use `SELECT cells::text AS cells FROM grids`. Supported one-dimensional lists still preserve `NULL` elements.

**Do not retry a write just because its `RETURNING` column failed to decode.** PostgreSQL already ran the statement. Use an explicit transaction and roll it back on error if the write depends on reading the result. Going back to 0.6.13 restores the silent placeholder; it does not undo writes.

## OAuth sign-in transition

**Do not deploy this intermediate build to applications that need browser SSO.** Request-aware starts still build a provider redirect, including for a registered HTTP localhost callback in development. The callback now follows the failure path without exchanging the code, accepting an old ticket, issuing a cookie or creating a session. A bound attempt can preserve a safe requested page on a local failure redirect.

- `oauth_start`, `oauth_exchange` and `create_session_from_oauth` remain importable but return `Err`. Remove those calls. Do not substitute an application-created session from unverified provider data.
- `oauth_refresh` returns `Err`. Session reads no longer redeem a stored refresh token on expiry. Local sign-in, session rotation and ordinary sliding expiry remain available. This change does not migrate or revoke existing sessions.
- OAuth attempts now use only the configured store. SQLite and PostgreSQL no longer fall back to process memory for these records. An unconfirmed write or consume returns HTTP 503, not a redirect.
- Test applications that require provider sign-in again when verified callbacks are available. Do not run mixed versions against the same session store during the transition.

## OAuth provider requests

Use the final HTTPS URLs for discovery, code exchange, refresh, UserInfo, client credentials and token introspection. NTNT connects directly to checked addresses, without proxy settings, redirects or automatic request retries. Endpoints must not contain credentials or fragments. Private-network destinations are not enabled by the general `fetch` opt-outs. For local tests only, start the process with `APP_ENV=development` and use `http://localhost` or a loopback IP. Production mode or a host policy blocking that destination still prevents plaintext requests.

The request budget is 15 seconds including DNS. Responses must be successful JSON objects no larger than 1 MiB (or `NTNT_MAX_RESPONSE_SIZE` if lower). Handle `Err` rather than parsing provider text from diagnostics. A timeout does not mean an authorization code or refresh token can be used again.

Runtime errors in the CLI and on development error pages now quote at most the reported line, not the lines around it. OAuth calls can suppress that line too. Keep credentials out of source code.

## Faster Intent checks

`ntnt intent check` and `ntnt intent lint` now compile the standard vocabulary and the patterns for `$name` and `{name}` placeholders once per process. Each file still uses its own glossary. No test results are cached.

To rerun one HTTP scenario while editing, use `ntnt intent check server.intent --port 0 --case 'Check server health'` with the exact name from your file. Omit `--case` to run the full file.

## PostgreSQL versions

Use PostgreSQL 17 or 18 for new deployments. CI no longer tests PostgreSQL 16. If you run 16, `ntnt db` still accepts it while you upgrade, and NTNT adds no version check to application connections.

Upgrading NTNT does not upgrade PostgreSQL. Use `pg_upgrade` or restore a verified backup into a fresh cluster. Do not just change the image tag on an existing data volume. See the [Docker volume guidance](../DEPLOYMENT_GUIDE.md#postgresql-recommended-for-production) for PostgreSQL 18.

## Template output

`{{value}}` and `{{{value}}}` now leave `None` blank instead of printing `none`. If the old text mattered, write `{{value | default("none")}}`. The `json` filter still emits `null` for `None`. `Some` and `Ok` pass their contents to filters and loops, so `Some(false)` displays `false`, `Ok(0)` displays `0`, and `Some([1, 2])` iterates twice. A missing collection (`None`) uses `{{#empty}}`.

A template slot no longer prints the contents of an `Err`. Handle the result before passing it to a page. Strict mode stops rendering; warn mode logs the failure and inserts a comment once per failing slot per evaluation or request; forgiving mode leaves the slot blank. Raw output and the `safe` filter do not bypass this check. The check applies to values, not text you already formatted. `print`, ordinary string interpolation and `std/json` are unchanged.

The `number` filter formats integers without rounding them through floating point. Decimal precision outside 0–65535 now produces a template error rather than a formatting panic.

## Early returns inside expressions

`?` is documented to return an `Err` or `None` from the function. That only worked when it was the whole value, as in `let price = load(text)?`. Inside anything larger, the function carried on and used the error as data:

- `save(load(text)?)` called `save` with the error.
- **`if allowed(user)? { ... }` ran the block when `allowed` returned an `Err`.** A contract such as `requires allowed(user)?` passed.
- `return`, `break` and `continue` in a block or `match` inside an expression did the same. `let x = if skip { continue } else { i }` stored `<continue>` in `x`.

Now they leave at once, wherever they are written. Nothing later in the expression runs, including other arguments and the call itself. `defer` still runs.

**Check your code for a `?` inside a larger expression, above all in an `if` that guards something.** Code after it that used to run with a bad value no longer runs.

Two related changes keep a failure from passing for success:

- **Middleware that returns an `Err` or `None` now refuses the request with a 403,** and the log says so. Before, the request went on to the handler, so `let user = find_user(req)?` in middleware let everyone in when it failed. To let a request through, return the request or nothing.
- A program that stops early at the top level on an `Err` or `None`, as in `listen(int(port)?)`, reports it and exits with status 1. Before, `let port = int(text)?` ended the program silently with status 0.

A contract clause or a template slot isn't part of a function's body. There, `?` gives the `Err` or `None` itself, so a contract fails and a template condition is false.

## HTTP responses

A handler's answer could be sent as something else, with nothing in the log. `"status": Some(404)` went out as 200, a body that wasn't a String was blank, and a header such as `"retry-after": 5` was left out.

Now:

- `Some` and `Ok` send the value inside, in the status, the body and headers.
- A number or Boolean in a header or body is sent as text.
- `None` or `()` leaves out that header, or sends an empty body. So `"x-id": req.headers["x-id"]` still works when the request has no such header.
- Anything else is an error: a status that isn't a whole number from 100 to 999, or an `Err`, map, list or Secret where text belongs. A header can still be a list of values. The visitor gets a 500, and the log names the part and its type. It shows a status number that is out of range, but no other value. If you use `on_error`, it handles this like any other error in a handler.
- A header with a line break or an invalid name is still left out, but now the log says so.

**Before you upgrade,** look for handlers that return data as the response, such as `map { "status": "ok" }`. That was an empty page with status 200 and is now a 500. Use `json(...)` for data.

## Links and joined text

`build_query`, `join` and `concat` (with a list) wrote `None` as the word `none`, and an `Err` as `error: ` and its message. A visitor could see either one.

- `build_query` leaves out a parameter that is `None`. `join` and `concat` treat `None` as an empty string, so `join(["a", None, "b"], ",")` is `a,,b`.
- An `Err` stops with an error that doesn't show its message. Handle it first, or give it a default: `value ?? ""`.
- `Some` and `Ok` still give the value inside.

If another system relied on `q=none`, pass the text yourself: `value ?? "none"`. `print` and `"#{value}"` are unchanged.

## HTTP workers and reloads

A route registered while NTNT works out the arguments of `listen()`, such as `listen(port())` where `port()` calls `get()`, now exists in every HTTP worker. Before, only the main worker had it, so the same address could answer 200 or 404.

When setup runs again, for another worker or a reload during development:

- It evaluates the arguments of `listen()`. If they fail, setup fails, as it does for code before `listen()`. Do work that only the main worker can do, such as opening a socket, somewhere else.
- It stops at the listener that is serving. Code after `listen()` no longer runs there. Register routes before `listen()`. The main worker had a route registered after it only once a development reload had run.
- A listener that failed in the main worker fails there too, so an app that falls back to another port gets the same routes in every worker. After such a failure, `sleep` and `sleep_ms` return at once, so an app that waited for a busy port does not wait again.

## KV store addresses

`open()` in `std/kv` returned a map that included the store's full address. Printing it, logging it or turning it into JSON showed any Redis or Valkey password in that address. NTNT now keeps the address to itself, and the returned map only identifies the open store. PostgreSQL connections already worked this way.

If you have printed or logged an open Redis or Valkey store, check where that output went, and change the password if anyone else could read it. Code that reads `_url` from a store has to keep its own copy of the address.

## Task cleanup

Previously, if both `app/report` and `report` existed when you ran `ntnt run app/main.tnt`, a task calling `remove("report")` twice could delete both. Now the second call returns `Err`. The same rule applies to `remove_dir` and `remove_dir_all`, even on the first call if only the working-directory entry exists.

Tasks also reject empty removal paths and partially qualified Windows paths such as `C:report` or `\report`. If the script directory contains the replacement character (U+FFFD), a task rejects relative removals because that spelling could come from a lossy conversion. This includes a literal U+FFFD in the directory name. Pass a fully qualified absolute path to name the target explicitly.

Rolling back restores the fallback.

## Relative file paths

Every `std/fs` function now starts a relative path in the folder of the script you run. These used the folder you started NTNT from instead: `write_bytes`, `write_file_atomic`, `write_file_exclusive`, `mkdir_private`, `sync_file`, `sync_dir`, `file_permissions`, `chmod`, `chown`, `access`, `lstat`, `read_link`, `symlink`, `file_stat`, and the `parent` option of `temp_file` and `temp_dir`. So with `ntnt run app/main.tnt`, `read_bytes("data.bin")` didn't find the file that `write_bytes("data.bin", ...)` had just saved.

**Nothing changes if you start the app from its own folder,** or if you pass absolute paths. Otherwise, before you upgrade:

- Look for relative paths passed to these functions. The app will look for those files beside the script, and NTNT doesn't move existing files. Move them, or pass an absolute path.
- A command-line tool that takes a path from its user should add `cwd()` from `std/env` to a relative one, as it already had to for `write_file`.

`save_upload`, `load_env` and SQLite's `connect` still start in the working directory.

## Changing items of maps and lists

`m[key] = value`, `list[i] = value` and nested writes such as `state["players"][i]["x"] = v` change the item where it is. Each one used to copy the whole map or list, so grouping, totalling or importing many rows slowed down as the collection grew. Reading a key that isn't in the map, as in `m[key] = (m[key] ?? 0) + 1`, no longer copies it either.

Results are the same, with one exception. If the index calls a function that changes the same map or list, as in `m[next_key()] = value`, NTNT now keeps that function's change. It used to be lost. So the write fails if the function removed the item or its list.

Reading with a function call in the index, such as `m[lower(name)]`, still copies. In a busy loop, put the key in a variable first.

## Importing types

You can now import a struct, enum or type alias from another file by name. Before, `import { User } from "./user.tnt"` failed with `'User' is not exported`, even when the file said `export struct User`.

- `ntnt lint` checks the fields of a struct you import, including one declared with `export`.
- Lint reports an error for an import of a name the other file doesn't have. That import already failed when it ran. Lint says nothing if it can't be sure, for example when the other file has an `import *`.
- A type can't be renamed with `as`.
- A type used only in an annotation no longer counts as an unused import.

Types that you use without importing them keep working.

## Lint checks exported functions and variables

`ntnt lint` skipped the type checks for anything declared with `export fn`, `pub fn` or `export let`, and for the code that uses it. It now checks them like any other declaration. A function is also checked where another file imports it. Listing a name in `export { ... }` already worked.

**Lint may report problems that were there before.** With `NTNT_LINT_MODE=strict` (or the older `NTNT_STRICT`), a type error stops the program, so run `ntnt lint` before you upgrade. In our own applications this found one kind of real bug: `let text = read_file(path) otherwise { "" }`. The `otherwise` block of a `let` must leave with `return`, `break` or `continue`, so this stops with an error when the read fails. Use `read_file(path) ?? ""` for a fallback value.

Lint also stops reporting some code that works, exported or not:

- It reported a value it couldn't know the type of, such as `failure(code)["code"]` where `failure` returns `map { "ok": false, "code": code }`.
- It reported a value from a map that holds several types, such as `user["name"]` or `user.name` in `map { "name": "Ada", "age": 36 }`. Lint no longer guesses the type. A map whose values all have one type is checked as before.
- It rejected a plain value for a parameter that defaults to `None`.
- It reported `a ?? b ?? "default"` as possibly `None`.
- It rejected correct uses of a variable imported from another file, such as `let total: Int = count`. Lint now treats the type of an imported variable as unknown.

## Lint and None checks

Checking for `None` doesn't take the value out of `Some`, but lint acted as if it did:

```ntnt
let size = get_env("SIZE")
if size != None { print(size * 2) }   // stops with an error, and lint said nothing
```

Lint now warns about arithmetic (`+`, `-`, `*`, `/`, `%`) and ordering (`<`, `>`, `<=`, `>=`) on a value it knows is an Option or a Result, with or without a check. Use `unwrap(size)` after the check, `size ?? fallback` or `match`. These are warnings, so they don't stop a program in strict mode.

It also stops reporting correct code. After `if x != None { ... }`, `let copy: Int? = x` was an error.

See the [0.6.13 release notes](v0.6.13.md).
