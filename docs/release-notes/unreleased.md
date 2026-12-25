# Unreleased

## Breaking change: default request body limit

A request body can now be up to 2MB by default, down from 10MB. Larger requests get `413` before middleware or the handler runs. This affects apps that accept photos, attachments, resumes or large JSON without setting a limit. Apps that set `NTNT_MAX_BODY_SIZE` keep their limit, and so do routes that set `max_body`.

**Before you upgrade,** give each route that needs more its own limit:

```ntnt
post("/apply", submit_application, map { "max_body": "10MB" })
```

In a route file, use `export let max_body_post = "10MB"`. A multipart form counts as one body, so allow for every file in it plus the other fields. Base64 in JSON adds about a third. To restore the old default for the whole app, set `NTNT_MAX_BODY_SIZE=10MB`.

A refused request logs `Request body too large` with its method and path. For large files, [`body: "file"`](../AI_AGENT_GUIDE.md#request-limits-and-binary-uploads) streams the upload to disk instead of holding it in memory. Those routes use the same 2MB default unless they set `max_body`.

## Route defaults

`req.path` now has repeated slashes collapsed, so middleware and handlers read the same path the router matches: `//api///items` arrives as `/api/items`. A trailing slash is kept, and `req.url` still holds the request target as sent. Code that needs the unmodified path should read `req.url`.

## Lower memory use

A handler that parsed 1 MB of ordinary JSON records used about 32 MB at its peak. It now uses about 13 MB and finishes in about half the time. You do not need to change any code, and parsed values are the same as before.

- **Unwrapping moves the value.** `let data = parse_json(req) otherwise { ... }` used to copy the whole result to take it out of `Ok`. The same applied to `return ... otherwise`, `unwrap()`, `??` and `?`, for any `Result` or `Option`. Unwrapping a variable still copies it, because the variable keeps its value.
- **Values are smaller.** Every value took 152 bytes on 64-bit systems, including each number in an array. Values now take 80, so large arrays and maps use less memory wherever they come from.
- **JSON is read directly into NTNT values.** `parse_json` from `std/json` and `std/http/server` no longer builds an intermediate copy.

Calling a function no longer copies its definition. A loop making 300,000 calls to a small function took about a third less time.

See the [0.6.11 release notes](v0.6.11.md).
