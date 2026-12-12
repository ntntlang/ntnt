# Unreleased

If the host sets `NTNT_ENV=production` but an app loads a `.env` that sets `NTNT_ENV=development`, `load_env` now writes one warning to stderr naming both values. The file still takes precedence. Hosts that leave `NTNT_ENV` unset, or set it to the same value as the file, stay quiet (#409).

Routes declared inside `server { }` now work in `ntnt test`, on secondary HTTP workers, and after a development reload. Reloading replaces the handler on the existing listener. Adding or removing file routes and editing middleware no longer drops the block’s routes or middleware. If a middleware module fails to load, rediscovery keeps the last working setup; at startup the load error is reported instead of silently skipping the module. Call `new_server()` before `routes()`, not inside a discovered module: resetting the server during discovery now raises an error (#397).

When a typed route matches the path shape, the route with the most literal segments wins. For example, `/items/latest` beats `/items/{id: Int}`, and `/x/{id: Int}/k` beats `/x/{a}/{b}` in either order. `/x/abc/k` then returns `400` rather than falling through to the broader handler. Ties and matches without typed parameters still use registration order.

See [NTNT v0.6.7](v0.6.7.md) for the release announcement and upgrade guidance.
