# Worker harnesses: is Claude Code the right one?

`local_task` drives a local model through an agent *harness*: the loop, the system prompt, the tool definitions
and the edit format. This page compares Claude Code (`claude --bare -p`) with the open-source alternatives, using
the same model, tasks, sandbox and hidden tests.

**Verdict (2026-12-06): the default worker harness is now `pi+think-off`** — pi, with the model's thinking switched
off. It matched Claude Code's pass rate (81% vs 80% on the hidden-test tasks) in a third to half the time per task
(see Results). Claude Code remains the
fallback when pi isn't set up, and `LOCAL_DELEGATE_HARNESS=claude` restores it.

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

`scripts/setup-harnesses.sh` sets up pi (privately, if it isn't on PATH) plus the `rg` and `fd` binaries its
search tools need; `--compare` adds qwen-code and Codex. Nothing goes into global npm.

## The shared sandbox (non-Claude harnesses)

`ldg sandbox -- <cmd>` shows the profile in action. Every non-Claude harness runs under `sandbox-exec` with:

* **writes** allowed only in the task directory (in edit mode) and a private home `~/.local/state/ldg/hhome/<harness>`, which holds its config, caches and `TMPDIR`;
* **network**: outbound to `localhost` only. There is no DNS, so DNS can't be used to exfiltrate data either;
* **reads** of credential stores denied: `~/.ssh`, `~/.aws`, `~/.claude*`, the harnesses' real configs, and keychains;
* **environment**: cleared, except PATH, locale and user, so no API keys are inherited.
* **toolchain caches**: the real `CARGO_HOME`, `RUSTUP_HOME` and `GOMODCACHE`, readable but not writable, with Cargo and Go in offline mode. `~/.cargo/credentials*` is denied. Before an edit task, ldg checks that the dependencies resolve offline in this sandbox (incident 2026-12-06: with an empty private `CARGO_HOME` every `cargo` call failed). `ldg sandbox` uses exactly this environment.

Measured with probes: writes to the task directory work, while writes to the home directory, reads of `~/.ssh` or `~/.claude.json`,
and requests to example.com all fail, and Ollama, cargo and python work. One pitfall we hit: `(allow network* (local ip "localhost:*"))`
together with the mDNSResponder socket let ordinary internet connections through. The profile therefore matches outbound
traffic on the *remote* address only.

## Fixed prompt overhead per turn

This is the first request each harness sent for the same edit task, captured with a recording mock server. Token counts are
estimated at about 4 chars per token.

| Harness | Request size | System prompt | Tool definitions | Tools |
|---|---:|---:|---:|---|
| Claude Code `--bare` | **1.5k** | 0.3k | 1.1k | 3: Bash, Edit, Read |
| pi | **1.7k** | 0.8k | 0.8k | 4: read, bash, edit, write |
| opencode | 7.6k | 2.4k | 5.0k | 9: bash, edit, glob, grep, read, skill, task, todowrite, write |
| Codex | 11.5k | (in input) | 4.7k | 9: exec_command, write_stdin, request_user_input, view_image, multi_agent_v1, goals ×3, web_search |
| qwen-code | 13.1k | 4.8k | 5.0k | 10: read_file, edit, write_file, grep_search, glob, run_shell_command, notebook_edit, skill, tool_call, tool_search |

`claude --bare` is already a *light* harness: in bare mode, Claude Code sends only three tools and a few hundred
tokens of system prompt. Only pi is comparable. It also requests adaptive thinking at effort `high`
(`thinking: {type: adaptive}`), which Ollama maps to think=on. The OpenAI-API harnesses leave thinking at the model's default.

At about 2,400 tok/s prefill, with Ollama reusing the cached prefix between turns, 13k tokens of fixed overhead
costs about 5 s once per task. Overhead therefore matters less than how well the model works with the tools and loop
a harness gives it. That needs measuring:

## Results

All runs use `ld-coder` (qwen3.6:35b-a3b-coding-nvfp4) unless noted, on the 7 agent fixtures graded by hidden tests,
with limits of 600 s per py task and 900 s per rs task. Raw data: `bench/results/2026-12-06-*.{json,log}`, with
per-request proxy logs in `*-proxy.jsonl`.

### Screen: dropped harnesses

| Harness | Result | Decision |
|---|---|---|
| opencode | 5/7 in one run (its times were inflated by overlapping GPU use), 5× the fixed prompt of claude or pi | not pursued |
| qwen-code | 1/3 before it was stopped: a timeout and a failed read-only task | dropped |
| Codex `exec --oss` | 11.5k-token fixed prompt, Responses API, no advantage in the screen | dropped |

### Claude Code vs pi, and the settings experiments

| Variant | Runs | Passed | Mean per run | Timeouts | Source |
|---|---:|---:|---:|---:|---|
| claude (thinking on, as shipped) | 21 + 14 | **28/35** (80%) | 187 s | 0 | harness, experiments |
| claude + think-off | 14 | 8/14 | 80 s | 0 (+1 out of turns) | experiments |
| claude + out32k | 14 | 11/14 | 232 s | 3 | experiments |
| pi (thinking on, uncapped †) | 21 + 14 | 22/35 | 230 s | 7 | harness, experiments |
| pi (thinking on, capped) | 21 | 13/21 | 134 s ‡ | 0 | confirm |
| pi + guards | 14 | 8/14 | 154 s | 1 (+1 aborted) | experiments |
| **pi + think-off** (`rg`/`fd` missing §) | 14 + 21 | 27/35 (77%) | **76 s** | 1 | experiments, confirm |
| **pi + think-off** (with `rg`/`fd`) | 21 | **17/21** (81%) | 106 s (66 s without the hang ¶) | 1 ¶ | tools |

† pi sends its output cap as `max_completion_tokens`, which Ollama ignores (measured: `max_tokens: 20` → 20 tokens,
`max_completion_tokens: 20` → 691), so pi ran **without any output cap**. Its "timeouts" were single generations that
never ended. ldg now sets `maxTokensField: "max_tokens"`.
‡ includes one run that spanned 8 minutes of system sleep.
§ pi's `grep` and `find` tools need `rg` and `fd`. In ldg's sandbox (offline, private home) pi couldn't download them,
so those tools returned an error, and the model either fell back to `bash` or retried. That hit the search-heavy
py-rename hardest (1/5, against 5/5 for claude). `scripts/setup-harnesses.sh` now installs them.
¶ the worker's code hung inside its own `cargo test`, and pi's bash has no default timeout, so it waited out the
900 s limit (the grader then hung on the same tests). ldg now loads a small pi extension (`src/assets/pi-ldg.ts`)
that gives bash calls a 120 s default timeout, like Claude Code's, and the grader stops after 300 s.

With the tools installed, py-rename went from 1/5 to 2/3, and pi + think-off passed 17/21, level with claude's 80%.
Per task, the two are level everywhere. py-bugfix, the percentile edge case, is missed by every variant most of the
time (claude 1/5 there).

Prompt caching was not a problem for any variant. On every turn of every variant the proxy measured
`prefix_kept` = 1.0: each request extended the previous one, and Ollama reported the reused prefix
(`cache_read_input_tokens` on the Anthropic API, `cached_tokens` on the OpenAI API). The poor cache reuse that
arXiv 2609.33812 (Sep 2026) found for Claude Code behind gateways doesn't happen with Ollama.

### What the numbers say

* **With thinking on, a single response can run away.** Ollama ignores `budget_tokens`, so a thinking model may think
  until it hits the output cap: 16k tokens take about 3 minutes and 32k about 6.5. The proxy logged 4 responses at the
  16k cap for claude and 3 at the 32k cap for `out32k`. **Raising the cap made things worse**: the doug.sh fix (32k
  against truncated writes, Sep 2026) solves a problem we don't have, since no response *without* thinking came near 16k.
* **Thinking off helps pi and hurts Claude Code.** pi + think-off is as accurate as claude with thinking, and 2.5×
  faster. Claude Code without thinking lost 4 of 14 and once looped for 51 turns. Our guess, not measured: Claude
  Code's prompt and tools are tuned for a model that reasons first, while pi's short prompt and plain tools suit a
  non-thinking coder.
* **little-coder's guards did not help** (8/14), and they cost time. No per-guard ablations are published upstream either.
* **Repeat runs matter.** Single runs flipped pass/fail and varied 4× in time. Two to three repeats were enough to see
  the large gaps here, not to rank variants a task apart (arXiv 2609.33812 needs dozens of runs per arm for that).

### The handoff model under pi + think-off

`ld-handoff` (qwen3.8:27b, dense) on `pi+think-off`, one run (`2026-12-06-handoff-{pi,plan}.json`):

| | Agent tasks | Agent time | Delegation plan run |
|---|---:|---:|---:|
| claude (2026-12-05, 06) | 7/7, 7/7 | 1,764 s, 1,873 s | 1/1 in 731 s |
| pi + think-off | 6/7 (rs-feature failed, 58 turns) | 1,146 s | **1/1 in 296 s** |

The unattended plan run, which is what `ld-handoff` is for, passed 2.5× faster. Unattended handoffs use the same
default harness as `local_task`.

### Remaining known limits

* pi has no `--max-turns`. ldg's pi extension counts turns and, past `max_turns`, refuses tool calls and stops the
  agent. Verified with `--max-turns 3`, which stopped at turn 4. The default bash timeout (120 s) is also verified:
  `sleep 1000` was cut off at 120 s.
* The `think-off` proxy for non-pi harnesses rewrites the request body. It's an HTTP/1.1, one-request-per-connection
  proxy: fine for a local worker, not built for high concurrency.
