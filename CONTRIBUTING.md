# Contributing to local-delegate

Thanks for your interest in contributing.

## Building and testing

ldg is a single Rust binary crate (edition 2024). To build and test on the machine you are
developing on (macOS or Linux):

```sh
cargo build --release      # must finish without warnings
cargo test --release       # unit tests; hermetic: no network, no Ollama, no GPU
cargo install --path .     # installs the `ldg` binary (the MCP server and runners use the installed binary)
```

Tests are fully hermetic: they never touch your home directory, `~/.config` or `~/.claude`.
Scratch files and task logs go to `$TMPDIR/ldg-tests/<pid>/`, which is cleared at the start of
each test run. Platform-specific tests (for example the Seatbelt profile tests) are compiled only
on their OS.

### Linux from a Mac

Cross-compiling does not work (the TLS dependency `aws-lc` needs a Linux C compiler). Use
Apple's [`container`](https://github.com/apple/container) or any Linux host, VM, or Docker image:

```sh
# Any Linux host, VM or Docker:
docker run --rm -v "$PWD":/src -w /src -e CARGO_TARGET_DIR=/tmp/target \
  rust:latest cargo test --release
```

### No warnings

The build must produce **zero** warnings. CI enforces this.

## Project rules

- **Rust only.** All tooling is in `src/` (Rust). No Python tooling.
- **Minimal dependencies.** Current runtime deps: `anyhow`, `clap`, `glob`, `serde_json`, `ureq`.
  Do not add new dependencies without discussion.
- **Tests for changes.** Every behaviour change or bug fix must come with a test.
- **No warnings.** `cargo build --release` and `cargo clippy` must produce no warnings.

## Benchmarks

`ldg bench` runs speed, tool-calling, quality, agentic-task, and delegation benchmarks.
**Running benchmarks requires a local Ollama server with the relevant models pulled**
(see `docs/benchmarks.md` and `scripts/setup.sh`). Benchmarks are not part of the test suite;
they are not run in CI and require GPU access.

- Benchmark fixtures live in `bench/tasks/` (agentic) and `bench/delegate/` (delegation).
- Results are stored as raw JSON in `bench/results/`.
- Do not run benchmarks while another GPU-heavy job (another `ldg bench`, a handoff run, a batch)
  is active: timings get distorted and models get evicted. Check `ollama ps` first.
- When adding a new fixture, validate its hidden tests against a reference solution: they must
  **fail** on the original repo and **pass** on a correct fix.

## Running the tools

To use `ldg` interactively (MCP server, `local_task`, batches, handoff) you need Ollama
running with the models from the *Quick start* section of `README.md`.

## Reporting issues

Open a GitHub issue. Include:

- The OS and version (macOS / Linux).
- The `ldg --version` output.
- Steps to reproduce.
- The task transcript (`~/.local/state/ldg/transcripts/`) if available.

## License

By contributing, you agree that your contribution is licensed under both the Apache License,
Version 2.0 and the MIT License (see `LICENSE-APACHE` and `LICENSE-MIT`).
