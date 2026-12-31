# NTNT Documentation Index

This index lists all current, maintained documentation for the NTNT programming language.

## Getting Started

| Document | Description |
|----------|-------------|
| [README](../README.md) | Project overview, installation, quick start |
| [AI Agent Guide](AI_AGENT_GUIDE.md) | Comprehensive language guide and syntax reference |
| [Whitepaper](../whitepaper.md) | Theoretical foundations and motivation |

## Reference (Auto-Generated)

These documents are auto-generated from TOML source files. Regenerate with: `ntnt docs --generate`

| Document | Description |
|----------|-------------|
| [Standard Library Reference](STDLIB_REFERENCE.md) | All stdlib functions and builtins |
| [Syntax Reference](SYNTAX_REFERENCE.md) | Keywords, operators, types, templates |
| [IAL Reference](IAL_REFERENCE.md) | Intent Assertion Language primitives and terms |

Source files:
- Stdlib functions: `// @ntnt` comments in `src/stdlib/*.rs` and `src/interpreter.rs`
- [syntax.toml](syntax.toml) - Language syntax
- [ial.toml](ial.toml) - IAL specification

## Development Guides

| Document | Description |
|----------|-------------|
| [AI Agent Guide](AI_AGENT_GUIDE.md) | Critical syntax rules for AI-assisted development |
| [Deployment Guide](DEPLOYMENT_GUIDE.md) | Docker, workers, scaling, Cloudflare, production setup |
| [Architecture](../ARCHITECTURE.md) | System design and implementation details |
| [Language Overview](ntnt_language_overview.md) | High-level feature summary |

## Project

| Document | Description |
|----------|-------------|
| [1.0 milestone](https://github.com/ntntlang/ntnt/milestone/6) | What we want to finish before 1.0 |
| [v0.6.13 Release Notes](release-notes/v0.6.13.md) | Safer data writes, exact Redis counters and concurrent tasks with `gather()` |
| [v0.6.12 Release Notes](release-notes/v0.6.12.md) | Steadier servers under load, safer sign-in and faster pages |
| [v0.6.11 Release Notes](release-notes/v0.6.11.md) | Fresh job stores, outcome reconciliation and optional Redis and Valkey wait limits |
| [v0.6.10 Release Notes](release-notes/v0.6.10.md) | Lower memory use for file routes and earlier cleanup on development reloads |
| [v0.6.9 Release Notes](release-notes/v0.6.9.md) | Job scheduling and recovery, PostgreSQL connection deadlines and OAuth redirects |
| [v0.6.8 Release Notes](release-notes/v0.6.8.md) | Streaming uploads and downloads, signed-in Intent journeys and HTTP test compatibility |
| [v0.6.7 Release Notes](release-notes/v0.6.7.md) | JSON and email security fixes, Redis update, bundled IANA 2026f rules |
| [v0.6.6 Release Notes](release-notes/v0.6.6.md) | OAuth validation, upload memory and limits, and PostgreSQL and SQLite migration recovery |
| [v0.6.5 Release Notes](release-notes/v0.6.5.md) | Database migrations for more SQLite and PostgreSQL schemas, safer PostgreSQL replay and a security update |
| [v0.6.4 Release Notes](release-notes/v0.6.4.md) | Safer database migrations and adoption, runtime error locations and a security update |
| [v0.6.3 Release Notes](release-notes/v0.6.3.md) | Security fixes and verified TLS for PostgreSQL and Redis |
| [v0.6.2 Release Notes](release-notes/v0.6.2.md) | Database setup (`ntnt db init`/`new`), PostgreSQL TLS and migration time limits |
| [v0.6.1 Release Notes](release-notes/v0.6.1.md) | Native WebSockets and runtime hardening |
| [v0.6.0 Release Notes](release-notes/v0.6.0.md) | Reviewed database changes and native live updates |
| [v0.5.6 Release Notes](release-notes-v0.5.6.md) | Task helpers, local TOTP QR codes and host CA trust |
| [v0.5.5 Release Notes](release-notes-v0.5.5.md) | Faster Redis jobs, auth fixes and probe deadlines |
| [v0.5.4 Release Notes](release-notes-v0.5.4.md) | Native byte crypto, secure filesystem primitives, bounded TCP listeners, HTTP fixture options |
| [v0.5.3 Release Notes](release-notes/v0.5.3.md) | Native Intent tests, HTTP security, SNMP GET/WALK, supervised processes, source-mapped Markdown, and binary downloads |
| [v0.5.2 Development Notes (Unpublished)](release-notes/v0.5.2.md) | Historical SNMP GET slice notes; changes included in v0.5.3 |
| [v0.5.1 Release Notes](release-notes/v0.5.1.md) | Passwordless magic-link flow, opaque provider-neutral secrets, compatibility guarantees, and auth hardening |
| [v0.5.0 Release Notes](release-notes/v0.5.0.md) | Verification, validation, email, and multi-worker improvements |
| [v0.4.9 Release Notes](release-notes/v0.4.9.md) | Local auth primitives, backend support, demo, and upgrade guidance |
| [Contributing](../CONTRIBUTING.md) | How to contribute |
| [Code of Conduct](../CODE_OF_CONDUCT.md) | Community standards |
| [Acknowledgements](../ACKNOWLEDGEMENTS.md) | Credits and recognition |

## Editor Support

| Document | Description |
|----------|-------------|
| [VS Code Extension](../editors/vscode/intent-lang/README.md) | Syntax highlighting for .tnt and .intent files |

## Internal

| Document | Description |
|----------|-------------|
| [Source Architecture](../src/README.md) | Compiler/interpreter implementation |

---

## See Also

- [Agent Documentation Index](AGENT_DOCS_INDEX.md) - Documentation specifically for AI agents
- [Intent-Driven Development](INTENT_DRIVEN_DEVELOPMENT.md) - The ideas behind `.intent` files
- [Intent Assertion Language](INTENT_ASSERTION_LANGUAGE.md) - The draft language specification. The [IAL Reference](IAL_REFERENCE.md) covers what works today
- [Examples](../examples/README.md) - Code examples and demos
