---
name: evaluate-local-model
description: Evaluate a new or candidate local model (Ollama tag) for delegation on this Mac, compare it against the current ld-coder pick with the repo's benchmark harness, and update docs/benchmarks.md and the alias if it wins. Use when the user asks whether a newly released local model is better, wants to try a model, or asks to re-run the benchmarks.
---

# Evaluate a local model

Work from the local-delegate repo root. The harness is `ldg bench` (built from this repo).

1. **Find the right tag.** On Apple Silicon prefer MLX tags (`*-nvfp4`, `*-mxfp8`, `*-mlx`): they use the
   M5 neural accelerators (~1.45x faster prefill than GGUF here). Check the size fits: model plus KV must stay
   under about 36 GB on a 48 GB machine. Prefer MoE models (3–5B active) for agentic work: a dense 27–32B model
   decodes at about 1/3 the speed.
2. **Pull it:** `ollama pull <tag>` (run it in the background; it's 15–25 GB).
3. **Build and run:** `cargo build --release && ./target/release/ldg bench -m <tag> -m ld-coder --json bench/results/<date>-<short>.json`
   - The full run is about 10–20 minutes per model. Use `--suites speed,tools,quality` for a 2-minute smoke test,
     and `--only <task>` to rerun one agent fixture.
   - Agent fixtures are single runs, so expect ±1 task of noise. Before declaring a winner on a 1-task
     margin, rerun the agent suite for both models.
4. **Judge:** the agent suite (pass count, then total seconds) matters most, then prefill speed (agent turns
   re-read context), then decode. Tool and quality suites are sanity checks: <8/10 tools is a red flag.
   Inspect failures: each agent result keeps its `workdir` in the JSON; `git -C <workdir> diff` shows what the
   model did.
5. **Record:** add a row and a short note to `docs/benchmarks.md` (date, Ollama version, tag) and commit the
   results JSON.
6. **Promote (only if it clearly wins):** `LD_SMART=<tag> scripts/setup.sh` re-points the `ld-coder` alias.
   Also update the default in `scripts/setup.sh` and the recommendation in `README.md`.

Adding a fixture: create `bench/tasks/<name>/{task.json,repo/,hidden/}`. `task.json` has `mode` (`edit`/`read`),
`prompt`, and either `verify` (argv; it runs after `hidden/` is copied over the result) or `expect_all`
(substrings for read mode). Validate hidden tests against a reference solution first: they must fail on
the original repo and pass on a correct fix.
