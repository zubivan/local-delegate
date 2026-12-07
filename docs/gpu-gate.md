# GPU gate: one queue for all local work on this Mac

**Problem (measured 2026-12-06).** Ollama serves 2 requests at once (`OLLAMA_NUM_PARALLEL=2`), and nothing coordinates
the clients. While one Claude session's local tasks ran alongside a batch from another session, every worker turn
went from 1–3 s to 20–40 s, and a third client queued invisibly inside Ollama. A 50-task batch next to an active
session would take several times longer, and benchmarks run while anything else is active are worthless.

**Goal.** Every piece of local GPU work started by ldg takes a slot from a machine-wide gate first. Waiting work is
visible: who waits, behind whom, and for how long.

## Design

* State in `~/.local/state/ldg/gpu/` (`Gate::open(dir, slots)` takes the directory, for tests).
* **Slots:** `slot-<i>.lock`, for i in 0..slots. A holder keeps an exclusive `std::fs::File::lock` (flock) on one.
  The kernel releases it when the process dies, so a crash never leaves the gate stuck. Next to each lock,
  `slot-<i>.json` describes the holder: `{pid, label, since}`. Slots come from `LDG_GPU_SLOTS` (default 1).
* **Queue, FIFO:** a waiter writes a ticket `queue/<millis:013>-<pid>-<seq>.json` (`{pid, label, since}`).
  Only the ticket that sorts first among *live* tickets (pid alive per `kill -0`) may try to take slots. Tickets of
  dead pids are deleted by whoever sees them. The holder deletes its ticket once it has its slot(s).
* **Shared vs exclusive:** a normal task needs one slot. `ldg bench` needs **all** slots (exclusive). Because only
  the queue head takes slots, the head may hold some slots while it waits for the rest without deadlock.
* **Waiting:** poll every 250 ms. Every 5 s, call `on_wait(&WaitInfo { position, holders })` so callers can send
  progress like `queued for the GPU: 2nd in line, behind "batch 2026… T3" (running 3m)`. After `max_wait`, remove the
  ticket and return `GateError::Timeout`.
* **Re-entrancy:** a process that holds the gate exclusively (bench) sets a process-wide flag. `acquire` then returns
  a no-op guard, because bench calls `task_run` in-process. `LDG_GPU_GATE=off` turns the gate off entirely.
* **Release:** dropping the `Guard` deletes the slot json and unlocks.
* **Status:** `Gate::snapshot()` returns the holders (stale json whose lock is free is removed) and the live queue.
  It is shown in `ldg status` / `local_status`.

## Where it is taken

| Caller | Kind | Label |
|---|---|---|
| `delegate::task_run` (MCP/CLI `local_task`, handoff and batch tasks): after preflight, before the worker starts | shared | `<source> · <task first line>` |
| `delegate::ask` (`local_ask`) | shared | `local_ask · <prompt first line>` |
| `ldg bench` (`bench::run`): around the whole run | exclusive | `bench <models>` |

The wait limit is `gpu_wait_s` (default 3600) for local_task and local_ask. On timeout local_task returns
`status=gpu_busy` without starting a worker, and local_ask returns an error.

## Not covered

* Sessions that talk to Ollama directly (`ldg claude`, `ldg proxy run`, other apps) don't take the gate.
* Model swaps: two queued tasks for different models still make Ollama load and unload models. The gate only
  makes that sequential.
