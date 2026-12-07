# Handoff: unattended runs that a later session resumes

```
 Opus session ──(guard: ctx 85% / 5h-limit 90%)──► writes .ldg/plan.md ──► handoff_start
                                                                               │ detached, kept awake
                                                                               ▼
   worktree ~/.local/state/ldg/worktrees/<repo>-<id>, branch ldg/<id> (snapshot incl. uncommitted work)
   for each task: sandboxed local_task → verify → (restore last passing snapshot | retry once) → commit → journal
                                                                               │ notification (end of run)
 next Opus session ◄──(SessionStart hook: "handoff awaits review")─────────────┘
   handoff_status → review diff → fix → git merge --squash ldg/<id> → handoff_done
```

* **Plan format**: `ldg handoff template` — goal, context (the worker sees nothing else), prepare commands
  (network allowed), verify commands, `### [ ] T1: …` tasks. Statuses update in place (`[x]`, `[!]`, `[~]`).
* **Task dependencies**: a task lists the earlier tasks it needs with a `Depends: T1, T2` line under its heading. When a
  task fails, only the tasks that depend on it (transitively) are skipped; the rest of the plan runs, so one failed branch
  does not stop the run. A `Depends:` id must name an earlier task (`validate` and `start` reject others). `Policy: stop`
  still stops at the first failure in plans with no `Depends:` line.
* **Protected files**: `Protect: tests/**, *.lock` under a task names globs the worker must not touch; changing a matching
  file fails with a REJECTED message, as batch `protect` does.
* **Resume**: `ldg handoff resume [ID] [--note TEXT]` (MCP `handoff_resume`) continues a stopped or failed run in a new
  run. Done tasks are not re-run; the first unfinished task starts from its failed attempt's files, with that attempt's
  report and your note in its instructions. The old run is marked reviewed and its branches kept.
* **Guard**: `ldg hooks install` adds (append-only, with backup) a status line recording
  `context_window.used_percentage` and `rate_limits.five_hour/seven_day.used_percentage` per session — values hooks do not
  receive — and handoff progress (`handoff 161128 T4 4/10 ✓3 · 2m18s turn 9`; `QUESTION waiting` when a worker asked). It
  sets `statusLine.refreshInterval` to 10 s unless you set one, so the line keeps moving while the session is idle. Plus hooks:
  * UserPromptSubmit / PostToolUse / Stop → `ldg hooks run guard` injects "prepare a plan" at 70% context or 80% of a
    usage limit, and "hand off now" at 85% / 90%. At "now", Stop blocks so Claude must act. It fires once per level and
    goes quiet when a run is active. Thresholds: `LDG_CTX_WARN`, `LDG_CTX_HANDOFF`, `LDG_LIMIT_WARN`, `LDG_LIMIT_HANDOFF`.
  * SessionStart → surfaces unreviewed runs; PreCompact → keeps handoff state in the compaction summary.
  * An existing status line command is preserved, chained via `LDG_STATUSLINE_CHAIN`.
* **CLI**: `ldg handoff start|status|list|stop|done|add|resume|validate|template` (`validate` also warns about tasks too large for one worker). MCP: `handoff_start`, `handoff_status`, `handoff_done`, `handoff_add`, `handoff_resume`. `handoff_add` / `ldg handoff add` append tasks to the end of a running plan; they run after the current tasks and see their work.
* Skills: `handoff` (writing a plan a blind worker can execute) and `resume-handoff` (reviewing and integrating it).
