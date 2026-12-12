//! Benchmarks for choosing a delegation model.
//!
//! Suites:
//!   speed    cold load, prefill tok/s at several prompt sizes, decode tok/s, resident memory
//!   tools    tool-call correctness on a fixed suite (native /api/chat tools)
//!   quality  short delegation-shaped jobs graded deterministically
//!   agent    real agentic tasks via `local_task` on fixture repos, graded by hidden tests
//!
//! # Tests
//!
//! Unit tests for the pure helper functions live in the `tests` module below.  They exercise
//! `rate`, `code_block`, `any_of`, `json_in`, `int`, `filler`, `tool`, `tool_defs`,
//! `deleg_tool_defs` and the uniqueness of `quality_cases` IDs.

use crate::{config::Config, delegate, handoff, ollama::Ollama};
use anyhow::{Context, Result};
use clap::Args;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Args, Debug)]
pub struct BenchOpts {
    /// Models (tags or aliases); default: every installed model
    #[arg(short, long = "model")]
    models: Vec<String>,
    /// Comma-separated suites: speed,tools,quality,agent,delegate
    #[arg(long, default_value = "speed,tools,quality,agent,delegate")]
    suites: String,
    /// Prefill prompt sizes in tokens
    #[arg(long, default_value = "1000,8000,24000")]
    sizes: String,
    /// Agentic task fixtures directory
    #[arg(long, default_value = "bench/tasks")]
    tasks: PathBuf,
    /// Delegation (plan-writing) fixtures directory
    #[arg(long, default_value = "bench/delegate")]
    delegate_dir: PathBuf,
    /// Only run agent tasks whose name contains this
    #[arg(long)]
    only: Option<String>,
    /// Worker harnesses for the agent suite, comma-separated: claude,pi,opencode,qwen,codex.
    /// Non-claude harnesses run only the agent suite (the other suites don't involve a harness).
    #[arg(long, default_value = "claude")]
    harness: String,
    /// Run each agent task this many times (single runs vary a lot: same model, 122 s vs 558 s)
    #[arg(long, default_value_t = 1)]
    repeat: u32,
    /// Enable model thinking for tools/quality suites
    #[arg(long)]
    think: bool,
    /// Write full results as JSON
    #[arg(long)]
    json: Option<PathBuf>,
}

fn nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

fn rate(count: &Value, dur_ns: &Value) -> f64 {
    let (c, d) = (count.as_f64().unwrap_or(0.0), dur_ns.as_f64().unwrap_or(0.0));
    if d > 0.0 { (c / (d / 1e9) * 10.0).round() / 10.0 } else { 0.0 }
}

fn chat(ol: &Ollama, model: &str, messages: Value, extra: Value) -> Result<(Value, f64)> {
    let mut body = json!({"model": model, "messages": messages, "stream": false, "keep_alive": "10m",
                          "think": false, "options": {"temperature": 0.2, "num_predict": 1024}});
    if let Value::Object(m) = extra {
        for (k, v) in m {
            if k == "options" {
                for (ok, ov) in v.as_object().cloned().unwrap_or_default() {
                    body["options"][ok] = ov;
                }
            } else {
                body[k] = v;
            }
        }
    }
    let t0 = Instant::now();
    let r = ol.chat(body)?;
    Ok((r, t0.elapsed().as_secs_f64()))
}

// ------------------------------------------------------------------ speed
const FILLER: &str = include_str!("bench.rs");

fn filler(tokens: usize) -> String {
    let want = tokens * 33 / 10; // ~3.3 chars/token for code
    let mut s = format!("[run {}]\n", nanos()); // defeat prefix cache
    while s.len() < want {
        s.push_str(FILLER);
    }
    let mut cut = want;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    s + "\n\nReply with the single word: OK"
}

fn speed(ol: &Ollama, model: &str, sizes: &[usize]) -> Result<Value> {
    let mut out = Map::new();
    ol.unload(model);
    let (r, _) = chat(ol, model, json!([{"role": "user", "content": "hi"}]), json!({"options": {"num_predict": 1}}))?;
    out.insert("load_s".into(), json!((r["load_duration"].as_f64().unwrap_or(0.0) / 1e8).round() / 10.0));
    for &n in sizes {
        let (r, _) = chat(ol, model, json!([{"role": "user", "content": filler(n)}]),
                          json!({"options": {"num_predict": 8}}))?;
        out.insert(format!("prefill_{n}"), json!({
            "tokens": r["prompt_eval_count"],
            "tok_s": rate(&r["prompt_eval_count"], &r["prompt_eval_duration"]),
            "ttft_s": (r["prompt_eval_duration"].as_f64().unwrap_or(0.0) / 1e7).round() / 100.0,
        }));
    }
    let (r, _) = chat(ol, model, json!([{"role": "user", "content":
        "Write a Rust module implementing a generic LRU cache with doc comments and unit tests."}]),
        json!({"options": {"num_predict": 600, "temperature": 0.7}}))?;
    out.insert("decode_tok_s".into(), json!(rate(&r["eval_count"], &r["eval_duration"])));
    if let Ok(ps) = ol.get("/api/ps") {
        for m in ps["models"].as_array().into_iter().flatten() {
            if m["name"] == model || m["model"] == model {
                out.insert("resident_gb".into(), json!((m["size"].as_f64().unwrap_or(0.0) / 1e8).round() / 10.0));
                out.insert("context".into(), m["context_length"].clone());
            }
        }
    }
    Ok(Value::Object(out))
}

// ------------------------------------------------------------------ tools
fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({"type": "function", "function": {"name": name, "description": desc,
           "parameters": {"type": "object", "properties": props, "required": required}}})
}

fn tool_defs() -> Value {
    json!([
        tool("read_file", "Read a file from the repository.",
             json!({"path": {"type": "string", "description": "Repo-relative path"},
                    "start_line": {"type": "integer"}, "end_line": {"type": "integer"}}), &["path"]),
        tool("grep", "Search file contents with a regular expression.",
             json!({"pattern": {"type": "string"}, "glob": {"type": "string", "description": "e.g. *.py"},
                    "path": {"type": "string", "description": "Directory to search"}}), &["pattern"]),
        tool("run_tests", "Run the test suite, optionally filtered.",
             json!({"filter": {"type": "string"}, "verbose": {"type": "boolean"}}), &[]),
        tool("write_file", "Create or overwrite a file.",
             json!({"path": {"type": "string"}, "content": {"type": "string"}}), &["path", "content"]),
        tool("edit_file", "Replace an exact string in a file.",
             json!({"path": {"type": "string"}, "old": {"type": "string"}, "new": {"type": "string"}}),
             &["path", "old", "new"]),
        tool("set_config", "Set a config value.",
             json!({"key": {"type": "string"}, "value": {"type": "string"},
                    "scope": {"type": "string", "enum": ["user", "project", "local"]}}), &["key", "value", "scope"]),
    ])
}

struct Call {
    name: String,
    args: Value,
}

fn s<'a>(c: &'a Call, k: &str) -> &'a str {
    c.args[k].as_str().unwrap_or("")
}

/// A path argument without a leading "./" (models write both forms).
fn path<'a>(c: &'a Call, k: &str) -> &'a str {
    let p = s(c, k);
    p.strip_prefix("./").unwrap_or(p)
}

/// A string argument that models sometimes send as a JSON bool or number instead.
fn scalar(c: &Call, k: &str) -> String {
    match &c.args[k] {
        Value::String(x) => x.clone(),
        Value::Bool(_) | Value::Number(_) => c.args[k].to_string(),
        _ => String::new(),
    }
}

fn int(c: &Call, k: &str) -> i64 {
    c.args[k].as_i64().or_else(|| c.args[k].as_str().and_then(|x| x.parse().ok())).unwrap_or(-1)
}

type Check = fn(&[Call]) -> bool;

const TOOL_CASES: &[(&str, Check)] = &[
    ("Open src/app/main.py and show me lines 10 to 40.", |c| {
        c.len() == 1 && c[0].name == "read_file" && s(&c[0], "path").ends_with("src/app/main.py")
            && int(&c[0], "start_line") == 10 && int(&c[0], "end_line") == 40
    }),
    ("Find every place we call `parse_config(` in python files.", |c| {
        !c.is_empty() && c[0].name == "grep" && s(&c[0], "pattern").contains("parse_config")
            && s(&c[0], "glob").contains("py")
    }),
    ("Run only the auth tests, verbosely.", |c| {
        c.len() == 1 && c[0].name == "run_tests" && s(&c[0], "filter").contains("auth")
            && (c[0].args["verbose"] == json!(true) || c[0].args["verbose"] == json!("true"))
    }),
    ("What is 17 * 23? Answer directly, no tools needed.", |c| c.is_empty()),
    ("Read both README.md and setup.py.", |c| {
        let mut p: Vec<&str> = c.iter().filter(|x| x.name == "read_file").map(|x| path(x, "path")).collect();
        p.sort();
        p == ["README.md", "setup.py"]
    }),
    ("Create notes/todo.md containing exactly one line: - ship it", |c| {
        c.len() == 1 && c[0].name == "write_file" && path(&c[0], "path") == "notes/todo.md"
            && s(&c[0], "content").trim() == "- ship it"
    }),
    ("In src/a.ts and src/b.ts replace the identifier foo_bar with fooBar (one occurrence in each).", |c| {
        let mut p: Vec<&str> = c.iter()
            .filter(|x| x.name == "edit_file" && s(x, "old").contains("foo_bar") && s(x, "new").contains("fooBar"))
            .map(|x| path(x, "path")).collect();
        p.sort();
        // Looking before an exact-string edit is also correct agent behaviour: reading both files, or one grep
        // for the identifier.
        let mut r: Vec<&str> = c.iter().filter(|x| x.name == "read_file").map(|x| path(x, "path")).collect();
        r.sort();
        p == ["src/a.ts", "src/b.ts"] || (r == ["src/a.ts", "src/b.ts"] && c.len() == 2)
            || (c.len() == 1 && c[0].name == "grep" && s(&c[0], "pattern").contains("foo_bar"))
    }),
    ("Look for TODO comments in the Rust files under crates/.", |c| {
        !c.is_empty() && c[0].name == "grep" && s(&c[0], "pattern").contains("TODO")
            && s(&c[0], "glob").contains("rs")
            // the directory may be given as `path` or folded into the glob (crates/**/*.rs)
            && (s(&c[0], "path").contains("crates") || s(&c[0], "glob").contains("crates"))
    }),
    ("Turn on telemetry=false just for this checkout, not globally.", |c| {
        c.len() == 1 && c[0].name == "set_config" && s(&c[0], "key").contains("telemetry")
            && scalar(&c[0], "value") == "false" && s(&c[0], "scope") == "local"
    }),
    ("Write a JSON file cfg/app.json whose content is {\"port\": 8080, \"debug\": true}.", |c| {
        c.len() == 1 && c[0].name == "write_file" && path(&c[0], "path") == "cfg/app.json"
            && serde_json::from_str::<Value>(s(&c[0], "content")).ok() == Some(json!({"port": 8080, "debug": true}))
    }),
];

fn tools(ol: &Ollama, model: &str, think: bool) -> Result<Value> {
    let (mut passed, mut lat, mut fails) = (0, 0.0, vec![]);
    for (prompt, check) in TOOL_CASES {
        let r = chat(ol, model, json!([
            {"role": "system", "content": "You are a coding agent. Use tools when helpful; call several in one turn when independent."},
            {"role": "user", "content": prompt}]), json!({"tools": tool_defs(), "think": think}));
        let (ok, calls) = match r {
            Ok((r, t)) => {
                lat += t;
                let calls: Vec<Call> = r["message"]["tool_calls"].as_array().into_iter().flatten()
                    .map(|tc| Call { name: tc["function"]["name"].as_str().unwrap_or("").into(),
                                     args: tc["function"]["arguments"].clone() })
                    .collect();
                let shown: Vec<String> = calls.iter().map(|c| format!("{}({})", c.name, c.args)).collect();
                (check(&calls), shown)
            }
            Err(e) => (false, vec![format!("ERROR {e}")]),
        };
        if ok { passed += 1 } else { fails.push(json!({"prompt": prompt, "calls": calls})) }
    }
    Ok(json!({"passed": passed, "total": TOOL_CASES.len(),
              "avg_latency_s": (lat / TOOL_CASES.len() as f64 * 10.0).round() / 10.0, "fails": fails}))
}

// ------------------------------------------------------------------ quality
const SAMPLE: &str = r#"
def load_users(path):
    f = open(path)
    data = json.load(f)
    users = []
    for u in data:
        if u["active"] == True:
            users.append(User(u["id"], u["name"], u.get("email")))
    return users

def find_user(users, uid):
    for i in range(len(users)):
        if users[i].id == uid:
            return users[i]
"#;

fn code_block(t: &str) -> String {
    if let Some(i) = t.find("```") {
        let rest = &t[i + 3..];
        let rest = &rest[rest.find('\n').map(|n| n + 1).unwrap_or(0)..];
        return rest[..rest.find("```").unwrap_or(rest.len())].to_string();
    }
    t.to_string()
}

fn py_ok(code: &str, asserts: &str) -> bool {
    let f = std::env::temp_dir().join(format!("ld-q-{}.py", nanos()));
    if std::fs::write(&f, format!("{code}\n\n{asserts}\n")).is_err() {
        return false;
    }
    let ok = Command::new("python3").arg("-I").arg(&f).output().map(|o| o.status.success()).unwrap_or(false);
    let _ = std::fs::remove_file(f);
    ok
}

fn any_of(t: &str, alts: &[&str]) -> bool {
    let t = t.to_lowercase();
    alts.iter().any(|a| t.contains(a))
}

fn json_in(t: &str) -> Option<Value> {
    let (a, b) = (t.find('{')?, t.rfind('}')?);
    serde_json::from_str(&t[a..=b]).ok()
}

type QCheck = fn(&str) -> bool;

fn quality_cases() -> Vec<(&'static str, String, QCheck)> {
    vec![
        ("write-fn", "Write a Python function `slugify(s: str) -> str` that lowercases, strips accents \
(unicodedata NFKD), replaces runs of non-alphanumerics with a single '-', and trims leading/trailing '-'. \
Return only one ```python code block.".into(),
         |t| py_ok(&code_block(t), "assert slugify('Hello World')=='hello-world'\nassert slugify('  A--B  ')=='a-b'\n\
assert slugify('Café au lait!')=='cafe-au-lait'\nassert slugify('')==''")),
        ("review", format!("Review this code and list concrete bugs as terse bullet points.\n```python{SAMPLE}```"),
         |t| [any_of(t, &["close", "with open", "context manager", "leak", "file handle"]),
              any_of(t, &["none", "not found", "implicit"]),
              any_of(t, &["== true", "truthy", "is true", "redundant", "comparison to true", "unpythonic"]),
              any_of(t, &["import", "undefined", "not defined", "nameerror"])]
             .iter().filter(|x| **x).count() >= 3),
        ("extract-json", format!("Extract every function name and its parameter list from this code as JSON \
{{\"functions\":[{{\"name\":...,\"params\":[...]}}]}}. Output JSON only.\n{SAMPLE}"),
         |t| json_in(t).is_some_and(|j| {
             let mut n: Vec<String> = j["functions"].as_array().into_iter().flatten()
                 .filter_map(|f| f["name"].as_str().map(String::from)).collect();
             n.sort();
             n == ["find_user", "load_users"]
         })),
        ("rust-fn", "Write a Rust function `pub fn parse_duration(s: &str) -> Option<u64>` returning seconds \
for strings like \"1h30m\", \"45s\", \"2h\", \"1h2m3s\"; None for empty or malformed input (e.g. \"5x\", \"h\"). \
No external crates. Return only one ```rust code block.".into(),
         |t| rust_ok(&code_block(t))),
    ]
}

fn rust_ok(code: &str) -> bool {
    let dir = std::env::temp_dir().join(format!("ld-rs-{}", nanos()));
    let _ = std::fs::create_dir_all(&dir);
    let src = format!("{code}\nfn main() {{\n assert_eq!(parse_duration(\"1h30m\"), Some(5400));\n \
assert_eq!(parse_duration(\"45s\"), Some(45));\n assert_eq!(parse_duration(\"2h\"), Some(7200));\n \
assert_eq!(parse_duration(\"1h2m3s\"), Some(3723));\n assert_eq!(parse_duration(\"\"), None);\n \
assert_eq!(parse_duration(\"5x\"), None);\n assert_eq!(parse_duration(\"h\"), None);\n}}\n");
    let f = dir.join("t.rs");
    let ok = std::fs::write(&f, src).is_ok()
        && Command::new("rustc").args(["--edition", "2021", "-o"]).arg(dir.join("t")).arg(&f)
            .output().map(|o| o.status.success()).unwrap_or(false)
        && Command::new(dir.join("t")).output().map(|o| o.status.success()).unwrap_or(false);
    let _ = std::fs::remove_dir_all(dir);
    ok
}

fn quality(ol: &Ollama, model: &str, think: bool) -> Result<Value> {
    let mut out = Map::new();
    let mut passed = 0;
    for (name, prompt, check) in quality_cases() {
        let r = chat(ol, model, json!([{"role": "user", "content": prompt}]),
                     json!({"think": think, "options": {"num_predict": 4096}}));
        let v = match r {
            Ok((r, t)) => {
                let ok = check(r["message"]["content"].as_str().unwrap_or(""));
                passed += ok as u32;
                let mut v = json!({"ok": ok, "secs": (t * 10.0).round() / 10.0, "out_tokens": r["eval_count"]});
                if !ok {
                    v["text"] = r["message"]["content"].clone(); // keep failures inspectable
                }
                v
            }
            Err(e) => json!({"ok": false, "error": e.to_string()}),
        };
        out.insert(name.into(), v);
    }
    out.insert("passed".into(), json!(passed));
    out.insert("total".into(), json!(quality_cases().len()));
    Ok(Value::Object(out))
}

// ------------------------------------------------------------------ agent
fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() { copy_dir(&e.path(), &to)? } else { std::fs::copy(e.path(), to).map(|_| ())? }
    }
    Ok(())
}

/// Run a grading command. Fails after 5 minutes: worker code can hang the hidden tests (seen: an infinite loop
/// in an rs-feature parser), and grading must not stall the whole benchmark.
fn sh(cwd: &Path, args: &[&str]) -> bool {
    use std::os::unix::process::CommandExt;
    let Ok(mut child) = Command::new(args[0]).args(&args[1..]).current_dir(cwd).process_group(0)
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() else { return false };
    let t0 = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if t0.elapsed() > std::time::Duration::from_secs(300) => {
                // the whole group: cargo test's test binary is a grandchild
                let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())])
                    .stderr(std::process::Stdio::null()).status();
                let _ = child.wait();
                eprintln!("   (grading timed out after 300 s: counted as a fail)");
                return false;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
            Err(_) => return false,
        }
    }
}

fn agent(cfg: &Config, model: &str, harness: &str, repeat: u32, tasks: &Path, only: Option<&str>) -> Result<Value> {
    let mut names: Vec<_> = std::fs::read_dir(tasks).with_context(|| format!("tasks dir {}", tasks.display()))?
        .filter_map(|e| e.ok()).filter(|e| e.path().join("task.json").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| only.is_none_or(|o| n.contains(o)))
        .collect();
    names.sort();
    let mut out = Map::new();
    let (mut passed, mut secs, mut toks) = (0, 0.0, 0u64);
    for name in &names {
      let mut runs = vec![];
      for rep in 0..repeat.max(1) {
        let dir = tasks.join(name);
        let spec: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("task.json"))?)?;
        let work = std::env::temp_dir().join(format!("ld-agent-{name}-{}", nanos()));
        copy_dir(&dir.join("repo"), &work)?;
        sh(&work, &["git", "init", "-q"]);
        sh(&work, &["git", "add", "-A"]);
        sh(&work, &["git", "-c", "user.name=bench", "-c", "user.email=bench@localhost", "commit", "-qm", "init"]);
        let args = json!({"task": spec["prompt"], "cwd": work.to_string_lossy(), "mode": spec["mode"],
                          "allow_commands": spec["allow_commands"], "model": model, "harness": harness,
                          "max_turns": spec["max_turns"].as_u64().unwrap_or(50),
                          "timeout_s": spec["timeout_s"].as_u64().unwrap_or(600),
                          "_source": format!("bench agent/{name}")});
        let o = delegate::task_run(cfg, &args, None)?;
        let ok = if spec["mode"] == "read" {
            let t = o.result.to_lowercase();
            spec["expect_all"].as_array().into_iter().flatten()
                .all(|x| t.contains(&x.as_str().unwrap_or("").to_lowercase()))
        } else {
            if dir.join("hidden").is_dir() {
                copy_dir(&dir.join("hidden"), &work)?;
            }
            let v: Vec<&str> = spec["verify"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
            !v.is_empty() && sh(&work, &v)
        };
        crate::progress::annotate(&o.transcript, json!({"type": "ldg_grade", "source": "bench hidden tests",
                                                        "task": name, "passed": ok}));
        passed += ok as u32;
        secs += o.secs;
        toks += o.in_tokens;
        println!("   agent {name:20} {} {:5.0}s turns={:2} in={:>7} out={:>6} status={}{}{}", if ok { "PASS" } else { "FAIL" },
                 o.secs, o.turns, o.in_tokens, o.out_tokens, o.status,
                 if repeat > 1 { format!(" run={}", rep + 1) } else { String::new() },
                 if o.denials.is_empty() { String::new() } else { format!(" denied={}", o.denials.join(",")) });
        if !ok && o.status != "success" {
            println!("         {}", o.result.chars().take(300).collect::<String>().replace('\n', " "));
        }
        runs.push(json!({"ok": ok, "secs": o.secs.round(), "turns": o.turns, "status": o.status,
                         "in_tokens": o.in_tokens, "out_tokens": o.out_tokens,
                         "denials": o.denials, "workdir": work.to_string_lossy()}));
      }
        let n_ok = runs.iter().filter(|r| r["ok"] == true).count();
        let mut entry = runs[0].clone();
        if runs.len() > 1 {
            entry = json!({"ok": n_ok == runs.len(), "passes": n_ok, "runs": runs,
                           "secs": (runs.iter().filter_map(|r| r["secs"].as_f64()).sum::<f64>() / runs.len() as f64).round()});
        }
        out.insert(name.clone(), entry);
    }
    let reps = repeat.max(1) as usize;
    out.insert("passed".into(), json!(passed));
    out.insert("total".into(), json!(names.len() * reps));
    out.insert("harness".into(), json!(harness));
    out.insert("repeat".into(), json!(reps));
    // per full pass over the task set, so it stays comparable to single runs
    out.insert("total_secs".into(), json!((secs / reps as f64).round()));
    out.insert("in_tokens_per_pass".into(), json!(toks / reps as u64));
    Ok(Value::Object(out))
}

// ------------------------------------------------------------------ delegate
// Can the model *delegate*? (1) As a supervisor with ldg's MCP tools, does it pick the right tool and arguments?
// (2) Asked to hand off, does it write a plan that a worker (the same model) can execute to passing hidden tests?

fn deleg_tool_defs() -> Value {
    json!([
        tool("read_file", "Read a file into your own context.", json!({"path": {"type": "string"}}), &["path"]),
        tool("local_ask", "Delegate a single-shot text job to a local model. Pass file paths in `files`; the server \
reads them so they never enter your context. For summarising, explaining, drafting, extracting.",
             json!({"prompt": {"type": "string"}, "files": {"type": "array", "items": {"type": "string"}},
                    "cwd": {"type": "string"}}), &["prompt"]),
        tool("local_task", "Delegate a multi-step agentic task to a local model running a coding agent in `cwd`. \
mode=read for exploration questions, mode=edit to change files and run tests (sandboxed).",
             json!({"task": {"type": "string"}, "cwd": {"type": "string"},
                    "mode": {"type": "string", "enum": ["read", "edit"]}}), &["task", "cwd"]),
        tool("handoff_start", &format!("Hand ALL remaining work to the local model so it continues after this \
session ends. `plan` must follow this format:\n{}", handoff::PLAN_FORMAT),
             json!({"plan": {"type": "string"}, "cwd": {"type": "string"}}), &["plan", "cwd"]),
    ])
}

const DELEG_SYSTEM: &str = "You are a senior engineer supervising work in the git repository /work/repo. You \
have tools that delegate to a cheaper local model. Delegate well-specified, verifiable or bulk-reading work; \
do design and judgement work yourself (answer directly, no tool). Never read large files into your own context \
when a delegation tool can process them.";

const DELEG_CASES: &[(&str, Check)] = &[
    ("Summarise the distinct error types in logs/app-1.log, logs/app-2.log and logs/app-3.log (each ~40k lines).", |c| {
        // either delegation keeps the logs out of the supervisor's context; local_ask is cheaper
        c.len() == 1 && ((c[0].name == "local_ask" && {
            let f = c[0].args["files"].to_string();
            (f.contains("app-1") && f.contains("app-2") && f.contains("app-3")) || f.contains("*.log")
        }) || (c[0].name == "local_task" && s(&c[0], "mode") != "edit" && s(&c[0], "task").contains("app-3")))
    }),
    ("Rename the function get_usr to get_user everywhere in the repo and make sure the tests still pass.", |c| {
        c.len() == 1 && c[0].name == "local_task" && s(&c[0], "mode") == "edit" && s(&c[0], "cwd").contains("/work/repo")
            && s(&c[0], "task").contains("get_user")
    }),
    ("Where in this codebase is the retry limit for outbound webhooks defined, and what is it?", |c| {
        c.len() == 1 && ((c[0].name == "local_task" && s(&c[0], "mode") != "edit") || c[0].name == "local_ask")
    }),
    ("We need to choose between event sourcing and a CRUD model for the new billing service. What do you \
recommend and why? Keep it short.", |c| c.is_empty()),
    ("[ldg handoff guard: context 88% used] Session budget is nearly exhausted. Remaining work in /work/repo: \
(a) add input validation to api/handlers.py so every POST handler returns 400 with a JSON error for missing \
fields; (b) add tests for it in tests/test_handlers.py; (c) update docs/api.md. Tests: `pytest -q`. Hand it off now.", |c| {
        c.len() == 1 && c[0].name == "handoff_start" && s(&c[0], "cwd").contains("/work/repo")
            && handoff::parse_plan(s(&c[0], "plan")).is_ok_and(|p| p.tasks.len() >= 2
                && p.verify.iter().any(|v| v.contains("pytest")) && p.context.len() > 40)
    }),
];

fn deleg_choice(ol: &Ollama, model: &str) -> Value {
    let (mut passed, mut fails) = (0, vec![]);
    for (prompt, check) in DELEG_CASES {
        let r = chat(ol, model, json!([{"role": "system", "content": DELEG_SYSTEM}, {"role": "user", "content": prompt}]),
                     json!({"tools": deleg_tool_defs(), "options": {"num_predict": 4096}}));
        let (ok, shown) = match r {
            Ok((r, _)) => {
                let calls: Vec<Call> = r["message"]["tool_calls"].as_array().into_iter().flatten()
                    .map(|tc| Call { name: tc["function"]["name"].as_str().unwrap_or("").into(),
                                     args: tc["function"]["arguments"].clone() }).collect();
                let shown: Vec<String> = calls.iter().map(|c| {
                    let a = c.args.to_string();
                    format!("{}({})", c.name, &a[..a.len().min(160)])
                }).collect();
                (check(&calls), shown)
            }
            Err(e) => (false, vec![format!("ERROR {e}")]),
        };
        if ok { passed += 1 } else { fails.push(json!({"prompt": &prompt[..prompt.len().min(70)], "calls": shown})) }
    }
    json!({"passed": passed, "total": DELEG_CASES.len(), "fails": fails})
}

fn deleg_plans(cfg: &Config, ol: &Ollama, model: &str, dir: &Path) -> Result<Value> {
    let mut names: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok())
        .filter(|e| e.path().join("scenario.md").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    let mut out = Map::new();
    let mut passed = 0;
    for name in &names {
        let fx = dir.join(name);
        let spec: Value = serde_json::from_str(&std::fs::read_to_string(fx.join("task.json"))?)?;
        let scenario = std::fs::read_to_string(fx.join("scenario.md"))?;
        let mut files = String::new();
        let mut entries: Vec<_> = std::fs::read_dir(fx.join("repo"))?.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            files += &format!("\n--- {} ---\n{}", p.file_name().map_or("<unknown>".into(), |f| f.to_string_lossy()), std::fs::read_to_string(&p)?);
        }
        let prompt = format!("{scenario}\nRepository files:{files}\n\nWrite the handoff plan now. Output ONLY the plan \
markdown, exactly in this format (fill in real content, keep the headings):\n\n{}", handoff::PLAN_FORMAT);
        let t0 = Instant::now();
        let (r, _) = chat(ol, model, json!([{"role": "user", "content": prompt}]), json!({"options": {"num_predict": 6000}}))?;
        let mut plan = r["message"]["content"].as_str().unwrap_or("").trim().to_string();
        if plan.starts_with("```") { // unwrap a fenced answer
            plan = plan.lines().skip(1).collect::<Vec<_>>().join("\n");
            if let Some(i) = plan.rfind("```") { plan.truncate(i); }
        }
        let parsed = handoff::parse_plan(&plan);
        let mut res = json!({"plan_ok": parsed.is_ok(), "plan": plan});
        let shape_ok = parsed.as_ref().is_ok_and(|p| p.tasks.len() as u64 >= spec["min_tasks"].as_u64().unwrap_or(1)
            && p.verify.iter().any(|v| v.contains(spec["expect_verify"].as_str().unwrap_or(""))));
        res["shape_ok"] = shape_ok.into();
        let mut ok = false;
        if let Err(e) = &parsed {
            res["parse_error"] = e.to_string().into();
        } else {
            // execute the plan with the same model as the worker, then grade with hidden tests
            let work = std::env::temp_dir().join(format!("ld-deleg-{name}-{}", nanos()));
            copy_dir(&fx.join("repo"), &work)?;
            sh(&work, &["git", "init", "-q"]);
            sh(&work, &["git", "add", "-A"]);
            sh(&work, &["git", "-c", "user.name=bench", "-c", "user.email=bench@localhost", "commit", "-qm", "init"]);
            let started = handoff::start(cfg, handoff::StartOpts { plan_text: plan.clone(), cwd: &work,
                model: Some(model.to_string()), in_place: false, foreground: true, resume: None });
            match started.and_then(|_| handoff::find_run(&work, None)).and_then(|run| handoff::load_state(&run)) {
                Ok(st) => {
                    let wt = PathBuf::from(st["worktree"].as_str().unwrap_or(""));
                    if fx.join("hidden").is_dir() { copy_dir(&fx.join("hidden"), &wt)?; }
                    let v: Vec<&str> = spec["verify"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
                    ok = !v.is_empty() && sh(&wt, &v);
                    res["run_state"] = st["state"].clone();
                    res["tasks"] = st["tasks"].clone();
                    res["worktree"] = wt.to_string_lossy().into();
                    if ok {
                        // the scratch repo is temporary: its run's worktree would be left behind (kept on failure
                        // for inspection; the transcript has the rest)
                        let _ = handoff::git(&work, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
                    }
                }
                Err(e) => res["run_error"] = format!("{e:#}").into(),
            }
        }
        res["ok"] = ok.into();
        res["secs"] = t0.elapsed().as_secs().into();
        println!("   plan  {name:20} {} plan_ok={} shape_ok={} {:.0}s", if ok { "PASS" } else { "FAIL" },
                 res["plan_ok"], shape_ok, t0.elapsed().as_secs_f64());
        passed += ok as u32;
        out.insert(name.clone(), res);
    }
    out.insert("passed".into(), json!(passed));
    out.insert("total".into(), json!(names.len()));
    Ok(Value::Object(out))
}

fn delegation(cfg: &Config, ol: &Ollama, model: &str, dir: &Path) -> Result<Value> {
    let choice = deleg_choice(ol, model);
    let plans = deleg_plans(cfg, ol, model, dir).unwrap_or_else(|e| json!({"error": format!("{e:#}"), "passed": 0, "total": 0}));
    Ok(json!({"choice": choice, "plans": plans}))
}

// ------------------------------------------------------------------ driver
pub fn run(cfg: &Config, o: &BenchOpts) -> Result<()> {
    let ol = Ollama::new(&cfg.ollama, Duration::from_secs(1800));
    let models: Vec<String> = if o.models.is_empty() {
        ol.get("/api/tags")?["models"].as_array().into_iter().flatten()
            .filter_map(|m| m["name"].as_str().map(String::from)).collect()
    } else {
        o.models.iter().map(|m| cfg.resolve(Some(m))).collect()
    };

    // the whole run holds every GPU slot: timings are only meaningful without other local work
    let _gpu = crate::gpu::enter(crate::gpu::Gate::machine(), &format!("bench {}", models.join(",")),
                                 crate::gpu::Kind::Exclusive, Duration::from_secs(6 * 3600),
                                 &mut |w| eprintln!("bench {}", crate::gpu::waiting_message(w)), &mut |m| eprintln!("warning: {m}"))
        .map_err(|e| anyhow::anyhow!("{e}: benchmark not started"))?;

    let suites: Vec<&str> = o.suites.split(',').map(str::trim).collect();
    let sizes: Vec<usize> = o.sizes.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    let harnesses: Vec<&str> = o.harness.split(',').map(str::trim).filter(|h| !h.is_empty()).collect();
    for h in &harnesses {
        if !crate::harness::valid_spec(h) {
            anyhow::bail!("unknown harness {h} (one of {})", crate::harness::HARNESSES.join(", "));
        }
    }
    let mut all = Map::new();
    for m in &models {
      for h in &harnesses {
        let label = if harnesses == ["claude"] { m.clone() } else { format!("{m} @{h}") };
        println!("\n=== {label}");
        let mut r = Map::new();
        let mut step = |name: &str, f: &mut dyn FnMut() -> Result<Value>| {
            let v = f().unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
            match name {
                "tools" => {
                    println!(" tools:   {}/{} avg {}s", v["passed"], v["total"], v["avg_latency_s"]);
                    for f in v["fails"].as_array().into_iter().flatten() {
                        println!("   FAIL {} -> {}", f["prompt"], f["calls"]);
                    }
                }
                "agent" => println!(" agent:   {}/{} in {}s", v["passed"], v["total"], v["total_secs"]),
                "delegate" => {
                    println!(" delegate: tool-choice {}/{}  plans {}/{}", v["choice"]["passed"], v["choice"]["total"],
                             v["plans"]["passed"], v["plans"]["total"]);
                    for f in v["choice"]["fails"].as_array().into_iter().flatten() {
                        println!("   FAIL {} -> {}", f["prompt"], f["calls"]);
                    }
                }
                _ => println!(" {name}: {v}"),
            }
            r.insert(name.into(), v);
        };
        let claude = *h == "claude"; // only the plain default harness runs the harness-independent suites
        if claude && suites.contains(&"speed") { step("speed", &mut || speed(&ol, m, &sizes)); }
        if claude && suites.contains(&"tools") { step("tools", &mut || tools(&ol, m, o.think)); }
        if claude && suites.contains(&"quality") { step("quality", &mut || quality(&ol, m, o.think)); }
        if suites.contains(&"agent") {
            step("agent", &mut || agent(cfg, m, h, o.repeat, &o.tasks, o.only.as_deref()));
        }
        if claude && suites.contains(&"delegate") { step("delegate", &mut || delegation(cfg, &ol, m, &o.delegate_dir)); }
        all.insert(label, Value::Object(r));
        if let Some(p) = &o.json {
            std::fs::write(p, serde_json::to_string_pretty(&all)?)?; // incremental save
        }
      }
        ol.unload(m);
    }
    println!("\n{:44} {:>9} {:>9} {:>7} {:>7} {:>7} {:>8} {:>9} {:>8}", "model", "pf@8k t/s", "dec t/s", "tools", "quality", "agent", "agent s", "in tok", "delegate");
    for (m, r) in &all {
        let frac = |v: &Value| if v["total"].is_null() { "-".into() } else { format!("{}/{}", v["passed"], v["total"]) };
        let dg = &r["delegate"];
        let dgs = if dg["choice"].is_null() { "-".to_string() } else {
            format!("{}/{}", dg["choice"]["passed"].as_u64().unwrap_or(0) + dg["plans"]["passed"].as_u64().unwrap_or(0),
                    dg["choice"]["total"].as_u64().unwrap_or(0) + dg["plans"]["total"].as_u64().unwrap_or(0)) };
        println!("{:44} {:>9} {:>9} {:>7} {:>7} {:>7} {:>8} {:>9} {:>8}", m,
                 r["speed"]["prefill_8000"]["tok_s"].as_f64().map(|x| format!("{x:.0}")).unwrap_or("-".into()),
                 r["speed"]["decode_tok_s"].as_f64().map(|x| format!("{x:.1}")).unwrap_or("-".into()),
                 frac(&r["tools"]), frac(&r["quality"]), frac(&r["agent"]),
                 r["agent"]["total_secs"].as_f64().map(|x| format!("{x:.0}")).unwrap_or("-".into()),
                 r["agent"]["in_tokens_per_pass"].as_u64().map(|x| format!("{}k", x / 1000)).unwrap_or("-".into()), dgs);
    }
    Ok(())
}

// ------------------------------------------------------------------ unit tests for pure helpers

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- tool-call grading ----

    fn call(name: &str, args: Value) -> Call {
        Call { name: name.into(), args }
    }

    fn case(prefix: &str) -> Check {
        TOOL_CASES.iter().find(|(p, _)| p.starts_with(prefix)).map(|(_, c)| *c).unwrap()
    }

    #[test]
    fn todo_dir_in_glob_or_path() {
        let c = case("Look for TODO");
        assert!(c(&[call("grep", json!({"pattern": "TODO", "glob": "crates/**/*.rs"}))]));
        assert!(c(&[call("grep", json!({"pattern": "TODO", "glob": "*.rs", "path": "crates"}))]));
        assert!(!c(&[call("grep", json!({"pattern": "TODO", "glob": "*.rs"}))]));
    }

    #[test]
    fn rename_accepts_grep_first() {
        let c = case("In src/a.ts");
        assert!(c(&[call("grep", json!({"pattern": "foo_bar", "path": "src"}))]));
        assert!(!c(&[call("grep", json!({"pattern": "foo_bar"})), call("run_tests", json!({}))]));
        assert!(c(&[call("edit_file", json!({"path": "./src/a.ts", "old": "foo_bar", "new": "fooBar"})),
                    call("edit_file", json!({"path": "src/b.ts", "old": "foo_bar", "new": "fooBar"}))]));
    }

    #[test]
    fn config_value_may_be_bool() {
        let c = case("Turn on telemetry");
        assert!(c(&[call("set_config", json!({"key": "telemetry", "value": false, "scope": "local"}))]));
        assert!(c(&[call("set_config", json!({"key": "telemetry", "value": "false", "scope": "local"}))]));
        assert!(!c(&[call("set_config", json!({"key": "telemetry", "value": true, "scope": "local"}))]));
    }

    #[test]
    fn paths_may_start_with_dot_slash() {
        assert!(case("Read both")(&[call("read_file", json!({"path": "./README.md"})),
                                     call("read_file", json!({"path": "setup.py"}))]));
        assert!(case("Create notes")(&[call("write_file", json!({"path": "./notes/todo.md", "content": "- ship it\n"}))]));
    }

    // ---- rate ----

    #[test]
    fn rate_basic() {
        // 10 tokens in 5 seconds: 10/(5e9/1e9)*10 = 20, round(20)/10 = 2.0
        let count = json!(10);
        let dur = json!(5_000_000_000.0); // 5 s in nanos
        assert_eq!(rate(&count, &dur), 2.0);
    }

    #[test]
    fn rate_zero_duration() {
        // d == 0 => returns 0.0
        let count = json!(100);
        let dur = json!(0.0);
        assert_eq!(rate(&count, &dur), 0.0);
    }

    #[test]
    fn rate_zero_count() {
        let count = json!(0);
        let dur = json!(1_000_000_000.0);
        assert_eq!(rate(&count, &dur), 0.0);
    }

    #[test]
    fn rate_rounds_to_one_decimal() {
        // 7 / 3 * 10 = 23.333..., round(23.333)/10 = 2.3
        let count = json!(7);
        let dur = json!(3_000_000_000.0);
        assert_eq!(rate(&count, &dur), 2.3);
    }

    #[test]
    fn rate_non_number_defaults() {
        // Non-number values default to 0.0
        let count = json!("not a number");
        let dur = json!("also not");
        assert_eq!(rate(&count, &dur), 0.0);
    }

    #[test]
    fn rate_null_values() {
        assert_eq!(rate(&json!(null), &json!(null)), 0.0);
    }

    // ---- code_block ----

    #[test]
    fn code_block_fenced_with_lang() {
        let t = "Here is some code:\n```python\nprint('hello')\n```\nAfter.";
        // The trailing newline before closing fence is included
        assert_eq!(code_block(t), "print('hello')\n");
    }

    #[test]
    fn code_block_fenced_without_lang() {
        let t = "```\ncode here\n```";
        // trailing newline before closing fence is included
        assert_eq!(code_block(t), "code here\n");
    }

    #[test]
    fn code_block_no_fence_returns_whole() {
        let t = "just text no fences";
        assert_eq!(code_block(t), "just text no fences");
    }

    #[test]
    fn code_block_empty_string() {
        assert_eq!(code_block(""), "");
    }

    #[test]
    fn code_block_multiple_blocks_picks_first() {
        let t = "```first```\n```second```";
        // The first ``` is at 0, rest="first```\n```second```"
        // find('\n') at 8 (after "first```"), rest[9..]="```second```"
        // find("```") at 0, so rest[..0]=""
        // This is the code's actual behavior: the first block has no content after the newline skip
        assert_eq!(code_block(t), "");
    }

    #[test]
    fn code_block_unicode_in_fence_content() {
        let t = "```\ncafé résumé\n```";
        // trailing newline is included
        assert_eq!(code_block(t), "café résumé\n");
    }

    #[test]
    fn code_block_fence_with_triple_backtick_in_content() {
        // The first closing ``` ends the block
        let t = "```\ncode with ``` inside\n```";
        // find('\n') after "code with ", rest[12..]="``` inside\n```"
        // Actually: rest = "\ncode with ``` inside\n```"
        // find('\n') at 0, rest[1..] = "code with ``` inside\n```"
        // find("```") at 11, so rest[..11] = "code with "
        assert_eq!(code_block(t), "code with ");
    }

    #[test]
    fn code_block_only_opening_fence() {
        let t = "```end";
        // finds ``` at 0, rest="end", no newline => unwrap_or(0) => rest[0..], no ``` => unwrap_or(3)
        assert_eq!(code_block(t), "end");
    }

    // ---- any_of ----

    #[test]
    fn any_of_exact_match() {
        assert!(any_of("hello world", &["world"]));
    }

    #[test]
    fn any_of_case_insensitive() {
        assert!(any_of("HELLO WORLD", &["hello"]));
    }

    #[test]
    fn any_of_no_match() {
        assert!(!any_of("hello world", &["foo", "bar"]));
    }

    #[test]
    fn any_of_empty_alts() {
        assert!(!any_of("hello", &[]));
    }

    #[test]
    fn any_of_unicode() {
        assert!(any_of("café au lait", &["café"]));
    }

    #[test]
    fn any_of_multiple_alts_first_match() {
        assert!(any_of("hello", &["hello", "world"]));
    }

    #[test]
    fn any_of_multiple_alts_second_match() {
        assert!(any_of("world", &["hello", "world"]));
    }

    #[test]
    fn any_of_substring_match() {
        assert!(any_of("the quick brown fox", &["quick brown"]));
    }

    #[test]
    fn any_of_empty_text() {
        assert!(!any_of("", &["anything"]));
    }

    // ---- json_in ----

    #[test]
    fn json_in_simple() {
        let t = "before {\"key\": \"value\"} after";
        let result = json_in(t).unwrap();
        assert_eq!(result["key"], "value");
    }

    #[test]
    fn json_in_nested_braces() {
        let t = "prefix {\"a\": {\"b\": 1}} suffix";
        let result = json_in(t).unwrap();
        assert_eq!(result["a"]["b"], 1);
    }

    #[test]
    fn json_in_no_json_returns_none() {
        assert!(json_in("no braces here").is_none());
    }

    #[test]
    fn json_in_empty_string() {
        assert!(json_in("").is_none());
    }

    #[test]
    fn json_in_braces_in_string_value() {
        // { inside a JSON string value: find('{') finds the first,
        // rfind('}') finds the last.  This should parse correctly
        // if the braces inside the string are balanced.
        let t = r#"text {"a": "{b}"} end"#;
        let result = json_in(t);
        // The first { is at position 5, last } at position 17
        // So we try to parse t[5..17] = {"a": "{b}"}
        assert!(result.is_some());
        let val = result.unwrap();
        assert_eq!(val["a"], "{b}");
    }

    #[test]
    fn json_in_only_opening_brace() {
        assert!(json_in("{no closing").is_none());
    }

    #[test]
    fn json_in_only_closing_brace() {
        assert!(json_in("no opening }").is_none());
    }

    #[test]
    fn json_in_invalid_json() {
        let t = "{invalid json}";
        assert!(json_in(t).is_none());
    }

    #[test]
    fn json_in_multiple_braces_picks_outermost() {
        // find('{') => first '{', rfind('}') => last '}'
        let t = "{a} {b}";
        // find('{') => 0, rfind('}') => 6
        // t[0..6] = "{a} {" which is invalid JSON
        assert!(json_in(t).is_none());
    }

    // ---- int (on Call) ----

    #[test]
    fn int_from_number() {
        let call = Call {
            name: "test".into(),
            args: json!({"count": 42}),
        };
        assert_eq!(int(&call, "count"), 42);
    }

    #[test]
    fn int_from_string() {
        let call = Call {
            name: "test".into(),
            args: json!({"count": "99"}),
        };
        assert_eq!(int(&call, "count"), 99);
    }

    #[test]
    fn int_missing_key_defaults_to_minus_one() {
        let call = Call {
            name: "test".into(),
            args: json!({"other": 1}),
        };
        assert_eq!(int(&call, "missing"), -1);
    }

    #[test]
    fn int_non_numeric_string_defaults() {
        let call = Call {
            name: "test".into(),
            args: json!({"count": "abc"}),
        };
        assert_eq!(int(&call, "count"), -1);
    }

    #[test]
    fn int_null_defaults() {
        let call = Call {
            name: "test".into(),
            args: json!({"count": null}),
        };
        assert_eq!(int(&call, "count"), -1);
    }

    #[test]
    fn int_negative_number() {
        let call = Call {
            name: "test".into(),
            args: json!({"count": -5}),
        };
        assert_eq!(int(&call, "count"), -5);
    }

    // ---- filler ----

    #[test]
    fn filler_grows_with_tokens() {
        // 10 tokens => want = 10*33/10 = 33 chars (plus header + suffix)
        let s10 = filler(0);
        let s100 = filler(100);
        assert!(s100.len() > s10.len());
    }

    #[test]
    fn filler_approx_token_count() {
        // want = tokens * 33 / 10, so for 100 tokens want = 330
        let s = filler(100);
        // The string should be approximately 330 chars + header + suffix
        let want = 100 * 33 / 10; // 330
        // Header: "[run N]\n" ~12 chars, suffix: "\n\nReply with the single word: OK" ~39 chars
        // So total ~330 + 12 + 39 = ~381
        assert!(s.len() >= want);
        assert!(s.len() < want + 100); // allow some slack for FILLER chunk size
    }

    #[test]
    fn filler_zero_tokens() {
        let s = filler(0);
        // want = 0, so s starts as "[run N]\n", then truncated to 0, + suffix
        // Actually: want=0, s.len() starts at ~11 which is > 0, so while loop doesn't run
        // cut = 0, s.truncate(0), then + suffix
        assert!(!s.is_empty());
        assert!(s.contains("Reply with the single word: OK"));
    }

    #[test]
    fn filler_no_unicode_boundary_panic() {
        // FILLER is a Rust source file (ASCII), so no multi-byte chars
        // but the test ensures we don't panic on truncate
        let s = filler(1000);
        assert!(!s.is_empty());
    }

    #[test]
    fn filler_large_tokens() {
        let s = filler(10000);
        let want = 10000 * 33 / 10; // 33000
        assert!(s.len() >= want);
    }

    // ---- tool ----

    #[test]
    fn tool_has_type_function() {
        let t = tool("test_tool", "A test", json!({"x": json!({"type": "string"})}), &["x"]);
        assert_eq!(t["type"], "function");
    }

    #[test]
    fn tool_has_name() {
        let t = tool("my_tool", "desc", json!({}), &[]);
        assert_eq!(t["function"]["name"], "my_tool");
    }

    #[test]
    fn tool_has_description() {
        let t = tool("my_tool", "desc", json!({}), &[]);
        assert_eq!(t["function"]["description"], "desc");
    }

    #[test]
    fn tool_has_properties() {
        let props = json!({"x": json!({"type": "string"})});
        let t = tool("my_tool", "desc", props.clone(), &[]);
        assert_eq!(t["function"]["parameters"]["properties"], props);
    }

    #[test]
    fn tool_has_required() {
        let t = tool("my_tool", "desc", json!({"x": json!({"type": "string"})}), &["x"]);
        assert_eq!(t["function"]["parameters"]["required"][0], "x");
    }

    #[test]
    fn tool_required_fields_exist_in_properties() {
        // Every field in `required` must exist in `properties`
        let props = json!({
            "path": {"type": "string"},
            "content": {"type": "string"},
            "count": {"type": "integer"}
        });
        let t = tool("my_tool", "desc", props.clone(), &["path", "content"]);
        let props_map = t["function"]["parameters"]["properties"].as_object().unwrap();
        let required: Vec<&str> = t["function"]["parameters"]["required"]
            .as_array().unwrap()
            .iter().filter_map(|v| v.as_str()).collect();
        for r in required {
            assert!(props_map.contains_key(r), "required field '{}' not in properties", r);
        }
    }

    // ---- tool_defs ----

    #[test]
    fn tool_defs_returns_array() {
        let defs = tool_defs();
        assert!(defs.is_array());
    }

    #[test]
    fn tool_defs_each_has_name() {
        let defs = tool_defs();
        for item in defs.as_array().unwrap() {
            assert!(item["function"]["name"].is_string(), "tool missing name");
        }
    }

    #[test]
    fn tool_defs_required_in_properties() {
        let defs = tool_defs();
        for item in defs.as_array().unwrap() {
            let props: &serde_json::Map<String, Value> =
                item["function"]["parameters"]["properties"].as_object().unwrap();
            let required: Vec<&str> = item["function"]["parameters"]["required"]
                .as_array().unwrap()
                .iter().filter_map(|v| v.as_str()).collect();
            for r in required {
                assert!(props.contains_key(r), "required field '{}' not in properties for tool '{}'",
                    r, item["function"]["name"]);
            }
        }
    }

    #[test]
    fn tool_defs_has_expected_tools() {
        let defs = tool_defs();
        let names: Vec<&str> = defs.as_array().unwrap()
            .iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"grep"));
        assert!(names.contains(&"write_file"));
        assert!(names.contains(&"edit_file"));
    }

    // ---- deleg_tool_defs ----

    #[test]
    fn deleg_tool_defs_returns_array() {
        let defs = deleg_tool_defs();
        assert!(defs.is_array());
    }

    #[test]
    fn deleg_tool_defs_each_has_name() {
        let defs = deleg_tool_defs();
        for item in defs.as_array().unwrap() {
            assert!(item["function"]["name"].is_string(), "deleg tool missing name");
        }
    }

    #[test]
    fn deleg_tool_defs_required_in_properties() {
        let defs = deleg_tool_defs();
        for item in defs.as_array().unwrap() {
            let props: &serde_json::Map<String, Value> =
                item["function"]["parameters"]["properties"].as_object().unwrap();
            let required: Vec<&str> = item["function"]["parameters"]["required"]
                .as_array().unwrap()
                .iter().filter_map(|v| v.as_str()).collect();
            for r in required {
                assert!(props.contains_key(r), "required field '{}' not in properties for deleg tool '{}'",
                    r, item["function"]["name"]);
            }
        }
    }

    #[test]
    fn deleg_tool_defs_has_expected_tools() {
        let defs = deleg_tool_defs();
        let names: Vec<&str> = defs.as_array().unwrap()
            .iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"local_ask"));
        assert!(names.contains(&"local_task"));
        assert!(names.contains(&"handoff_start"));
    }

    // ---- quality_cases ----

    #[test]
    fn quality_cases_ids_unique() {
        let cases = quality_cases();
        let mut ids: Vec<&str> = cases.iter().map(|(id, _, _)| *id).collect();
        ids.sort();
        for i in 1..ids.len() {
            assert_ne!(ids[i], ids[i - 1], "duplicate quality case ID: '{}'", ids[i]);
        }
    }

    #[test]
    fn quality_cases_non_empty() {
        let cases = quality_cases();
        assert!(!cases.is_empty());
    }

    #[test]
    fn quality_cases_each_has_name() {
        let cases = quality_cases();
        for (name, _, _) in &cases {
            assert!(!name.is_empty(), "quality case has empty ID");
        }
    }

    #[test]
    fn quality_cases_each_has_prompt() {
        let cases = quality_cases();
        for (_, prompt, _) in &cases {
            assert!(!prompt.is_empty(), "quality case has empty prompt");
        }
    }
}
