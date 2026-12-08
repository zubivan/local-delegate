# Installing

With Ollama running:

```bash
curl -fsSL https://github.com/zubivan/local-delegate/releases/latest/download/install.sh | bash -s -- --register --server-env --hooks
```

`install.sh` downloads your platform's release bundle (`LDG_VERSION=vX.Y.Z` for another release than the
latest), checks its `.sha256`, unpacks it to `~/.local/share/local-delegate` (`LDG_HOME`), replacing an earlier
copy, and runs its `scripts/setup.sh` with the options given after `--`. Running it again upgrades. A bundle
holds everything setup needs: `ldg`, `scripts/` (setup, revert, `setup-harnesses.sh`), `modelfiles/` and
`skills/`. It stays where it was unpacked: the skills are linked from it, and its `scripts/revert-setup.sh`
undoes the setup. To read the installer before running it, download it first:
`curl -fsSLO …/install.sh && less install.sh && bash install.sh --register --server-env --hooks`.

From a clone of the repository, run the same setup directly:

```bash
scripts/setup.sh --register --server-env --hooks
```

Run from a bundle, `setup.sh` installs the bundled binary. From a clone, it downloads `ldg` from the GitHub release matching the checkout's version
(`Cargo.toml`), checks its `.sha256`, and installs it to `~/.local/bin` (override with
`LDG_BIN_DIR=<dir>`). Options:

- `--version vX.Y.Z` installs another release.
- `--from-source` builds `ldg` from the checkout with `cargo install` (needs [Rust](https://rustup.rs)) and
  installs it to `~/.cargo/bin`. Use it on a platform without a release binary, or to run unreleased changes.

Release binaries exist for `aarch64-apple-darwin` (macOS), `x86_64-unknown-linux-gnu` and
`aarch64-unknown-linux-gnu` (Linux, glibc 2.31 or newer: Ubuntu 20.04, Debian 11, RHEL 9 and later). If
another `ldg` comes first on your `PATH`, the script says so; the MCP server and hooks are registered with
the path it installed either way.

By hand: download `ldg-<tag>-<target>.tar.gz` and its `.sha256` from the
[releases page](https://github.com/zubivan/local-delegate/releases), then:

```sh
shasum -a 256 -c ldg-<tag>-<target>.tar.gz.sha256     # Linux: sha256sum -c
tar -xzf ldg-<tag>-<target>.tar.gz
ldg-<tag>-<target>/scripts/setup.sh --register --server-env --hooks   # or copy just ldg-<tag>-<target>/ldg to your PATH
```

This does five things:
1. Installs `ldg` (from the release, or built from source with `--from-source`).
   (The default worker harness, pi, is set up separately by `scripts/setup-harnesses.sh`; without
   it, `local_task` falls back to Claude Code.)
2. Pulls the recommended model and creates the `ld-coder` and `ld-fast` aliases with tuned context and sampling.
3. Sets Ollama keep-alive and parallelism.
4. Registers the MCP server for all your Claude Code projects and symlinks the skills from `.claude/skills/`.
5. With `--hooks`, installs the token-budget guard and status line into `~/.claude/settings.json`.

Every run snapshots what it may change (`~/.local/state/ldg/setup-snapshots/<time>`). `scripts/revert-setup.sh`
(`--dry-run` to preview) undoes it: removes ldg's hooks and status line (`ldg hooks uninstall`; the rest of
`settings.json` stays), the user-scope MCP entry, the skill symlinks, and the Ollama env, plus the aliases and the
binary if they didn't exist before.

In this repo, `.mcp.json` registers the server for the project. Then, in any Claude Code
session, try: *"use local_task to find where we parse config and list every key"*.
