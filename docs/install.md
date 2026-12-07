# Installing

**From a release tarball.** A release for tag `vX.Y.Z` ships one tarball per platform
(`ldg-<tag>-<target>.tar.gz`) beside its `.sha256`. The targets are `aarch64-apple-darwin`
(macOS), `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (Linux). Download your
platform's tarball and `.sha256`, then:

```sh
# download the tarball and its .sha256 for your platform, then:
tar -xzf ldg-<tag>-<target>.tar.gz
./ldg-<tag>-<target>/ldg --version
sudo install -m 0755 ldg-<tag>-<target>/ldg /usr/local/bin   # or: mkdir -p ~/.local/bin && cp …/ldg ~/.local/bin/
```

**From source.** With Ollama running:

```bash
scripts/setup.sh --register --server-env --hooks
```

This does five things:
1. Builds `ldg` and installs it to `~/.cargo/bin`.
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
