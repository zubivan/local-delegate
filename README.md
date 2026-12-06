# local-delegate

Let Claude (Opus, in Claude Code) **delegate work to a local model** running on this Mac's GPU: free,
private, and fast. The frontier model keeps planning, judgement and review; the local model does the
grunt work such as bulk reading, mechanical edits, and making tests pass.

Built and measured on an **M5 Pro (16-core GPU), 48 GB unified memory, macOS 26, Ollama 0.40 (MLX backend)**.

```
            ┌──────────── Claude Code (Opus) ────────────┐
            │  plans, decides, reviews diffs             │
            └──────┬───────────────────────┬─────────────┘
          local_ask│ (MCP)        local_task│ (MCP)
                   ▼                        ▼
        ldg reads files itself   claude --bare -p  (isolated, sandboxed, no Anthropic creds)
        → one /api/chat call       ANTHROPIC_BASE_URL=http://localhost:11434
                   │                        │  Read/Grep/Glob/Edit/Bash
                   └──────────┬─────────────┘
                              ▼
                 Ollama (MLX, nvfp4) ── ld-coder ── <model, see below>
```

## Quick start

```bash
scripts/setup.sh --register --server-env --hooks
```

This does four things:
1. Builds `ldg` and installs it to `~/.cargo/bin`.
2. Pulls the recommended model and creates the `ld-coder` and `ld-fast` aliases with tuned context and sampling.
3. Sets Ollama keep-alive and parallelism.
4. Registers the MCP server for all your Claude Code projects and symlinks the skills from `.claude/skills/`.
5. With `--hooks`, installs the token-budget guard and status line into `~/.claude/settings.json`.

In this repo, `.mcp.json` registers the server for the project automatically. Then, in any Claude Code
session, try: *"use local_task to find where we parse config and list every key"*.

## What's in here

| Path | What |
|---|---|
| `src/` | **`ldg`**, a single Rust binary (no runtime deps besides Ollama and `claude`) |
| `ldg mcp` | MCP server exposing `local_ask`, `local_task`, `local_status` |
| `ldg ask "…" -f 'src/**/*.rs'` | One-shot prompt with server-side file attachment (also handy in shell scripts) |
| `ldg task "…" --cwd repo [--edit]` | Agentic task: headless Claude Code driven by the local model |
| `ldg claude` | Interactive Claude Code fully on the local model (every tier mapped to local aliases) |
| `ldg status` | Models, aliases, what's loaded |
| `ldg bench` | Benchmark harness: speed, tool calling, quality, **agentic tasks graded by hidden tests**, and **delegation** (can the model supervise and write executable handoff plans?) |
| `bench/tasks/` | 7 agentic fixtures (bug fix, feature from spec, Rust refactor, Rust feature, rename, bug-report debugging, codebase Q&A) |
| `bench/delegate/` | Delegation fixtures: the model must write a handoff plan, which is then executed and graded |
| `bench/results/` | Raw JSON results |
| `ldg handoff …`, `ldg hook …`, `ldg statusline`, `ldg install-hooks` | Handoff runs and the token-budget guard (below) |
| `.claude/skills/` | `delegate-local`, `handoff`, `resume-handoff`, `evaluate-local-model`, `local-delegate-setup` |
| `modelfiles/`, `scripts/setup.sh` | Alias definitions and installer |
| `docs/landscape.md` | Survey: delegation patterns, runtimes, candidate models |
| `docs/benchmarks.md` | Measurements and the model decision |

## Never lose work to an exhausted session: handoff → local run → frontier resume

```
 Opus session ──(guard: ctx 85% / 5h-limit 90%)──► writes .ldg/plan.md ──► handoff_start
                                                                               │ detached, caffeinated
                                                                               ▼
   worktree ~/.local/state/ldg/worktrees/<repo>-<id>, branch ldg/<id> (snapshot incl. uncommitted work)
   for each task: sandboxed local_task → verify → (retry once with failure output) → commit → journal
                                                                               │ macOS notification
 next Opus session ◄──(SessionStart hook: "handoff awaits review")─────────────┘
   handoff_status → review diff → fix → git merge --squash ldg/<id> → handoff_done
```

* **Plan format**: `ldg handoff template`: goal, context (the worker sees nothing else), prepare commands
  (network allowed), verify commands, and `### [ ] T1: …` tasks. Statuses are updated in place (`[x]`, `[!]`, `[~]`).
* **Guard**: `ldg install-hooks` adds, append-only with a backup, a status line that records
  `context_window.used_percentage` and `rate_limits.five_hour/seven_day.used_percentage` per session (hooks
  don't receive these), plus hooks:
  * UserPromptSubmit / PostToolUse / Stop → `ldg hook guard` injects "prepare a plan" at 70% context or 80% of a
    usage limit, and "hand off now" at 85% / 90%. At "now", Stop blocks so Claude must act. It fires once per
    level and goes quiet when a run is already active. Thresholds: `LDG_CTX_WARN`, `LDG_CTX_HANDOFF`, `LDG_LIMIT_WARN`, `LDG_LIMIT_HANDOFF`.
  * SessionStart → surfaces unreviewed runs; PreCompact → keeps handoff state in the compaction summary.
  * An existing status line command is preserved: it is chained via `LDG_STATUSLINE_CHAIN`.
* **CLI**: `ldg handoff start|status|list|stop|done|validate|template`. MCP: `handoff_start`, `handoff_status`, `handoff_done`.
* Skills: `handoff` (how to write a plan a blind worker can execute) and `resume-handoff` (how to review and integrate).

## The tools

**`local_ask`** `{prompt, files?, cwd?, model?, think?, json?}`: a single generation. Files, globs and
`path:10-80` ranges are read **by the server**, so their contents never enter Claude's context (up to about
150k tokens of attachments). Use it to summarise logs, explain modules, do first-pass reviews, draft docs,
or extract JSON.

**`local_task`** `{task, cwd, mode: read|edit, allow_commands?, sandbox?, max_turns?, timeout_s?}`: spawns
`claude --bare -p --model ld-coder` against Ollama. The local model drives Claude Code's own tools, so there
is no home-grown agent loop to maintain.
- **read** (default): Read/Grep/Glob only, plus shell command prefixes from `allow_commands`.
- **edit**: Edit/Write, plus *any* shell command inside Claude Code's **OS sandbox** (Seatbelt). Writes are
  confined to `cwd` and there is no network.
- It returns the worker's final report plus `git status` and diffstat.
- Safety: `--bare` means hooks, plugins and CLAUDE.md are skipped and the keychain is never read, so no
  Anthropic credentials are sent to the local server. Web tools and nested subagents are disabled.

**`local_status`**: health and model inventory.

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
4. **Reuse Claude Code as the worker harness** (`claude --bare -p`) instead of writing an agent loop:
   you get its edit tools, permissions, sandbox and compaction for free. Its system prompt in `--bare` is
   only about 1.2k tokens, so it costs little on a local model.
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
