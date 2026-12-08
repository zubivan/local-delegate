//! MCP server (JSON-RPC 2.0 over stdio, newline-delimited).
use crate::{batch, config::Config, delegate, handoff};
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static OUT: Mutex<()> = Mutex::new(());

fn send(v: &Value) {
    let _g = OUT.lock().unwrap_or_else(|e| e.into_inner());
    let mut so = std::io::stdout().lock();
    let _ = writeln!(so, "{v}");
    let _ = so.flush();
}

fn tools() -> Value {
    json!([
        {
            "name": "local_ask",
            "description": "Delegate a self-contained, single-shot text job to a LOCAL model (free, private, \
fast). Pass paths in `files` instead of reading them yourself: the server reads them, so their contents never \
enter your context. Good for: summarising large files or logs, explaining code, first-pass reviews, drafting \
docs/commit messages/tests, extraction to JSON, bulk rewriting. The local model is weaker than you at subtle \
reasoning: verify anything you act on. If other local work holds the GPU, the request waits in a machine-wide queue \
(progress messages say so) and fails if it waited longer than gpu_wait_s.",
            "inputSchema": {"type": "object", "properties": {
                "prompt": {"type": "string", "description": "The instruction. Be specific about output format and length."},
                "files": {"type": "array", "items": {"type": "string"},
                          "description": "Image files (png, jpg, gif, webp, bmp) are sent as pictures to the vision model. Paths, globs (src/**/*.rs) or line ranges (path:10-80), relative to cwd."},
                "cwd": {"type": "string", "description": "Base directory for relative paths (absolute)."},
                "system": {"type": "string", "description": "Override the system prompt."},
                "model": {"type": "string", "description": "'smart' (default), 'fast', or an Ollama tag."},
                "think": {"type": "boolean", "description": "Enable reasoning (slower; better for tricky asks)."},
                "json": {"type": "boolean", "description": "Constrain the output to valid JSON."},
                "max_tokens": {"type": "integer", "description": "Default 4096."},
                "temperature": {"type": "number", "description": "Default 0.3."},
                "gpu_wait_s": {"type": "integer", "description": "Max seconds to wait for the machine-wide GPU queue (default 3600)."}
            }, "required": ["prompt"]}
        },
        {
            "name": "local_task",
            "description": "Delegate a multi-step agentic task to an isolated, OS-sandboxed worker agent (pi, or headless Claude Code) \
powered by a LOCAL model. It can Read/Grep/Glob inside `cwd`. With mode='edit' it can also edit files there and run any \
shell command inside an OS sandbox (writes confined to cwd, no network: pre-fetch dependencies). In read mode \
it may run only the command prefixes listed in allow_commands. Returns its final \
report plus git status/diffstat of what changed. Use for well-specified, verifiable work: codebase exploration \
questions, mechanical refactors, writing tests until they pass, fixing lint/type errors, applying a pattern \
across files. Give a crisp task with acceptance criteria and a verification command; review the diff \
afterwards. Takes from tens of seconds to several minutes. Prefer a clean git tree so changes are easy to review. If other local work holds the GPU, the task waits in a machine-wide queue (progress messages say so); status gpu_busy if it waited longer than gpu_wait_s. \
A worker blocked by a decision the task leaves open may stop and ask: status question, with its question, its default \
and a task id. Answer by calling local_task with continue=<id> and answer (\"default\" = go on with its default): a fresh \
worker continues on the same files. If the question shows the task was underspecified, rewrite the task instead.",
            "inputSchema": {"type": "object", "properties": {
                "task": {"type": "string", "description": "Complete instructions including acceptance criteria. Required unless continue is given."},
                "cwd": {"type": "string", "description": "Absolute working directory; edits are confined here. Required unless continue is given."},
                "continue": {"type": "string", "description": "Task id from a result with status question: continue that task (same task, cwd and settings) with `answer`."},
                "answer": {"type": "string", "description": "With continue: the answer to the worker's question, or \"default\" to let it go on with its stated default."},
                "mode": {"type": "string", "enum": ["read", "edit"], "description": "Default 'read'."},
                "allow_commands": {"type": "array", "items": {"type": "string"},
                                   "description": "Shell command prefixes the worker may run."},
                "model": {"type": "string", "description": "'smart' (default), 'fast', or an Ollama tag."},
                "sandbox": {"type": "boolean", "description": "Default true. false = unsandboxed, shell limited to allow_commands (Claude harness only: other harnesses always sandbox)."},
                "harness": {"type": "string", "description": "Worker agent harness spec name[+option...]: claude, pi, opencode, qwen or codex, options think-off, out32k, proxy, guards. Default pi+think-off (claude if pi is missing); non-claude harnesses run under ldg's Seatbelt profile. Leave unset unless comparing."},
                "max_turns": {"type": "integer", "description": "Default 50 (edit) / 30 (read)."},
                "timeout_s": {"type": "integer", "description": "Default 900, max 1800."},
                "system": {"type": "string", "description": "Extra instructions appended to the worker's system prompt."},
                "gpu_wait_s": {"type": "integer", "description": "Max seconds to wait for the machine-wide GPU queue (default 3600)."},
                "verify": {"type": "array", "items": {"type": "string"}, "description": "Commands ldg runs itself in cwd after the worker stops (not sandboxed). The result says whether they passed and quotes their output; status=success then means verified, verify_failed otherwise. Recommended for every edit task. (Other statuses: question (see above), max_turns, timeout, stuck = stopped by ldg after near-identical commands or the same error repeating without edits, preflight_failed, gpu_busy.)"},
                "tools": {"type": "object", "description": "Tooling you provide to the sandboxed worker (ldg ships none): {\"path\": [dirs put first on PATH, relative to cwd], \"env\": {\"KEY\": \"value\"}, \"writable\": [extra dirs the worker may write]}. Applies to verify commands too. Merged with ~/.config/ldg/tools.json. local_status lists the limits."},
                "retries": {"type": "integer", "description": "With verify: fresh attempts after a failed verification, each given the failure output (default 1, max 3). Only a worker that finished on its own is retried: after max_turns, timeout or stuck the same task would fail the same way. If the worker passed the checks earlier and broke them later, ldg restores that passing state."}
            }, "required": []}
        },
        {
            "name": "local_status",
            "description": "Show local models available for delegation, which one is loaded, the configured aliases, and local tasks running now or finished in the last hour (current step, turn, files edited, tokens, and the path of each task's live step log).",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "handoff_start",
            "description": format!("Hand ALL remaining work to the local model so it continues after this session ends \
(use when the context or usage budget is running out, or the user steps away). Give a plan in the format below. \
It runs detached, task by task, in an isolated git worktree on branch ldg/<id> starting from a snapshot of the current \
tree (uncommitted changes included). Each task runs as a sandboxed local_task, is verified, retried once, and committed. \
Returns immediately with the run id. Write the plan for a reader who has seen nothing of this conversation.\n\nPLAN FORMAT:\n{}",
                handoff::PLAN_FORMAT),
            "inputSchema": {"type": "object", "properties": {
                "plan": {"type": "string", "description": "The plan markdown (or use plan_path)."},
                "plan_path": {"type": "string", "description": "Path to a plan file instead of `plan`."},
                "cwd": {"type": "string", "description": "Absolute path inside the git repository."},
                "model": {"type": "string", "description": "Omit to use 'handoff' (ld-handoff: the most reliable local model; falls back to 'smart'), or 'smart', 'fast', or an Ollama tag."}
            }, "required": ["cwd"]}
        },
        {
            "name": "handoff_status",
            "description": "Report on a local handoff run (default: the latest in the repo): state, per-task results, \
verification, journal of worker reports, diffstat, and the resume checklist. Call this first when resuming after a handoff.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Absolute path inside the git repository."},
                "run": {"type": "string", "description": "Run id (default: latest)."}
            }, "required": ["cwd"]}
        },
        {
            "name": "batch_start",
            "description": "Queue many tasks for the local model at once (e.g. 50 test files to write, \
lint fixes per module, per-endpoint docs). Returns a batch id immediately; a detached runner works through the queue \
and keeps going after this session ends. Each task starts from the same snapshot of the repo (uncommitted work \
included) in an isolated worktree, runs as a sandboxed local_task, is checked with its verify commands, retried once \
with the failure output, and committed on its own branch ldg/b<id>/<task>. A task may list `depends` (ids of earlier \
tasks): it runs only after they pass, starting from their work, so a setup task (e.g. add the acceptance tests) can \
be built on by the tasks that depend on it; if a dependency fails, its dependents are skipped. Tasks without \
`depends` never see each other's edits. Track with batch_status; integrate passed tasks with batch_merge. For a long \
sequential plan with a supervisor handover use handoff_start. \
Each task text must be self-contained: the worker sees nothing of this conversation.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Absolute path inside the git repository."},
                "tasks": {"type": "array", "description": "The tasks, run in this order.", "items": {"type": "object", "properties": {
                    "id": {"type": "string", "description": "Short unique id (letters, digits, - _). Default T1, T2, ..."},
                    "task": {"type": "string", "description": "Self-contained instructions and acceptance criteria."},
                    "verify": {"type": "array", "items": {"type": "string"}, "description": "Shell commands that must exit 0 (run in the task's worktree)."},
                    "mode": {"type": "string", "enum": ["edit", "read"], "description": "Default edit. read: answer only, no commit."},
                    "depends": {"type": "array", "items": {"type": "string"}, "description": "Ids of earlier tasks this task builds on: it runs only after they pass, starting from their work. A dependency that fails skips this task."},
                    "protect": {"type": "array", "items": {"type": "string"}, "description": "Extra protected globs for this task."}
                }, "required": ["task"]}},
                "context": {"type": "string", "description": "Shared project context prepended to every task."},
                "verify": {"type": "array", "items": {"type": "string"}, "description": "Commands run after every edit task, in addition to its own. Give the whole test suite here: per-task checks alone miss a worker that breaks or deletes unrelated code."},
                "protect": {"type": "array", "items": {"type": "string"}, "description": "Globs of files workers must not change (e.g. tests you wrote: [\"tests/**\", \"test_*.py\"]); a task that changes one fails. Stops workers from making checks pass by editing them."},
                "prepare": {"type": "array", "items": {"type": "string"}, "description": "Commands run in each fresh worktree before its task (unsandboxed, e.g. npm ci)."},
                "model": {"type": "string", "description": "'smart' (default), 'fast', 'handoff', or an Ollama tag."},
                "tools": {"type": "object", "description": "Tooling you provide to the sandboxed worker (ldg ships none): {\"path\": [dirs put first on PATH, relative to cwd], \"env\": {\"KEY\": \"value\"}, \"writable\": [extra dirs the worker may write]}. Applies to verify commands too. Merged with ~/.config/ldg/tools.json. local_status lists the limits. Same for every task."},
                "harness": {"type": "string", "description": "Worker harness; omit for the default."},
                "concurrency": {"type": "integer", "description": "Tasks run at once. Default 1 (one GPU; more is not yet shown to be faster). Max 4."},
                "timeout_s": {"type": "integer", "description": "Per task, default 900."},
                "max_turns": {"type": "integer", "description": "Per task, default 40 (a retry gets half)."}
            }, "required": ["cwd", "tasks"]}
        },
        {
            "name": "batch_add",
            "description": "Hand more tasks to a batch that is already running: they are appended to its queue and start from the same snapshot the batch began on, each on its own branch — unless a task lists `depends` (ids of tasks already in the batch), in which case it starts from those tasks' work once they pass. The batch must still be running (a new batch runs otherwise). Default ids continue the T1, T2, ... numbering. Track with batch_status; integrate passed tasks with batch_merge. Each task text must be self-contained.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Absolute path inside the git repository."},
                "batch": {"type": "string", "description": "Batch id (default: the running one, else latest)."},
                "tasks": {"type": "array", "description": "The tasks to add.", "items": {"type": "object", "properties": {
                    "id": {"type": "string", "description": "Short unique id (letters, digits, - _). Default the next T1, T2, ... after the batch's tasks."},
                    "task": {"type": "string", "description": "Self-contained instructions and acceptance criteria."},
                    "verify": {"type": "array", "items": {"type": "string"}, "description": "Shell commands that must exit 0 (run in the task's worktree)."},
                    "mode": {"type": "string", "enum": ["edit", "read"], "description": "Default edit. read: answer only, no commit."},
                    "depends": {"type": "array", "items": {"type": "string"}, "description": "Ids of tasks already in the batch this task builds on: it runs only after they pass, starting from their work."},
                    "protect": {"type": "array", "items": {"type": "string"}, "description": "Extra protected globs for this task."}
                }, "required": ["task"]}}
            }, "required": ["cwd", "tasks"]}
        },
        {
            "name": "batch_status",
            "description": "Progress of a batch (default: the latest in the repo): one line with done/passed/failed/queued, \
elapsed time and an estimate of the time left, the live step of each running task, and the ids of passed and failed \
tasks. With `task`: that task's branch, commit, diffstat, worker report, verification output and transcript id.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string"}, "batch": {"type": "string", "description": "Batch id (default: latest)."},
                "task": {"type": "string", "description": "Task id for details."}
            }, "required": ["cwd"]}
        },
        {
            "name": "batch_merge",
            "description": "Cherry-pick task commits of a batch onto the current branch of the checkout at cwd, in task order: \
all passed tasks by default, or the listed ones. Needs no uncommitted changes to tracked files. Stops cleanly at the \
first conflict and says which task it was. Review the diffs first (git diff <base>..ldg/b<id>/<task>).",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string"}, "batch": {"type": "string"},
                "tasks": {"type": "array", "items": {"type": "string"}, "description": "Task ids to merge (default: all passed)."}
            }, "required": ["cwd"]}
        },
        {
            "name": "batch_answer",
            "description": "Answer the question of a batch task that stopped to ask (batch_status and batch wait show open questions). The task goes back to the front of the queue and a fresh worker continues on its own work with the answer. Unanswered questions go on with the worker's default after the answer timeout, or at once when nobody watches the batch.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string"}, "batch": {"type": "string", "description": "Batch id (default: latest)."},
                "task": {"type": "string", "description": "Task id (optional when only one question is open)."},
                "answer": {"type": "string", "description": "The answer, in a sentence; \"default\" = go on with the worker's default."},
                "add_to_context": {"type": "boolean", "description": "Also add the question and answer to the context of tasks that have not started yet."}
            }, "required": ["cwd", "answer"]}
        },
        {
            "name": "handoff_answer",
            "description": "Answer the question a handoff run waits on (handoff_status and handoff wait show it). The task continues with the answer. Unanswered, it goes on with the worker's default after the answer timeout, or at once when nobody watches the run.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string"}, "run": {"type": "string", "description": "Run id (default: latest)."},
                "answer": {"type": "string", "description": "The answer; \"default\" = go on with the worker's default."}
            }, "required": ["cwd", "answer"]}
        },
        {
            "name": "batch_stop",
            "description": "Stop a running batch; unfinished tasks are marked as errors. Finished tasks keep their branches.",
            "inputSchema": {"type": "object", "properties": {"cwd": {"type": "string"}, "batch": {"type": "string"}}, "required": ["cwd"]}
        },
        {
            "name": "batch_done",
            "description": "After reviewing a batch: mark it reviewed and clean up worktrees; optionally delete its task branches.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string"}, "batch": {"type": "string"},
                "delete_branches": {"type": "boolean", "description": "Delete ldg/b<id>/* branches. Default false."}
            }, "required": ["cwd"]}
        },
        {
            "name": "handoff_done",
            "description": "After reviewing and integrating a handoff run: mark it reviewed and remove its worktree (keeps the branch).",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string"}, "run": {"type": "string"},
                "delete_branch": {"type": "boolean", "description": "Also delete branch ldg/<id>. Default false."}
            }, "required": ["cwd"]}
        },
        {
            "name": "handoff_resume",
            "description": "Continue a handoff run that stopped or has failed tasks, in a new run: done tasks are not re-run; \
the first unfinished task starts from its failed attempt's files (applied as uncommitted changes) with that attempt's \
report and your note in its instructions. The old run is marked reviewed (its branches are kept). Use it after fixing \
the cause, or with a note that narrows the task. Track with handoff_status.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string"}, "run": {"type": "string", "description": "Run id (default: the latest)."},
                "note": {"type": "string", "description": "Guidance added to the resumed task's instructions."},
                "model": {"type": "string", "description": "Model for the new run (default: the old run's)."}
            }, "required": ["cwd"]}
        },
        {
            "name": "handoff_add",
            "description": "Queue more tasks for a handoff run that is still running: they are appended to the end of the run's \
plan and run after the current tasks, seeing their work. The run must still be running. Give the tasks as markdown \
`### [ ] Tn: title` sections. Default ids continue the run's task numbering; duplicate ids are rejected. Track with handoff_status.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Absolute path inside the git repository."},
                "run": {"type": "string", "description": "Run id (default: the running one, else latest)."},
                "tasks": {"type": "string", "description": "Markdown task sections (`### [ ] Tn: title`, optional `Mode:`, `Verify: ` lines)."}
            }, "required": ["cwd", "tasks"]}
        }
    ])
}

/// The `cwd` argument, required by every tool that uses it. No fallback to the server's own directory: that is
/// whatever directory the client started it in, and a status or merge there could act on the wrong repository.
fn cwd(a: &Value) -> Result<std::path::PathBuf> {
    match a["cwd"].as_str().map(str::trim) {
        Some(c) if !c.is_empty() => Ok(c.into()),
        _ => anyhow::bail!("`cwd` is required: the absolute path of the repository"),
    }
}

fn handoff_start(cfg: &Config, a: &Value) -> Result<String> {
    let plan_text = match (a["plan"].as_str(), a["plan_path"].as_str()) {
        (Some(p), _) => p.to_string(),
        (None, Some(path)) => std::fs::read_to_string(cwd(a)?.join(path))?,
        _ => anyhow::bail!("give `plan` or `plan_path`"),
    };
    handoff::start(cfg, handoff::StartOpts { plan_text, cwd: &cwd(a)?, model: a["model"].as_str().map(String::from),
                                             in_place: false, foreground: false, resume: None })
}

/// The reply to a request that is answered at once (everything but tools/call), or None: a notification, or
/// tools/call (answered later by `call_tool` on its own thread).
fn respond(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg["method"].as_str().unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "local-delegate", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "Offload work to a local model to save your own context and tokens. Delegate \
well-specified, verifiable, or bulk-reading work; keep design decisions and subtle debugging yourself. \
Always review what comes back. For many tasks use batch_start (one call, tracked with batch_status) \
instead of many local_task calls. The local model can see images: a local_task worker that opens a png/jpg with \
its read tool sees the picture, so visual output can be checked by rendering it (coarse checks; review taste yourself). \
Before your session's context or usage budget runs out, hand the remaining work \
off with handoff_start; when a session starts with unreviewed handoff runs, call handoff_status first."
        }),
        "tools/list" => json!({"tools": tools()}),
        "ping" => json!({}),
        "tools/call" => return None,
        m if id.is_some() && !m.starts_with("notifications/") => return Some(json!({
            "jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {m}")}
        })),
        _ => return None,
    };
    id.as_ref()?; // a notification gets no reply
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Run one tool and build its tools/call result (errors become an isError result, never a JSON-RPC error).
fn call_tool(cfg: &Config, name: &str, args: &Value, progress: delegate::Progress) -> Value {
    let r = match name {
        "local_ask" => delegate::ask(cfg, args, progress),
        "local_task" => {
            let mut args = args.clone();
            args["_source"] = "mcp".into();
            delegate::task(cfg, &args, progress)
        }
        "local_status" => delegate::status(cfg),
        "handoff_start" => handoff_start(cfg, args),
        "handoff_status" => cwd(args).and_then(|c| handoff::status(&c, args["run"].as_str())),
        "batch_start" => batch::start(cfg, args),
        "batch_add" => cwd(args).and_then(|c| batch::add(&c, args["batch"].as_str(), &args["tasks"])),
        "batch_status" => cwd(args).and_then(|c| batch::status(&c, args["batch"].as_str(), args["task"].as_str())),
        "batch_merge" => cwd(args).and_then(|c| batch::merge(&c, args["batch"].as_str(),
            &args["tasks"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(String::from)).collect::<Vec<_>>())),
        "batch_answer" => cwd(args).and_then(|c| batch::answer(&c, args["batch"].as_str(), args["task"].as_str(),
            args["answer"].as_str().unwrap_or(""), args["add_to_context"].as_bool().unwrap_or(false))),
        "handoff_answer" => cwd(args).and_then(|c| handoff::answer(&c, args["run"].as_str(), args["answer"].as_str().unwrap_or(""))),
        "batch_stop" => cwd(args).and_then(|c| batch::stop(&c, args["batch"].as_str())),
        "batch_done" => cwd(args).and_then(|c| batch::done(&c, args["batch"].as_str(), args["delete_branches"].as_bool().unwrap_or(false))),
        "handoff_resume" => cwd(args).and_then(|c| handoff::resume(cfg, &c, args["run"].as_str(), args["note"].as_str(),
                                                                   args["model"].as_str().map(String::from))),
        "handoff_done" => cwd(args).and_then(|c| handoff::done(&c, args["run"].as_str(), args["delete_branch"].as_bool().unwrap_or(false))),
        "handoff_add" => cwd(args).and_then(|c| handoff::add(&c, args["run"].as_str(), args["tasks"].as_str().unwrap_or(""))),
        other => Err(anyhow::anyhow!("unknown tool {other}")),
    };
    match r {
        Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
        Err(e) => json!({"content": [{"type": "text", "text": format!("{name} failed: {e:#}")}], "isError": true}),
    }
}

fn handle(cfg: &Arc<Config>, msg: Value) {
    if let Some(reply) = respond(&msg) {
        return send(&reply);
    }
    if msg["method"] != "tools/call" {
        return;
    }
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let cfg = Arc::clone(cfg);
    std::thread::spawn(move || {
        let name = params["name"].as_str().unwrap_or("").to_string();
        let args = params.get("arguments").cloned().unwrap_or(json!({}));
        let token = params["_meta"]["progressToken"].clone();
        let n = AtomicU64::new(0);
        let notify = |message: String| {
            let k = n.fetch_add(1, Ordering::Relaxed) + 1;
            send(&json!({"jsonrpc": "2.0", "method": "notifications/progress",
                         "params": {"progressToken": token, "progress": k, "message": message}}));
        };
        let progress: delegate::Progress = if token.is_null() { None } else { Some(&notify) };
        let result = call_tool(&cfg, &name, &args, progress);
        send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    });
}

pub fn serve(cfg: Config) -> Result<()> {
    let cfg = Arc::new(cfg);
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(batch)) => batch.into_iter().for_each(|m| handle(&cfg, m)),
            Ok(m) => handle(&cfg, m),
            Err(_) => send(&json!({"jsonrpc": "2.0", "id": null,
                                   "error": {"code": -32700, "message": "parse error"}})),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::collections::HashSet;

    // ── helpers ───────────────────────────────────────────────────────────────

    /// Build a Config with known values (avoids from_env which reads real env).
    fn cfg() -> Config {
        Config {
            ollama: "http://localhost:11434".into(),
            model: "ld-coder".into(),
            fast_model: "ld-fast".into(),
            handoff_model: "ld-handoff".into(),
            harness: "pi+think-off".into(),
            max_output: 16000,
            claude: "/usr/local/bin/claude".into(),
            compact: "131072".into(),
            log: None,
        }
    }

    // ── tools() ───────────────────────────────────────────────────────────────

    #[test]
    fn tools_returns_array() {
        let t = tools();
        assert!(t.is_array(), "tools() must return an array");
    }

    #[test]
    fn tools_has_expected_count() {
        let t = tools();
        // Count: local_ask, local_task, local_status, handoff_start, handoff_status,
        // batch_start, batch_status, batch_merge, batch_stop, batch_done, handoff_done, batch_add,
        // handoff_add, handoff_resume
        assert_eq!(t.as_array().unwrap().len(), 16);
    }

    #[test]
    fn tools_each_has_name_and_description() {
        let t = tools();
        for item in t.as_array().unwrap() {
            assert!(item["name"].is_string(), "tool must have name");
            assert!(item["description"].is_string(), "tool must have description");
            assert!(!item["name"].as_str().unwrap().is_empty(), "tool name must not be empty");
            assert!(
                !item["description"].as_str().unwrap().is_empty(),
                "tool description must not be empty"
            );
        }
    }

    #[test]
    fn tools_each_has_object_input_schema() {
        let t = tools();
        for item in t.as_array().unwrap() {
            let schema = &item["inputSchema"];
            assert_eq!(schema["type"].as_str().unwrap(), "object");
            assert!(schema["properties"].is_object());
        }
    }

    #[test]
    fn tools_required_entries_exist_in_properties() {
        let t = tools();
        for item in t.as_array().unwrap() {
            let schema = &item["inputSchema"];
            let props = schema["properties"].as_object().unwrap();
            if let Some(req) = schema["required"].as_array() {
                for name in req {
                    assert!(
                        props.contains_key(name.as_str().unwrap()),
                        "required entry '{}' not found in properties",
                        name.as_str().unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn tools_names_are_unique() {
        let t = tools();
        let names: Vec<&str> = t
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        let unique: HashSet<&str> = names.iter().copied().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "duplicate tool names found"
        );
    }

    #[test]
    fn tools_names_match_call_tool_handlers() {
        // Collect every tool name from tools()
        let t = tools();
        let tool_names: HashSet<&str> = t
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();

        // Collect every name that call_tool handles by reading the match arms.
        // We verify this by checking that for each tool name, calling call_tool
        // does NOT return the "unknown tool" error.
        let c = cfg();
        for name in &tool_names {
            let result = call_tool(&c, name, &json!({}), None);
            // The result must not be an "unknown tool" error
            let text = result["content"][0]["text"].as_str().unwrap_or("");
            assert!(
                !text.contains("unknown tool"),
                "Tool '{}' is not handled by call_tool",
                name
            );
        }
    }

    #[test]
    fn tools_list_contains_expected_names() {
        let t = tools();
        let names: HashSet<&str> = t
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        // Verify all expected tools are present
        assert!(names.contains("local_ask"));
        assert!(names.contains("local_task"));
        assert!(names.contains("local_status"));
        assert!(names.contains("handoff_start"));
        assert!(names.contains("handoff_status"));
        assert!(names.contains("batch_start"));
        assert!(names.contains("batch_add"));
        assert!(names.contains("batch_status"));
        assert!(names.contains("batch_merge"));
        assert!(names.contains("batch_stop"));
        assert!(names.contains("batch_done"));
        assert!(names.contains("handoff_done"));
        assert!(names.contains("handoff_add"));
    }

    #[test]
    fn tools_schema_properties_match_required() {
        let t = tools();
        for item in t.as_array().unwrap() {
            let schema = &item["inputSchema"];
            let props = schema["properties"].as_object().unwrap();
            if let Some(req) = schema["required"].as_array() {
                for name in req {
                    let key = name.as_str().unwrap();
                    assert!(
                        props.contains_key(key),
                        "required: '{}' missing from properties",
                        key
                    );
                    // Also verify the property has a type
                    let prop = &props[key];
                    assert!(prop["type"].is_string(), "property '{}' must have type",
                        key);
                }
            }
        }
    }

    // ── respond() ─────────────────────────────────────────────────────────────

    #[test]
    fn respond_initialize_echoes_protocol_version() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "params": {"protocolVersion": "2025-01-01"},
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(
            reply["result"]["protocolVersion"].as_str().unwrap(),
            "2025-01-01"
        );
    }

    #[test]
    fn respond_initialize_default_protocol_version() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(
            reply["result"]["protocolVersion"].as_str().unwrap(),
            "2025-06-18"
        );
    }

    #[test]
    fn respond_initialize_has_server_info() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert!(reply["result"]["serverInfo"]["name"].is_string());
        assert_eq!(reply["result"]["serverInfo"]["name"].as_str().unwrap(), "local-delegate");
        assert!(reply["result"]["serverInfo"]["version"].is_string());
    }

    #[test]
    fn respond_initialize_has_instructions() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        let instructions = reply["result"]["instructions"].as_str().unwrap();
        assert!(instructions.len() > 10, "instructions should be meaningful");
        assert!(instructions.contains("local model"));
    }

    #[test]
    fn respond_initialize_has_capabilities_tools() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert!(reply["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn respond_tools_list_returns_tools() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/list",
            "id": 2
        });
        let reply = respond(&msg).unwrap();
        assert!(reply["result"]["tools"].is_array());
        assert!(!reply["result"]["tools"].as_array().unwrap().is_empty());
    }

    #[test]
    fn respond_ping_returns_empty_result() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "ping",
            "id": 3
        });
        let reply = respond(&msg).unwrap();
        assert!(reply["result"].is_object());
        assert!(reply["result"].as_object().unwrap().is_empty());
    }

    #[test]
    fn respond_unknown_method_returns_error_32601() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "nonexistent",
            "id": 4
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["error"]["code"].as_i64().unwrap(), -32601);
        assert!(reply["error"]["message"].as_str().unwrap().contains("nonexistent"));
    }

    #[test]
    fn respond_unknown_method_preserves_id() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "unknown_method",
            "id": "my-id"
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["id"].as_str().unwrap(), "my-id");
    }

    #[test]
    fn respond_notification_returns_none() {
        // A message without "id" is a notification — no reply expected
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "notifications/didChangeCapabilities"
        });
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_initialize_without_id_returns_none() {
        // initialize is normally a request, but without id it becomes a notification
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "params": {}
        });
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_tools_call_returns_none() {
        // tools/call is handled asynchronously, not by respond
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "params": {"name": "local_ask", "arguments": {}}
        });
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_string_id_is_echoed() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "ping",
            "id": "string-id-123"
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["id"].as_str().unwrap(), "string-id-123");
    }

    #[test]
    fn respond_number_id_is_echoed() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "ping",
            "id": 42
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["id"].as_i64().unwrap(), 42);
    }

    #[test]
    fn respond_unknown_method_with_string_id() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "some_method",
            "id": "abc"
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["error"]["code"].as_i64().unwrap(), -32601);
        assert_eq!(reply["id"].as_str().unwrap(), "abc");
    }

    #[test]
    fn respond_notification_for_unknown_method_returns_none() {
        // Unknown method without id → notification → None
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "totally_unknown"
        });
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_tools_call_notification_returns_none() {
        // tools/call without id is also None
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/call"
        });
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_initialize_with_string_protocol_version() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "params": {"protocolVersion": "custom-version"},
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["result"]["protocolVersion"].as_str().unwrap(), "custom-version");
    }

    #[test]
    fn respond_empty_params_initialize() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "params": {},
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert!(reply["result"]["serverInfo"]["name"].is_string());
    }

    // ── call_tool() ───────────────────────────────────────────────────────────

    #[test]
    fn call_tool_unknown_name_returns_error() {
        let c = cfg();
        let result = call_tool(&c, "nonexistent_tool", &json!({}), None);
        assert!(result["isError"].as_bool().unwrap_or(false));
        let text = result["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("nonexistent_tool"));
        assert!(text.contains("unknown tool"));
    }

    #[test]
    fn call_tool_unknown_name_has_is_error_true() {
        let c = cfg();
        let result = call_tool(&c, "totally_unknown", &json!({}), None);
        assert!(result["isError"].as_bool().unwrap_or(false));
    }

    #[test]
    fn call_tool_unknown_name_contains_tool_name() {
        let c = cfg();
        let result = call_tool(&c, "my_tool_xyz", &json!({}), None);
        let text = result["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("my_tool_xyz"));
    }

    #[test]
    fn call_tool_handoff_status_non_git_repo_returns_error() {
        let c = cfg();
        let tmp = std::env::temp_dir()
            .join(format!("ldg-mcp-test-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let args = json!({"cwd": tmp.to_str().unwrap()});
        let result = call_tool(&c, "handoff_status", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
        // Should not panic
        let _ = result["content"][0]["text"].as_str().unwrap_or("");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn call_tool_batch_status_non_git_repo_returns_error() {
        let c = cfg();
        let tmp = std::env::temp_dir()
            .join(format!("ldg-mcp-test-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let args = json!({"cwd": tmp.to_str().unwrap()});
        let result = call_tool(&c, "batch_status", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn call_tool_handoff_status_non_git_no_panic() {
        let c = cfg();
        let tmp = std::env::temp_dir()
            .join(format!("ldg-mcp-test-handoff-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let args = json!({"cwd": tmp.to_str().unwrap()});
        // Must not panic
        let result = call_tool(&c, "handoff_status", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn call_tool_batch_status_non_git_no_panic() {
        let c = cfg();
        let tmp = std::env::temp_dir()
            .join(format!("ldg-mcp-test-batch-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let args = json!({"cwd": tmp.to_str().unwrap()});
        let result = call_tool(&c, "batch_status", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn call_tool_handoff_status_missing_cwd_returns_error() {
        let c = cfg();
        let args = json!({});
        let result = call_tool(&c, "handoff_status", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
    }

    #[test]
    fn call_tool_handoff_status_empty_cwd_returns_error() {
        let c = cfg();
        let args = json!({"cwd": ""});
        let result = call_tool(&c, "handoff_status", &args, None);
        // Empty cwd falls back to current_dir which is a real dir but not a git repo
        assert!(result["isError"].as_bool().unwrap_or(false));
    }

    #[test]
    fn call_tool_handoff_add_missing_cwd_returns_error() {
        let c = cfg();
        let args = json!({"tasks": "### [ ] T1: x\nDo a thing."});
        let result = call_tool(&c, "handoff_add", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
    }

    #[test]
    fn call_tool_handoff_add_non_git_repo_returns_error() {
        let c = cfg();
        let tmp = std::env::temp_dir()
            .join(format!("ldg-mcp-test-handoff-add-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let args = json!({"cwd": tmp.to_str().unwrap(), "tasks": "### [ ] T1: x\nDo a thing."});
        let result = call_tool(&c, "handoff_add", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn respond_tools_list_has_expected_tools_count() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/list",
            "id": 10
        });
        let reply = respond(&msg).unwrap();
        let tools_arr = &reply["result"]["tools"];
        assert!(tools_arr.is_array());
        let tools = tools_arr.as_array().unwrap();
        assert_eq!(tools.len(), 16);
    }

    #[test]
    fn respond_initialize_returns_jsonrpc_200() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["jsonrpc"].as_str().unwrap(), "2.0");
    }

    #[test]
    fn respond_tools_list_returns_jsonrpc_200() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/list",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["jsonrpc"].as_str().unwrap(), "2.0");
    }

    #[test]
    fn respond_ping_returns_jsonrpc_200() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "ping",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["jsonrpc"].as_str().unwrap(), "2.0");
    }

    #[test]
    fn respond_unknown_method_has_jsonrpc_200() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "unknown_method",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["jsonrpc"].as_str().unwrap(), "2.0");
    }

    #[test]
    fn respond_unknown_method_message_contains_method_name() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "xyz_abc",
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        assert!(reply["error"]["message"].as_str().unwrap().contains("xyz_abc"));
    }

    #[test]
    fn respond_tools_call_no_id_returns_none() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "params": {}
        });
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_empty_message_defaults_to_none() {
        let msg = json!({});
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_message_without_method_returns_error() {
        // A message with id but no method defaults to "" which triggers the error branch
        let msg = json!({"id": 1});
        let reply = respond(&msg).unwrap();
        assert_eq!(reply["error"]["code"].as_i64().unwrap(), -32601);
    }

    #[test]
    fn respond_message_without_id_and_method_returns_none() {
        // A message with neither id nor method is a notification → None
        let msg = json!({"jsonrpc": "2.0"});
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_tools_call_with_id_returns_none() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": 42,
            "params": {}
        });
        assert!(respond(&msg).is_none());
    }

    #[test]
    fn respond_initialize_protocol_version_empty_string() {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "params": {"protocolVersion": ""},
            "id": 1
        });
        let reply = respond(&msg).unwrap();
        // Empty string is truthy for as_str() so unwrap_or returns ""
        assert_eq!(reply["result"]["protocolVersion"].as_str().unwrap(), "");
    }

    #[test]
    fn call_tool_handoff_status_with_nonexistent_path() {
        let c = cfg();
        let args = json!({"cwd": "/nonexistent/path/that/does/not/exist"});
        let result = call_tool(&c, "handoff_status", &args, None);
        assert!(result["isError"].as_bool().unwrap_or(false));
    }

    #[test]
    fn call_tool_handoff_status_with_valid_cwd_no_run_returns_error() {
        // A valid git repo with no handoff runs
        let tmp = std::env::temp_dir()
            .join(format!("ldg-mcp-test-git-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let g = |a: &[&str]| {
            std::process::Command::new("git")
                .args(a)
                .current_dir(&tmp)
                .output()
                .unwrap();
        };
        g(&["init", "-q"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "init"]);

        let args = json!({"cwd": tmp.to_str().unwrap()});
        let result = call_tool(&cfg(), "handoff_status", &args, None);
        // Should error because no handoff runs exist
        assert!(result["isError"].as_bool().unwrap_or(false));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
