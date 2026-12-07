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
afterwards. Takes from tens of seconds to several minutes. Prefer a clean git tree so changes are easy to review. If other local work holds the GPU, the task waits in a machine-wide queue (progress messages say so); status gpu_busy if it waited longer than gpu_wait_s.",
            "inputSchema": {"type": "object", "properties": {
                "task": {"type": "string", "description": "Complete instructions including acceptance criteria."},
                "cwd": {"type": "string", "description": "Absolute working directory; edits are confined here."},
                "mode": {"type": "string", "enum": ["read", "edit"], "description": "Default 'read'."},
                "allow_commands": {"type": "array", "items": {"type": "string"},
                                   "description": "Shell command prefixes the worker may run."},
                "model": {"type": "string", "description": "'smart' (default), 'fast', or an Ollama tag."},
                "sandbox": {"type": "boolean", "description": "Edit mode only. Default true. false = shell limited to allow_commands, unsandboxed."},
                "harness": {"type": "string", "description": "Worker agent harness spec name[+option...]: claude, pi, opencode, qwen or codex, options think-off, out32k, proxy, guards. Default pi+think-off (claude if pi is missing); non-claude harnesses run under ldg's Seatbelt profile. Leave unset unless comparing."},
                "max_turns": {"type": "integer", "description": "Default 50 (edit) / 30 (read)."},
                "timeout_s": {"type": "integer", "description": "Default 900, max 1800."},
                "system": {"type": "string", "description": "Extra instructions appended to the worker's system prompt."},
                "gpu_wait_s": {"type": "integer", "description": "Max seconds to wait for the machine-wide GPU queue (default 3600)."},
                "verify": {"type": "array", "items": {"type": "string"}, "description": "Commands ldg runs itself in cwd after the worker stops (not sandboxed). The result says whether they passed and quotes their output; status=success then means verified, verify_failed otherwise. Recommended for every edit task. (Other statuses: max_turns, timeout, stuck = stopped by ldg after near-identical commands or the same error repeating without edits, preflight_failed, gpu_busy.)"},
                "tools": {"type": "object", "description": "Tooling you provide to the sandboxed worker (ldg ships none): {\"path\": [dirs put first on PATH, relative to cwd], \"env\": {\"KEY\": \"value\"}, \"writable\": [extra dirs the worker may write]}. Applies to verify commands too. Merged with ~/.config/ldg/tools.json. local_status lists the limits."},
                "retries": {"type": "integer", "description": "With verify: fresh attempts after a failed verification, each given the failure output (default 1, max 3). Only a worker that finished on its own is retried: after max_turns, timeout or stuck the same task would fail the same way. If the worker passed the checks earlier and broke them later, ldg restores that passing state."}
            }, "required": ["task", "cwd"]}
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
            "description": "Queue many INDEPENDENT tasks for the local model at once (e.g. 50 test files to write, \
lint fixes per module, per-endpoint docs). Returns a batch id immediately; a detached runner works through the queue \
and keeps going after this session ends. Each task starts from the same snapshot of the repo (uncommitted work \
included) in an isolated worktree, runs as a sandboxed local_task, is checked with its verify commands, retried once \
with the failure output, and committed on its own branch ldg/b<id>/<task>, so tasks never see each other's edits. \
Track with batch_status; integrate passed tasks with batch_merge. For tasks that build on each other use handoff_start. \
Each task text must be self-contained: the worker sees nothing of this conversation.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Absolute path inside the git repository."},
                "tasks": {"type": "array", "description": "The tasks, run in this order.", "items": {"type": "object", "properties": {
                    "id": {"type": "string", "description": "Short unique id (letters, digits, - _). Default T1, T2, ..."},
                    "task": {"type": "string", "description": "Self-contained instructions and acceptance criteria."},
                    "verify": {"type": "array", "items": {"type": "string"}, "description": "Shell commands that must exit 0 (run in the task's worktree)."},
                    "mode": {"type": "string", "enum": ["edit", "read"], "description": "Default edit. read: answer only, no commit."},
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
        }
    ])
}

fn cwd(a: &Value) -> std::path::PathBuf {
    a["cwd"].as_str().map(Into::into).unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}

fn handoff_start(cfg: &Config, a: &Value) -> Result<String> {
    let plan_text = match (a["plan"].as_str(), a["plan_path"].as_str()) {
        (Some(p), _) => p.to_string(),
        (None, Some(path)) => std::fs::read_to_string(cwd(a).join(path))?,
        _ => anyhow::bail!("give `plan` or `plan_path`"),
    };
    handoff::start(cfg, handoff::StartOpts { plan_text, cwd: &cwd(a), model: a["model"].as_str().map(String::from),
                                             in_place: false, foreground: false })
}

fn handle(cfg: &Arc<Config>, msg: Value) {
    let id = msg.get("id").cloned();
    let method = msg["method"].as_str().unwrap_or("").to_string();
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    match method.as_str() {
        "initialize" => send(&json!({"jsonrpc": "2.0", "id": id, "result": {
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "local-delegate", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "Offload work to a local model to save your own context and tokens. Delegate \
well-specified, verifiable, or bulk-reading work; keep design decisions and subtle debugging yourself. \
Always review what comes back. For many independent tasks use batch_start (one call, tracked with batch_status) \
instead of many local_task calls. The local model can see images: a local_task worker that opens a png/jpg with \
its read tool sees the picture, so visual output can be checked by rendering it (coarse checks; review taste yourself). \
Before your session's context or usage budget runs out, hand the remaining work \
off with handoff_start; when a session starts with unreviewed handoff runs, call handoff_status first."
        }})),
        "tools/list" => send(&json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools()}})),
        "tools/call" => {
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
                let r = match name.as_str() {
                    "local_ask" => delegate::ask(&cfg, &args, progress),
                    "local_task" => {
                        let mut args = args.clone();
                        args["_source"] = "mcp".into();
                        delegate::task(&cfg, &args, progress)
                    }
                    "local_status" => delegate::status(&cfg),
                    "handoff_start" => handoff_start(&cfg, &args),
                    "handoff_status" => handoff::status(&cwd(&args), args["run"].as_str()),
                    "batch_start" => batch::start(&cfg, &args),
                    "batch_status" => batch::status(&cwd(&args), args["batch"].as_str(), args["task"].as_str()),
                    "batch_merge" => batch::merge(&cwd(&args), args["batch"].as_str(),
                        &args["tasks"].as_array().into_iter().flatten().filter_map(|t| t.as_str().map(String::from)).collect::<Vec<_>>()),
                    "batch_stop" => batch::stop(&cwd(&args), args["batch"].as_str()),
                    "batch_done" => batch::done(&cwd(&args), args["batch"].as_str(), args["delete_branches"].as_bool().unwrap_or(false)),
                    "handoff_done" => handoff::done(&cwd(&args), args["run"].as_str(),
                                                    args["delete_branch"].as_bool().unwrap_or(false)),
                    other => Err(anyhow::anyhow!("unknown tool {other}")),
                };
                let result = match r {
                    Ok(text) => json!({"content": [{"type": "text", "text": text}]}),
                    Err(e) => json!({"content": [{"type": "text", "text": format!("{name} failed: {e:#}")}],
                                     "isError": true}),
                };
                send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
            });
        }
        "ping" => send(&json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        m if id.is_some() && !m.starts_with("notifications/") => send(&json!({
            "jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {m}")}
        })),
        _ => {}
    }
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
