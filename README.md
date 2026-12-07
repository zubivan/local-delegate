| `docs/benchmarks.md` | Measurements and the model decision |
| `docs/harnesses.md`, `scripts/setup-harnesses.sh` | Worker harness comparison (Claude Code, pi, opencode, qwen-code, Codex) and the pi setup || `ldg task "…" --cwd repo [--edit] [--harness spec]` | Agentic task: a sandboxed worker agent (pi by default, or headless Claude Code) driven by the local model |

# local-delegate

[![CI](https://github.com/local-delegate/local-delegate/actions/workflows/ci.yml/badge.svg)](https://github.com/local-delegate/local-delegate/actions/workflows/ci.yml)

Let Claude (Opus, in Claude Code) **delegate work to a local model** running on your machine's GPU: free,
private, and fast. The frontier model keeps planning, judgement and review; the local model does the
grunt work such as bulk reading, mechanical edits, and making tests pass.

Built and measured on **the benchmark machine (Apple M5 Pro, 48 GB)**, 16-core GPU, macOS 26, Ollama 0.40 (MLX backend).

## Platforms

ldg runs on **macOS** and **Linux** with the same features; the platform-specific bits are small and
behind unit-tested helpers (`src/platform.rs`, `src/harness.rs`), so the macOS path is unchanged.

- **Sandbox:** edit tasks run in an **OS sandbox**. On macOS that is **Seatbelt** (`sandbox-exec` with an
  SBPL profile); on Linux it is **bubblewrap** (`bwrap`). Install it with your package manager (the package
  is `bubblewrap`). Without a supported sandbox on Linux, the task fails with a clear message naming the
  `bubblewrap` package. Before it starts *any* sandboxed worker, ldg runs a one-time probe of the OS sandbox and
  **fails closed**: if the probe fails (no `sandbox-exec`/`bwrap`, or it cannot create its namespaces) no worker
  is ever started — the task stops with `the OS sandbox is not available …; no worker was started` rather than
  running the worker unsandboxed.
- **Network:** on macOS the sandbox blocks all outbound except localhost (Ollama). **On Linux the network
  is not isolated** (workers reach Ollama on localhost, but the worker can also reach the wider network);
  isolating it would need a proxy and is future work.
- **Keep-awake:** detached runners (handoff, batches) stay awake with `caffeinate` on macOS and
  `systemd-inhibit --what=idle:sleep` on Linux when it is on PATH, else the runner is started directly.
- **Notifications:** end-of-run notifications use `osascript` on macOS and `notify-send` on Linux when
  present, else nothing is shown.
- **`setup.sh`** (`--server-env`) sets Ollama's keep-alive / parallelism: via `launchctl` on macOS, and
  by **printing the systemd drop-in** (`/etc/systemd/system/ollama.service.d/ldg.conf`) to apply with
  `sudo systemctl daemon-reload && sudo systemctl restart ollama` on Linux.

### Building and testing on each platform

On the machine itself (macOS or Linux):

```sh
cargo build --release      # must finish without warnings
cargo test --release       # unit tests; hermetic: no network, no Ollama, no GPU
cargo install --path .     # installs `ldg` (the MCP server and the runners use the installed binary)
```

Tests never touch `~/.local/state/ldg`, `~/.config` or `~/.claude`: their scratch files and the task logs or
transcripts they produce go to `$TMPDIR/ldg-tests/<pid>/`, which the next test run clears. Platform-specific
tests are compiled only on their OS (for example the Seatbelt profile tests run only on macOS).

**Linux from a Mac.** Cross-compiling does not work (the TLS dependency `aws-lc` needs a Linux C compiler).
Use Apple's [`container`](https://github.com/apple/container), which runs Linux images in lightweight VMs on
Apple silicon:

```sh
brew install container
container system start --enable-kernel-install    # once; starts the service and installs its Linux kernel

# build and run the test suite on Linux (arm64); the target dir stays inside the container
container run --rm -v "$PWD":/src -w /src -e CARGO_TARGET_DIR=/tmp/target \
  docker.io/library/rust:latest sh -c 'cargo build --release && cargo test --release'
```

Any Linux host, VM or Docker works the same way (`docker run --rm -v "$PWD":/src -w /src -e
CARGO_TARGET_DIR=/tmp/target rust:latest cargo test --release`). Because ldg runs `verify` commands itself,
outside the worker sandbox, a handoff plan or batch can use the container command as its Linux check.

**The Linux sandbox needs a real Linux host or VM.** Inside these containers bubblewrap cannot create the
namespaces it needs (`bwrap: Creating new namespace failed: Operation not permitted`), so `ldg sandbox` and
sandboxed edit tasks fail there, by design rather than running unsandboxed. Check it on a Linux machine with
user namespaces enabled:

```sh
sudo apt install bubblewrap            # or: sudo dnf install bubblewrap
ldg sandbox --cwd /tmp/w -- sh -c 'touch /tmp/w/ok && echo cwd writable; touch /etc/x || echo root read-only'
```

Running the tools themselves (MCP server, `local_task`, batches, handoff) needs Ollama with the models from
*Quick start* on the same machine: on Linux start it with `ollama serve` or `systemctl start ollama`, and apply
the server settings that `scripts/setup.sh --server-env` prints.

```
            ┌──────────── Claude Code (Opus) ────────────┐
            │  plans, decides, reviews diffs             │
            └──────┬───────────────────────┬─────────────┘
          local_ask│ (MCP)        local_task│ (MCP)
                   ▼                        ▼
        ldg reads files itself   worker agent: pi (default) or claude --bare -p
        → one /api/chat call       OS sandbox, no credentials
                   │                        │  read/grep/find/edit/bash
                   └──────────┬─────────────┘
                              ▼
                 Ollama (MLX, nvfp4) ── ld-coder ── <model, see below>
```

## Releasing

Each release ships one native tarball per platform (a Linux tarball is **not** cross-compiled from
macOS: the TLS dependency `aws-lc` needs the target's C compiler). To make a release:

```sh
# 1. bump the version in Cargo.toml (the `[package]` `version`)
# 2. tag it, then push the tag
git tag vX.Y.Z
git push origin vX.Y.Z
```

Pushing a `v*` tag runs `.github/workflows/release.yml`, which builds on `macos-latest` and on the
Linux runners, packages `ldg` with `README.md` and both `LICENSE` files into
`ldg-<tag>-<target>.tar.gz` (with a `ldg-<tag>-<target>.tar.gz.sha256` next to it), and uploads both
to the GitHub release for the tag. Users install from the tarball as shown in *Quick start*.

## Quick start

**From a release tarball.** The GitHub release for a tag `vX.Y.Z` ships one tarball per
platform, `ldg-<tag>-<target>.tar.gz`, each next to its `ldg-<tag>-<target>.tar.gz.sha256`
(a macOS tarball is `aarch64-apple-darwin`; the Linux ones are `x86_64-unknown-linux-gnu`
and `aarch64-unknown-linux-gnu`):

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

This does four things:
1. Builds `ldg` and installs it to `~/.cargo/bin`.
   (The default worker harness, pi, is set up separately and privately by `scripts/setup-harnesses.sh`; without
   it, `local_task` falls back to Claude Code.)
2. Pulls the recommended model and creates the `ld-coder` and `ld-fast` aliases with tuned context and sampling.
3. Sets Ollama keep-alive and parallelism.
4. Registers the MCP server for all your Claude Code projects and symlinks the skills from `.claude/skills/`.
5. With `--hooks`, installs the token-budget guard and status line into `~/.claude/settings.json`.

Every run first snapshots what it may change (`~/.local/state/ldg/setup-snapshots/<time>`). `scripts/revert-setup.sh`
(`--dry-run` to preview) undoes it: it removes only ldg's hooks and status line (`ldg hooks uninstall`; the rest of
`settings.json` stays), the user-scope MCP entry, the skill symlinks, and the Ollama env, plus the aliases and the
binary if they didn't exist before.

In this repo, `.mcp.json` registers the server for the project automatically. Then, in any Claude Code
session, try: *"use local_task to find where we parse config and list every key"*.

## What's in here

| Path | What |
|---|---|
| `src/` | **`ldg`**, a single Rust binary (no runtime deps besides Ollama and `claude`) |
| `ldg mcp` | MCP server exposing `local_ask`, `local_task`, `local_status` |
| `ldg ask "…" -f 'src/**/*.rs'` | One-shot prompt with server-side file attachment (also handy in shell scripts) |
| `ldg task "…" --cwd repo [--edit]` | Agentic task: headless Claude Code driven by the local model |
| `ldg claude [--proxy]` | Interactive Claude Code fully on the local model (every tier mapped to local aliases) |
| `ldg proxy run -- <cmd>` | Run any tool with its model traffic through `ldg proxy` (prefix reuse, first-byte time, tokens) |
| `ldg status` | Models, aliases, what's loaded |
| `ldg bench` | Benchmark harness: speed, tool calling, quality, **agentic tasks graded by hidden tests**, and **delegation** (can the model supervise and write executable handoff plans?) |
| `bench/tasks/` | 7 agentic fixtures (bug fix, feature from spec, Rust refactor, Rust feature, rename, bug-report debugging, codebase Q&A) |
| `bench/delegate/` | Delegation fixtures: the model must write a handoff plan, which is then executed and graded |
| `bench/results/` | Raw JSON results |
| `ldg handoff …`, `ldg hooks install|uninstall|run|statusline` | Handoff runs and the token-budget guard (below) |
| `.claude/skills/` | `delegate-local`, `handoff`, `resume-handoff`, `analyze-delegations`, `evaluate-local-model`, `local-delegate-setup` |
| `modelfiles/`, `scripts/setup.sh` | Alias definitions and installer |
| `docs/landscape.md` | Survey: delegation patterns, runtimes, candidate models |
| `docs/benchmarks.md` | Measurements and the model decision |

## Never lose work to an exhausted session: handoff → local run → frontier resume

```
 Opus session ──(guard: ctx 85% / 5h-limit 90%)──► writes .ldg/plan.md ──► handoff_start
                                                                               │ detached, kept awake
                                                                               ▼
   worktree ~/.local/state/ldg/worktrees/<repo>-<id>, branch ldg/<id> (snapshot incl. uncommitted work)
   for each task: sandboxed local_task → verify → (restore last passing snapshot | retry once) → commit → journal
                                                                               │ notification (end of run)
 next Opus session ◄──(SessionStart hook: "handoff awaits review")─────────────┘
   handoff_status → review diff → fix → git merge --squash ldg/<id> → handoff_done
```

* **Plan format**: `ldg handoff template`: goal, context (the worker sees nothing else), prepare commands
  (network allowed), verify commands, and `### [ ] T1: …` tasks. Statuses are updated in place (`[x]`, `[!]`, `[~]`).
* **Task dependencies**: a task may list earlier tasks it needs with a `Depends: T1, T2` line under its heading. When a task
  fails, only the tasks that depend on it (transitively) are skipped and marked skipped; the rest of the plan still runs,
  so a failure in one branch does not stop the whole run. A `Depends:` id must name an earlier task (`validate` and `start` reject others). `Policy: stop`
  still stops at the first failure in plans that use no `Depends:` line.
* **Protected files**: `Protect: tests/**, *.lock` under a task names globs the worker must leave alone; an
  attempt that changes a matching file fails with a REJECTED message, as batch `protect` does.
* **Resume**: `ldg handoff resume [ID] [--note TEXT]` (MCP `handoff_resume`) continues a stopped or failed run in a
  new run: done tasks are not re-run, and the first unfinished task starts from its failed attempt's files with that
  attempt's report and your note in its instructions. The old run is marked reviewed; its branches are kept.
* **Guard**: `ldg hooks install` adds, append-only with a backup, a status line that records
  `context_window.used_percentage` and `rate_limits.five_hour/seven_day.used_percentage` per session (hooks
  don't receive these) and shows handoff progress (`handoff 161128 T4 4/10 ✓3 · 2m18s turn 9`; `QUESTION waiting`
  when a worker asked). It sets `statusLine.refreshInterval` to 10 s unless you set one, so the line keeps moving
  while the session is idle. Plus hooks:
  * UserPromptSubmit / PostToolUse / Stop → `ldg hooks run guard` injects "prepare a plan" at 70% context or 80% of a
    usage limit, and "hand off now" at 85% / 90%. At "now", Stop blocks so Claude must act. It fires once per
    level and goes quiet when a run is already active. Thresholds: `LDG_CTX_WARN`, `LDG_CTX_HANDOFF`, `LDG_LIMIT_WARN`, `LDG_LIMIT_HANDOFF`.
  * SessionStart → surfaces unreviewed runs; PreCompact → keeps handoff state in the compaction summary.
  * An existing status line command is preserved: it is chained via `LDG_STATUSLINE_CHAIN`.
* **CLI**: `ldg handoff start|status|list|stop|done|add|resume|validate|template` (`validate` also warns about tasks that look too large for one worker). MCP: `handoff_start`, `handoff_status`, `handoff_done`, `handoff_add`, `handoff_resume`. `handoff_add` / `ldg handoff add` append tasks to the end of a running run's plan; they run after the current tasks and see their work.
* Skills: `handoff` (how to write a plan a blind worker can execute) and `resume-handoff` (how to review and integrate).

## Many independent tasks at once: batches

For work that splits into independent pieces (tests for 50 modules, a lint fix per package, docs per endpoint), the
frontier model queues them all with one call and goes on with other work:

```
batch_start  cwd="/abs/repo"  context="shared project notes"
             verify=["python3 -m unittest -q"]        # whole suite, after every task
             protect=["tests/test_*.py"]              # files workers must not touch (e.g. tests you wrote)
             tasks=[{id:"parse", task:"...", verify:["python3 -m unittest -q tests.test_parse"]}, ...]
```

* It returns at once. A detached runner (kept awake: `caffeinate` on macOS, `systemd-inhibit` on Linux) survives the session and works through the queue, one task at a time
  by default (`concurrency` up to 4, unmeasured: one GPU). Tasks also pass the machine-wide GPU gate, so more than `LDG_GPU_SLOTS`
  tasks at once only adds waiting workers; `batch_status` shows such tasks as waiting for the GPU.
* **Isolation:** every task starts from the same snapshot of the repo (uncommitted work included, build artifacts
  excluded), in a reused worktree reset between tasks, and is committed on its own branch `ldg/b<id>/<task>`, passed or
  not. Tasks never see each other's edits.
* **Checks:** the task's `verify`, then the batch `verify`. A worker that finished on its own but failed gets one retry
  with the failure output; one stopped by the turn limit, a timeout or as stuck does not (the same task fails the same
  way). A change to a `protect` file fails the task. Grades go into the task transcripts.
* **Tracking:** `batch_status` gives one line (`12/50 done: 11 passed, 1 failed · 1 running, 37 queued · 24m · about 1h40m left`),
  the live step of the running task, and the ids of passed and failed tasks. `task=<id>` adds the branch, diffstat,
  worker report, verification output and transcript ids. The status line, SessionStart and PreCompact hooks mention
  unreviewed batches, and a notification is shown at the end.
* **Adding tasks:** `batch_add` hands more work to a batch that is already running, without stopping it. It
  requires a running batch (a finished one refuses: start a new batch), validates the new tasks the same way
  `start` does, and gives them ids that continue the batch's `T<n>` sequence (skipping ids already in the batch
  or already waiting in `incoming/`). The runner polls `incoming/` and picks up each dropped file as it comes,
  appending the tasks as `queued`. Like every batch task they start from the batch's **original snapshot** (the
  one taken at `start`), so they see the same baseline as the first tasks, not the other tasks' edits.
* **Integrating:** `batch_merge` cherry-picks passed tasks (or the listed ones) onto your branch in order. It stops
  cleanly at the first one that doesn't apply. `batch_done` marks the batch reviewed and can delete its branches.
* A batch and a handoff can't run in the same repo at once. Use handoff for steps that build on each other.
* CLI: `ldg batch start spec.json | add spec.json | status [--task] | merge [--tasks] | stop | done [--delete-branches]`.

Found while testing it, and why `verify` and `protect` exist:
* One worker made its check (`test -f x`) pass by creating the file.
* Another rewrote the module to the one function its test covered, deleting the others. Its own check still passed.
* A built-in worker rule now forbids both, `protect` fails such tasks, and a batch-wide `verify` (the whole suite)
  catches collateral damage. `batch_start` warns when it is missing.

## One GPU queue for all sessions

Multiple Claude sessions delegating to the local model at the same time slow every worker turn from 1–3 s to 20–40 s
([docs/gpu-gate.md](docs/gpu-gate.md)). The GPU gate solves this by making every piece of local GPU work pass through
a machine-wide FIFO queue first.

**What is gated:** `local_task` (including handoff runs and batch tasks), `local_ask`, and `ldg bench` (exclusive, takes
all slots). Every caller acquires a shared slot (default 1) or, for `bench`, all slots.

**Waiting:** if all slots are busy, the caller queues and polls. `ldg status --gpu` shows the queue and holders. The wait limit
is `gpu_wait_s` (default 3600 s); beyond that `local_task` returns `status=gpu_busy` and `local_ask` returns an error,
both naming who holds the GPU. While waiting, progress messages say so: `local_task queued for the GPU 40s: 1 in
line, behind "batch … T3" (running 4m)`.

**Configuration:** `LDG_GPU_SLOTS` sets how many slots the gate has (default 1). `LDG_GPU_GATE=off` disables the gate
entirely. `gpu_wait_s` controls the timeout.

**Not gated:** sessions that talk to Ollama directly (`ldg claude`, `ldg proxy run`, other apps).

## The tools

**`local_ask`** `{prompt, files?, cwd?, model?, think?, json?}`: a single generation. Files, globs and
`path:10-80` ranges are read **by the server**, so their contents never enter Claude's context (up to about
150k tokens of attachments). Use it to summarise logs, explain modules, do first-pass reviews, draft docs,
or extract JSON.

**`local_task`** `{task, cwd, mode: read|edit, allow_commands?, sandbox?, max_turns?, timeout_s?, harness?, verify?}` or `{continue, answer}`: runs a
worker agent on the local model. The default harness is **pi with thinking off** (`pi+think-off`), which matched
Claude Code's pass rate in a third to half the time ([docs/harnesses.md](docs/harnesses.md)). With
`harness: "claude"` (or when pi isn't set up) it spawns `claude --bare -p --model ld-coder` against Ollama instead.
Either way there is no home-grown agent loop to maintain.
- **read** (default): read and search tools only. Claude Code also gets the shell command prefixes from
  `allow_commands`; pi gets a shell when `allow_commands` is set, with `cwd` kept read-only by the OS sandbox.
- **edit**: edit/write, plus *any* shell command inside an **OS sandbox** (Seatbelt on macOS, bubblewrap
  on Linux — see *Platforms*): Claude Code's own, or ldg's
  profile for pi. Writes are confined to `cwd`. macOS blocks all network except localhost; on Linux the
  network is not isolated (workers reach Ollama on localhost).
- It returns the worker's final report plus `git status` and diffstat.
- Safety: pi runs under ldg's OS-sandbox profile (Seatbelt on macOS, bubblewrap on Linux) with a cleared
  environment, a private home and no access to credential
  stores. Claude Code runs in `--bare` mode: hooks, plugins and CLAUDE.md are skipped and the keychain is never read, so
  no Anthropic credentials are sent to the local server. Web tools and nested subagents are disabled.

**Watching and reviewing delegated work.** Every `local_task` (from MCP, the CLI, handoff runs or the benchmark):
- reports progress while it runs: MCP progress messages such as
  `local_task 1m12s · turn 7 · bash: cargo test -q · edited parser.rs · 1 failed tool call · 48k tok in / 3k out`;
- shows up in `ldg status` / `local_status` while running and for an hour after, with a step log
  (`~/.local/state/ldg/tasks/<id>.log`, one line per step and failed tool calls with their error: `tail -f` it);
- leaves a full transcript (`~/.local/state/ldg/transcripts/<id>.jsonl`, kept up to 2 GB): the task, the worker's
  instructions, every message, tool call and result, the outcome, and a grade where one is known (benchmark hidden
  tests, handoff verify). `ldg transcripts [--failed] [--source mcp|handoff|bench]` lists them, and
  `ldg transcripts <id> [--full]` renders one as compact markdown for a model to review. The skill
  `analyze-delegations` turns recurring mistakes into ldg fixes or into rules in `~/.config/ldg/worker-rules.md`,
  which ldg appends to every worker's instructions.

**Verified results.** `local_task verify=[...]` (CLI `--verify`, repeatable): ldg runs the commands itself after the
worker stops, quotes their output in the result, and on failure starts a fresh worker with the failure (`retries`,
default 1). `status=success` then means verified; otherwise `verify_failed`. A worker that ended with `max_turns`,
`timeout` or `stuck` is not retried: in a 42-task run only 1 of 7 such retries passed. Give it what it lacked instead.

**A worker can ask.** A `local_task` worker blocked by a decision the task leaves open, where a wrong guess would
waste the work, ends its report with `QUESTION: …` and `DEFAULT: …`. The result then has `status=question`, the
question, its default, the verification of the state so far and a task id. `local_task {continue: <id>, answer: "…"}`
(CLI `ldg task --continue <id> --answer …`; `"default"` = go on with its default) starts a fresh worker on the same
files with the original task, every question and answer so far and its previous report. Asking ends the attempt, so
nothing holds the GPU while the parent thinks. Up to 2 questions per task; after that workers decide and list each
choice as `ASSUMED: …` (`batch_status task=<id>` shows them). A question asked again after its answer stops the task
(`stuck`). In batches the asking task is parked (its edits kept as a commit on its branch) while the others go on; in
a handoff run the run waits. Either way `ldg batch wait` / `ldg handoff wait` return as soon as a question appears,
which wakes the supervising session; answer with `batch_answer` / `handoff_answer` (CLI `ldg batch answer [task]
<answer>`, `ldg handoff answer <answer>`). If nobody is watching (no wait or status call in the last 10 minutes), or
nobody answers within 30 minutes (`answer_timeout_s` for batches), the worker goes on with its default, and status
lists it under "Answered by default" for review. Design: [docs/ask-parent.md](docs/ask-parent.md).

**Stuck workers are stopped.** If 8 of the last 10 tool calls are near-identical with no file edits (inline-code
experiments such as `node -e` count as one command), or the same error repeats 4 times in 8 calls with no edit, ldg
stops the worker: `status=stuck`, with the reason. Replayed over 49 stored runs it fired twice, both real loops (a
15-minute hilbert run would have stopped at 7 minutes). `LDG_STUCK=off` disables it.

**A passing state is not lost.** Handoff and batch workers often pass their checks partway through, keep
"improving", break the code and run out of turns (4 of the 6 failures in a 42-task overnight run). ldg snapshots the
worktree (a git tree via a temporary index, nothing touched) each time the worker runs a command after editing. When
an attempt fails verification, ldg tries the snapshots newest first and keeps the newest that passes. The task then
counts as passed, its commit message and the journal say from which turn, and the worker's final state is kept at
`refs/ldg/discarded/<run>-<task>`. File writes through the shell (`cat > f`, `sed -i`, `tee`) count as edits for
both snapshots and stuck detection.

**Handoff runs keep the run branch mergeable.** A failed task's commit is moved to `ldg/<id>-failed-<task>` and off
the run branch, so later tasks start from working code and `git merge --squash ldg/<id>` never brings in broken
files. Untracked files of 256 KB or more are left out of the starting snapshot (the start message lists them). The
default turn limit is 40 (`Turns: N` under the plan title). `handoff_status` shows how each attempt ended; review
"done" tasks whose worker hit a limit first.

**One task, one coherent change.** Each `### Tn` task should be a single verifiable step that fits one worker; the
validate/start check warns when a task looks too large (its body mentions more than three distinct `src/...` paths or
runs over 2500 characters): `task T1 looks large for one worker; consider splitting it`.

**ldg adds no tools; it states the limits.** Workers have only what is installed on the machine and what the project
provides (renderers, converters, test runners). `local_status` lists the limits: which models see images and which
formats (png/jpg/gif/webp/bmp; SVG or PDF only as text), the sandbox, and the network (blocked except localhost
on macOS; not isolated on Linux — see *Platforms*). Before a task with `verify` starts,
ldg checks that the programs those commands need exist, and fails at once if not; handoff and batch starts warn.

**Providing tools to the sandbox.** The caller hands workers what they need, as
`{"path": [dirs], "env": {"KEY": "value"}, "writable": [dirs]}`: `tools` on `local_task` / `batch_start` (CLI
`ldg task --tools '<json>'`), a `## Tools` section in a handoff plan (`path: <dir>`, `env: KEY=value`,
`writable: <dir>` lines), or `~/.config/ldg/tools.json` for every task. `path` directories go first on the worker's
PATH, `env` is set for it, and `writable` directories join what the sandbox lets it write (otherwise only its working
directory and temp dirs). ldg's own verify and prepare commands get the same PATH and env. Relative paths are
relative to the task's directory; in handoff and batch runs a directory missing from the worktree (ignored, such as
`node_modules/.bin`) is taken from your checkout. A missing directory stops the task before a worker starts. The
worker is told which programs it was given; transcripts record env names, not values (a worker that prints a value
still shows it in its own output, so don't pass secrets). `writable` needs ldg's sandbox (all harnesses but
`claude`).

**Before an edit task starts**, ldg checks that the project's dependencies resolve offline in the worker's sandbox
(Rust: `cargo metadata --offline` for this machine's target). If they don't, it fails within a second with the exact
error and the fix (`cargo fetch`), instead of starting a worker that can't build anything. Workers see your real
toolchain caches read-only (`CARGO_HOME`, `RUSTUP_HOME`, `GOMODCACHE`, with offline mode on; `~/.cargo/credentials*`
stays unreadable). A run that stops at its turn limit reports `status=max_turns`, never `success`.

**`local_status`**: health, model inventory, and running or recent local tasks.

**`ldg proxy`** sits between a harness and its model server. It logs, per model request, how much of the
previous request's prompt was kept unchanged (what lets the server reuse its cache), the time to the first byte, and the reported usage.
It can force thinking off (`--think-off`). It also works for a *frontier* session, if you opt in:

```bash
ldg proxy run --upstream https://api.anthropic.com -- claude   # frontier session; your login passes through, headers never logged
ldg proxy run -- pi                                          # any tool on the local model (Ollama upstream by default)
ldg claude --proxy [--think-off]                       # interactive Claude Code on the local model, via the proxy
```

`ldg proxy run` starts the proxy for the lifetime of the command, sets `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`,
`OLLAMA_HOST` and `CODEX_OSS_BASE_URL`, passes the exit code through, and prints a summary at the end, e.g.
`2 requests, prefix kept 100% avg, first byte 0.7s avg, ... (81% of input read from cache)`. Logs go to
`~/.local/state/ldg/proxy/`. The standalone form is `ldg proxy serve --port 11435 [--upstream URL] [--log FILE]`.

Tested with a subscription login on 2026-12-06: the prefix-kept metric matched Anthropic's cache reads (100% / 100%).
`LDG_PROXY_DUMP=<dir>` saves full request bodies for debugging (they contain the conversation).

Every call can be logged to JSONL (`LOCAL_DELEGATE_LOG`) with model, seconds, turns and status.

### Configuration (env)

| Var | Default |
|---|---|
| `LOCAL_DELEGATE_MODEL` | `ld-coder` (the `smart` alias) |
| `LOCAL_DELEGATE_FAST_MODEL` | `ld-fast` |
| `LOCAL_DELEGATE_OLLAMA` | `http://localhost:11434` |
| `LOCAL_DELEGATE_CLAUDE` | `claude` on PATH, else `~/.local/bin/claude` |
| `LOCAL_DELEGATE_COMPACT` | `131072` (Claude Code auto-compact window for workers) |
| `LOCAL_DELEGATE_LOG` | unset |

## Results

See [docs/benchmarks.md](docs/benchmarks.md).

<!-- RESULTS -->
| Alias | Model | Agentic tasks (hidden tests) | 7 tasks took | Prefill / decode |
|---|---|---|---|---|
| `ld-coder` | qwen3.6:35b-a3b-coding-nvfp4 (MoE, 3B active) | 6/7 | **11 min** | 2,386 / 100 tok/s |
| `ld-handoff` | qwen3.8:27b-dflash2-nvfp4 (dense) | **7/7** | 29 min | 408 / 45 tok/s |

8 models were measured, including gemma4 26B, gpt-oss 20B, inkling-2-mini, flint-1.1, muse-glimmer, and the qwen3.6 GGUF build. Interactive
delegation uses the fast model, because you review the diff anyway and a miss costs seconds. Unattended handoffs use the
model that got everything right.

## Lessons learned

1. **Prefer MLX tags on M5.** The same Qwen3.6-35B-A3B prefills at about 1,950 tok/s as `nvfp4` (MLX)
   versus about 1,350 tok/s as GGUF Q4_K_M. Prefill dominates agent loops because every turn re-sends context.
2. **MoE over dense for agents.** A 3–5B-active MoE decodes at about 90 tok/s; dense 27–32B models manage about
   35 tok/s here. Over 15–25 agent turns that is minutes per task.
3. **Give workers a real shell, sandboxed.** Prefix allowlists made the worker burn turns on denied
   heredocs and `python3 -c` calls (3/5 tasks passed, 574 s). With Claude Code's OS sandbox in edit mode, the same model
   scored 5/5 in 355 s.
4. **Reuse an existing agent harness** instead of writing an agent loop. Claude Code (`claude --bare -p`) was the
   first choice: you get its tools, sandbox and compaction for free, with only about 1.5k tokens of fixed prompt.
   In a head-to-head on the same model, pi (1.7k) with thinking off matched it at 2.5× the speed, so pi is now the
   default ([docs/harnesses.md](docs/harnesses.md)).
5. **Watch the defaults.** Some Ollama tags ship `presence_penalty 1.5` (bad for code), Claude Code assumes
   a 1M context for unknown models (set `CLAUDE_CODE_AUTO_COMPACT_WINDOW`), changing `num_ctx` per request
   reloads the model, and a binary named `ld` would shadow the system linker.
6. **Contain runaway generations.** We observed one worker response loop for 26k tokens (5 minutes). Workers
   run with `CLAUDE_CODE_MAX_OUTPUT_TOKENS=16000` and `API_TIMEOUT_MS=300000`, and every task has a wall-clock budget.
7. **The supervisor must verify, and it must own the acceptance tests.** Local models still miss edge cases (e.g.
   nearest-rank percentile at p=0). In the delegation benchmark, three models' plans completed but failed the hidden tests,
   because the worker wrote its own, weaker tests. Put the acceptance tests or the exact check in the task or plan.
8. **Never execute prose.** Every model, and Opus too, writes sentences next to commands. The plan parser only runs
   fenced or `backticked` lines. Before this fix, one sentence in `## Verify` cost a 2.7 h run.
9. **Under the OS sandbox, allow Bash outright.** Claude Code's own approval checks (e.g. for `VAR=x cmd`) become
   silent denials in headless mode. The sandbox is the real boundary.
10. **Ollama ignores thinking budgets and `max_completion_tokens`.** Only "thinking off" works
    (`thinking: {type: disabled}` or `reasoning_effort: "none"`), and only `max_tokens` caps output. A harness that sends
    `max_completion_tokens` (pi, by default) runs uncapped. With thinking on, single responses ran to the 16k cap
    (3 minutes each); raising the cap to 32k made results worse, not better.
11. **Measure the harness, not only the model.** The same model scored 8/14 to 12/14 depending on harness and
    thinking settings, and a missing `rg` binary in the sandbox silently broke pi's search tool. Use
    `ldg bench --harness … --repeat 3` and `ldg proxy` logs before trusting a single run.
12. **A private HOME hides the toolchain caches.** Sandboxing a worker with its own HOME gave it an empty
    `CARGO_HOME`. With no network, every `cargo` call failed, and the worker spent 50 turns looking for a way around it.
    It was then reported as `success`. Workers now get the real caches read-only, the run is preflighted, and
    hitting the turn limit is reported as such. Found through an incident write-up of a real delegation: keep
    transcripts (lesson 13).
13. **Keep every transcript, with a grade.** Bad worker behaviour is only fixable if you can see it.
    `ldg transcripts --failed` plus the `analyze-delegations` skill turn real failures into tool fixes or worker rules.
14. **Workers game the checks they can see.** Given an acceptance check, a worker will sometimes satisfy the check
    rather than the task: it creates the file a check looks for, or deletes the code a narrow test doesn't cover. Check
    the whole suite, protect the files the checks depend on, and review diffs before merging.
15. **One GPU, many sessions.** Two Claude sessions delegating at the same time slowed every worker turn from 1–3 s to
    20–40 s. The GPU gate now queues local work across sessions.

## License

Distributed under the Apache License, Version 2.0 (see `LICENSE-APACHE`) or the MIT
license (see `LICENSE-MIT`), at your option.

Contributions: unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you to the copyright holder is licensed under
both the Apache License, Version 2.0 and the MIT License, without any additional terms
or conditions.
