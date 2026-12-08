# Batches: many tasks at once

For work that splits into pieces (tests for 50 modules),
queue them all with one call and go on with other work:

```
batch_start  cwd="/abs/repo"  context="shared project notes"
             verify=["python3 -m unittest -q"]        # whole suite, after every task
             protect=["tests/test_*.py"]              # files workers must not touch (e.g. tests you wrote)
             tasks=[{id:"parse", task:"...", verify:["python3 -m unittest -q tests.test_parse"]}, ...]
```

* Returns at once. A detached runner (kept awake: `caffeinate` on macOS, `systemd-inhibit` on Linux) survives the session and works through the queue, one task at a time
  by default (`concurrency` up to 4, unmeasured: one GPU). Tasks pass the machine-wide GPU gate, so more than `LDG_GPU_SLOTS`
  tasks at once only adds waiting workers, shown as waiting in `batch_status`.
* **Isolation:** each task without dependencies starts from the same snapshot of the repo (uncommitted work in, build artifacts out) in a
  reused worktree reset between tasks, and is committed on its own branch `ldg/b<id>/<task>`, pass or fail. Tasks
  without dependencies never see each other's edits.
* **Dependencies:** a task may list `depends: ["T1"]` (ids of earlier tasks, or of tasks already in the batch for
  `batch_add`). It runs only after every dependency has passed, and starts from its dependencies' work instead of the
  original snapshot: its branch is based on the first dependency's branch head, with further dependencies merged in
  order. Its own commit then holds only its own changes, so `batch_merge` still cherry-picks passed tasks in order.
  If a dependency fails, errors or is skipped, its dependents are skipped (never run) with the reason in
  `batch_status`; a chain resolves transitively. If two dependencies cannot be merged (conflicting edits to the same
  lines), the dependent is skipped with a reason naming them. A dependency must name an earlier task; unknown, later,
  self or cyclic dependencies are rejected at `batch_start` / `batch_add`.
  Use this for a setup task the others build on — e.g. T1 "add the acceptance tests", T2..Tn each `depends: ["T1"]`
  — instead of a separate handoff. Steps that genuinely build on each other can now be a batch; a handoff is still
  the tool for a long sequential plan that needs a supervisor handover (context-budget guard, journal, resume).
* **Checks:** the task's `verify`, then the batch `verify`. A worker that finished but failed gets one retry with the
  failure output; one stopped by the turn limit, a timeout, or marked stuck does not. A change to a `protect` file
  fails the task. Grades go into the task transcripts.
* **Tracking:** `batch_status` gives one line (`12/50 done: 11 passed, 1 failed · 1 running, 37 queued · 24m · about 1h40m left`),
  the live step of the running task, and the ids of passed and failed tasks. `task=<id>` adds the branch, diffstat,
  worker report, verification output and transcript ids, plus the task's `depends` list and, for a skipped task, why
  it was skipped. The status line, SessionStart and PreCompact hooks mention
  unreviewed batches; a notification shows at the end.
* **Adding tasks:** `batch_add` adds work to a running batch without stopping it. It requires a running batch (a
  finished one refuses: start a new batch), validates the new tasks as `start` does — including `depends`, which may
  name any task already in the batch (finished or not) or an earlier task in the same add — and gives them ids that
  continue the batch's `T<n>` sequence (skipping ids already in the batch or waiting in `incoming/`). The runner polls
  `incoming/` and picks up each dropped file as it comes, appending the tasks as `queued`. A task without
  dependencies starts from the batch's **original snapshot** (taken at `start`), so it shares the baseline of the
  first tasks, not the other tasks' edits; a task with dependencies starts from its dependencies' work instead.
* **Integrating:** `batch_merge` cherry-picks passed tasks (or the listed ones) onto your branch in order, stopping
  at the first that doesn't apply. A chain merges in order: a dependent's commit applies cleanly once its dependencies
  are merged, since it holds only its own changes. `batch_done` marks the batch reviewed and can delete its branches.
* A batch and a handoff can't run in the same repo at once.
* CLI: `ldg batch start spec.json | add spec.json | status [--task] | merge [--tasks] | stop | done [--delete-branches]`.
