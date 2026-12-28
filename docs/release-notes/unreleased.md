# Unreleased

## Intent Studio is removed

`ntnt intent studio`, the browser view of an intent file, is gone. Your `.intent` files need no changes. Use `ntnt intent check` to run them, and `ntnt intent lint` to check one without starting the app.

## Route defaults

`req.path` now has repeated slashes collapsed, so middleware and handlers read the same path the router matches: `//api///items` arrives as `/api/items`. A trailing slash is kept, and `req.url` still holds the request target as sent. Code that needs the unmodified path should read `req.url`.

## Exact pages and hidden routes

**Change in `routes/`:** a file with fixed text now answers before one with a parameter. With `routes/blog/[slug].tnt` and `routes/blog/about.tnt`, `/blog/about` used to go to `[slug].tnt`, and nothing said so. It now goes to `about.tnt`. Where several files match, the leftmost difference decides: `teams/mine/[tab].tnt` comes before `teams/[id]/edit.tnt`.

If you handled such a name inside the parameter file, the separate file now answers instead. Check that it does what you want, including its sign-in check, or delete it.

Routes registered with `get()`, `post()` and the others still answer in the order you write them, before any file route registered later. The server now logs a warning at startup for each route that can never answer because of that. It also reports one hidden by a typed parameter: `/items/{id: Int}` refuses `/items/new` with a 400. Register the fixed route first.

## Your own 404 page

An address that matched nothing always got NTNT's built-in 404 page. `on_not_found` lets the app send its own:

```ntnt
import { response } from "std/http/server"

on_not_found(fn(req) {
    return response(404, map { "content-type": "text/html; charset=utf-8" },
        template("views/not-found.html", map { "path": req.path }))
})
```

- It runs only when no route and no static file matches. A 404 your own route returns is left alone.
- The response is sent as you return it, so set the 404 status yourself.
- If the handler fails, the server logs the error and sends the built-in page.
- Middleware does not run first, except for a missing file in a protected static folder.
- The handler also runs for bots looking for other software, so keep it light. These requests count toward the rate limit, if you use it.

Without `on_not_found`, nothing changes.

## Middleware for static folders

Middleware does not run for files served by `serve_static`, so a sign-in check on `/members` never covered a folder mounted there. You can now turn it on for a folder:

```ntnt
serve_static("/members", "./members", map { "middleware": true })
```

Existing apps keep working as they did, and their folders stay public until you add the option. If middleware checks a path that `serve_static` also covers, add it there.

- Middleware runs for every name under the prefix, whether or not the file exists, so a refusal doesn't reveal which files do. Public folders answer under it only with a longer prefix of their own, such as `/members/images`.
- Files are sent with `Cache-Control: private, no-cache`, so a shared cache can't pass one visitor's file to another. Like `send_file()`, they are not compressed.
- A file is served only under its real name, because middleware decides by `req.path`. Symbolic links to other files answer 404.
- A public folder doesn't serve files from a protected folder inside it.
- If you protect a folder that was public, purge it from your CDN once every server runs the new version of your app. NTNT told caches to keep public images and fonts for a year, and an earlier purge could let them store the public copy again.
- Each request takes an interpreter worker while middleware runs, and counts toward the rate limit if you use it. Leave the option off for public images, styles and scripts.

## Restarted workers

A production server runs several workers. If one crashed after the app's files had changed on disk, it restarted with the new code while the others kept running the old. Requests could then get different behavior, including different access checks, depending on the worker.

A production worker now starts only with the code the server started with. Otherwise it stays out of service, the log names the changed file, and the other workers keep serving. Restart the server to run the new code, as before. Files that a handler imports later are not compared. Apps that use WebSockets or server-sent events already worked this way.

Deployments that build an image or restart the server after changing files are not affected. Development is unchanged.

## Results in conditions

Every `Result` used to count as yes in a condition, even an error or `Ok(false)`. So `if !verify_password(password, hash) { return None }` never returned. `Err(...)` and `Ok(false)` now count as no:

- This covers `if`, `while`, `!`, `&&`, `||`, match guards, `assert`, contracts, template conditions and functions such as `filter` and `any`.
- The server logs an error that counted as no, with its file and line, in all of these except `assert` and contracts. Each condition logs at most once a minute.
- `Ok` around another `Result` counts as that one does. `Ok` around any other value still counts as yes, and nothing changes for values that aren't a `Result`.
- `ntnt lint` now reports a `Result` used with `if`, `while`, `!`, `&&` or `||`, and knows what `verify_password` and `hash_password` return.

Strict mode still refuses a `Result` in `if`, `while`, `!`, `&&` and `||`. **If your app checks a `Result` this way, unwrap it**, so that you decide what an error means:

```ntnt
let ok = verify_password(password, hash) otherwise { return None }
if !ok { return None }
```

## Sign-in

- **One browser per OAuth sign-in.** The last step of a sign-in with Google or another provider worked in any browser, so someone could send you theirs and leave you signed in to their account. It now works only where it started. The visitor needs cookies, as they did for the session. If `SITE_URL` is set and they start on another address, such as `www`, they move to the site's own address first. Sign-ins under way during the upgrade still finish.
- **Magic links** can no longer be confirmed by a form on another site.
- **TOTP codes work once.** `verify_local_totp` refuses a code that was already used, or an older one. Signing in twice within 30 seconds needs a new code. `verify_totp`, which takes the secret itself, can't remember codes and hasn't changed.
- **Ending all sessions.** `logout_all` and `revoke_sessions` now also end sessions of a local user that were made with another `provider` name, and `user_sessions` lists them.
- **Groups and claims.** Signing in again with an empty `claims` or `data` map now clears the old ones. Leave both out to keep them.
- **Email sign-in limits** use `req.client_ip`, so with `NTNT_TRUSTED_PROXIES` set, one visitor no longer uses up the limit for everyone behind the proxy. `trusted_client_ip_header` still comes first.
- **Passwords** for local users can be at most 72 bytes, because the rest was never checked. Longer ones already in use keep working.
- Old sign-in attempts are cleared from SQLite and PostgreSQL as new ones start.

**Check your own code** if it started from the guide:

- After `consume_password_reset` or `set_local_password`, send the user to your login page instead of signing them in, so a second factor is still asked for.
- Offer TOTP setup only when `user["provider"] == "local"`. Another provider's email address may be unverified.
- `validate_csrf` returns `true` or a response map, and a map counts as yes. `if !validate_csrf(req)` never refuses anything, and `ntnt lint` now reports it. Use `if typeof(result) == "Map" { return result }`, or `verify_csrf`.

## CSRF tokens for a session

A token from `csrf_generate()` in `std/crypto` worked for any visitor until the server restarted. Pass something only this visitor has, such as a session ID, and the token works only for them, for one day or the `max_age` you choose:

```ntnt
let csrf = csrf_generate(session_id)
// On submit:
if !csrf_validate(form["token"], form["hash"], session_id, 3600) {
    return html("This form expired. Reload the page and try again.", 403)
}
```

Calls without a session work as before. Apps that use `std/auth` already have session tokens through `csrf_field` and `verify_csrf`.

## Crashes from odd input

A few functions ended the whole server when an argument had the right type but an impossible value, for example a width or a date format taken from a request. They now return an ordinary error:

- `repeat`, `pad_left`, `pad_right` and `center` refuse to build more than 100MB of text. A negative width leaves the text unchanged.
- `format`, `format_in` and `format_timestamp` name a date format they can't read.
- `random_range` returns the number when both bounds are equal, as documented, and refuses infinite bounds.
- `with_extension` refuses an extension that contains a path separator.

If a crash like this happens in the server's main worker, only that request fails, with a 500. Before, it ended the process. The server logs the request that caused it.

## Whole numbers that don't fit

An Int holds whole numbers up to 9,223,372,036,854,775,807. A larger result used to wrap around to an unrelated number. `+`, `-`, `*`, `pow()`, `abs()` and negation now stop with an error such as `Integer overflow in addition`, as division already did. If you want an approximate result, use Floats.

A list of Ints sent to PostgreSQL was cut to 32 bits, and items that weren't Ints were dropped. Now:

- `BIGINT[]` parameters work with any Int.
- A number too large for an `INTEGER[]` or `SMALLINT[]` is an error.
- A list that starts with an Int and holds anything else is an error.

## Hidden files

`serve_static` folders no longer serve files or folders whose name starts with a dot, such as `.env` or `.git/config`. They answer 404, like a file that isn't there. `.well-known` is still served, because other services look for files in it.

## Internal addresses

`fetch()` blocks internal addresses unless you allow them. It now also blocks:

- `100.64.0.0/10`, which Tailscale and some internet providers use for internal addresses, and other reserved ranges.
- IPv6 forms that carry an internal IPv4 address.
- This machine at `0.0.0.0`, `::` and `::ffff:127.0.0.1`. With `NTNT_ALLOW_PRIVATE_IPS=true` these got through even where `localhost` was blocked.

**If your app calls a Tailscale address** with `fetch()`, set `NTNT_ALLOW_PRIVATE_IPS=true`. Probes in `std/net` and `std/netmon` apply the same ranges and need `NTNT_NET_ALLOW_PRIVATE=1` and `allow_private: true`.

## Busy servers and workers

- **Requests nobody waits for.** When all workers are busy, requests wait in line. One whose visitor left, or that already timed out, still ran when its turn came. Now it is skipped, so the server catches up sooner. A request that has started always finishes.
- **Jobs over a limit.** A worker that picked up a job over its `rate` slept until the next window, up to an hour, and took no other jobs. Now the job goes back in the queue with a later start time and the worker takes the next one. `concurrency` works the same way. Waiting jobs of one type are spread out at the allowed rate, so a later job can sometimes run first. `scheduled_at` shows the new time, and `job.rate_limited` reports it in `retry_after_secs`.
- **Deep recursion.** Request workers after the first, and job workers, had too little stack to reach the recursion limit of 256 calls. A deeply nested value could end the whole process. Now it is an error in that one request or job, as it already was in tasks.

There is nothing to set.

## Live updates and stored data

**Event streams**
- A few clients that stopped reading could use up the memory for events, and `publish` then failed for everyone. Their connections are now closed to make room.
- `sse()` takes `max_lifetime_ms`. Access is checked only when a stream opens, so set this for private events. The browser reconnects by itself and goes through sign-in again. Without it, streams stay open as before.

**WebSockets**
- When all 64 places for callbacks were taken, the next message closed its connection with 1013. It now waits its turn, so one visitor with many sockets can't disconnect the others.

**HTTP/2**
- Cookies sent in several fields all reach your code, and `req.headers["host"]` is set.

**`std/kv`**
- `list(kv, prefix)` returns only keys that start with exactly that text. `%` and `_` on SQLite, and `*`, `?` and `[` on Redis, used to match anything, and SQLite ignored case.
- On Redis and Valkey, text that looks like NTNT's own stored format stays text. Keys can't end in `:__type`, which NTNT once used to mark a value's type.

**Also**
- `check_limit` keeps each rate's keys apart, so a daily limit filled with made-up keys doesn't affect your sign-in limit.
- A channel message that arrives after its receiver is gone is freed.
- `ntnt jobs inspect` shows control characters in job data as text.

## Intent checks

- `Constraint:` blocks were never checked, and without a `---` their lines joined the scenario above them. They now apply to every HTTP scenario in the features they list. One that can't be checked fails `intent lint` and `intent check`.
- `status 2xx`, `4xx` and `5xx` accept any code in their range. They used to accept only 200, 400 and 500. `status 3xx` is new.
- Every built-in term in the reference now works in a `→` line, except the command-line ones. Until now `body is not empty`, `body matches`, `response is valid JSON`, `response time <`, `starts with`, `ends with`, `does not contain`, `is lowercase`, `is non-empty`, `is at least`, `is at most`, `length is at most`, `code passes lint` and a few others were refused as unknown.
- The reference now says that `.intent` files can't run commands or read files.

A constraint that never ran may now fail. Fix the page or the rule.

## Tasks

- `parallel()` returns as soon as any task fails, and cancels the rest. It used to notice a failure only after every task before it in the list had finished. If several fail, you now get the first in time.
- `race()` returns its winner a few milliseconds sooner.
- In `spawn`, `after`, `schedule`, `parallel` and `race`, a relative path in `read_file`, `template()` and the other file functions now starts from the script's folder, as it does everywhere else. It used to start from the folder the process was started in.

Nothing changes if you start the app from its own folder, as most do. Otherwise, a file found only in the old place is still used, with a warning. If both places have it, the task now uses the one beside the script, also with a warning.

## Speed

- A partial without its own data, `{{> nav}}`, used to copy every value the page could see, including whole lists in `lib/`. It now reads them in place. An assignment inside such a partial still doesn't change the page's variables.
- `items[i]`, `row["name"]` and `page.title` used to copy the whole list or map to read one value. They now copy only that value.

In our test app with 2,000 records in `lib/` and one worker, compared with 0.6.11, page requests per second went from about 2,800 to 27,000, and a route that returns one record from about 240 to 26,000. The app also starts about a third faster and uses about half the memory. Apps with little data gain less.

## Lint and intent init

- `ntnt lint` has a new warning, `discarded_change`. Lists and maps are copied when you assign them, so `let mut p = players[0]` followed by `p["x"] = 42` changes only `p`. If the function then never uses `p`, the change is lost, and lint now says so.
- `ntnt lint --strict` reports arithmetic that mixes Int and Float, which strict type mode refuses when it runs.
- `ntnt lint` no longer warns when you compare a value that can have several types with one of them, such as a `String | Map` with a String.
- `ntnt intent init` writes a handler for each route in your scenarios. It used to read only the older `test:` blocks, so most files gave an empty app. Handler names now end in `_page` for GET, and in a number if two routes would share a name.

## Connection limit

Every open connection uses one of the process's open files. A server could use them all and stop accepting visitors, opening database connections or reading files. It now keeps a quarter of them for that other work and limits connections to the rest, up to 10,000. With a limit of 1,024 open files, that is 768 connections.

When every connection is in use, a new one replaces the connection that has gone longest without sending or receiving data. Connections whose request a handler is working on are kept. Clients that reuse connections open a new one, as they do after any idle connection closes. The server logs a warning at most once a minute. To allow more connections, raise the open file limit with `ulimit -n`, `LimitNOFILE` in systemd or `ulimits` in Docker Compose.

A connection also closes if its first request's headers take more than about 10 minutes, or on HTTP/1 any later request's, idle time included. Unfinished uploads still end at the request timeout. You do not need to change any settings.

## Unfinished transactions

If a handler failed between `begin()` and `commit()`, its transaction stayed open on the shared database handle. Later work on that handle ran inside the same transaction, or failed with `a transaction is already active on this connection`.

A request, task, job or WebSocket callback now rolls back any transaction it opened and left open. The server logs a warning that names it. Correct code needs no changes. If you see the warning, call `commit()` or `rollback()` on every path.

- This covers SQLite and PostgreSQL, including SQLite transactions started with SQL such as `execute(db, "BEGIN")`.
- `close()` on a PostgreSQL handle now rolls back its open transaction. Before, the connection could return to the pool with the transaction still open.
- A PostgreSQL connection returns to the pool only after its transaction has ended. Otherwise it is closed and replaced.
- Transactions opened in startup code are left alone. A transaction can no longer be opened in one request and finished in another.

## Failed sign-ins

If a visitor cancelled an OAuth sign-in, or it failed, they lost the page they had asked for. With `return_to_requested_url: true`, `after_failure` now receives that page as `return_to`. A sign-in page that already passes `req.query_params.return_to` to `sign_in_url()` needs no changes.

The page is added only when `after_failure` is a path in your app, never for another site.

## Numbers and routes

- `clamp()` accepts Int and Float together, as `min()` and `max()` do. The result is a Float if any argument is.
- `abs`, `ceil`, `clamp`, `floor`, `max`, `min`, `pow`, `round`, `sign`, `sqrt` and `trunc` can be imported from `std/math`. They still work without an import.
- The warning about mixing Int and Float in arithmetic names the types, the file and the line. Each place is reported once.
- `ntnt lint` warns about a route such as `/users/:id`, which matches only that text. NTNT parameters are written `/users/{id}`.

## Lower memory use

A handler that parsed 1 MB of ordinary JSON records used about 32 MB at its peak. It now uses about 13 MB and finishes in about half the time. You do not need to change any code, and parsed values are the same as before.

- **Unwrapping moves the value.** `let data = parse_json(req) otherwise { ... }` used to copy the whole result to take it out of `Ok`. The same applied to `return ... otherwise`, `unwrap()`, `??` and `?`, for any `Result` or `Option`. Unwrapping a variable still copies it, because the variable keeps its value.
- **Values are smaller.** Every value took 152 bytes on 64-bit systems, including each number in an array. Values now take 80, so large arrays and maps use less memory wherever they come from.
- **JSON is read directly into NTNT values.** `parse_json` from `std/json` and `std/http/server` no longer builds an intermediate copy.

Calling a function no longer copies its definition. A loop making 300,000 calls to a small function took about a third less time.

## Uploads

**Shared memory.** The server reads a request body before your code can refuse it. A few dozen large uploads that never finished could use all of a small container's memory. Now all bodies in memory share a quarter of it, from 16MB to 512MB.

- The first 64KB of each body doesn't count, so sign-ins and ordinary forms never wait.
- When the space is full, new uploads wait for room. Your 10MB default body size is unchanged.
- While others wait, an upload too slow to finish before the request timeout is dropped with a 408. One that is on track is not.
- If no room opens up in time, or too many uploads are already waiting, the client gets a 503 with `Retry-After`.

There is nothing to set. `NTNT_MAX_UPLOAD_MEMORY` changes the size.

**Check before the upload.** A route can now refuse a request as soon as its headers arrive, before the upload is read or written to disk:

```ntnt
import { status } from "std/http/server"

put("/files/{id}", save_file, map {
    "body": "file",
    "max_body": "1GB",
    "before_body": fn(req) {
        if !signed_in(req) { return status(401, "Sign in first") }
    }
})
```

Return a response, `false`, `Err` or `None` to refuse. Return anything else, or nothing, to accept. In a route file, write `export fn before_body(req)`. Existing routes behave as before.

**Smaller buffers.** HTTP/1 request headers can now be up to 64KB in total, down from about 400KB. The text copy of a multipart form is made only when a worker starts on the request.

## Values in a request body

A handler can parse up to 500,000 values from one request body. That is enough for about 8MB of ordinary JSON records, so most apps need no changes. Every JSON value and every URL-encoded form field counts, while a long string or an uploaded file is one value. Body size limits, including the 10MB default, are unchanged.

Over the limit, `parse_json` returns `Err`. `parse_form` and `parse_query` raise an error. The server logs a warning that names the setting. If your app accepts larger imports, set `NTNT_MAX_BODY_VALUES`. Text longer than the request body, such as a file or an API response, has no limit.

See the [0.6.11 release notes](v0.6.11.md).
