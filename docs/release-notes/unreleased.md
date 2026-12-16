# Unreleased

## PostgreSQL connection deadlines

A PostgreSQL server could accept a socket, then leave `std/db/postgres` waiting indefinitely for a TLS negotiation reply or a completed login. The pool now closes a stalled attempt and can try the next configured host or address. This covers the initial `connect()` and new connections opened later.

Each address gets `connect_timeout` seconds (10 by default). Resolving a name uses part of its first address’s budget. A slow reply cannot restart the timer. This is not a query timeout or a limit on waiting for a pool slot. The synchronous `std/auth` store is unchanged.

## Building arrays in loops

In a loop, `rows = push(rows, item)` can now append to a dense array without copying every earlier row. This works with the built-in `push` and simple items such as loop variables. Packed byte arrays still use ordinary `push`, which can copy the bytes. Earlier snapshots of `rows` keep their original contents.

Both `push` and `rows = rows + [item]` can take the fast path inside `if` and `else` when the loop discards the `if` result. If a function returns the branch value, the assignment still produces the full array.

`push(rows, make_row(record))` reads `rows` before calling `make_row`. If that call can change `rows`, keep it inline. Otherwise, you can compute `let item = make_row(record)` first, then use `rows = push(rows, item)`.

## Redis and Valkey deadlines

A Redis or Valkey server could hold `std/kv`, job stores or the auth session store by answering a byte at a time while connecting, and a command could wait for its reply indefinitely. The first `rediss://` connection could also wait on the host name lookup or the host CA store without a limit.

A connection attempt must now finish within 10 seconds (or a job worker's shorter budget), including the host name lookup, the first read of the host CA store, TCP, TLS and setup. Each address of a host name gets its own budget; the first also pays for the lookup. A `rediss://` or `valkeys://` name is now resolved by NTNT too, and every address must present a certificate for the URL's host name. A command and its whole reply must finish within 10 seconds (1 second for job-state commands).

When a deadline passes, the call fails and its connection is closed and never reused. NTNT does not resend the command, because it may already have run; job-state writes keep retrying only their prepared, idempotent mutation. A `std/kv` store then reconnects in the background, and calls fail until it is back. Earlier releases kept a failed connection, so a store whose connection had dropped stayed broken until it was reopened. A command that legitimately takes longer, such as `FLUSHDB` on a very large database, now fails as well.

## Ping timeouts

Operating systems count socket timeouts in whole microseconds, or milliseconds on Windows, and treat zero as no limit. When less than one unit of a `ping()` or ICMP `traceroute()` timeout remained, the next wait could have no limit at all. It lasted until another ICMP packet arrived and could count a reply that came after the timeout.

A reply now counts only if it is read before the timeout. When less than a millisecond remains, the wait is limited to one millisecond and can end slightly after the timeout, but anything read after the timeout ends the attempt as a timeout instead of counting. With no time left, the probe stops without waiting.

## Stopping a newly started HTTP server

On Unix, a supervisor could send SIGTERM as soon as it received `NTNT_READY` and stop the process before `on_shutdown` handlers ran. The HTTP server now listens for SIGTERM before it reports readiness, so an immediate stop follows the normal graceful shutdown path.

## SSE subscriber eviction

Under payload pressure, a publisher could disconnect an SSE subscriber that had resumed reading while the publisher was deciding which streams to evict. The publisher now rechecks progress under the receiver lock. Streams that still have a backlog and have made no progress for two seconds remain eligible for eviction.

## SQLite session startup

`enable_auth` now creates or upgrades the SQLite session store in one transaction. Fresh stores need fewer disk flushes before the app can listen. If setup fails, SQLite rolls back the schema changes along with any legacy password-reset token migration. Fix the reported error and restart with the same database.

## Interrupting a process launch

If Ctrl-C arrived just as `std/process` started a child, `ntnt run` could exit before it knew to stop that child. Shutdown now waits for in-flight launches to register or fail before it collects the children to stop. New launches are refused once shutdown begins.

On macOS, a child can exit between the last status check and the signal. If macOS reports a permission error, `std/process` now checks that the child has exited and no live group members remain before treating the signal as unnecessary. Shutdown still collects the exit status.

## Run HTTP Intent checks in parallel

Use `ntnt intent check server.intent --port 0` to let each app bind its own loopback port. The runner gets the port directly from the listening app, so parallel checks need no reserved port or fixed startup delay. Apps that explicitly request a non-loopback host cannot use this mode. The default remains 18081. Native-only checks and isolated journeys are unchanged.
