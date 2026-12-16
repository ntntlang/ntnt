# Unreleased

## PostgreSQL connection deadlines

A PostgreSQL server could accept a socket, then leave `std/db/postgres` waiting indefinitely for a TLS negotiation reply or a completed login. The pool now closes a stalled attempt and can try the next configured host or address. This covers the initial `connect()` and new connections opened later.

Each address gets `connect_timeout` seconds (10 by default). Resolving a name uses part of its first address’s budget. A slow reply cannot restart the timer. This is not a query timeout or a limit on waiting for a pool slot. The synchronous `std/auth` store is unchanged.

## Building arrays in loops

In a loop, `rows = push(rows, item)` can now append to a dense array without copying every earlier row. This works with the built-in `push` and simple items such as loop variables. Packed byte arrays still use ordinary `push`, which can copy the bytes. Earlier snapshots of `rows` keep their original contents.

Both `push` and `rows = rows + [item]` can take the fast path inside `if` and `else` when the loop discards the `if` result. If a function returns the branch value, the assignment still produces the full array.

`push(rows, make_row(record))` reads `rows` before calling `make_row`. If that call can change `rows`, keep it inline. Otherwise, you can compute `let item = make_row(record)` first, then use `rows = push(rows, item)`.

## Ping timeouts

Operating systems count socket timeouts in whole microseconds, or milliseconds on Windows, and treat zero as no limit. When less than one unit of a `ping()` or ICMP `traceroute()` timeout remained, the next wait could have no limit at all. It lasted until another ICMP packet arrived and could count a reply that came after the timeout.

A reply now counts only if it is read before the timeout. When less than a millisecond remains, the wait is limited to one millisecond and can end slightly after the timeout, but anything read after the timeout ends the attempt as a timeout instead of counting. With no time left, the probe stops without waiting.

## Stopping a newly started HTTP server

On Unix, a supervisor could send SIGTERM as soon as it received `NTNT_READY` and stop the process before `on_shutdown` handlers ran. The HTTP server now listens for SIGTERM before it reports readiness, so an immediate stop follows the normal graceful shutdown path.

## SSE subscriber eviction

Under payload pressure, a publisher could disconnect an SSE subscriber that had resumed reading while the publisher was deciding which streams to evict. The publisher now rechecks progress under the receiver lock. Streams that still have a backlog and have made no progress for two seconds remain eligible for eviction.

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
