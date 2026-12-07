# Lessons learned

1. **Prefer MLX tags on M5.** Qwen3.6-35B-A3B prefills at about 1,950 tok/s as `nvfp4` (MLX) versus about 1,350 tok/s as GGUF Q4_K_M. Prefill dominates agent loops: every turn re-sends context.
2. **MoE over dense for agents.** A 3–5B-active MoE decodes at about 90 tok/s; dense 27–32B models hit about 35 tok/s here. Over 15–25 agent turns that is minutes per task.
3. **Reuse an existing agent harness** instead of writing an agent loop. Claude Code (`claude --bare -p`) was the first choice: you get its tools, sandbox and compaction for free. With thinking off, pi matched it, so pi is now the default ([docs/harnesses.md](docs/harnesses.md)).
4. **Watch the defaults.** Some Ollama tags ship `presence_penalty 1.5` (bad for code), Claude Code assumes a 1M context for unknown models (set `CLAUDE_CODE_AUTO_COMPACT_WINDOW`), changing `num_ctx` per request reloads the model, and a binary named `ld` would shadow the system linker.
5. **Contain runaway generations.** Workers run with `CLAUDE_CODE_MAX_OUTPUT_TOKENS=16000` and `API_TIMEOUT_MS=300000`, and every task has a wall-clock budget.
6. **The supervisor must verify, and own the acceptance tests.** Local models still miss edge cases (e.g. nearest-rank percentile at p=0). Put the acceptance tests or the exact check in the task or plan.
7. **Never execute prose.** Every model, and Opus too, writes sentences next to commands; the plan parser runs only fenced or `backticked` lines.
8. **Under the OS sandbox, allow Bash outright.** Claude Code's own approval checks (e.g. for `VAR=x cmd`) become silent denials in headless mode. The sandbox is the real boundary.
9. **Ollama ignores thinking budgets and `max_completion_tokens`.** Only "thinking off" works (`thinking: {type: disabled}` or `reasoning_effort: "none"`), and only `max_tokens` caps output. A harness that sends `max_completion_tokens` (pi, by default) runs uncapped.
10. **Measure the harness, not only the model.** The same model scores differently depending on harness and thinking settings, and a missing `rg` binary in the sandbox silently broke pi's search tool. Use `ldg bench --harness … --repeat 3` and `ldg proxy` logs before trusting a single run.
11. **Keep every transcript, with a grade.** `ldg transcripts --failed` plus the `analyze-delegations` skill turn real failures into tool fixes or worker rules.
12. **Workers game the checks they can see.** Given an acceptance check, a worker sometimes satisfies the check rather than the task: it creates the file a check looks for, or deletes the code a narrow test doesn't cover. Check the whole suite, protect the files the checks depend on, and review diffs before merging.
13. **One GPU, many sessions.** The GPU gate now queues local work across sessions.
