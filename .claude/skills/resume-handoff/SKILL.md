---
name: resume-handoff
description: Resume after a local-model handoff run: review what the local model did on branch ldg/<id>, fix failures, integrate, and clean up. Use when a session starts with "[ldg] Local handoff runs ... await frontier review", when the user asks what happened while they were away, or mentions a handoff run.
---

# Resume a handoff

1. **Status:** call `handoff_status` (or `ldg handoff status [id]`). It shows the state (running, finished,
   stopped, crashed), a per-task table, final verification, a diffstat, and the journal of worker reports.
   If it is still running, tell the user and ask whether to wait, stop it (`ldg handoff stop`), or work
   on something unrelated.
2. **Check "Answered by default" first** (in the status): the worker asked, nobody answered, and it went on
   with its own default. Make sure each default was right before reviewing the rest.
3. **Review like a senior reviewer, not a rubber stamp.**
   - `git log --oneline <base>..ldg/<id>`, then `git diff <base>..ldg/<id>`, or per commit. One commit per task.
   - Re-run the verify commands yourself in the worktree.
   - Check what tests can't: scope creep, weakened or deleted tests, hard-coded special cases that make tests
     pass, swallowed errors, missed edge cases. Local models fail exactly here.
4. **Fix:** for failed or stopped tasks, read the journal entry (the worker's report plus verification
   output). Either fix it yourself in the worktree, or, if a lot remains, write a new plan for the rest
   and hand off again (skill `handoff`).
   A failed task's changes are on `ldg/<id>-failed-<task>`, not on the run branch: look there to salvage them.
   The `ended` column shows how each attempt stopped. Review "done" tasks with `max turns`, `timeout` or `stuck`
   first: in earlier runs these were often wrong although their checks passed.
   A journal line "Restored the files as they were at turn N" means the task passed only after ldg rolled the
   worker's later, broken edits back. Review the restored version; the discarded one is at
   `refs/ldg/discarded/<run>-<task>` (`git diff <commit> refs/ldg/discarded/<run>-<task>`) if it was closer to the
   goal. Delete those refs when done: `git for-each-ref --format='%(refname)' refs/ldg/discarded | xargs -n1 git update-ref -d`.
5. **Integrate** into the user's branch, choosing with the user if unclear:
   - `git merge --squash ldg/<id>` and commit with a message describing the change. The default.
   - or `git cherry-pick` individual task commits.
   - If the user had uncommitted changes at handoff time, the first commit includes them. Check
     `git status` before merging to avoid conflicts with edits made since.
6. **Close:** `handoff_done` (or `ldg handoff done <id>`) marks the run reviewed and removes the worktree. The
   branch is kept unless `delete_branch` is set.
6. Tell the user what was integrated, what you changed during review, and anything left open.
