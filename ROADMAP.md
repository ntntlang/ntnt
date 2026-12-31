# Roadmap

This page covers what we want to finish before NTNT 1.0, what can wait, and what we don't plan to build. The details are in the linked issues, and the [release notes](https://github.com/ntntlang/ntnt/releases) cover what has shipped.

_Last checked against 0.6.13 on December 31, 2026._

## What works today

- **Language:** gradual types, pattern matching, closures, pipes, and contracts on functions and structs
- **Web applications:** file-based routes, templates, sign-in, rate limits, large uploads and downloads, Server-Sent Events and WebSockets
- **Data:** PostgreSQL, SQLite, Redis and Valkey, with [reviewed database migrations](docs/DATABASE_MIGRATIONS.md)
- **Background work:** jobs with retries, schedules, batches and rate limits, plus parallel tasks
- **Testing:** [intent files](docs/IAL_REFERENCE.md) that check HTTP requests, signed-in sessions and NTNT functions
- **Tools:** linting, built-in documentation, project inspection and agent setup, with JSON output for agents

The [documentation index](docs/INDEX.md) links to the guides and references.

## Next: 0.6.14

This release is about failures that go unnoticed.

- [x] Return an error when PostgreSQL sends a column NTNT can't read ([#709](https://github.com/ntntlang/ntnt/issues/709))
- [ ] Keep missing values and errors from showing up as words on a page. Templates are done, but response headers, links and joined text are not ([#695](https://github.com/ntntlang/ntnt/issues/695))
- [ ] Make relative file writes use the same folder as reads ([#699](https://github.com/ntntlang/ntnt/issues/699))
- [ ] Register the same routes on every HTTP worker ([#708](https://github.com/ntntlang/ntnt/issues/708))

## Before 1.0

### Correct results

- [ ] Test how common operations handle optional values and errors on every build ([#700](https://github.com/ntntlang/ntnt/issues/700))
- [ ] Enforce contracts the same way in ordinary calls, handlers, tasks and jobs ([#322](https://github.com/ntntlang/ntnt/issues/322), [#273](https://github.com/ntntlang/ntnt/issues/273))
- [ ] Import structs, enums and types from another file, and check their fields in lint ([#744](https://github.com/ntntlang/ntnt/issues/744))
- [ ] Let an application settle a job with an unknown outcome and safely run it again ([#209](https://github.com/ntntlang/ntnt/issues/209))
- [ ] Put a time limit on the remaining Redis connection waits ([#410](https://github.com/ntntlang/ntnt/issues/410))

### Everyday development

- [ ] Point runtime errors at the exact expression that failed ([#257](https://github.com/ntntlang/ntnt/issues/257), [#417](https://github.com/ntntlang/ntnt/issues/417))
- [ ] Run all of a project's tests with one command ([#189](https://github.com/ntntlang/ntnt/issues/189))
- [ ] Add a formatter, `ntnt fmt` ([#188](https://github.com/ntntlang/ntnt/issues/188))
- [ ] Add a language server with diagnostics, completion, hover and go to definition
- [ ] Switch every worker to new code together during development ([#361](https://github.com/ntntlang/ntnt/issues/361))

### Speed

- [ ] Stop copying whole lists and maps when you change one item or pass them to a function ([#696](https://github.com/ntntlang/ntnt/issues/696), [#697](https://github.com/ntntlang/ntnt/issues/697))
- [ ] Loop over a range without building the whole list first ([#698](https://github.com/ntntlang/ntnt/issues/698))
- [ ] Handle more requests at once when handlers are waiting on other services ([#606](https://github.com/ntntlang/ntnt/issues/606))

### Ready for other people

- [ ] Publish a complete example application that we test against every release ([#227](https://github.com/ntntlang/ntnt/issues/227))
- [ ] Write down what we promise not to break after 1.0, and how we'll retire old features
- [ ] Have applications in production that were built by people outside the project

## After 1.0

We could start any of these sooner if someone needs it for a real application. If that's you, tell us about it in an issue or in [Discussions](https://github.com/ntntlang/ntnt/discussions).

- Prometheus metrics and OpenTelemetry tracing
- Checking SQL queries against your database schema ([#347](https://github.com/ntntlang/ntnt/issues/347))
- Decoding JSON and WebSocket messages against a schema ([#674](https://github.com/ntntlang/ntnt/issues/674))
- Jobs that run in sequence or depend on each other
- Generating tests from contracts
- Planned and deprecated features in intent files, and splitting a large intent file into several
- Doc comments and tested examples in your own `.tnt` code
- A debugger
- Shared packages
- A bytecode compiler, if the interpreter turns out to be the bottleneck

## Not planned

These were on earlier versions of this page.

- **AI commands in the CLI**, such as asking why a job failed. A coding agent can already run the same commands you do.
- **An agent SDK, a structured edit format and approval annotations.** Agents work with ordinary source files, and Git and pull requests already cover review.
- **Intent history and changelog commands.** Git keeps the history of `.intent` files.
- **A separate `#[test]` framework.** Intent files can already run test functions written in NTNT.
- **An effect system and session types.** They would add a lot to learn for the applications people build with NTNT.
- **Visual testing.** Browser testing tools already do this well.

## How to help

Start with a [good first issue](https://github.com/ntntlang/ntnt/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22), or build something small and [open an issue](https://github.com/ntntlang/ntnt/issues/new/choose) when you get stuck. The [contributing guide](CONTRIBUTING.md) explains how to build and test NTNT.
