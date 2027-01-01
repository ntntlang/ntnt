# Unreleased

## PostgreSQL: unreadable columns now fail the query

`query` and `query_one` used to return `()` for a column NTNT could not read. They now return `Err` naming the column and its PostgreSQL type, without the field data or partial results. SQL `NULL` comes back as `None` even for unsupported types. This includes SQL `NULL` from a `void` function; only non-NULL `void` results still return `()`. After a type rename the driver may report the old name, so the error includes the PostgreSQL type OID.

If you used `SELECT *` and ignored those fields, select only the columns you need. To read a multidimensional array as text, use `SELECT cells::text AS cells FROM grids`. Supported one-dimensional lists still preserve `NULL` elements.

**Do not retry a write just because its `RETURNING` column failed to decode.** PostgreSQL already ran the statement. Use an explicit transaction and roll it back on error if the write depends on reading the result. Going back to 0.6.13 restores the silent placeholder; it does not undo writes.

## PostgreSQL versions

Use PostgreSQL 17 or 18 for new deployments. CI no longer tests PostgreSQL 16. If you run 16, `ntnt db` still accepts it while you upgrade, and NTNT adds no version check to application connections.

Upgrading NTNT does not upgrade PostgreSQL. Use `pg_upgrade` or restore a verified backup into a fresh cluster. Do not just change the image tag on an existing data volume. See the [Docker volume guidance](../DEPLOYMENT_GUIDE.md#postgresql-recommended-for-production) for PostgreSQL 18.

## OAuth discovery

`oauth_discover(issuer, client_id)` still requests `openid`, `email` and `profile` with PKCE off. You can now pass a client secret as the third argument and an options map as the fourth. On 0.6.13 those calls failed before discovery. To use PKCE without a client secret:

```ntnt
import { oauth_discover } from "std/auth"
let provider = unwrap(oauth_discover(issuer, client_id, "", map { "use_pkce": true, "scopes": ["openid", "email"] }))
```

Use a trusted issuer from configuration. With a nonempty secret, discovery rejects redirects, unsuccessful responses and mismatched issuer names. Both the issuer and the discovered token endpoint must use HTTPS, except for loopback HTTP with `APP_ENV=development`. The provider contains the secret; never print it.

Only `scopes` and `use_pkce` are supported. An unknown key, the wrong type or an `Err` raises an argument error before discovery. A failed discovery returns `Err`. On rollback, change new callers back to the two-argument form only if the defaults suit the client.

## Template output

`{{value}}` and `{{{value}}}` now leave `None` blank instead of printing `none`. If the old text mattered, write `{{value | default("none")}}`. The `json` filter still emits `null` for `None`. `Some` and `Ok` pass their contents to filters and loops, so `Some(false)` displays `false`, `Ok(0)` displays `0`, and `Some([1, 2])` iterates twice. A missing collection (`None`) uses `{{#empty}}`.

A template slot no longer prints the contents of an `Err`. Handle the result before passing it to a page. Strict mode stops rendering; warn mode logs the failure and inserts a comment once per failing slot per evaluation or request; forgiving mode leaves the slot blank. Raw output and the `safe` filter do not bypass this check. The check applies to values, not text you already formatted. `print`, ordinary string interpolation and `std/json` are unchanged.

The `number` filter formats integers without rounding them through floating point. Decimal precision outside 0–65535 now produces a template error rather than a formatting panic.

## HTTP workers and reloads

A route registered while NTNT works out the arguments of `listen()`, such as `listen(port())` where `port()` calls `get()`, now exists in every HTTP worker. Before, only the main worker had it, so the same address could answer 200 or 404.

When setup runs again, for another worker or a reload during development:

- It evaluates the arguments of `listen()`. If they fail, setup fails, as it does for code before `listen()`. Do work that only the main worker can do, such as opening a socket, somewhere else.
- It stops at the listener that is serving. Code after `listen()` no longer runs there. Register routes before `listen()`. The main worker had a route registered after it only once a development reload had run.
- A listener that failed in the main worker fails there too, so an app that falls back to another port gets the same routes in every worker. After such a failure, `sleep` and `sleep_ms` return at once, so an app that waited for a busy port does not wait again.

## Task cleanup

Previously, if both `app/report` and `report` existed when you ran `ntnt run app/main.tnt`, a task calling `remove("report")` twice could delete both. Now the second call returns `Err`. The same rule applies to `remove_dir` and `remove_dir_all`, even on the first call if only the working-directory entry exists.

Tasks also reject empty removal paths and partially qualified Windows paths such as `C:report` or `\report`. If the script directory contains the replacement character (U+FFFD), a task rejects relative removals because that spelling could come from a lossy conversion. This includes a literal U+FFFD in the directory name. Pass a fully qualified absolute path to name the target explicitly.

**Write destinations haven't changed.** `write_bytes`, `write_file_atomic` and `write_file_exclusive` still use the working directory for relative paths. If cleanup relied on the fallback, [use one absolute path](../AI_AGENT_GUIDE.md#file-paths-in-tasks) for the whole operation. No files move on upgrade. Rolling back restores the fallback.

## Importing types

You can now import a struct, enum or type alias from another file by name. Before, `import { User } from "./user.tnt"` failed with `'User' is not exported`, even when the file said `export struct User`.

- `ntnt lint` checks the fields of a struct you import, including one declared with `export`.
- Lint reports an error for an import of a name the other file doesn't have. That import already failed when it ran. Lint says nothing if it can't be sure, for example when the other file has an `import *`.
- A type can't be renamed with `as`.
- A type used only in an annotation no longer counts as an unused import.

Types that you use without importing them keep working. Lint still doesn't check functions declared with `export fn` ([#749](https://github.com/ntntlang/ntnt/issues/749)).

See the [0.6.13 release notes](v0.6.13.md).
