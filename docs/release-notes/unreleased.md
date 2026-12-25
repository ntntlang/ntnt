# Unreleased

## Route defaults

`req.path` now has repeated slashes collapsed, so middleware and handlers read the same path the router matches: `//api///items` arrives as `/api/items`. A trailing slash is kept, and `req.url` still holds the request target as sent. Code that needs the unmodified path should read `req.url`.

See the [0.6.11 release notes](v0.6.11.md).
