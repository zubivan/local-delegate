# local-delegate

**Frontier thinking, local grunt work.**

[![CI](https://github.com/zubivan/local-delegate/actions/workflows/ci.yml/badge.svg)](https://github.com/zubivan/local-delegate/actions/workflows/ci.yml)

**ldg** lets Claude Code hand work to a model running on your own GPU through [Ollama](https://ollama.com).
Claude keeps the planning, judgement and review; the local model does the grunt work (reading large
files, mechanical edits, making tests pass) for free, privately, and without spending your Claude tokens.

- **One-off help:** `local_ask` answers a question about files; `local_task` runs a sandboxed agent that
  reads or edits a directory and checks its own result.
- **Many tasks at once:** `batch_start` queues many tasks, each on its own git branch, verified and
  committed separately for you to merge; a task can depend on earlier tasks and build on their work.
- **Keep working after your session ends:** `handoff_start` runs a written plan unattended; a later Claude
  session reviews and merges the result. Guard hooks remind Claude to hand off before its context or
  usage limit runs out.
- **Safe by default:** workers run in an OS sandbox (Seatbelt on macOS, bubblewrap on Linux) with no access
  to credentials; ldg refuses to start a worker if the sandbox does not work.

> **How this was built.** Most of the code and documentation was written by AI: Claude, and local
> models working through ldg itself, directed and reviewed by a human. It is covered by over 700 unit
> tests and CI on macOS and Linux, but it has not seen much real-world use yet, so expect rough edges
> and the occasional bug. Issues and pull requests are very welcome.

## How it works

```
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
                 Ollama (MLX, nvfp4) ── ld-coder ── qwen3.6 35B-A3B
```
```

ldg is a single Rust binary. As an MCP server (`ldg mcp`) it gives Claude Code its tools; as a CLI it runs
the same work from a shell. Workers are coding agents (pi, `@earendil-works/pi-coding-agent`, by default,
or Claude Code itself) pointed at the local model. A machine-wide GPU gate queues all local work, so
several Claude sessions never evict each other's models. See [docs/architecture.md](docs/architecture.md).

## Install

Requirements: macOS on Apple silicon or Linux (x86_64/arm64), [Ollama](https://ollama.com),
[Claude Code](https://claude.com/claude-code), and enough GPU memory for the model (the default model is
about 23 GB; the defaults were chosen on a 48 GB Apple M5 Pro, see [docs/benchmarks.md](docs/benchmarks.md)).

```sh
curl -fsSL https://github.com/zubivan/local-delegate/releases/latest/download/install.sh | bash -s -- --register --server-env --hooks
```

This downloads the latest release (the `ldg` binary with its setup scripts, model definitions and skills),
pulls the model and creates its aliases, tunes Ollama, registers the MCP server and the skills with Claude
Code, and installs the guard hooks. The release stays in `~/.local/share/local-delegate`; its
`scripts/revert-setup.sh` undoes the setup. From a clone,
`scripts/setup.sh` takes the same options, plus `--from-source` to build `ldg` instead of downloading it.
Details, Linux notes and what each step changes are in [docs/install.md](docs/install.md) and
[docs/platforms.md](docs/platforms.md).

## Use

In any Claude Code session, ask for delegation in plain words; the `delegate-local` skill tells Claude when
it pays off:

> *use local_task to find where we parse config and list every key*

> *write tests for every module in src/ with a batch, then merge the ones that pass*

From a shell:

```sh
ldg status                                   # Ollama, models, what is loaded
ldg ask "summarise the errors" -f build.log  # one-shot question with files attached
ldg task "make cargo test pass" --cwd . --edit --verify "cargo test"
ldg handoff start plan.md                    # unattended run of a plan (ldg handoff template)
ldg batch start tasks.json                   # many tasks, one branch each (depends: build on earlier tasks)
```

## Documentation

| | |
|---|---|
| [docs/tools.md](docs/tools.md) | Every MCP tool and CLI command, verification, questions from workers, configuration |
| [docs/handoff.md](docs/handoff.md) | Handoff plans, the budget guard, resuming a run |
| [docs/batches.md](docs/batches.md) | Batches of tasks, with dependencies |
| [docs/gpu-gate.md](docs/gpu-gate.md) | The machine-wide GPU queue |
| [docs/install.md](docs/install.md), [docs/platforms.md](docs/platforms.md) | Installing, macOS and Linux specifics, building and testing |
| [docs/architecture.md](docs/architecture.md) | Repository layout and commands |
| [docs/benchmarks.md](docs/benchmarks.md), [docs/harnesses.md](docs/harnesses.md) | Model and harness measurements behind the defaults |
| [docs/ask-parent.md](docs/ask-parent.md) | How a worker asks Claude a question |
| [docs/lessons.md](docs/lessons.md), [docs/landscape.md](docs/landscape.md) | What we learned; related tools and models |

[CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md)

## License

Distributed under the Apache License, Version 2.0 (`LICENSE-APACHE`) or the MIT license (`LICENSE-MIT`), at your option.

Contributions: unless you state otherwise, a contribution you intentionally submit for inclusion is licensed under both the Apache License, Version 2.0 and the MIT License, with no additional terms.
