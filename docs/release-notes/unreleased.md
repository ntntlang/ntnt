# Unreleased

## OAuth bearer-token validation

`std/auth.oauth_validate()` now requires the trusted issuer, API audience, issuer public key (`public_key`, PEM), and expected signing `algorithm`. Existing calls with only issuer and audience return `Err`; configure trust before upgrading. The helper verifies signed JWT access tokens marked `at+jwt` or `application/at+jwt`, including expiration and optional not-before time. For other token profiles, use the provider’s authenticated HTTPS introspection endpoint and check `active`, the audience, and the permissions your API requires. Use `jwt_decode()` only to inspect untrusted claims, never to authorize a request.

## Adopting existing migration histories

`plan --adopt-through` compares the release you are taking over, not temporary schemas repaired before that point. Intentional comment-only files retain their place in history. PostgreSQL now compares materialized views without refreshing or reading them. Follow the [runner handoff](../DATABASE_MIGRATIONS.md#taking-over-from-another-migration-runner) to keep an old ledger without inventing applied entries. Pending SQL still needs its own approved plan. On SQLite the existing `sqlite_rebuild` sidecar now supports rebuilding a table and adding a related table in the same migration, without giving up row-count or foreign-key checks.

## Operator-controlled migration work

New PostgreSQL and SQLite plans let healthy work run without an NTNT elapsed-time cutoff, including during scratch replay. To impose a limit, set `statement_seconds` before planning and approve that plan. Waiting for access is still bounded. Watch phase changes on stderr (`NTNT_DB_PROGRESS=1` in a pipe); Ctrl-C requests cancellation. Use the independent reconciliation result, not the last event, to determine what committed. On SQLite an explicitly limited script reports whether it stopped in a statement, between statements or during the final foreign-key check (#442, #459). Old approvals keep their original limits; upgrading the CLI does not silently change what was approved. See [time limits](../DATABASE_MIGRATIONS.md#time-limits).

## HTTP error handlers

An `on_error` handler registered before `listen()` now handles route errors on every HTTP worker, not just the first. Existing apps do not need to change their handlers (#496).

## Multipart uploads

Multipart handlers still receive `req.body_bytes` and each file’s `data_bytes` as integer arrays. NTNT now stores their bytes compactly instead of allocating a runtime value for every byte. The HTTP body-size limit is unchanged; existing upload handlers do not need to change.

## Reviewing PostgreSQL migrations

A pending migration can replace a supported table outside the managed schema without a manual drop before planning. The plan names the table and warns that its rows will be lost. If its definition changes before execution, the approval no longer matches. See [objects in other schemas](../DATABASE_MIGRATIONS.md#objects-the-history-creates-in-other-schemas) for scope and limitations (#439).

Defining a SQL function with a `RETURN` body no longer reports the stored expression as though it ran immediately. Search-path analysis also distinguishes a complete literal expression from its first fragment (#443).

## PostgreSQL plan failures

A rejected SQL statement on scratch and a lost connection during rehearsal no longer imply the same next step. A confirmed SQL rejection makes the candidate `fail`; an inconclusive rehearsal leaves it `unknown`. Both block approval. For example, an undefined column can now report `Statement 2: undefined column (SQLSTATE 42703)` without exposing the query or data (#424).

## Post-deploy verification

Use `ntnt db verify --target production --require-no-pending` after deployment
to catch a skipped `migrate` on PostgreSQL or SQLite. With one migration left,
ordinary `verify` can report `pass (1 pending)`; the same check with the flag
reports `fail (1 pending)` and exits nonzero. Neither command applies the
missing migration (#432).

`status`, `plan`, and `verify` no longer print every table and column by
default. The verdict, migration counts, and any diagnostic and next step come
first. Schema differences and unverified objects are still named. Use
`--object accounts` to inspect matching entries, or `--json` for the full report.

If an applied file such as `0020_b.sql` was renamed to `0025_bee.sql`, `ntnt db
status` can now identify it by checking its contents under the original name.
Restore the original filename and its `.toml` sidecar if it has one; no SQL
needs to run again. The database ledger does not change (#446).

## SQLite migrations

If a crash leaves a hot rollback journal and the saved plan was lost, `DB_SQLITE_RECOVERY_REQUIRED` now points to [SQLite lost-plan recovery](../DATABASE_MIGRATIONS.md#sqlite-lost-plan-recovery). It restores a readable target without running pending SQL. Inspection stays read-only; applying any remaining work still needs a reviewed, approved plan (#459).

`ntnt db plan` no longer approves a date expression in an index or constraint just because replay found no rows. The refusal names the migration, statement and date function; timestamp defaults and triggers are unchanged. An already-recorded index can be replaced in a new migration (#441).

`ntnt db plan` used to report syntax errors for SQL that SQLite itself
accepts, including `WHEN OLD.value IS NOT NEW.value` in a trigger, `GLOB`
in a `CHECK`, and `STRICT, WITHOUT ROWID` on a table. These migrations can
now be planned, applied and verified. The same restrictions on what a
migration may do still apply (#426).

## PostgreSQL migrations

If an index build was interrupted under 0.6.3, `reconcile` can now use its approved plan even if later migrations lack the outside-scope warnings introduced in 0.6.4. It never runs those later migrations. When the plan did not record its catalog scope, recovery uses disposable scratch to replay only the already-applied migrations and checks that reference in addition to the original fingerprints. If either check fails, the attempt stays unresolved. See [Database migrations](../DATABASE_MIGRATIONS.md#concurrent-index-builds). A fresh plan is still required to start another concurrent build (#440).

For `CREATE INDEX CONCURRENTLY`, `plan` now runs the command PostgreSQL will run on the target. Supply a fresh matching instance on the inspection runner; a database on the deployment cluster is not sufficient. See [Concurrent index builds](../DATABASE_MIGRATIONS.md#concurrent-index-builds) for the Linux dev/CI recipe. Transactional histories and deployment approval are unchanged.

`ntnt db plan` now names the migration file and suggests an explicit schema
name for `CREATE SCHEMA AUTHORIZATION CURRENT_USER`. Without a name, scratch
and target create differently named schemas, so the migration used to pass
planning but roll back during deployment. `CREATE SCHEMA audit AUTHORIZATION
CURRENT_USER` works on both (#448).

If another session adds a foreign key from an untracked table into a tracked
one while a migration is running, `ntnt db migrate` checks again after the
SQL runs, while PostgreSQL still holds its write locks. A newly visible key
rolls back that migration without recording it as applied; earlier migrations
stay committed (#447).

`ntnt db plan` does less repeated work when many PostgreSQL tables have the
same shape. In a PostgreSQL 17 test, the default deadline used to expire
before all 1,024 single-table migrations could be planned; the same history
now plans in 84 seconds, with unchanged fingerprints (#421).

`ntnt db migrate` now applies that same history to an empty PostgreSQL 17
schema within its separate 100-second work budget. In a local debug build,
492 migrations committed before the old CLI timed out; the new CLI applied
all 1,024 in 97 seconds using the old saved plan. It still checks the live
schema before and after each migration, so it still detects changes made by
another connection between commits. More complex histories can still time out.

## HTTP request body limit

`NTNT_MAX_BODY_SIZE` now changes the limit under `ntnt run`. The server used
to stop at 10 MB whatever the setting said, so raising it did nothing, and a
larger upload or JSON body failed with a `400` HTML error page.

A request over the limit now gets `413` with a JSON body, and the server logs
a `[WARN]` line that names the setting:

```json
{"error":"payload_too_large","max_body_size":10485760,"message":"Request body too large: 11104419 bytes exceeds limit of 10485760 bytes"}
```

Check the value your deployment already sets before you upgrade, because it
starts to apply. A value below 10MB lowers the limit, and a value above 10MB
raises it: a body is held in memory while its request is handled, so make sure
the server has room for the limit you set. A value that is not a
size in the accepted form, such as `64MiB` or `1.5GB`, is still ignored and
leaves the 10MB default. A client that looked for `400` on an oversized upload
should look for `413`. The
[runtime reference](../RUNTIME_REFERENCE.md#environment-variables) lists the
accepted forms and says what a client sees when it sends far more than the
limit.

See [NTNT v0.6.5](v0.6.5.md) for the latest release announcement and upgrade
guidance.
