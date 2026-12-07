# Benchmarks and model choice

Hardware: **M5 Pro (16-core GPU), 48 GB unified memory, macOS 26, Ollama 0.40.21** (MLX runner for `nvfp4`/`-mlx` tags, llama.cpp for GGUF). Numbers from `ldg bench` (`src/bench.rs`). Raw data in `bench/results/`. Each model ran alone on the GPU.

## Decision

| Alias | Model | Why |
|---|---|---|
| `ld-coder` (`local_task`, `local_ask`) | **qwen3.6:35b-a3b-coding-nvfp4** | Fastest (7 agentic tasks in 11 min vs 26–41 min for the rest). Perfect tool calling, 5/5 at choosing delegation tools. Misses are fast and cheap to retry under supervision. |
| `ld-handoff` (unattended `ldg handoff` runs) | **qwen3.8:27b-dflash2-nvfp4** | Only model to pass **all 7** agentic tasks; executed the delegated plan correctly. Dense and ~2.7× slower, irrelevant when nobody is waiting. |
| `ld-fast` | qwen3.6:35b-a3b-coding-nvfp4 | Shares the loaded runner with `ld-coder` (same base, same `num_ctx`), so no reload. |

`ldg handoff` / `handoff_start` default to `ld-handoff` when installed, `ld-coder` otherwise. Override with `LD_SMART`, `LD_FAST` and `LD_HANDOFF` in `scripts/setup.sh`.

Worker harness for `local_task` and handoff: **pi with thinking off** (`pi+think-off`). See [harnesses.md](harnesses.md). On it, `ld-handoff` ran the delegated plan in 296 s instead of 731 s.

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
* **Fast model misses are cheap.** qwen3.6 coding failed only py-bugfix: missed nearest-rank percentile at `p=0`, in 36 s. A supervisor with a test catches and retries it, well within the time slower models need for their first attempt.

## Re-run after the harness fixes (2026-12-06, `bench/results/2026-12-06-rerun.json`)

This re-run used the agent and delegate suites only, after the prose-in-Verify fix and with Bash allowed under the sandbox. gemma4 was stopped early to free the GPU.

| Model | Agentic tasks | Agent time (s) | Delegation: tool choice | Delegation: plan run |
|---|---:|---:|---:|---:|
| qwen3.6:35b-a3b-coding-nvfp4 | 5/7 (py-bugfix, py-feature failed) | 976 | 4/5 | **1/1** (340 s) |
| qwen3.8:27b-dflash2-nvfp4 | **7/7** again | 1,873 | 2/5 | **1/1** (731 s) |

* **Run-to-run variance is large.** Same model, same task: py-feature passed in run 1, failed in run 2; py-debug took 122 s in one run and 558 s in the other. Single runs can't separate models 1 task apart. `ldg bench --repeat N` handles that. The qwen3.8 result (14/14 across two runs) is the most robust signal.
* With harness bugs fixed, both picks now pass the plan run.

## The suites

| Suite | What it measures |
|---|---|
| speed | Load, prefill tok/s at 1k/8k/24k prompt tokens, decode tok/s, resident memory. |
| tools | 10 single-turn tool-calling cases: right tool, arguments, and *no* tool when none is needed. |
| quality | 4 one-shot tasks: a Python function (run against tests), a code review (finds the planted bugs), JSON extraction, a Rust function (compiled and tested). |
| agent | 7 fixtures in `bench/tasks/`, each run through `local_task` (`claude --bare -p` on the model, edit mode, OS sandbox) and **graded by hidden tests the worker never sees**. |
| delegate | Can the model act as the *supervisor*? (a) **tool choice**: 5 scenarios with the real `local_ask`/`local_task`/`handoff_start` schemas (delegate log summarisation, keep a design decision, hand off at budget exhaustion, …). (b) **plan run**: the model writes a handoff plan for `bench/delegate/handoff-ini-booking`, `ldg handoff` executes it on the same model, and hidden tests grade the result. |

## Delegation (plan-writing) findings

Every model produced a well-formed plan. Differences were in what the plans made the executor do:

| Model | What happened |
|---|---|
| qwen3.8, inkling | Clean plans with sensible task splits (2–4 tasks). Every task passed its own verification, and so did the hidden tests. |
| qwen3.6 coding, qwen3.6 GGUF, muse-glimmer | The plans ran to completion, but the hidden tests failed. The plans' own verification (tests the worker wrote) was weaker than the spec. **This is the lesson for supervisors: put the acceptance tests in the plan; don't ask the worker to write them.** |
| flint | Prepare ran `cargo fetch` in a Python repository, so the run stopped before the first task. |
| gemma4 † | Wrote prose in `## Prepare` ("(No preparation required…)"), which the harness executed as a command. |
| gpt-oss † | Wrote prose after the `## Verify` fence ("All tests should exit with status 0."), which was executed as well, so every task "failed" verification and was retried. That took 2.7 h even though the code was right. |

† **Harness bug, fixed in 6bd8b4b:** only fenced lines and `` `backticked` `` lines in Prepare/Verify are commands now; an inline `Verify:` takes the first backticked span. Real supervisors (Opus) write prose there too, so this mattered beyond the benchmark.

## Other harness findings from this run

* In sandboxed edit mode, Claude Code still required approval for some shell shapes (`RUSTFLAGS=… cargo …`, redirects to absolute paths). Headless, that is a denial; workers wasted turns retrying. The OS sandbox is the real boundary, so `Bash` is now allowed outright under the sandbox. Writes outside `cwd` and network access are still blocked.
* `ld-coder` had `num_ctx 65536` while workers compact at 131072 (`LOCAL_DELEGATE_COMPACT`). Ollama would silently truncate long tasks. The aliases now use 131072.

## Reproduce

```bash
ldg bench --json bench/results/<date>.json > bench/results/<date>.log                  # every installed model
ldg bench -m <tag> --suites agent,delegate --json /tmp/x.json                           # one candidate
```

See the skill `evaluate-local-model` for the full procedure for a new model.
