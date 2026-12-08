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
- **No warnings.** `cargo build --release` and `cargo clippy --all-targets -- -D warnings` are clean (CI
  checks both).
- **No panics in production code.** `unwrap`, `expect`, `panic!`, `todo!` and `unimplemented!` are denied
  outside tests (Cargo.toml `[lints]`): return an error with context (`?`, anyhow) or use a fallback where a
  missing value is normal. `unsafe` code is forbidden. Never silence a lint with `#[allow]`.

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

Releases are built on an Apple silicon Mac: macOS natively, Linux (arm64 and x86_64) in Apple
[`container`](https://github.com/apple/container), because a Linux binary cannot be cross-compiled from
macOS (the TLS dependency `aws-lc` needs the target's C compiler). CI runs on Linux only; the release
script runs the full test suite on all three targets.

```sh
# 1. bump the version in Cargo.toml and commit
git tag -a vX.Y.Z -m "ldg vX.Y.Z" && git push origin vX.Y.Z
scripts/release.sh vX.Y.Z            # build and test into dist/vX.Y.Z/
scripts/release.sh vX.Y.Z --upload   # ... and attach them to the GitHub release
```

Each target becomes a self-contained bundle `ldg-<tag>-<target>.tar.gz` with a `.sha256` beside it: the
binary, `README.md`, both `LICENSE` files, `scripts/` (setup, revert, harnesses), `modelfiles/` and the
user-facing skills in `skills/` (`bundle_skills` in `scripts/release.sh`; a new skill must be added there). The release also carries `scripts/install.sh` and is marked as the latest release, which
is what `releases/latest/download/install.sh` serves. Bump the version and release together: `setup.sh`
installs the release matching `Cargo.toml`, so a bump without its release breaks the default setup from a clone. Users install from the tarball as shown in [docs/install.md](docs/install.md).
