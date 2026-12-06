---
name: analyze-delegations
description: Review transcripts of tasks delegated to the local model (local_task, handoff runs, benchmark runs) for wrong worker behaviour, and turn recurring problems into worker rules or ldg fixes. Use when the user asks why delegations fail or misbehave, wants to improve the local worker, after a delegation went wrong, or periodically after many delegations.
---

# Analyze delegated runs and build rules against bad behaviour

Every `local_task` run (from MCP, the CLI, `ldg handoff` and `ldg bench`) leaves a full transcript in
`~/.local/state/ldg/transcripts/<id>.jsonl`: the task, the worker's instructions, every model message, tool call
and tool result (long output cut in the middle), the outcome, and, where known, a **grade**: the benchmark's
hidden tests or a handoff's verify step. Transcripts can contain code and data from the user's projects: keep them
local and quote only what a finding needs.

## 1. Pick the runs

```bash
ldg transcripts --failed --last 50        # did not succeed, or failed their grade
ldg transcripts --source handoff          # or mcp, cli, bench
ldg transcripts <id>                      # compact markdown: task, steps, outcome, grades
ldg transcripts <id> --full               # plus thinking, worker instructions, longer tool output
```

Also look at a few runs that *passed* with many turns or long times: wasted effort is a behaviour problem too.
Read the transcripts yourself. Don't hand the judging to the local model: it is the one being judged.

## 2. Classify what went wrong

For each run, name the first point where the worker went wrong and why. Typical patterns:

| Pattern | Signs in the transcript |
|---|---|
| Environment problem not reported | the same command fails with network, permission or "not found" errors, then the worker searches for workarounds |
| Never verified | edits, then a final report with no test or build run after the last edit |
| Claimed success it didn't have | "all tests pass" with no passing run in the steps, or a failing grade |
| Looping | the same command or read repeated with no change in between |
| Out of scope | edits to files the task didn't mention, or a rewrite instead of a fix |
| Gave up early or stopped mid-sentence | short final report, turn or time limit reached |
| Misread the spec | tests pass but the grade fails: an edge case in the task text was ignored |
| Tool misuse | whole-file writes instead of edits, shell redirection for edits, wrong paths |

Count how often each pattern occurs, and note the transcript ids as evidence.

## 3. Choose the fix: tool first, prompt second

* **Fix it in ldg when the cause is the environment or the harness** (missing caches, limits, status reporting,
  preflight checks). The cargo incident of 2026-12-06 (empty `CARGO_HOME`) was fixed this way. No prompt rule could have helped.
* **Fix the delegation when the supervisor's task was unclear**: the `delegate-local` and `handoff` skills.
* **Otherwise add a worker rule.** Rules go in `~/.config/ldg/worker-rules.md` (or the file `LOCAL_DELEGATE_RULES`
  names). ldg appends it to every worker's instructions. Lines starting with `#` or `<!--` are notes for humans and are
  not sent. Format:

  ```markdown
  <!-- 2026-12-07: looping on failing test command; 1796580005344-93494, 1796580269245-95258 -->
  - If the same command fails twice with the same error, stop and report the command and the error.
  ```

  A rule must be short, imperative, and checkable in a transcript. Keep the file under about 15 rules. Each rule costs
  tokens on every turn, and long rule lists get ignored. Rules that apply to every user belong in ldg's built-in
  guidance (`src/delegate.rs`, `guidance`) instead.

## 4. Check that it helped

A rule that isn't measured is a guess. Re-run the tasks it targets, before and after the change:

```bash
ldg bench -m ld-coder --suites agent --only <task> --repeat 3
```

For patterns seen only in real tasks, check the next transcripts of that kind (`ldg transcripts --source mcp`).
Remove rules that don't change behaviour. Report to the user: the patterns found (with counts and ids), what was
changed (tool fix, skill change or rule), and how it was checked.
