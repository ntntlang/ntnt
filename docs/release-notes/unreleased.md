# Unreleased

If the host sets `NTNT_ENV=production` but an app loads a `.env` that sets `NTNT_ENV=development`, `load_env` now writes one warning to stderr naming both values. The file still takes precedence. Hosts that leave `NTNT_ENV` unset, or set it to the same value as the file, stay quiet (#409).

Routes declared inside `server { }` now work in `ntnt test`, on secondary HTTP workers, and after a development reload. Reloading replaces the handler on the existing listener. Adding or removing file routes and editing middleware no longer drops the block’s routes or middleware. If a middleware module fails to load, rediscovery keeps the last working setup; at startup the load error is reported instead of silently skipping the module (#397).

A literal route such as `/items/latest` takes precedence over `/items/{id: Int}` in either registration order. An invalid integer still yields `400` if the rest of the path matches the typed route and there is no more specific match.

See [NTNT v0.6.7](v0.6.7.md) for the release announcement and upgrade guidance.
