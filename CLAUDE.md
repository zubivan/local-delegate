# local-delegate

Rust tooling (`ldg`) that lets Claude delegate to local Ollama models on the benchmark machine
(Apple M5 Pro, 48 GB). See README.md for the architecture and docs/ for research and benchmark results.

## Working rules for this repo
- Tooling is Rust (`src/`). Keep dependencies minimal (anyhow, clap, serde + serde_json, ureq, glob). No Python.
- After each working milestone, commit; first run `cargo test --release` and `cargo build --release` (no warnings).
- New fixtures: validate hidden tests against a reference solution (must fail on the original repo, pass on a
correct fix). Skill: `evaluate-local-model`.
- Don't run benchmarks while another GPU-heavy job (bench, handoff run) is active: timings distort, models evict.
  Check `ollama ps` first.

## Never end the session without a handoff
When this session's context or usage budget runs low, write a handoff plan and launch it (skill
`handoff`, MCP tool `handoff_start`). The guard hooks (`ldg hooks install`) warn at ~70% and require it at ~85%
context, or 80% / 90% of a usage limit. At session start, resume any unreviewed handoff runs first
(skill `resume-handoff`, tool `handoff_status`).
