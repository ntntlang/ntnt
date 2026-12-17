# Unreleased

## Live job worker statistics

On Unix, `ntnt workers status --json` reports each worker process separately. Check how many workers are running or active in each band, successful and failed executions, average duration and Redis transaction conflicts. With 0.6.11 workers the command reads process counters without querying the queue store. Older workers can still read the store and report no PID or sample time. The default table is unchanged.

## Batch completion

When a batch job succeeds, dies or is cancelled, SQLite and Redis/Valkey now commit its terminal record, the batch counters, any closure and each callback the result makes due in one transaction. The callback is first recorded as owed. The worker then queues the callback job in a second transaction, which also removes the owed record. If the store rejects the callback job, the finished job keeps its result and the callback stays owed. Workers try again when they start and every few seconds between jobs. `ntnt jobs batch app.tnt <batch-id>` shows such a callback as `owed (not yet queued)`.

Each callback is queued at most once per batch. A lost acknowledgement, a competing worker, a manual retry or expired job history cannot queue it again or count a job twice. Queuing an owed callback never runs a job again. This protects queue records, not external side effects performed by a callback.

Three failures look different:

- **The store rejects the terminal transaction**, for example because it is full: nothing about the job is saved. The worker retries only the write. If its lease expires first, recovery records `outcome_unknown` as before. Inspect the job and its external effects before intervening.
- **The store rejects or loses the callback job** after the terminal commit, for example because it filled up or became unavailable: the callback stays owed and is queued once the store accepts writes again.
- **An owed record cannot be read as a callback job**: workers leave it in place, report it as unreadable and move on to other callbacks. Inspect or remove it by hand.

Owed callbacks live under `jobs:callback_owed:<batch-id>:<callback>`. On Redis/Valkey, the sorted set `jobs:callback_owed` indexes them. They have no TTL. Upgrade all workers together: earlier workers do not queue owed callbacks. Before downgrading, run an upgraded worker until none remain. On SQLite, no `_kv` key should start with `jobs:callback_owed:`. On Redis/Valkey, `ZCARD jobs:callback_owed` should return 0.

Acknowledgement loss can leave gaps in the event log: check durable batch state rather than treating a missing event as permission to replay. Retrying a dead job does not add it to the batch a second time.
