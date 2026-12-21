# Unreleased

## Breaking change: persistent job stores

**Use a fresh job store for 0.6.11.** This changes persisted queue data, not `std/jobs` calls. The runtime does not import, execute or clear jobs from an unmarked 0.6.10 queue. A drained queue can still contain history, leases, reservations or indexes.

1. Stop producers and schedules. Drain workers on the old runtime, including delayed jobs and retries. Investigate incomplete work and external effects instead of resubmitting blindly.
2. Stop every old worker and CLI writer. Back up the store and retain its configuration and binary for inspection.
3. Configure a fresh SQLite file or empty dedicated Redis/Valkey database. Move producers, workers and tools together. Do not copy `jobs:*` keys or manufacture a version marker. Verify a new job and a tracked batch before resuming traffic.

The first writer installs a persistent `jobs:format` marker only in an empty job namespace. Redis and Valkey require `GET` and `PTTL` on the marker, `SCAN` on first use of an unmarked database and `SET` for initialization. CLI inspection commands do not create a store or install the marker. For SQLite, initialize the store with a writer before inspecting it. Ordinary `std/kv` data is unchanged. Never mix queue versions.

**Rollback:** stop new writers and account for work and effects since cutover. Use the old binary with its own snapshot, never with the new queue. Restoring a backup does not reverse external effects.

## Optional Redis and Valkey wait limits

`std/kv` accepts a trailing map on `open(url, options)` and `with_store(url, callback, options)`. Set `connect_timeout_ms` for all connection attempts together, `idle_timeout_ms` for silence during an exchange or `operation_timeout_ms` for each whole command or pipeline. You can combine them. Reading or writing Redis bytes restarts only the idle clock. No clock runs between commands. Omitted settings preserve existing waits. The limits belong to that store and apply again after reconnect.

A timeout ends the wait, **not** a write the server already accepted. The client drops the connection without replaying the command. [Check the outcome](../AI_AGENT_GUIDE.md#redis-and-valkey-deadlines) before deciding whether to retry.

## Queue connection setup

`configure_queue` accepts independent Redis and Valkey wait limits. `connect_timeout_ms` covers setup on each open and reconnect. `operation_timeout_ms` covers one queue command or pipeline, and `idle_timeout_ms` limits gaps in protocol progress during it. Existing internal guards can end a wait sooner. No new default applies. Worker coordination, lease renewal and job execution keep their own policies. A timeout does not establish whether a write committed. See [queue configuration](../AI_AGENT_GUIDE.md#queue-configuration).

The jobs CLI and `ntnt worker` require persistent storage. Catching a failed selection and switching to testing mode does not authorize a command on the default queue. Select a persistent store explicitly to recover.

## Cancellation during job KV calls

A persistent worker can now leave a Redis or Valkey `std/kv` call in `perform` or `on_failure` when it detects cancellation or lease loss. The next job can run even if the server never answers the first request. A worker waiting for a shared handle leaves the other caller's operation alone.

The worker does not resend the interrupted command. A write or deletion can still commit after the worker stops waiting. [Check its effects](../AI_AGENT_GUIDE.md#public-kv-interruptions) before resolving the attempt. Ordinary callers and jobs with a live lease have no new default time limit.

## Job entry

A worker can block writing `job.started`. If a force-stop or lease expiry wins while the worker is waiting, it now skips `perform`. The worker verifies the current owner, attempt and active record again before `on_failure`. A queue pause still affects new activations, not an already active attempt.

A worker that knows it never entered the body can return the same job to ready only while it still owns the execution. A rate charge cannot authorize a start in a later window. If the store refuses restoration, the worker leaves the record for recovery. An expired execution is still `outcome_unknown`, not proof that nothing ran. Stopping a job after the entry check cannot undo an external request. No new timeout applies.

## Queue controls and job reads

If a job sends a notification and then `jobs_status()` times out, retrying the job could send it twice. A persistent worker now records `outcome_unknown` if `perform` fails after a Redis or Valkey job-state command timeout. A timeout in `on_failure` also stops replay. Check [the reason and earlier effects](../AI_AGENT_GUIDE.md#public-kv-interruptions) before resolving the attempt. A body that handles the timeout and returns normally still succeeds. No wait limit changed.

A Redis or Valkey pause, resume, retry, cancellation, history deletion or resolution can commit even when its reply is lost or unusable. If `perform` fails after an unconfirmed control write, a persistent worker records `outcome_unknown` with reason `job_control_unconfirmed` instead of repeating the body. A handler interruption uses `on_failure_job_control_unconfirmed`. Check the affected queue or job and any other effects before resolving the attempt. A confirmed rejection or a matching resolution receipt is not an unconfirmed write.

If the previous rate window is unreadable, the worker skips the current charge. A read or charge that crosses the window boundary cannot authorize a start in the next window. On either error, the worker tries to requeue the job while it owns the lease. If the execution lease expires first, recovery records `outcome_unknown`.

SQLite, Redis and Valkey now store a job rate counter and its expiry together. Losing the first reply no longer leaves a permanent key. A later charge keeps the original expiry, and undoing an over-limit charge cannot recreate an expired key. A missing reply does not prove the charge failed: a later admission can still cost another slot. This does not change job execution timeouts or public KV counters.

`list_jobs` and `ntnt jobs list` now fail on a storage read error instead of returning a partial listing. A job that disappeared since the scan is still skipped.

CLI and worker setup do not accept a queue selected inside a failed `configure_queue` call’s arguments. If setup catches the error, explicitly select the intended store before continuing.

## Lease renewal on a shared connection

Redis and Valkey workers normally use a private connection. If that connection cannot open, a worker can run on the same connection producers use. A slow enqueue could then prevent a running job from renewing its lease, even after the server could accept another connection.

During `perform` or `on_failure`, the supervisor can try one temporary connection per job attempt if it cannot acquire the shared lock. On queues with a command or inactivity limit, it can also do so while the shared socket is being replaced. This is only for a renewal that has not yet been sent. The temporary connection handles only renewal for that invocation. Setup and renewal run in the background so a stalled reply cannot delay the supervisor’s next shared attempt. Ending the invocation or returning to the shared connection cancels temporary setup and outstanding I/O. The temporary socket uses bounded setup and command exchanges, with no automatic reconnect. A native DNS lookup may finish later without holding a renewal slot. At most 32 of these optional helpers can run concurrently per process.

No new deadline applies to the producer or job. If neither connection can confirm renewal before expiry, the existing `outcome_unknown` rules still apply to an authorized execution. Cancellation cannot interrupt arbitrary application I/O. SQLite and workers with private connections are unchanged.

## Job worker initialization

The application or `ntnt worker` selects the queue before starting workers. Each new job worker evaluates the entry file and its imports again to load helpers. That pass can no longer switch the application's store, change its lease or retention settings, or clear its captured test jobs. This also applies to workers added by `scale_workers`.

If setup selects several stores, intermediate calls still open those stores so reads and error handling work as before. The final settings must match those selected for that worker. A mismatch fails worker initialization rather than redirecting enqueues. Keep other top-level side effects out of the entry file: a failed start cannot undo application I/O.

`ntnt worker`, `work_jobs()` and `work_async()` wait for every initial worker to load the application before any can claim jobs. `work_async()` returns handles only after that point. Slow setup alone is not a failure. Ctrl-C during this wait stops `ntnt worker`. In `ntnt run`, Ctrl-C exits with status 130. If a caller task is cancelled before the pool starts, `work_jobs()` returns Unit unless an initializer failure is already queued, in which case it raises that failure. `work_async()` raises a startup error without returning handles. A reported failure or caught panic stops startup even if a sibling is still blocked.

There is no fixed time limit for this wait. If setup never returns, the start can remain pending until interrupted, cancelled or another initializer fails. Cancellation prevents claims but cannot interrupt arbitrary application I/O. A blocked initializer can keep a task slot until it returns. Scale-up remains asynchronous. Job timeouts, lease renewal and connection limits are separate.

## Running worker pools

Cancelling a `work_jobs()` caller now stops its own pool cooperatively, including workers added by `scale_workers()`. Previously, after a replacement started, the old caller could shut down the new pool and leave a scaled worker processing the old queue. A replacement keeps control whether it uses the same or a different socket. The old caller no longer waits for the replacement to finish evaluating the entry file. Starting another pool does not itself cancel earlier workers. Saved `work_async()` handles do not stop workers added by scaling. See [embedded pool replacement](../worker-control.md#replacing-an-embedded-pool).

## Public KV interruptions in jobs

Persistent workers now stop automatic replay when `perform` fails after a public Redis/Valkey setup timeout, lost reply or interrupted legacy cleanup. This includes a lost read after an earlier write. A handled interruption followed by a normal body return remains under application control. An error raised by deferred cleanup after an interruption also leaves the attempt unknown.

Check `status: outcome_unknown` and the [specific reason](../AI_AGENT_GUIDE.md#public-kv-interruptions). An `on_failure_` reason means the handler also needs inspection. A handler panic or KV interruption there blocks repetition of both blocks. Upgrade workers together and verify external effects before resolving a batch member. No new timeout or storage migration.

## Explicit job timeouts

**Changed retry behavior.** A persistent worker used to treat a job reaching its configured `timeout` as an ordinary failure, even if the body had already succeeded. It now records `outcome_unknown` with reason `job_timeout`, without running `on_failure`, retrying or settling a batch member. Monitor `job.outcome_unknown` and [verify effects before resolution](../AI_AGENT_GUIDE.md#resolving-an-uncertain-attempt). An unresolved member keeps its batch open. Legacy split-counter members remain inspection-only.

Upgrade workers together. The stored positive limit still counts seconds and is checked after `perform` returns. There is no new timer or default limit. This does not interrupt blocked I/O, time the failure handler or change how ordinary operation errors are retried.

## Redis and Valkey KV deadlines

By default, the 10-second `std/kv` connection budget for `open()` and `with_store()` now includes host trust, DNS, TCP, TLS and setup. Ordinary plaintext connections get a fresh budget per additional address. TLS shares one budget across addresses. This is a setup limit, not a command limit. By default ordinary established commands and pipelines can still wait indefinitely, including after reconnect.

For multi-address plaintext hosts, check each endpoint before upgrading. A partial reply during setup that includes login, protocol negotiation or database selection now stops the attempt rather than risk hiding a refusal. A partial reply to metadata-only setup (RESP2 without a password on database 0) still permits failover on transport loss or timeout if the next address has budget. With `connect_timeout_ms`, all addresses share a single budget.

Test connection setup before upgrading: separate waits that each fit in 10 seconds may now exceed the combined budget. On connection loss, the client discards the socket without resending a command. A later call can reconnect. A write may already have committed; check its outcome before repeating it. See [KV recovery](../AI_AGENT_GUIDE.md#redis-and-valkey-deadlines) for legacy type lookups and cleanup after a confirmed write. No data migration is required. SQLite and internal job stores retain their existing timeout policies.

## Redis and Valkey auth storage

Redis and Valkey are the sole store for sign-in state when selected. If storage is unavailable, new sign-ins can fail instead of continuing on a single process. Check store availability and permissions before restarting workers. Restart sign-in after a storage failure: a write or consume may have completed even without a reply. `GETDEL` uses the legacy atomic script only when the server explicitly reports that the command is unknown.

The key format, TTLs, explicit memory mode and SQL fallback policies are unchanged.

## Redis and Valkey sign-in deadlines

Individual session lookups, session creation and rotation, OAuth state and exchange records, challenge creation, lookup and consumption, and magic-link rate counters now use the [same connection budgets as startup](#redis-and-valkey-auth-startup). Each command has another 10 seconds to send the request and receive the complete reply. This is not a limit on the whole sign-in. Check backend latency before upgrading: a slow command can now time out even if bytes keep arriving.

NTNT closes the connection without retrying a timed-out command. A write or consume may already have taken effect. Session listing (`user_sessions`), refresh writes, revocation and other auth operations retain their previous timeouts, as do internal job stores.

## Redis and Valkey auth startup

`enable_auth()` now counts host trust, DNS, TCP, TLS and login against a 10-second connection budget. TLS shares that budget across addresses and uses the first TCP peer, matching live auth. Ordinary plaintext connections get a fresh budget for each additional address. Each `PING`, `SCAN` page and legacy cleanup `DEL` gets a separate 10 seconds, even if the server sends its reply a byte at a time.

If initialization times out, fix the connection before starting again. NTNT does not retry a command or switch to in-memory storage. A deletion may already have taken effect; a new startup scans for remaining legacy keys.

## Redis and Valkey job-store reconnects

A Redis or Valkey job store now drops a failed connection before starting a replacement, whether the failure came from an ordinary command or a conditional job-state operation. This covers I/O errors and malformed protocol replies. A failed atomic pipeline can also leave the stream unusable. The background connector uses the original store’s host, database and TLS settings. Only one reconnect runs per store. Closing the store during setup discards the late connection.

Calls on the same handle fail during reconnection. If the connector fails, a later call can start another attempt but will not send its command. A new operation can use the replacement once it is ready. No command is replayed by the connector: a write may already have committed. This change adds no deadline and does not alter the separate public `std/kv` connection policy.

## Shared queue status

`ntnt jobs status queue.tnt --json` and `jobs_status()` in `std/jobs` report shared queue state, not per-process worker counters. [Check each metric’s quality](../AI_AGENT_GUIDE.md#shared-queue-status) before using its value. A missing SQLite queue is an error, not a newly created empty queue. Use a trusted configuration-only file that writes nothing to stdout.

The default text layout is retained. Both forms read a job and its lease together. Legacy force-cancellations with signs of execution count as unknown; legacy `failed` jobs count separately when present. Invalid or mismatched records contribute to unreadable counts. A failed store walk fails the request. An unavailable lease index leaves status and due-work counts usable. Redis/Valkey status readers need `EVAL` or `EVAL_RO` on job/lease keys for the no-writes pair read. **This applies to existing text monitoring too.** Test both formats as the monitoring account against a nonempty queue before cutover; an empty store or successful setup probe does not exercise that permission. Grant key-scoped `EVAL_RO` if needed. Rust embedders using exhaustive `JobStatusCounts` literals must include `failed`.

Queue CLI commands now reject a top-level `Result::Err` from setup instead of continuing with a potentially different store.

## Explicit job resolution

After independently verifying the outcome of an interrupted execution, pass its `observation_id`, `success` or `non_success`, actor and reason to `resolve_job` or `ntnt jobs resolve`. An evidence reference is optional. Never use a timeout alone. Resolution does not retry the job. Success preserves uniqueness; `resolved_non_success` is a separate terminal job and batch outcome, not a dead job. Update status consumers and all queue writers together.

`job_resolution` and `ntnt jobs resolution` read the decision receipt even after job history is cleared. The default is 90 days; `retention.resolution_days` stays finite even with ordinary history expiry disabled. Authorize access to these records separately. [Review the decision contract and store permissions](../AI_AGENT_GUIDE.md#resolving-an-uncertain-attempt) before enabling operator writes. Inspection also needs `EXISTS` on active, lease authorization and pending keys.

**Rollback:** Keep a compatible binary and configuration-only file for read-only `jobs reconciliation` and `jobs resolution` against the original store. Before enabling resolution, verify both reads on a disposable queue with a retained non-success. Older tools can reject `resolution_days`, miss non-success counts, report those records as unreadable or lack receipt lookup entirely. Stopping new writers does not change that. Never delete decisions to make an old scan pass or downgrade writers over new outcomes.

## Reconciliation inspection

`job_reconciliation()` in `std/jobs` and `ntnt jobs reconciliation queue.tnt` return the same versioned, read-only view. Use an optional `job_id` (`--job-id`) to inspect a specific unknown attempt. For discovery, follow `next_cursor` until null, including across empty pages, and check `unreadable`. Use a trusted configuration-only file with no stdout. The CLI opens existing SQLite queues read-only. Native callers retain their application’s normal configured-store initialization and expiry maintenance. Redis/Valkey inspection needs `EVAL_RO` and discovery needs `SCAN`. See [inspection and permissions](../AI_AGENT_GUIDE.md#read-only-reconciliation). This does not resolve or retry jobs, add a remote endpoint or change retention.

## Live job worker statistics

On Unix, `ntnt workers status --json` reports each worker process separately. Check how many workers are running or active in each band, successful and failed executions, average duration and Redis transaction conflicts. With 0.6.11 workers the command reads process counters without querying the queue store. Older workers can still read the store and report no PID or sample time. The default table is unchanged.

## Job admission

**Parent retry policy.** If a persistent job fails after an unconfirmed child
publication or a bulk call fails after creating children, the worker preserves
`outcome_unknown` instead of replaying the parent. This covers unconfirmed
tracked additions and seals. Read
[child admission evidence](../AI_AGENT_GUIDE.md#child-admission-in-a-persistent-job)
before resolving. Check both blocks for an `on_failure_` reason. Upgrade workers
and readers together: older workers can still retry and older readers may not
show the evidence. The `child_admissions` job option is now reserved.

`enqueue`, `enqueue_in`, `enqueue_at` and each `enqueue_batch` item now publish the job, its ready entry and any uniqueness reservation together. A failed insert no longer leaves a reservation that makes the next submission appear successful. A duplicate returns the prior ID without extending its window. A lost response is not retried as a fresh submission. If admission is unconfirmed, inspect the job and effects before retrying. Bulk calls validate arguments first but can commit a prefix on storage failure. Tracked batches use the separate rules below.

Uniqueness reservations carry a tagged owner (`v1:<id>`). Only a valid receipt proves admission. Use NTNT as the sole writer of the queue keys. Custom triggers that change queue rows bypass the protocol.

Move job options that collide with internal fields such as `id`, `status`, `payload`, `batch_id` and names beginning with `_` into the job payload. Those option names now fail at registration. Omit `unique` to disable deduplication, or specify positive integer seconds. Ordinary unique jobs reject payload values that would silently become null, such as `Some(...)`; unwrap them before enqueueing.

## Tracked batches

`enqueue(b, ...)` buffers JSON maps in memory. On persistent stores, `seal(b)` commits the summary, jobs, ready entries and uniqueness reservations together. Repeated unique submissions in the buffer admit one member. `enqueue_into` adds a member and updates the same summary, or rejects the add if closure won. A rejected seal publishes nothing. An **unconfirmed** seal or add might have committed: inspect the batch ID or candidate job ID and downstream effects. Do not submit a replacement blindly.

- Limit a new seal to 256 buffered inputs and 1 MiB of buffered JSON. The encoded summary, distinct member records, pending keys and uniqueness keys must also fit in 1 MiB. A dynamic add has the same encoded member budget. Split larger imports before buffering. The limits do not apply to ordinary `enqueue` or `enqueue_batch`. Testing mode captures jobs, not durable admission.
- Unsettled summaries no longer expire after 30 days. This includes unknown execution. Completed summaries expire after 24 hours. Age expiry counts as finished under `expired`, never as success. Retrying a dead member detaches it from its old batch. An automatic retry stays in the batch. Internal notification jobs are records, not application callback execution or a guarantee of external delivery.
- Redis/Valkey workers and operators who cancel tracked jobs must be able to update the batch summary and publish internal notifications. Allow the notification job keys and `jobs:pending:50:*:cb-*` across all timestamps. Activation checks publication permissions with a sample pending timestamp before running a member. Settlement checks the actual keys at publication. Processing those notifications needs normal worker permissions too, including writing their leases; activation does not check that separate step.
- A permission denial before execution leaves an unstarted claim for lease recovery rather than holding the worker. Fix permissions before retrying. An operator cancellation that returns an error has **not** confirmed a stop: the job can still run. Inspect its current state and retry with settlement authority. Keep permissions stable while jobs run: revocation or storage loss after authorization can still leave an unknown outcome.
- Batches use one versioned summary. The runtime does not read or update separate legacy counts. Use the [fresh-store upgrade](#breaking-change-persistent-job-stores) above.

## Worker queue selection

A worker now skips excluded jobs without claiming and returning them. Priority and scheduling apply among eligible jobs in the worker’s band. Omitting `queues` permits all queues; an empty list selects none. A durable pause blocks new execution authorizations, not work already authorized. A matching, due job can still age-expire while paused. Observe `queue.paused` and `queue.resumed` instead of repeated `job.queue_paused` events.

SQLite builds queue-specific ordering in transactions of up to 128 rows, loading job data only for waiting entries. Redis/Valkey build it during ready-index initialization. The index can be rebuilt within a supported store; it is not an upgrade mechanism.

**Review Redis/Valkey reader permissions before upgrading.** The existing `jobs:ready` sorted set now contains queue names (hex-encoded, not private) and due/expiry ordering information linked to job IDs. Its cardinality is **not** the pending count. Restrict index readers to principals allowed that metadata, including monitoring accounts. Workers need read access to `jobs:paused:*`, waiting jobs and their primaries, including during initialization.

A worker without a filter normally uses the global order. When a paused job blocks that order, it can visit every distinct waiting queue. Steady-state selection cost depends on queue count and priority range rather than skipped backlog depth. Redis compares the queue heads in one script. New submissions must decode after wrapping in the stored job record; excessively nested inputs may now fail admission.

Do not alternate versions on a live queue. For rollback use the pre-upgrade snapshot and reconcile subsequent effects.

## Queue operations

Redis and Valkey workers can now renew an active lease while a claim or recovery on another connection waits for a reply. Renewal still checks ownership and expiry at commit. A blocked connection can still delay work that shares it. No lease settings or network timeouts changed.

Use a configuration-only entry point with `ntnt jobs`. Worker setup, job CLI setup and hot reload reject top-level calls to `pause_queue`, `resume_queue`, `cancel_job`, `retry_job`, `resolve_job` and `delete_jobs`, including aliases. Move them to handlers, job bodies or standalone operator scripts. Automatically discovered library and middleware load errors now fail setup rather than silently omitting the module. Other application code still runs during setup. A source evaluation error fails [initial worker setup](#job-worker-initialization) before the pool can claim jobs. A normal script's original top-level effects are not rolled back.

`jobs cancel --force` and `cancel_job` with `force: true` now revoke the active worker's lease and record `outcome_unknown`, not `cancelled`. A successful stop does not prove an external effect stopped. Uniqueness keeps its existing deadline, the member stays unsettled and the record gets no history TTL. Missing leases on active or claimed jobs are also treated as unknown. Do not retry, cancel or clear these outcomes; inspect the downstream operation. Reconciliation remains separate. Scripts must check `job_status` after a forced `Ok(true)`: the Boolean means the request was applied, not that the job reached terminal cancellation.

**Rollback:** never grant an older writer access to a new queue, even after uniqueness windows expire. Preserve unresolved attempts and decision receipts with their matching reader.

`jobs clear` and `delete_jobs` accept only `completed`, `cancelled`, `dead`, `expired` and `resolved_non_success`. Legacy cancellations with an executing or unknown phase are skipped; previously assigned TTLs do not change. Cancel specific waiting jobs instead of clearing queues. Age means time since creation. The prompt confirms the filter, not an estimate. Each deletion checks the observed version and skips changed or leased records. A storage failure can leave earlier deletions committed.
