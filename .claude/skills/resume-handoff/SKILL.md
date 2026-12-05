---
name: resume-handoff
description: Resume after a local-model handoff run: review what the local model did on branch ldg/<id>, fix failures, integrate, and clean up. Use when a session starts with "[ldg] Local handoff runs ... await frontier review", when the user asks what happened while they were away, or mentions a handoff run.
---

# Resume a handoff

1. **Status:** call `handoff_status` (or `ldg handoff status [id]`). It shows the state (running, finished,
   stopped, crashed), a per-task table, final verification, a diffstat, and the journal of worker reports.
   If it is still running, tell the user and ask whether to wait, stop it (`ldg handoff stop`), or work
   on something unrelated.
2. **Review like a senior reviewer, not a rubber stamp.**
   - `git log --oneline <base>..ldg/<id>`, then `git diff <base>..ldg/<id>`, or per commit. One commit per task.
   - Re-run the verify commands yourself in the worktree.
   - Check what tests can't: scope creep, weakened or deleted tests, hard-coded special cases that make tests
     pass, swallowed errors, missed edge cases. Local models fail exactly here.
3. **Fix:** for failed or stopped tasks, read the journal entry (the worker's report plus verification
   output). Either fix it yourself in the worktree, or, if a lot remains, write a new plan for the rest
   and hand off again (skill `handoff`).
4. **Integrate** into the user's branch, choosing with the user if unclear:
   - `git merge --squash ldg/<id>` and commit with a message describing the change. The default.
   - or `git cherry-pick` individual task commits.
   - If the user had uncommitted changes at handoff time, the first commit includes them. Check
     `git status` before merging to avoid conflicts with edits made since.
5. **Close:** `handoff_done` (or `ldg handoff done <id>`) marks the run reviewed and removes the worktree. The
   branch is kept unless `delete_branch` is set.
6. Tell the user what was integrated, what you changed during review, and anything left open.
