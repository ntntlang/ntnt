# Unreleased

## PostgreSQL: unreadable columns now fail the query

`query` and `query_one` used to return `()` for a column NTNT could not read. They now return `Err` naming the column and its PostgreSQL type, without the field data or partial results. SQL `NULL` comes back as `None` even for unsupported types. This includes SQL `NULL` from a `void` function; only non-NULL `void` results still return `()`. After a type rename the driver may report the old name, so the error includes the PostgreSQL type OID.

If you used `SELECT *` and ignored those fields, select only the columns you need. To read a multidimensional array as text, use `SELECT cells::text AS cells FROM grids`. Supported one-dimensional lists still preserve `NULL` elements.

**Do not retry a write just because its `RETURNING` column failed to decode.** PostgreSQL already ran the statement. Use an explicit transaction and roll it back on error if the write depends on reading the result. Going back to 0.6.13 restores the silent placeholder; it does not undo writes.

See the [0.6.13 release notes](v0.6.13.md).
