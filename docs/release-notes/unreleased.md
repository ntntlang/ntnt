# Unreleased

## PostgreSQL: unreadable columns now fail the query

`query` and `query_one` used to return `()` for a column NTNT could not read. They now return `Err` naming the column and its PostgreSQL type, without the field data or partial results. SQL `NULL` comes back as `None` even for unsupported types. This includes SQL `NULL` from a `void` function; only non-NULL `void` results still return `()`. After a type rename the driver may report the old name, so the error includes the PostgreSQL type OID.

If you used `SELECT *` and ignored those fields, select only the columns you need. To read a multidimensional array as text, use `SELECT cells::text AS cells FROM grids`. Supported one-dimensional lists still preserve `NULL` elements.

**Do not retry a write just because its `RETURNING` column failed to decode.** PostgreSQL already ran the statement. Use an explicit transaction and roll it back on error if the write depends on reading the result. Going back to 0.6.13 restores the silent placeholder; it does not undo writes.

## PostgreSQL versions

Use PostgreSQL 17 or 18 for new deployments. CI no longer tests PostgreSQL 16. If you run 16, `ntnt db` still accepts it while you upgrade, and NTNT adds no version check to application connections.

Upgrading NTNT does not upgrade PostgreSQL. Use `pg_upgrade` or restore a verified backup into a fresh cluster. Do not just change the image tag on an existing data volume. See the [Docker volume guidance](../DEPLOYMENT_GUIDE.md#postgresql-recommended-for-production) for PostgreSQL 18.

## Template output

`{{value}}` and `{{{value}}}` now leave `None` blank instead of printing `none`. If the old text mattered, write `{{value | default("none")}}`. The `json` filter still emits `null` for `None`. `Some` and `Ok` pass their contents to filters and loops, so `Some(false)` displays `false`, `Ok(0)` displays `0`, and `Some([1, 2])` iterates twice. A missing collection (`None`) uses `{{#empty}}`.

A template slot no longer prints the contents of an `Err`. Handle the result before passing it to a page. Strict mode stops rendering; warn mode logs the failure and inserts a comment once per failing slot per evaluation or request; forgiving mode leaves the slot blank. Raw output and the `safe` filter do not bypass this check. The check applies to values, not text you already formatted. `print`, ordinary string interpolation and `std/json` are unchanged.

The `number` filter formats integers without rounding them through floating point. Decimal precision outside 0–65535 now produces a template error rather than a formatting panic.

See the [0.6.13 release notes](v0.6.13.md).
