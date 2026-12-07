# local-delegate

Rust tooling (`ldg`) that lets Claude delegate to local Ollama models on the benchmark machine (Apple M5 Pro, 48 GB).
See README.md for the architecture and docs/ for research and benchmark results.

## Working rules for this repo
- Tooling is Rust (`src/`). Keep dependencies minimal (anyhow, clap, serde + serde_json, ureq, glob). No Python tooling.
- Commit after each working milestone; run `cargo test --release` and `cargo build --release` (no warnings) first.
- Benchmark changes: validate new fixture hidden tests against a reference solution (they must fail on the
  original repo and pass on a correct fix). Skill: `evaluate-local-model`.
- Do not run benchmarks while another GPU-heavy job (bench, handoff run) is active: timings get distorted and
  models get evicted. Check `ollama ps` first.

## Never run out of session without a handoff
Before this session's context or usage budget runs out, write a handoff plan and launch it (skill
`handoff`, MCP tool `handoff_start`). The guard hooks (`ldg hooks install`) warn at ~70% and require it at ~85%
context, or 80% / 90% of a usage limit. At session start, if unreviewed handoff runs exist, resume them first
(skill `resume-handoff`, tool `handoff_status`).
