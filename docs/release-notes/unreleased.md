# Unreleased

## Memory used by file routes

With `routes("routes")`, every page used to keep a separate copy of each sibling library's exports, even if it never read them. Pages in the same worker now share the storage for plain data such as arrays of records and lookup maps. Functions, resource handles and collections containing them stay on the existing path. Assignments remain local to the file.

This reduces memory held at startup. Reading a namespace can still copy data, workers remain independent, and development reloads can still retain old scopes. No application changes are required.
