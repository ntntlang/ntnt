# Unreleased

## Live job worker statistics

On Unix, `ntnt workers status --json` reports each worker process separately. Check how many workers are running or active in each band, successful and failed executions, average duration and Redis transaction conflicts. With 0.6.11 workers the command reads process counters without querying the queue store. Older workers can still read the store and report no PID or sample time. The default table is unchanged.

## Job admission

`enqueue`, `enqueue_in`, `enqueue_at` and each `enqueue_batch` item now publish the job, its ready entry and any uniqueness reservation together. A failed insert no longer leaves a reservation that makes the next submission appear successful. A duplicate returns the prior ID without extending its window. A lost response is not retried as a fresh submission. If admission is unconfirmed, inspect the job and effects before retrying. Bulk calls validate arguments first but can commit a prefix on storage failure; tracked batches (`seal` and `enqueue_into`) retain their existing behavior.

**Upgrade producers, workers and queue tools together.** New uniqueness reservations store a tagged owner (`v1:<id>`). A legacy reservation without matching ready or leased work yields an unconfirmed result until expiry. Before a downgrade, stop new writes and wait for all live tagged `jobs:unique:*` values to expire; history cleanup does not remove them. Older binaries can return the tag as part of a job ID and miss the matching release. Don't delete reservations to force rollback. Use NTNT as the sole writer of the queue keys; custom triggers that change queue rows bypass the protocol.

Move job options that collide with internal fields such as `id`, `status`, `payload`, `batch_id` and names beginning with `_` into the job payload. Those option names now fail at registration. Omit `unique` to disable deduplication, or specify positive integer seconds. Ordinary unique jobs reject payload values that would silently become null, such as `Some(...)`; unwrap them before enqueueing.

## Queue operations

Use a configuration-only entry point with `ntnt jobs`. Worker setup, job CLI setup and hot reload reject top-level calls to `pause_queue`, `resume_queue`, `cancel_job`, `retry_job` and `delete_jobs`, including aliases. Move them to handlers, job bodies or standalone operator scripts. Automatically discovered library and middleware load errors now fail setup rather than silently omitting the module. Other application code still runs during setup. Initial `work_async` and `work_jobs` pools now wait for all workers to load the source before claiming. A replay error or a shared 10-second setup timeout fails startup. A normal script's original top-level effects are not rolled back.

`jobs cancel --force` and `cancel_job` with `force: true` now revoke the active worker's lease and record `outcome_unknown`, not `cancelled`. A successful stop does not prove an external effect stopped. Uniqueness keeps its existing deadline, the member stays unsettled and the record gets no history TTL. Missing leases on active or claimed jobs are also treated as unknown. Do not retry, cancel or clear these outcomes; inspect the downstream operation. Reconciliation remains separate. Scripts must check `job_status` after a forced `Ok(true)`: the Boolean means the request was applied, not that the job reached terminal cancellation.

**Rollback:** do not give older workers, producers or queue tools write access while unresolved attempts remain. They can erase or reclassify the evidence. Expiring uniqueness tags is necessary but not sufficient for a downgrade. Stay upgraded until the outcomes have been reconciled or restore a known-safe backup with separate accounting for intervening effects.

`jobs clear` and `delete_jobs` accept only `completed`, `cancelled`, `dead` and `expired`. Legacy cancellations with an executing or unknown phase are skipped; previously assigned TTLs do not change. Cancel specific waiting jobs instead of clearing queues. Age means time since creation. The prompt confirms the filter, not an estimate. Each deletion checks the observed version and skips changed or leased records. A storage failure can leave earlier deletions committed.

## Worker queue selection

Workers no longer claim and return jobs just because they belong to an excluded or paused queue. Priority applies among eligible jobs in the worker's band. Pausing prevents new execution authorizations, not the completion of already authorized work. Due jobs can still expire while paused. Use `queue.paused` and `queue.resumed` for changes in queue state; workers no longer emit `job.queue_paused` on repeated polls.

A worker that expires a tracked member now reports that outcome to the existing batch coordinator. `batch_status` and batch detail report `expired` separately from `cancelled` or `dead`; expiry counts toward completion, not success. When counter keys expire before the batch metadata, the next update seeds missing counters from the last saved values. It does not overwrite live counters or reconstruct unsaved updates.

**Batch limitation:** membership, outcome counts, closure and notification are still separate writes. A concurrent add or a second finisher can race completion, leaving incorrect totals or an incomplete notification. A stop after closure can lose the internal completion record. Do not rely on a completion event as proof that every member settled.

Upgrade all queue writers together, including CLI tools. Back up the store first and allow extra time and space for a secondary index of waiting jobs. SQLite populates it on the first queue-specific selection, committing up to 128 entries at a time so other workers can renew their leases. Redis and Valkey populate it during ready-index initialization; allow the existing job ACLs on `jobs:dispatch:v1` as well as reads of `jobs:paused:*`. Normal operation maintains the index alongside the original pending keys. No application migration is needed.

Older writers do not maintain the new index. In addition to the rollback restrictions above, use a pre-upgrade snapshot for rollback and account separately for intervening effects. Do not switch back and forth on a live store: a later upgrade could otherwise treat an outdated index as complete.
