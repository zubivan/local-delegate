# Security

## Worker sandbox

`local_task` (and handoff / batch workers) run inside an **OS sandbox**. Before starting
*any* sandboxed worker, ldg runs a one-time probe of the OS sandbox and **fails closed**: if
the probe fails (no `sandbox-exec` / `bwrap`, or it cannot create its namespaces) no worker is
ever started — the task stops with an error rather than running the worker unsandboxed.

### What the sandbox does

**macOS (Seatbelt, via `sandbox-exec` with an SBPL profile):**

- **Writes** are confined to the task's working directory (edit mode), the worker's private
  home under `~/.local/state/ldg/hhome/<harness>/`, and any explicitly granted writable
  directories. Everything else is read-only.
- **Network** is blocked except for localhost (Ollama). All outbound connections to non-local
  addresses are denied.
- **Credential stores are unreadable.** The profile denies reads of `~/.ssh`, `~/.aws`,
  `~/.gnupg`, `~/.config/gh`, `~/.netrc`, `~/.docker`, `~/.kube`,
  `~/Library/Keychains`, `~/.claude`, `~/.claude.json`, `~/.cargo/credentials*`, `~/.codex`,
  `~/.pi`, `~/.qwen`, and equivalent harness config dirs.
- **Environment** is cleared: the worker inherits only `PATH`, locale, and user variables,
  so no API keys or secrets leak from the parent process.
- **Claude Code** (the fallback harness; the default is pi) runs as `claude --bare`. It skips its own hooks, plugins, and `CLAUDE.md`, and never reads the keychain, so it cannot send Anthropic credentials to the local server. Web tools and nested subagents are disabled.

**Linux (bubblewrap, via `bwrap`):**

- **Root is read-only** (`--ro-bind / /`). Only `/dev`, `/proc`, a private `/tmp`, the cwd
  (edit mode), the private home, and explicitly granted writable dirs are mounted writable.
- **Credential stores are hidden** with `--tmpfs` (directories) or `/dev/null` (files),
  matching the same set as macOS.
- **Environment** is cleared, same as macOS.
- **`--die-with-parent`** ensures the worker dies if the parent exits.

### What the sandbox does *not* isolate on Linux

- **Network is not isolated on Linux.** Workers reach Ollama on localhost, but the worker can
  also reach the wider network. Isolating it would need a proxy and is future work.
- **bubblewrap requires user namespaces.** Inside containers that cannot create namespaces
  (`bwrap: Creating new namespace failed: Operation not permitted`), the sandbox is not
  available and ldg refuses to start a worker rather than running one unsandboxed.

### What is not sandboxed

- **`verify` and `prepare` commands** run on the host, outside the worker sandbox, because
  they are user-supplied commands the user runs explicitly.
- **`ldg claude`**, **`ldg proxy run`**, and other interactive sessions talk to Ollama directly and
  are not gated or sandboxed.
- **ldg's own operations** (snapshotting, committing, `git status`) run on the host.

## Reporting a vulnerability

If you believe you have found a security vulnerability, please do not file a public issue.
Instead, use GitHub's
[private vulnerability reporting](https://github.com/local-delegate/local-delegate/security/advisories)
to report it directly to the maintainers.

We will acknowledge your report promptly and work with you to resolve the issue.
