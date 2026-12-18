# Unreleased

## Live job worker statistics

On Unix, `ntnt workers status --json` reports each worker process separately. Check how many workers are running or active in each band, successful and failed executions, average duration and Redis transaction conflicts. With 0.6.11 workers the command reads process counters without querying the queue store. Older workers can still read the store and report no PID or sample time. The default table is unchanged.

## Job admission

`enqueue`, `enqueue_in`, `enqueue_at` and each `enqueue_batch` item now publish the job, its ready entry and any uniqueness reservation together. A failed insert no longer leaves a reservation that makes the next submission appear successful. A duplicate returns the prior ID without extending its window. A lost response is not retried as a fresh submission. If admission is unconfirmed, inspect the job and effects before retrying. Bulk calls validate arguments first but can commit a prefix on storage failure; tracked batches (`seal` and `enqueue_into`) retain their existing behavior.

**Upgrade producers, workers and queue tools together.** New uniqueness reservations store a tagged owner (`v1:<id>`). A legacy reservation without matching ready or leased work yields an unconfirmed result until expiry. Before a downgrade, stop new writes and wait for all live tagged `jobs:unique:*` values to expire; history cleanup does not remove them. Older binaries can return the tag as part of a job ID and miss the matching release. Don't delete reservations to force rollback. Use NTNT as the sole writer of the queue keys; custom triggers that change queue rows bypass the protocol.

Move job options that collide with internal fields such as `id`, `status`, `payload`, `batch_id` and names beginning with `_` into the job payload. Those option names now fail at registration. Omit `unique` to disable deduplication, or specify positive integer seconds. Ordinary unique jobs reject payload values that would silently become null, such as `Some(...)`; unwrap them before enqueueing.

## Queue operations

Use a configuration-only entry point with `ntnt jobs`. Worker setup, job CLI setup and hot reload reject top-level calls to `pause_queue`, `resume_queue`, `cancel_job`, `retry_job` and `delete_jobs`, including aliases. Move them to handlers, job bodies or standalone operator scripts. Other application code still runs during setup.

`jobs cancel --force` and `cancel_job` with `force: true` now revoke the active worker's lease and record `outcome_unknown`, not `cancelled`. A successful stop does not prove an external effect stopped. Uniqueness keeps its existing deadline, the member stays unsettled and the record gets no history TTL. Missing leases on active or claimed jobs are also treated as unknown. Do not retry, cancel or clear these outcomes; inspect the downstream operation. Reconciliation remains separate.

`jobs clear` and `delete_jobs` accept only `completed`, `cancelled`, `dead` and `expired`. Cancel specific waiting jobs instead of clearing queues. Age means time since creation. The prompt confirms the filter, not an estimate. Each deletion checks the observed version and skips changed or leased records. A storage failure can leave earlier deletions committed.
