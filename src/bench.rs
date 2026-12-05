//! Benchmarks for choosing a delegation model.
//!
//! Suites:
//!   speed    cold load, prefill tok/s at several prompt sizes, decode tok/s, resident memory
//!   tools    tool-call correctness on a fixed suite (native /api/chat tools)
//!   quality  short delegation-shaped jobs graded deterministically
//!   agent    real agentic tasks via `local_task` on fixture repos, graded by hidden tests
use crate::{config::Config, delegate, ollama::Ollama};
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
    /// Comma-separated suites: speed,tools,quality,agent
    #[arg(long, default_value = "speed,tools,quality,agent")]
    suites: String,
    /// Prefill prompt sizes in tokens
    #[arg(long, default_value = "1000,8000,24000")]
    sizes: String,
    /// Agentic task fixtures directory
    #[arg(long, default_value = "bench/tasks")]
    tasks: PathBuf,
    /// Only run agent tasks whose name contains this
    #[arg(long)]
    only: Option<String>,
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
        let mut p: Vec<&str> = c.iter().filter(|x| x.name == "read_file").map(|x| s(x, "path")).collect();
        p.sort();
        p == ["README.md", "setup.py"]
    }),
    ("Create notes/todo.md containing exactly one line: - ship it", |c| {
        c.len() == 1 && c[0].name == "write_file" && s(&c[0], "path") == "notes/todo.md"
            && s(&c[0], "content").trim() == "- ship it"
    }),
    ("In src/a.ts and src/b.ts replace the identifier foo_bar with fooBar (one occurrence in each).", |c| {
        let mut p: Vec<&str> = c.iter()
            .filter(|x| x.name == "edit_file" && s(x, "old").contains("foo_bar") && s(x, "new").contains("fooBar"))
            .map(|x| s(x, "path")).collect();
        p.sort();
        // Reading both files first (to see context before an exact-string edit) is also correct agent behaviour.
        let mut r: Vec<&str> = c.iter().filter(|x| x.name == "read_file").map(|x| s(x, "path")).collect();
        r.sort();
        p == ["src/a.ts", "src/b.ts"] || (r == ["src/a.ts", "src/b.ts"] && c.len() == 2)
    }),
    ("Look for TODO comments in the Rust files under crates/.", |c| {
        !c.is_empty() && c[0].name == "grep" && s(&c[0], "pattern").contains("TODO")
            && s(&c[0], "glob").contains("rs") && s(&c[0], "path").contains("crates")
    }),
    ("Turn on telemetry=false just for this checkout, not globally.", |c| {
        c.len() == 1 && c[0].name == "set_config" && s(&c[0], "key").contains("telemetry")
            && s(&c[0], "value") == "false" && s(&c[0], "scope") == "local"
    }),
    ("Write a JSON file cfg/app.json whose content is {\"port\": 8080, \"debug\": true}.", |c| {
        c.len() == 1 && c[0].name == "write_file" && s(&c[0], "path") == "cfg/app.json"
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
              any_of(t, &["import json", "not imported", "undefined", "not defined", "nameerror", "missing import"])]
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

fn sh(cwd: &Path, args: &[&str]) -> bool {
    Command::new(args[0]).args(&args[1..]).current_dir(cwd).output().map(|o| o.status.success()).unwrap_or(false)
}

fn agent(cfg: &Config, model: &str, tasks: &Path, only: Option<&str>) -> Result<Value> {
    let mut names: Vec<_> = std::fs::read_dir(tasks).with_context(|| format!("tasks dir {}", tasks.display()))?
        .filter_map(|e| e.ok()).filter(|e| e.path().join("task.json").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| only.is_none_or(|o| n.contains(o)))
        .collect();
    names.sort();
    let mut out = Map::new();
    let (mut passed, mut secs) = (0, 0.0);
    for name in &names {
        let dir = tasks.join(name);
        let spec: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("task.json"))?)?;
        let work = std::env::temp_dir().join(format!("ld-agent-{name}-{}", nanos()));
        copy_dir(&dir.join("repo"), &work)?;
        sh(&work, &["git", "init", "-q"]);
        sh(&work, &["git", "add", "-A"]);
        sh(&work, &["git", "-c", "user.name=bench", "-c", "user.email=bench@localhost", "commit", "-qm", "init"]);
        let args = json!({"task": spec["prompt"], "cwd": work.to_string_lossy(), "mode": spec["mode"],
                          "allow_commands": spec["allow_commands"], "model": model,
                          "max_turns": spec["max_turns"].as_u64().unwrap_or(50),
                          "timeout_s": spec["timeout_s"].as_u64().unwrap_or(600)});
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
        passed += ok as u32;
        secs += o.secs;
        println!("   agent {name:20} {} {:5.0}s turns={:2} status={}{}", if ok { "PASS" } else { "FAIL" },
                 o.secs, o.turns, o.status,
                 if o.denials.is_empty() { String::new() } else { format!(" denied={}", o.denials.join(",")) });
        out.insert(name.clone(), json!({"ok": ok, "secs": o.secs.round(), "turns": o.turns, "status": o.status,
                                        "in_tokens": o.in_tokens, "out_tokens": o.out_tokens,
                                        "denials": o.denials, "workdir": work.to_string_lossy()}));
    }
    out.insert("passed".into(), json!(passed));
    out.insert("total".into(), json!(names.len()));
    out.insert("total_secs".into(), json!(secs.round()));
    Ok(Value::Object(out))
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
    let suites: Vec<&str> = o.suites.split(',').map(str::trim).collect();
    let sizes: Vec<usize> = o.sizes.split(',').filter_map(|x| x.trim().parse().ok()).collect();
    let mut all = Map::new();
    for m in &models {
        println!("\n=== {m}");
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
                _ => println!(" {name}: {v}"),
            }
            r.insert(name.into(), v);
        };
        if suites.contains(&"speed") { step("speed", &mut || speed(&ol, m, &sizes)); }
        if suites.contains(&"tools") { step("tools", &mut || tools(&ol, m, o.think)); }
        if suites.contains(&"quality") { step("quality", &mut || quality(&ol, m, o.think)); }
        if suites.contains(&"agent") { step("agent", &mut || agent(cfg, m, &o.tasks, o.only.as_deref())); }
        ol.unload(m);
        all.insert(m.clone(), Value::Object(r));
        if let Some(p) = &o.json {
            std::fs::write(p, serde_json::to_string_pretty(&all)?)?; // incremental save
        }
    }
    println!("\n{:44} {:>9} {:>9} {:>7} {:>7} {:>7} {:>8}", "model", "pf@8k t/s", "dec t/s", "tools", "quality", "agent", "agent s");
    for (m, r) in &all {
        let frac = |v: &Value| if v["total"].is_null() { "-".into() } else { format!("{}/{}", v["passed"], v["total"]) };
        println!("{:44} {:>9} {:>9} {:>7} {:>7} {:>7} {:>8}", m,
                 r["speed"]["prefill_8000"]["tok_s"].as_f64().map(|x| format!("{x:.0}")).unwrap_or("-".into()),
                 r["speed"]["decode_tok_s"].as_f64().map(|x| format!("{x:.1}")).unwrap_or("-".into()),
                 frac(&r["tools"]), frac(&r["quality"]), frac(&r["agent"]),
                 r["agent"]["total_secs"].as_f64().map(|x| format!("{x:.0}")).unwrap_or("-".into()));
    }
    Ok(())
}
