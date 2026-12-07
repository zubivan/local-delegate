# Tools reference

**`local_ask`** `{prompt, files?, cwd?, model?, think?, json?}`: one generation. Files, globs and
`path:10-80` ranges are read **by the server**, so their contents never enter Claude's context (up to
150k tokens of attachments). Use it to summarise logs, explain modules, do first-pass reviews, draft docs
or extract JSON.

**`local_task`** `{task, cwd, mode: read|edit, allow_commands?, sandbox?, max_turns?, timeout_s?, harness?, verify?}` or `{continue, answer}`: runs a
worker agent on the local model. The default harness is **pi with thinking off** (`pi+think-off`), which matched
Claude Code's pass rate in a third to half the time ([docs/harnesses.md](docs/harnesses.md)); `harness: "claude"`
(or when pi isn't set up) spawns `claude --bare -p --model ld-coder` against Ollama instead. Either way there is
no agent loop to maintain.
- **read** (default): read and search tools only. Claude Code also gets the shell command prefixes from
  `allow_commands`; pi gets a shell when `allow_commands` is set, with `cwd` kept read-only by the OS sandbox.
- **edit**: edit/write, plus *any* shell command inside an **OS sandbox** (Seatbelt on macOS, bubblewrap
  on Linux — see [platforms.md](platforms.md)): Claude Code's own, or ldg's profile for pi. Writes stay in `cwd`. macOS blocks
  all network except localhost; on Linux the network is not isolated (workers reach Ollama on localhost).
- It returns the worker's final report plus `git status` and diffstat.
- Safety: pi runs under ldg's OS-sandbox profile (Seatbelt on macOS, bubblewrap on Linux) with a cleared
  environment, a private home and no access to credential
  stores. Claude Code runs in `--bare` mode: hooks, plugins and CLAUDE.md are skipped, the keychain is never
  read, so no Anthropic credentials reach the local server. Web tools and nested subagents are disabled.

**Watching and reviewing delegated work.** Every `local_task` (from MCP, the CLI, handoff runs or the benchmark):
- reports progress via MCP messages such as
  `local_task 1m12s · turn 7 · bash: cargo test -q · edited parser.rs · 1 failed tool call · 48k tok in / 3k out`;
- shows in `ldg status` / `local_status` while running and for an hour after, with a step log
  (`~/.local/state/ldg/tasks/<id>.log`, one line per step and failed tool calls: `tail -f` it);
- leaves a full transcript (`~/.local/state/ldg/transcripts/<id>.jsonl`, kept up to 2 GB): the task, the worker's
  instructions, every message, tool call and result, the outcome, and a grade where one is known (benchmark hidden
  tests, handoff verify). `ldg transcripts [--failed] [--source mcp|handoff|bench]` lists them, and
  `ldg transcripts <id> [--full]` renders one as compact markdown for a model to review. The skill
  `analyze-delegations` turns recurring mistakes into ldg fixes or into rules in `~/.config/ldg/worker-rules.md`,
  which ldg appends to every worker's instructions.

**Verified results.** `local_task verify=[...]` (CLI `--verify`, repeatable): after the worker stops, ldg runs the
commands itself, quotes their output in the result, and on failure starts a fresh worker with the failure (`retries`,
default 1). `status=success` then means verified; otherwise `verify_failed`. A worker that ended with `max_turns`,
`timeout` or `stuck` is not retried: in a 42-task run only 1 of 7 such retries passed. Give it what it lacked
instead.

**A worker can ask.** A `local_task` worker blocked by a decision the task leaves open, where a wrong guess would
waste the work, ends its report with `QUESTION: …` and `DEFAULT: …`. The result then has `status=question`, the
question, its default, a check of the state so far and a task id. `local_task {continue: <id>, answer: "…"}`
(CLI `ldg task --continue <id> --answer …`; `"default"` = go on with its default) starts a fresh worker on the same
files with the original task, every question and answer so far and its previous report. Asking ends the attempt, so
nothing holds the GPU while the parent thinks. Up to 2 questions per task; after that workers decide and list each
choice as `ASSUMED: …` (`batch_status task=<id>` shows them). A question asked again after its answer stops the task
(`stuck`). In a batch the asking task is parked (its edits kept as a commit on its branch) while the others go on;
in a handoff run the run waits. Either way `ldg batch wait` / `ldg handoff wait` return as soon as a question
appears, waking the supervising session; answer with `batch_answer` / `handoff_answer` (CLI `ldg batch answer [task]
<answer>`, `ldg handoff answer <answer>`). If nobody is watching (no wait or status call in the last 10 minutes), or
nobody answers within 30 minutes (`answer_timeout_s` for batches), the worker goes on with its default, and status
lists it under "Answered by default" for review. Design: [docs/ask-parent.md](docs/ask-parent.md).

**Stuck workers are stopped.** If 8 of the last 10 tool calls are near-identical with no file edits (inline-code
experiments such as `node -e` count as one command), or the same error repeats 4 times in 8 calls with no edit, ldg
stops the worker: `status=stuck`, with the reason. Replayed over 49 stored runs it fired twice, both real loops
(a 15-minute hilbert run would have stopped at 7 minutes). `LDG_STUCK=off` disables it.

**A passing state is not lost.** Workers pass their checks partway through, then keep
"improving", break the code and run out of turns. After each edit,
ldg snapshots the worktree. When an attempt fails verification, ldg
tries the snapshots newest first and keeps the newest that passes: the task counts as passed, its commit message and
journal name the turn, and the worker's final state is kept at `refs/ldg/discarded/<run>-<task>`. Shell writes
(`cat > f`, `sed -i`, `tee`) count as edits for both snapshots and stuck detection.

**Handoff runs keep the run branch mergeable.** A failed task's commit moves to `ldg/<id>-failed-<task>`, off the run
branch. The
starting snapshot skips untracked files of 256 KB or more (the start message lists them). The default turn limit is
40 (`Turns: N` under the plan title); `handoff_status` shows how each attempt ended, so review "done" tasks that hit
the limit first.

**One task, one coherent change.** Each `### Tn` task should be a single verifiable step for one worker. The
validate/start check warns when a task is too large (its body names more than three distinct `src/...` paths or runs
over 2500 characters): `task T1 looks large for one worker; consider splitting it`.

**ldg adds no tools; it states the limits.** Workers use only what the machine and project provide. `local_status` lists which models see images, which formats work (png/jpg/gif/webp/bmp; SVG or PDF as text only), the sandbox, and the network (on macOS, blocked except localhost; on Linux, not isolated — see [platforms.md](platforms.md)). Before a `verify` task starts, ldg checks that its commands exist and fails if not; handoff and batch starts warn.

**Providing tools to the sandbox.** Pass tools as `{"path": [dirs], "env": {"KEY": "value"}, "writable": [dirs]}`: `tools` on `local_task` / `batch_start` (CLI `ldg task --tools '<json>'`), a `## Tools` section in a handoff plan (`path: <dir>`, `env: KEY=value`, `writable: <dir>` lines), or `~/.config/ldg/tools.json` for every task. `path` dirs go first on the worker's PATH; `env` is set for it; `writable` dirs join what the sandbox allows writing (otherwise only its working directory and temp dirs). ldg's own verify and prepare commands get the same PATH and env. Relative paths are relative to the task's directory. In handoff and batch runs, a directory missing from the worktree (ignored, such as `node_modules/.bin`) is taken from your checkout; a missing directory stops the task before a worker starts. The worker is told which programs it was given. Transcripts record env names, not values, so do not pass secrets. `writable` needs ldg's sandbox (all harnesses but `claude`).

**Before an edit task starts**, ldg checks that the project's dependencies resolve offline in the worker's sandbox
(Rust: `cargo metadata --offline` for this machine's target). If they don't, it fails within a second with the exact
error and fix (`cargo fetch`). Workers see your real toolchain
caches read-only (`CARGO_HOME`, `RUSTUP_HOME`, `GOMODCACHE`, offline mode on; `~/.cargo/credentials*` stays
unreadable).

**`local_status`**: health, model inventory, and running or recent local tasks.

**`ldg proxy`** sits between a harness and its model server. Per request it logs how much of the
previous prompt was kept unchanged (cache reuse), time to first byte, and reported usage. It can force thinking off (`--think-off`). It also works for a *frontier* session, if you opt in:

```bash
ldg proxy run --upstream https://api.anthropic.com -- claude   # frontier session; your login passes through, headers never logged
ldg proxy run -- pi                                          # any tool on the local model (Ollama upstream by default)
ldg claude --proxy [--think-off]                       # interactive Claude Code on the local model, via the proxy
```

`ldg proxy run` starts the proxy for the command's lifetime, sets `ANTHROPIC_BASE_URL`, `OPENAI_BASE_URL`,
`OLLAMA_HOST` and `CODEX_OSS_BASE_URL`, passes the exit code through, and prints an end summary, e.g.
`2 requests, prefix kept 100% avg, first byte 0.7s avg, ... (81% of input read from cache)`. Logs go to
`~/.local/state/ldg/proxy/`. Standalone: `ldg proxy serve --port 11435 [--upstream URL] [--log FILE]`.

`LDG_PROXY_DUMP=<dir>` saves full request bodies for debugging (they contain the conversation).

Every call can be logged to JSONL (`LOCAL_DELEGATE_LOG`) with model, seconds, turns and status.

## Configuration (env)

| Var | Default |
|---|---|
| `LOCAL_DELEGATE_MODEL` | `ld-coder` (the `smart` alias) |
| `LOCAL_DELEGATE_FAST_MODEL` | `ld-fast` |
| `LOCAL_DELEGATE_OLLAMA` | `http://localhost:11434` |
| `LOCAL_DELEGATE_CLAUDE` | `claude` on PATH, else `~/.local/bin/claude` |
| `LOCAL_DELEGATE_COMPACT` | `131072` (Claude Code auto-compact window for workers) |
| `LOCAL_DELEGATE_LOG` | unset |
