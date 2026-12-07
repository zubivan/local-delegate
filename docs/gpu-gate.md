# GPU gate: one queue for all local work on this Mac

## Overview

The GPU gate queues all local GPU work behind a machine-wide FIFO queue ([docs/gpu-gate.md](docs/gpu-gate.md)).

**What is gated:** `local_task` (including handoff runs and batch tasks), `local_ask`, and `ldg bench` (exclusive, all
slots). Each caller acquires a shared slot (default 1) or, for `bench`, all slots.

**Waiting:** when all slots are busy, the caller queues and polls. `ldg status --gpu` shows the queue and holders. The
limit is `gpu_wait_s` (default 3600 s); past it `local_task` returns `status=gpu_busy` and `local_ask` an error,
both naming who holds the GPU. While waiting, progress messages say so: `local_task queued for the GPU 40s: 1 in
line, behind "batch … T3" (running 4m)`.

**Configuration:** see docs/gpu-gate.md for the gate's configuration.

**Not gated:** sessions that talk to Ollama directly (`ldg claude`, `ldg proxy run`, other apps).

Ollama serves 2 requests at once (`OLLAMA_NUM_PARALLEL=2`) with no coordination, so concurrent sessions contend for the GPU: worker turns go from 1–3 s to 20–40 s, and a third client queues invisibly. This makes benchmarks run while anything else is active worthless.

**Goal.** Every piece of local GPU work started by ldg takes a slot from a machine-wide gate first. Waiting work is
visible: who waits, behind whom, and for how long.

## Design

* State in `~/.local/state/ldg/gpu/` (`Gate::open(dir, slots)` takes the directory, for tests).
* **Slots:** `slot-<i>.lock`, for i in 0..slots. A holder holds an exclusive `std::fs::File::lock` (flock) on one;
  the kernel releases it when the process dies, so a crash never leaves the gate stuck. Next to each lock,
  `slot-<i>.json` describes the holder: `{pid, label, since}`. Slot count comes from `LDG_GPU_SLOTS` (default 1).
* **Queue, FIFO:** a waiter writes a ticket `queue/<millis:013>-<pid>-<seq>.json` (`{pid, label, since}`).
  Only the ticket that sorts first among *live* tickets (pid alive per `kill -0`) may take slots. Tickets of dead
  pids are deleted by whoever sees them. The holder deletes its ticket once it has its slot(s).
* **Shared vs exclusive:** a normal task needs one slot. `ldg bench` needs **all** slots (exclusive). Because only
  the queue head takes slots, the head may hold some slots while it waits for the rest without deadlock.
* **Waiting:** poll every 250 ms. Every 5 s call `on_wait(&WaitInfo { position, holders })` so callers can report progress (e.g. "2nd in line, behind the holder, running 3m"). After `max_wait`, delete the ticket and return `GateError::Timeout`.
* **Re-entrancy:** a process holding the gate exclusively (bench) sets a process-wide flag, so `acquire` then returns
  a no-op guard (bench calls `task_run` in-process). `LDG_GPU_GATE=off` turns the gate off.
* **Release:** dropping the `Guard` deletes the slot json and unlocks.
* **Status:** `Gate::snapshot()` returns the holders (stale json with a free lock is removed) and the live queue,
  shown in `ldg status` / `local_status`.

## Where it is taken

| Caller | Kind | Label |
|---|---|---|
| `delegate::task_run` (MCP/CLI `local_task`, handoff and batch tasks): after preflight, before the worker starts | shared | `<source> · <task first line>` |
| `delegate::ask` (`local_ask`) | shared | `local_ask · <prompt first line>` |
| `ldg bench` (`bench::run`): around the whole run | exclusive | `bench <models>` |

The wait limit is `gpu_wait_s` (default 3600) for local_task and local_ask. On timeout, local_task returns
`status=gpu_busy` without starting a worker; local_ask returns an error.

## Not covered

* Sessions that talk to Ollama directly (`ldg claude`, `ldg proxy run`, other apps) don't take the gate.
* Model swaps: two queued tasks for different models still make Ollama load and unload models; the gate only
  makes that sequential.
