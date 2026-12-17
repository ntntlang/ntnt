# Unreleased

## Memory used by file routes

With `routes("routes")`, every page used to keep a separate copy of each sibling library's exports, even if it never read them. Pages in the same worker now share plain data such as arrays of records and lookup maps. They also share the parsed code of directly exported functions from the same library revision. Each function keeps its original captures. Resource handles and collections containing functions or handles stay on the existing path. Assignments remain local to the file.

This reduces memory held at startup in production and development. Reading a namespace can still copy data and function bodies. Explicit imports are unchanged and workers remain independent. No application changes are required.

## Development reloads

On a single-worker development server, replacing the application setup or rediscovering a route directory now gives the interpreter a chance to reclaim discarded data and closures immediately. This includes failed setup attempts, which can run again on the next request even without another save. A single-page edit in place does not trigger the extra work.

The extra pass leaves live captures and groups of scopes holding native resources alone. For example, creating a temporary directory in every setup can still retain memory until ordinary collection. Production and multiworker servers do not use the extra pass.
