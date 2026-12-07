---
name: delegate-local
description: Offload work to the local model on this Mac via the local-delegate MCP tools (local_ask, local_task). Use when a task involves reading large files/logs you only need a summary of, bulk or mechanical edits, writing tests to a clear spec, fixing lint/type/test failures, or answering "where/how is X done in this codebase" questions — anything well-specified and verifiable where your own tokens/context would mostly be spent on grunt work.
---

# Delegating to the local model

A local model (default alias `ld-coder`, see `local_status`) runs on this Mac's GPU: free, private, fast
(~2,400 tok/s prefill, ~100 tok/s decode), solving about 4 in 5 of this repo's hidden-test coding tasks, most
in 10 s to 2 min (worker harness: pi without thinking, see docs/harnesses.md; leave `harness` unset). It is **not**
as good as you at ambiguous design, subtle debugging, or judgement calls — a capable junior engineer: crisp
instructions in, verified output out.

## Choose the tool

| Situation | Tool |
|---|---|
| Summarise / explain / extract from unread files | `local_ask` with `files` (stays out of your context) |
| Draft text: docs, commit message, changelog, test cases from a spec | `local_ask` |
| "Where/how does this codebase do X?", several greps and reads | `local_task` mode `read` |
| Mechanical multi-file edit, rename, pattern migration | `local_task` mode `edit` |
| Make failing tests / build / lints pass with a clear target | `local_task` mode `edit` |
| Implement a function/module from a precise spec + tests | `local_task` mode `edit` |
| Bulk work on files of any kind: convert, reformat, fill in templates, update many documents | `local_task` mode `edit` |
| Architecture, API design, security-sensitive code, vague bugs | **do it yourself** |
| Many independent tasks (tests per module, a fix per package, 5+) | `batch_start`, then `batch_status` / `batch_merge` |
| Session budget running low / user leaving, with work remaining | `handoff_start` (skill `handoff`) |

## The worker can see images

The local models have vision (`ld-coder`, `ld-handoff`): in `local_task` a worker opens png, jpg, gif, webp or bmp files
with its read tool and sees the picture; use it for visual output: plots, drawings, rendered pages.
* The task must say how to get a picture: a command that renders the output to PNG and works offline in the sandbox. ldg converts nothing: SVG, PDF and other formats need the project's own tool (the model sees them only as text); pass it with `tools` (below), after checking the command works — `local_status` lists what workers can and cannot do.
* Ask for an explicit look-and-compare step: "render to out.png, open it, check that <concrete expectation>; if not, fix and re-render".
* Vision is coarse: wrong shapes, empty or clipped output, broken layout, wrong colours, no judgement of taste or fine detail — so do the final visual review yourself.
* `local_ask` takes images too: put png/jpg paths in `files` ("does this plot show X?", "what is wrong with this layout?"); the cheapest visual check, one request, no agent loop.
* A text view (an ASCII preview, a few measured numbers) still helps: it gives the worker something exact to check.

## Is it worth delegating? (measured)

In a long session most of your cost is re-reading your own context: at ~250k tokens, 70–80% of a turn is the re-read, and every tool call costs about 25k input-equivalent before it does anything. Delegation pays only when it **saves you turns**, not writing.
* **Small edits (under ~5 turns inline): do them yourself** — delegating costs about as many turns (launch, wait, review, re-test) plus a failure to investigate.
* **Delegate big, checkable work:** multi-file features, many similar files, bulk reading. One `batch_start` for many tasks, poll rarely, review in groups, not one at a time.
* **Coordinate big delegations from a small context:** with the specs on disk, a fresh session does the same orchestration for a fraction of the cost of a 250k-token one.
* **Spend tokens up front on what raises the first-pass rate:** a check the worker can run, shared pieces ready-made instead of "implement X", the exact method for anything that must be precise, a pilot of 1–2 tasks before the rest; every failure that comes back costs several turns at full context price.
* Local tokens cost GPU time, never your usage limits (large "tok in" numbers are mostly cached context).

## How to write the delegation

1. **Self-contained.** The worker sees none of your conversation: include goal, relevant paths, constraints ("don't change the public API"), and conventions.
2. **Acceptance criteria + a verification command you own** (a test suite, a build, a script that checks the output). In edit mode the worker runs shell commands in an OS sandbox (writes confined to `cwd`, **no network**: dependencies must already be fetched/built).
3. **Give it the tools it needs.** The sandbox has only what is installed; pass project or own tools as `tools={"path": ["scripts"], "env": {"KEY": "v"}, "writable": ["/abs/cache"]}`: directories first on PATH, variables, extra writable dirs; ldg's verify commands see them too.
4. **Scope it.** One task per call; split big jobs into several calls (parallel if Ollama has `OLLAMA_NUM_PARALLEL>=2`).
5. **Ask for the output shape you want** ("report as a bullet list of path:line — finding").

## Batches

For many independent tasks, `batch_start` instead of many `local_task` calls: it returns at once, and each task is
isolated on its own branch, verified, retried once and committed. Write each like a `local_task` (self-contained, with its own `verify`); add a batch-wide `verify` running the whole test suite, and `protect` the tests you wrote: workers do make narrow checks pass by deleting unrelated code or by creating what the check looks for. To be told when it ends, start `ldg batch wait <id>` as a background shell command (Bash with `run_in_background`); it exits when the batch ends (or a worker stops to ask: answer with `batch_answer`, then wait again), waking your session, while `batch_status` shows progress; then review the passed tasks' diffs (`batch_status task=<id>`, `git diff`), `batch_merge`, `batch_done`, and re-delegate or fix failed ones yourself.

## After it returns

- `local_task` returns the worker's report plus `git status`/diffstat. **Review the diff** (`git diff`) before building on it, and re-run the verification command yourself; a clean tree before delegating makes this trivial.
- If it failed or half-did the job, fix the remainder yourself or re-delegate with a sharper prompt quoting the specific failure; do not loop more than twice, take over instead.
- Results report `[... turns=N secs in=... out=... status=...]`; use it to calibrate what is worth delegating. `status=success` only means the worker stopped on its own; `max_turns` and `timeout` mean the work is unverified. `preflight_failed` means no worker started because dependencies aren't available offline: run the fix it names (e.g. `cargo fetch`), then delegate again. `gpu_busy` means the GPU queue was full for longer than `gpu_wait_s`.
- `status=question`: the worker stopped to ask about a decision the task left open (its edits are in place). Answer in a sentence with `local_task {continue: <id>, answer: "..."}`, or `answer: "default"` to accept its default; if the question shows the task was underspecified, rewrite it and start over. `ASSUMED:` lines in any report are choices the worker made on its own.
- While a task runs, `local_status` (or `ldg status`) shows its current step, and the result names its step log; if a delegation went wrong in a way worth preventing, look at its transcript (`ldg transcripts --failed`) and use the `analyze-delegations` skill.

## Examples

```
local_ask  prompt="List every public function with a one-line summary, as path:line — summary"
           files=["src/**/*.rs"]  cwd="/abs/repo"

local_task task="Add unit tests for parse_duration in src/time.rs covering empty input, each unit,
                 combined units, overflow and malformed strings. All tests must pass: cargo test -q time::"
           cwd="/abs/repo"  mode="edit"

local_task task="Convert every docs/*.rst page to Markdown in docs-md/, keeping headings, links and code blocks.
                 Check: scripts/check-links.sh docs-md"  cwd="/abs/repo"  mode="edit"  verify=["scripts/check-links.sh docs-md"]

local_task task="Which code paths can write to the audit log, and which env vars or flags disable them?
                 Answer with path:line references."  cwd="/abs/repo"
```
