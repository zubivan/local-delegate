# Benchmarks and model choice

## Summary

See [docs/benchmarks.md](docs/benchmarks.md).

<!-- RESULTS -->
| Alias | Model | Agentic tasks (hidden tests) | 7 tasks took | Prefill / decode |
|---|---|---|---|---|
| `ld-coder` | qwen4:35b-a3b-dflash2-nvfp4 (MoE, 3B active) | **7/7** (and 7/7 with `pi`) | **6 min** with `pi`, 11 min with `claude` | 880 / 78 tok/s |
| `ld-handoff` | qwen4:35b-a3b-dflash2-nvfp4 (same as `ld-coder`) | **14/14** over two runs (qwen3.8 27B: 13/14) | 6 min per pass (qwen3.8: 21 min) | 880 / 78 tok/s |

Since 2026-12-12 one model serves every tier: Qwen4 was both the fastest and the most reliable, so interactive delegation and unattended handoffs share one loaded runner.

Hardware: **M5 Pro (16-core GPU), 48 GB unified memory, macOS 26, Ollama 0.40.21** (0.40.22 for the 2026-12-12 Qwen4 run) (MLX runner for `nvfp4`/`-mlx` tags, llama.cpp for GGUF). Numbers from `ldg bench` (`src/bench.rs`). Raw data in `bench/results/`. Each model ran alone on the GPU.

## Decision

| Alias | Model | Why |
|---|---|---|
| `ld-coder` (`local_task`, `local_ask`) | **qwen4:35b-a3b-dflash2-nvfp4** | 14/14 agentic tasks across both harnesses (qwen3.6 coding: 12/14), executed the delegated plan, 5/5 at choosing delegation tools. Slower per token than qwen3.6 coding but needs fewer turns and a quarter of the input tokens, so tasks finish sooner. Needs Ollama 0.40.22+. See "Qwen4" below. |
| `ld-handoff` (unattended `ldg handoff` runs) | **qwen4:35b-a3b-dflash2-nvfp4** | 14/14 agentic tasks over two runs vs 13/14 for qwen3.8 27B (the previous pick), plan run passed, 5/5 tool choice vs 3/5, and 3.6× faster. Same model and parameters as `ld-coder`, so one runner serves both. See the 2026-12-12 follow-up. |
| `ld-fast` | qwen4:35b-a3b-dflash2-nvfp4 | Same base and same Modelfile parameters as `ld-coder`, so both are one Ollama model id and share the loaded runner (a differing parameter, even temperature, made each switch reload it for ~3–4 s). |

`ldg handoff` / `handoff_start` default to `ld-handoff` when installed, `ld-coder` otherwise. Override with `LD_SMART`, `LD_FAST` and `LD_HANDOFF` in `scripts/setup.sh`.

Worker harness for `local_task` and handoff: **pi with thinking off** (`pi+think-off`). See [harnesses.md](harnesses.md).

## Qwen4 vs qwen3.6 coding (2026-12-12, `bench/results/2026-12-12-qwen4.json`)

Both models ran through the same `ld-coder` Modelfile (`ld-coder-q36` = qwen3.6 coding with it), on Ollama 0.40.22, with the `claude` and `pi` harnesses.

| Model | Prefill tok/s @1k / 8k / 24k | Decode tok/s | Tool calls | Quality | Agent `claude` | Agent `pi` | Input tokens (`claude`) | Delegation: tool choice / plan run |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **qwen4:35b-a3b-dflash2-nvfp4** | 675 / 880 / 1,459 | 77.7 | 7/10 ‡ | **4/4** | **7/7** in **676 s** | **7/7** in **356 s** | **250k** | **5/5** / **1/1** |
| qwen3.6:35b-a3b-coding-nvfp4 | **2,293 / 2,415 / 1,980** | **93.8** | **10/10** | **4/4** | 6/7 in 973 s | 6/7 in 424 s | 1,052k | **5/5** / 0/1 |

‡ Two of the three misses are grading bugs: `glob="crates/**/*.rs"` without `path`, and a `grep` before editing. The third (`run_tests` instead of `set_config`) is a real miss.

* **Qwen4 finishes sooner despite slower tokens.** It takes fewer turns and re-reads far less context (250k input tokens vs 1,052k for the same 7 tasks), which outweighs 2.7× slower prefill on small prompts.
* **qwen3.6 coding's misses were real bugs**: py-bugfix (nearest-rank percentile at `p=0`, again) and py-feature with `pi` (treated `#` without a preceding space as a comment).
* **Use the dflash2 tag with Ollama 0.40.22+.** Plain `qwen4:35b-a3b-nvfp4` measured 1,681 prefill / 66 decode tok/s vs 1,786 / 71 for dflash2 in a quick check; dflash2 requires 0.40.22.
* **Tool calls need a system prompt.** With a bare user prompt and thinking off, Qwen4 answered "I can't access files" instead of calling the tool; with any agent system prompt it called tools 3/3 at every thinking level. ldg's harnesses always send one.

### Follow-up: fixed grading, repeats, and the handoff model (2026-12-12)

After the grading fixes in `src/bench.rs` and the `py-feature` docstring clarification (`bench/results/2026-12-12-tools-rescore.json`, `-pyfeature.json`, `-handoff-agent.json`, `-handoff-delegate.json`):

* **Tool calls, re-scored:** Qwen4 9/10 (the one miss is real: `run_tests` instead of `set_config`), qwen3.6 coding 10/10.
* **py-feature re-run:** Qwen4 passed with both harnesses; qwen3.6 coding passed with `claude` and failed with `pi` (its edit hit the 16k output limit).
* **Handoff candidates, `pi` harness, every task twice:**

| Model | Agentic tasks (2 runs) | Time per 7-task pass | Input tokens | Delegation: tool choice | Delegation: plan run |
|---|---:|---:|---:|---:|---:|
| **qwen4:35b-a3b-dflash2-nvfp4** (`ld-coder`) | **14/14** | **345 s** | **309k** | **5/5** | **1/1** (181 s) |
| qwen3.8:27b-dflash2-nvfp4 (`ld-handoff`) | 13/14 (py-bugfix run 1) | 1,259 s | 524k | 3/5 | **1/1** (314 s) |

qwen3.8 chose `local_task` in read mode for the rename (should be edit) and delegated the event-sourcing design question instead of answering it.

## Results (2026-12-05, `bench/results/2026-12-05-full.json`)

| Model | Prefill tok/s @8k | Decode tok/s | Tool calls | Quality | Agentic tasks | Agent time (s) | Delegation: tool choice | Delegation: plan run |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **qwen3.6:35b-a3b-coding-nvfp4** (MoE 3B active) | **2,386** | **100.1** | **10/10** | 3/4 | 6/7 | **666** | **5/5** | 0/1 |
| **qwen3.8:27b-dflash2-nvfp4** (dense) | 408 | 45.2 | 9/10 | **4/4** | **7/7** | 1,764 | 3/5 | **1/1** |
| inkling-2-mini:26b-a5b-nvfp4 | 1,262 | 36.5 | 9/10 | **4/4** | 6/7 | 1,591 | 2/5 | **1/1** |
| muse-glimmer:30b-mlx (dense) | 406 | 32.4 | 9/10 | 3/4 | 6/7 | 1,654 | 4/5 | 0/1 |
| gemma4:26b-nvfp4 | 1,957 | 96.6 | 5/10 | **4/4** | 6/7 | 1,996 | 4/5 | 0/1 † |
| flint-1.1:40b-a2b-nvfp4 | 2,387 | 49.1 | 6/10 | 3/4 | 6/7 | 2,487 | 2/5 | 0/1 |
| qwen3.6:35b-a3b (GGUF Q4_K_M) | 1,524 | 88.4 | 8/10 | 3/4 | 5/7 | 1,584 | **5/5** | 0/1 |
| gpt-oss:20b | 1,489 | 67.2 | 7/10 | **4/4** | 5/7 | 2,271 | 4/5 | 1/1 † |

† Harness bug, now fixed; see "Delegation" below.

Per-task wall time in seconds (✗ = hidden tests failed, T = timed out: 600 s for the py tasks, 900 s for rs):

| Model | explore | py-bugfix | py-debug | py-feature | py-rename | rs-feature | rs-refactor |
|---|---:|---:|---:|---:|---:|---:|---:|
| qwen3.6 coding nvfp4 | 15 | 36 ✗ | 122 | 167 | 66 | 185 | 74 |
| qwen3.8 27B | 38 | 63 | 327 | 534 | 130 | 363 | 308 |
| inkling-2-mini | 31 | 82 | 302 | 531 | 76 | 320 ✗ | 249 |
| muse-glimmer | 59 | 145 | 198 | 554 ✗ | 116 | 348 | 234 |
| gemma4 | 19 | 176 | 204 | T ✗ | 102 | 744 | 151 |
| flint-1.1 | 65 | 120 | 265 | T ✗ | 63 | 475 | T (passed) |
| qwen3.6 GGUF | 21 | 90 | 180 | 254 ✗ | 75 | T ✗ | 63 |
| gpt-oss | 16 | 62 | 171 | T ✗ | 105 | T ✗ | 416 |

### Reading the numbers

* **Speed vs quality is mostly about prefill.** Agent loops re-send a growing context every turn. qwen3.8 27B and muse-glimmer prefill at ~400 tok/s, vs ~2,400 for the 3B-active MoE, so each turn on 24k context waits ~65 s before the first token vs 12 s. Decode speed matters less.
* **MLX coding tag beats GGUF of the same model**: 2.4× faster total, one more task passed (1.6× prefill, 1.1× decode). Prefer `nvfp4`/`-mlx` tags on M5.
* **py-feature (INI parser from a docstring spec) is the discriminating task.** Only 3 of 8 pass it; the rest time out or miss an edge case.
* **Fast model misses are cheap.** qwen3.6 coding failed only py-bugfix: missed nearest-rank percentile at `p=0`, in 36 s.

## Re-run after the harness fixes (2026-12-06, `bench/results/2026-12-06-rerun.json`)

This re-run used the agent and delegate suites only, after the prose-in-Verify fix and with Bash allowed under the sandbox.

| Model | Agentic tasks | Agent time (s) | Delegation: tool choice | Delegation: plan run |
|---|---:|---:|---:|---:|
| qwen3.6:35b-a3b-coding-nvfp4 | 5/7 (py-bugfix, py-feature failed) | 976 | 4/5 | **1/1** (340 s) |
| qwen3.8:27b-dflash2-nvfp4 | **7/7** again | 1,873 | 2/5 | **1/1** (731 s) |

* **Run-to-run variance is large.** Same model, same task: py-feature passed in run 1, failed in run 2; py-debug took 122 s in one run and 558 s in the other. Single runs can't separate models 1 task apart. `ldg bench --repeat N` handles that. The qwen3.8 result (14/14 across two runs) is the most robust signal.

## The suites

| Suite | What it measures |
|---|---|
| speed | Load, prefill tok/s at 1k/8k/24k prompt tokens, decode tok/s, resident memory. |
| tools | 10 single-turn tool-calling cases: right tool, arguments, and *no* tool when none is needed. |
| quality | 4 one-shot tasks: a Python function (run against tests), a code review (finds the planted bugs), JSON extraction, a Rust function (compiled and tested). |
| agent | 7 fixtures in `bench/tasks/`, each run through `local_task` (`claude --bare -p` on the model, edit mode, OS sandbox) and **graded by hidden tests the worker never sees**. |
| delegate | Can the model act as the *supervisor*? (a) **tool choice**: 5 scenarios with the real `local_ask`/`local_task`/`handoff_start` schemas (delegate log summarisation, keep a design decision, hand off at budget exhaustion, …). (b) **plan run**: the model writes a handoff plan for `bench/delegate/handoff-ini-booking`, `ldg handoff` executes it on the same model, and hidden tests grade the result. |

## Delegation (plan-writing) findings

Differences were in what the plans made the executor do:

| Model | What happened |
|---|---|
| qwen3.8, inkling | Clean plans with sensible task splits (2–4 tasks). Every task passed its own verification, and so did the hidden tests. |
| qwen3.6 coding, qwen3.6 GGUF, muse-glimmer | The plans ran to completion, but the hidden tests failed. The plans' own verification (tests the worker wrote) was weaker than the spec. **This is the lesson for supervisors: put the acceptance tests in the plan; don't ask the worker to write them.** |
| flint | Prepare ran `cargo fetch` in a Python repository, so the run stopped before the first task. |
| gemma4 † | Wrote prose in `## Prepare` ("(No preparation required…)"), which the harness executed as a command. |
| gpt-oss † | Wrote prose after the `## Verify` fence ("All tests should exit with status 0."), which was executed as well, so every task "failed" verification and was retried. That took 2.7 h even though the code was right. |

† **Harness bug, fixed in 6bd8b4b:** only fenced lines and `` `backticked` `` lines in Prepare/Verify are commands now; an inline `Verify:` takes the first backticked span.

## Other harness findings from this run

* In sandboxed edit mode, Claude Code still required approval for some shell shapes (`RUSTFLAGS=… cargo …`, redirects to absolute paths). Headless, that is a denial. The OS sandbox is the real boundary, so `Bash` is now allowed outright under the sandbox. Writes outside `cwd` and network access are still blocked.
* `ld-coder` uses 131072 (`LOCAL_DELEGATE_COMPACT`). Ollama would silently truncate long tasks.

## Harness variant benchmark (2026-12-06)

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

### What the numbers say

* **With thinking on, a single response can run away.** Ollama ignores `budget_tokens`, so a thinking model may think
  until it hits the output cap: 16k tokens take about 3 minutes and 32k about 6.5. The proxy logged 4 responses at the
  16k cap for claude and 3 at the 32k cap for `out32k`. **Raising the cap made things worse**: the doug.sh fix (32k
  against truncated writes, Sep 2026) solves a problem we don't have, since no response *without* thinking came near 16k.
* **Thinking off helps pi and hurts Claude Code.** pi + think-off is as accurate as claude with thinking, and 2.5×
  faster. Claude Code without thinking lost 4 of 14 and once looped for 51 turns. Claude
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

## Reproduce

```bash
ldg bench --json bench/results/<date>.json > bench/results/<date>.log                  # every installed model
ldg bench -m <tag> --suites agent,delegate --json /tmp/x.json                           # one candidate
```

See the skill `evaluate-local-model` for the full procedure for a new model.
