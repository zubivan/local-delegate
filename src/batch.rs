//! Batches: many tasks handed to the local model at once. The caller gets an id back immediately;
//! a detached runner works through the queue and each task:
//!   * starts from the same snapshot of the repo (incl. uncommitted work) on its own branch `ldg/b<id>/<task>`,
//!     or — when it lists `depends` — from its dependencies' work (see `setup_base`),
//!   * runs as a sandboxed local_task, then its verify commands; one retry with the failure output,
//!   * is committed on its branch, passed or not, so it can be reviewed and merged one by one.
//!
//! Tasks without dependencies are independent and never see each other's edits. A task with
//! `depends` runs only after its dependencies pass, and starts from their work, so a setup task
//! (e.g. "add the acceptance tests") can be built on by the tasks that depend on it. If a
//! dependency fails, errors or is skipped, its dependents are skipped, never run.
//!
//! Tasks run in worktree "slots" (one per concurrent task) that are reused between tasks: tracked and untracked
//! files are reset, ignored build caches (target/, node_modules/) are kept. Concurrency is left at 1 by
//! default: two workers sharing one GPU do not run faster.
use crate::config::Config;
use crate::handoff::{alive, artifact_excludes, exclude_ldg, git, now, repo_root, run_cmd, save_state, snapshot, verify};
use crate::{delegate, handoff, progress};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};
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

/// A `depends` value: a string ("T1, T2"), an array of ids, or absent. Split on commas and
/// whitespace, like handoff's `Depends:` line.
fn dep_ids(v: &Value) -> Vec<String> {
    strs(v).into_iter().flat_map(|s| s.split([',', ' ']).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect::<Vec<_>>()).collect()
}

/// Validate dependencies for tasks given in order (`all`: earlier tasks already in the batch,
/// then the new ones). Each dependency must name a task in the list, must come earlier in it,
/// and must not form a cycle. The earlier-only rule is what makes cycles impossible — a cycle
/// would need a task to depend on a later one — but the cycle check runs first so a cycle is
/// reported as one, not as a "not an earlier task" error. Pure: unit-tested in isolation.
fn check_batch_depends(all: &[(String, Vec<String>)]) -> Result<()> {
    use std::collections::HashMap;
    let ids: std::collections::HashSet<&str> = all.iter().map(|(id, _)| id.as_str()).collect();
    for (id, deps) in all {
        for d in deps {
            if !ids.contains(d.as_str()) {
                bail!("task {id} depends on {d}, which is not a task in the batch");
            }
        }
    }
    // Cycle check (depth-first; `stack` is the path being walked, for the message).
    fn visit(id: &str, by_id: &HashMap<&str, &[String]>, done: &mut std::collections::HashSet<String>,
             stack: &mut Vec<String>) -> Result<()> {
        if stack.iter().any(|x| x == id) {
            stack.push(id.to_string());
            bail!("dependency cycle: {}", stack.join(" -> "));
        }
        if !done.insert(id.to_string()) {
            return Ok(());
        }
        stack.push(id.to_string());
        if let Some(deps) = by_id.get(id) {
            for d in deps.iter() {
                visit(d, by_id, done, stack)?;
            }
        }
        stack.pop();
        Ok(())
    }
    let by_id: HashMap<&str, &[String]> = all.iter().map(|(id, deps)| (id.as_str(), deps.as_slice())).collect();
    let mut done = std::collections::HashSet::new();
    for (id, _) in all {
        visit(id, &by_id, &mut done, &mut vec![])?;
    }
    // Earlier check: a dependency must already have run (or be running) by the time its dependent starts.
    let pos: HashMap<&str, usize> = all.iter().enumerate().map(|(i, (id, _))| (id.as_str(), i)).collect();
    for (i, (id, deps)) in all.iter().enumerate() {
        for d in deps {
            if pos[d.as_str()] >= i {
                bail!("task {id} depends on {d}, which is not an earlier task (dependencies must come first)");
            }
        }
    }
    Ok(())
}

/// The dependency of `t` that blocks it because it failed, errored or was skipped, or none.
/// `statuses` maps task id to its current status; a dependency with no entry yet (handed in but
/// not ingested) is still pending, so it blocks nothing here — it only stops the task from
/// being eligible to run. Pure: unit-tested in isolation.
fn blocked_by_value(t: &Value, statuses: &std::collections::HashMap<String, String>) -> Option<String> {
    for d in dep_ids(&t["depends"]) {
        match statuses.get(&d).map(String::as_str).unwrap_or("") {
            "failed" | "error" | "skipped" => return Some(d),
            _ => {}
        }
    }
    None
}

/// Whether every dependency of `t` has passed. A dependency with no entry yet is not passed.
fn deps_passed(t: &Value, statuses: &std::collections::HashMap<String, String>) -> bool {
    dep_ids(&t["depends"]).iter().all(|d| statuses.get(d).map(String::as_str) == Some("passed"))
}

fn running_batch(repo: &Path) -> Option<String> {
    std::fs::read_dir(batches_dir(repo)).into_iter().flatten().flatten()
        .filter_map(|e| handoff::load_state(&e.path()).ok())
        .find(|st| handoff::effective_state(st) == "running")
        .map(|st| st["id"].as_str().unwrap_or("?").to_string())
}

/// Validate and normalise one list of task specs (a string or an object `{id?, task, verify?, mode?,
/// protect?, depends?}`). Ids default to T1, T2, ... (continuing from `next`), and ids must be unique within the list and
/// against the `taken` set already in use. `earlier` is the batch's existing tasks, in order — a new
/// task may depend on them (and on tasks earlier in this list), never on a later or unknown one.
/// Returns the normalised tasks, each `status` "queued", with `depends` kept as a list of ids.
fn normalize_tasks(tasks: &[Value], taken: &mut BTreeSet<String>, next: &mut usize,
                   earlier: &[(String, Vec<String>)]) -> Result<Vec<Value>> {
    if tasks.is_empty() {
        bail!("no tasks");
    }
    let mut assigned: Vec<(String, Vec<String>)> = vec![];
    let mut norm = vec![];
    for t in tasks {
        let (text, t) = match t {
            Value::String(s) => (s.clone(), json!({})),
            _ => (t["task"].as_str().context("each task needs `task` text")?.to_string(), t.clone()),
        };
        let id = match t["id"].as_str() {
            Some(s) => s.to_string(),
            None => {
                *next += 1;
                format!("T{}", *next)
            }
        };
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || !taken.insert(id.clone()) {
            bail!("task id {id:?} must be unique and use only letters, digits, - and _");
        }
        let mode = t["mode"].as_str().unwrap_or("edit");
        if mode != "edit" && mode != "read" {
            bail!("task {id}: mode must be edit or read");
        }
        for g in strs(&t["protect"]) {
            glob::Pattern::new(&g).with_context(|| format!("task {id}: bad protect glob {g:?}"))?;
        }
        let depends = dep_ids(&t["depends"]);
        assigned.push((id.clone(), depends.clone()));
        norm.push(json!({"id": id, "task": text, "mode": mode, "verify": strs(&t["verify"]),
                         "protect": strs(&t["protect"]), "depends": depends, "status": "queued"}));
    }
    // Dependencies are checked after ids are assigned, so a task may depend on a defaulted
    // T<n> id — but only on one that comes earlier in the batch.
    let mut all = earlier.to_vec();
    all.extend(assigned);
    check_batch_depends(&all)?;
    Ok(norm)
}

/// `spec`: {cwd, tasks: [{id?, task, verify?, mode?, depends?}], context?, prepare?, verify?, model?, harness?,
/// concurrency?, timeout_s?, max_turns?}
pub fn start(cfg: &Config, spec: &Value) -> Result<String> {
    let cwd = PathBuf::from(spec["cwd"].as_str().context("cwd is required")?);
    let repo = repo_root(&cwd)?;
    let tasks = spec["tasks"].as_array().context("tasks must be a list")?;
    let mut ids = BTreeSet::new();
    let mut next = 0usize;
    let norm = normalize_tasks(tasks, &mut ids, &mut next, &[])?;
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
        "max_questions": spec["max_questions"].as_u64().unwrap_or(crate::question::MAX_QUESTIONS as u64),
        "answer_timeout_s": spec["answer_timeout_s"].as_u64().unwrap_or(crate::question::ANSWER_TIMEOUT_S),
        "state": "starting", "started": now(), "pid": 0, "tasks": norm,
    });
    save_state(&dir, &st)?;

    let exe = std::env::current_exe()?;
    let log = std::fs::File::create(dir.join("run.log"))?;
    use std::os::unix::process::CommandExt;
    let argv = crate::platform::keep_awake(&exe, &["batch".into(), "run".into(), dir.to_string_lossy().into_owned()], "batch");
    // argv is the full keep-awake argv: `caffeinate -i <ldg> batch run <dir>` on macOS, or
    // `systemd-inhibit ... <ldg> batch run <dir>` on Linux. Rebuild the command from it.
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]).current_dir(&repo)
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
Each task starts from {} on its own branch ldg/b{id}/<task>{}.\n\
Track it with batch_status (ldg batch status {id}); it keeps running after this session ends.\n\
To be woken when it ends, run `ldg batch wait {id}` as a background shell command (in Claude Code: Bash with \
run_in_background) instead of polling.{}{}{}{}",
        norm.len(), &snap[..12.min(snap.len())],
        if norm.iter().any(|t| !t["depends"].as_array().is_some_and(|d| d.is_empty())) {
            "; a task with `depends` instead starts from its dependencies' work, and runs only after they pass"
        } else { "" },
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
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut st);
        let _ = save_state(&self.dir, &st);
    }
    fn get(&self, ptr: &str) -> Value {
        self.st.lock().unwrap_or_else(|e| e.into_inner()).pointer(ptr).cloned().unwrap_or(Value::Null)
    }
}

/// Pick the next runnable task index from the queue, or None when nothing can run right now.
/// A task whose dependency failed, errored or was skipped is marked skipped (with the reason)
/// and dropped from the queue, never run — so a failed dependency skips its dependents
/// transitively. A task whose dependencies have not all passed yet stays queued. The caller
/// sleeps and retries when this returns None with tasks still queued: progress is guaranteed,
/// because a task with no dependencies is always eligible, and a dependency that fails skips
/// everything waiting on it instead of leaving it blocked forever.
fn take_eligible(sh: &Shared, queue: &Mutex<VecDeque<usize>>) -> Option<usize> {
    let statuses: std::collections::HashMap<String, String> = {
        let st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
        st["tasks"].as_array().into_iter().flatten()
            .filter_map(|t| Some((t["id"].as_str()?.to_string(), t["status"].as_str().unwrap_or("").to_string())))
            .collect()
    };
    let mut to_skip: Vec<(usize, String)> = vec![];
    let mut chosen: Option<usize> = None;
    {
        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
        for &idx in q.iter() {
            let t = sh.get(&format!("/tasks/{idx}"));
            if let Some(blocker) = blocked_by_value(&t, &statuses) {
                let how = statuses.get(&blocker).map(String::as_str).unwrap_or("failed");
                to_skip.push((idx, format!("depends on {blocker}, which {how}")));
            } else if chosen.is_none() && deps_passed(&t, &statuses) {
                chosen = Some(idx);
            }
        }
        for (idx, _) in &to_skip {
            q.retain(|&x| x != *idx);
        }
        if let Some(idx) = chosen {
            q.retain(|&x| x != idx);
        }
    }
    for (idx, reason) in to_skip {
        sh.update(|s| {
            s["tasks"][idx]["status"] = "skipped".into();
            s["tasks"][idx]["reason"] = reason.into();
            s["tasks"][idx]["finished"] = now().into();
        });
    }
    chosen
}

/// Mark queued tasks whose dependency already failed, errored or was skipped as skipped.
/// Used once, when the runner finishes, for tasks that never reached a slot.
fn skip_blocked(sh: &Shared) {
    let statuses: std::collections::HashMap<String, String> = {
        let st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
        st["tasks"].as_array().into_iter().flatten()
            .filter_map(|t| Some((t["id"].as_str()?.to_string(), t["status"].as_str().unwrap_or("").to_string())))
            .collect()
    };
    let mut to_skip: Vec<(usize, String)> = vec![];
    {
        let st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
        for (i, t) in st["tasks"].as_array().into_iter().flatten().enumerate() {
            if t["status"] == "queued" && let Some(blocker) = blocked_by_value(t, &statuses) {
                let how = statuses.get(&blocker).map(String::as_str).unwrap_or("failed");
                to_skip.push((i, format!("depends on {blocker}, which {how}")));
            }
        }
    }
    for (idx, reason) in to_skip {
        sh.update(|s| {
            s["tasks"][idx]["status"] = "skipped".into();
            s["tasks"][idx]["reason"] = reason.into();
            s["tasks"][idx]["finished"] = now().into();
        });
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
                let wt = match make_slot(repo, id, slot, shared.get("/snapshot").as_str().unwrap_or("")) {
                    Ok(wt) => wt,
                    Err(e) => {
                        shared.update(|st| st["error"] = format!("slot {slot}: {e:#}").into());
                        return;
                    }
                };
                loop {
                    let asked_left = requeue_answered(shared, queue);
                    let added = ingest_incoming(shared, queue);
                    let Some(i) = take_eligible(shared, queue) else {
                        if asked_left || added {
                            std::thread::sleep(std::time::Duration::from_secs(5)); // a task waits for an answer
                            continue;
                        }
                        if queue.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
                            break;
                        }
                        // Nothing is runnable, but tasks remain: they all wait on a dependency
                        // still running (or asked) on another slot. Sleep and re-check; do not spin.
                        std::thread::sleep(std::time::Duration::from_secs(5));
                        continue;
                    };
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

    // A final sweep: tasks handed in after the slots emptied are still appended to the state so they show up
    // (as "not_started") rather than vanishing; only tasks that arrive after the batch is marked finished are
    // left as files in incoming/ for the next run to report on.
    let _ = ingest_incoming(&shared, &queue);
    // Any task still queued whose dependency failed is skipped, not left queued forever.
    skip_blocked(&shared);

    shared.update(|st| {
        st["state"] = "finished".into();
        st["finished"] = now().into();
        let mut ns = vec![];
        for t in st["tasks"].as_array().into_iter().flatten() {
            if t["status"] == "queued" {
                ns.push(t["id"].as_str().unwrap_or("?").to_string());
            }
        }
        if !ns.is_empty() {
            st["not_started"] = json!({"tasks": ns,
                "note": "handed in after the runner finished; start a new batch to run them".to_string()});
        }
    });
    let st = shared.st.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let c = counts(&st);
    handoff::notify(&format!("batch {id} finished: {} passed, {} failed of {}", c.passed, c.failed + c.error, c.total));
    Ok(())
}

/// Tasks handed in after the batch started: each `incoming/<stamp>-<pid>.json` (written by `add`) holds a
/// `{tasks}` array already normalised by `add`. They are appended to the state (status `queued`) and their
/// indexes pushed to the back of the queue, in file order so the first handed in runs first. Returns whether
/// any were ingested (the loop uses it to keep going rather than finishing).
fn ingest_incoming(sh: &Shared, queue: &Mutex<VecDeque<usize>>) -> bool {
    let inc = sh.dir.join("incoming");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&inc).into_iter().flatten().flatten()
        .map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    if files.is_empty() { return false; }
    files.sort(); // names start with a timestamp, so earliest first
    let dir = sh.dir.clone();
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
    let mut sh = sh.st.lock().unwrap_or_else(|e| e.into_inner());
    let mut any = false;
    for p in files {
        let raw = match std::fs::read_to_string(&p) { Ok(r) => r, Err(_) => continue };
        let v: Value = match serde_json::from_str(&raw) { Ok(v) => v, Err(_) => continue };
        let tasks = match v["tasks"].as_array() { Some(t) => t, None => continue };
        for t in tasks {
            let base = sh.pointer_mut("/tasks").and_then(|x| x.as_array_mut());
            if let Some(arr) = base {
                let new_index = arr.len();
                arr.push(t.clone());
                q.push_back(new_index);
                any = true;
            }
        }
        let _ = std::fs::remove_file(&p); // picked up; drop the file so it is not ingested again
    }
    if any {
        let _ = save_state(&dir, &sh);
    }
    any
}

/// Tasks parked with a question (status `asked`) whose question is answered, or decided by default because nobody
/// watches the batch or the answer timeout passed: back to the front of the queue. Returns whether any task still
/// waits for an answer.
fn requeue_answered(sh: &Shared, queue: &Mutex<VecDeque<usize>>) -> bool {
    let mut q = queue.lock().unwrap_or_else(|e| e.into_inner()); // held throughout: two slots must not requeue the same task
    let st = sh.st.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let timeout = st["answer_timeout_s"].as_u64().unwrap_or(crate::question::ANSWER_TIMEOUT_S);
    let mut waiting = false;
    for (i, t) in st["tasks"].as_array().into_iter().flatten().enumerate() {
        if t["status"] != "asked" {
            continue;
        }
        let tid = t["id"].as_str().unwrap_or("");
        let n = t["questions_asked"].as_u64().unwrap_or(1) as usize;
        let Some(answer) = crate::question::poll(&sh.dir, tid, n, timeout) else {
            waiting = true;
            continue;
        };
        let rec = crate::question::history(&sh.dir, tid).into_iter().find(|x| x["n"] == n).unwrap_or_default();
        sh.update(|s| {
            s["tasks"][i]["status"] = "queued".into();
            if rec["add_to_context"] == true && answer.is_string() {
                let c = s["context"].as_str().unwrap_or("").trim().to_string();
                s["context"] = format!("{c}\n\nA question another task asked, with its answer (it applies to you too):\n\
QUESTION: {}\nANSWER: {}", rec["question"].as_str().unwrap_or(""), answer.as_str().unwrap_or("")).trim().into();
            }
        });
        q.push_front(i);
    }
    waiting
}

fn make_slot(repo: &Path, id: &str, slot: usize, snap: &str) -> Result<PathBuf> {
    let name = format!("{}-b{id}-{slot}", repo.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or("repo".into()));
    let wt = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg/worktrees").join(name);
    let parent = wt.parent().ok_or_else(|| anyhow::anyhow!("no parent dir for worktree path"))?;
    std::fs::create_dir_all(parent)?;
    git(repo, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy(), snap])?;
    Ok(wt)
}

/// How a task's branch is based: ready on a base commit, or blocked because its dependencies
/// cannot be combined.
enum BaseSetup {
    Ready(String),
    Conflict(String),
}

/// The ref a dependency contributes to a dependent's base: its branch head, or its commit when
/// the branch is gone. None when the dependency produced no changes (a read task, or an edit
/// task that changed nothing): it contributes nothing to the base.
fn dep_head(repo: &Path, bid: &str, dep: &Value) -> Option<String> {
    let branch = format!("ldg/b{bid}/{}", dep["id"].as_str().unwrap_or(""));
    if git(repo, &["rev-parse", "--verify", "-q", &format!("{branch}^{{commit}}")]).is_ok() {
        return Some(branch);
    }
    dep["commit"].as_str().filter(|c| !c.is_empty()).and_then(|c| {
        git(repo, &["rev-parse", "--verify", "-q", &format!("{c}^{{commit}}")]).ok().map(|_| c.to_string())
    })
}

/// Check out the task's branch in `wt` on top of its base and return that base commit.
/// No dependencies: the batch snapshot. Otherwise the first dependency's head, with further
/// dependencies merged in order. Merge, not cherry-pick: a dependency branch can hold several
/// commits (a parked question commit plus the final one, or its own merge commit), and a merge
/// combines whole branches, including their history — cherry-picking one commit would lose the
/// rest. The task's own commit then sits on top of the merged base, so `batch_merge` can still
/// cherry-pick it (its diff is only its own changes) once its dependencies are merged.
/// A merge conflict returns `Conflict` naming the dependencies and the files; the worktree is
/// left on the first dependency's head with the merge aborted.
fn setup_base(wt: &Path, repo: &Path, bid: &str, tid: &str, deps: &[String], tasks: &[Value],
              snap: &str) -> Result<BaseSetup> {
    let branch = format!("ldg/b{bid}/{tid}");
    let mut heads: Vec<(String, String)> = vec![];
    for d in deps {
        let Some(dep) = tasks.iter().find(|t| t["id"].as_str() == Some(d)) else { continue }; // validated at start/add
        if let Some(r) = dep_head(repo, bid, dep) {
            heads.push((d.clone(), r));
        }
    }
    let Some((_, first)) = heads.first() else {
        git(wt, &["checkout", "-q", "-f", "-B", &branch, snap])?;
        git(wt, &["clean", "-fdq"])?;
        return Ok(BaseSetup::Ready(snap.to_string()));
    };
    git(wt, &["checkout", "-q", "-f", "-B", &branch, first])?;
    git(wt, &["clean", "-fdq"])?; // untracked files from the slot's previous task must not block the merges
    for (dep, r) in &heads[1..] {
        if git(wt, &["-c", "user.name=ldg (local model)", "-c", "user.email=ldg@localhost",
                     "merge", "-q", "--no-edit", r]).is_err() {
            let files = git(wt, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            let _ = git(wt, &["merge", "--abort"]);
            return Ok(BaseSetup::Conflict(format!(
                "cannot combine dependencies {} and {dep}: merge conflict in {}",
                heads[0].0,
                files.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(", "))));
        }
    }
    Ok(BaseSetup::Ready(git(wt, &["rev-parse", "HEAD"])?))
}

fn run_task(cfg: &Config, sh: &Shared, wt: &Path, slot: usize, i: usize) -> Result<()> {
    let st = sh.st.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let t = &st["tasks"][i];
    let (bid, tid) = (st["id"].as_str().unwrap_or(""), t["id"].as_str().unwrap_or(""));
    let branch = format!("ldg/b{bid}/{tid}");
    let snap = st["snapshot"].as_str().unwrap_or("");
    let repo = PathBuf::from(st["repo"].as_str().unwrap_or(""));
    let deps: Vec<String> = dep_ids(&t["depends"]);
    // A task that asked and got its answer goes on from its own work in progress (committed on its branch when it
    // was parked, since this slot's worktree is reused): check that out and unstage it, so the worker sees its
    // edits as changes. The base it was set up on is stored in the state (recomputing it would make a new
    // merge commit); resetting to the snapshot instead would make its dependencies' edits look like its own.
    // Otherwise a fresh start: the snapshot, or its dependencies' work (see setup_base).
    let history = crate::question::history(&sh.dir, tid);
    let resumed = !history.is_empty();
    let base_commit: String;
    if resumed {
        git(wt, &["checkout", "-q", "-f", &branch])?;
        base_commit = t["base"].as_str().map(String::from).unwrap_or_else(|| snap.to_string());
        git(wt, &["reset", "-q", &base_commit])?;
    } else {
        match setup_base(wt, &repo, bid, tid, &deps, st["tasks"].as_array().map(|a| a.as_slice()).unwrap_or(&[]), snap)? {
            BaseSetup::Ready(b) => base_commit = b,
            BaseSetup::Conflict(reason) => {
                // The task never ran a worker: skip it, and anything waiting on it, with the reason.
                sh.update(|s| {
                    s["tasks"][i]["status"] = "skipped".into();
                    s["tasks"][i]["reason"] = reason.into();
                    s["tasks"][i]["finished"] = now().into();
                });
                return Ok(());
            }
        }
    }
    let tools = crate::tools::Tools::for_run(&st["tools"], wt, st["repo"].as_str().map(Path::new))?;
    sh.update(|s| {
        s["tasks"][i]["status"] = "running".into();
        s["tasks"][i]["started"] = now().into();
        s["tasks"][i]["slot"] = slot.into();
        s["tasks"][i]["branch"] = branch.clone().into();
        s["tasks"][i]["base"] = base_commit.clone().into();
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
    let task_text = if resumed {
        crate::question::resume_prompt(t["task"].as_str().unwrap_or(""), &history,
                                       history.last().and_then(|h| h["report"].as_str()).unwrap_or(""))
    } else {
        t["task"].as_str().unwrap_or("").trim().to_string()
    };
    let may_ask = history.len() < st["max_questions"].as_u64().unwrap_or(crate::question::MAX_QUESTIONS as u64) as usize;
    let base = format!(
        "{}YOUR TASK ({tid}):\n{}\n\n{}{}",
        match st["context"].as_str().unwrap_or("").trim() { "" => String::new(), c => format!("PROJECT CONTEXT:\n{c}\n\n") },
        task_text,
        if checks.is_empty() { String::new() } else {
            format!("ACCEPTANCE: these commands must pass when you are done (run them):\n{}\n\n",
                    checks.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n"))
        } + &if protect.is_empty() { String::new() } else {
            format!("Do not modify, create or delete files matching: {} (the task fails if you do).\n\n", protect.join(", "))
        },
        if deps.is_empty() {
            "This task is one of several independent tasks handled separately: change only what it needs.".to_string()
        } else {
            format!("This task builds on {}: their changes are already in your working tree — do not redo them, \
and change only what this task needs.", deps.join(", "))
        });
    let (mut ok, mut vout, mut report) = (false, String::new(), String::new());
    let (mut turns, mut secs, mut attempts) = (0u64, 0f64, 0u64);
    let mut transcripts = vec![];
    let mut last_status = String::new();
    let mut restored: Option<u64> = None;
    let baseline = if mode != "edit" { None }
        else if resumed { git(wt, &["rev-parse", &format!("{base_commit}^{{tree}}")]).ok() } // its earlier edits count
        else { crate::checkpoint::capture(wt, Some(&artifact_excludes(&sh.dir))) };
    // Retry only a worker that finished on its own: after max_turns, timeout or stuck the same spec fails the
    // same way, so a blind retry rarely helps.
    while attempts < 2 && !ok && (attempts == 0 || delegate::retryable(&last_status)) {
        attempts += 1;
        let prompt = if attempts == 1 { base.clone() } else {
            format!("{base}\n\nA PREVIOUS ATTEMPT DID NOT PASS. Its report:\n{report}\n\nVerification output:\n{vout}\n\n\
Its edits are still in place: inspect the files, find the root cause and fix it.")
        };
        let mut a = json!({"task": prompt, "cwd": wt, "mode": mode, "model": st["model"], "tools": tools.to_value(),
                           "timeout_s": st["timeout_s"].as_u64().unwrap_or(900) / attempts,
                           "max_turns": st["max_turns"].as_u64().unwrap_or(40).div_ceil(attempts),
                           "gpu_wait_s": 86400, /* unattended: wait out other GPU work */ "_source": format!("batch {bid} {tid} attempt {attempts}"),
                           "questions": may_ask,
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
        if let Some(q) = o.question.clone() {
            if crate::question::repeated(&history, &q) {
                last_status = "stuck".into();
                vout = format!("STOPPED: the worker asked again a question that was already answered: {}", q.question);
                ok = false;
                break;
            }
            // how far the work got, for the parent deciding on an answer
            let progress = if checks.is_empty() { String::new() } else {
                let (ok, out) = verify(wt, &checks, &tools);
                format!("{}\n{}", if ok { "passed" } else { "FAILED" }, out.trim())
            };
            let n = history.len() + 1;
            crate::question::post(&sh.dir, tid, n, &q, &o.result, &progress)?;
            return park(sh, wt, i, n, &o, (turns, secs, attempts, transcripts));
        }
        let touched = protected_changes(wt, &protect);
        (ok, vout) = if !touched.is_empty() {
            (false, rejected_protected(&touched))
        } else if baseline.is_some() && crate::checkpoint::capture(wt, Some(&artifact_excludes(&sh.dir))) == baseline {
            (false, handoff::NO_CHANGES.to_string())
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
        // The task's own changes only: a dependent's branch also holds its dependencies' work.
        git(wt, &["diff", "--stat", &format!("{base_commit}..HEAD")]).unwrap_or_default()
    };
    sh.update(|s| {
        let x = &mut s["tasks"][i];
        x["status"] = if ok { "passed" } else { "failed" }.into();
        x["worker_status"] = last_status.into();
        x["restored_turn"] = restored.into();
        x["attempts"] = attempts.into();
        x["turns"] = (turns + t["turns"].as_u64().unwrap_or(0)).into(); // earlier runs, before a question
        x["secs"] = (secs + t["secs"].as_f64().unwrap_or(0.0)).round().into();
        x["finished"] = now().into();
        x["commit"] = commit.into();
        x["diffstat"] = diffstat.trim().into();
        x["assumed"] = json!(crate::question::assumptions(&report)); // kept whole: the report is clipped
        x["report"] = report.trim().chars().take(4000).collect::<String>().into();
        x["verify_output"] = vout.chars().take(4000).collect::<String>().into();
        x["transcripts"] = json!(transcripts);
    });
    Ok(())
}

/// A worker stopped to ask its `n`th question (already posted): keep its edits as a commit on the task branch (the
/// slot's worktree goes to the next task), and set the task aside as `asked` until requeue_answered puts it back.
fn park(sh: &Shared, wt: &Path, i: usize, n: usize, o: &delegate::TaskOutcome,
        (turns, secs, attempts, transcripts): (u64, f64, u64, Vec<String>)) -> Result<()> {
    let tid = sh.get(&format!("/tasks/{i}/id")).as_str().unwrap_or("").to_string();
    let ex = artifact_excludes(&sh.dir);
    let _ = git(wt, &["-c", &format!("core.excludesFile={}", ex.display()), "add", "-A"]);
    git(wt, &["-c", "user.name=ldg (local model)", "-c", "user.email=ldg@localhost", "commit", "-q", "--no-verify",
              "--allow-empty", "-m", &format!("ldg {tid}: work in progress, waiting for an answer")])?;
    sh.update(|s| {
        let x = &mut s["tasks"][i];
        x["status"] = "asked".into();
        x["questions_asked"] = n.into();
        x["worker_status"] = "question".into();
        x["turns"] = (turns + x["turns"].as_u64().unwrap_or(0)).into();
        x["secs"] = (secs + x["secs"].as_f64().unwrap_or(0.0)).round().into();
        x["attempts"] = attempts.into();
        x["report"] = o.result.trim().chars().take(4000).collect::<String>().into();
        let mut tr = x["transcripts"].as_array().cloned().unwrap_or_default();
        tr.extend(transcripts.into_iter().map(Value::from));
        x["transcripts"] = tr.into();
    });
    Ok(())
}

/// The verification failure for an attempt that changed protected files (batch and handoff).
pub(crate) fn rejected_protected(touched: &[String]) -> String {
    format!("REJECTED: you changed protected files, which must stay exactly as given: {}\n\
Restore them and make the change in the code instead.", touched.join(", "))
}

/// Paths changed in the worktree (vs. its checkout) that match a protect glob.
pub(crate) fn protected_changes(wt: &Path, protect: &[String]) -> Vec<String> {
    if protect.is_empty() {
        return vec![];
    }
    let pats: Vec<glob::Pattern> = protect.iter().filter_map(|g| glob::Pattern::new(g).ok()).collect();
    // -z keeps paths verbatim and untrimmed: the git helper trims, which would corrupt each path's first character.
    let out = Command::new("git").args(["status", "--porcelain", "-z", "--untracked-files=all", "--no-renames"])
        .current_dir(wt).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    out.split('\0').filter_map(|e| e.get(3..)).filter(|p| !p.is_empty()).map(str::to_string)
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
    skipped: usize,
    running: usize,
    queued: usize,
    asked: usize,
}

fn counts(st: &Value) -> Counts {
    let mut c = Counts::default();
    for t in st["tasks"].as_array().into_iter().flatten() {
        c.total += 1;
        match t["status"].as_str().unwrap_or("") {
            "passed" => c.passed += 1,
            "failed" => c.failed += 1,
            "error" => c.error += 1,
            "skipped" => c.skipped += 1,
            "running" => c.running += 1,
            "asked" => c.asked += 1,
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
/// Returns the GPU queue entry (1-based position, since-unix-secs) for a batch task, or None.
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
/// Block until the batch (default: latest) stops running, then print its status. See handoff::wait.
pub fn wait(cwd: &Path, id: Option<&str>, max: std::time::Duration) -> Result<String> {
    let dir = find(cwd, id)?;
    let bid = dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let t0 = std::time::Instant::now();
    loop {
        let state = handoff::effective_state(&handoff::load_state(&dir)?);
        if state != "running" && state != "starting" {
            return status(cwd, Some(&bid), None);
        }
        crate::question::touch_lease(&dir);
        let new = crate::question::announce(&dir);
        if !new.is_empty() {
            return Ok(format!("batch {bid}: a worker stopped to ask (its task is parked; the others go on):\n{}\n\n\
Answer with batch_answer {{batch: \"{bid}\", task, answer}} (CLI: ldg batch answer --id {bid} <task> <answer>), or \
\"default\" to let it go on with its default; add_to_context=true also tells the tasks not started yet. Unanswered, it \
goes on with the default after the answer timeout. Then wait again.",
                new.iter().map(|q| format!("- {}", crate::question::describe(q))).collect::<Vec<_>>().join("\n")));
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
    if state == "running" {
        crate::question::touch_lease(&dir); // someone is looking: a question will wait for an answer
    }
    let tasks: Vec<&Value> = st["tasks"].as_array().into_iter().flatten().collect();
    if let Some(tid) = task.filter(|t| !t.is_empty()) {
        let t = tasks.iter().find(|t| t["id"] == tid).with_context(|| format!("no task {tid}"))?;
        let mut o = format!("batch {} task {tid}: {}\n", st["id"].as_str().unwrap_or(""), t["status"].as_str().unwrap_or("?"));
        let deps = dep_ids(&t["depends"]);
        if !deps.is_empty() {
            let _ = writeln!(o, "depends on: {}", deps.join(", "));
        }
        for k in ["branch", "commit", "attempts", "turns", "secs", "worker_status", "error", "reason"] {
            if !t[k].is_null() && t[k] != "" {
                let _ = writeln!(o, "{k}: {}", t[k].as_str().map(String::from).unwrap_or(t[k].to_string()));
            }
        }
        let _ = writeln!(o, "\ntask:\n{}", t["task"].as_str().unwrap_or("").trim());
        for q in crate::question::history(&dir, tid) {
            let a = match &q["answer"] { Value::String(a) => a.clone(), Value::Null => "(not answered yet)".into(),
                                         _ => format!("(went on with the default, {})", q["by"].as_str().unwrap_or("")) };
            let _ = writeln!(o, "\nquestion {}: {}\ndefault: {}\nanswer: {a}", q["n"], q["question"].as_str().unwrap_or(""),
                             q["default"].as_str().unwrap_or(""));
        }
        let assumed: Vec<&str> = t["assumed"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
        if !assumed.is_empty() {
            let _ = writeln!(o, "\ndecided by the worker (ASSUMED; check these):\n{}",
                             assumed.iter().map(|x| format!("- {x}")).collect::<Vec<_>>().join("\n"));
        }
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
    let done = c.passed + c.failed + c.error + c.skipped;
    let started = st["started"].as_u64().unwrap_or(0);
    let end = st["finished"].as_u64().unwrap_or_else(now);
    let el = end.saturating_sub(started);
    let finished_secs: Vec<u64> = tasks.iter().filter_map(|t| Some(t["finished"].as_u64()? - t["started"].as_u64()?)).collect();
    let eta = if !finished_secs.is_empty() && state == "running" {
        let avg = finished_secs.iter().sum::<u64>() / finished_secs.len() as u64;
        let n = st["concurrency"].as_u64().unwrap_or(1).max(1);
        let slots = crate::gpu::Gate::machine().map(|g| g.slots as u64).unwrap_or(1).max(1);
        format!(" · about {} left", fmt_secs(avg * (c.queued + c.running + c.asked) as u64 / n.min(slots)))
    } else { String::new() };
    let mut o = format!("batch {} · {state} · {done}/{} done: {} passed, {} failed{}{} · {} running, {} queued{} · {}{eta}\n",
        st["id"].as_str().unwrap_or(""), c.total, c.passed, c.failed,
        if c.error > 0 { format!(", {} errors", c.error) } else { String::new() },
        if c.skipped > 0 { format!(", {} skipped", c.skipped) } else { String::new() },
        c.running, c.queued, if c.asked > 0 { format!(", {} waiting for an answer", c.asked) } else { String::new() },
        fmt_secs(el));
    let bid = st["id"].as_str().unwrap_or("");
    o += &crate::question::status_section(&dir, &format!("batch_answer {{batch: \"{bid}\", task, answer}} or \
`ldg batch answer --id {bid} <task> <answer>`"), st["answer_timeout_s"].as_u64().unwrap_or(crate::question::ANSWER_TIMEOUT_S));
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
    for (s, label) in [("failed", "failed (verification)"), ("error", "errors"), ("skipped", "skipped"), ("passed", "passed")] {
        let l = list(s);
        if !l.is_empty() {
            let _ = writeln!(o, "{label}: {l}");
        }
    }
    for t in tasks.iter().filter(|t| t["status"] == "skipped") {
        if let Some(r) = t["reason"].as_str().filter(|r| !r.is_empty()) {
            let _ = writeln!(o, "  {} skipped: {r}", t["id"].as_str().unwrap_or("?"));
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
        if t["status"] == "running" || t["status"] == "queued" || t["status"] == "asked" {
            t["status"] = "error".into();
            t["error"] = "batch stopped".into();
        }
    }
    save_state(&dir, &st)?;
    Ok(format!("batch {} stopped", st["id"].as_str().unwrap_or("")))
}

/// The parent answers a parked task's question (`task` may be omitted when only one question is open).
pub fn answer(cwd: &Path, id: Option<&str>, task: Option<&str>, text: &str, add_to_context: bool) -> Result<String> {
    let dir = find(cwd, id)?;
    let state = handoff::effective_state(&handoff::load_state(&dir)?);
    if state != "running" {
        bail!("the batch is {state}: nothing would pick the answer up");
    }
    crate::question::touch_lease(&dir);
    Ok(format!("{}. The task goes back to the front of the queue.",
               crate::question::give(&dir, task.filter(|t| !t.is_empty()), text, "parent", add_to_context)?))
}

/// Write `v` to `dir/incoming/<stamp>-<pid>.json` atomically (a temp file, then rename): the batch runner
/// owns state.json, so other processes hand it new tasks by dropping files it polls, as question.rs does.
fn drop_incoming(dir: &Path, v: &Value) -> Result<PathBuf> {
    let inc = dir.join("incoming");
    std::fs::create_dir_all(&inc)?;
    let name = format!("{}-{}.json", now(), std::process::id());
    let p = inc.join(&name);
    let tmp = inc.join(format!("{}.tmp", name));
    std::fs::write(&tmp, serde_json::to_string_pretty(v)?)?;
    std::fs::rename(&tmp, &p)?;
    Ok(p)
}

/// Add tasks to a running batch (docs: tasks handed in after it started). `tasks` is the `tasks` array of a
/// `batch_start` spec (each a string or `{id?, task, verify?, mode?, protect?, depends?}`). The new ids default to the
/// next free `T<n>` after the ones already in the batch and the ones already waiting in `incoming/`. A new task
/// may depend on any task already in the batch (finished or not) or on an earlier task in the same add;
/// dependencies are validated against that full list. The batch must be running: it is what picks the files up.
/// Returns a confirmation listing the ids handed in.
pub fn add(cwd: &Path, id: Option<&str>, tasks: &Value) -> Result<String> {
    let dir = find(cwd, id)?;
    let st = handoff::load_state(&dir)?;
    let state = handoff::effective_state(&st);
    if state != "running" {
        bail!("the batch is {state}: start a new batch");
    }
    let arr = tasks.as_array().context("tasks must be a list")?;
    // Ids already used by the batch, and ids already waiting in incoming/ (a previous add, not yet picked up).
    let mut taken = BTreeSet::new();
    let mut maxn = 0usize;
    // Tasks a new task may depend on, in batch order: the batch's own tasks, then the ones
    // already waiting in incoming/ (they are ingested before this add's tasks).
    let mut earlier: Vec<(String, Vec<String>)> = vec![];
    for t in st["tasks"].as_array().into_iter().flatten() {
        if let Some(i) = t["id"].as_str() {
            taken.insert(i.to_string());
            earlier.push((i.to_string(), dep_ids(&t["depends"])));
            if let Some(n) = i.strip_prefix('T').and_then(|s| s.parse::<usize>().ok()) {
                maxn = maxn.max(n);
            }
        }
    }
    let inc = dir.join("incoming");
    let mut inc_files: Vec<PathBuf> = std::fs::read_dir(&inc).into_iter().flatten().flatten()
        .map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    inc_files.sort();
    for p in &inc_files {
        let Ok(v) = serde_json::from_str::<Value>(
            &std::fs::read_to_string(p).unwrap_or_default()) else { continue; };
        for t in v["tasks"].as_array().into_iter().flatten() {
            if let Some(i) = t["id"].as_str() {
                taken.insert(i.to_string());
                earlier.push((i.to_string(), dep_ids(&t["depends"])));
                if let Some(n) = i.strip_prefix('T').and_then(|s| s.parse::<usize>().ok()) {
                    maxn = maxn.max(n);
                }
            }
        }
    }
    let norm = normalize_tasks(arr, &mut taken, &mut maxn, &earlier)?;
    drop_incoming(&dir, &json!({"tasks": norm, "added_at": now()}))?;
    let ids = norm.iter().map(|t| t["id"].as_str().unwrap_or("?").to_string()).collect::<Vec<_>>();
    let snap = st["snapshot"].as_str().unwrap_or("").to_string();
    Ok(format!("added {} task(s) to batch {}: {} — they start from the batch's original snapshot {}{}",
               ids.len(), st["id"].as_str().unwrap_or(""), ids.join(", "),
               &snap[..12.min(snap.chars().count())],
               if norm.iter().any(|t| !t["depends"].as_array().is_some_and(|d| d.is_empty())) {
                   "; a task with `depends` instead starts from its dependencies' work, once they pass"
               } else { "" }))
}

/// Mark reviewed; remove leftover worktrees; optionally delete the task branches.
pub fn done(cwd: &Path, id: Option<&str>, delete_branches: bool) -> Result<String> {
    let dir = find(cwd, id)?;
    let mut st = handoff::load_state(&dir)?;
    if handoff::effective_state(&st) == "running" {
        bail!("batch is still running (batch_stop first)");
    }
    let repo = repo_root(cwd)?;
    let bid = st["id"].as_str().unwrap_or("").to_string();
    // A runner that was stopped or crashed never removed its slot worktrees (`git worktree prune` only forgets
    // worktrees whose directory is already gone): remove them, before the branches they have checked out.
    let removed = slot_worktrees(&repo, &bid).into_iter()
        .filter(|wt| git(&repo, &["worktree", "remove", "--force", wt]).is_ok()).count();
    let _ = git(&repo, &["worktree", "prune"]);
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
    Ok(format!("batch {bid} marked reviewed{}{}", if removed > 0 { format!("; {removed} leftover worktree(s) removed") } else { String::new() },
               if delete_branches { format!("; {deleted} branches deleted") } else { String::new() }))
}

/// Worktrees of `repo` that are slots of batch `bid` (named by make_slot: `<repo>-b<bid>-<slot>`).
fn slot_worktrees(repo: &Path, bid: &str) -> Vec<String> {
    let marker = format!("-b{bid}-");
    git(repo, &["worktree", "list", "--porcelain"]).unwrap_or_default().lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .filter(|p| Path::new(p).file_name().and_then(|f| f.to_str()).is_some_and(|f| f.contains(&marker)))
        .map(String::from).collect()
}

/// Batches in this repo not yet marked reviewed: (id, state, "passed/total").
pub fn pending(cwd: &Path) -> Vec<(String, String, String)> {
    let Ok(repo) = repo_root(cwd) else { return vec![] };
    let mut v = vec![];
    for e in std::fs::read_dir(batches_dir(&repo)).into_iter().flatten().flatten() {
        let Ok(st) = handoff::load_state(&e.path()) else { continue; };
        if st["reviewed"] != true {
            let c = counts(&st);
            v.push((st["id"].as_str().unwrap_or("").to_string(), handoff::effective_state(&st),
                    format!("{} passed, {} failed of {}", c.passed, c.failed + c.error, c.total)));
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


    // ------------------------------------------------------------------ strs

    #[test]
    fn strs_returns_single_string_for_string_value() {
        assert_eq!(strs(&json!("hello")), vec!["hello".to_string()]);
        assert_eq!(strs(&json!("  ")), Vec::<String>::new()); // whitespace-only is empty
        assert_eq!(strs(&json!("  trim  ")), vec!["  trim  ".to_string()]); // non-whitespace
    }

    #[test]
    fn strs_returns_array_elements_as_strings() {
        let v = json!(["a", "b", "c"]);
        assert_eq!(strs(&v), vec!["a", "b", "c"]);
    }

    #[test]
    fn strs_filters_non_string_array_elements() {
        let v = json!(["a", 42, null, "b", true, "c"]);
        assert_eq!(strs(&v), vec!["a", "b", "c"]);
    }

    #[test]
    fn strs_returns_empty_for_non_string_and_non_array() {
        assert_eq!(strs(&json!(42)), Vec::<String>::new());
        assert_eq!(strs(&json!(null)), Vec::<String>::new());
        assert_eq!(strs(&json!({})), Vec::<String>::new());
        assert_eq!(strs(&json!([])), Vec::<String>::new());
    }

    // ------------------------------------------------------------------ chrono_id

    #[test]
    fn chrono_id_format_is_sortable_iso_date_time() {
        let id = chrono_id();
        // Format: YYYYMMDD-HHMMSS, i.e. 8 digits, a dash, 6 digits
        assert!(id.len() >= 15, "chrono_id should be at least 15 chars, got {}", id);
        // Should match pattern: 8 digits, dash, 6 digits
        let digits: Vec<char> = id.chars().filter(|c| c.is_ascii_digit()).collect();
        assert_eq!(digits.len(), 14, "chrono_id should have exactly 14 digits, got {}", id);
        // Should contain a dash at position 8
        assert_eq!(id.chars().nth(8), Some('-'), "chrono_id should have dash at position 8, got {}", id);
    }

    #[test]
    fn chrono_id_is_unique_on_consecutive_calls() {
        let id1 = chrono_id();
        std::thread::sleep(std::time::Duration::from_millis(1100)); // 1+ second gap
        let id2 = chrono_id();
        assert_ne!(id1, id2, "chrono_id should be unique on consecutive calls: both got {}", id1);
    }

    // ------------------------------------------------------------------ counts

    #[test]
    fn counts_all_zero_for_empty_tasks() {
        let st = json!({"tasks": []});
        let c = counts(&st);
        assert_eq!(c.total, 0);
        assert_eq!(c.passed, 0);
        assert_eq!(c.failed, 0);
        assert_eq!(c.error, 0);
        assert_eq!(c.running, 0);
        assert_eq!(c.queued, 0);
    }

    #[test]
    fn counts_empty_array_for_missing_tasks_key() {
        let st = json!({});
        let c = counts(&st);
        assert_eq!(c.total, 0);
    }

    #[test]
    fn counts_single_task_per_status() {
        for status in ["passed", "failed", "error", "running", "queued", "unknown"] {
            let c = counts(&json!({"tasks": [{"status": status}]}));
            let got = [c.passed, c.failed, c.error, c.running, c.queued];
            let want = match status {
                "passed" => [1, 0, 0, 0, 0], "failed" => [0, 1, 0, 0, 0], "error" => [0, 0, 1, 0, 0],
                "running" => [0, 0, 0, 1, 0], _ => [0, 0, 0, 0, 1], // anything else is still queued
            };
            assert_eq!((c.total, got), (1, want), "status={status}");
        }
    }

    #[test]
    fn counts_mixed_statuses_correctly() {
        let st = json!({"tasks": [
            {"status": "passed"},
            {"status": "passed"},
            {"status": "failed"},
            {"status": "error"},
            {"status": "running"},
            {"status": "queued"},
            {"status": "unknown"},
        ]});
        let c = counts(&st);
        assert_eq!(c.total, 7);
        assert_eq!(c.passed, 2);
        assert_eq!(c.failed, 1);
        assert_eq!(c.error, 1);
        assert_eq!(c.running, 1);
        assert_eq!(c.queued, 2); // queued + unknown
    }

    #[test]
    fn counts_null_status_is_queued() {
        let st = json!({"tasks": [{"status": null}]});
        let c = counts(&st);
        assert_eq!(c.total, 1);
        assert_eq!(c.queued, 1);
    }

    // ------------------------------------------------------------------ protected_changes

    #[test]
    fn protected_changes_empty_protect_returns_empty() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-empty-protect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.py"), "x").unwrap();
        let changes = protected_changes(&d, &[]);
        assert!(changes.is_empty(), "empty protect should return empty changes, got {:?}", changes);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_no_changes_returns_empty() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-no-changes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.py"), "x").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        // No changes
        let changes = protected_changes(&d, &["a.py".into()]);
        assert!(changes.is_empty(), "no changes should return empty, got {:?}", changes);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_deleted_protected_file_counts_as_change() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-deleted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("protected.txt"), "keep").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        // Delete the protected file
        std::fs::remove_file(d.join("protected.txt")).unwrap();
        let changes = protected_changes(&d, &["protected.txt".into()]);
        eprintln!("DEBUG: d={:?}", d);
        eprintln!("DEBUG: changes={:?}", changes);
        assert_eq!(changes, vec!["protected.txt".to_string()], "deleted protected file should be caught");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_nested_glob_double_star() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("src").join("nested")).unwrap();
        std::fs::write(d.join("src").join("deep.snap"), "x").unwrap();
        std::fs::write(d.join("src").join("nested").join("deep.snap"), "x").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        // Modify both
        std::fs::write(d.join("src").join("deep.snap"), "changed").unwrap();
        std::fs::write(d.join("src").join("nested").join("deep.snap"), "changed").unwrap();
        let changes = protected_changes(&d, &["**/*.snap".into()]);
        assert_eq!(changes.len(), 2);
        assert!(changes.contains(&"src/deep.snap".to_string()));
        assert!(changes.contains(&"src/nested/deep.snap".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_no_protect_globs_returns_empty() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-no-globs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let changes = protected_changes(&d, &[]);
        assert!(changes.is_empty(), "no protect globs => empty");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_unicode_filename() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-unicode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("café.py"), "x").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        std::fs::write(d.join("café.py"), "changed").unwrap();
        let changes = protected_changes(&d, &["café.py".into()]);
        assert!(changes.contains(&"café.py".to_string()), "unicode file should be caught, got {:?}", changes);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_renamed_file_detected() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-renamed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("old.txt"), "x").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        // Rename: delete old, create new
        std::fs::remove_file(d.join("old.txt")).unwrap();
        std::fs::write(d.join("new.txt"), "x").unwrap();
        let changes = protected_changes(&d, &["old.txt".into(), "new.txt".into()]);
        // old.txt is deleted (tracked change), new.txt is untracked
        assert!(changes.contains(&"old.txt".to_string()), "deleted old should be caught");
        assert!(changes.contains(&"new.txt".to_string()), "new file should be caught");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_untracked_not_matching_protect() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-untracked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("keep.txt"), "x").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        // Create untracked file not matching protect
        std::fs::write(d.join("unrelated.py"), "x").unwrap();
        let changes = protected_changes(&d, &["keep.txt".into()]);
        assert!(changes.is_empty(), "untracked file not matching protect should not be caught");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn protected_changes_invalid_glob_ignored() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-invalid-glob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.py"), "x").unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        std::fs::write(d.join("a.py"), "changed").unwrap();
        // Invalid glob is silently ignored (filter_map .ok())
        let changes = protected_changes(&d, &["[invalid".into()]);
        assert!(changes.is_empty(), "invalid glob should not match anything");
        let _ = std::fs::remove_dir_all(&d);
    }

    // ------------------------------------------------------------------ find_wait

    #[test]
    fn done_finds_the_batch_slot_worktrees_only() {
        let d = crate::test_dir("batch-slots");
        let repo = d.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&repo).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "i"]);
        for name in ["repo-b42-0", "repo-b42-1", "repo-b421-0", "other"] {
            g(&["worktree", "add", "-q", "--detach", &d.join(name).to_string_lossy()]);
        }
        let mut found: Vec<String> = slot_worktrees(&repo, "42").iter()
            .map(|p| Path::new(p).file_name().unwrap().to_string_lossy().into_owned()).collect();
        found.sort();
        assert_eq!(found, vec!["repo-b42-0", "repo-b42-1"]);
    }

    #[test]
    fn find_wait_empty_queue_returns_none() {
        let queue: Vec<Holder> = vec![];
        assert_eq!(find_wait(&queue, "any", "bid"), None);
    }

    #[test]
    fn find_wait_prefix_exact_match() {
        let queue = vec![
            Holder { pid: 1, label: "batch abc T1 ".into(), since: 100 },
        ];
        assert_eq!(find_wait(&queue, "abc", "T1"), Some((1, 100)));
    }

    #[test]
    fn find_wait_prefix_with_extra_text() {
        let queue = vec![
            Holder { pid: 1, label: "batch abc T1 some worker text here".into(), since: 100 },
        ];
        assert_eq!(find_wait(&queue, "abc", "T1"), Some((1, 100)));
    }

    #[test]
    fn find_wait_prefix_partial_batch_id_no_match() {
        let queue = vec![
            Holder { pid: 1, label: "batch abc123 T1 ".into(), since: 100 },
        ];
        // "abc" should NOT match "abc123" because prefix is "batch abc T1 " not "batch abc123 T1 "
        assert_eq!(find_wait(&queue, "abc", "T1"), None);
    }

    #[test]
    fn find_wait_first_match_in_queue_order() {
        let queue = vec![
            Holder { pid: 1, label: "batch abc T1 first".into(), since: 100 },
            Holder { pid: 2, label: "batch abc T1 second".into(), since: 200 },
        ];
        // Should return first match (position 1)
        assert_eq!(find_wait(&queue, "abc", "T1"), Some((1, 100)));
    }

    #[test]
    fn find_wait_spaces_in_batch_and_task_ids() {
        let queue = vec![
            Holder { pid: 1, label: "batch batch id T task id ".into(), since: 42 },
        ];
        assert_eq!(find_wait(&queue, "batch id", "T task id"), Some((1, 42)));
    }

    // ------------------------------------------------------------------ find (no batches)

    #[test]
    fn find_returns_error_for_no_batches_in_empty_repo() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-find-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        // No batches exist
        let result = find(&d, None);
        assert!(result.is_err(), "find should error when no batches exist");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("no batches"), "error should mention 'no batches', got: {}", err);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_returns_error_for_non_git_directory() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-find-notgit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let result = find(&d, None);
        assert!(result.is_err(), "find should error for non-git directory");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_returns_latest_batch_when_multiple_exist() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-find-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);

        let batches_dir = d.join(".ldg").join("batches");
        std::fs::create_dir_all(&batches_dir).unwrap();

        // Create batch "aaa" (older)
        let dir_aaa = batches_dir.join("aaa");
        std::fs::create_dir_all(&dir_aaa).unwrap();
        std::fs::write(dir_aaa.join("state.json"), r#"{"id":"aaa"}"#).unwrap();

        // Create batch "zzz" (newer, will be returned)
        let dir_zzz = batches_dir.join("zzz");
        std::fs::create_dir_all(&dir_zzz).unwrap();
        std::fs::write(dir_zzz.join("state.json"), r#"{"id":"zzz"}"#).unwrap();

        let result = find(&d, None).unwrap();
        assert_eq!(result.file_name().unwrap(), "zzz", "should return latest batch");

        let result = find(&d, Some("aaa")).unwrap();
        assert_eq!(result.file_name().unwrap(), "aaa");

        let result = find(&d, Some("zzz")).unwrap();
        assert_eq!(result.file_name().unwrap(), "zzz");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_returns_error_for_nonexistent_batch_id() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-find-nonexist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);

        let result = find(&d, Some("nonexistent"));
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("nonexistent"), "error should mention batch id");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn find_ignores_dirs_without_state_json() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-find-nojson-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);

        let batches_dir = d.join(".ldg").join("batches");
        std::fs::create_dir_all(&batches_dir).unwrap();

        // A dir without state.json should be ignored
        std::fs::create_dir_all(batches_dir.join("nobody")).unwrap();

        // Create a real batch
        let real = batches_dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("state.json"), r#"{"id":"real"}"#).unwrap();

        let result = find(&d, None).unwrap();
        assert_eq!(result.file_name().unwrap(), "real");

        let _ = std::fs::remove_dir_all(&d);
    }

    // ------------------------------------------------------------------ chrono_id edge cases

    #[test]
    fn chrono_id_is_alphanumeric_dash_underscore_safe() {
        let id = chrono_id();
        for c in id.chars() {
            assert!(c.is_ascii_alphanumeric() || c == '-' || c == '_',
                "chrono_id char {:?} is not alphanumeric, dash, or underscore", c);
        }
    }

    // ------------------------------------------------------------------ running_batch

    #[test]
    fn running_batch_returns_none_when_no_batches() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-running-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);
        assert!(running_batch(&d).is_none(), "no running batch in empty repo");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn running_batch_returns_none_when_no_running_batches() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-running-finished-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);

        let batches_dir = d.join(".ldg").join("batches");
        std::fs::create_dir_all(&batches_dir).unwrap();

        // A finished batch
        let finished = batches_dir.join("finished");
        std::fs::create_dir_all(&finished).unwrap();
        std::fs::write(finished.join("state.json"), r#"{"id":"finished","state":"finished"}"#).unwrap();

        assert!(running_batch(&d).is_none(), "no running batch when all finished");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn running_batch_returns_id_of_running_batch() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-running-found-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);

        let batches_dir = d.join(".ldg").join("batches");
        std::fs::create_dir_all(&batches_dir).unwrap();

        // A running batch
        let running = batches_dir.join("running-batch");
        std::fs::create_dir_all(&running).unwrap();
        std::fs::write(running.join("state.json"), format!(r#"{{"id":"running-batch","state":"running","pid":{}}}"#, std::process::id())).unwrap();

        let result = running_batch(&d);
        assert_eq!(result, Some("running-batch".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn running_batch_skips_non_running_batches() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-running-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);

        let batches_dir = d.join(".ldg").join("batches");
        std::fs::create_dir_all(&batches_dir).unwrap();

        // A finished batch
        let finished = batches_dir.join("finished");
        std::fs::create_dir_all(&finished).unwrap();
        std::fs::write(finished.join("state.json"), r#"{"id":"finished","state":"finished"}"#).unwrap();

        // A running batch
        let running = batches_dir.join("running");
        std::fs::create_dir_all(&running).unwrap();
        std::fs::write(running.join("state.json"), format!(r#"{{"id":"running","state":"running","pid":{}}}"#, std::process::id())).unwrap();

        let result = running_batch(&d);
        assert_eq!(result, Some("running".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    // ------------------------------------------------------------------ requeue_answered

    /// A hand-built batch state with one task parked as "asked", plus a Shared pointing at a test dir.
    fn asked_state(dir: &Path) -> (Shared, Value) {
        let st = json!({
            "id": "abc123", "state": "running", "answer_timeout_s": crate::question::ANSWER_TIMEOUT_S,
            "context": "base context",
            "tasks": [
                {"id": "A", "status": "asked", "questions_asked": 1},
                {"id": "B", "status": "queued", "questions_asked": 0},
            ],
        });
        let _ = handoff::save_state(dir, &st);
        (Shared { dir: dir.to_path_buf(), st: Mutex::new(st.clone()) }, st)
    }

    #[test]
    fn requeue_answered_leases_and_no_answer_keeps_task_asked() {
        let dir = crate::test_dir("batch-requeue-leased");
        let sh = asked_state(&dir).0;
        // Someone is watching: the lease is fresh, so an unanswered question keeps the task parked.
        crate::question::touch_lease(&dir);
        crate::question::post(&dir, "A", 1, &crate::question::Question { question: "port?".into(), default: "8080".into() }, "report", "").unwrap();
        let queue: Mutex<VecDeque<usize>> = Mutex::new(VecDeque::new());
        let waiting = requeue_answered(&sh, &queue);
        assert!(waiting, "a task still waits for its answer");
        // Not requeued: the queue is empty and the task is still "asked".
        assert!(queue.lock().unwrap().is_empty());
        assert_eq!(sh.get("/tasks/0/status").as_str().unwrap(), "asked");
    }

    #[test]
    fn requeue_answered_answered_requeues_to_front_and_updates_context() {
        let dir = crate::test_dir("batch-requeue-answered");
        let sh = asked_state(&dir).0;
        crate::question::touch_lease(&dir);
        crate::question::post(&dir, "A", 1, &crate::question::Question { question: "port?".into(), default: "8080".into() }, "report", "").unwrap();
        // The parent answers, with add_to_context so the shared context grows.
        crate::question::give(&dir, Some("A"), "9443", "parent", true).unwrap();
        // A task later in the queue: requeue_answered must put A in front of it.
        let queue: Mutex<VecDeque<usize>> = Mutex::new(VecDeque::new());
        queue.lock().unwrap().push_back(1);
        let waiting = requeue_answered(&sh, &queue);
        assert!(!waiting, "every asked task is answered: none still waiting");
        // A went back to queued and to the front of the queue.
        assert_eq!(sh.get("/tasks/0/status").as_str().unwrap(), "queued");
        let got = queue.lock().unwrap().clone();
        assert_eq!(got.into_iter().collect::<Vec<_>>(), vec![0, 1]);
        // The batch context gained the question and its answer.
        let ctx = sh.get("/context").as_str().unwrap().to_string();
        assert!(ctx.starts_with("base context"), "old context kept: {ctx}");
        assert!(ctx.contains("QUESTION: port?"), "question added to context: {ctx}");
        assert!(ctx.contains("ANSWER: 9443"), "answer added to context: {ctx}");
    }

    #[test]
    fn requeue_answered_unattended_applies_default_at_once() {
        let dir = crate::test_dir("batch-requeue-unattended");
        let sh = asked_state(&dir).0;
        // No lease written: nobody is watching, so the default is applied at once.
        crate::question::post(&dir, "A", 1, &crate::question::Question { question: "port?".into(), default: "8080".into() }, "report", "").unwrap();
        let queue: Mutex<VecDeque<usize>> = Mutex::new(VecDeque::new());
        let waiting = requeue_answered(&sh, &queue);
        assert!(!waiting, "the default is applied: no task keeps waiting");
        assert_eq!(sh.get("/tasks/0/status").as_str().unwrap(), "queued");
        assert_eq!(queue.lock().unwrap().clone().into_iter().collect::<Vec<_>>(), vec![0]);
        // The answer file records the default; add_to_context was not set, so the context stays untouched.
        assert_eq!(crate::question::history(&dir, "A")[0]["by"], "default");
        assert_eq!(sh.get("/context").as_str().unwrap(), "base context");
    }

    // ------------------------------------------------------------------ counts

    #[test]
    fn counts_counts_asked_separately_from_queued() {
        let st = json!({"tasks": [
            {"status": "asked"}, {"status": "asked"}, {"status": "queued"}, {"status": "passed"},
        ]});
        let c = counts(&st);
        assert_eq!(c.total, 4);
        assert_eq!(c.asked, 2);
        assert_eq!(c.queued, 1);
        assert_eq!(c.passed, 1);
        assert_eq!(c.failed, 0);
    }

    // ------------------------------------------------------------------ depends

    #[test]
    fn dep_ids_splits_strings_arrays_and_commas() {
        assert_eq!(dep_ids(&json!("T1, T2")), vec!["T1".to_string(), "T2".to_string()]);
        assert_eq!(dep_ids(&json!(["T1", "T2"])), vec!["T1".to_string(), "T2".to_string()]);
        assert_eq!(dep_ids(&json!(["T1, T2"])), vec!["T1".to_string(), "T2".to_string()]);
        assert!(dep_ids(&json!(null)).is_empty());
        assert!(dep_ids(&json!("")).is_empty());
    }

    fn deps_list(items: &[(&str, &[&str])]) -> Vec<(String, Vec<String>)> {
        items.iter().map(|(id, ds)| (id.to_string(), ds.iter().map(|s| s.to_string()).collect())).collect()
    }

    #[test]
    fn check_batch_depends_accepts_earlier_tasks() {
        let ok = deps_list(&[("T1", &[]), ("T2", &["T1"]), ("T3", &["T1", "T2"])]);
        assert!(check_batch_depends(&ok).is_ok());
        assert!(check_batch_depends(&[]).is_ok());
    }

    #[test]
    fn check_batch_depends_rejects_unknown_later_self_and_cycles() {
        let unknown = deps_list(&[("T1", &["T9"])]);
        assert!(check_batch_depends(&unknown).unwrap_err().to_string().contains("not a task in the batch"));
        let later = deps_list(&[("T1", &["T2"]), ("T2", &[])]);
        assert!(check_batch_depends(&later).unwrap_err().to_string().contains("not an earlier task"));
        let self_dep = deps_list(&[("T1", &["T1"])]);
        assert!(check_batch_depends(&self_dep).unwrap_err().to_string().contains("cycle"));
        let cycle = deps_list(&[("T1", &["T2"]), ("T2", &["T1"])]);
        assert!(check_batch_depends(&cycle).unwrap_err().to_string().contains("cycle"));
    }

    #[test]
    fn normalize_tasks_keeps_depends_and_rejects_bad_depends() {
        let mut taken = BTreeSet::new();
        let mut next = 0usize;
        let norm = normalize_tasks(json!([
            {"id": "T1", "task": "add tests"},
            {"id": "T2", "task": "use the tests", "depends": ["T1"]},
            {"id": "T3", "task": "also use them", "depends": "T1, T2"},
        ]).as_array().unwrap(), &mut taken, &mut next, &[]).unwrap();
        assert_eq!(norm[0]["id"], "T1");
        assert_eq!(norm[1]["id"], "T2");
        assert_eq!(norm[1]["depends"], json!(["T1"]));
        assert_eq!(norm[2]["depends"], json!(["T1", "T2"]));
        // Unknown, later and self dependencies are rejected.
        let mut taken = BTreeSet::new();
        let mut next = 0usize;
        let err = normalize_tasks(json!([{"task": "x", "depends": ["T9"]}]).as_array().unwrap(),
            &mut taken, &mut next, &[]).unwrap_err().to_string();
        assert!(err.contains("not a task in the batch"), "{err}");
        let mut taken = BTreeSet::new();
        let mut next = 0usize;
        let err = normalize_tasks(json!([{"task": "x", "depends": ["T2"]}, {"task": "y"}]).as_array().unwrap(),
            &mut taken, &mut next, &[]).unwrap_err().to_string();
        assert!(err.contains("not an earlier task"), "{err}");
    }

    #[test]
    fn normalize_tasks_validates_depends_against_earlier_batch_tasks() {
        // add() passes the batch's existing tasks as `earlier`.
        let earlier = deps_list(&[("T1", &[]), ("T2", &["T1"])]);
        let mut taken: BTreeSet<String> = ["T1", "T2"].iter().map(|s| s.to_string()).collect();
        let mut next = 2usize;
        let norm = normalize_tasks(json!([{"task": "build on both", "depends": ["T1", "T2"]}]).as_array().unwrap(),
            &mut taken, &mut next, &earlier).unwrap();
        assert_eq!(norm[0]["id"], "T3");
        assert_eq!(norm[0]["depends"], json!(["T1", "T2"]));
        let mut taken: BTreeSet<String> = ["T1", "T2"].iter().map(|s| s.to_string()).collect();
        let mut next = 2usize;
        let err = normalize_tasks(json!([{"task": "x", "depends": ["T9"]}]).as_array().unwrap(),
            &mut taken, &mut next, &earlier).unwrap_err().to_string();
        assert!(err.contains("not a task in the batch"), "{err}");
    }

    #[test]
    fn blocked_by_value_and_deps_passed() {
        let mut statuses = std::collections::HashMap::new();
        statuses.insert("T1".to_string(), "passed".to_string());
        statuses.insert("T2".to_string(), "failed".to_string());
        statuses.insert("T3".to_string(), "queued".to_string());
        let t = json!({"depends": ["T1"]});
        assert_eq!(blocked_by_value(&t, &statuses), None);
        assert!(deps_passed(&t, &statuses));
        let t = json!({"depends": ["T2"]});
        assert_eq!(blocked_by_value(&t, &statuses), Some("T2".to_string()));
        assert!(!deps_passed(&t, &statuses));
        let t = json!({"depends": ["T3"]});
        assert_eq!(blocked_by_value(&t, &statuses), None); // still pending: not blocked, not passed
        assert!(!deps_passed(&t, &statuses));
        let t = json!({"depends": ["T9"]}); // handed in but not ingested yet
        assert_eq!(blocked_by_value(&t, &statuses), None);
        assert!(!deps_passed(&t, &statuses));
        let t = json!({"depends": []});
        assert!(deps_passed(&t, &statuses));
    }

    #[test]
    fn take_eligible_runs_ready_skips_blocked_and_waits_on_pending() {
        let dir = crate::test_dir("batch-take-eligible");
        std::fs::create_dir_all(&dir).unwrap();
        let st = json!({
            "id": "btest", "state": "running",
            "tasks": [
                {"id": "T0", "task": "fails", "status": "failed"},
                {"id": "T1", "task": "passes", "status": "passed"},
                {"id": "T2", "task": "uses T1", "status": "queued", "depends": ["T1"]},
                {"id": "T3", "task": "uses T0", "status": "queued", "depends": ["T0"]},
                {"id": "T4", "task": "uses T2", "status": "queued", "depends": ["T2"]},
            ],
        });
        handoff::save_state(&dir, &st).unwrap();
        let sh = Shared { dir: dir.clone(), st: Mutex::new(st) };
        let queue: Mutex<VecDeque<usize>> = Mutex::new(vec![2usize, 3, 4].into_iter().collect());
        assert_eq!(take_eligible(&sh, &queue), Some(2), "T2's dependency passed: runnable");
        // T3 was skipped (its dependency failed); T4 stays queued, waiting on T2.
        assert_eq!(sh.get("/tasks/3/status").as_str().unwrap(), "skipped");
        assert!(sh.get("/tasks/3/reason").as_str().unwrap().contains("T0"), "reason names the failed dependency");
        assert_eq!(queue.lock().unwrap().clone().into_iter().collect::<Vec<_>>(), vec![4]);
        assert_eq!(take_eligible(&sh, &queue), None, "T4 waits on T2, which has not passed yet");
        assert_eq!(sh.get("/tasks/4/status").as_str().unwrap(), "queued");
    }

    /// A git repo with one committed file, plus `wt` as a detached worktree at the snapshot.
    /// Returns (repo, worktree, snapshot commit).
    fn chain_repo(dir: &Path) -> (PathBuf, PathBuf, String) {
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(dir).output().unwrap(); };
        g(&["init", "-q"]);
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "base file"]);
        let snap = git(dir, &["rev-parse", "HEAD"]).unwrap();
        let wt = dir.join("wt");
        g(&["worktree", "add", "-q", "--detach", &wt.to_string_lossy(), &snap]);
        (dir.to_path_buf(), wt, snap)
    }

    /// A branch `ldg/btest/<tid>` from `snap` that writes `content` to `file` and commits it.
    fn chain_branch(repo: &Path, snap: &str, tid: &str, file: &str, content: &str) {
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(repo).output().unwrap(); };
        g(&["checkout", "-q", "-B", &format!("ldg/btest/{tid}"), snap]);
        std::fs::write(repo.join(file), content).unwrap();
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", tid]);
        g(&["checkout", "-q", "--detach", snap]);
    }

    #[test]
    fn setup_base_chains_one_and_two_dependencies() {
        let dir = crate::test_dir("batch-setup-base");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (repo, wt, snap) = chain_repo(&dir);
        chain_branch(&repo, &snap, "T1", "a.txt", "a\n");
        chain_branch(&repo, &snap, "T2", "b.txt", "b\n");
        let tasks = vec![json!({"id": "T1"}), json!({"id": "T2"})];
        // One dependency: the base is that dependency's branch head, with its file present.
        let base = match setup_base(&wt, &repo, "test", "T3", &["T1".to_string()], &tasks, &snap).unwrap() {
            BaseSetup::Ready(b) => b,
            BaseSetup::Conflict(r) => panic!("unexpected conflict: {r}"),
        };
        assert_eq!(base, git(&repo, &["rev-parse", "ldg/btest/T1"]).unwrap());
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "a\n");
        assert!(!wt.join("b.txt").exists());
        // Two dependencies: both files present, base is a merge commit of the two heads.
        let base = match setup_base(&wt, &repo, "test", "T4", &["T1".to_string(), "T2".to_string()], &tasks, &snap).unwrap() {
            BaseSetup::Ready(b) => b,
            BaseSetup::Conflict(r) => panic!("unexpected conflict: {r}"),
        };
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(wt.join("b.txt")).unwrap(), "b\n");
        assert!(git(&wt, &["rev-parse", "HEAD^2"]).is_ok(), "base is a merge commit");
        assert_ne!(base, snap);
        // No dependencies: the snapshot, with neither file.
        let base = match setup_base(&wt, &repo, "test", "T5", &[], &tasks, &snap).unwrap() {
            BaseSetup::Ready(b) => b,
            BaseSetup::Conflict(r) => panic!("unexpected conflict: {r}"),
        };
        assert_eq!(base, snap);
        assert!(!wt.join("a.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn setup_base_conflict_between_dependencies_is_reported_not_silent() {
        let dir = crate::test_dir("batch-setup-base-conflict");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (repo, wt, snap) = chain_repo(&dir);
        chain_branch(&repo, &snap, "T1", "base.txt", "from T1\n");
        chain_branch(&repo, &snap, "T2", "base.txt", "from T2\n");
        let tasks = vec![json!({"id": "T1"}), json!({"id": "T2"})];
        let out = setup_base(&wt, &repo, "test", "T3", &["T1".to_string(), "T2".to_string()], &tasks, &snap).unwrap();
        match out {
            BaseSetup::Conflict(r) => {
                assert!(r.contains("T1") && r.contains("T2"), "names both dependencies: {r}");
                assert!(r.contains("base.txt"), "names the conflicting file: {r}");
            }
            BaseSetup::Ready(b) => panic!("conflicting dependencies merged silently onto {b}"),
        }
        // The worktree is left clean on the first dependency's head, merge aborted.
        assert_eq!(std::fs::read_to_string(wt.join("base.txt")).unwrap(), "from T1\n");
        assert!(git(&wt, &["status", "--porcelain"]).unwrap().is_empty(), "no merge left half-done");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn running_batch_handles_malformed_state_json() {
        let d = std::env::temp_dir().join(format!("ldg-batch-test-running-malformed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&d).output().unwrap(); };
        g(&["init", "-q"]);

        let batches_dir = d.join(".ldg").join("batches");
        std::fs::create_dir_all(&batches_dir).unwrap();

        // A batch with bad JSON
        let bad = batches_dir.join("bad");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("state.json"), "not json at all").unwrap();

        // A valid running batch
        let running = batches_dir.join("good");
        std::fs::create_dir_all(&running).unwrap();
        std::fs::write(running.join("state.json"), format!(r#"{{"id":"good","state":"running","pid":{}}}"#, std::process::id())).unwrap();

        let result = running_batch(&d);
        assert_eq!(result, Some("good".to_string()));
        let _ = std::fs::remove_dir_all(&d);
    }

    // ------------------------------------------------------------------ add / ingest_incoming

    /// A hand-built running batch state: two tasks T1, T2, snapshot S, pid = this process so effective_state is
    /// "running". `dir` is a git repo so `find` resolves it; the batch dir and its state.json are created under
    /// `.ldg/batches/btest/`.
    fn running_batch_state(dir: &Path) -> (Shared, Mutex<VecDeque<usize>>, Value) {
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(dir).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "i"]);
        let bdir = dir.join(".ldg").join("batches").join("btest");
        std::fs::create_dir_all(&bdir).unwrap();
        let st = json!({
            "id": "btest", "kind": "batch", "state": "running", "pid": std::process::id(),
            "snapshot": "abc123deadbeef", "concurrency": 1,
            "tasks": [
                {"id": "T1", "task": "first", "mode": "edit", "status": "running"},
                {"id": "T2", "task": "second", "mode": "edit", "status": "queued"},
            ],
        });
        handoff::save_state(&bdir, &st).unwrap();
        let queue = Mutex::new(vec![1usize].into_iter().collect::<VecDeque<_>>()); // T2 still queued
        (Shared { dir: bdir.to_path_buf(), st: Mutex::new(st.clone()) }, queue, st)
    }

    #[test]
    fn add_writes_incoming_file_with_defaults() {
        let root = crate::test_dir("batch-add-writes");
        let (sh, q, _st) = running_batch_state(&root);
        let tasks = json!([{"task": "third"}, {"id": "Z", "task": "fourth", "mode": "read"}]);
        let out = add(&root, None, &tasks).unwrap();
        assert!(out.contains("T3"), "default id continues the numbering: {out}");
        assert!(out.contains("Z"), "given id kept: {out}");
        assert!(out.contains("snapshot"), "mentions the snapshot: {out}");
        // Exactly one incoming file, holding the two normalised tasks.
        let dir = sh.dir.clone();
        let inc = dir.join("incoming");
        let files: Vec<_> = std::fs::read_dir(&inc).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 1, "one atomic file handed in");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
        let t = v["tasks"].as_array().unwrap();
        assert_eq!(t[0]["id"], "T3");
        assert_eq!(t[0]["status"], "queued");
        assert_eq!(t[1]["id"], "Z");
        // The original batch state was not touched by add (the runner owns it).
        let reloaded = handoff::load_state(&dir).unwrap();
        assert_eq!(reloaded["tasks"].as_array().unwrap().len(), 2);
        let _ = q;
    }

    #[test]
    fn add_rejects_duplicate_id() {
        let root = crate::test_dir("batch-add-dup");
        let (sh, q, _st) = running_batch_state(&root);
        let tasks = json!([{"id": "T2", "task": "duplicate"}]); // T2 already in the batch
        let err = add(&root, None, &tasks).unwrap_err().to_string();
        assert!(err.contains("unique"), "duplicate id rejected: {err}");
        // Nothing was handed in.
        let inc = sh.dir.join("incoming");
        assert!(inc.read_dir().map(|mut d| d.next().is_none()).unwrap_or(true));
        let _ = q;
    }

    #[test]
    fn add_continues_defaults_past_waiting_incoming() {
        let root = crate::test_dir("batch-add-pending");
        let (sh, q, _st) = running_batch_state(&root);
        // A previous add left T3 waiting in incoming/.
        let inc = sh.dir.join("incoming");
        std::fs::create_dir_all(&inc).unwrap();
        std::fs::write(inc.join("1-1.json"), serde_json::to_string_pretty(&json!({"tasks": [
            {"id": "T3", "task": "prev", "mode": "edit", "status": "queued"}]})).unwrap()).unwrap();
        let tasks = json!([{"task": "next"}]);
        let out = add(&root, None, &tasks).unwrap();
        assert!(out.contains("T4"), "defaults skip the id already waiting: {out}");
        let _ = q;
    }

    #[test]
    fn add_to_finished_batch_fails() {
        let root = crate::test_dir("batch-add-finished");
        let g = |args: &[&str]| { Command::new("git").args(args).current_dir(&root).output().unwrap(); };
        g(&["init", "-q"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "i"]);
        let dir = root.join(".ldg").join("batches").join("btest");
        std::fs::create_dir_all(&dir).unwrap();
        let st = json!({"id": "btest", "kind": "batch", "state": "finished",
                        "pid": 0, "snapshot": "abc", "tasks": [{"id": "T1", "status": "passed"}]});
        handoff::save_state(&dir, &st).unwrap();
        let err = add(&root, None, &json!([{"task": "late"}])).unwrap_err().to_string();
        assert!(err.contains("the batch is finished") && err.contains("start a new batch"), "{err}");
    }

    #[test]
    fn ingest_incoming_appends_to_state_and_queue() {
        let root = crate::test_dir("batch-ingest");
        let (sh, queue, _st) = running_batch_state(&root);
        // Hand in two tasks via add (one file with two tasks), then ingest like the runner does.
        add(&root, None, &json!([{"id": "T3", "task": "c"}, {"id": "T4", "task": "d"}])).unwrap();
        let any = ingest_incoming(&sh, &queue);
        assert!(any, "ingest reports it added tasks");
        // The new tasks are appended to the state, in order, as queued.
        let tasks = sh.get("/tasks");
        let arr = tasks.as_array().unwrap();
        assert_eq!(arr.len(), 4, "two new tasks appended");
        assert_eq!(arr[2]["id"], "T3");
        assert_eq!(arr[2]["status"], "queued");
        assert_eq!(arr[3]["id"], "T4");
        // Their indexes are pushed to the back of the queue, after the existing T2.
        let q = queue.lock().unwrap().clone().into_iter().collect::<Vec<_>>();
        assert_eq!(q, vec![1usize, 2, 3], "new tasks go to the back, after T2");
        // The incoming file was consumed.
        assert!(sh.dir.join("incoming").read_dir().unwrap().flatten().count() == 0);
        // The appended state was persisted.
        let reloaded = handoff::load_state(&sh.dir).unwrap();
        assert_eq!(reloaded["tasks"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn ingest_incoming_returns_false_when_empty() {
        let root = crate::test_dir("batch-ingest-empty");
        let (sh, queue, _st) = running_batch_state(&root);
        assert!(!ingest_incoming(&sh, &queue), "nothing to ingest");
        assert_eq!(sh.get("/tasks").as_array().unwrap().len(), 2, "state unchanged");
    }
}
