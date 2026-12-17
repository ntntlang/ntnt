# Unreleased

## Memory used by file routes

With `routes("routes")`, every page used to keep a separate copy of each sibling library's exports, even if it never read them. Pages in the same worker now share the storage for plain data such as arrays of records and lookup maps. Functions, resource handles and collections containing them stay on the existing path. Assignments remain local to the file.

This reduces memory held at startup. Reading a namespace can still copy data, and workers remain independent. No application changes are required.

## Full reloads in development

When a change to the main file or one of its imports causes a full rebuild, NTNT now collects unreachable scopes from the previous setup instead of waiting for a later collection. This also applies when the new setup fails after replacing the old one. Callbacks that are still in use keep their captured values.

If setup fails, dynamic requests still return 503 until the code is repaired. The listener can still serve its last published static files. It keeps a `TempDir` that backs a static mount alive until the mount is replaced or the listener exits. An explicit `temp_close` still closes the directory.

Editing a single page without a full rebuild does not trigger this extra collection. Production mode does not hot-reload.
