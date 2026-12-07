# Worker harnesses: is Claude Code the right one?

`local_task` drives a local model through an agent *harness*: the loop, the system prompt, the tool definitions
and the edit format. This page compares Claude Code (`claude --bare -p`) with open-source alternatives, using
the same model, tasks, sandbox and hidden tests.

**Verdict (2026-12-06): the default worker harness is now `pi+think-off`** — pi with thinking off. It matched Claude Code's pass rate (81% vs 80% on the hidden-test tasks) in a third to half the time per task (see Results). Claude Code remains the
fallback when pi isn't set up; `LOCAL_DELEGATE_HARNESS=claude` restores it.

| Harness | Version | API it speaks to Ollama | Own sandbox | How ldg runs it |
|---|---|---|---|---|
| **Claude Code** `--bare -p` | 2.1.337 | Anthropic Messages (`/v1/messages`) | Seatbelt (`--settings sandbox`) | its own sandbox |
| **pi** (`@earendil-works/pi-coding-agent`) | 0.84.1 | OpenAI chat completions | none ("isolation must come from the OS") | ldg Seatbelt profile |
| **opencode** | 1.17.18 | OpenAI chat completions (`@ai-sdk/openai-compatible`) | none | ldg Seatbelt profile |
| **qwen-code** | 0.29.4 | OpenAI chat completions | optional (sandbox-exec or docker) | ldg Seatbelt profile (its own off: profiles can't nest) |
| **Codex CLI** `exec --oss` | 0.174.0 | OpenAI Responses (`/v1/responses`) | Seatbelt | ldg Seatbelt profile (its own set to `danger-full-access`: profiles can't nest) |

Pick one with `ldg task --harness <spec>`, `local_task {harness: …}`, `LOCAL_DELEGATE_HARNESS`, or
`ldg bench --suites agent --harness claude,pi,… --repeat 3`. A spec is `name[+option…]`:

| Option | Effect |
|---|---|
| `think-off` | Thinking off. pi does it itself (`--thinking off` → `reasoning_effort: "none"`); other harnesses go through `ldg proxy`, which rewrites each request. Ollama ignores thinking *budgets*, so off is the only control that works. |
| `out32k` | 32k output tokens per response instead of 16k. |
| `proxy` | Route through `ldg proxy` only to log prefix reuse, time to first byte and tokens (also `LDG_PROXY_LOG=<file>`). |
| `guards` | pi only: little-coder's result guards (`scripts/setup-harnesses.sh --guards`). |

`scripts/setup-harnesses.sh` sets up pi (privately, if not on PATH) plus the `rg` and `fd` binaries its
search tools need; `--compare` adds qwen-code and Codex. Nothing goes into global npm.

## The shared sandbox (non-Claude harnesses)

`ldg sandbox -- <cmd>` shows the profile in action. Every non-Claude harness runs under `sandbox-exec` with:

* **writes** only in the task directory (in edit mode) and a private home `~/.local/state/ldg/hhome/<harness>`, which holds its config, caches and `TMPDIR`;
* **network**: outbound to `localhost` only. No DNS, so DNS can't be used to exfiltrate data;
* **reads** of credential stores denied: `~/.ssh`, `~/.aws`, `~/.claude*`, the harnesses' real configs, and keychains;
* **environment**: cleared, except PATH, locale and user, so no API keys are inherited;
* **toolchain caches**: the real `CARGO_HOME`, `RUSTUP_HOME` and `GOMODCACHE`, readable but not writable, with Cargo and Go in offline mode. `~/.cargo/credentials*` is denied. Before an edit task, ldg checks that dependencies resolve offline in this sandbox. `ldg sandbox` uses exactly this environment.

The profile matches outbound traffic on the *remote* address only.

`claude --bare` is a light harness: in bare mode it sends only three tools and a few hundred tokens of system prompt. Only pi is comparable. claude also requests adaptive thinking at effort `high` (`thinking: {type: adaptive}`), which Ollama maps to thinking on; the OpenAI-API harnesses leave thinking at the model's default.

At about 2,400 tok/s prefill, with Ollama reusing the cached prefix between turns, 13k tokens of fixed overhead cost about 5 s once per task.

## Results

All runs use `ld-coder` (qwen3.6:35b-a3b-coding-nvfp4) unless noted, on the 7 agent fixtures graded by hidden tests,
with limits of 600 s per py task and 900 s per rs task. Raw data: `bench/results/2026-12-06-*.{json,log}`, with
per-request proxy logs in `*-proxy.jsonl`.

The dropped-harness screen, the Claude Code vs pi variant comparison, and the handoff-model run are in [benchmarks.md](benchmarks.md).

### Remaining known limits

* pi has no `--max-turns`. ldg's pi extension counts turns and, past `max_turns`, refuses tool calls and stops the
  agent. Verified with `--max-turns 3`, which stopped at turn 4. The default bash timeout (120 s) is also verified:
  `sleep 1000` was cut off at 120 s.
* The `think-off` proxy for non-pi harnesses rewrites the request body. It's an HTTP/1.1, one-request-per-connection
  proxy: fine for a local worker, not built for high concurrency.
