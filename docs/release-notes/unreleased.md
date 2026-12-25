# Unreleased

## Route defaults

`req.path` now has repeated slashes collapsed, so middleware and handlers read the same path the router matches: `//api///items` arrives as `/api/items`. A trailing slash is kept, and `req.url` still holds the request target as sent. Code that needs the unmodified path should read `req.url`.

## Lower memory use

A handler that parsed 1 MB of ordinary JSON records used about 32 MB at its peak. It now uses about 13 MB and finishes in about half the time. You do not need to change any code, and parsed values are the same as before.

- **Unwrapping moves the value.** `let data = parse_json(req) otherwise { ... }` used to copy the whole result to take it out of `Ok`. The same applied to `return ... otherwise`, `unwrap()`, `??` and `?`, for any `Result` or `Option`. Unwrapping a variable still copies it, because the variable keeps its value.
- **Values are smaller.** Every value took 152 bytes on 64-bit systems, including each number in an array. Values now take 80, so large arrays and maps use less memory wherever they come from.
- **JSON is read directly into NTNT values.** `parse_json` from `std/json` and `std/http/server` no longer builds an intermediate copy.

Calling a function no longer copies its definition. A loop making 300,000 calls to a small function took about a third less time.

See the [0.6.11 release notes](v0.6.11.md).
