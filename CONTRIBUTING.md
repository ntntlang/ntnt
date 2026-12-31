# Contributing to NTNT

Thank you for your interest in contributing to NTNT! This document provides guidelines for contributing to the project.

## Code of Conduct

By participating in this project, you agree to abide by our [Code of Conduct](CODE_OF_CONDUCT.md).

## Ways to Contribute

### Reporting Bugs

- Check existing issues to avoid duplicates
- Use a clear, descriptive title
- Describe the steps to reproduce the issue
- Include your environment (OS, Rust version, NTNT version)
- Provide example `.tnt` code if applicable

### Suggesting Features

- Open an issue with the `enhancement` label
- Explain the use case and why it would be valuable
- Consider how it fits with NTNT's goals (agent-native development, Intent-Driven Development)
- For a larger change, describe the design in the issue so we can discuss it there before you write code

### Improving Documentation

- Fix typos, clarify explanations, add examples
- Help improve the [AI Agent Guide](docs/AI_AGENT_GUIDE.md) with common patterns
- Add examples to the `examples/` directory

### Contributing Code

1. **Fork the repository** and create a branch from `main`
2. **Make your changes** with clear, focused commits
3. **Add tests** if applicable
4. **Run the test suite**: `cargo test`
5. **Run the linter**: `cargo clippy`
6. **Submit a pull request**

## Development Setup

```bash
# Clone your fork
git clone https://github.com/YOUR_USERNAME/ntnt.git
cd ntnt

# Build (faster dev builds)
cargo build --profile dev-release

# Run tests
cargo test

# Run a .tnt file
cargo run -- run examples/hello.tnt

# Install locally for testing
cargo install --path . --profile dev-release --locked
```

## Project Structure

```
ntnt/
├── src/              # Rust source code
│   ├── main.rs       # CLI entry point
│   ├── lexer.rs      # Tokenizer
│   ├── parser.rs     # Parser
│   ├── interpreter.rs # Runtime
│   ├── intent.rs     # Intent-Driven Development
│   └── stdlib/       # Standard library implementations
├── examples/         # Example .tnt programs
├── docs/             # Documentation
└── tests/            # Integration tests
```

## Coding Guidelines

- Follow existing code style (run `cargo fmt`)
- Add doc comments for public functions
- Keep functions focused and reasonably sized
- Prefer clarity over cleverness

## Commit Messages

- Use present tense ("Add feature" not "Added feature")
- Keep the first line under 72 characters
- Reference issues when relevant (`Fixes #123`)

## Pull Request Process

1. Update documentation if needed
2. Ensure all tests pass
3. Request review from maintainers
4. Address feedback promptly

## Deterministic tests

If pausing a correct implementation between two steps could fail the test, control
the order with a barrier, acknowledgement, or test clock. Assert the resulting
state, not how quickly the runner got there. Use a named hang guard of at least
60 seconds to bound a stalled fixture. A timeout is not evidence that something
didn't happen. Reuse bounded polling helpers for persistent external state.

Run `cargo test --locked --test timing_guard`. CI runs it through nextest without
retries. It checks Rust integration tests, helpers and test-only modules for
sleep calls, elapsed-time assertions, and short timeouts or deadlines expressed
with `Duration`. It recognizes simple local bindings and constants. Explicit
`tokio::time::sleep` and `tokio::time::timeout` in a `#[tokio::test(start_paused = true)]`
use virtual time; blocking thread sleeps still count.

`tests/fixtures/test-timing.allow` records existing occurrences, not exempt files.
When replacing a timing dependency, delete the obsolete row reported by the test
(one per occurrence). CI rejects additions. Existing polling and performance
checks are included; an entry is a review target, not necessarily a bug.

This is a syntax check, not a proof of determinism. It tracks simple straight-line
assignments, not control flow. Review branches, indirect calls, computed budgets,
macro expansions and NTNT programs embedded in strings separately. Don't work
around the check by hiding a wait behind another name.

## macOS CI

CI prefers the private BEASTMODE runner for trusted maintainer PRs and pushes to `main`. The public workflow waits up to six minutes for the controller’s result for that run and commit. If the worker is unavailable or cannot complete the run, CI uses `macos-latest`; a reported build or test failure during that wait fails CI. If you explicitly rerun the lane-selection job, it chooses `macos-latest` for a fresh test rather than reusing the original attempt’s BEASTMODE result. Forks, other contributors, and PRs whose merge tree differs from the tested head tree also use `macos-latest` without waiting. The release-mode socket regression and tagged release builds still use GitHub-hosted macOS.

To force hosted macOS for new CI runs, set the repository’s Actions variable `NTNT_MACOS_HOSTED_ONLY` to `true`. Remove it to restore the preference. This switch does not change the private controller’s admission policy or remove any test requirement.

## Questions?

- Open a GitHub issue for questions about contributing
- Check existing issues and discussions for answers

---

_Thank you for helping make NTNT better!_
