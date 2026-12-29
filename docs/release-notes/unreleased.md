# Unreleased

Changes since [0.6.12](v0.6.12.md).

## Values that arrive as they were sent

`Some(x)`, `Ok(x)` and plain numbers could be lost or changed on the way out of an app, with no error. These bugs are not new: the ones we could run on older releases go back to 0.4 or earlier.

- **Jobs and KV:** `Some(x)`, `Ok(x)` and `Err(e)` inside a job payload or a stored map became nothing, so a job sent `Some("ada@example.com")` received `()`. Now `Some(x)` and `Ok(x)` arrive as `x`. An `Err`, a function or a handle is refused, and the error names the key ([#692](https://github.com/ntntlang/ntnt/issues/692)).
- **PostgreSQL numbers and Bools:** They are sent as the type the query asks for. Before, `2.5` for a `BIGINT` was stored as 4612811918334230528, `5` for a `REAL` as almost zero, and `5` for a `BIGINT` failed. `NUMERIC` parameters now work without a cast ([#701](https://github.com/ntntlang/ntnt/issues/701)).
- **Database parameters:** SQLite and PostgreSQL send `Some(5)` and `Ok(5)` as the number 5, not as text. An `Err` in the parameters makes the query return an `Err` instead of saving the message as data ([#693](https://github.com/ntntlang/ntnt/issues/693)).
- **PostgreSQL lists:** Each item is sent as the type of the list, so `[1, 2.5]` fits a `DOUBLE PRECISION[]`. `None` in a list is NULL, not the text `none`. Reading a list that holds a NULL gives `None` for that item. Before, the whole list came back as `()`.
- **JSON:** `Ok(x)` is written as `x`, not as display text. An `Err` keeps its text and now logs a warning ([#601](https://github.com/ntntlang/ntnt/issues/601)).
- **CSV:** `Some(x)` and `Ok(x)` are written as `x`, and `None` leaves the field empty. They used to write NTNT's internal text. An `Err`, a function or a handle is refused, and the error gives the row and column. A row with one empty field is written as `""`, and `parse_csv` keeps it, so it is no longer lost.
- **NaN and infinity** in a job payload, or inside a stored map or list, are refused. JSON has neither, so they became nothing.
- **`set(store, key, None)`** deletes the key, as its documentation has always said. It used to store internal text.

### Upgrading

Most apps need no changes. Check these if they apply:

- **An app that stores or sends an `Err`** in a job, `std/kv`, a database or a CSV file now gets an error where it used to save or lose it. So does one that stores NaN in a job, map or list.
- **A job, KV value or CSV file that relied on the internal text** (`EnumValue { ... }`) gets the value instead. Text already stored reads back unchanged.
- **PostgreSQL parameters that only worked by accident:** a number for a `TIMESTAMP`, `DATE` or `BOOLEAN` is refused. Convert it in the query, for example with `to_timestamp($1)`.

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
