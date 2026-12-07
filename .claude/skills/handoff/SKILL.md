---
name: handoff
description: Hand all remaining work to the local model before this session runs out of context or usage budget (or when the user steps away), so it continues unattended and a later frontier session can resume. Use when the ldg handoff guard warns that the budget is low, when the user says "hand off", "keep going without me", "continue locally" or "overnight", or proactively before a long session's budget is spent.
---

# Hand off to the local model

The goal: no work is lost when this session ends. The local model continues from a written plan in an
isolated worktree, and a later frontier session reviews and integrates the result (skill `resume-handoff`).

## When

- **Guard says "prepare"** (about 70% context, or 80% of a usage limit): draft the plan now and save it to
  `.ldg/plan.md`, but keep working. Update it as you finish things.
- **Guard says "now"** (about 85% context, or 90% of a usage limit), or the user asks: finish the plan and launch
  it immediately. Don't start new work first.
- Never wait until the last few percent: writing a good plan takes context too.

## Write the plan

`ldg handoff template` prints the format. The worker has **not** seen this conversation; the plan is all
it gets. Include:

1. **`# Handoff: <goal>`**: the outcome, in one line.
2. **`## Context`**: what the project is, what was decided and why, conventions, relevant files with
   paths, gotchas found so far, and what is already done (including uncommitted changes, which will be in
   the worker's starting tree).
3. **`## Prepare`**: commands that need the network (`cargo fetch`, `npm ci`, `uv sync`). Workers run
   sandboxed without network. Leave it out if not needed.
   **`## Tools`** (optional): what the worker needs beyond the installed system, one per line:
   `path: <dir>` (first on PATH), `env: KEY=value`, `writable: <dir>`. Prepare and verify commands get them too.
4. **`## Verify`**: fast commands that must pass after *every* task (tests, typecheck, lint, a check script). Commands go in
   the fenced block, or as `` `backticked` `` lines. Any other line is treated as prose and never run.
5. **`## Tasks`**: `### [ ] T1: Title` sections, in dependency order. Each task should:
   - be one coherent, verifiable change, sized for 5–25 agent turns;
   - name files and functions, give acceptance criteria, and add `Verify:` for a task-specific check;
   - **own the acceptance tests.** If the tests do not exist yet, make the first task "add these test cases"
     and spell the cases out (inputs and expected results, including edge cases). In the benchmark, plans that let the worker
     invent its own tests "passed" while failing the real spec.
   - leave genuinely hard judgement calls to the frontier model. Add a final task such as
     "write NOTES-handoff.md listing open questions" instead of letting the worker guess.
   - Use `Mode: read` for investigation tasks whose report the next session needs.
   - **Check the result, not just that nothing broke.** A `Verify:` that only checks "it still builds / the old
     checks pass" passes work that does the wrong thing. Add a check of the new behaviour or content itself.
   - **Name shared pieces.** If two places need the same logic or text, say where the one shared version lives
     and who uses it. Otherwise the worker copies it into each.
   - **Give exact text where exactness is hard** (text inside quoted or escaped strings, generated files, fixed
     wording): quote it and say where it goes. Workers burn turns failing to match escaping.
   - **Keep the subtle core yourself** (concurrency, tricky logic, anything where a plausible mistake is hard to
     spot): write it, with its checks, and delegate the routine work around it.
   - **Precise or tuning-heavy work needs the method, the expected result and a number.** Give the method step
     by step instead of naming it, describe what a correct result looks like, and add a measurable bar the check
     can test. A short description of the goal is not enough: workers then pass weak checks with wrong results.
   - **Size it to one worker.** One function or one coherent change plus its tests per task. Split wiring
     (an MCP tool, a CLI subcommand, docs) into separate tasks. Tasks that touch more than about three source
     files or list several deliverables tend to run out of turns; `ldg handoff validate` warns when a task
     mentions more than three distinct `src/...` paths or is over ~2500 characters. Use `Depends:` for tasks
     that build on another task, and `Protect:` for the tests the worker must keep.
6. `Policy: continue` (under the title) only if tasks are independent; the default stops at the first failure.

## Launch

1. Validate: `ldg handoff validate .ldg/plan.md`.
2. Launch: call the `handoff_start` MCP tool (`plan_path: ".ldg/plan.md"`, `cwd`: repo root), or run
   `ldg handoff start .ldg/plan.md`.
3. If this session stays open (the user stepped away rather than running out of budget), start
   `ldg handoff wait <id>` as a **background** shell command (Bash with `run_in_background`, `cwd` the repo). It
   exits when the run ends, and that wakes this session with the result: then review it (skill
   `resume-handoff`). It also returns when a worker stops to ask a question: answer it with `handoff_answer`
   (a sentence, or "default") and start the wait again. Nothing else wakes an idle session: don't poll in a loop.
   Answer the questions a worker is likely to ask in the plan itself: unanswered, it goes on with its default.
4. Tell the user the run id, the branch `ldg/<id>`, and that this session will be woken when it ends (step 3) or
   the next session will pick it up (a SessionStart hook surfaces unreviewed runs); `ldg handoff status` shows it.
5. Stop working on the handed-off tasks in this session. Editing the same files would conflict.

The run uses the `ld-handoff` model (the most reliable local model, which is slower) when it is installed, and `ld-coder`
otherwise. The run snapshots the current tree, including uncommitted and untracked files (except untracked files of 256 KB or
more), onto branch `ldg/<id>` in
`~/.local/state/ldg/worktrees/`. Your checkout is never modified. It survives this session ending (detached,
with `caffeinate`) and sends a macOS notification when done.
