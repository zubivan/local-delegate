# Design: a local worker asks its parent a question

Status: steps 1-4 implemented (2026-12-07). `src/question.rs`; `local_task` `continue`/`answer`; batch parking and
`batch_answer`; handoff waiting and `handoff_answer`; `wait` returns on a new question. Open: step 5 measurements
(do local models ask too rarely? A first live run: a worker picked a config format itself instead of asking).

## Problem

A worker that hits a decision the task and repo cannot settle has two bad options: guess
silently (the work may be wasted, the guess buried in a diff) or fail (retry the same task with the same text). The parent usually knows the answer in one line.

## Constraints

- Workers run in a sandbox: writes only under the task dir, the worker's home and temp dirs; network only to
  localhost; no MCP back to the parent.
- Five harnesses (claude, pi, opencode, qwen, codex) with different tool and session models. Worker sessions
  are not persisted today (`--no-session`, `--no-session-persistence`).
- Three callers with different availability of the parent:
  - `local_task`: one blocking MCP call; the parent waits but cannot answer mid-call. Elicitation goes to the
    human; sampling is not routed to the calling model.
  - `batch` runs detached; the parent may be watching (`ldg batch wait`) or may have gone.
  - `handoff` exists for when the parent is gone.
- One GPU slot: an idle worker blocks all other local work.
- ldg adds no domain tools (commit 83aeed6). This is a protocol between ldg and its worker; the design needs
  no new worker tool.

## Design: a question ends the attempt, and an answer resumes the task

Asking a question is a turn boundary, not a blocking call. The worker stops, states its question, and ldg
records it before freeing the GPU and routing the question to the parent. An answer starts a new attempt on
the same working tree, keeping earlier edits. This works for all three callers and all five harnesses.

### 1. Worker side: a convention in the final message

Add a worker rule (delegate.rs `worker_rules`):

> If you are blocked by a decision that the task and the repository do not settle, and a wrong guess would
> waste the work, stop and end your final message with
>
>     QUESTION: <one question, answerable in a sentence>
>     DEFAULT: <what you will do if there is no answer>
>
> Leave your edits in place: you will be resumed with the answer. For smaller choices, decide yourself and list
> each one in your report as `ASSUMED: <choice>`.

- No tool or harness changes needed; works on every harness because ldg already extracts the final text in
  `harness::parse`.
- `DEFAULT` makes every question safe to leave unanswered.
- `ASSUMED:` lines are the cheap, non-blocking variant (the common case). They are lifted into reports so the
  parent reviews guesses without reading diffs.
- When `max_questions` is reached (default 2 per task; 0 turns asking off), the rule becomes "decide, and list
  it as ASSUMED".

### 2. ldg side: a new result status

In `delegate::task_run`, after `parse`:

- Find a trailing `QUESTION:`/`DEFAULT:` block (tolerant: case, markdown bold; missing DEFAULT gives
  "stop and report"). Status becomes `question`.
- Do not retry on a question (it would ask again). Still run verify commands and record the result to show
  the parent how far the work got.
- Record `{n, question, default, asked_at, verify}` with the task record (tasks dir / batch / run state).
- Stuck guard: if the same question reappears after being answered, the task fails ("asked again after the
  answer").

### 3. Resuming

A resumed attempt is a fresh worker session. Sessions are not persisted today; this works the same on every
harness. Its prompt is:

```
<original task>

You worked on this before and asked: <question>
Answer: <answer>            (or: "No answer was available: proceed with your default (<default>) and
                              list it as ASSUMED in your report.")
Your earlier edits are in the working tree (see `git status` / `git diff`); continue from them.
<previous attempt's report, clipped>
```

Cost: one re-prefill of a short prompt. Turn and time budgets restart, but the total is still capped by
`max_questions`. Native session resume (`claude --resume`, pi `--session`) may come later as an optimisation
for supported harnesses; correctness does not depend on it.

### 4. Routing, by caller

**`local_task`** (parent present and waiting)
- Returns `status=question` with the question, default, verify result, and `task_id`.
- New arguments: `continue: <task_id>` and `answer: "<text>"`. ldg rebuilds the prompt from the stored task
  record (original task, cwd, model, harness, verify) and runs it. `answer: "default"` means "go with your
  default".
- The parent can also fix the task text and start over. The tool description says when: answer for one-off
  facts, rewrite the task if the question shows it was underspecified.

**`batch`** (parent may be watching)
- A task that asks is *parked* (`asked`). The worker exits, the GPU is freed, and the runner moves on. Parking
  keeps the task's worktree.
- `ldg batch wait` returns as soon as a question appears, waking a supervising session:
  `T4 asks: … (default: …). Answer with batch_answer or ldg batch answer <batch> T4 "…"`.
- New MCP tool `batch_answer {batch, task, answer, add_to_context?}` and CLI `ldg batch answer`: they store
  the answer and queue the task at the front. `add_to_context: true` also appends the Q&A to the batch's
  shared context for tasks that have not started yet (the same question tends to recur).
- `batch_status` shows open questions at the top.
- When the queue is empty and only parked tasks remain, the runner waits `answer_timeout_s` (default 1800 s)
  if the batch is *attended* (see below). After that, or immediately if not attended, it resumes each parked
  task with its default.

**`handoff`** (parent usually gone; tasks build on each other)
- Tasks run in sequence, so a question blocks the chain. If attended, the runner waits up to
  `answer_timeout_s` for `handoff_answer` / `ldg handoff answer`, then goes on with the default. If no one is
  attending, it goes on with the default immediately.
- Defaults used are listed in the journal and in `handoff_status` under **Answered by default**. The resuming
  frontier session checks these first (resume-handoff skill).

**Attended.** A run is attended if a `wait` process for it holds a lease file
(`<run>/attended`, timestamp refreshed every 20 s, valid for 10 minutes). The lease outlives a waiter that
just returned with a question, giving the parent time to answer. Nothing to configure: a watching session gets
asked; one that has left does not hold the work up.

### 5. Storage

`<run or batch dir>/questions/<task>-<n>.json`:

```json
{"task": "T4", "n": 1, "question": "...", "default": "...", "asked_at": 1765100000,
 "verify": "failed: 2 tests", "answer": null, "answered_at": null, "by": null}
```

`by` is `parent` or `default`. Runners already poll their state, so they pick up answers by reading these
files: no IPC or sockets; ldg writes these files, not the worker.

## Alternatives considered

| Option | Why not |
|---|---|
| Blocking `ask_parent` tool: worker waits in-session | Holds the GPU slot and loaded model; needs a tool per harness; pi's bash and task timeouts interfere; burns timeout when no one is there. |
| Socket or MCP connection from worker to parent | Needs a channel out of the sandbox; the parent cannot answer during a blocking `local_task` call anyway. |
| Reply through MCP sampling or elicitation | Elicitation asks the human, not the model; sampling is not routed to the calling model. |
| Doing nothing (worker guesses) | Guesses are invisible. `ASSUMED:` lines are worth having on their own. |

## Implementation steps

1. Worker rule, parsing `QUESTION`/`DEFAULT`/`ASSUMED`, the `question` status, no retry on question; unit
   tests (tolerant formats, missing default, question in the middle of the text is ignored).
2. `local_task` `continue` + `answer`; store the task record; prompt rebuild; repeated-question guard.
3. batch: parking, questions files, `wait` wakes on a question, `batch_answer` (MCP + CLI), timeout to
   default, attended lease, status output.
4. handoff: the same, with sequential blocking and an **Answered by default** report section.
5. Docs: README sections, skills (delegate-local: how to answer; resume-handoff: check defaults first;
   handoff: plans should pre-answer likely questions).

Steps 1 and 2 are small and useful on their own. Steps 3 and 4 share the runner code and should land together.

## Open questions

- Should `max_questions` default to 0 for handoff (always assume), since the parent is usually gone? This
  design keeps 2: the default answer costs almost nothing when no one is there and records the decision
  explicitly.
- Do local models over-ask or under-ask? Measure on the benchmark fixtures: add one with a deliberately
  ambiguous spec, and check the others don't start asking.
