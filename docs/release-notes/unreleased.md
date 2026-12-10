# Unreleased

## Time zones

`std/time` now uses bundled IANA 2026f rules rather than 2025b. `to_timezone` and `format_in` still work without host zoneinfo files. Local clock times, offsets, or abbreviations for some places may change (for example, Vancouver stays on UTC−07 in winter starting in 2026). Stored timestamps are unchanged.

See [NTNT v0.6.7](v0.6.7.md) for the release announcement and upgrade guidance.
