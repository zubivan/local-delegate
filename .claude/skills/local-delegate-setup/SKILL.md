---
name: local-delegate-setup
description: Install, configure, or troubleshoot the local-delegate tooling (ldg binary, Ollama, model aliases ld-coder/ld-fast, MCP registration, skills). Use when local_ask/local_task fail, Ollama is unreachable, a model is missing, delegation is unexpectedly slow, or the user wants to set it up on a machine.
---

# Set up / troubleshoot local delegation

## Install

```
scripts/setup.sh                          # install ~/.local/bin/ldg from the release, pull model, create aliases
scripts/setup.sh --from-source            # ...building ~/.cargo/bin/ldg from the checkout instead (needs Rust)
scripts/setup.sh --version vX.Y.Z         # ...installing that release (default: Cargo.toml's version)
scripts/setup.sh --register               # + register MCP server (user scope) and symlink skills
scripts/setup.sh --server-env             # + OLLAMA_KEEP_ALIVE/MAX_LOADED_MODELS/NUM_PARALLEL via launchctl
scripts/setup.sh --hooks                  # + token-budget guard hooks and status line (ldg hooks install)
LD_SMART=<tag> LD_FAST=<tag> scripts/setup.sh   # different models
```
Inside this repo, `.mcp.json` registers the server for the project automatically (approve it once in Claude Code).

## Diagnose

Run `ldg status` (or the `local_status` MCP tool) first.

| Symptom | Cause / fix |
|---|---|
| `Ollama unreachable` | `open -a Ollama`; check `curl localhost:11434/api/version`. |
| `ld-coder (MISSING)` | Run `scripts/setup.sh` to create the aliases. |
| setup: `could not download …` | No release for that version (e.g. an unreleased bump on main): `--version <released tag>` or `--from-source`. |
| Old `ldg` runs after setup | Another `ldg` is earlier on PATH (setup warns): `which -a ldg`; remove the stale one or reorder PATH. |
| First call slow (5–10 s extra) | Cold load. Set `OLLAMA_KEEP_ALIVE=30m` (`--server-env`). |
| Every call reloads the model | Something passes a different `num_ctx`; fix it in the Modelfile alias. Also check that two models aren't evicting each other (`OLLAMA_MAX_LOADED_MODELS=1`, same model for smart and fast). |
| local_task: `denied tool calls` | In read mode, shell is limited to `allow_commands`. In edit mode with the sandbox, writes outside cwd and network access fail by design: pre-fetch deps (`cargo fetch`, `npm ci`) before delegating. |
| local_task `error_max_turns` | Task too broad: split it, or raise `max_turns`. |
| local_task returns nothing / `spawning claude` error | Set `LOCAL_DELEGATE_CLAUDE` to the claude binary path (the MCP server's PATH may lack ~/.local/bin). |
| Garbled or repetitive code | Base tag has `presence_penalty` > 0. Use the `-coding` tag or the ld-coder alias. |
| Guard never fires | The status line isn't ldg's: run `ldg hooks install`. Without it, only a transcript-based context estimate is available (no usage-limit data). Check `~/.local/state/ldg/sessions/<session>.status.json`. |
| Handoff run `crashed` | Read `.ldg/runs/<id>/run.log`. Restart the remaining tasks: edit plan.md (`[ ]` for undone tasks) and `ldg handoff start` it again. |
| Handoff task stuck for a long time | Possible repetition loop; per-request and per-task caps will end it. `ldg handoff stop` kills the whole run. |
| Memory pressure / swap | One ~25 GB model plus 64K context is the budget on 48 GB. Don't run two big models; lower `num_ctx` in modelfiles/ld-coder.Modelfile. |

Call log: `~/.local/state/local-delegate.jsonl` (when `LOCAL_DELEGATE_LOG` is set) records the model, seconds,
turns and status of every delegation.

## Run Claude Code fully locally

`ldg claude` launches interactive Claude Code with every model tier (opus/sonnet/haiku/subagents) mapped
to local aliases; expect noticeably weaker judgement than Opus.
