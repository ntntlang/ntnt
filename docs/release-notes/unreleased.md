# Unreleased

## Memory use with file routes

With `routes("routes")`, each worker used to copy every sibling `lib/` module's exports into every route file, even if the file never used them. Route files now share those implicit namespaces within a worker. Local declarations, explicit imports and assignments remain local to the file. Workers still have independent interpreters.

In development, editing a shared library reruns setup for the route files that share its namespace, including pages you haven’t visited since the edit. Keep one-time side effects out of route setup. If a route fails to parse or initialize, its previous handler keeps its working library bindings. Reloads reclaim discarded scopes once nothing uses them. Live callbacks keep their captures, and the allocator can reuse freed memory without returning it to the OS immediately.

A partial file reload keeps the registered paths, methods and rate policies fixed. Removing a handler makes its slot return 404 until the handler is restored. Restart to register a new method or change route ownership or rates.

## PostgreSQL connection deadlines

A PostgreSQL server could accept a socket, then leave `std/db/postgres` or the `std/auth` session store waiting indefinitely for a TLS negotiation reply or a completed login. Both now close a stalled attempt and can try the next configured host or address. For the pool, this covers the initial `connect()` and new connections opened later. The auth store applies it to the connection each operation opens; an operation that cannot connect in time returns the error and is not retried.

Each address gets `connect_timeout` seconds (10 by default). Resolving a name uses part of its first address’s budget. A slow reply cannot restart the timer. This is not a query timeout or a limit on waiting for a pool slot.

## Building arrays in loops

In a loop, `rows = push(rows, item)` can now append to a dense array without copying every earlier row. This works with the built-in `push` and simple items such as loop variables. Packed byte arrays still use ordinary `push`, which can copy the bytes. Earlier snapshots of `rows` keep their original contents.

Both `push` and `rows = rows + [item]` can take the fast path inside `if` and `else` when the loop discards the `if` result. If a function returns the branch value, the assignment still produces the full array.

`push(rows, make_row(record))` reads `rows` before calling `make_row`. If that call can change `rows`, keep it inline. Otherwise, you can compute `let item = make_row(record)` first, then use `rows = push(rows, item)`.

## Ping timeouts

Operating systems count socket timeouts in whole microseconds, or milliseconds on Windows, and treat zero as no limit. When less than one unit of a `ping()` or ICMP `traceroute()` timeout remained, the next wait could have no limit at all. It lasted until another ICMP packet arrived and could count a reply that came after the timeout.

A reply now counts only if it is read before the timeout. When less than a millisecond remains, the wait is limited to one millisecond and can end slightly after the timeout, but anything read after the timeout ends the attempt as a timeout instead of counting. With no time left, the probe stops without waiting.

## Scheduled jobs and retries

A single worker could repeatedly claim and put back tomorrow’s high-priority job while today’s lower-priority work waited. SQLite and Redis/Valkey workers now choose the highest priority **among jobs that are due** in their band. Only an explicit schedule or retry backoff delays a job. An ordinary enqueue is eligible even if the producer’s clock runs ahead of the worker’s.

Drain old workers before upgrading the pool together. No offline migration is needed. Workers recognize old queue entries and move future jobs into the scheduled part of the same index on first deferral. A large backlog of old schedules can take several poll cycles to sort out. Treat the internal `pending_key` as opaque.

## Stopping a newly started HTTP server

On Unix, a supervisor could send SIGTERM as soon as it received `NTNT_READY` and stop the process before `on_shutdown` handlers ran. The HTTP server now listens for SIGTERM before it reports readiness, so an immediate stop follows the normal graceful shutdown path.

## Job concurrency slots after a worker crash

A job's `concurrency` limit counted running jobs in a shared counter that expired 310 seconds after it was last touched. Each refused attempt touched it again. If a worker died while holding a slot and other jobs of that type kept retrying, the slot was never freed. A job that ran past 310 seconds with no other attempts could lose its slot, so another job of the same type started beside it.

Each slot now belongs to the execution lease of the job holding it. Lease renewal keeps the slot for as long as the job runs. If the worker dies, the slot frees when its lease expires, at most `lease_seconds` (300 by default) after the last renewal. As before, the interrupted job becomes `outcome_unknown` and is not run again. A refused attempt extends nothing, and a worker that lost its lease cannot free a slot another job now holds.

The limit counts jobs that hold a live lease. A job body that ignores cancellation and keeps running after its worker loses the lease no longer counts. Force-cancelling a running job frees its slot at once. If the store cannot read a type's slot record, no job of that type runs, and each attempt emits a `job.concurrency_error` event.

Stop workers from earlier releases before starting upgraded ones, as the lease upgrade notes already require. Older workers count slots in `jobs:concurrency:<type>`, which upgraded workers ignore, so while both run each version enforces the limit separately.

## SSE subscriber eviction

Under payload pressure, a publisher could disconnect an SSE subscriber that had resumed reading while the publisher was deciding which streams to evict. The publisher now rechecks progress under the receiver lock. Streams that still have a backlog and have made no progress for two seconds remain eligible for eviction.

## Returning to the requested page after sign-in

By default, visitors who open `/reports/42?view=history` while signed out land on `after_login`. To return them to that report and view after OAuth sign-in, enable:

```ntnt
enable_auth([google], map {
    "after_login": "/",
    "return_to_requested_url": true
})
```

The auth guard sends the page of a signed-out GET or HEAD request to the sign-in page as `return_to`. `/auth/{provider}` stores it with that attempt's OAuth state on the server, so the identity provider never receives it and two tabs can finish in either order. Path and query come back exactly as the browser sent them, including repeated and encoded parameters. Form submissions, off-site or malformed targets and paths under the auth route prefix fall back to `after_login`, and the page still runs its own checks with the new session. The option is off by default.

Custom guards and login pages can pass the destination with `sign_in_url(req, "/login")` and `sign_in_url(req.query_params.return_to, "/auth/google")`. Custom magic-link handlers can validate a destination with `safe_return_to(value)`. Built-in magic links are unchanged.

A PostgreSQL auth store needs a nullable `auth_oauth_states.return_to` column for this option. Start the app with the option once as the schema owner to add it before a runtime role without DDL rights uses it. Apps that leave the option off need no schema change.

## SQLite session startup

`enable_auth` now creates or upgrades the SQLite session store in one transaction. Fresh stores need fewer disk flushes before the app can listen. If setup fails, SQLite rolls back the schema changes along with any legacy password-reset token migration. Fix the reported error and restart with the same database.

## Due work in `ntnt jobs status`

`ntnt jobs status` now shows due work after the existing counts:

```text
Due Work
========
  Due now:    3
  Oldest due: 2m 5s since eligible
  Recovery:   1 expired claim awaiting recovery (1 unstarted, 0 will need reconciliation)
```

**Due now** counts queued jobs whose time has come, including jobs in a paused queue. **Oldest due** is how long the longest-waiting of them has been eligible. A scheduled job or a retry becomes eligible at its scheduled or backoff time, not when it was created. A manual retry restarts the wait without shortening any remaining backoff. An immediate job from a producer whose clock runs ahead counts as due with zero wait until the store clock catches up.

**Recovery** counts claims whose lease has expired but which no worker has recovered yet. Recovery will requeue unstarted claims. Executions will become `outcome_unknown` and need reconciliation, so they are counted apart from the existing Unknown line.

Every time-dependent number uses one reading of the job store's clock: Redis or Valkey server time, or the local clock for SQLite. Workers compare scheduled times with their own clocks, so on Redis a due count can differ from a worker's view by the clock difference between hosts.

The due counts come from the job records the command already reads, so the store is not scanned again. Lease entries are read in one consistent, bounded read of at most 256 entries. If a job record or a lease cannot be read, or more lease entries are due than one read covers, the affected numbers show as `at least N` or `unknown`, and unreadable job records are listed after the total. If the lease index cannot be read at all, the counts still print and the Recovery line says `unavailable`. The command still changes nothing: it never recovers a claim and never prints a payload.

## Interrupting a process launch

If Ctrl-C arrived just as `std/process` started a child, `ntnt run` could exit before it knew to stop that child. Shutdown now waits for in-flight launches to register or fail before it collects the children to stop. New launches are refused once shutdown begins.

On macOS, a child can exit between the last status check and the signal. If macOS reports a permission error, `std/process` now checks that the child has exited and no live group members remain before treating the signal as unnecessary. Shutdown still collects the exit status.

## Run HTTP Intent checks in parallel

Use `ntnt intent check server.intent --port 0` to let each app bind its own loopback port. The runner gets the port directly from the listening app, so parallel checks need no reserved port or fixed startup delay. Apps that explicitly request a non-loopback host cannot use this mode. The default remains 18081. Native-only checks and isolated journeys are unchanged.
