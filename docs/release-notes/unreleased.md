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
- **Large `NUMERIC` values** are read as the nearest Float. `1e32` could crash the program, and `1e50`, `NaN` and infinity came back as `()`.
- **Lists and maps more than about 125 deep** are refused by jobs and KV, which could not read them back.
- **NaN and infinity** in a job payload, or inside a stored map or list, are refused. JSON has neither, so they became nothing.
- **`set(store, key, None)`** deletes the key, as its documentation has always said. It used to store internal text.

### Upgrading

Most apps need no changes. Check these if they apply:

- **An app that stores or sends an `Err`** in a job, `std/kv`, a database or a CSV file now gets an error where it used to save or lose it, also when the `Err` is inside a map or a list. So does one that stores NaN in a job, map or list.
- **A job, KV value or CSV file that relied on the internal text** (`EnumValue { ... }`) gets the value instead. Text already stored reads back unchanged.
- **PostgreSQL parameters that only worked by accident:** a number for a `TIMESTAMP`, `DATE` or `BOOLEAN` is refused. Convert it in the query, for example with `to_timestamp($1)`.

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
