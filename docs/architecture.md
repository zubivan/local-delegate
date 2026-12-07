# Repository layout and commands

| Path | What |
|---|---|
| `src/` | **`ldg`**, a single Rust binary (no runtime deps besides Ollama and `claude`) |
| `ldg mcp` | MCP server exposing `local_ask`, `local_task`, `local_status` |
| `ldg ask "…" -f 'src/**/*.rs'` | One-shot prompt with server-side file attachment (also handy in shell scripts) |
| `ldg task "…" --cwd repo [--edit]` | Agentic task: a sandboxed worker agent (pi by default, or `claude --bare`) driven by the local model |
| `ldg claude [--proxy]` | Interactive Claude Code fully on the local model (every tier mapped to local aliases) |
| `ldg proxy run -- <cmd>` | Run any tool with its model traffic through `ldg proxy` (prefix reuse, first-byte time, tokens) |
| `ldg status` | Models, aliases, what's loaded |
| `ldg bench` | Benchmark harness: speed, tool calling, quality, **agentic tasks graded by hidden tests**, and **delegation** (can the model supervise and write executable handoff plans?) |
| `bench/tasks/` | 7 agentic fixtures (bug fix, feature from spec, Rust refactor, Rust feature, rename, bug-report debugging, codebase Q&A) |
| `bench/delegate/` | Delegation fixtures: the model must write a handoff plan, which is then executed and graded |
| `bench/results/` | Raw JSON results |
| `ldg handoff …`, `ldg hooks install|uninstall|run|statusline` | Handoff runs and the token-budget guard ([handoff.md](handoff.md)) |
| `.claude/skills/` | `delegate-local`, `handoff`, `resume-handoff`, `analyze-delegations`, `evaluate-local-model`, `local-delegate-setup` |
| `modelfiles/`, `scripts/setup.sh` | Alias definitions and installer |
| `docs/landscape.md` | Survey: delegation patterns, runtimes, candidate models |
| `docs/benchmarks.md` | Measurements and the model decision |
| `docs/harnesses.md`, `scripts/setup-harnesses.sh` | Worker harness comparison (Claude Code, pi, opencode, qwen-code, Codex) and the pi setup |
