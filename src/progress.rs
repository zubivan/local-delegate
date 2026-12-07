//! Live progress of a running `local_task`: the worker's event stream (pi `--mode json`, Claude Code
//! `--output-format stream-json`) is parsed as it arrives into
//!   * a one-line summary for MCP progress notifications ("1m12s · turn 7 · bash: cargo test -q · …"),
//!   * a per-task log `~/.local/state/ldg/tasks/<id>.log` (one line per step: `tail -f` it),
//!   * a status file `<id>.json`, which `ldg status` / `local_status` read to list running tasks.
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// ldg's state directory, `~/.local/state/ldg`. Tests get a private one (crate::test_dir's area), so they never
/// add task logs or transcripts to the user's.
pub fn state_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join("ldg-tests").join(std::process::id().to_string()).join("state");
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg")
}

pub fn tasks_dir() -> PathBuf {
    state_dir().join("tasks")
}

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn fmt_secs(s: u64) -> String {
    if s >= 60 { format!("{}m{:02}s", s / 60, s % 60) } else { format!("{s}s") }
}

fn kilo(n: u64) -> String {
    if n >= 1000 { format!("{}k", (n + 500) / 1000) } else { n.to_string() }
}

#[derive(Default)]
struct State {
    turns: u64,
    action: String,
    steps: u64,
    in_tokens: u64,
    /// part of in_tokens served from the prompt cache (re-sent context, not re-processed)
    cached: u64,
    out_tokens: u64,
    edited: BTreeSet<String>,
    msg_ids: BTreeSet<String>,
    errors: u64,
    version: u64,
    /// last tool calls: (signature, was a file edit), for stuck detection
    recent: std::collections::VecDeque<(String, bool)>,
    /// tool errors: (step number, first error line)
    recent_errors: Vec<(u64, String)>,
    last_edit_step: u64,
    stuck: Option<String>,
    /// worktree snapshots (turn, git tree), taken when the worker runs a command after editing (crate::checkpoint)
    checkpoints: Vec<(u64, String)>,
    edited_since_checkpoint: bool,
}

const STUCK_WINDOW: usize = 10;
const STUCK_SAME_CALLS: usize = 8;
const STUCK_ERR_WINDOW: u64 = 8;
const STUCK_SAME_ERRORS: usize = 4;

/// A command's identity for "the same thing again": the first 24 characters after any `cd X && `, whitespace
/// collapsed, plus the numbers in the command; inline-code runs (`node -e`, `python3 -c`) are one command
/// whatever their code. The numbers and a read's offset/limit are part of it so that paging through a file
/// (`read f` at another offset, `sed -n '100,200p' f`) counts as progress, not repetition.
fn signature(name: &str, args: &Value) -> String {
    match name {
        "bash" | "Bash" => {
            let c = args["command"].as_str().unwrap_or("");
            let c = match c.find(" && ") { Some(i) if c.starts_with("cd ") => &c[i + 4..], _ => c };
            let words: Vec<&str> = c.split_whitespace().collect();
            // inline-code experiments (`node -e "..."`, `python3 -c "..."`) count as one command whatever the code
            if let [prog, flag, ..] = words[..]
                && crate::toolchains::inline_interpreters().as_slice().contains(&prog)
                && matches!(flag, "-e" | "-c" | "--eval" | "-p")
            {
                return format!("bash {prog} {flag}");
            }
            let nums: Vec<&str> = c.split(|ch: char| !ch.is_ascii_digit()).filter(|n| !n.is_empty()).collect();
            let head = words.join(" ").chars().take(24).collect::<String>();
            if nums.is_empty() { format!("bash {head}") } else { format!("bash {head} #{}", nums.join(",")) }
        }
        _ => {
            let path = args["path"].as_str().or(args["file_path"].as_str()).unwrap_or("");
            let range = ["offset", "limit"].iter().filter_map(|k| args[*k].as_u64()).map(|n| n.to_string())
                .collect::<Vec<_>>().join(",");
            if range.is_empty() { format!("{name} {path}") } else { format!("{name} {path} @{range}") }
        }
    }
}

/// The file a shell command writes, if its first line is a file write: `cat > f <<EOF`, `echo x >> f`, `tee f`,
/// `sed -i`/`perl -i` on f. Workers often write and edit files through the shell; stuck detection must count those
/// as edits (a worker that writes files with `cat > … <<EOF` and `sed -i` would otherwise be stopped as stuck).
/// Redirections inside quotes, to /dev/null and of fds (`2>&1`) don't count.
fn shell_write_target(cmd: &str) -> Option<String> {
    let line = cmd.lines().next().unwrap_or("");
    let line = match line.find(" && ") { Some(i) if line.starts_with("cd ") => &line[i + 4..], _ => line };
    let words: Vec<&str> = line.split_whitespace().collect();
    if let [prog, flag, ..] = words[..]
        && crate::toolchains::inline_interpreters().as_slice().contains(&prog)
        && matches!(flag, "-e" | "-c" | "--eval" | "-p")
    {
        return None; // inline code: its `>` are comparisons
    }
    let last_arg = |ws: &[&str]| ws.iter().rev().find(|w| !w.starts_with('-') && !w.starts_with('<')).map(|w| w.to_string());
    for (i, w) in words.iter().enumerate() {
        let in_place = matches!(*w, "sed" | "perl") && words.get(i + 1).is_some_and(|f| f.starts_with("-i") || f.starts_with("-pi"));
        if in_place || *w == "tee" {
            let end = words[i..].iter().position(|x| matches!(*x, "|" | "&&" | ";")).map_or(words.len(), |p| i + p);
            return last_arg(&words[i + 1..end]).filter(|p| !p.starts_with('\'') && !p.starts_with('"'));
        }
    }
    // an unquoted `>`/`>>` that is not an fd redirection
    let (mut quote, mut prev) = (None::<char>, ' ');
    let chars: Vec<char> = line.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '>') if !prev.is_ascii_digit() && prev != '>' && chars.get(i + 1) != Some(&'&') => {
                let rest: String = chars[i + 1..].iter().collect();
                let word = rest.trim_start_matches('>').split_whitespace().next()?;
                // `> 'out.txt'` writes out.txt: the shell removes the quotes
                let target = word.trim_matches(['\'', '"']).to_string();
                if !target.is_empty() && target != "/dev/null" && !word.starts_with('&') {
                    return Some(target);
                }
            }
            _ => {}
        }
        prev = c;
    }
    None
}

pub struct Tracker {
    pub log_path: PathBuf,
    status_path: PathBuf,
    stuck_logged: std::sync::atomic::AtomicBool,
    harness: String,
    cwd: PathBuf,
    t0: Instant,
    meta: Value,
    st: Mutex<State>,
    log: Mutex<Option<std::fs::File>>,
    pub transcript_path: PathBuf,
    transcript: Mutex<Option<std::fs::File>>,
    /// Some(excludes file, if any) when snapshots are on: setup `"checkpoint": true` (handoff and batch tasks)
    checkpoint: Option<Option<PathBuf>>,
}

impl Tracker {
    /// `setup`: what the worker was given besides the task (guidance, mode, limits, source), for the transcript.
    pub fn new(harness: &str, model: &str, cwd: &Path, task: &str, setup: Value) -> Tracker {
        let source = setup["source"].clone();
        let checkpoint = (setup["checkpoint"] == true)
            .then(|| setup["checkpoint_excludes"].as_str().map(PathBuf::from));
        let dir = tasks_dir();
        let _ = std::fs::create_dir_all(&dir);
        prune(&dir, 200);
        let tdir = transcripts_dir();
        let _ = std::fs::create_dir_all(&tdir);
        prune_transcripts(&tdir, TRANSCRIPT_BYTES);
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let id = format!("{ts}-{}", std::process::id());
        let transcript_path = tdir.join(format!("{id}.jsonl"));
        let mut transcript = std::fs::OpenOptions::new().create(true).append(true).open(&transcript_path).ok();
        if let Some(f) = transcript.as_mut() {
            let mut head = json!({"type": "ldg_task", "id": id, "started": now_unix(), "harness": harness,
                                  "model": model, "cwd": cwd.to_string_lossy(), "task": task});
            if let Value::Object(m) = setup {
                for (k, v) in m {
                    head[k] = v;
                }
            }
            let _ = writeln!(f, "{head}");
        }
        let log_path = dir.join(format!("{id}.log"));
        let first = task.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let task_short: String = first.chars().take(160).collect();
        let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path).ok();
        let t = Tracker {
            status_path: dir.join(format!("{id}.json")),
            stuck_logged: Default::default(),
            log_path,
            harness: harness.into(),
            cwd: cwd.into(),
            t0: Instant::now(),
            meta: json!({"id": id, "pid": std::process::id(), "harness": harness, "model": model,
                         "cwd": cwd.to_string_lossy(), "task": task_short, "started": now_unix(),
                         "source": source}),
            st: Mutex::new(State::default()),
            log: Mutex::new(log),
            transcript_path,
            transcript: Mutex::new(transcript),
            checkpoint,
        };
        t.write_log(&format!("start {harness}:{model} in {}\n        task: {task_short}", cwd.display()));
        t.write_status("running", None);
        t
    }

    fn el(&self) -> u64 {
        self.t0.elapsed().as_secs()
    }

    fn write_log(&self, line: &str) {
        if let Some(f) = self.log.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let s = self.el();
            let _ = writeln!(f, "[{:02}:{:02}] {line}", s / 60, s % 60);
        }
    }

    fn write_status(&self, state: &str, extra: Option<Value>) {
        let mut v = self.meta.clone();
        v["state"] = state.into();
        v["status"] = "running".into(); // always present; `finish` overwrites it with the outcome
        v["updated"] = now_unix().into();
        v["summary"] = self.summary().into();
        v["log"] = self.log_path.to_string_lossy().into();
        if let Some(Value::Object(m)) = extra {
            for (k, x) in m {
                v[k] = x;
            }
        }
        let tmp = self.status_path.with_extension("json.tmp");
        if std::fs::write(&tmp, v.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.status_path);
        }
    }

    /// Changes whenever something new happened (to decide whether a progress message is worth sending).
    pub fn version(&self) -> u64 {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).version
    }

    pub fn summary(&self) -> String {
        let s = self.st.lock().unwrap_or_else(|e| e.into_inner());
        let mut parts = vec![fmt_secs(self.el())];
        if s.turns > 0 {
            parts.push(format!("turn {}", s.turns));
        }
        if !s.action.is_empty() {
            parts.push(s.action.clone());
        }
        if !s.edited.is_empty() {
            let names: Vec<&str> = s.edited.iter().map(|p| p.rsplit('/').next().unwrap_or(p)).take(3).collect();
            let more = if s.edited.len() > 3 { format!(" +{}", s.edited.len() - 3) } else { String::new() };
            parts.push(format!("edited {}{more}", names.join(", ")));
        }
        if s.errors > 0 {
            parts.push(format!("{} failed tool call{}", s.errors, if s.errors == 1 { "" } else { "s" }));
        }
        if s.in_tokens + s.out_tokens > 0 {
            parts.push(if s.cached > 0 {
                format!("{} tok in (+{} cached) / {} out", kilo(s.in_tokens.saturating_sub(s.cached)), kilo(s.cached),
                        kilo(s.out_tokens))
            } else {
                format!("{} tok in / {} out", kilo(s.in_tokens), kilo(s.out_tokens))
            });
        }
        parts.join(" · ")
    }

    fn rel(&self, p: &str) -> String {
        let cwd = self.cwd.to_string_lossy();
        p.strip_prefix(&format!("{cwd}/")).unwrap_or(p).to_string()
    }

    fn describe(&self, name: &str, a: &Value) -> (String, Option<String>) {
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        let path = |k: &str| self.rel(&s(k));
        let cut = |x: String, n: usize| {
            let line = x.lines().next().unwrap_or("").to_string();
            if line.chars().count() > n { format!("{}…", line.chars().take(n).collect::<String>()) } else { line }
        };
        match name.to_lowercase().as_str() {
            "bash" => {
                // workers often prefix `cd <task dir> && `; drop it and show paths relative to the task dir
                let written = shell_write_target(&s("command")).map(|p| self.rel(&p));
                let mut c = s("command").lines().next().unwrap_or("").trim().to_string();
                if c.starts_with("cd ") && let Some(i) = c.find("&& ") {
                    c = c[i + 3..].to_string();
                }
                let cwd = self.cwd.to_string_lossy();
                c = c.replace(&format!("{cwd}/"), "").replace(cwd.as_ref(), ".");
                (format!("bash: {}", cut(c, 90)), written)
            }
            "read" => (format!("read {}", path(if a["path"].is_string() { "path" } else { "file_path" })), None),
            "edit" | "multiedit" | "write" => {
                let p = path(if a["path"].is_string() { "path" } else { "file_path" });
                (format!("{} {p}", name.to_lowercase()), Some(p))
            }
            "grep" => (format!("grep {}", cut(s("pattern"), 50)), None),
            "find" | "glob" => (format!("find {}", cut(s("pattern"), 50)), None),
            "ls" => (format!("ls {}", path("path")), None),
            other => (other.to_string(), None),
        }
    }

    fn step(&self, name: &str, args: &Value) {
        let (desc, edited) = self.describe(name, args);
        // a command after edits is the worker testing them: snapshot the files as they are now
        if let Some(ex) = &self.checkpoint {
            let take = name.eq_ignore_ascii_case("bash") && self.st.lock().unwrap_or_else(|e| e.into_inner()).edited_since_checkpoint;
            if let Some(tree) = take.then(|| crate::checkpoint::capture(&self.cwd, ex.as_deref())).flatten() {
                let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
                let turn = s.turns;
                s.checkpoints.push((turn, tree));
                s.edited_since_checkpoint = false;
            }
        }
        {
            let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
            s.steps += 1;
            s.action = desc.clone();
            let is_edit = edited.is_some();
            s.edited_since_checkpoint |= is_edit;
            if let Some(p) = edited {
                s.edited.insert(p);
                s.last_edit_step = s.steps;
            }
            s.version += 1;
            s.recent.push_back((signature(name, args), is_edit));
            if s.recent.len() > STUCK_WINDOW {
                s.recent.pop_front();
            }
            if s.stuck.is_none() && s.recent.len() == STUCK_WINDOW && !s.recent.iter().any(|r| r.1)
                && let Some((sig, _)) = s.recent.back()
            {
                let n = s.recent.iter().filter(|r| &r.0 == sig).count();
                if n >= STUCK_SAME_CALLS {
                    s.stuck = Some(format!("{n} of the last {STUCK_WINDOW} tool calls were near-identical (`{}…`) \
with no file edits", sig.trim_start_matches("bash ")));
                }
            }
        }
        self.write_log(&format!("  {desc}"));
        self.log_stuck();
    }

    /// Log a failed tool call with the first meaningful line of its output (e.g. "error: unable to update
    /// registry `crates-io`"), so an environment problem shows in the step log, not only to the worker.
    fn tool_error(&self, content: &Value) {
        let text = match content {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n"),
            _ => String::new(),
        };
        // `grep`, `diff`, `test` and friends exit 1 with no output to say "no": an answer, not a failed call
        let t = text.trim();
        if t.starts_with("(no output)") && t.ends_with("exited with code 1") && t.lines().count() <= 3 {
            self.write_log("    · no output, exit 1 (no match)");
            return;
        }
        let line = text.lines().map(str::trim).find(|l| l.to_lowercase().contains("error"))
            .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or("");
        let line: String = line.chars().take(160).collect();
        self.write_log(&format!("    ✗ {line}"));
        {
            let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
            s.errors += 1;
            s.version += 1;
            let step = s.steps;
            s.recent_errors.push((step, line.clone()));
            // the same error again and again, with no file edited since it first appeared: no progress possible
            let since = step.saturating_sub(STUCK_ERR_WINDOW);
            let same: Vec<u64> = s.recent_errors.iter().filter(|(st, l)| *st > since && *l == line).map(|e| e.0).collect();
            if s.stuck.is_none() && same.len() >= STUCK_SAME_ERRORS && s.last_edit_step < same[0] {
                s.stuck = Some(format!("the same error {} times in the last {STUCK_ERR_WINDOW} tool calls with no file \
edits: {line}", same.len()));
            }
        }
        self.log_stuck();
    }

    fn log_stuck(&self) {
        let r = self.st.lock().unwrap_or_else(|e| e.into_inner()).stuck.clone();
        if let Some(r) = r
            && !self.stuck_logged.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            self.write_log(&format!("stuck: {r}; stopping the worker"));
        }
    }

    /// Why the worker looks stuck, once it does (LDG_STUCK=off disables the check).
    pub fn stuck(&self) -> Option<String> {
        if std::env::var("LDG_STUCK").is_ok_and(|v| v.trim() == "off") {
            return None;
        }
        self.st.lock().unwrap_or_else(|e| e.into_inner()).stuck.clone()
    }

    fn turn(&self) {
        let n = {
            let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
            s.turns += 1;
            s.version += 1;
            s.turns
        };
        self.write_log(&format!("turn {n}"));
    }

    /// Feed one stdout line of the worker.
    pub fn on_line(&self, line: &str) {
        let Ok(ev) = serde_json::from_str::<Value>(line) else { return };
        self.record(&ev);
        let ty = ev["type"].as_str().unwrap_or("");
        match (self.harness.as_str(), ty) {
            ("pi", "turn_start") => self.turn(),
            ("pi", "tool_execution_start") => {
                self.step(ev["toolName"].as_str().unwrap_or("?"), &ev["args"]);
            }
            ("pi", "tool_execution_end") if ev["isError"] == true => self.tool_error(&ev["result"]["content"]),
            ("pi", "message_end") if ev["message"]["role"] == "assistant" => {
                let u = &ev["message"]["usage"];
                let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
                s.in_tokens += u["input"].as_u64().unwrap_or(0) + u["cacheRead"].as_u64().unwrap_or(0);
                s.cached += u["cacheRead"].as_u64().unwrap_or(0);
                s.out_tokens += u["output"].as_u64().unwrap_or(0);
                s.version += 1;
            }
            ("claude", "assistant") => {
                // stream-json sends each content block as its own event; blocks of one response share the id
                let id = ev["message"]["id"].as_str().unwrap_or("").to_string();
                let new_turn = !id.is_empty() && self.st.lock().unwrap_or_else(|e| e.into_inner()).msg_ids.insert(id);
                if new_turn {
                    self.turn();
                }
                for c in ev["message"]["content"].as_array().into_iter().flatten() {
                    if c["type"] == "tool_use" {
                        self.step(c["name"].as_str().unwrap_or("?"), &c["input"]);
                    }
                }
            }
            ("claude", "user") => {
                for c in ev["message"]["content"].as_array().into_iter().flatten() {
                    if c["type"] == "tool_result" && c["is_error"] == true {
                        self.tool_error(&c["content"]);
                    }
                }
            }
            ("claude", "result") => {
                let u = &ev["usage"];
                let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
                s.in_tokens = u["input_tokens"].as_u64().unwrap_or(0) + u["cache_read_input_tokens"].as_u64().unwrap_or(0);
                s.cached = u["cache_read_input_tokens"].as_u64().unwrap_or(0);
                s.out_tokens = u["output_tokens"].as_u64().unwrap_or(0);
                s.version += 1;
            }
            _ => return,
        }
        self.write_status("running", None);
    }

    /// Keep the events worth analysing (messages, tool calls and results; not streaming deltas), with long
    /// strings cut in the middle.
    fn record(&self, ev: &Value) {
        let ty = ev["type"].as_str().unwrap_or("");
        let keep = match self.harness.as_str() {
            "pi" => matches!(ty, "turn_start" | "tool_execution_start" | "tool_execution_end")
                || (ty == "message_end" && ev["message"]["role"] == "assistant"),
            "claude" => matches!(ty, "assistant" | "user" | "result"),
            _ => !matches!(ty, "message_update" | "tool_execution_update" | "system"),
        };
        if !keep {
            return;
        }
        let mut v = ev.clone();
        shorten(&mut v);
        v["t"] = self.el().into();
        if let Some(f) = self.transcript.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = writeln!(f, "{v}");
        }
    }

    /// Snapshots taken during the run, oldest first (empty unless setup had `"checkpoint": true`).
    pub fn checkpoints(&self) -> Vec<(u64, String)> {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).checkpoints.clone()
    }

    pub fn finish(&self, status: &str, turns: u64, in_tokens: u64, out_tokens: u64, result: &str, changes: &str) {
        if let Some(f) = self.transcript.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = writeln!(f, "{}", json!({"type": "ldg_end", "status": status, "turns": turns, "secs": self.el(),
                                             "in_tokens": in_tokens, "out_tokens": out_tokens,
                                             "result": result, "changes": changes}));
        }
        {
            let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
            if turns > 0 {
                s.turns = turns;
            }
            if in_tokens + out_tokens > 0 {
                (s.in_tokens, s.out_tokens) = (in_tokens, out_tokens);
            }
            s.action.clear();
        }
        self.write_log(&format!("end: {status} · {}", self.summary()));
        self.write_status("done", Some(json!({"status": status, "secs": self.el()})));
    }
}

// ------------------------------------------------------------------ transcripts
/// Full per-task transcripts, kept for analysis of worker behaviour (`ldg transcripts`, skill
/// `analyze-delegations`). Pruned oldest-first past this total size.
const TRANSCRIPT_BYTES: u64 = 2_000_000_000;

pub fn transcripts_dir() -> PathBuf {
    state_dir().join("transcripts")
}

/// Cut long strings (tool output, file contents) to head + tail.
fn shorten(v: &mut Value) {
    match v {
        Value::String(s) if s.chars().count() > 6000 => {
            let chars: Vec<char> = s.chars().collect();
            let n = chars.len();
            let head: String = chars[..4000].iter().collect();
            let tail: String = chars[n - 1500..].iter().collect();
            *s = format!("{head}\n…[{} chars cut]…\n{tail}", n - 5500);
        }
        Value::Array(a) => a.iter_mut().for_each(shorten),
        Value::Object(m) => m.values_mut().for_each(shorten),
        _ => {}
    }
}

/// Append a record to a transcript, e.g. a grade from the benchmark's hidden tests or a handoff's verify step.
pub fn annotate(transcript: &str, record: Value) {
    if transcript.is_empty() {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(transcript) {
        let _ = writeln!(f, "{record}");
    }
}

fn prune_transcripts(dir: &Path, max_bytes: u64) {
    let mut files: Vec<(String, u64)> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.metadata().ok()?.len()))).collect();
    let total: u64 = files.iter().map(|f| f.1).sum();
    if total <= max_bytes {
        return;
    }
    files.sort();
    let mut over = total - max_bytes;
    for (name, len) in files {
        if over == 0 {
            break;
        }
        let _ = std::fs::remove_file(dir.join(&name));
        over = over.saturating_sub(len);
    }
}

/// Keep the newest `keep` tasks' files.
fn prune(dir: &Path, keep: usize) {
    let mut ids: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json").map(String::from)).collect();
    if ids.len() <= keep {
        return;
    }
    ids.sort();
    for id in &ids[..ids.len() - keep] {
        let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
        let _ = std::fs::remove_file(dir.join(format!("{id}.log")));
    }
}

fn alive(pid: u64) -> bool {
    crate::gpu::pid_alive(pid as u32)
}

/// A task whose process died (killed, crashed) can't finish its status file: record that, so scripts reading
/// tasks/*.json see `state: done, status: interrupted` instead of a task that runs forever.
fn mark_interrupted(v: &Value) {
    let Some(id) = v["id"].as_str() else { return };
    let mut v = v.clone();
    v["state"] = "done".into();
    v["status"] = "interrupted".into();
    v["summary"] = format!("{} · process ended without finishing", v["summary"].as_str().unwrap_or("")).into();
    let p = tasks_dir().join(format!("{id}.json"));
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(tmp, p);
    }
}

/// Running tasks, plus those that finished in the last `recent_secs`. Each line: state, age, summary, log.
pub fn list(recent_secs: u64) -> Vec<String> {
    let dir = tasks_dir();
    let mut items: Vec<Value> = std::fs::read_dir(&dir).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok())
        .collect();
    items.sort_by_key(|v| v["started"].as_u64().unwrap_or(0));
    let now = now_unix();
    items.iter().filter_map(|v| {
        let mut state = v["state"].as_str().unwrap_or("?").to_string();
        if state == "running" && !alive(v["pid"].as_u64().unwrap_or(0)) {
            state = "interrupted".into();
            mark_interrupted(v);
        }
        let updated = v["updated"].as_u64().unwrap_or(0);
        if state != "running" && now.saturating_sub(updated) > recent_secs {
            return None;
        }
        let label = match state.as_str() {
            "done" => format!("done ({}, {} ago)", v["status"].as_str().unwrap_or("?"), fmt_secs(now.saturating_sub(updated))),
            s => s.to_string(),
        };
        Some(format!("{label} · {}:{} · {} · {}\n    task: {}\n    cwd: {}\n    log: {}", v["harness"].as_str().unwrap_or("?"),
                     v["model"].as_str().unwrap_or("?"), v["id"].as_str().unwrap_or("?"),
                     v["summary"].as_str().unwrap_or(""), v["task"].as_str().unwrap_or(""),
                     v["cwd"].as_str().unwrap_or(""), v["log"].as_str().unwrap_or("")))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_file_writes_are_recognised() {
        let t = |c: &str| shell_write_target(c);
        assert_eq!(t("cd /w && cat > a/b.js <<'EOF'\nx > y\nEOF").as_deref(), Some("a/b.js"));
        assert_eq!(t("echo hi >> log.txt").as_deref(), Some("log.txt"));
        assert_eq!(t("echo hi >out.txt").as_deref(), Some("out.txt"));
        assert_eq!(t("sed -i '' 's/a/b/' src/x.js").as_deref(), Some("src/x.js"));
        assert_eq!(t("node gen.mjs | tee out.svg").as_deref(), Some("out.svg"));
        for c in ["node check.mjs 2>&1 | tail", "cargo test > /dev/null", "node -e \"if (a > b) 1\"",
                  "grep -n 'a > b' x.js", "ls -la", "make 2> err.txt >&2"] {
            assert_eq!(t(c), None, "{c}");
        }
    }

    #[test]
    fn fmt_secs_basic() {
        assert_eq!(fmt_secs(0), "0s");
        assert_eq!(fmt_secs(59), "59s");
        assert_eq!(fmt_secs(60), "1m00s");
        assert_eq!(fmt_secs(61), "1m01s");
        assert_eq!(fmt_secs(120), "2m00s");
        assert_eq!(fmt_secs(3661), "61m01s");
        assert_eq!(fmt_secs(99999), "1666m39s");
    }

    #[test]
    fn kilo_basic() {
        assert_eq!(kilo(0), "0");
        assert_eq!(kilo(999), "999");
        assert_eq!(kilo(1000), "1k");
        assert_eq!(kilo(1499), "1k");
        assert_eq!(kilo(1500), "2k");
        assert_eq!(kilo(2000), "2k");
        assert_eq!(kilo(2499), "2k");
        assert_eq!(kilo(2500), "3k");
        assert_eq!(kilo(999999), "1000k");
    }

    #[test]
    fn signature_non_bash() {
        let edit_sig = |p: &str| signature("edit", &json!({"path": p}));
        assert_eq!(edit_sig("/w/src/main.rs"), "edit /w/src/main.rs");
        let write_sig = |p: &str| signature("write", &json!({"file_path": p}));
        assert_eq!(write_sig("/w/src/main.rs"), "write /w/src/main.rs");
        let no_path = signature("edit", &json!({}));
        assert_eq!(no_path, "edit ");
    }

    #[test]
    fn signature_whitespace_collapsed() {
        let bash = |c: &str| signature("bash", &json!({"command": c}));
        let sig = bash("cat   file   with   spaces.txt");
        assert!(sig.contains("cat file with spaces.txt"));
    }

    #[test]
    fn clip_edge_cases() {
        assert_eq!(clip("hello", 0), "…");
        assert_eq!(clip("a", 1), "a");
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcd", 3), "abc…");
    }

    #[test]
    fn content_text_basic() {
        let s = |v: &Value| content_text(v);
        assert_eq!(s(&json!("hello")), "hello");
        assert_eq!(s(&json!([{"text": "a"}, {"text": "b"}])), "a\nb");
        assert_eq!(s(&json!([{"type": "thinking", "thinking": "x"}, {"text": "y"}])), "y");
        assert_eq!(s(&json!([])), "");
        assert_eq!(s(&json!(42)), "");
        assert_eq!(s(&json!(null)), "");
    }

    #[test]
    fn content_text_multibyte() {
        let s = |v: &Value| content_text(v);
        let v = json!([{"text": "こんにちは"}, {"text": "世界"}]);
        assert_eq!(s(&v), "こんにちは\n世界");
        let v2 = json!("🌍こんにちは");
        assert_eq!(s(&v2), "🌍こんにちは");
    }

    #[test]
    fn content_text_array_empty() {
        let s = |v: &Value| content_text(v);
        assert_eq!(s(&json!([])), "");
        assert_eq!(s(&json!([null])), "");
        assert_eq!(s(&json!([1, 2, 3])), "");
    }

    #[test]
    fn shell_write_target_more_forms() {
        let t = |c: &str| shell_write_target(c);
        assert_eq!(t("echo hi >> out.txt").as_deref(), Some("out.txt"));
        assert_eq!(t("echo hi | tee -a out.txt").as_deref(), Some("out.txt"));
        assert_eq!(t("perl -i -pe 's/a/b/' src/x.js").as_deref(), Some("src/x.js"));
        assert_eq!(t("echo hi > /dev/null"), None);
        assert_eq!(t("echo hi > /dev/null 2>&1"), None);
        assert_eq!(t("2>&1 echo hi"), None);
        assert_eq!(t("echo hi > '/tmp/x'").as_deref(), Some("/tmp/x"));
        assert_eq!(t("echo hi > '/dev/null'"), None);
        assert_eq!(t("cd /w && echo hi > out.txt && cat out.txt").as_deref(), Some("out.txt"));
        assert_eq!(t(""), None);
    }

    #[test]
    fn shell_write_target_quoted_paths() {
        let t = |c: &str| shell_write_target(c);
        assert_eq!(t("echo hi > '\''out.txt'\''").as_deref(), Some("out.txt"));
        assert_eq!(t("echo hi > \"out.txt\"").as_deref(), Some("out.txt"));
        assert_eq!(t("echo hi > out.txt").as_deref(), Some("out.txt"));
    }

    #[test]
    fn shell_write_target_dev_null() {
        let t = |c: &str| shell_write_target(c);
        assert_eq!(t("echo hi > /dev/null"), None);
        assert_eq!(t("echo hi > /dev/null 2>&1"), None);
        assert_eq!(t("echo hi 2> /dev/null"), None);
        assert_eq!(t("echo hi >&2"), None);
    }

    #[test]
    fn shell_write_target_pipe_chain() {
        let t = |c: &str| shell_write_target(c);
        assert_eq!(t("cat in.txt | tee out.txt | cat").as_deref(), Some("out.txt"));
        assert_eq!(t("sed -i 's/a/b/' in.txt | cat").as_deref(), Some("in.txt"));
    }

    #[test]
    fn prune_respects_keep_limit() {
        let dir = std::env::temp_dir().join(format!("ldg-prune-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..2 {
            let name = format!("{:04}.json", i);
            std::fs::write(dir.join(&name), format!("content{}", i)).unwrap();
        }
        prune(&dir, 5);
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(files.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_transcripts_prunes_to_keep() {
        let dir = std::env::temp_dir().join(format!("ldg-prune-transcripts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..3 {
            let name = format!("{:04}.jsonl", i);
            std::fs::write(dir.join(&name), "x".repeat(100)).unwrap();
        }
        prune_transcripts(&dir, 150);
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert!(files.len() <= 2);
        assert!(!files.contains(&"0000.jsonl".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_transcripts_no_prune_under_limit() {
        let dir = std::env::temp_dir().join(format!("ldg-prune-tlimit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("0000.jsonl"), "x".repeat(50)).unwrap();
        prune_transcripts(&dir, 100);
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(files.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mark_interrupted_missing_id() {
        let dir = std::env::temp_dir().join(format!("ldg-mark-interrupted-no-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let v = json!({"state": "running"});
        mark_interrupted(&v);
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert!(files.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_empty_tracker() {
        let t = Tracker::new("pi", "m", Path::new("/w"), "x", json!({}));
        let s = t.summary();
        assert!(s.contains("s"));
        assert!(!s.contains("turn"));
        assert!(!s.contains("edited"));
        assert!(!s.contains("failed"));
        assert!(!s.contains("tok"));
        let _ = std::fs::remove_file(&t.log_path);
        let _ = std::fs::remove_file(&t.status_path);
        let _ = std::fs::remove_file(&t.transcript_path);
    }

    #[test]
    fn summary_errors_count() {
        let t = Tracker::new("pi", "m", Path::new("/w"), "x", json!({}));
        t.on_line(r#"{"type":"tool_execution_end","isError":true,"result":{"content":[{"type":"text","text":"error: bad"}]}}"#);
        t.on_line(r#"{"type":"tool_execution_end","isError":true,"result":{"content":[{"type":"text","text":"error: bad2"}]}}"#);
        let s = t.summary();
        assert!(s.contains("2 failed tool calls"));
        let _ = std::fs::remove_file(&t.log_path);
        let _ = std::fs::remove_file(&t.status_path);
        let _ = std::fs::remove_file(&t.transcript_path);
    }

    #[test]
    fn checkpoints_empty() {
        let t = Tracker::new("pi", "m", Path::new("/w"), "x", json!({}));
        assert!(t.checkpoints().is_empty());
        let _ = std::fs::remove_file(&t.log_path);
        let _ = std::fs::remove_file(&t.status_path);
        let _ = std::fs::remove_file(&t.transcript_path);
    }

    #[test]
    fn version_increments() {
        let t = Tracker::new("pi", "m", Path::new("/w"), "x", json!({}));
        let v0 = t.version();
        t.on_line(r#"{"type":"turn_start"}"#);
        assert!(t.version() > v0);
        t.on_line(r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"ls"}}"#);
        assert!(t.version() > v0);
        let _ = std::fs::remove_file(&t.log_path);
        let _ = std::fs::remove_file(&t.status_path);
        let _ = std::fs::remove_file(&t.transcript_path);
    }

    #[test]
    fn annotate_appends_record() {
        let dir = std::env::temp_dir().join(format!("ldg-annotate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        std::fs::write(&path, "").unwrap();
        annotate(path.to_str().unwrap(), json!({"type": "ldg_grade", "passed": true}));
        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines.len(), 1);
        let last: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(last["passed"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn annotate_empty_transcript() {
        annotate("", json!({"type": "ldg_grade"}));
        annotate("  ", json!({"type": "ldg_grade"}));
    }

    #[test]
    fn shell_write_target_sed_i_macos() {
        let t = |c: &str| shell_write_target(c);
        assert_eq!(t("sed -i '' 's/a/b/' src/x.js").as_deref(), Some("src/x.js"));
        assert_eq!(t("sed -i 's/a/b/' src/x.js").as_deref(), Some("src/x.js"));
    }

    #[test]
    fn shell_write_target_perl_in_place() {
        let t = |c: &str| shell_write_target(c);
        assert_eq!(t("perl -i -pe 's/a/b/' src/x.js").as_deref(), Some("src/x.js"));
        assert_eq!(t("perl -pi -e 's/a/b/' src/x.js").as_deref(), Some("src/x.js"));
    }

    #[test]
    fn tracks_pi_and_claude_events() {
        let t = Tracker::new("pi", "m", Path::new("/w"), "fix the parser", json!({"source": "test"}));
        t.on_line(r#"{"type":"turn_start"}"#);
        t.on_line(r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"cd /w && python3 /w/t.py"}}"#);
        assert!(t.summary().contains("bash: python3 t.py"), "{}", t.summary());
        t.on_line(r#"{"type":"tool_execution_start","toolName":"bash","args":{"command":"cargo test -q\nmore"}}"#);
        t.on_line(r#"{"type":"tool_execution_start","toolName":"edit","args":{"path":"/w/src/parser.rs"}}"#);
        t.on_line(r#"{"type":"message_end","message":{"role":"assistant","usage":{"input":1500,"cacheRead":500,"output":300}}}"#);
        t.on_line(r#"{"type":"tool_execution_end","isError":true,"result":{"content":[{"type":"text","text":"(no output)\n\nCommand exited with code 1"}]}}"#);
        assert!(!t.summary().contains("failed"), "a grep without matches is not a failed call: {}", t.summary());
        t.on_line(r#"{"type":"tool_execution_end","isError":true,"result":{"content":[{"type":"text","text":"error[E0308]: mismatched types"}]}}"#);
        assert!(t.summary().contains("1 failed tool call"), "{}", t.summary());
        let s = t.summary();
        assert!(s.contains("turn 1") && s.contains("edit src/parser.rs") && s.contains("edited parser.rs")
                && s.contains("2k tok in (+500 cached) / 300 out"), "{s}");
        assert!(t.stuck().is_none());
        t.finish("success", 0, 0, 0, "r", "");

        // ten near-identical experiments with no edit: stuck; an edit in the window: not stuck
        let k = Tracker::new("pi", "m", Path::new("/w"), "x", json!({}));
        for i in 0..9 {
            k.on_line(&json!({"type":"tool_execution_start","toolName":"bash","args":{"command":format!("node -e \"const g = require('./lib.js'); try({i})\"")}}).to_string());
        }
        k.on_line(r#"{"type":"tool_execution_start","toolName":"edit","args":{"path":"/w/a.js"}}"#);
        assert!(k.stuck().is_none(), "an edit in the window means progress");
        for i in 0..10 {
            k.on_line(&json!({"type":"tool_execution_start","toolName":"bash","args":{"command":format!("cd /w && node -e \"const g = require('./lib.js'); v{i}\"")}}).to_string());
        }
        assert!(k.stuck().is_some_and(|r| r.contains("near-identical")), "{:?}", k.stuck());
        k.finish("stuck", 0, 0, 0, "r", "");

        // writing files through the shell is progress (a shell-write loop must not read as stuck)
        let w = Tracker::new("pi", "m", Path::new("/w"), "x", json!({}));
        for i in 0..10 {
            w.on_line(&json!({"type":"tool_execution_start","toolName":"bash","args":{"command":format!("cd /w && cat > webui/generators/.check/proto{i}.mjs <<'EOF'\nif (a > b) x();\nEOF")}}).to_string());
        }
        assert!(w.stuck().is_none(), "{:?}", w.stuck());
        w.finish("success", 0, 0, 0, "r", "");

        // the same environment error four times without edits: stuck
        let e = Tracker::new("pi", "m", Path::new("/w"), "x", json!({}));
        for c in ["cargo build", "cargo build --offline", "cargo fetch", "cargo build -q"] {
            e.on_line(&json!({"type":"tool_execution_start","toolName":"bash","args":{"command":c}}).to_string());
            e.on_line(r#"{"type":"tool_execution_end","isError":true,"result":{"content":[{"type":"text","text":"error: failed to get `ureq` as a dependency"}]}}"#);
        }
        assert!(e.stuck().is_some_and(|r| r.contains("same error 4 times")), "{:?}", e.stuck());
        e.finish("stuck", 0, 0, 0, "r", "");
        for t in [&k, &e, &w] {
            let _ = std::fs::remove_file(&t.log_path);
            let _ = std::fs::remove_file(&t.status_path);
            let _ = std::fs::remove_file(&t.transcript_path);
        }

        let c = Tracker::new("claude", "m", Path::new("/w"), "x", json!({}));
        for l in [r#"{"type":"assistant","message":{"id":"a","content":[{"type":"thinking"}]}}"#,
                  r#"{"type":"assistant","message":{"id":"a","content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#,
                  r#"{"type":"assistant","message":{"id":"b","content":[{"type":"tool_use","name":"Write","input":{"file_path":"/w/a.py"}}]}}"#] {
            c.on_line(l);
        }
        let s = c.summary();
        assert!(s.contains("turn 2") && s.contains("write a.py") && s.contains("edited a.py"), "{s}");
        c.finish("success", 2, 10, 5, "r", "");
        for t in [&t, &c] {
            let _ = std::fs::remove_file(&t.log_path);
            let _ = std::fs::remove_file(&t.status_path);
            let _ = std::fs::remove_file(&t.transcript_path);
        }
    }
}

// ------------------------------------------------------------------ transcript reading (`ldg transcripts`)
struct Summary {
    id: String,
    started: u64,
    head: Value,
    end: Value,
    grades: Vec<Value>,
}

fn load(path: &Path) -> Option<(Summary, Vec<Value>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let recs: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let head = recs.iter().find(|r| r["type"] == "ldg_task")?.clone();
    let end = recs.iter().rev().find(|r| r["type"] == "ldg_end").cloned().unwrap_or(json!({"status": "running?"}));
    let grades = recs.iter().filter(|r| r["type"] == "ldg_grade").cloned().collect();
    Some((Summary { id: head["id"].as_str().unwrap_or("?").into(), started: head["started"].as_u64().unwrap_or(0),
                    head, end, grades }, recs))
}

fn grade_label(g: &[Value]) -> &'static str {
    match g.last().map(|g| g["passed"] == true) {
        Some(true) => "PASS",
        Some(false) => "FAIL",
        None => "-",
    }
}

/// One line per transcript, newest last. `failed`: only runs that did not succeed or failed their grade.
pub fn list_transcripts(last: usize, failed: bool, source: Option<&str>) -> String {
    let mut items: Vec<Summary> = std::fs::read_dir(transcripts_dir()).into_iter().flatten().flatten()
        .filter_map(|e| load(&e.path()).map(|x| x.0)).collect();
    items.retain(|s| source.is_none_or(|src| s.head["source"].as_str().unwrap_or("").contains(src)));
    if failed {
        items.retain(|s| s.end["status"] != "success" || grade_label(&s.grades) == "FAIL");
    }
    items.sort_by_key(|s| s.started);
    let skip = items.len().saturating_sub(last);
    let mut out = format!("{} transcripts in {} (showing {}){}\n", items.len(), transcripts_dir().display(),
                          items.len() - skip, if failed { ", failed only" } else { "" });
    out += "id                       status          grade turns   secs  source                               harness:model         task\n";
    for s in items.iter().skip(skip) {
        let task: String = s.head["task"].as_str().unwrap_or("").lines().next().unwrap_or("").chars().take(60).collect();
        out += &format!("{:24} {:15} {:5} {:>5} {:>6}  {:36} {:21} {}\n", s.id,
                        s.end["status"].as_str().unwrap_or("?"), grade_label(&s.grades),
                        s.end["turns"].as_u64().unwrap_or(0), s.end["secs"].as_u64().unwrap_or(0),
                        s.head["source"].as_str().unwrap_or("?").chars().take(36).collect::<String>(), // "handoff <run id> T38 attempt 2"
                        format!("{}:{}", s.head["harness"].as_str().unwrap_or("?"), s.head["model"].as_str().unwrap_or("?")),
                        task);
    }
    out
}

fn clip(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

fn content_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// Markdown rendering of one transcript, compact enough for a model to review many of them.
/// `full`: include thinking and longer tool output.
pub fn render_transcript(id: &str, full: bool) -> anyhow::Result<String> {
    let path = transcripts_dir().join(format!("{id}.jsonl"));
    let (s, recs) = load(&path).ok_or_else(|| anyhow::anyhow!("no transcript {id} in {}", transcripts_dir().display()))?;
    let (txt_n, out_n) = if full { (4000, 3000) } else { (800, 400) };
    let h = &s.head;
    let mut o = format!("# Delegated task {}\n\n{}:{} · source {} · mode {} · max_turns {} · status **{}** · {} turns · {}s · grade {}\n\ncwd: {}\n\n## Task\n\n{}\n\n",
        s.id, h["harness"].as_str().unwrap_or("?"), h["model"].as_str().unwrap_or("?"), h["source"].as_str().unwrap_or("?"),
        h["mode"].as_str().unwrap_or("?"), h["max_turns"], s.end["status"].as_str().unwrap_or("?"),
        s.end["turns"].as_u64().unwrap_or(0), s.end["secs"].as_u64().unwrap_or(0), grade_label(&s.grades),
        h["cwd"].as_str().unwrap_or(""), h["task"].as_str().unwrap_or("").trim());
    if full {
        o += &format!("## Worker instructions\n\n{}\n\n", h["guidance"].as_str().unwrap_or("").trim());
    }
    o += "## Steps\n\n";
    let mut turn = 0;
    let mut seen = BTreeSet::new();
    for r in &recs {
        let t = r["t"].as_u64().unwrap_or(0);
        let ty = r["type"].as_str().unwrap_or("");
        let blocks = |content: &Value, o: &mut String| {
            for c in content.as_array().into_iter().flatten() {
                match c["type"].as_str().unwrap_or("") {
                    "text" if !c["text"].as_str().unwrap_or("").trim().is_empty() =>
                        *o += &format!("  said: {}\n", clip(c["text"].as_str().unwrap_or(""), txt_n).replace('\n', "\n        ")),
                    "thinking" if full => {
                        let th = c["thinking"].as_str().unwrap_or("");
                        if !th.trim().is_empty() {
                            *o += &format!("  thought: {}\n", clip(th, txt_n).replace('\n', "\n           "));
                        }
                    }
                    "tool_use" => *o += &format!("  → {} {}\n", c["name"].as_str().unwrap_or("?"), clip(&c["input"].to_string(), 300)),
                    "tool_result" => *o += &format!("  ← {}{}\n", if c["is_error"] == true { "ERROR " } else { "" },
                                                     clip(&content_text(&c["content"]), out_n).replace('\n', "\n    ")),
                    _ => {}
                }
            }
        };
        match ty {
            "turn_start" => {
                turn += 1;
                o += &format!("\n### turn {turn} (t={t}s)\n");
            }
            "message_end" => blocks(&r["message"]["content"], &mut o),
            "tool_execution_start" => o += &format!("  → {} {}\n", r["toolName"].as_str().unwrap_or("?"), clip(&r["args"].to_string(), 300)),
            "tool_execution_end" => o += &format!("  ← {}{}\n", if r["isError"] == true { "ERROR " } else { "" },
                                                  clip(&content_text(&r["result"]["content"]), out_n).replace('\n', "\n    ")),
            "assistant" => {
                let id = r["message"]["id"].as_str().unwrap_or("");
                if !id.is_empty() && seen.insert(id.to_string()) {
                    turn += 1;
                    o += &format!("\n### turn {turn} (t={t}s)\n");
                }
                blocks(&r["message"]["content"], &mut o);
            }
            "user" => blocks(&r["message"]["content"], &mut o),
            _ => {}
        }
    }
    o += &format!("\n## Outcome\n\nstatus {}\n\nFinal report:\n\n{}\n", s.end["status"].as_str().unwrap_or("?"),
                  s.end["result"].as_str().unwrap_or("").trim());
    let ch = s.end["changes"].as_str().unwrap_or("").trim();
    if !ch.is_empty() {
        o += &format!("\nChanges:\n```\n{ch}\n```\n");
    }
    for g in &s.grades {
        o += &format!("\nGrade ({}): {}{}\n", g["source"].as_str().unwrap_or("?"), if g["passed"] == true { "passed" } else { "FAILED" },
                      g["output"].as_str().map(|x| format!("\n```\n{}\n```", clip(x, out_n))).unwrap_or_default());
    }
    // paths relative to the task directory (shown once in the header): fewer tokens for a reviewing model
    let cwd = h["cwd"].as_str().unwrap_or("");
    if cwd.len() > 1 {
        let (head, body) = o.split_at(o.find("## Task").unwrap_or(0));
        o = format!("{head}{}", body.replace(&format!("{cwd}/"), "").replace(cwd, "."));
    }
    Ok(o)
}

/// Live summary of the running task whose source starts with `prefix` (e.g. "batch <id> <task> "), if any.
pub fn running_summary_for_source(prefix: &str) -> Option<String> {
    std::fs::read_dir(tasks_dir()).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_str::<Value>(&std::fs::read_to_string(e.path()).ok()?).ok())
        .filter(|v| v["state"] == "running" && v["source"].as_str().is_some_and(|s| s.starts_with(prefix)))
        .max_by_key(|v| v["started"].as_u64().unwrap_or(0))
        .map(|v| format!("{} (log: {})", v["summary"].as_str().unwrap_or(""), v["log"].as_str().unwrap_or("")))
}

#[cfg(test)]
mod replay {
    use super::*;

    /// `cargo test --release replay -- --ignored --nocapture`: which stored runs stuck detection would stop, and when.
    #[test]
    #[ignore]
    fn replay_transcripts_through_stuck_detection() {
        let mut files: Vec<_> = std::fs::read_dir(transcripts_dir()).unwrap().flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            let mut lines = text.lines();
            let Some(head) = lines.next().and_then(|l| serde_json::from_str::<Value>(l).ok()) else { continue };
            let t = Tracker::new(head["harness"].as_str().unwrap_or("pi"), "replay", Path::new("/replay"), "replay", json!({}));
            let mut at = None;
            for l in lines {
                t.on_line(l);
                if at.is_none() && t.stuck().is_some() {
                    at = Some((t.st.lock().unwrap().turns, serde_json::from_str::<Value>(l).ok().and_then(|v| v["t"].as_f64())));
                }
            }
            let end = text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|v| v["type"] == "ldg_end");
            if let Some((turn, secs)) = at {
                println!("STUCK {} [{}] at turn {turn} ({:?}s of {:?}s, final status {}): {}",
                         f.file_stem().unwrap().to_string_lossy(), head["source"].as_str().unwrap_or("-"),
                         secs.map(|s| s as u64), end.as_ref().and_then(|e| e["secs"].as_f64()).map(|s| s as u64),
                         end.as_ref().and_then(|e| e["status"].as_str()).unwrap_or("?"), t.stuck().unwrap());
            }
            let _ = std::fs::remove_file(&t.log_path);
            let _ = std::fs::remove_file(&t.status_path);
            let _ = std::fs::remove_file(&t.transcript_path);
        }
    }

    #[test]
    fn paging_through_a_file_is_not_repetition() {
        let r = |o: u64| signature("read", &json!({"path": "src/handoff.rs", "offset": o, "limit": 200}));
        assert_ne!(r(1), r(201));
        assert_eq!(r(1), r(1));
        let b = |c: &str| signature("bash", &json!({"command": c}));
        assert_ne!(b("nl -ba src/handoff.rs | sed -n '1,100p'"), b("nl -ba src/handoff.rs | sed -n '101,200p'"));
        assert_eq!(b("cargo test -q parser"), b("cargo test -q parser"));
        assert_eq!(b("node -e 'console.log(1)'"), b("node -e 'console.log(2)'"));
    }
}
