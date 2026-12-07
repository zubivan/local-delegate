//! Batches: many independent tasks handed to the local model at once. The caller gets an id back immediately;
//! a detached runner works through the queue and each task:
//!   * starts from the same snapshot of the repo (incl. uncommitted work) on its own branch `ldg/b<id>/<task>`,
//!   * runs as a sandboxed local_task, then its verify commands; one retry with the failure output,
//!   * is committed on its branch, passed or not, so it can be reviewed and merged one by one.
//! Tasks run in worktree "slots" (one per concurrent task) that are reused between tasks: tracked and untracked
//! files are reset, ignored build caches (target/, node_modules/) are kept. Concurrency defaults to 1 until two
//! workers on one GPU are measured to be faster.
use crate::config::Config;
use crate::handoff::{alive, artifact_excludes, exclude_ldg, git, now, repo_root, run_cmd, save_state, snapshot, verify};
use crate::{delegate, handoff, progress};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

pub const MAX_CONCURRENCY: u64 = 4;

fn batches_dir(repo: &Path) -> PathBuf {
    repo.join(".ldg").join("batches")
}

fn strs(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        _ => vec![],
    }
}

fn running_batch(repo: &Path) -> Option<String> {
    std::fs::read_dir(batches_dir(repo)).into_iter().flatten().flatten()
        .filter_map(|e| handoff::load_state(&e.path()).ok())
        .find(|st| handoff::effective_state(st) == "running")
        .map(|st| st["id"].as_str().unwrap_or("?").to_string())
}

/// `spec`: {cwd, tasks: [{id?, task, verify?, mode?}], context?, prepare?, verify?, model?, harness?,
/// concurrency?, timeout_s?, max_turns?}
pub fn start(cfg: &Config, spec: &Value) -> Result<String> {
    let cwd = PathBuf::from(spec["cwd"].as_str().context("cwd is required")?);
    let repo = repo_root(&cwd)?;
    let tasks = spec["tasks"].as_array().context("tasks must be a list")?;
    if tasks.is_empty() {
        bail!("no tasks");
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut norm = vec![];
    for (i, t) in tasks.iter().enumerate() {
        let (text, t) = match t {
            Value::String(s) => (s.clone(), json!({})),
            _ => (t["task"].as_str().context("each task needs `task` text")?.to_string(), t.clone()),
        };
        let id = t["id"].as_str().map(String::from).unwrap_or_else(|| format!("T{}", i + 1));
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || !ids.insert(id.clone()) {
            bail!("task id {id:?} must be unique and use only letters, digits, - and _");
        }
        let mode = t["mode"].as_str().unwrap_or("edit");
        if mode != "edit" && mode != "read" {
            bail!("task {id}: mode must be edit or read");
        }
        for g in strs(&t["protect"]) {
            glob::Pattern::new(&g).with_context(|| format!("task {id}: bad protect glob {g:?}"))?;
        }
        norm.push(json!({"id": id, "task": text, "mode": mode, "verify": strs(&t["verify"]),
                         "protect": strs(&t["protect"]), "status": "queued"}));
    }
    for g in strs(&spec["protect"]) {
        glob::Pattern::new(&g).with_context(|| format!("bad protect glob {g:?}"))?;
    }
    exclude_ldg(&repo);
    if let Some(b) = running_batch(&repo) {
        bail!("batch {b} is still running in this repo (ldg batch stop to cancel): they would share one GPU");
    }
    if handoff::pending(&repo).iter().any(|(_, st, _)| st == "running") {
        bail!("a handoff run is in progress in this repo: they would share one GPU");
    }
    handoff::check_tools(&spec["tools"], &repo)?;
    let id = chrono_id();
    let dir = batches_dir(&repo).join(&id);
    std::fs::create_dir_all(&dir)?;
    let (head, snap, skipped) = snapshot(&repo, &artifact_excludes(&dir))?;
    let model = cfg.resolve(spec["model"].as_str().filter(|m| !m.is_empty()));
    let concurrency = spec["concurrency"].as_u64().unwrap_or(1).clamp(1, MAX_CONCURRENCY);
    let st = json!({
        "id": id, "kind": "batch", "repo": repo, "base": head, "snapshot": snap, "model": model,
        "harness": spec["harness"], "tools": spec["tools"], "concurrency": concurrency, "context": spec["context"].as_str().unwrap_or(""),
        "prepare": strs(&spec["prepare"]), "verify": strs(&spec["verify"]), "protect": strs(&spec["protect"]),
        "timeout_s": spec["timeout_s"].as_u64().unwrap_or(900), "max_turns": spec["max_turns"].as_u64().unwrap_or(40),
        "state": "starting", "started": now(), "pid": 0, "tasks": norm,
    });
    save_state(&dir, &st)?;

    let exe = std::env::current_exe()?;
    let log = std::fs::File::create(dir.join("run.log"))?;
    use std::os::unix::process::CommandExt;
    let mut c = Command::new("caffeinate"); // keep the Mac awake while the batch runs
    c.arg("-i").arg(&exe).args(["batch", "run"]).arg(&dir).current_dir(&repo)
        .stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log)
        .process_group(0); // survives the Claude session; stoppable as a unit
    let child = c.spawn().context("spawning batch runner")?;
    let pid = child.id();
    let mut child = child;
    std::thread::spawn(move || { let _ = child.wait(); }); // reap it when it ends (the MCP server lives on)
    let mut st = st;
    st["pid"] = pid.into();
    st["state"] = "running".into();
    save_state(&dir, &st)?;
    let slots = crate::gpu::Gate::machine().map(|g| g.slots as u64).unwrap_or(1).max(1);
    Ok(format!(
        "Batch {id} started in the background: {} tasks, model {model}, {concurrency} at a time.\n\
Each task starts from {} on its own branch ldg/b{id}/<task>.\n\
Track it with batch_status (ldg batch status {id}); it keeps running after this session ends.\n\
To be woken when it ends, run `ldg batch wait {id}` as a background shell command (in Claude Code: Bash with \
run_in_background) instead of polling.{}{}{}{}",
        norm.len(), &snap[..12.min(snap.len())],
        if strs(&spec["verify"]).is_empty() && norm.iter().any(|t| t["mode"] == "edit") {
            "\nNote: no batch-wide `verify` was given, so each task is checked only by its own commands; a worker that \
breaks unrelated code would still pass. Review diffs before merging."
        } else { "" },
        if concurrency > slots {
            format!("\nNote: concurrency {concurrency} is more than the GPU gate's {slots} slot(s) (LDG_GPU_SLOTS): extra workers only wait in the queue.")
        } else { String::new() },
        handoff::skipped_note(&skipped),
        handoff::missing_note(&repo, &strs(&spec["verify"]).into_iter()
            .chain(norm.iter().flat_map(|t| strs(&t["verify"]))).collect::<Vec<_>>(), &spec["tools"])))
}

fn chrono_id() -> String {
    Command::new("date").arg("+%Y%m%d-%H%M%S").output().ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_else(|| now().to_string())
}

// ------------------------------------------------------------------ runner
struct Shared {
    dir: PathBuf,
    st: Mutex<Value>,
}

impl Shared {
    fn update(&self, f: impl FnOnce(&mut Value)) {
        let mut st = self.st.lock().unwrap();
        f(&mut st);
        let _ = save_state(&self.dir, &st);
    }
    fn get(&self, ptr: &str) -> Value {
        self.st.lock().unwrap().pointer(ptr).cloned().unwrap_or(Value::Null)
    }
}

pub fn run(cfg: &Config, dir: &Path) -> Result<()> {
    let mut st = handoff::load_state(dir)?;
    st["state"] = "running".into();
    st["pid"] = std::process::id().into();
    save_state(dir, &st)?;
    let repo = PathBuf::from(st["repo"].as_str().context("repo")?);
    let id = st["id"].as_str().unwrap_or("").to_string();
    let n = st["concurrency"].as_u64().unwrap_or(1) as usize;
    let queue: Mutex<VecDeque<usize>> = Mutex::new(
        st["tasks"].as_array().into_iter().flatten().enumerate()
            .filter(|(_, t)| t["status"] == "queued").map(|(i, _)| i).collect());
    let shared = Shared { dir: dir.to_path_buf(), st: Mutex::new(st) };

    std::thread::scope(|s| {
        for slot in 0..n {
            let (shared, queue, repo, id) = (&shared, &queue, &repo, &id);
            s.spawn(move || {
                let wt = match make_slot(repo, id, slot, &shared.get("/snapshot").as_str().unwrap_or("").to_string()) {
                    Ok(wt) => wt,
                    Err(e) => {
                        shared.update(|st| st["error"] = format!("slot {slot}: {e:#}").into());
                        return;
                    }
                };
                loop {
                    let Some(i) = queue.lock().unwrap().pop_front() else { break };
                    if let Err(e) = run_task(cfg, shared, &wt, slot, i) {
                        shared.update(|st| {
                            st["tasks"][i]["status"] = "error".into();
                            st["tasks"][i]["error"] = format!("{e:#}").into();
                        });
                    }
                }
                let _ = git(repo, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
            });
        }
    });

    shared.update(|st| {
        st["state"] = "finished".into();
        st["finished"] = now().into();
    });
    let st = shared.st.lock().unwrap().clone();
    let c = counts(&st);
    handoff::notify(&format!("batch {id} finished: {} passed, {} failed of {}", c.passed, c.failed + c.error, c.total));
    Ok(())
}

fn make_slot(repo: &Path, id: &str, slot: usize, snap: &str) -> Result<PathBuf> {
    let name = format!("{}-b{id}-{slot}", repo.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or("repo".into()));
    let wt = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg/worktrees").join(name);
    std::fs::create_dir_all(wt.parent().unwrap())?;
    git(repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy(), snap])?;
    Ok(wt)
}

fn run_task(cfg: &Config, sh: &Shared, wt: &Path, slot: usize, i: usize) -> Result<()> {
    let st = sh.st.lock().unwrap().clone();
    let t = &st["tasks"][i];
    let (bid, tid) = (st["id"].as_str().unwrap_or(""), t["id"].as_str().unwrap_or(""));
    let branch = format!("ldg/b{bid}/{tid}");
    let snap = st["snapshot"].as_str().unwrap_or("");
    // fresh start from the snapshot; ignored build caches stay
    git(wt, &["checkout", "-q", "-f", "-B", &branch, snap])?;
    let tools = crate::tools::Tools::for_run(&st["tools"], wt, st["repo"].as_str().map(Path::new))?;
    git(wt, &["clean", "-fdq"])?;
    sh.update(|s| {
        s["tasks"][i]["status"] = "running".into();
        s["tasks"][i]["started"] = now().into();
        s["tasks"][i]["slot"] = slot.into();
        s["tasks"][i]["branch"] = branch.clone().into();
    });
    for c in strs(&st["prepare"]) {
        let (ok, out) = run_cmd(wt, &c, Duration::from_secs(1800), &tools);
        if !ok {
            sh.update(|s| {
                s["tasks"][i]["status"] = "error".into();
                s["tasks"][i]["error"] = format!("prepare failed:\n{out}").into();
            });
            return Ok(());
        }
    }
    let checks: Vec<String> = strs(&t["verify"]).into_iter().chain(strs(&st["verify"])).collect();
    let mode = t["mode"].as_str().unwrap_or("edit");
    let protect: Vec<String> = strs(&t["protect"]).into_iter().chain(strs(&st["protect"])).collect();
    let base = format!(
        "{}YOUR TASK ({tid}):\n{}\n\n{}This task is one of several independent tasks handled separately: change only what it needs.",
        match st["context"].as_str().unwrap_or("").trim() { "" => String::new(), c => format!("PROJECT CONTEXT:\n{c}\n\n") },
        t["task"].as_str().unwrap_or("").trim(),
        if checks.is_empty() { String::new() } else {
            format!("ACCEPTANCE: these commands must pass when you are done (run them):\n{}\n\n",
                    checks.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n"))
        } + &if protect.is_empty() { String::new() } else {
            format!("Do not modify, create or delete files matching: {} (the task fails if you do).\n\n", protect.join(", "))
        });
    let (mut ok, mut vout, mut report) = (false, String::new(), String::new());
    let (mut turns, mut secs, mut attempts) = (0u64, 0f64, 0u64);
    let mut transcripts = vec![];
    let mut last_status = String::new();
    let mut restored: Option<u64> = None;
    // retry only a worker that finished on its own: after max_turns, timeout or stuck the same task fails the same
    // way (handoff 20261206-211837: 1 of 7 such retries passed)
    while attempts < 2 && !ok && (attempts == 0 || last_status == "success") {
        attempts += 1;
        let prompt = if attempts == 1 { base.clone() } else {
            format!("{base}\n\nA PREVIOUS ATTEMPT DID NOT PASS. Its report:\n{report}\n\nVerification output:\n{vout}\n\n\
Its edits are still in place: inspect the files, find the root cause and fix it.")
        };
        let mut a = json!({"task": prompt, "cwd": wt, "mode": mode, "model": st["model"], "tools": tools.to_value(),
                           "timeout_s": st["timeout_s"].as_u64().unwrap_or(900) / attempts,
                           "max_turns": st["max_turns"].as_u64().unwrap_or(40).div_ceil(attempts),
                           "gpu_wait_s": 86400, /* unattended: wait out other GPU work */ "_source": format!("batch {bid} {tid} attempt {attempts}"),
                           "checkpoint": mode == "edit" && !checks.is_empty(), "checkpoint_excludes": artifact_excludes(&sh.dir)});
        if let Some(h) = st["harness"].as_str() {
            a["harness"] = h.into();
        }
        let o = delegate::task_run(cfg, &a, None)?;
        turns += o.turns;
        secs += o.secs;
        report = o.result.clone();
        last_status = o.status.clone();
        transcripts.push(o.transcript.clone());
        let touched = protected_changes(wt, &protect);
        (ok, vout) = if !touched.is_empty() {
            (false, format!("REJECTED: you changed protected files, which must stay exactly as given: {}\n\
Restore them and make the change in the code instead.", touched.join(", ")))
        } else if mode == "read" || checks.is_empty() {
            (o.status == "success", String::new())
        } else {
            verify(wt, &checks, &tools)
        };
        progress::annotate(&o.transcript, json!({"type": "ldg_grade", "source": "batch verify", "passed": ok,
                                                 "output": vout.chars().take(4000).collect::<String>()}));
        // the worker may have passed the checks earlier and broken them later: keep that earlier state
        if !ok && !o.checkpoints.is_empty() {
            let name = format!("b{bid}-{tid}");
            let mut check = || {
                let touched = protected_changes(wt, &protect);
                if touched.is_empty() { verify(wt, &checks, &tools) } else { (false, String::new()) }
            };
            if let Some((turn, out)) = crate::checkpoint::recover(wt, &o.checkpoints, Some(&artifact_excludes(&sh.dir)), &name,
                                                                  std::time::Duration::from_secs(600), &mut check) {
                (ok, vout, restored) = (true, out, Some(turn));
                progress::annotate(&o.transcript, json!({"type": "ldg_restored", "turn": turn,
                                                         "ref": format!("refs/ldg/discarded/{name}")}));
            }
        }
    }
    let mut commit = String::new();
    if mode == "edit" && git(wt, &["status", "--porcelain"]).map(|s| !s.is_empty()).unwrap_or(false) {
        let first = t["task"].as_str().unwrap_or("").lines().next().unwrap_or("").chars().take(60).collect::<String>();
        let msg = format!("ldg {tid}: {first}{}\n\nBatch {bid} (local model {}). Verification: {}.{}",
                          if ok { "" } else { " [verification FAILED]" }, st["model"].as_str().unwrap_or(""),
                          if checks.is_empty() { "none given" } else if ok { "passed" } else { "failed" },
                          restored.map(|n| format!(" Files restored to the worker's state at turn {n}; later edits failed verification.")).unwrap_or_default());
        let ex = artifact_excludes(&sh.dir);
        let _ = git(wt, &["-c", &format!("core.excludesFile={}", ex.display()), "add", "-A"]);
        if git(wt, &["-c", "user.name=ldg (local model)", "-c", "user.email=ldg@localhost",
                     "commit", "-q", "--no-verify", "-m", &msg]).is_ok() {
            commit = git(wt, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
        }
    }
    let diffstat = if commit.is_empty() { String::new() } else {
        git(wt, &["diff", "--stat", &format!("{snap}..HEAD")]).unwrap_or_default()
    };
    sh.update(|s| {
        let x = &mut s["tasks"][i];
        x["status"] = if ok { "passed" } else { "failed" }.into();
        x["worker_status"] = last_status.into();
        x["restored_turn"] = restored.into();
        x["attempts"] = attempts.into();
        x["turns"] = turns.into();
        x["secs"] = secs.round().into();
        x["finished"] = now().into();
        x["commit"] = commit.into();
        x["diffstat"] = diffstat.trim().into();
        x["report"] = report.trim().chars().take(4000).collect::<String>().into();
        x["verify_output"] = vout.chars().take(4000).collect::<String>().into();
        x["transcripts"] = json!(transcripts);
    });
    Ok(())
}

/// Paths changed in the worktree (vs. its checkout) that match a protect glob.
fn protected_changes(wt: &Path, protect: &[String]) -> Vec<String> {
    if protect.is_empty() {
        return vec![];
    }
    let pats: Vec<glob::Pattern> = protect.iter().filter_map(|g| glob::Pattern::new(g).ok()).collect();
    let out = git(wt, &["status", "--porcelain", "--untracked-files=all", "--no-renames"]).unwrap_or_default();
    out.lines().filter_map(|l| l.get(3..)).map(|p| p.trim_matches('"').to_string())
        .filter(|p| pats.iter().any(|g| g.matches(p) || g.matches(Path::new(p).file_name().and_then(|f| f.to_str()).unwrap_or(""))))
        .collect()
}

// ------------------------------------------------------------------ status / review
#[derive(Default)]
struct Counts {
    total: usize,
    passed: usize,
    failed: usize,
    error: usize,
    running: usize,
    queued: usize,
}

fn counts(st: &Value) -> Counts {
    let mut c = Counts::default();
    for t in st["tasks"].as_array().into_iter().flatten() {
        c.total += 1;
        match t["status"].as_str().unwrap_or("") {
            "passed" => c.passed += 1,
            "failed" => c.failed += 1,
            "error" => c.error += 1,
            "running" => c.running += 1,
            _ => c.queued += 1,
        }
    }
    c
}

pub fn find(cwd: &Path, id: Option<&str>) -> Result<PathBuf> {
    let dir = batches_dir(&repo_root(cwd)?);
    if let Some(id) = id.filter(|i| !i.is_empty()) {
        let p = dir.join(id);
        if p.join("state.json").is_file() {
            return Ok(p);
        }
        bail!("no batch {id} in {}", dir.display());
    }
    let mut ids: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten()
        .map(|e| e.path()).filter(|p| p.join("state.json").is_file()).collect();
    ids.sort();
    ids.pop().with_context(|| format!("no batches in {}", dir.display()))
}

use progress::fmt_secs;
/// Look up a batch task's GPU queue entry by matching label prefix.
/// Returns (position (1-based), since-unix-secs) if found.
fn find_wait(queue: &[crate::gpu::Holder], bid: &str, tid: &str) -> Option<(usize, u64)> {
    let prefix = format!("batch {bid} {tid} ");
    for (i, h) in queue.iter().enumerate() {
        if h.label.starts_with(&prefix) {
            return Some((i + 1, h.since));
        }
    }
    None
}

/// Check the GPU gate queue for a batch task and return a wait-line, or None if not waiting.
fn gpu_wait_line(bid: &str, tid: &str) -> Option<String> {
    let gate = crate::gpu::Gate::machine().ok()?;
    let snap = gate.snapshot();
    let (pos, since) = find_wait(&snap.queue, bid, tid)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let wait_secs = now.saturating_sub(since);
    Some(format!("waiting for the GPU {}: {} in line", fmt_secs(wait_secs), pos))
}

/// Compact status; with `task`, that task's details.
/// Block until the batch (default latest) is no longer running, then print its status. See handoff::wait.
pub fn wait(cwd: &Path, id: Option<&str>, max: std::time::Duration) -> Result<String> {
    let dir = find(cwd, id)?;
    let bid = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let t0 = std::time::Instant::now();
    loop {
        let state = handoff::effective_state(&handoff::load_state(&dir)?);
        if state != "running" && state != "starting" {
            return status(cwd, Some(&bid), None);
        }
        if t0.elapsed() > max {
            return Ok(format!("batch {bid} is still running after {}; wait again or check `ldg batch status {bid}`.",
                              progress::fmt_secs(t0.elapsed().as_secs())));
        }
        std::thread::sleep(std::time::Duration::from_secs(20));
    }
}

pub fn status(cwd: &Path, id: Option<&str>, task: Option<&str>) -> Result<String> {
    let dir = find(cwd, id)?;
    let st = handoff::load_state(&dir)?;
    let state = handoff::effective_state(&st);
    let tasks: Vec<&Value> = st["tasks"].as_array().into_iter().flatten().collect();
    if let Some(tid) = task.filter(|t| !t.is_empty()) {
        let t = tasks.iter().find(|t| t["id"] == tid).with_context(|| format!("no task {tid}"))?;
        let mut o = format!("batch {} task {tid}: {}\n", st["id"].as_str().unwrap_or(""), t["status"].as_str().unwrap_or("?"));
        for k in ["branch", "commit", "attempts", "turns", "secs", "worker_status", "error"] {
            if !t[k].is_null() && t[k] != "" {
                let _ = writeln!(o, "{k}: {}", t[k].as_str().map(String::from).unwrap_or(t[k].to_string()));
            }
        }
        let _ = writeln!(o, "\ntask:\n{}", t["task"].as_str().unwrap_or("").trim());
        for (k, title) in [("diffstat", "changes"), ("report", "worker report"), ("verify_output", "verification")] {
            if let Some(v) = t[k].as_str().filter(|v| !v.trim().is_empty()) {
                let _ = writeln!(o, "\n{title}:\n{}", v.trim());
            }
        }
        for tr in t["transcripts"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
            let tid = Path::new(tr).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let _ = writeln!(o, "\ntranscript: ldg transcripts {tid}");
        }
        return Ok(o);
    }
    let c = counts(&st);
    let done = c.passed + c.failed + c.error;
    let started = st["started"].as_u64().unwrap_or(0);
    let end = st["finished"].as_u64().unwrap_or_else(now);
    let el = end.saturating_sub(started);
    let finished_secs: Vec<u64> = tasks.iter().filter_map(|t| Some(t["finished"].as_u64()? - t["started"].as_u64()?)).collect();
    let eta = if !finished_secs.is_empty() && state == "running" {
        let avg = finished_secs.iter().sum::<u64>() / finished_secs.len() as u64;
        let n = st["concurrency"].as_u64().unwrap_or(1).max(1);
        let slots = crate::gpu::Gate::machine().map(|g| g.slots as u64).unwrap_or(1).max(1);
        format!(" · about {} left", fmt_secs(avg * (c.queued + c.running) as u64 / n.min(slots)))
    } else { String::new() };
    let mut o = format!("batch {} · {state} · {done}/{} done: {} passed, {} failed{} · {} running, {} queued · {}{eta}\n",
        st["id"].as_str().unwrap_or(""), c.total, c.passed, c.failed,
        if c.error > 0 { format!(", {} errors", c.error) } else { String::new() },
        c.running, c.queued, fmt_secs(el));
    if let Some(e) = st["error"].as_str() {
        let _ = writeln!(o, "error: {e}");
    }
    for t in tasks.iter().filter(|t| t["status"] == "running") {
        let bid = st["id"].as_str().unwrap_or("");
        let tid = t["id"].as_str().unwrap_or("");
        let live = progress::running_summary_for_source(&format!("batch {} {} ", bid, tid));
        let detail = live.or_else(|| gpu_wait_line(bid, tid));
        let _ = writeln!(o, "running {}: {}", tid, detail.unwrap_or_else(|| "starting".into()));
    }
    let list = |status: &str| -> String {
        tasks.iter().filter(|t| t["status"] == status).map(|t| t["id"].as_str().unwrap_or("?").to_string())
            .collect::<Vec<_>>().join(" ")
    };
    for (s, label) in [("failed", "failed (verification)"), ("error", "errors"), ("passed", "passed")] {
        let l = list(s);
        if !l.is_empty() {
            let _ = writeln!(o, "{label}: {l}");
        }
    }
    if done > 0 {
        let _ = writeln!(o, "\nEach finished task is a commit on ldg/b{}/<task>. Details: batch_status with task=<id>. \
Merge passed tasks: batch_merge. When reviewed: batch_done.", st["id"].as_str().unwrap_or(""));
    }
    Ok(o)
}

/// Cherry-pick the commits of the given tasks (default: all passed) onto the current branch of `cwd`'s checkout,
/// in task order. Stops at the first conflict and leaves the repo clean (the conflicting pick is aborted).
pub fn merge(cwd: &Path, id: Option<&str>, only: &[String]) -> Result<String> {
    let dir = find(cwd, id)?;
    let st = handoff::load_state(&dir)?;
    let repo = repo_root(cwd)?;
    if !git(&repo, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
        bail!("{} has uncommitted changes to tracked files: commit or stash them first", repo.display());
    }
    let mut merged = vec![];
    let mut skipped = vec![];
    for t in st["tasks"].as_array().into_iter().flatten() {
        let tid = t["id"].as_str().unwrap_or("");
        let wanted = if only.is_empty() { t["status"] == "passed" } else { only.iter().any(|o| o == tid) };
        if !wanted {
            continue;
        }
        let Some(c) = t["commit"].as_str().filter(|c| !c.is_empty()) else {
            skipped.push(format!("{tid} (no commit)"));
            continue;
        };
        if let Err(e) = git(&repo, &["cherry-pick", "-x", c]) {
            let _ = git(&repo, &["cherry-pick", "--abort"]);
            return Ok(format!("merged: {}\nstopped at {tid} ({c}): could not apply it (conflict with what is already merged, or with local files); \
cherry-pick aborted, repo left clean.\n{e:#}\n\
Resolve by hand (git cherry-pick -x {c}) or re-delegate that task.{}", if merged.is_empty() { "none".into() } else { merged.join(" ") },
                if skipped.is_empty() { String::new() } else { format!("\nskipped: {}", skipped.join(", ")) }));
        }
        merged.push(tid.to_string());
    }
    Ok(format!("merged {} task(s) onto the current branch: {}{}", merged.len(),
               if merged.is_empty() { "none".into() } else { merged.join(" ") },
               if skipped.is_empty() { String::new() } else { format!("\nskipped: {}", skipped.join(", ")) }))
}

pub fn stop(cwd: &Path, id: Option<&str>) -> Result<String> {
    let dir = find(cwd, id)?;
    let mut st = handoff::load_state(&dir)?;
    let pid = st["pid"].as_u64().unwrap_or(0);
    if alive(pid) {
        let _ = Command::new("kill").args(["-TERM", "--", &format!("-{pid}")]).status();
    }
    st["state"] = "stopped".into();
    st["finished"] = now().into();
    for t in st["tasks"].as_array_mut().into_iter().flatten() {
        if t["status"] == "running" || t["status"] == "queued" {
            t["status"] = "error".into();
            t["error"] = "batch stopped".into();
        }
    }
    save_state(&dir, &st)?;
    Ok(format!("batch {} stopped", st["id"].as_str().unwrap_or("")))
}

/// Mark reviewed; remove leftover worktrees; optionally delete the task branches.
pub fn done(cwd: &Path, id: Option<&str>, delete_branches: bool) -> Result<String> {
    let dir = find(cwd, id)?;
    let mut st = handoff::load_state(&dir)?;
    if handoff::effective_state(&st) == "running" {
        bail!("batch is still running (batch_stop first)");
    }
    let repo = repo_root(cwd)?;
    let _ = git(&repo, &["worktree", "prune"]);
    let bid = st["id"].as_str().unwrap_or("").to_string();
    let mut deleted = 0;
    if delete_branches {
        for t in st["tasks"].as_array().into_iter().flatten() {
            if git(&repo, &["branch", "-D", &format!("ldg/b{bid}/{}", t["id"].as_str().unwrap_or(""))]).is_ok() {
                deleted += 1;
            }
        }
    }
    st["reviewed"] = true.into();
    save_state(&dir, &st)?;
    Ok(format!("batch {bid} marked reviewed{}", if delete_branches { format!("; {deleted} branches deleted") } else { String::new() }))
}

/// Batches in this repo not yet marked reviewed: (id, state, "passed/total").
pub fn pending(cwd: &Path) -> Vec<(String, String, String)> {
    let Ok(repo) = repo_root(cwd) else { return vec![] };
    let mut v = vec![];
    for e in std::fs::read_dir(batches_dir(&repo)).into_iter().flatten().flatten() {
        if let Ok(st) = handoff::load_state(&e.path()) {
            if st["reviewed"] != true {
                let c = counts(&st);
                v.push((st["id"].as_str().unwrap_or("").to_string(), handoff::effective_state(&st),
                        format!("{} passed, {} failed of {}", c.passed, c.failed + c.error, c.total)));
            }
        }
    }
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::Holder;

    #[test]
    fn protect_globs_catch_changed_and_new_files() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("tests")).unwrap();
        std::fs::write(d.join("a.py"), "x").unwrap();
        std::fs::write(d.join("tests/test_a.py"), "t").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        std::fs::write(d.join("a.py"), "y").unwrap();
        assert!(protected_changes(&d, &["tests/**".into()]).is_empty());
        std::fs::write(d.join("tests/test_a.py"), "changed").unwrap();
        std::fs::write(d.join("flag.txt"), "").unwrap();
        let mut c = protected_changes(&d, &["tests/**".into(), "flag.txt".into()]);
        c.sort();
        assert_eq!(c, vec!["flag.txt".to_string(), "tests/test_a.py".to_string()]);
        assert_eq!(protected_changes(&d, &["test_*.py".into()]), vec!["tests/test_a.py".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_wait_matches_gpu_queue_labels() {
        // Build a hand-crafted queue with two holders: one matching our batch/task, one for another task
        let queue = vec![
            Holder { pid: 100, label: "batch abc123 T2 some worker text".into(), since: 1000 },
            Holder { pid: 200, label: "batch xyz789 T5 other worker text".into(), since: 2000 },
        ];
        // The first holder matches "batch abc123 T2 "
        assert_eq!(find_wait(&queue, "abc123", "T2"), Some((1, 1000)));
        // The second holder matches "batch xyz789 T5 "
        assert_eq!(find_wait(&queue, "xyz789", "T5"), Some((2, 2000)));
        // Non-existent task
        assert_eq!(find_wait(&queue, "abc123", "T99"), None);
        // Wrong batch id
        assert_eq!(find_wait(&queue, "nope", "T2"), None);
        // T2 should NOT match T5's holder (prefix is "batch xyz789 T5 ", not "batch abc123 T2 ")
        assert_eq!(find_wait(&queue, "abc123", "T5"), None);
    }
}
