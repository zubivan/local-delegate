# Local delegation for Claude Code: the landscape (Dec 2026)

Notes from surveying the space for an **M5 Pro, 48 GB unified memory, macOS 26**.

## 1. What "delegation" can mean

| Pattern | How | Verdict |
|---|---|---|
| **A. Whole session on a local model** | `ANTHROPIC_BASE_URL=http://localhost:11434 claude --model <tag>` (Ollama implements the Anthropic Messages API since v0.14) | Works, but you lose the frontier model's judgement for everything. Good for offline/private work. `ldg claude` does this. |
| **B. Frontier supervisor + local workers via MCP** | Claude (Opus) keeps planning and reviewing; it calls MCP tools that run work on the local model | **Best trade-off: the main approach of this repo.** |
| C. Built-in subagents with a local model | Claude Code agent definitions accept `model: sonnet/opus/haiku/inherit` only; there's no per-subagent base URL | Not possible natively; B emulates it. |
| D. Proxy/router (claude-code-router, LiteLLM, Olla) that routes some requests to local | Routes by request type (e.g. background/haiku calls) | Fragile; routing is not task-aware, and Claude doesn't know it's talking to a weaker model. |

Pattern B has two useful shapes, both implemented in `ldg`:

* **One-shot** (`local_ask`): the MCP server reads files *itself* and sends them to the local model. Claude only
  sees the answer, so a 50k-token log summary costs Claude about 300 tokens instead of 50k.
* **Agentic** (`local_task`): the MCP server spawns `claude --bare -p` pointed at Ollama. The local model gets
  Claude Code's real harness: Read/Grep/Glob/Edit/Bash, with sandboxing, permissions and compaction, so we don't
  have to write or maintain an agent loop. Its final message plus a git diffstat go back to the supervisor.

Community MCP servers in the same space (unverified, for reference): `mcp-local-llm`, `claude-ollama-delegate-mcp`,
`claude-code-delegate-local`, `local-vibes`, `helix-agents`. Most are one-shot wrappers or custom agent loops.
Reusing headless Claude Code as the worker harness is the main design difference here.

## 2. Serving runtime on Apple Silicon

| Runtime | Notes |
|---|---|
| **Ollama ≥ 0.19 (MLX backend)** | MLX models (`*-nvfp4`, `*-mxfp8`, `*-mlx` tags) use the M5 GPU neural accelerators; measured **~1.45× faster prefill** than the same model as GGUF Q4_K_M on this machine. Anthropic-compatible `/v1/messages` (tools, streaming, thinking, images; no `count_tokens`, no prompt-cache control, no `tool_choice`). It fixes the context size at load, which bounds KV memory. **Chosen.** |
| Ollama GGUF (llama.cpp runner) | Still what untagged/`q4_K_M` tags use. Slower prefill on M5. |
| mlx-lm `mlx_lm.server` | OpenAI API only. Reported (May 2026, same hardware class) to OOM after a few turns: its KV cache grows unbounded and Metal-wired memory can't be reclaimed. |
| LM Studio | Good GUI, MLX engine, OpenAI- and Anthropic-compatible endpoints. A fine alternative to Ollama; this repo talks to Ollama's native API for exact timings. |
| llama.cpp `llama-server` | Has Anthropic Messages support; no MLX acceleration. |

Ollama facts that matter:
* `ANTHROPIC_AUTH_TOKEN=ollama` is required by Claude Code but ignored. With `--bare`, Claude Code never reads
  the keychain/OAuth, so **your Anthropic credentials never reach the local server**.
* Claude Code assumes a 1M context window for unknown model names; set `CLAUDE_CODE_AUTO_COMPACT_WINDOW`
  (done automatically by `ldg`) so it compacts before Ollama truncates.
* Changing `num_ctx` between requests reloads the model. Fix it in a Modelfile alias instead (`ld-coder`).
* Some generic tags ship `presence_penalty 1.5` (e.g. `qwen3.6:35b-a3b`), which hurts code. The `-coding`
  variants and our aliases set it to 0.
* Default `OLLAMA_KEEP_ALIVE` is 5 min, after which the next request pays a cold load (3–6 s for MLX here).

## 3. Model candidates for 48 GB

A dense 27–32B model decodes at about 30–35 tok/s here, while a 3–5B-active MoE decodes at about 90 tok/s.
For agentic loops (many turns, lots of re-reading), **MoE wins decisively** unless the dense model is much
smarter. Models considered (Ollama library, Dec 2026):

| Model | Type | Size (nvfp4) | Notes |
|---|---|---|---|
| qwen3.6 35B-A3B **coding** | MoE 3B active | 23 GB | The community default for coding agents on 32–48 GB Macs. |
| inkling-2-mini 26B-A5B | MoE 5.4B active, looped layers | 20 GB | Thinking Machines; native NVFP4 training; vendor-claimed SWE-bench Verified 79.2%. 1M context. |
| flint-1.1 40B-A2B | MoE 2.5B active | 24 GB | Recursive; built for coding agents; claims 93.5% task completion inside Claude Code. |
| gemma4 26B (A4B) | MoE 4B active | 16 GB | Google; strong general model, smaller footprint. |
| qwen3.8 27B (dflash2) | dense + speculative decoding | 19 GB | Newest Qwen; dense, so slower, partly offset by speculative decoding. |
| muse-glimmer 30B | dense | 17–21 GB | Meta; tuned for tool use and long tasks. Already installed. |
| gpt-oss 20B | MoE | 14 GB | OpenAI; clean tool calls, a good small fallback. |
| devstral-small-2 24B | dense | 15 GB | Older (Dec 2025); no MLX tag. Skipped. |

Too big for 48 GB with useful context: DeepSeek V4 Flash, Kimi K2.x, qwen3.6 35B at bf16, gpt-oss 120B.

Measured results and the final pick are in [benchmarks.md](benchmarks.md).

## Sources

* Ollama: [Claude Code integration](https://docs.ollama.com/integrations/claude-code), [Anthropic compatibility](https://docs.ollama.com/api/anthropic-compatibility), [MLX on Apple Silicon](https://ollama.com/blog/mlx), library pages for each model.
* [Running a local LLM coding server on M5 Pro 48 GB](https://blog.kulman.sk/running-local-llm-coding-server/) (mlx-lm OOM report, presence_penalty finding).
* [Apple ML research: LLMs with MLX on M5](https://machinelearning.apple.com/research/exploring-llms-mlx-m5) (neural accelerators, TTFT).
* [classmethod: Ollama MLX deep dive](https://dev.classmethod.jp/articles/apple-mlx-ollama-deep-dive/) (caveats on Ollama's MLX benchmark comparison).
