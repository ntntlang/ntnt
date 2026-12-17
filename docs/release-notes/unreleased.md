# Unreleased

## Batch completion

When a job succeeds, dies or is cancelled, SQLite and Redis/Valkey now save the terminal record, update batch counters and queue any due callbacks in one transaction. If the store rejects a callback write, it also rejects the terminal write. A lost acknowledgement cannot publish another callback when the worker confirms that same write. This protects queue state, not external side effects performed by a callback. Jobs with an unknown execution outcome still need operator attention.

If the store keeps rejecting a worker’s terminal write until its lease expires, recovery records `outcome_unknown`. Inspect the job and its external effects before intervening. Acknowledgement loss can also leave gaps in the event log: check durable batch state rather than treating a missing event as permission to replay. Retrying a dead job does not add it to the batch a second time.
