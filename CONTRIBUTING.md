# Contributing to local-delegate

Thanks for contributing.

## Building and testing

ldg is a single Rust binary crate (edition 2024). On macOS or Linux:

```sh
cargo build --release      # must finish without warnings
cargo test --release       # unit tests; hermetic: no network, no Ollama, no GPU
cargo install --path .     # installs the `ldg` binary (the MCP server and runners use the installed binary)
```

Tests are hermetic: they never touch your home directory, `~/.config` or `~/.claude`.
Scratch and logs go to `$TMPDIR/ldg-tests/<pid>/`, cleared at the start of each run.
Platform-specific tests (e.g. the Seatbelt profile tests) compile only on their OS.

### Linux from a Mac

Cross-compiling does not work (the TLS dependency `aws-lc` needs a Linux C compiler). Use
Apple's [`container`](https://github.com/apple/container), or any Linux host, VM, or Docker image:

```sh
# Any Linux host, VM or Docker:
docker run --rm -v "$PWD":/src -w /src -e CARGO_TARGET_DIR=/tmp/target \
  rust:latest cargo test --release
```

## Project rules

- **Rust only.** All tooling is in `src/` (Rust). No Python tooling.
- **Minimal dependencies.** Current runtime deps: `anyhow`, `clap`, `glob`, `serde_json`, `ureq`.
  Do not add new dependencies without discussion.
- **Tests for changes.** Every behaviour change or bug fix needs a test.
- **No warnings.** `cargo build --release` and `cargo clippy` are warning-free.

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

To use `ldg` interactively (MCP server, `local_task`, batches, handoff) run Ollama with the
models from [docs/install.md](docs/install.md).

## Reporting issues

Open a GitHub issue. Include:

- The OS and version (macOS / Linux).
- The `ldg --version` output.
- Steps to reproduce.
- The task transcript (`~/.local/state/ldg/transcripts/`) if available.

## License

By contributing, you license your contribution under both the Apache License, Version 2.0 and the
MIT License (`LICENSE-APACHE`, `LICENSE-MIT`).

## Releasing

Each release ships one native tarball per platform (a Linux tarball is **not** cross-compiled from
macOS: the TLS dependency `aws-lc` needs the target's C compiler). To make a release:

```sh
# 1. bump the version in Cargo.toml (the `[package]` `version`)
# 2. tag it, then push the tag
git tag vX.Y.Z
git push origin vX.Y.Z
```

Pushing a `v*` tag runs `.github/workflows/release.yml`, which builds on `macos-latest` and Linux runners,
packages `ldg` with `README.md` and both `LICENSE` files into
`ldg-<tag>-<target>.tar.gz` (with a `ldg-<tag>-<target>.tar.gz.sha256` beside it), and uploads both
to the GitHub release. Users install from the tarball as shown in [docs/install.md](docs/install.md).
