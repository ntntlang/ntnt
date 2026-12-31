# Unreleased

Changes since [0.6.12](v0.6.12.md).

## Redis and Valkey counters

`incr`, `decr`, `incr_by` and `decr_by` now store the exact signed 64-bit integer they return. A rejected value or overflow leaves both the bytes and the expiry alone ([#721](https://github.com/ntntlang/ntnt/issues/721)). Successful updates keep the original expiry to the millisecond. The counter commands require Redis 6.0 or newer (`SET KEEPTTL`) or Valkey.

**Upgrade:** If `get` returns text such as `"42"`, the counter helpers now return `Err` instead of converting it. Check the value and migrate intentional counters to an `Int` with writers paused, retaining any expiry. Public `set` and `set_nx` tag integer-shaped strings as text so a leftover legacy type hint cannot turn new text into a number. Clients reading raw Redis bytes will see the string envelope.

Integers written by previous versions, including the old counter writer’s scientific notation, still work. For bare decimal digits the script checks the old `:__type` key with `GETRANGE`; allow that read if you use Redis ACLs. An existing bare number with an `int` hint is indistinguishable from a legacy counter. An update cannot restore digits already rounded away.

## Comparisons that never match

With `MODE=worker`, `get_env("MODE") == "worker"` still returns `false`. Use `(get_env("MODE") ?? "") == "worker"` to compare the text. `ntnt lint` now warns when a known Option or Result is compared with a plain value in `==`, `!=`, literal `match` arms and `includes()` ([#689](https://github.com/ntntlang/ntnt/issues/689)). The warning does not change equality or fail strict lint. It does not guess from an application type annotation or check inside templates or string interpolation.

The auth and WebSocket demos now set the `Secure` cookie flag when `AUTH_COOKIE_SECURE=true`. Leave it unset for local HTTP.

## OAuth and email settings

Provider and mail maps now use the value inside `Some` and `Ok`. For example, `"use_pkce": Some(true)` enables PKCE on a supported provider, and `"transport": Some("log")` selects log delivery instead of falling back to SMTP. `NTNT_EMAIL_MODE` still overrides the transport. `None` leaves out an optional field. An `Err` or a wrong type fails validation instead of selecting a default ([#700](https://github.com/ntntlang/ntnt/issues/700)).

**Upgrading:**

- Keep credentials out of public authorization parameters. Built-in providers accept wrapped `prompt` and `access_type`; other public extension parameters need plain strings. Put all custom provider options in `oauth(name, config)`. Custom `extra_params` now reach the browser. Remove unused arguments and duplicate protocol fields. Literal provider maps in `enable_auth` are linted; computed values and constructor options are checked at runtime.
- Supply both SMTP credentials or neither. Check settings before enabling delivery: wrapped credentials, addresses and message overrides now take effect. `configure_email()` rejects a malformed default sender before replacing your current settings. If transport setup fails at send time, handle `Err` on the single send or the batch itself. A bad recipient, missing list entry or invalid override rejects only that message.
- The CLI and development error pages keep the location but skip the source excerpt for OAuth provider and email configuration validation errors. Other errors can still show source. Keep credentials out of code.
- Rust embedders: `IntentError::TypeError` and `RuntimeError` now carry `omit_source`. Use the error constructors and match with `..`; check `show_source()` before displaying source.

## Optional Booleans in conditions

`Some(false)` now counts as no, including in template conditions, contracts, `assert` and collection predicates. Nested `Some` and `Ok` pass through a Boolean or a failure: `Some(Ok(false))`, `Ok(Some(false))` and `Some(Err(...))` all count as no. Other payloads still mean a value is present or a call succeeded: `Some("")` and `Ok(None)` count as yes ([#694](https://github.com/ntntlang/ntnt/issues/694)).

**Upgrading:** If your code used `if answer` to ask whether someone answered at all, use `if is_some(answer)` instead. To ask whether they answered yes, use `if (answer ?? false)`. Keep the parentheses in compound checks like `if (answer ?? false) && allowed`. Strict mode still requires a plain Boolean in `if` statements, `while` and logical operators.

## Values that arrive as they were sent

`Some(x)`, `Ok(x)` and plain numbers could be lost or changed on the way out of an app, with no error. These bugs are not new: the ones we could run on older releases go back to 0.4 or earlier.

- **Jobs and KV:** `Some(x)`, `Ok(x)` and `Err(e)` inside a job payload or a stored map became nothing, so a job sent `Some("ada@example.com")` received `()`. Now `Some(x)` and `Ok(x)` arrive as `x`. An `Err`, a function or a handle is refused, and the error names the key ([#692](https://github.com/ntntlang/ntnt/issues/692)).
- **PostgreSQL numbers and Bools:** They are sent as the type the query asks for. Before, `2.5` for a `BIGINT` was stored as 4612811918334230528, `5` for a `REAL` as almost zero, and `5` for a `BIGINT` failed. `NUMERIC` parameters now work without a cast ([#701](https://github.com/ntntlang/ntnt/issues/701)).
- **Database parameters:** SQLite and PostgreSQL send `Some(5)` and `Ok(5)` as the number 5, not as text. An `Err` in the parameters makes the query return an `Err` instead of saving the message as data ([#693](https://github.com/ntntlang/ntnt/issues/693)).
- **PostgreSQL lists:** Each item is sent as the type of the list, so `[1, 2.5]` fits a `DOUBLE PRECISION[]`. Reading a one-dimensional list of numbers, booleans, UUIDs or text keeps each NULL as `None`. Previously a single NULL could erase the whole list.
- **PostgreSQL `NUMERIC` results:** A large value such as `1e32` could crash a query. Results are now rounded to an NTNT Float. Values outside its range, including nonzero numbers that would round to zero, come back as text, as do `NaN` and infinities. For exact decimals select `amount::text`.
- **PostgreSQL JSON:** NTNT checks a JSON or JSONB parameter with its normal JSON reader, then sends the original number tokens. If a document already in the database contains a number too large to decode, NTNT returns the whole document as text instead of `()`.
- **JSON:** `Ok(x)` is written as `x`, not as display text. An `Err` keeps its text and now logs a warning ([#601](https://github.com/ntntlang/ntnt/issues/601)).
- **CSV:** `Some(x)` and `Ok(x)` are written as `x`, and `None` leaves the field empty. They used to write NTNT's internal text. An `Err`, a function or a handle is refused, and the error gives the row and column. A row with one empty field is written as `""`, and `parse_csv` keeps it, so it is no longer lost.
- **NaN and infinity** in a job payload, or inside a stored map or list, are refused. JSON has neither, so they became nothing.
- **`set(store, key, None)`** deletes the key, as its documentation has always said. It used to store internal text.
- **Unique jobs:** Sealing a batch could change `90.28571428571429` to `90.28571428571428`. Adding the original payload again with `enqueue_into` then created a second job. The shared JSON reader now preserves finite Float values written by NTNT. While the sealed batch still accepts jobs and the uniqueness reservation is active, repeating the same job and payload returns the original job ID. This does not repair values already rounded by an older writer ([#719](https://github.com/ntntlang/ntnt/issues/719)).

### Upgrading

Most apps need no changes. Check these if they apply:

- **Session data:** Check the result of `set_session` before reporting that preferences were saved. A nested `Err`, function, handle, secret, non-finite number or map the session reader cannot decode unchanged now rejects the whole update. The previous data stays intact. Valid maps still replace all custom data, and an empty map clears it ([#728](https://github.com/ntntlang/ntnt/issues/728)).
- **Job batches:** Before queuing or capturing any job, `enqueue_batch` rejects excessive nesting and maps whose first sorted key is the JSON reader's reserved `$serde_json::private::RawValue` marker. Previously a later item could leave earlier jobs queued, or arrive with missing or changed arguments in testing mode. A storage failure can still leave earlier jobs queued ([#726](https://github.com/ntntlang/ntnt/issues/726)).
- **KV:** `set` and `set_nx` now reject values deeper than the reader can handle: 127 nested maps or lists on SQLite, 126 on Redis/Valkey. Previously the write succeeded but the value could come back as `()` or raw text. Existing records are unchanged ([#724](https://github.com/ntntlang/ntnt/issues/724)).
- **CSV:** Quoted fields and headers keep their spaces, tabs and line breaks. For example, `" x "` and `x` are now distinct column names. Unquoted fields still trim surrounding whitespace. Both writers quote values that would otherwise lose whitespace ([#722](https://github.com/ntntlang/ntnt/issues/722)).
- **An app that stores or sends an `Err`** in a job, `std/kv`, a database or a CSV file now gets an error where it used to save or lose it. So does one that stores NaN in a job, map or list.
- **A job, KV value or CSV file that relied on the internal text** (`EnumValue { ... }`) gets the value instead. Text already stored reads back unchanged.
- **PostgreSQL parameters that only worked by accident:** a number for a `TIMESTAMP`, `DATE` or `BOOLEAN` is refused. Convert it in the query, for example with `to_timestamp($1)`.
- **Database parameters:** Pass scalar values, or a one-dimensional list for a PostgreSQL array. To store a map or list as JSON, call `stringify` explicitly. Non-finite numbers and conversions that overflow or underflow a floating-point parameter are rejected. For a `NUMERIC` parameter outside the driver's decimal range, pass decimal text through `$1::text::numeric`.

## Concurrent task limit

Two callers could both take the last `NTNT_MAX_TASKS` slot. Now only one succeeds; the other gets the existing task-limit error. Delayed tasks, job workers and children of `gather`, `parallel` and `race` share the same process-wide limit. Completed tasks free their slots even if the caller hasn't read the results ([#714](https://github.com/ntntlang/ntnt/issues/714)).

## `gather`: run tasks together and get plain values

```ntnt
import { gather } from "std/concurrent"

// Different tasks, all at once
let [user, orders] = gather([fn() { get_user(id) }, fn() { get_orders(id) }]) otherwise { return error_page(err) }

// One task for each item, 5 at a time
let pages = gather(urls, fn(url) { fetch(url) }, map { "limit": 5 }) otherwise { return error_page(err) }
```

Results come back in the order given. A task that returns `Ok(x)` gives `x`. With a list of items, 8 run at a time unless you set a limit ([#602](https://github.com/ntntlang/ntnt/issues/602)).

`gather()` returns the first failure a child reports unless the caller observes its own cancellation while collecting results. In that case it raises `Task cancelled` instead. After either event, a success from another child cannot start the next waiting item. Running tasks are asked to stop; cancellation cannot undo earlier effects ([#714](https://github.com/ntntlang/ntnt/issues/714)).

`parallel()` still wraps every result in `Ok`, which its documentation now says.

### `return` in a task

`return` now works in a function given to `spawn`, `parallel`, `race` or `after`. It used to fail with "Task returned a non-serializable value (Return)", so a task had to end with a bare value. A named function's `requires` and `ensures` are checked in a task too; they were skipped.

Task capture follows the argument of `old(x)` without copying an unrelated variable named `old`. This does not change which expressions the interpreter snapshots. A recurring `schedule` now queues a best-effort stderr warning the first time a contract violation escapes its callback. The warning identifies the schedule and, when available, the source line. Later ticks don't wait for the log reader ([#714](https://github.com/ntntlang/ntnt/issues/714)).
