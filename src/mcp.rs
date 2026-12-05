//! MCP server (JSON-RPC 2.0 over stdio, newline-delimited).
use crate::{config::Config, delegate};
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
reasoning: verify anything you act on.",
            "inputSchema": {"type": "object", "properties": {
                "prompt": {"type": "string", "description": "The instruction. Be specific about output format and length."},
                "files": {"type": "array", "items": {"type": "string"},
                          "description": "Paths, globs (src/**/*.rs) or line ranges (path:10-80), relative to cwd."},
                "cwd": {"type": "string", "description": "Base directory for relative paths (absolute)."},
                "system": {"type": "string", "description": "Override the system prompt."},
                "model": {"type": "string", "description": "'smart' (default), 'fast', or an Ollama tag."},
                "think": {"type": "boolean", "description": "Enable reasoning (slower; better for tricky asks)."},
                "json": {"type": "boolean", "description": "Constrain the output to valid JSON."},
                "max_tokens": {"type": "integer", "description": "Default 4096."},
                "temperature": {"type": "number", "description": "Default 0.3."}
            }, "required": ["prompt"]}
        },
        {
            "name": "local_task",
            "description": "Delegate a multi-step agentic task to an isolated headless Claude Code session powered by a \
LOCAL model. It can Read/Grep/Glob inside `cwd`. With mode='edit' it can also edit files there and run any \
shell command inside an OS sandbox (writes confined to cwd, no network: pre-fetch dependencies). In read mode \
it may run only the command prefixes listed in allow_commands. Returns its final \
report plus git status/diffstat of what changed. Use for well-specified, verifiable work: codebase exploration \
questions, mechanical refactors, writing tests until they pass, fixing lint/type errors, applying a pattern \
across files. Give a crisp task with acceptance criteria and a verification command; review the diff \
afterwards. Takes from tens of seconds to several minutes. Prefer a clean git tree so changes are easy to review.",
            "inputSchema": {"type": "object", "properties": {
                "task": {"type": "string", "description": "Complete instructions including acceptance criteria."},
                "cwd": {"type": "string", "description": "Absolute working directory; edits are confined here."},
                "mode": {"type": "string", "enum": ["read", "edit"], "description": "Default 'read'."},
                "allow_commands": {"type": "array", "items": {"type": "string"},
                                   "description": "Shell command prefixes the worker may run."},
                "model": {"type": "string", "description": "'smart' (default), 'fast', or an Ollama tag."},
                "sandbox": {"type": "boolean", "description": "Edit mode only. Default true. false = shell limited to allow_commands, unsandboxed."},
                "max_turns": {"type": "integer", "description": "Default 50 (edit) / 30 (read)."},
                "timeout_s": {"type": "integer", "description": "Default 900, max 1800."},
                "system": {"type": "string", "description": "Extra instructions appended to the worker's system prompt."}
            }, "required": ["task", "cwd"]}
        },
        {
            "name": "local_status",
            "description": "Show local models available for delegation, which one is loaded, and the configured aliases.",
            "inputSchema": {"type": "object", "properties": {}}
        }
    ])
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
Always review what comes back."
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
                    "local_task" => delegate::task(&cfg, &args, progress),
                    "local_status" => delegate::status(&cfg),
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
