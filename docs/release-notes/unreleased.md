# Unreleased

If the host sets `NTNT_ENV=production` but an app loads a `.env` that sets `NTNT_ENV=development`, `load_env` now writes one warning to stderr naming both values. The file still takes precedence. Hosts that leave `NTNT_ENV` unset, or set it to the same value as the file, stay quiet (#409).

Routes declared inside `server { }` now work in `ntnt test`, on secondary HTTP workers, and after a development reload. Reloading replaces the handler on the existing listener (#397).

See [NTNT v0.6.7](v0.6.7.md) for the release announcement and upgrade guidance.
