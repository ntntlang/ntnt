# Unreleased

## Live job worker statistics

On Unix, `ntnt workers status --json` reports each worker process separately. Check how many workers are running or active in each band, successful and failed executions, average duration and Redis transaction conflicts. With 0.6.11 workers the command reads process counters without querying the queue store. Older workers can still read the store and report no PID or sample time. The default table is unchanged.
