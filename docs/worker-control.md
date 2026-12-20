# Worker control sockets

On Unix, `ntnt worker`, `work_async()` and `work_jobs()` start a private control
socket before starting job workers. Setup failure is an error to the caller.
The protocol uses one newline-delimited JSON request and response per connection.

```bash
ntnt worker app.tnt --worker-group emails
ntnt workers status --dir /srv/my-app --worker-group emails
ntnt workers scale normal 4 --dir /srv/my-app --worker-group emails

ntnt worker app.tnt --control-socket /run/user/1000/my-app/jobs.sock
ntnt workers status --control-socket /run/user/1000/my-app/jobs.sock
```

All four `workers` commands (`status`, `scale`, `pause`, `resume`) accept
`--control-socket PATH`, `--worker-group NAME`, and `--dir DIR`. The worker
command accepts the first two. `NTNT_CONTROL_SOCKET` and `NTNT_WORKER_GROUP`
provide environment equivalents; explicit CLI options win. The group defaults
to `default`. Empty paths and group names are errors. An explicit socket path
selects the endpoint directly; the group does not modify that path.

Embedded workers accept `"control_socket"` and `"worker_group"` in their options
map, overriding the same environment variables:

```ntnt
import { work_async } from "std/jobs"
let workers = work_async(map { "worker_group": "emails", "concurrency": 4 })
```

## Replacing an embedded pool

In one process, a successful new start takes over worker control, even when
it reuses the same socket. It does not cancel the previous workers. If you
cancel the earlier `work_jobs()` caller, it signals its own workers, including
any added by scaling. The new pool keeps its listener and remains scalable.
If there is no replacement, scaling cannot restart the retired pool.

Cancellation is cooperative. Without a replacement, status keeps reporting
the last pool's bands and live counts as workers finish, but the pool can no
longer scale. A new pool replaces that view.

An earlier caller can finish while its replacement is still evaluating the
entry file. Starts still run one at a time. On a different path the old
listener closes independently. On the same path the pending start keeps
the existing listener and its lock. A status response does not mean the new
workers are ready. If that start fails after the earlier pool retires, the
listener closes rather than bringing the retired pool back. A control command
already running against the store can still delay listener shutdown.

`work_async()` returns handles for the initial workers only. `scale_workers()`
does not return handles for added workers. After replacement, those workers
can still consume the old queue even if you cancel all the saved handles.
If you need to stop the entire pool, use a dedicated worker process or host
shutdown. Neither operation rolls back work already in progress.

## Several processes in one group

Several `ntnt worker` processes can run with the same project and group on
one machine. Each takes the first free numbered endpoint in the runtime
directory: the group endpoint `<hash>.sock`, then `<hash>.1.sock`,
`<hash>.2.sock`, and so on (up to 1000 per group). Every slot has its own
`.lock` sidecar and follows the ownership rules below, so a crashed process's
slot is reclaimed by the next process that starts.

`ntnt workers` commands for a group reach every live process in it. Commands
apply **per process**: `ntnt workers scale normal 4` sets a target of four
normal-band workers in each process. Success confirms the target, not that
new workers finished initialization. A starting task counts as running; a
failed one drops out. Check worker stderr and `status` after setup. Correct
any initialization errors before requesting the target again.

`status` prints one table per process when there is more
than one. `pause` and `resume` change shared queue state, so the result is the
same whichever process receives them. Slots whose process has exited are
skipped. If any live process returns an error, the command fails and names that
endpoint.

An explicit `--control-socket` path (or `NTNT_CONTROL_SOCKET`) still selects
exactly one endpoint with one owner. A second process using the same explicit
path fails at startup, as before.

## Machine-readable worker status

```bash
ntnt workers status --json --dir /srv/my-app --worker-group emails
```

On success, stdout contains one object with `schema_version: 1` and a
`processes` array in socket discovery order. An explicit socket still produces
an array with one entry. A process reports:

- `pid` in its own PID namespace and `sampled_at_unix_ms` from its clock. The
  time is null if unavailable. Processes answer sequentially, not at one shared
  instant. PIDs and array positions are not durable identifiers.
- `bands`, each with `name`, running `workers`, `active` executions, `completed`
  and `failed` execution counts and `avg_duration_ms` for successful executions
  (whole milliseconds; zero if none completed). These are live counters sampled
  independently, not a transaction or proof of durable job outcomes.
- `redis_transaction_conflicts`, a process counter, not a count per band.

The CLI requests `{"cmd":"status","workers_only":true}`. Workers supporting
this option read local counters without listing pending jobs or refreshing the
pause cache. Older workers may still consult the store; fields they don't supply
(`pid`, sample time or conflict count) are null. JSON omits the shared pending
count and paused queues even for older workers. A failed pending lookup could
otherwise look like an empty queue. Use `ntnt jobs status` for queue state.

A failed live endpoint or an invalid response fails the command without a
partial report. JSON mode omits socket paths and worker error text; use the
ordinary table command for endpoint diagnostics. The default table and the
plain `{"cmd":"status"}` request retain their existing behavior.

## Project identity and discovery

The server canonicalizes the main source file's directory, then uses the nearest
ancestor containing an `ntnt.toml` file. Without a manifest, the source directory
itself is the project identity. The client applies the identical rule to `--dir`,
or its current directory if omitted. Use `--dir` with the source directory when
there is no manifest. Symlink aliases resolve to the same canonical identity.
Native Rust callers without a source context use CWD; embedders can scope an
explicit source with `control_socket::with_source`.

**Relative explicit socket paths resolve from this project identity on both
server and client**, including paths supplied through the environment. They do
not resolve from a different launch directory. The explicit parent must already
exist, be owned by the caller, and be private (`0700`). This also protects the
brief interval between binding and setting socket permissions under a permissive
umask. CLI paths must be UTF-8. Absolute
paths are independent of project identity. Unix endpoints are limited to 103
pathname bytes for portability; failures identify the exact endpoint.

The default filename is the first 20 bytes of SHA-256 over canonical project
path bytes, a NUL separator, and the group name, encoded as hexadecimal plus
`.sock`. It is stored in `$XDG_RUNTIME_DIR/ntnt` when XDG_RUNTIME_DIR is an
absolute, caller-owned private directory and the resulting endpoint, including
the longest slot suffix, fits the pathname limit. Otherwise it uses `/tmp/ntnt-<effective-uid>`. Runtime directories
are created with `0700`; existing directories are validated, never repaired by
chmod. A hostile `ntnt` child directory is an error. Clients can discover an
endpoint before any server has run: they reserve/validate the runtime directory
but create neither a socket nor a lock. No source-tree `.ntnt.sock` is created,
probed, or used as a fallback. Old deployments must restart their workers and
update custom socket clients to use the new endpoint or an explicit path.

## Ownership and shutdown

A `0600` regular sidecar file, `<socket>.lock`, holds a nonblocking OS advisory
exclusive lock (one per group slot). Ownership is acquired before probing or binding and remains
held until the accept thread has stopped and cleanup has finished. A second
process gets an error without disturbing the first. The lock file is deliberately
never unlinked: deleting it could allow two processes to lock different inodes.
Do not delete lock files while workers could be starting or running.

After a crash the OS releases the lock. The next owner probes any existing
owner-only socket with a nonblocking datagram connection, which avoids consuming
a stream listener's backlog, and removes it only after `ECONNREFUSED` confirms
it is stale. A live stream socket returns `EPROTOTYPE` to this probe even before
`listen()` or when its backlog is full. A stream connection alone is not a safe
stale test: macOS can return `ECONNREFUSED` for a full, live backlog.
Live listeners, full backlogs, other ambiguous failures, symlinks, ordinary files,
unsafe modes, foreign ownership, and hard-linked lock files are refused. This
also protects listeners that do not implement the lock protocol.

Sockets are set to `0600` before accepting commands. Cleanup checks the socket's
device and inode, so a replaced file or socket survives shutdown. Failed
reconfiguration retains the previous in-process listener. Server connection IO
has a five-second total deadline and checks cancellation; a trickling client
cannot extend that deadline indefinitely. Requests remain limited to 64 KiB.

Initial job workers wait for every member of the starting pool to load the
application. This wait has no fixed deadline. If setup hangs, interrupt the
CLI or cancel the task that requested the start. A cancelled start releases
its reservation and cannot publish workers, even if their setup finishes later.
Cancellation cannot interrupt arbitrary application I/O.

Rust hosts should call `ntnt::stdlib::shutdown_runtimes()` to signal pending
starts before waiting for the control socket. Calling `stop_control_socket()`
alone waits for the Unix startup reservation and does not cancel the start.
A blocked panic hook can delay a worker’s failure report. A control command
blocked on storage or diagnostic output can delay listener shutdown.

Clients wait for connection completion within a ten-second deadline, including
temporary backlog saturation. In-progress connections use readiness polling and
`SO_ERROR`; a backlog refusal retries only connection establishment, never a
command that has already been sent.
A host with its own Ctrl-C handler can call `jobs::use_host_shutdown_handler()`
after installing a handler that shuts down the runtimes and exits; `ntnt run`
does this automatically.

The safety boundary is the operating-system user and a protected parent
directory. Same-user processes can manage workers; do not expose these endpoints
to untrusted same-user code. A user able to replace parent directories or delete
lock files can invalidate the ownership protocol.

## Windows

Default worker execution continues without a Unix control listener. Explicit
socket/group options, either environment variable, and every `ntnt workers`
command return an unsupported error. There is no named-pipe equivalent.
Unix tests require Linux and macOS CI; Linux testing alone does not establish
macOS or Windows runtime behavior.
