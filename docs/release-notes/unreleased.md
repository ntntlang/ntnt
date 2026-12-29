# Unreleased

Changes since [0.6.12](v0.6.12.md).

## Values that arrive as they were sent

`Some(x)`, `Ok(x)` and plain numbers could be lost or changed on the way out of an app, with no error. These bugs are not new: the ones we could run on older releases go back to 0.4 or earlier.

- **Jobs and KV:** `Some(x)`, `Ok(x)` and `Err(e)` inside a job payload or a stored map became nothing, so a job sent `Some("ada@example.com")` received `()`. Now `Some(x)` and `Ok(x)` arrive as `x`. An `Err`, a function or a handle, such as an open store or a database connection, is refused, and the error names the key ([#692](https://github.com/ntntlang/ntnt/issues/692)).
- **PostgreSQL numbers and Bools:** They are sent as the type the query asks for. Before, `2.5` for a `BIGINT` was stored as 4612811918334230528, `5` for a `REAL` as almost zero, and `5` for a `BIGINT` failed. `NUMERIC` parameters now work without a cast ([#701](https://github.com/ntntlang/ntnt/issues/701)).
- **Database parameters:** SQLite and PostgreSQL send `Some(5)` and `Ok(5)` as the number 5, not as text. An `Err` in the parameters makes the query return an `Err` instead of saving the message as data ([#693](https://github.com/ntntlang/ntnt/issues/693)).
- **PostgreSQL lists:** Each item is sent as the type of the list, so `[1, 2.5]` fits a `DOUBLE PRECISION[]`. `None` in a list is NULL, not the text `none`. Reading a list that holds a NULL gives `None` for that item. Before, the whole list came back as `()`, and so did every `REAL[]`, `NUMERIC[]` and `UUID[]`.
- **JSON:** `Ok(x)` is written as `x`, not as display text. An `Err` keeps its text and now logs a warning ([#601](https://github.com/ntntlang/ntnt/issues/601)).
- **CSV:** `Some(x)` and `Ok(x)` are written as `x`, and `None` leaves the field empty. They used to write NTNT's internal text. An `Err`, a function or a handle is refused, and the error gives the row and column. A row with one empty field is written as `""`, and `parse_csv` keeps it, so it is no longer lost.
- **Numbers out of range:** `1e-50` for a `REAL` and the text `"1e500"` for any Float type are refused. They were stored as zero and infinity.
- **Large `NUMERIC` values** are read as the nearest Float, so `1e-400` is `0`. Past the largest Float, about `1.8e308`, they arrive as text such as `"12e400"`. `1e32` could crash the program, and `1e50`, `NaN` and infinity came back as `()`.
- **Lists and maps more than about 125 deep** are refused by jobs and KV, which could not read them back.
- **NaN and infinity** in a job payload, or inside a stored map or list, are refused. JSON has neither, so they became nothing.
- **`set(store, key, None)`** deletes the key, as its documentation has always said. It used to store internal text.

### Upgrading

Most apps need no changes. Check these if they apply:

- **An app that stores or sends an `Err`** in a job, `std/kv`, a database or a CSV file now gets an error where it used to save or lose it, also when the `Err` is inside a map or a list. So does one that stores NaN in a job, map or list.
- **A job, KV value or CSV file that relied on the internal text** (`EnumValue { ... }`) gets the value instead. Text already stored reads back unchanged.
- **PostgreSQL parameters that only worked by accident:** a number for a `TIMESTAMP`, `DATE` or `BOOLEAN` is refused. Convert it in the query, for example with `to_timestamp($1)`.

## Mistakes that are now reported

- **Comparisons that can never match:** `ntnt lint` reports `get_env("MODE") == "worker"`, which is always false because `get_env` returns `Some("worker")`. It covers every standard function that returns an `Option` or a `Result`, also through a variable, compared with a value written out in the code: `==`, `!=`, `match` and `includes`. Two of our own examples had this mistake ([#689](https://github.com/ntntlang/ntnt/issues/689)).
- **`Some(false)` counts as no** in every condition, as `Ok(false)` already did. `Some` and `Ok` pass on the answer of a Bool, `Some`, `Ok` or `Err` inside them, so `Some(Err(...))` counts as no too. `Some(...)` around any other value, such as `Some("")`, still counts as yes ([#694](https://github.com/ntntlang/ntnt/issues/694)).
- **Response headers:** Numbers, Bools, `Some(x)` and `Ok(x)` are now sent. A header such as `"retry-after": 5` used to be left out without a word. `None` leaves the header out. An `Err`, a map or a handle does too, and is logged ([#695](https://github.com/ntntlang/ntnt/issues/695)).
- **SQLite's `commit` and `rollback`** return a plain `true`, and an `Err` when they fail. The reference said `Ok(true)`, which only PostgreSQL's return.
- **`None` in a template shows nothing**, as a variable that doesn't exist already did. It used to show the word "none". This covers `{{x}}`, `{{{x}}}` and filters. Text built with `"#{x}"` or `str(x)` still says `none`.
- **An `Err` on a page or in a link:** The server logs a warning when a template shows an `Err` as its text, and when `build_query` writes a `None` or an `Err` into a link. Each place logs at most once a minute, without the error itself.
- **Email settings that were ignored:** `configure_email` and `send_email` use what `Some` and `Ok` hold, and refuse a value of the wrong type. Before, `"username": get_env("SMTP_USER")` meant no sign-in at the mail server, a wrapped `"reply_to"` was dropped, and `"transport": Some("log")` really sent the mail.
- **Sign-in provider settings that were ignored:** the same for `oauth()` and providers written as a map. A wrapped `"use_pkce": Some(true)` used to leave PKCE off.
- **Live messages:** `publish` and WebSocket state accept `Ok(x)` as `x`. An `Err` is still refused, and so now is an open store or database connection, whose details would have gone to every visitor.
- **`{{#for}}` in a template** loops over the list inside `Some` or `Ok`, and takes `None` as an empty list. It used to put an error into the page.
- **A return page that gets lost:** `ntnt lint` warns when `return_to_requested_url` is on but nothing in the app takes the visitor's page along to the sign-in, so that everyone lands on `after_login` ([#660](https://github.com/ntntlang/ntnt/issues/660)).

### Upgrading

- **An app that uses `if x` to ask whether an optional yes/no was answered** now gets no for `Some(false)`. Use `x != None`.
- **An email or provider setting of the wrong type,** such as a number for `reply_to`, is now an error. It was ignored.
- **A page that relied on the word "none"** for a missing value now shows nothing. Use `{{x | default("none")}}`.
- **A header that was silently left out** because its value was a number or a Bool is now sent. Check any that you set that way.

## Slow requests that don't block the others

A worker runs one request at a time, so when every worker waited on a slow service, all other visitors waited too. Set `NTNT_WORKERS_MAX` and the server adds a worker when a request is queued and every worker keeps waiting ([#606](https://github.com/ntntlang/ntnt/issues/606)).

```sh
NTNT_ENV=production NTNT_WORKERS=2 NTNT_WORKERS_MAX=4 ntnt run server.tnt
```

- **Off unless you set it.** Without a maximum the number of workers stays fixed, as before.
- **What counts as waiting:** `fetch`, `download`, PostgreSQL, Redis, email, `sleep_ms`, channels, tasks and other programs. The server looks a few times over 20 ms, so quick queries alone don't add workers. Work that uses the processor doesn't either.
- **Added workers stay** until the server stops. Each uses its own memory and runs the app's top-level code again, as a restarted worker does. Jobs, schedules and spawned tasks at the top level are not started twice, but a query or a write there runs again.
- **An added worker that can't start** is tried again after 30 seconds. Once five have failed to start or crashed, the server logs an error and adds no more until it restarts. In production a worker never runs code that changed on disk since the server started; before, a restarted worker ran it first and was refused afterwards.
- **PostgreSQL connections are shared** by all workers of a server, so adding workers opens no more of them. Only `std/auth` opens its own, one for each lookup. The documentation said each worker had its own; it is corrected.

### Code after `listen()`

The main worker stays in `listen()`, so code after it doesn't run there until the server stops. Other workers ran it while they started, and so did a reload in development. A `new_server()` there cleared their routes, and most requests got a 404. Now every worker stops its setup at `listen()`, as it already did at a `server { }` block.

## `gather`: run tasks together and get plain values

```ntnt
import { gather } from "std/concurrent"

// Different tasks, all at once
let [user, orders] = gather([fn() { get_user(id) }, fn() { get_orders(id) }]) otherwise { return error_page(err) }

// One task for each item, 5 at a time
let pages = gather(urls, fn(url) { fetch(url) }, map { "limit": 5 }) otherwise { return error_page(err) }
```

Results come back in the order given. A task that returns `Ok(x)` gives `x`. The first failure is returned at once: running tasks are cancelled and waiting ones never start. With a list of items, 8 run at a time unless you set a limit ([#602](https://github.com/ntntlang/ntnt/issues/602)).

`parallel()` still wraps every result in `Ok`, which its documentation now says.

### `return` in a task

`return` now works in a function given to `spawn`, `parallel`, `race` or `after`. It used to fail with "Task returned a non-serializable value (Return)", so a task had to end with a bare value. A named function's `requires` and `ensures` are checked in a task too; they were skipped.
