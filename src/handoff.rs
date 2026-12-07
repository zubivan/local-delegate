//! Handoff: Claude writes a plan, the local model executes it unattended (surviving the Claude
//! session), and a later frontier session resumes from a report.
//!
//! Layout (per repository):
//!   <repo>/.ldg/runs/<id>/plan.md      the plan, task checkboxes updated as work progresses
//!   <repo>/.ldg/runs/<id>/journal.md   per-task worker reports + verification output
//!   <repo>/.ldg/runs/<id>/state.json   machine-readable state
//!   <repo>/.ldg/runs/<id>/run.log      runner stdout/stderr
//!   ~/.local/state/ldg/worktrees/<repo>-<id>   isolated git worktree on branch ldg/<id>
//! `.ldg/` is added to .git/info/exclude, never to .gitignore.
use crate::{config::Config, delegate};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Turn limit of a task's first attempt. Handoff 20261206-211837: every run that hit 60 turns and passed had first
/// passed its checks by turn 36, and a run that reaches the limit is a warning sign (3 of 8 such were wrong).
/// Checkpoints (crate::checkpoint) keep a passing state reached before the limit.
const DEFAULT_TURNS: u64 = 40;

pub const PLAN_FORMAT: &str = r#"# Handoff: <one-line goal>

Policy: stop        <- optional: stop (default) or continue after a failed task
Turns: 40           <- optional: turn limit per task (default 40)

## Context
Everything a fresh engineer needs: what the project is, what was decided, conventions,
relevant files, pitfalls. The worker sees ONLY this plan, never the conversation.

## Prepare
```sh
cargo fetch          <- optional; run once, unsandboxed, before tasks (fetch deps: workers have no network)
```

## Verify
```sh
cargo test -q        <- run after every task; all lines must exit 0
```

## Tools
path: scripts        <- optional: a directory put first on PATH for workers and checks (repo-relative or absolute)
env: KEY=value       <- optional: set for workers and checks
writable: .cache/x   <- optional: a directory workers may also write to (they can write only under the worktree)

## Tasks

### [ ] T1: Short title
Mode: edit           <- optional: edit (default) or read
Verify: `cargo test -q parser`   <- optional per-task check (in addition to ## Verify)
Precise instructions and acceptance criteria for this step.

### [ ] T2: Next step
Depends: T1          <- optional: run only if T1 succeeded; after a failure only dependents are skipped
Protect: src/**/tests.rs, tests/**   <- optional: globs the worker must not change (the attempt fails if it does)
One coherent, verifiable change per task; order tasks so each builds on the last.
"#;

pub(crate) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub(crate) fn sh_out(cwd: &Path, prog: &str, args: &[&str]) -> Result<String> {
    let o = Command::new(prog).args(args).current_dir(cwd).output().with_context(|| format!("running {prog}"))?;
    if !o.status.success() {
        bail!("{prog} {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

pub(crate) fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    sh_out(cwd, "git", args)
}

// ------------------------------------------------------------------ plan parsing
#[derive(Debug, Clone)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub status: char, // ' ' todo, 'x' done, '!' failed, '~' running, '-' skipped
    pub mode: String,
    pub verify: Vec<String>,
    /// IDs of earlier tasks this one runs only after (a `Depends: T1, T2` line). Empty for
    /// plans that don't use dependencies; a failed or skipped dependency blocks this task.
    pub depends: Vec<String>,
    /// Globs of files the worker must leave as they are (a `Protect: tests/**, *.lock` line); a change to
    /// one fails the attempt, as batch `protect` does.
    pub protect: Vec<String>,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub goal: String,
    pub keep_going: bool,
    /// turn limit of a task's first attempt (`Turns: N` under the title)
    pub max_turns: u64,
    pub context: String,
    pub prepare: Vec<String>,
    pub verify: Vec<String>,
    /// `## Tools` (crate::tools shape): `path: <dir>`, `env: KEY=value`, `writable: <dir>` lines
    pub tools: Value,
    pub tasks: Vec<Task>,
}

fn strip_cmd(s: &str) -> Option<String> {
    let s = s.split("  <-").next().unwrap_or(s); // allow trailing annotations like the template
    let s = s.trim().trim_start_matches("- ").trim().trim_matches('`').trim();
    (!s.is_empty() && !s.starts_with('#') && !s.starts_with("<-")).then(|| s.to_string())
}

/// A command written inline in prose: the first `backticked` span if there is one, else the whole line.
fn inline_cmd(s: &str) -> Option<String> {
    let mut parts = s.splitn(3, '`');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(_), Some(cmd), Some(_)) => strip_cmd(cmd),
        _ => strip_cmd(s),
    }
}

/// Outside a code fence, Prepare/Verify lines are commands only when written as `code`; anything
/// else is prose ("No preparation needed", "All tests must pass") and must never be executed.
fn section_cmd(t: &str, fenced: bool) -> Option<String> {
    if fenced {
        return strip_cmd(t);
    }
    let l = t.trim().trim_start_matches("- ").trim_start_matches("* ").trim();
    l.starts_with('`').then(|| inline_cmd(l)).flatten()
}

pub fn parse_plan(text: &str) -> Result<Plan> {
    let mut p = Plan { goal: String::new(), keep_going: false, max_turns: DEFAULT_TURNS, context: String::new(), prepare: vec![],
                       verify: vec![], tools: Value::Null, tasks: vec![] };
    let mut section = String::new();
    let mut fence = false;
    for (n, line) in text.lines().enumerate() {
        let t = line.trim_end();
        if t.trim_start().starts_with("```") && section != "tasks" && section != "context" {
            fence = !fence;
            continue;
        }
        if !fence {
            if let Some(g) = t.strip_prefix("# ") {
                p.goal = g.trim().trim_start_matches("Handoff:").trim().to_string();
                continue;
            }
            if let Some(h) = t.strip_prefix("## ") {
                section = h.trim().to_lowercase();
                continue;
            }
        }
        if section == "tasks" {
            if let Some(h) = t.strip_prefix("### ") {
                let h = h.trim();
                let (status, rest) = if h.starts_with('[') && h.len() >= 3 && h.as_bytes()[2] == b']' {
                    (h.chars().nth(1).unwrap_or(' '), h[3..].trim())
                } else {
                    bail!("line {}: task heading must look like `### [ ] T1: Title`", n + 1);
                };
                let (id, title) = rest.split_once(':').map(|(a, b)| (a.trim(), b.trim()))
                    .with_context(|| format!("line {}: task heading needs `ID: Title`", n + 1))?;
                p.tasks.push(Task { id: id.into(), title: title.into(), status, mode: "edit".into(),
                                    verify: vec![], depends: vec![], protect: vec![], body: String::new() });
                continue;
            }
            if let Some(task) = p.tasks.last_mut() {
                if let Some(m) = t.trim().strip_prefix("Mode:") {
                    task.mode = m.split_whitespace().next().unwrap_or("edit").to_lowercase();
                } else if let Some(v) = t.trim().strip_prefix("Depends:") {
                    // `<- ...` is the template's annotation, not part of the value
                    let v = v.split("<-").next().unwrap_or("");
                    task.depends.extend(v.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(String::from));
                } else if let Some(v) = t.trim().strip_prefix("Protect:") {
                    let v = v.split("<-").next().unwrap_or("");
                    for g in v.split(',').map(|g| g.trim().trim_matches('`')).filter(|s| !s.is_empty()) {
                        glob::Pattern::new(g).with_context(|| format!("line {}: bad Protect glob {g:?}", n + 1))?;
                        task.protect.push(g.to_string());
                    }
                } else if let Some(v) = t.trim().strip_prefix("Verify:") {
                    task.verify.extend(inline_cmd(v));
                } else {
                    task.body.push_str(t);
                    task.body.push('\n');
                }
            }
            continue;
        }
        match section.as_str() {
            "" => {
                if let Some(v) = t.trim().strip_prefix("Policy:") {
                    p.keep_going = v.trim().starts_with("continue");
                }
                if let Some(v) = t.trim().strip_prefix("Turns:") {
                    p.max_turns = v.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(DEFAULT_TURNS).clamp(5, 200);
                }
            }
            "context" => {
                p.context.push_str(t);
                p.context.push('\n');
            }
            "prepare" => p.prepare.extend(section_cmd(t, fence)),
            "verify" => p.verify.extend(section_cmd(t, fence)),
            "tools" => {
                let line = t.split(" <-").next().unwrap_or("").trim().trim_start_matches(['-', '*']).trim();
                if let Some((k, v)) = line.split_once(':').map(|(k, v)| (k.trim().to_lowercase(), v.trim().trim_matches('`'))) {
                    if p.tools.is_null() { p.tools = json!({}); }
                    match k.as_str() {
                        "path" | "writable" => {
                            if !p.tools[&k].is_array() { p.tools[&k] = json!([]); }
                            p.tools[&k].as_array_mut().unwrap().push(v.into());
                        }
                        "env" => if let Some((ek, ev)) = v.split_once('=') {
                            if !p.tools["env"].is_object() { p.tools["env"] = json!({}); }
                            p.tools["env"][ek.trim()] = ev.trim().into();
                        },
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if p.goal.is_empty() {
        bail!("plan needs a `# Handoff: <goal>` title");
    }
    if p.tasks.is_empty() {
        bail!("plan has no tasks (`## Tasks` with `### [ ] T1: Title` headings)");
    }
    for t in &p.tasks {
        if t.body.trim().is_empty() {
            bail!("task {} has no instructions", t.id);
        }
        if t.mode != "edit" && t.mode != "read" {
            bail!("task {}: Mode must be edit or read", t.id);
        }
    }
    p.context = p.context.trim().to_string();
    Ok(p)
}

/// Rewrite the task checkboxes in the plan text in order.
fn set_statuses(text: &str, statuses: &[char]) -> String {
    let mut i = 0;
    let mut out = String::with_capacity(text.len());
    let mut in_tasks = false;
    for line in text.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            in_tasks = h.trim().eq_ignore_ascii_case("tasks");
        }
        if in_tasks && line.starts_with("### [") && line.len() >= 7 && i < statuses.len() {
            let mut l = line.to_string();
            let st = statuses[i];
            l.replace_range(5..5 + l[5..].chars().next().map(|c| c.len_utf8()).unwrap_or(1), &st.to_string());
            out.push_str(&l);
            i += 1;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

// ------------------------------------------------------------------ run state

/// Whether `task` must not run because one of its `Depends:` targets failed or was skipped.
/// `statuses` maps a task id to "done", "failed" or "skipped"; the runner registers every task it
/// skipped as "skipped" there, so dependency chains are resolved transitively by the caller. Returns the
/// id of the blocking dependency. Pure: unit-tested in isolation.
fn blocked_by(task: &Task, statuses: &std::collections::HashMap<String, String>) -> Option<String> {
    for d in &task.depends {
        match statuses.get(d).map(String::as_str).unwrap_or("") {
            "failed" | "skipped" => return Some(d.to_string()),
            _ => {}
        }
    }
    None
}

/// The distinct `src/...` paths mentioned anywhere in a task's body (title + body text). A path ends at
/// the next whitespace or punctuation; the same path counts once. Pure: unit-tested in isolation.
fn src_paths_in(body: &str) -> Vec<String> {
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut rest = body;
    while let Some(idx) = rest.find("src/") {
        let start = idx + 4; // after `src/`
        // A path runs until the next whitespace or punctuation. `.` is kept so extensions like
        // `.rs` survive, but a trailing `.` (end of a sentence) is dropped.
        let raw: String = rest[start..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
            .collect();
        let token = raw.trim_end_matches('.').to_string();
        // only treat it as a path if the `src/` was not the tail of a longer identifier
        let before = &rest[..idx];
        let ends_word = before.chars().last().map(|c| c.is_alphanumeric() || c == '-' || c == '_').unwrap_or(false);
        if !token.is_empty() && !ends_word {
            seen.insert(format!("src/{token}"));
        }
        rest = &rest[start..];
    }
    seen.into_iter().collect()
}

/// A warning when a single task looks too large for one worker: it mentions more than three distinct
/// `src/...` paths or its body is over 2500 characters. Empty string when the task is fine.
/// Pure: unit-tested in isolation.
pub(crate) fn task_sizing_warning(task: &Task) -> String {
    let big = src_paths_in(&task.body).len() > 3 || task.body.chars().count() > 2500;
    if big { format!("task {} looks large for one worker; consider splitting it", task.id) } else { String::new() }
}

/// All task-sizing warnings for a plan, one per oversized task. Empty for plans that need no warning.
pub(crate) fn task_sizing_warnings(plan: &Plan) -> Vec<String> {
    plan.tasks.iter().map(|t| task_sizing_warning(t)).filter(|s| !s.is_empty()).collect()
}

/// The start message's / validate's note about tasks that look too large for one worker.
/// Empty string when no task trips the threshold.
pub(crate) fn task_sizing_note(plan: &Plan) -> String {
    let w = task_sizing_warnings(plan);
    if w.is_empty() { return String::new(); }
    format!("\n{}", w.join("\n"))
}

pub(crate) fn repo_root(cwd: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"]).context("not inside a git repository")?))
}

fn runs_dir(repo: &Path) -> PathBuf {
    repo.join(".ldg").join("runs")
}

pub(crate) fn exclude_ldg(repo: &Path) {
    let Ok(gd) = git(repo, &["rev-parse", "--git-common-dir"]) else { return };
    let gd = if Path::new(&gd).is_absolute() { PathBuf::from(gd) } else { repo.join(gd) };
    let ex = gd.join("info").join("exclude");
    let cur = std::fs::read_to_string(&ex).unwrap_or_default();
    if !cur.lines().any(|l| l.trim() == ".ldg/") {
        let _ = std::fs::create_dir_all(ex.parent().unwrap());
        let _ = std::fs::write(&ex, format!("{cur}{}.ldg/\n", if cur.ends_with('\n') || cur.is_empty() { "" } else { "\n" }));
    }
}

pub fn load_state(run: &Path) -> Result<Value> {
    Ok(serde_json::from_str(&std::fs::read_to_string(run.join("state.json"))
        .with_context(|| format!("no state.json in {}", run.display()))?)?)
}

pub(crate) fn save_state(run: &Path, st: &Value) -> Result<()> {
    let tmp = run.join("state.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(st)?)?;
    std::fs::rename(tmp, run.join("state.json"))?;
    Ok(())
}

pub(crate) fn alive(pid: u64) -> bool {
    crate::gpu::pid_alive(pid as u32)
}

pub(crate) fn effective_state(st: &Value) -> String {
    let s = st["state"].as_str().unwrap_or("?");
    if (s == "running" || s == "starting") && !alive(st["pid"].as_u64().unwrap_or(0)) {
        "crashed".into()
    } else {
        s.into()
    }
}

/// Commit everything in `repo` (incl. untracked, honouring ignores) into a snapshot commit without
/// touching the user's index or working tree. Returns HEAD itself if the tree is clean.
/// Untracked files at least this big stay out of the snapshot: they are almost never inputs to the task, and a
/// squash merge of the run would commit them (handoff 20261206-211837: a 980 KB photo landed on the branch).
const SNAPSHOT_MAX_UNTRACKED: u64 = 256 * 1024;

/// Commit of HEAD plus the uncommitted work, for runs to start from: (head, snapshot commit, untracked files
/// left out because of their size).
pub(crate) fn snapshot(repo: &Path, excludes: &Path) -> Result<(String, String, Vec<String>)> {
    let head = git(repo, &["rev-parse", "HEAD"]).context("repository has no commits yet")?;
    let idx = std::env::temp_dir().join(format!("ldg-index-{}", std::process::id()));
    let _ = std::fs::remove_file(&idx);
    let run = |args: &[&str]| -> Result<String> {
        let o = Command::new("git").args(args).current_dir(repo).env("GIT_INDEX_FILE", &idx).output()?;
        if !o.status.success() {
            bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr));
        }
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    run(&["read-tree", "HEAD"])?;
    // build artifacts (and .ldg/) stay out, as they do in task commits
    run(&["-c", &format!("core.excludesFile={}", excludes.display()), "add", "-A"])?;
    let mut skipped = vec![];
    for f in run(&["diff", "--cached", "--name-only", "--no-renames", "--diff-filter=A", "HEAD"])?.lines() {
        let size = std::fs::metadata(repo.join(f)).map(|m| m.len()).unwrap_or(0);
        if size >= SNAPSHOT_MAX_UNTRACKED && run(&["rm", "--cached", "-q", "--", f]).is_ok() {
            skipped.push(format!("{f} ({} KB)", size / 1024));
        }
    }
    let tree = run(&["write-tree"])?;
    let _ = std::fs::remove_file(&idx);
    let head_tree = git(repo, &["rev-parse", "HEAD^{tree}"])?;
    if tree == head_tree {
        return Ok((head.clone(), head, skipped));
    }
    let c = sh_out(repo, "git", &["-c", "user.name=ldg", "-c", "user.email=ldg@localhost", "commit-tree", &tree,
                                  "-p", &head, "-m", "ldg: snapshot of uncommitted work at handoff"])?;
    Ok((head, c, skipped))
}

/// The start message's warning about check commands whose programs are not installed (a `Prepare` step may still
/// provide them).
pub(crate) fn missing_note(repo: &Path, checks: &[String], tools: &Value) -> String {
    let m = crate::delegate::missing_programs(repo, checks, &crate::tools::Tools::for_task(tools, repo).unwrap_or_default());
    if m.is_empty() { return String::new(); }
    format!("\nWarning: verify commands use programs not found now: {}. Unless a prepare step installs them, \
those checks will fail.", m.join(", "))
}

/// Refuse to start with provided tools that are not there (crate::tools), instead of failing every task.
pub(crate) fn check_tools(tools: &Value, repo: &Path) -> Result<()> {
    let bad: Vec<String> = crate::tools::Tools::for_task(tools, repo)?.assess().into_iter()
        .filter(|l| l.starts_with("missing")).collect();
    if !bad.is_empty() {
        bail!("provided tools are not usable: {}", bad.join("; "));
    }
    Ok(())
}

/// The start message's note about untracked files `snapshot` left out.
pub(crate) fn skipped_note(skipped: &[String]) -> String {
    if skipped.is_empty() { return String::new(); }
    format!("\nNot copied into the run (untracked and over {} KB; commit them first if the tasks need them): {}",
            SNAPSHOT_MAX_UNTRACKED / 1024, skipped.join(", "))
}

// ------------------------------------------------------------------ start
pub struct StartOpts<'a> {
    pub plan_text: String,
    pub cwd: &'a Path,
    pub model: Option<String>,
    pub in_place: bool,
    pub foreground: bool,
    /// Continue an earlier run (`resume`) instead of snapshotting the repo.
    pub resume: Option<ResumeFrom>,
}

/// Where a resumed run starts: the old run's branch, with a failed task's commit applied as uncommitted changes.
pub struct ResumeFrom {
    /// The old run's base, so the new run's diff covers both runs' work.
    pub base: String,
    /// The commit the new branch starts from (the old run's branch).
    pub start: String,
    /// The failed task's commit, applied to the worktree for the worker to continue from.
    pub apply: Option<String>,
}

/// The sentences of the resumed task's note for its earlier work, applied or not.
const RESUME_APPLIED: &str = "Its changes are already in your working tree (uncommitted): continue from them.";
fn resume_not_applied(commit: &str) -> String {
    format!("Its changes could not be applied to the current code: read them with `git show {commit}` and redo what \
still applies.")
}

/// Each `Depends:` id must name a task that comes earlier: one of `earlier` (tasks already in the run)
/// or a task before it in `tasks`. A later, unknown or own id would never be satisfied.
pub(crate) fn check_depends(tasks: &[Task], earlier: &[String]) -> Result<()> {
    let mut seen: Vec<&str> = earlier.iter().map(|s| s.as_str()).collect();
    for t in tasks {
        for d in &t.depends {
            if !seen.contains(&d.as_str()) {
                let later = tasks.iter().any(|x| &x.id == d);
                bail!("task {} depends on {d}, which {}", t.id,
                      if later { "is not an earlier task (dependencies must come first)" } else { "is not a task in the plan" });
            }
        }
        seen.push(&t.id);
    }
    Ok(())
}

pub fn start(cfg: &Config, o: StartOpts) -> Result<String> {
    let plan = parse_plan(&o.plan_text)?;
    check_depends(&plan.tasks, &[])?;
    let repo = repo_root(o.cwd)?;
    check_tools(&plan.tools, &repo)?;
    exclude_ldg(&repo);
    // one active run per repo: they would fight over the GPU anyway
    if let Ok(rd) = std::fs::read_dir(runs_dir(&repo)) {
        for e in rd.flatten() {
            if let Ok(st) = load_state(&e.path()) {
                if effective_state(&st) == "running" {
                    bail!("handoff {} is still running in this repo (ldg handoff stop to cancel)", st["id"]);
                }
            }
        }
    }
    if let Some((b, _, _)) = crate::batch::pending(&repo).into_iter().find(|(_, st, _)| st == "running") {
        bail!("task batch {b} is running in this repo (ldg batch stop to cancel): they would share one GPU");
    }
    let id = sh_out(&repo, "date", &["+%Y%m%d-%H%M%S"])?;
    let run = runs_dir(&repo).join(&id);
    std::fs::create_dir_all(&run)?;
    std::fs::write(run.join("plan.md"), &o.plan_text)?;
    std::fs::write(run.join("journal.md"), format!("# Journal: {}\n\nRun {id}\n", plan.goal))?;

    let branch = format!("ldg/{id}");
    let (head, snap, skipped) = match &o.resume {
        Some(r) => (r.base.clone(), r.start.clone(), vec![]),
        None => snapshot(&repo, &artifact_excludes(&run))?,
    };
    if o.resume.is_some() && o.in_place {
        bail!("a resumed run needs its own worktree (not --in-place)");
    }
    let wt = if o.in_place {
        git(&repo, &["switch", "-c", &branch])?; // note: dirty changes stay in the working tree
        repo.clone()
    } else {
        let name = format!("{}-{id}", repo.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or("repo".into()));
        let wt = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg/worktrees").join(name);
        std::fs::create_dir_all(wt.parent().unwrap())?;
        git(&repo, &["worktree", "add", "-q", "-b", &branch, &wt.to_string_lossy(), &snap])?;
        wt
    };
    if let Some(c) = o.resume.as_ref().and_then(|r| r.apply.as_deref()) {
        // the worker continues from the failed attempt's files; if they no longer apply, it reads them instead
        if git(&wt, &["cherry-pick", "-n", c]).and_then(|_| git(&wt, &["reset", "-q"])).is_err() {
            let _ = git(&wt, &["cherry-pick", "--abort"]);
            let _ = git(&wt, &["reset", "-q", "--hard", "HEAD"]);
            let text = o.plan_text.replace(RESUME_APPLIED, &resume_not_applied(c));
            std::fs::write(run.join("plan.md"), text)?;
        }
    }
    let model = match o.model.as_deref() {
        // Unattended runs favour correctness over speed: use the handoff alias when it is installed.
        None | Some("") => {
            let ol = crate::ollama::Ollama::new(&cfg.ollama, std::time::Duration::from_secs(10));
            if ol.post("/api/show", &json!({"model": cfg.handoff_model})).is_ok() { cfg.handoff_model.clone() }
            else { cfg.model.clone() }
        }
        m => cfg.resolve(m),
    };
    let st = json!({
        "id": id, "goal": plan.goal, "repo": repo, "worktree": wt, "branch": branch, "base": head,
        "snapshot": snap, "model": model, "state": "starting", "started": now(), "pid": 0,
        "tasks": plan.tasks.iter().map(|t| json!({"id": t.id, "title": t.title,
            "status": if t.status == 'x' { "done" } else { "todo" }})).collect::<Vec<_>>(),
    });
    save_state(&run, &st)?;

    if o.foreground {
        run_plan(cfg, &run)?;
        return status(&repo, Some(&id));
    }
    let exe = std::env::current_exe()?;
    let log = std::fs::File::create(run.join("run.log"))?;
    use std::os::unix::process::CommandExt;
    let argv = crate::platform::keep_awake(&exe, &["handoff".into(), "run".into(), run.to_string_lossy().into_owned()], "handoff");
    // argv is the full keep-awake argv: `caffeinate -i <ldg> handoff run <run>` on macOS, or
    // `systemd-inhibit ... <ldg> handoff run <run>` on Linux. Rebuild the command from it.
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..])
        .current_dir(&repo)
        .stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log)
        .process_group(0); // own group: survives the Claude session, killable as a unit
    let child = c.spawn().context("spawning handoff runner")?;
    let pid = child.id();
    let mut child = child;
    std::thread::spawn(move || { let _ = child.wait(); }); // reap it when it ends (the MCP server lives on)
    let mut st = st;
    st["pid"] = pid.into();
    st["state"] = "running".into();
    save_state(&run, &st)?;
    Ok(format!(
        "Handoff {id} started in the background (pid {}), {} tasks, model {model}.\n\
worktree: {}\nbranch:   {branch} (from {})\nplan:     {}\n\
It keeps running after this session ends. Resume later with `ldg handoff status` (or the handoff_status tool).\n\
If this session stays open: run `ldg handoff wait {id}` as a background shell command now (in Claude Code: Bash with \
run_in_background); it exits when the run ends, which wakes this session.{}{}{}",
        pid, plan.tasks.len(), wt.display(), &snap[..12.min(snap.len())], run.join("plan.md").display(), skipped_note(&skipped),
        missing_note(&repo, &plan.verify.iter().chain(plan.tasks.iter().flat_map(|t| &t.verify)).cloned().collect::<Vec<_>>(), &plan.tools),
        task_sizing_note(&plan)))
}

// ------------------------------------------------------------------ runner
pub(crate) fn run_cmd(cwd: &Path, cmd: &str, timeout: Duration, tools: &crate::tools::Tools) -> (bool, String) {
    use std::io::Read;
    let mut c = Command::new("sh");
    c.args(["-c", cmd]).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    tools.apply(&mut c); // checks see the same provided tools as the worker
    let child = c.spawn();
    let Ok(mut child) = child else { return (false, format!("could not run: {cmd}")) };
    let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let h1 = std::thread::spawn(move || { let mut s = String::new(); let _ = so.read_to_string(&mut s); s });
    let h2 = std::thread::spawn(move || { let mut s = String::new(); let _ = se.read_to_string(&mut s); s });
    let t0 = Instant::now();
    let ok = loop {
        if let Ok(Some(s)) = child.try_wait() { break s.success(); }
        if t0.elapsed() > timeout { let _ = child.kill(); let _ = child.wait(); break false; }
        std::thread::sleep(Duration::from_millis(200));
    };
    let out = format!("{}{}", h1.join().unwrap_or_default(), h2.join().unwrap_or_default());
    let tail: String = out.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
    (ok, format!("$ {cmd}\n{tail}"))
}

pub(crate) fn verify(wt: &Path, cmds: &[String], tools: &crate::tools::Tools) -> (bool, String) {
    let mut all = true;
    let mut out = String::new();
    for c in cmds {
        let (ok, o) = run_cmd(wt, c, Duration::from_secs(900), tools);
        all &= ok;
        let _ = writeln!(out, "{o}\n[{}]", if ok { "ok" } else { "FAILED" });
        if !ok { break; }
    }
    (all, out)
}

/// Verification output for an edit task whose worker changed no file: it may have stopped after announcing the
/// work ("Let me write the tests") rather than doing it. Then passing checks prove nothing, so the attempt fails.
pub(crate) const NO_CHANGES: &str = "NO CHANGES: this is an edit task, but the attempt left every file as it was \
(the checks passing proves nothing about this task). Do the work the task asks for: make the edits with your tools, \
then run the checks.";

/// Build artifacts that must never land in a handoff commit, even in repos without a .gitignore.
/// Written per run and combined with the user's global excludes file (which core.excludesFile overrides).
pub(crate) fn artifact_excludes(run: &Path) -> PathBuf {
    let p = run.join("commit-excludes");
    if !p.exists() {
        let mut s = String::from("__pycache__/\n*.pyc\n.pytest_cache/\n.mypy_cache/\n.ruff_cache/\nnode_modules/\n\
target/\ndist/\nbuild/\n.venv/\n*.o\n.DS_Store\n.ldg/\n");
        let global = Command::new("git").args(["config", "--global", "core.excludesFile"]).output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|x| !x.is_empty())
            .unwrap_or_else(|| format!("{}/.config/git/ignore", std::env::var("HOME").unwrap_or_default()));
        let global = global.replacen('~', &std::env::var("HOME").unwrap_or_default(), 1);
        s += &std::fs::read_to_string(global).unwrap_or_default();
        let _ = std::fs::write(&p, s);
    }
    p
}

fn journal(run: &Path, s: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(run.join("journal.md")) {
        let _ = writeln!(f, "{s}");
    }
}

pub(crate) fn notify(msg: &str) {
    if let Some(argv) = crate::platform::notify_cmd("ldg handoff", msg) {
        let _ = Command::new(&argv[0]).args(&argv[1..]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

pub fn run_plan(cfg: &Config, run: &Path) -> Result<()> {
    let mut st = load_state(run)?;
    let wt = PathBuf::from(st["worktree"].as_str().context("worktree")?);
    let model = st["model"].as_str().unwrap_or("").to_string();
    let mut text = std::fs::read_to_string(run.join("plan.md"))?;
    let plan = parse_plan(&text)?;
    let mut statuses: Vec<char> = plan.tasks.iter().map(|t| t.status).collect();
    st["state"] = "running".into();
    st["pid"] = std::process::id().into(); // the runner itself (caffeinate is its parent, same group)
    save_state(run, &st)?;

    // the plan's ## Tools plus ~/.config/ldg/tools.json, for workers and for prepare/verify commands
    let tools = crate::tools::Tools::for_run(&plan.tools, &wt, st["repo"].as_str().map(Path::new))?;
    let tools_value = tools.to_value(); // absolute paths for the workers
    for c in &plan.prepare {
        let (ok, out) = run_cmd(&wt, c, Duration::from_secs(1800), &tools);
        journal(run, &format!("\n## Prepare\n```\n{out}\n```"));
        if !ok {
            st["state"] = "stopped".into();
            st["error"] = format!("prepare command failed: {c}").into();
            st["finished"] = now().into();
            save_state(run, &st)?;
            notify(&format!("{}: prepare failed", st["id"].as_str().unwrap_or("")));
            return Ok(());
        }
    }

    let mut progress = String::new();
    // A status per task id, as the runner learns them: "done", "failed" or "skipped". `blocked_by` reads
    // this to skip a task whose `Depends:` target failed or was skipped; skipped tasks are registered here
    // so a chain of dependencies (T3→T2→T1, T1 failed) is resolved transitively to the original failure.
    let mut dep_status: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // A plan that uses `Depends:` lines skips only the dependents of a failed task and runs the rest;
    // a plan without any such line keeps the old behaviour (Policy stop halts at the first failure).
    let uses_depends = plan.tasks.iter().any(|t| !t.depends.is_empty());
    // `plan` and `statuses` are kept in sync; `take_incoming` appends new tasks to both after each
    // task finishes so queued tasks run in order after the current ones. A while loop over an index
    // (not a `for` over `plan.tasks.iter()`) lets the borrow end between iterations so the vector can
    // be grown.
    let mut plan = plan;
    let mut i = 0usize;
    while i < plan.tasks.len() {
        let t = plan.tasks[i].clone(); // clone so the borrow on plan.tasks ends immediately
        if t.status == 'x' || t.status == '-' {
            let _ = writeln!(progress, "- {} {} (done earlier)", t.id, t.title);
            i += 1;
            continue;
        }
        // A task whose dependency failed or was skipped does not run: it would start from broken code.
        if let Some(blocker) = blocked_by(&t, &dep_status) {
            let reason = format!("depends on {blocker}, which failed");
            statuses[i] = '-';
            text = set_statuses(&text, &statuses);
            std::fs::write(run.join("plan.md"), &text)?;
            dep_status.insert(t.id.clone(), "skipped".into());
            st["tasks"][i] = json!({"id": t.id, "title": t.title, "status": "skipped", "reason": reason.clone()});
            journal(run, &format!("\n## {} {} — skipped: {reason}\n", t.id, t.title));
            let _ = writeln!(progress, "- {} {}: SKIPPED ({reason})", t.id, t.title);
            save_state(run, &st)?;
            i += 1;
            continue;
        }
        statuses[i] = '~';
        text = set_statuses(&text, &statuses);
        std::fs::write(run.join("plan.md"), &text)?;
        st["current"] = t.id.clone().into();
        st["tasks"][i]["status"] = "running".into();
        save_state(run, &st)?;

        let checks: Vec<String> = t.verify.iter().chain(plan.verify.iter()).cloned().collect();
        let mut base_prompt = format!(
            "OVERALL GOAL: {}\n\nPROJECT CONTEXT:\n{}\n\nPROGRESS SO FAR (earlier tasks, already committed):\n{}\n\
YOUR TASK — {}: {}\n{}\n\n{}ACCEPTANCE: {}\nDo only this task; later tasks will be handled separately.",
            plan.goal, plan.context, if progress.is_empty() { "(none yet)\n".into() } else { progress.clone() },
            t.id, t.title, t.body.trim(),
            if t.protect.is_empty() { String::new() } else {
                format!("Do not modify, create or delete files matching: {} (the task fails if you do).\n\n", t.protect.join(", "))
            },
            if checks.is_empty() { "complete the task as described.".into() }
            else { format!("these commands must succeed: {}", checks.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", ")) });

        let mut attempts = 0;
        let mut ok = false;
        let mut last_report = String::new();
        let mut vout = String::new();
        let (mut turns, mut secs) = (0u64, 0f64);
        let mut restored: Option<u64> = None;
        let mut ended: Vec<String> = vec![];
        let task_prompt = base_prompt.clone();
        let mut history = crate::question::history(run, &t.id);
        let baseline = if t.mode == "read" { None } else { crate::checkpoint::capture(&wt, Some(&artifact_excludes(run))) };
        // Retry only a worker that finished on its own and was wrong: then the quoted failure is new information.
        // After max_turns, timeout or stuck the same spec fails the same way (handoff 20261206-211837: 1 of 7 such
        // retries passed, ~1.5 h of GPU); the frontier model has to change the spec or do it.
        while attempts < 2 && !ok && ended.last().is_none_or(|e| crate::delegate::retryable(e)) {
            attempts += 1;
            let prompt = if attempts == 1 { base_prompt.clone() } else {
                format!("{base_prompt}\n\nA PREVIOUS ATTEMPT AT THIS TASK DID NOT PASS. Its report:\n{last_report}\n\n\
Verification output:\n{vout}\n\nInspect the current state of the files (the previous attempt's edits are still there), \
find the root cause and fix it.")
            };
            // the retry gets a smaller budget: if one focused fix doesn't do it, the frontier model should look
            let (timeout_s, max_turns) = if attempts == 1 { (1200, plan.max_turns) } else { (900, plan.max_turns.div_ceil(2)) };
            let a = json!({"task": prompt, "cwd": wt, "mode": t.mode, "model": model,
                           "timeout_s": timeout_s, "max_turns": max_turns,
                           "gpu_wait_s": 86400, /* unattended: wait out other GPU work */ "_source": format!("handoff {} {} attempt {attempts}", st["id"].as_str().unwrap_or(""), t.id),
                           "checkpoint": t.mode != "read", "checkpoint_excludes": artifact_excludes(run), "tools": tools_value,
                           "questions": history.len() < crate::question::MAX_QUESTIONS});
            let o = delegate::task_run(cfg, &a, None)?;
            turns += o.turns;
            secs += o.secs;
            ended.push(o.status.clone());
            last_report = o.result.clone();
            let quoted: String = o.result.trim().lines().map(|l| format!("> {l}\n")).collect();
            journal(run, &format!("\n## {} {} — attempt {attempts} ({} turns, {:.0}s, {})\n\n{quoted}",
                                  t.id, t.title, o.turns, o.secs, o.status));
            if let Some(q) = o.question.clone() {
                if crate::question::repeated(&history, &q) {
                    *ended.last_mut().unwrap() = "stuck".into();
                    (ok, vout) = (false, format!("STOPPED: the worker asked again a question that was already answered: {}", q.question));
                    break;
                }
                // Tasks build on each other, so the run waits here: for an answer if someone watches it, else (or
                // after the timeout) it goes on with the worker's default. The worker's edits stay in place.
                let n = history.len() + 1;
                let state_so_far = if checks.is_empty() || t.mode == "read" { String::new() } else {
                    let (ok, out) = verify(&wt, &checks, &tools);
                    format!("{}\n{}", if ok { "passed" } else { "FAILED" }, out.trim())
                };
                crate::question::post(run, &t.id, n, &q, &o.result, &state_so_far)?;
                st["tasks"][i]["status"] = "asked".into();
                save_state(run, &st)?;
                let answer = loop {
                    if let Some(a) = crate::question::poll(run, &t.id, n, crate::question::ANSWER_TIMEOUT_S) {
                        break a;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                };
                history = crate::question::history(run, &t.id);
                let by = history.last().and_then(|h| h["by"].as_str()).unwrap_or("").to_string();
                journal(run, &format!("\n**Question:** {}\n**Answer** ({by}): {}\n", q.question,
                                      answer.as_str().map(String::from).unwrap_or_else(|| format!("go on with the default ({})", q.default))));
                st["tasks"][i]["status"] = "running".into();
                save_state(run, &st)?;
                // continue with the answer: not a retry, so the attempt doesn't count
                base_prompt = crate::question::resume_prompt(&task_prompt, &history, &o.result);
                ended.pop();
                attempts -= 1;
                continue;
            }
            let touched = crate::batch::protected_changes(&wt, &t.protect);
            (ok, vout) = if !touched.is_empty() { (false, crate::batch::rejected_protected(&touched)) }
                else if t.mode == "read" { (o.status == "success", String::new()) }
                else if baseline.is_some() && crate::checkpoint::capture(&wt, Some(&artifact_excludes(run))) == baseline {
                    (false, NO_CHANGES.to_string())
                } else { verify(&wt, &checks, &tools) };
            crate::progress::annotate(&o.transcript, json!({"type": "ldg_grade", "source": "handoff verify",
                                                            "passed": ok, "output": vout.chars().take(4000).collect::<String>()}));
            // the worker may have passed the checks earlier and broken them later: keep that earlier state
            if !ok && t.mode != "read" && !o.checkpoints.is_empty() {
                let name = format!("{}-{}", st["id"].as_str().unwrap_or(""), t.id);
                if let Some((turn, out)) = crate::checkpoint::recover(&wt, &o.checkpoints, Some(&artifact_excludes(run)), &name,
                                                                      Duration::from_secs(600), &mut || {
                    if crate::batch::protected_changes(&wt, &t.protect).is_empty() { verify(&wt, &checks, &tools) }
                    else { (false, String::new()) }
                }) {
                    (ok, vout, restored) = (true, out, Some(turn));
                    journal(run, &format!("\nRestored the files as they were at turn {turn}: the newest snapshot that passes \
verification (the worker's later edits broke it). Its final state is kept at `refs/ldg/discarded/{name}`."));
                    crate::progress::annotate(&o.transcript, json!({"type": "ldg_restored", "turn": turn,
                                                                    "ref": format!("refs/ldg/discarded/{name}")}));
                }
            }
            if !vout.is_empty() {
                journal(run, &format!("\nVerification ({}):\n```\n{}\n```", if ok { "passed" } else { "FAILED" }, vout.trim()));
            }
        }
        // commit whatever the task produced, pass or fail, so it's reviewable
        let mut commit = String::new();
        if git(&wt, &["status", "--porcelain"]).map(|s| !s.is_empty()).unwrap_or(false) {
            let msg = format!("ldg {}: {}{}\n\nHandoff run {} (local model {model}). Verification: {}.{}",
                              t.id, t.title, if ok { "" } else { " [verification FAILED]" },
                              st["id"].as_str().unwrap_or(""), if ok { "passed" } else { "failed" },
                              restored.map(|n| format!(" Files restored to the worker's state at turn {n}; later edits failed verification.")).unwrap_or_default());
            let ex = artifact_excludes(run);
            let _ = git(&wt, &["-c", &format!("core.excludesFile={}", ex.display()), "add", "-A"]);
            if git(&wt, &["-c", "user.name=ldg (local model)", "-c", "user.email=ldg@localhost",
                          "commit", "-q", "--no-verify", "-m", &msg]).is_ok() {
                commit = git(&wt, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
            }
        }
        // Failed work goes to a side branch and off the run branch, so later tasks start from working code and a
        // squash merge of the run is safe (handoff 20261206-211837: a failed retune committed a metaballs.js that
        // drew nothing, over a working one).
        let mut failed_branch = String::new();
        if !ok && !commit.is_empty() {
            let b = format!("{}-failed-{}", st["branch"].as_str().unwrap_or("ldg/run"), t.id);
            let undo = if wt == Path::new(st["repo"].as_str().unwrap_or("")) {
                git(&wt, &["revert", "--no-edit", "HEAD"]).map(|_| ()) // in place: never reset the user's checkout
            } else {
                git(&wt, &["reset", "-q", "--hard", "HEAD~1"]).map(|_| ())
            };
            if git(&wt, &["branch", "-f", &b, &commit]).is_ok() && undo.is_ok() {
                journal(run, &format!("\nThe failed work is on branch `{b}` ({commit}), not on the run branch."));
                failed_branch = b;
            }
        }
        statuses[i] = if ok { 'x' } else { '!' };
        text = set_statuses(&text, &statuses);
        std::fs::write(run.join("plan.md"), &text)?;
        st["tasks"][i] = json!({"id": t.id, "title": t.title, "status": if ok { "done" } else { "failed" },
                                "attempts": attempts, "turns": turns, "secs": secs.round(), "commit": commit,
                                "restored_turn": restored, "ended": ended, "failed_branch": failed_branch});
        let summary: String = last_report.lines().take(6).collect::<Vec<_>>().join(" ");
        let _ = writeln!(progress, "- {} {}: {} — {}", t.id, t.title,
                         if ok { "done" } else { "FAILED (its changes were removed from your files; do not rely on them)" },
                         &summary[..summary.len().min(400)]);
        dep_status.insert(t.id.clone(), if ok { "done".to_string() } else { "failed".to_string() });
        // Pick up tasks queued via `ldg handoff add` (files in <run>/incoming/): their tasks are
        // appended to the in-memory list, plan.md and state so the growing loop runs them next.
        let n = take_incoming(run, &mut text, &mut plan, &mut statuses, &mut st)?;
        if n > 0 { save_state(run, &st)?; }
        if !ok && !plan.keep_going && !uses_depends {
            for (j, tt) in plan.tasks.iter().enumerate().skip(i + 1) {
                if tt.status != 'x' { st["tasks"][j]["status"] = "not started".into(); }
            }
            st["state"] = "stopped".into();
            st["error"] = format!("{} failed verification after {attempts} attempts", t.id).into();
            break;
        }
        i += 1;
    }
    if st["state"] == "running" {
        let (ok, out) = verify(&wt, &plan.verify, &tools);
        st["final_verify"] = json!({"ok": ok, "output": out});
        st["state"] = "finished".into();
    }
    st["finished"] = now().into();
    st["current"] = Value::Null;
    save_state(run, &st)?;
    let done = st["tasks"].as_array().map(|a| a.iter().filter(|t| t["status"] == "done").count()).unwrap_or(0);
    notify(&format!("{} {}: {done}/{} tasks done", st["id"].as_str().unwrap_or(""),
                    st["state"].as_str().unwrap_or(""), plan.tasks.len()));
    Ok(())
}

// ------------------------------------------------------------------ status / resume
fn ago(t: u64) -> String {
    let d = now().saturating_sub(t);
    if d < 120 { format!("{d}s ago") } else if d < 7200 { format!("{}m ago", d / 60) } else { format!("{:.1}h ago", d as f64 / 3600.0) }
}

pub fn find_run(repo: &Path, id: Option<&str>) -> Result<PathBuf> {
    let dir = runs_dir(repo);
    if let Some(id) = id {
        let p = dir.join(id);
        if p.is_dir() { return Ok(p); }
        bail!("no handoff run {id} in {}", dir.display());
    }
    let mut ids: Vec<String> = std::fs::read_dir(&dir).map(|r| r.flatten()
        .filter(|e| e.path().join("state.json").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    ids.sort();
    ids.pop().map(|i| dir.join(i)).with_context(|| format!("no handoff runs in {}", repo.display()))
}

pub fn list(cwd: &Path) -> Result<String> {
    let repo = repo_root(cwd)?;
    let mut out = String::new();
    let mut ids: Vec<PathBuf> = std::fs::read_dir(runs_dir(&repo)).map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    ids.sort();
    for p in ids {
        if let Ok(st) = load_state(&p) {
            let n = st["tasks"].as_array().map(|a| a.len()).unwrap_or(0);
            let d = st["tasks"].as_array().map(|a| a.iter().filter(|t| t["status"] == "done").count()).unwrap_or(0);
            let _ = writeln!(out, "{}  {:9} {d}/{n}  {}{}", st["id"].as_str().unwrap_or("?"), effective_state(&st),
                             st["goal"].as_str().unwrap_or(""),
                             if st["reviewed"] == true { "  (reviewed)" } else { "" });
        }
    }
    Ok(if out.is_empty() { "no handoff runs".into() } else { out })
}

/// Runs in this repo that a frontier session still needs to look at.
pub fn pending(cwd: &Path) -> Vec<(String, String, String)> {
    let Ok(repo) = repo_root(cwd) else { return vec![] };
    let mut v = vec![];
    for e in std::fs::read_dir(runs_dir(&repo)).into_iter().flatten().flatten() {
        if let Ok(st) = load_state(&e.path()) {
            if st["reviewed"] != true {
                v.push((st["id"].as_str().unwrap_or("").to_string(), effective_state(&st),
                        st["goal"].as_str().unwrap_or("").to_string()));
            }
        }
    }
    v.sort();
    v
}

/// One status-line entry per unreviewed run: id, state and, while it runs, progress such as
/// `161128 T4 4/10 ✓3 ✗0 · 46s turn 3`. `live` is the newest running worker's summary for the current task.
pub(crate) fn brief(st: &Value, live: Option<&str>) -> String {
    let id = st["id"].as_str().unwrap_or("");
    let short = id.rsplit('-').next().unwrap_or(id);
    let state = effective_state(st);
    let tasks = st["tasks"].as_array().cloned().unwrap_or_default();
    let count = |s: &str| tasks.iter().filter(|t| t["status"] == s).count();
    let (done, failed) = (count("done"), count("failed"));
    let tally = format!("✓{done}{}", if failed > 0 { format!(" ✗{failed}") } else { String::new() });
    if state != "running" {
        return format!("{short} {state} {tally}/{}", tasks.len());
    }
    let cur = st["current"].as_str().unwrap_or("");
    let pos = tasks.iter().position(|t| t["id"] == cur).map_or(String::new(), |i| format!("{}/{}", i + 1, tasks.len()));
    let asked = if tasks.iter().any(|t| t["status"] == "asked") { " · QUESTION waiting" } else { "" };
    // keep "46s · turn 3" from the worker summary; drop the command and token counts
    let live = live.map(|l| l.split(" · ").take(2).collect::<Vec<_>>().join(" ")).filter(|l| !l.is_empty())
        .map_or(String::new(), |l| format!(" · {l}"));
    format!("{short} {cur} {pos} {tally}{asked}{live}")
}

/// Status-line entries for the unreviewed handoff runs of the repo at `cwd`.
pub fn briefs(cwd: &Path) -> Vec<String> {
    let Ok(repo) = repo_root(cwd) else { return vec![] };
    let mut runs: Vec<Value> = std::fs::read_dir(runs_dir(&repo)).into_iter().flatten().flatten()
        .filter_map(|e| load_state(&e.path()).ok()).filter(|st| st["reviewed"] != true).collect();
    runs.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    runs.iter().map(|st| {
        let prefix = format!("handoff {} {} ", st["id"].as_str().unwrap_or(""), st["current"].as_str().unwrap_or("-"));
        let live = if effective_state(st) == "running" { live_summary(&prefix) } else { None };
        brief(st, live.as_deref())
    }).collect()
}

/// The summary of the newest running worker whose record's source starts with `prefix`.
fn live_summary(prefix: &str) -> Option<String> {
    let mut recs: Vec<PathBuf> = std::fs::read_dir(crate::progress::tasks_dir()).ok()?.flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    recs.sort();
    recs.iter().rev().take(20).find_map(|p| {
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
        (v["state"] == "running" && v["source"].as_str()?.starts_with(prefix)).then(|| v["summary"].as_str().map(String::from))?
    })
}

/// Block until the run (default latest) is no longer running, then print its status without the journal.
/// Meant to be started by the supervising session as a background shell command: Claude Code wakes a session when
/// a background command it started exits, so the session learns the run finished without the user prompting it.
pub fn wait(cwd: &Path, id: Option<&str>, max: Duration) -> Result<String> {
    let repo = repo_root(cwd)?;
    let run = find_run(&repo, id)?; // fixed now: a run started later must not be waited on instead
    let rid = run.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let t0 = Instant::now();
    loop {
        let state = effective_state(&load_state(&run)?);
        if state != "running" && state != "starting" {
            return Ok(without_journal(&status(&repo, Some(&rid))?));
        }
        crate::question::touch_lease(&run);
        let new = crate::question::announce(&run);
        if !new.is_empty() {
            return Ok(format!("handoff {rid}: a worker stopped to ask; the run waits for the answer:\n{}\n\n\
Answer with handoff_answer {{run: \"{rid}\", answer}} (CLI: ldg handoff answer --run {rid} <answer>), or \"default\" to \
let it go on with its default; unanswered, it goes on with the default after {}. Then wait again.",
                new.iter().map(|q| format!("- {}", crate::question::describe(q))).collect::<Vec<_>>().join("\n"),
                crate::progress::fmt_secs(crate::question::ANSWER_TIMEOUT_S)));
        }
        if t0.elapsed() > max {
            return Ok(format!("handoff {rid} is still running after {}; wait again or check `ldg handoff status {rid}`.",
                              crate::progress::fmt_secs(t0.elapsed().as_secs())));
        }
        std::thread::sleep(Duration::from_secs(20));
    }
}

/// A status report cut before its journal (the waiting session reads that with `status` when it reviews).
/// The parent answers the question the run waits on.
pub fn answer(cwd: &Path, id: Option<&str>, text: &str) -> Result<String> {
    let run = find_run(&repo_root(cwd)?, id)?;
    let state = effective_state(&load_state(&run)?);
    if state != "running" {
        bail!("the run is {state}: nothing would pick the answer up");
    }
    crate::question::touch_lease(&run);
    Ok(format!("{}. The task continues with it.", crate::question::give(&run, None, text, "parent", false)?))
}

pub(crate) fn without_journal(s: &str) -> String {
    match s.find("\n## Journal") {
        Some(i) => format!("{}\n\n(Full report with the workers' journal: `ldg handoff status`.)", s[..i].trim_end()),
        None => s.to_string(),
    }
}

pub fn status(cwd: &Path, id: Option<&str>) -> Result<String> {
    let repo = repo_root(cwd)?;
    let run = find_run(&repo, id)?;
    let st = load_state(&run)?;
    let state = effective_state(&st);
    let base = st["base"].as_str().unwrap_or("");
    let branch = st["branch"].as_str().unwrap_or("");
    let mut o = String::new();
    let _ = writeln!(o, "# Handoff {} — {state}\n", st["id"].as_str().unwrap_or(""));
    let _ = writeln!(o, "Goal: {}", st["goal"].as_str().unwrap_or(""));
    let _ = writeln!(o, "Model: {}   started {}{}", st["model"].as_str().unwrap_or(""), ago(st["started"].as_u64().unwrap_or(0)),
                     st["finished"].as_u64().map(|f| format!(", finished {}", ago(f))).unwrap_or_default());
    let _ = writeln!(o, "Branch: {branch}   worktree: {}", st["worktree"].as_str().unwrap_or(""));
    if st["snapshot"] != st["base"] {
        let _ = writeln!(o, "Note: the branch starts from a snapshot commit of your uncommitted changes at handoff time.");
    }
    if let Some(e) = st["error"].as_str() { let _ = writeln!(o, "Stopped because: {e}"); }
    if state == "running" {
        crate::question::touch_lease(&run); // someone is looking: a question will wait for an answer
    }
    let rid = st["id"].as_str().unwrap_or("");
    let qs = crate::question::status_section(&run, &format!("handoff_answer {{run: \"{rid}\", answer}} or \
`ldg handoff answer --run {rid} <answer>`"), crate::question::ANSWER_TIMEOUT_S);
    if !qs.is_empty() { let _ = write!(o, "\n{qs}"); }
    if state == "crashed" { let _ = writeln!(o, "The runner died unexpectedly: see {}", run.join("run.log").display()); }
    let _ = writeln!(o, "\n| task | status | attempts | turns | secs | ended | commit |\n|---|---|---|---|---|---|---|");
    let mut warn_limit = false;
    for t in st["tasks"].as_array().into_iter().flatten() {
        let n = |k: &str| t[k].as_f64().map(|v| format!("{v:.0}")).unwrap_or_default(); // secs is stored as 888.0
        // how each attempt ended: a turn limit or stuck stop is a cheap warning sign even when the checks passed
        let mut ended: Vec<String> = t["ended"].as_array().into_iter().flatten()
            .map(|e| match e.as_str().unwrap_or("") { "success" => "ok".to_string(), x => x.replace('_', " ") }).collect();
        warn_limit |= t["status"] == "done" && ended.iter().any(|e| e != "ok");
        if let Some(r) = t["restored_turn"].as_u64() { ended.push(format!("restored turn {r}")); }
        let commit = match t["failed_branch"].as_str().filter(|b| !b.is_empty()) {
            Some(b) => format!("{} on `{b}`", t["commit"].as_str().unwrap_or("")),
            None => t["commit"].as_str().unwrap_or("").to_string(),
        };
        let _ = writeln!(o, "| {} {} | {} | {} | {} | {} | {} | {} |", t["id"].as_str().unwrap_or(""), t["title"].as_str().unwrap_or(""),
                         t["status"].as_str().unwrap_or(""), n("attempts"), n("turns"), n("secs"), ended.join(", "), commit);
    }
    if warn_limit {
        let _ = writeln!(o, "\nTasks marked done whose worker hit max turns, a timeout or was stopped as stuck: review them \
first; in earlier runs these were often wrong although their checks passed.");
    }
    if st["tasks"].as_array().into_iter().flatten().any(|t| t["failed_branch"].as_str().is_some_and(|b| !b.is_empty())) {
        let _ = writeln!(o, "Failed tasks' changes are on their own `-failed-` branches, not on the run branch: a squash \
merge of the run leaves them out.");
    }
    let skipped: Vec<String> = st["tasks"].as_array().into_iter().flatten()
        .filter(|t| t["status"].as_str() == Some("skipped"))
        .map(|t| format!("- {} {} ({})", t["id"].as_str().unwrap_or(""), t["title"].as_str().unwrap_or(""),
                         t["reason"].as_str().unwrap_or("a dependency failed")))
        .collect();
    if !skipped.is_empty() {
        let _ = writeln!(o, "\nSkipped tasks (a dependency failed or was skipped):\n{}", skipped.join("\n"));
    }
    if let Some(fv) = st.get("final_verify") {
        let _ = writeln!(o, "\nFinal verification: {}", if fv["ok"] == true { "PASSED" } else { "FAILED" });
        if fv["ok"] != true { let _ = writeln!(o, "```\n{}\n```", fv["output"].as_str().unwrap_or("").trim()); }
    }
    if let Ok(stat) = git(&repo, &["diff", "--stat", &format!("{base}..{branch}")]) {
        let _ = writeln!(o, "\nChanges vs base ({}):\n```\n{stat}\n```", &base[..12.min(base.len())]);
    }
    let journal = std::fs::read_to_string(run.join("journal.md")).unwrap_or_default();
    let j = if journal.len() > 12_000 { format!("…(truncated; full journal: {})\n{}", run.join("journal.md").display(), &journal[journal.len() - 12_000..].split_once('\n').map(|x| x.1).unwrap_or("")) } else { journal };
    let _ = writeln!(o, "\n## Journal\n{j}");
    let _ = writeln!(o, "\n## Resume checklist (frontier model)\n\
1. Review the work: `git -C {r} log --oneline {base}..{branch}` and `git -C {r} diff {base}..{branch}`.\n\
2. Fix anything marked failed, or anything the diff gets wrong. You can work in the worktree, or merge first.\n\
3. Integrate: `git -C {r} merge --squash {branch}` (or cherry-pick specific commits). If your working tree had \
uncommitted changes at handoff, they are included in the branch's first commit.\n\
4. Mark it reviewed and clean up: `ldg handoff done {id}` (removes the worktree, keeps the branch).",
        r = repo.display(), id = st["id"].as_str().unwrap_or(""));
    if state == "running" {
        let _ = writeln!(o, "\nStill running (current task: {}). Check again later, or `ldg handoff stop`.", st["current"]);
    }
    Ok(o)
}

pub fn stop(cwd: &Path, id: Option<&str>) -> Result<String> {
    let repo = repo_root(cwd)?;
    let run = find_run(&repo, id)?;
    let mut st = load_state(&run)?;
    let pid = st["pid"].as_u64().unwrap_or(0);
    if alive(pid) {
        // runner and its claude/caffeinate children share a process group
        let pgid = sh_out(&repo, "ps", &["-o", "pgid=", "-p", &pid.to_string()]).unwrap_or_default();
        let target = if pgid.trim().is_empty() { pid.to_string() } else { format!("-{}", pgid.trim()) };
        let _ = Command::new("kill").args(["-TERM", "--", &target]).status();
    }
    st["state"] = "stopped".into();
    st["error"] = "stopped by user".into();
    st["finished"] = now().into();
    save_state(&run, &st)?;
    Ok(format!("stopped handoff {}", st["id"].as_str().unwrap_or("")))
}

pub fn done(cwd: &Path, id: Option<&str>, delete_branch: bool) -> Result<String> {
    let repo = repo_root(cwd)?;
    let run = find_run(&repo, id)?;
    let mut st = load_state(&run)?;
    if effective_state(&st) == "running" {
        bail!("run is still in progress; stop it first");
    }
    let wt = st["worktree"].as_str().unwrap_or("").to_string();
    let mut msg = String::new();
    if !wt.is_empty() && Path::new(&wt) != repo && Path::new(&wt).exists() {
        git(&repo, &["worktree", "remove", "--force", &wt])?;
        let _ = writeln!(msg, "removed worktree {wt}");
    }
    if delete_branch {
        let b = st["branch"].as_str().unwrap_or("");
        git(&repo, &["branch", "-D", b])?;
        let _ = writeln!(msg, "deleted branch {b}");
    }
    st["reviewed"] = true.into();
    save_state(&run, &st)?;
    Ok(msg + &format!("handoff {} marked reviewed", st["id"].as_str().unwrap_or("")))
}

// ------------------------------------------------------------------ resume a stopped or failed run

/// The task a resumed run starts at: the first one that is not done or skipped-by-design, and its failed commit.
fn resume_point(st: &Value) -> Option<(usize, Option<String>)> {
    let tasks = st["tasks"].as_array()?;
    let i = tasks.iter().position(|t| t["status"] != "done")?;
    let c = tasks[i]["failed_branch"].as_str().filter(|b| !b.is_empty())
        .and(tasks[i]["commit"].as_str()).filter(|c| !c.is_empty()).map(String::from);
    Some((i, c))
}

/// The end of the journal's last section for `id` (its latest attempt: the worker's report and the failing check).
fn last_attempt(journal: &str, id: &str, max: usize) -> String {
    let head = format!("\n## {id} ");
    let Some(at) = journal.rfind(&head) else { return String::new() };
    let sec = &journal[at + 1..];
    let sec = sec[3..].find("\n## ").map_or(sec, |e| &sec[..e + 3]).trim();
    let chars: Vec<char> = sec.chars().collect();
    if chars.len() <= max { sec.to_string() } else { format!("...{}", chars[chars.len() - max..].iter().collect::<String>()) }
}

/// The plan for the resumed run: done tasks stay `[x]`, every other task is to do again, and the task at `idx`
/// gets `note` appended to its body.
fn resume_plan_text(text: &str, st: &Value, idx: usize, note: &str) -> String {
    let statuses: Vec<char> = st["tasks"].as_array().into_iter().flatten()
        .map(|t| if t["status"] == "done" { 'x' } else { ' ' }).collect();
    let text = set_statuses(text, &statuses);
    // the task's section ends at the next `### ` or `## ` heading (or the end of the plan)
    let mut seen = 0usize;
    let mut out = String::with_capacity(text.len() + note.len());
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        let heading = t.starts_with("### [") || (t.starts_with("## ") && !t.starts_with("### "));
        if heading && inside {
            out.push_str(&format!("{note}\n\n"));
            inside = false;
        }
        if t.starts_with("### [") {
            inside = seen == idx;
            seen += 1;
        }
        out.push_str(line);
    }
    if inside {
        if !out.ends_with('\n') { out.push('\n'); }
        out.push_str(&format!("\n{note}\n"));
    }
    out
}

/// Start a new run that continues a stopped or failed one: done tasks are not re-run, and the first unfinished
/// task starts from its failed attempt's files with that attempt's report in its instructions. The old run is
/// marked reviewed (its branches are kept).
pub fn resume(cfg: &Config, cwd: &Path, id: Option<&str>, note: Option<&str>, model: Option<String>) -> Result<String> {
    let repo = repo_root(cwd)?;
    let run = find_run(&repo, id)?;
    let st = load_state(&run)?;
    let old = st["id"].as_str().unwrap_or("").to_string();
    let state = effective_state(&st);
    if state == "running" {
        bail!("handoff {old} is still running; stop it first (ldg handoff stop)");
    }
    let Some((idx, failed)) = resume_point(&st) else { bail!("every task of handoff {old} is done: nothing to resume") };
    let branch = st["branch"].as_str().unwrap_or("");
    let from = git(&repo, &["rev-parse", branch]).with_context(|| format!("the run's branch {branch} is gone"))?;
    let task = &st["tasks"][idx];
    let tid = task["id"].as_str().unwrap_or("");
    let mut para = String::new();
    if task["status"] == "failed" {
        let journal = std::fs::read_to_string(run.join("journal.md")).unwrap_or_default();
        let report = last_attempt(&journal, tid, 1500);
        let _ = write!(para, "An earlier attempt (handoff {old}) stopped:\n\n```\n{report}\n```\n\n{}",
                       if failed.is_some() { RESUME_APPLIED } else { "It left no changes." });
    }
    if let Some(n) = note.filter(|n| !n.trim().is_empty()) {
        let _ = write!(para, "{}Note from the reviewer: {}", if para.is_empty() { "" } else { "\n\n" }, n.trim());
    }
    let text = std::fs::read_to_string(run.join("plan.md"))?;
    let plan_text = if para.is_empty() { resume_plan_text(&text, &st, usize::MAX, "") } else { resume_plan_text(&text, &st, idx, &para) };
    let model = model.or_else(|| st["model"].as_str().map(String::from));
    let out = start(cfg, StartOpts { plan_text, cwd: &repo, model, in_place: false, foreground: false,
        resume: Some(ResumeFrom { base: st["base"].as_str().unwrap_or("").to_string(), start: from, apply: failed }) })?;
    let closed = done(&repo, Some(&old), false).unwrap_or_else(|e| format!("could not mark {old} reviewed: {e}"));
    Ok(format!("Resuming handoff {old} at {tid}.\n{out}\n{closed}"))
}

// ------------------------------------------------------------------ add tasks to a running run

/// Write `content` to `run/incoming/<stamp>-<pid>.md` atomically (a temp file, then rename): the
/// handoff runner owns `plan.md` and `state.json`, so another process hands it new tasks by dropping
/// files it can poll, as question.rs does for answers.
fn drop_incoming(run: &Path, content: &str) -> Result<PathBuf> {
    let inc = run.join("incoming");
    std::fs::create_dir_all(&inc)?;
    let name = format!("{}-{}.md", now(), std::process::id());
    let p = inc.join(&name);
    let tmp = inc.join(format!("{}.tmp", name));
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, &p)?;
    Ok(p)
}

/// Read `<run>/incoming/*.md` files (oldest first), parse each one into tasks, append those tasks to
/// `plan`, `statuses`, `plan_text` (the `## Tasks` section of plan.md) and `state`'s task list, then
/// delete the files. Returns the number of new tasks appended.
///
/// `plan` and `statuses` must be in sync (one status per task). `plan_text` is the current plan.md
/// content; it is updated in-place and written to disk by the caller.
///
/// This is called by the runner after each task finishes so that tasks queued via `ldg handoff add`
/// are picked up and run in the same loop.
pub(crate) fn take_incoming(
    run: &Path,
    plan_text: &mut String,
    plan: &mut Plan,
    statuses: &mut Vec<char>,
    state: &mut Value,
) -> Result<usize> {
    let inc = run.join("incoming");
    if !inc.is_dir() { return Ok(0); }
    // Sort by file name so the oldest (earliest timestamp) is processed first.
    let mut files: Vec<PathBuf> = std::fs::read_dir(&inc)
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.retain(|p| p.extension().is_some_and(|x| x == "md"));
    files.sort();
    let mut added = 0usize;
    for path in &files {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("reading incoming file {}", path.display()))?;
        let wrapped = format!("# Handoff: incoming\n\n## Tasks\n{content}\n");
        let p = match parse_plan(&wrapped) {
            Ok(p) => p,
            Err(e) => {
                journal(run, &format!("\n## incoming {}: skipped (parse error: {})",
                                 path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
                                 e.to_string()));
                let _ = std::fs::remove_file(path);
                continue;
            }
        };
        // Append each task to the in-memory plan.
        for t in &p.tasks {
            plan.tasks.push(t.clone());
            statuses.push(' '); // todo
        }
        // Append the task sections to the plan text, before any trailing content after the last task
        // (e.g. a final `## Resume checklist`). We insert at the end of the `## Tasks` section.
        let tasks_block: String = p.tasks.iter().map(|t| {
            let mut s = format!("### [ ] {}: {}\n", t.id, t.title);
            if t.mode != "edit" { s.push_str(&format!("Mode: {}\n", t.mode)); }
            for d in &t.depends { s.push_str(&format!("Depends: {d}\n")); }
            if !t.protect.is_empty() { s.push_str(&format!("Protect: {}\n", t.protect.join(", "))); }
            for v in &t.verify { s.push_str(&format!("Verify: `{v}`\n")); }
            s.push_str(&format!("{}\n", t.body.trim()));
            s
        }).collect();
        // Insert tasks_block just before the last `## ` section after the tasks, or at the end.
        // Simplest approach: find the position after the last task heading's body ends.
        // Since set_statuses already handles the `## Tasks` section, we just append at the end
        // of the plan text and then re-apply set_statuses to keep it clean.
        *plan_text = format!("{plan_text}\n{tasks_block}");
        // Add a "todo" entry to state's task list for each new task.
        let tasks_arr = state["tasks"].as_array_mut().unwrap();
        for t in &p.tasks {
            tasks_arr.push(json!({"id": t.id, "title": t.title, "status": "todo"}));
        }
        journal(run, &format!("\n## incoming {}: appended {} task(s)",
                     path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
                     p.tasks.len()));
        let _ = std::fs::remove_file(path);
        added += p.tasks.len();
    }
    if added > 0 {
        // Re-apply set_statuses so the plan text reflects the updated status array.
        *plan_text = set_statuses(plan_text, statuses);
        std::fs::write(run.join("plan.md"), plan_text)?;
    }
    Ok(added)
}

/// Queue more tasks for a handoff run that is still running. `tasks_markdown` is a string of task
/// sections in the `### [ ] Tn: title` form (it is wrapped in a minimal plan and run through the
/// existing parser). The run must be running, and the task ids must not already be in the run's
/// `plan.md` or in files already waiting under `<run>/incoming/`. Returns a confirmation; the file is
/// written atomically so the running process picks it up after its current task.
pub fn add(cwd: &Path, id: Option<&str>, tasks_markdown: &str) -> Result<String> {
    let run = find_run(&repo_root(cwd)?, id)?;
    let st = load_state(&run)?;
    if effective_state(&st) != "running" {
        bail!("the run is {}: start a new run", effective_state(&st));
    }
    // Wrap the incoming markdown in a minimal plan so the existing parser can extract the task
    // sections and validate them the same way it does a full plan.
    let wrapped = format!("# Handoff: incoming\n\n## Tasks\n{tasks_markdown}\n");
    let plan = parse_plan(&wrapped)?;
    if plan.tasks.is_empty() {
        bail!("no tasks in the markdown (need `### [ ] Tn: title` sections)");
    }
    // Reject ids already in the run's plan (its state's task list) or already waiting in incoming/.
    let mut taken: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for t in st["tasks"].as_array().into_iter().flatten() {
        if let Some(i) = t["id"].as_str() {
            taken.insert(i.to_string());
        }
    }
    let inc = run.join("incoming");
    for e in std::fs::read_dir(&inc).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "md") {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                if let Ok(p2) = parse_plan(&format!("# Handoff: incoming\n\n## Tasks\n{raw}\n")) {
                    for t in &p2.tasks {
                        taken.insert(t.id.clone());
                    }
                }
            }
        }
    }
    for t in &plan.tasks {
        if taken.contains(&t.id) {
            bail!("task id {:?} is already in the run's plan or waiting in incoming/", t.id);
        }
    }
    let earlier: Vec<String> = st["tasks"].as_array().into_iter().flatten()
        .filter_map(|t| t["id"].as_str().map(String::from)).collect();
    check_depends(&plan.tasks, &earlier)?;
    drop_incoming(&run, tasks_markdown)?;
    let ids = plan.tasks.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
    Ok(format!("queued {} task(s) for handoff {}: {} (they run after the current task finishes)",
               ids.len(), st["id"].as_str().unwrap_or(""), ids.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dir;

    #[test]
    fn parses_template_and_updates_status() {
        let text = PLAN_FORMAT.replace("<one-line goal>", "Do it");
        let p = parse_plan(&text).unwrap();
        assert_eq!(p.goal, "Do it");
        assert_eq!(p.prepare, vec!["cargo fetch"]);
        assert_eq!(p.verify, vec!["cargo test -q"]);
        assert_eq!(p.tasks.len(), 2);
        assert_eq!(p.tasks[0].verify, vec!["cargo test -q parser"]);
        assert_eq!(p.tasks[0].mode, "edit");
        assert!(p.tasks[0].body.contains("Precise instructions"));
        let t2 = set_statuses(&text, &['x', '!']);
        assert!(t2.contains("### [x] T1:") && t2.contains("### [!] T2:"));
        assert_eq!(parse_plan(&t2).unwrap().tasks[0].status, 'x');
        assert_eq!(p.max_turns, 40);
        assert_eq!(p.tools, json!({"path": ["scripts"], "env": {"KEY": "value"}, "writable": [".cache/x"]}));
        assert_eq!(parse_plan(&text.replace("Turns: 40", "Turns: 25")).unwrap().max_turns, 25);
        assert_eq!(parse_plan(&text.replace("Turns: 40", "")).unwrap().max_turns, DEFAULT_TURNS);
    }

    #[test]
    fn snapshot_leaves_out_big_untracked_files() {
        let d = std::env::temp_dir().join(format!("ldg-snap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |a: &[&str]| git(&d, a).unwrap();
        g(&["init", "-q"]);
        std::fs::write(d.join("big.bin"), vec![1u8; 300 * 1024]).unwrap();
        g(&["add", "big.bin"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "base"]);
        std::fs::write(d.join("big.bin"), vec![2u8; 300 * 1024]).unwrap(); // tracked: kept whatever its size
        std::fs::write(d.join("photo.jpg"), vec![0u8; 980 * 1024]).unwrap(); // untracked and big: left out
        std::fs::write(d.join("new.js"), "x").unwrap();
        let ex = d.join("excludes");
        std::fs::write(&ex, "excludes\n").unwrap();
        let (_, snap, skipped) = snapshot(&d, &ex).unwrap();
        let files = g(&["ls-tree", "--name-only", &snap]);
        assert!(files.contains("new.js") && files.contains("big.bin") && !files.contains("photo.jpg"), "{files}");
        assert_eq!(skipped, vec!["photo.jpg (980 KB)"]);
        assert!(skipped_note(&skipped).contains("photo.jpg"));
        assert!(d.join("photo.jpg").exists(), "the user's file is untouched");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn prose_in_prepare_and_verify_is_not_executed() {
        // Shapes seen in the delegate bench (gemma4, gpt-oss): prose next to or instead of commands.
        let text = "# Handoff: x\n\n## Prepare\n(No preparation required for this Python project)\n\n\
                    ## Verify\n```sh\npython3 -m unittest -q\n```\n\nAll tests should exit with status 0.\n\
                    - `ruff check .`\n\n## Tasks\n### [ ] T1: a\n\
                    Verify: `python3 -m unittest test_ini` (Note: You must create `test_ini.py` first)\ndo it\n";
        let p = parse_plan(text).unwrap();
        assert!(p.prepare.is_empty());
        assert_eq!(p.verify, vec!["python3 -m unittest -q", "ruff check ."]);
        assert_eq!(p.tasks[0].verify, vec!["python3 -m unittest test_ini"]);
    }

    #[test]
    fn rejects_bad_plans() {
        assert!(parse_plan("no title").is_err());
        assert!(parse_plan("# Handoff: x\n## Tasks\n### T1 missing box\n").is_err());
        assert!(parse_plan("# Handoff: x\n## Tasks\n### [ ] T1: empty\n").is_err());
    }

    // ---- strip_cmd / inline_cmd / section_cmd ----

    #[test]
    fn strip_cmd_works() {
        assert_eq!(strip_cmd("cargo test"), Some("cargo test".into()));
        assert_eq!(strip_cmd("  cargo test  "), Some("cargo test".into()));
        assert_eq!(strip_cmd("`cargo test`").map(|s| s.trim().to_string()), Some("cargo test".into()));
        assert_eq!(strip_cmd("cargo test  <- do this"), Some("cargo test".into()));
        assert_eq!(strip_cmd("# comment"), None);
        assert_eq!(strip_cmd(""), None);
        assert_eq!(strip_cmd("   "), None);
        assert_eq!(strip_cmd("  <- annotation only"), None);
    }

    #[test]
    fn inline_cmd_works() {
        // backticked span is extracted
        assert_eq!(inline_cmd("run `cargo test` now"), Some("cargo test".into()));
        // no backticks: whole line
        assert_eq!(inline_cmd("cargo test"), Some("cargo test".into()));
        // annotation after backtick block
        assert_eq!(inline_cmd("`cargo test`  <- do it"), Some("cargo test".into()));
    }

    #[test]
    fn section_cmd_works() {
        // fenced: strip_cmd on the line
        assert_eq!(section_cmd("cargo test", true), Some("cargo test".into()));
        // fenced: comment lines excluded
        assert_eq!(section_cmd("# comment", true), None);
        // unfenced: only backticked lines are commands
        assert_eq!(section_cmd("cargo test", false), None);
        assert_eq!(section_cmd("`cargo test`", false), Some("cargo test".into()));
        assert_eq!(section_cmd("No prep needed", false), None);
    }

    // ---- parse_plan edge cases ----

    #[test]
    fn parse_plan_crlf_line_endings() {
        // CRLF should be handled the same as LF
        let text = "# Handoff: do it\r\n\r\n## Tasks\r\n### [ ] T1: a\r\ndo it\r\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.goal, "do it");
        assert_eq!(p.tasks.len(), 1);
        assert_eq!(p.tasks[0].body.trim(), "do it");
    }

    #[test]
    fn parse_plan_code_fence_in_tools() {
        // A code fence in the tools section should be ignored (tools is not fenced)
        let text = "# Handoff: x\n\n## Tools\n```\nnot a real tool\n```\npath: scripts\n\n## Tasks\n### [ ] T1: a\ndo it\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.tools["path"], json!(["scripts"]));
    }

    #[test]
    fn parse_plan_missing_goal() {
        assert!(parse_plan("## Tasks\n### [ ] T1: a\ndo it\n").is_err());
    }

    #[test]
    fn parse_plan_empty_task_list() {
        assert!(parse_plan("# Handoff: x\n\n## Tasks\n").is_err());
    }

    #[test]
    fn parse_plan_duplicate_task_ids() {
        // Duplicate IDs are not explicitly rejected by the parser
        let text = "# Handoff: x\n\n## Tasks\n### [ ] T1: a\ndo it\n### [ ] T1: b\ndo it too\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.tasks.len(), 2);
        assert_eq!(p.tasks[0].id, "T1");
        assert_eq!(p.tasks[1].id, "T1");
    }

    // ---- set_statuses ----

    #[test]
    fn set_statuses_idempotent() {
        let text = PLAN_FORMAT.replace("<one-line goal>", "Do it");
        let statuses = vec!['x', '!'];
        let first = set_statuses(&text, &statuses);
        let second = set_statuses(&first, &statuses);
        assert_eq!(first, second);
    }

    #[test]
    fn set_statuses_only_touches_named_tasks() {
        let text = PLAN_FORMAT.replace("<one-line goal>", "Do it");
        let statuses = vec!['x']; // only one status for one task
        let result = set_statuses(&text, &statuses);
        // First task is x, second task should remain unchanged
        assert!(result.contains("### [x] T1:"));
        assert!(result.contains("### [ ] T2:"));
    }

    // ---- effective_state ----

    #[test]
    fn effective_state_dead_pid_counts_as_crashed() {
        // pid 0 is always dead
        let st = json!({"state": "running", "pid": 0});
        assert_eq!(effective_state(&st), "crashed");
        // a huge pid that certainly doesn't exist
        let st = json!({"state": "running", "pid": 999999999});
        assert_eq!(effective_state(&st), "crashed");
    }

    #[test]
    fn effective_state_running_with_live_pid() {
        // our own pid should be alive
        let my_pid = std::process::id() as u64;
        let st = json!({"state": "running", "pid": my_pid});
        assert_eq!(effective_state(&st), "running");
    }

    #[test]
    fn effective_state_simple() {
        let st = json!({"state": "done", "pid": 0});
        assert_eq!(effective_state(&st), "done");
        // "starting" with dead pid counts as crashed too
        let st = json!({"state": "starting", "pid": 0});
        assert_eq!(effective_state(&st), "crashed");
    }

    // ---- without_journal ----

    #[test]
    fn without_journal_strips_journal_section() {
        let s = "# Report\nSome report text\n## Journal\nJournal content\nMore stuff";
        let r = without_journal(s);
        assert!(r.contains("# Report"));
        assert!(r.contains("Some report text"));
        assert!(!r.contains("## Journal"));
        assert!(r.contains("(Full report with the workers' journal"));
    }

    #[test]
    fn without_journal_no_journal_returns_same() {
        let s = "# Report\nNo journal here";
        assert_eq!(without_journal(s), s.to_string());
    }

    // ---- ago ----

    #[test]
    fn ago_formats_seconds() {
        let now = crate::handoff::now();
        let s = ago(now - 30);
        assert!(s.contains("30s ago"));
    }

    #[test]
    fn ago_formats_minutes() {
        let now = crate::handoff::now();
        let s = ago(now - 3600); // 1 hour ago
        assert!(s.contains("60m ago"));
    }

    #[test]
    fn ago_formats_hours() {
        let now = crate::handoff::now();
        let s = ago(now - 7200 - 3600); // 3 hours ago
        assert!(s.contains("3.0h ago"));
    }

    // ---- skipped_note / missing_note / check_tools ----

    #[test]
    fn skipped_note_empty() {
        assert!(skipped_note(&[]).is_empty());
    }

    #[test]
    fn skipped_note_contains_info() {
        let skipped = vec!["photo.jpg (980 KB)".to_string()];
        let note = skipped_note(&skipped);
        assert!(note.contains("photo.jpg"));
        assert!(note.contains("980 KB"));
    }

    #[test]
    fn missing_note_empty_when_all_present() {
        let d = test_dir("missing_note");
        let note = missing_note(&d, &vec!["sh".to_string()], &Value::Null);
        assert!(note.is_empty());
    }

    // ---- run_cmd ----

    #[test]
    fn run_cmd_success_capture() {
        let d = test_dir("run_cmd_success");
        let (ok, out) = run_cmd(&d, "echo hello", Duration::from_secs(5), &crate::tools::Tools::default());
        assert!(ok);
        assert!(out.contains("hello"));
    }

    #[test]
    fn run_cmd_failure_capture() {
        let d = test_dir("run_cmd_failure");
        let (ok, _out) = run_cmd(&d, "false", Duration::from_secs(5), &crate::tools::Tools::default());
        assert!(!ok);
    }

    #[test]
    fn run_cmd_stderr_capture() {
        let d = test_dir("run_cmd_stderr");
        let (ok, out) = run_cmd(&d, "echo err >&2", Duration::from_secs(5), &crate::tools::Tools::default());
        assert!(ok);
        assert!(out.contains("err"));
    }

    // ---- verify ----

    #[test]
    fn verify_all_passing() {
        let d = test_dir("verify_passing");
        let cmds = vec!["true".to_string(), "echo ok".to_string()];
        let (ok, out) = verify(&d, &cmds, &crate::tools::Tools::default());
        assert!(ok);
        assert!(out.contains("ok"));
    }

    #[test]
    fn verify_stops_at_first_failure() {
        let d = test_dir("verify_failing");
        let cmds = vec!["false".to_string(), "true".to_string()];
        let (ok, out) = verify(&d, &cmds, &crate::tools::Tools::default());
        assert!(!ok);
        // Should contain FAILED marker
        assert!(out.contains("FAILED"));
    }

    // ---- artifact_excludes ----

    #[test]
    fn artifact_excludes_creates_file() {
        let d = test_dir("artifact_excludes");
        let p = artifact_excludes(&d);
        assert!(p.exists());
        let content = std::fs::read_to_string(&p).unwrap();
        assert!(content.contains("__pycache__"));
        assert!(content.contains("target/"));
        assert!(content.contains(".ldg/"));
    }

    #[test]
    fn artifact_excludes_idempotent() {
        let d = test_dir("artifact_excludes_idem");
        let p1 = artifact_excludes(&d);
        let p2 = artifact_excludes(&d);
        assert_eq!(p1, p2);
    }

    // ---- exclude_ldg ----

    #[test]
    fn exclude_ldg_on_temp_repo() {
        let d = test_dir("exclude_ldg");
        git(&d, &["init", "-q"]).unwrap();
        exclude_ldg(&d);
        let ex = d.join(".git").join("info").join("exclude");
        let content = std::fs::read_to_string(&ex).unwrap();
        assert!(content.contains(".ldg/"));
    }

    // ---- sh_out / git error ----

    #[test]
    fn sh_out_error_on_failing_command() {
        let d = test_dir("sh_out_error");
        let r = sh_out(&d, "false", &[]);
        assert!(r.is_err());
    }

    #[test]
    fn git_error_on_non_repo() {
        let d = test_dir("git_error_non_repo");
        let r = git(&d, &["rev-parse", "--show-toplevel"]);
        assert!(r.is_err());
    }

    #[test]
    fn parse_plan_tools_section() {
        let text = "# Handoff: x\n\n## Tools\npath: scripts\nenv: KEY=value\nwritable: .cache/x\n\n## Tasks\n### [ ] T1: a\ndo it\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.tools["path"], json!(["scripts"]));
        assert_eq!(p.tools["env"]["KEY"], "value");
        assert_eq!(p.tools["writable"], json!([".cache/x"]));
    }

    #[test]
    fn parse_plan_verify_section() {
        let text = "# Handoff: x\n\n## Verify\n```sh\ncargo test -q\n```\n\n## Tasks\n### [ ] T1: a\ndo it\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.verify, vec!["cargo test -q"]);
    }

    #[test]
    fn parse_plan_prepare_section() {
        let text = "# Handoff: x\n\n## Prepare\n```sh\ncargo fetch\n```\n\n## Tasks\n### [ ] T1: a\ndo it\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.prepare, vec!["cargo fetch"]);
    }

    #[test]
    fn parse_plan_task_headings() {
        let text = "# Handoff: x\n\n## Tasks\n### [ ] T1: First\nbody1\n### [x] T2: Done\nbody2\n### [!] T3: Failed\nbody3\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.tasks.len(), 3);
        assert_eq!(p.tasks[0].status, ' ');
        assert_eq!(p.tasks[1].status, 'x');
        assert_eq!(p.tasks[2].status, '!');
    }

    #[test]
    fn parse_plan_depends_line() {
        // `Depends: T1` and a comma-separated list are parsed into task.depends; the body keeps its text.
        let text = "# Handoff: x\n\n## Tasks\n### [ ] T1: first\nbody\n### [ ] T2: second\n\nDepends: T1\ndo the second thing\n### [ ] T3: third\nDepends: T1, T2\ndo the third thing\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.tasks[0].depends, Vec::<String>::new());
        assert_eq!(p.tasks[1].depends, vec!["T1".to_string()]);
        assert_eq!(p.tasks[2].depends, vec!["T1".to_string(), "T2".to_string()]);
        // the Depends line is not part of the body
        assert!(!p.tasks[1].body.contains("Depends"));
        assert!(p.tasks[1].body.contains("do the second thing"));
        assert!(p.tasks[2].body.contains("do the third thing"));
    }

    // ---- blocked_by ----

    fn task_depends(id: &str, deps: &[&str]) -> Task {
        Task { id: id.into(), title: id.into(), status: ' ', mode: "edit".into(),
               verify: vec![], depends: deps.iter().map(|s| s.to_string()).collect(), protect: vec![], body: "x\n".into() }
    }

    #[test]
    fn blocked_by_direct_dependency_failed() {
        let t = task_depends("T2", &["T1"]);
        let mut s = std::collections::HashMap::new();
        s.insert("T1".to_string(), "failed".to_string());
        assert_eq!(blocked_by(&t, &s), Some("T1".to_string()));
    }

    #[test]
    fn blocked_by_transitive_through_skip() {
        // T3 -> T2 -> T1; T1 failed. The runner registers T2 as "skipped" so T3 resolves to T1 transitively.
        let t = task_depends("T3", &["T2"]);
        let mut s = std::collections::HashMap::new();
        s.insert("T1".to_string(), "failed".to_string());
        s.insert("T2".to_string(), "skipped".to_string());
        assert_eq!(blocked_by(&t, &s), Some("T2".to_string()));
    }

    #[test]
    fn blocked_by_none_when_dependency_done() {
        let t = task_depends("T2", &["T1", "T3"]);
        let mut s = std::collections::HashMap::new();
        s.insert("T1".to_string(), "done".to_string());
        s.insert("T3".to_string(), "done".to_string());
        assert_eq!(blocked_by(&t, &s), None);
    }

    #[test]
    fn blocked_by_no_dependencies() {
        let t = task_depends("T1", &[]);
        let mut s = std::collections::HashMap::new();
        s.insert("T1".to_string(), "failed".to_string());
        assert_eq!(blocked_by(&t, &s), None);
    }

    // ---- task sizing warning ----

    fn task_with_body(id: &str, body: &str) -> Task {
        Task { id: id.into(), title: id.into(), status: ' ', mode: "edit".into(),
               verify: vec![], depends: vec![], protect: vec![], body: body.into() }
    }

    #[test]
    fn src_paths_in_counts_distinct_paths() {
        let paths = src_paths_in("edit src/a.rs and src/b.rs, also src/a.rs again, but not src/c.txt");
        assert_eq!(paths, vec!["src/a.rs".to_string(), "src/b.rs".to_string(), "src/c.txt".to_string()]);
    }

    #[test]
    fn src_paths_in_empty_when_none() {
        assert!(src_paths_in("just some prose, no paths here").is_empty());
    }

    #[test]
    fn src_paths_in_ignores_word_that_ends_in_src_slash() {
        // `mysrc/foo` is not a path: the `src/` is the tail of a longer identifier.
        assert!(src_paths_in("look at mysrc/foo for details").is_empty());
    }

    #[test]
    fn task_sizing_warning_trips_on_four_src_paths() {
        let t = task_with_body("T1", "touch src/a.rs, src/b.rs, src/c.rs and src/d.rs");
        assert_eq!(task_sizing_warning(&t), "task T1 looks large for one worker; consider splitting it".to_string());
    }

    #[test]
    fn task_sizing_warning_fine_at_three_src_paths() {
        let t = task_with_body("T1", "touch src/a.rs, src/b.rs and src/c.rs only");
        assert_eq!(task_sizing_warning(&t), String::new());
    }

    #[test]
    fn task_sizing_warning_trips_on_long_body() {
        let big = "x".repeat(2501);
        let t = task_with_body("T2", &big);
        assert_eq!(task_sizing_warning(&t), "task T2 looks large for one worker; consider splitting it".to_string());
    }

    #[test]
    fn task_sizing_warning_fine_at_2500_chars() {
        let ok = "x".repeat(2500);
        let t = task_with_body("T2", &ok);
        assert_eq!(task_sizing_warning(&t), String::new());
    }

    #[test]
    fn task_sizing_warnings_collects_only_big_tasks() {
        let plan = Plan {
            goal: "g".into(), keep_going: false, max_turns: 40, context: String::new(),
            prepare: vec![], verify: vec![], tools: serde_json::Value::Null,
            tasks: vec![
                task_with_body("T1", "touch src/a.rs, src/b.rs and src/c.rs only"),
                task_with_body("T2", "touch src/a.rs, src/b.rs, src/c.rs and src/d.rs"),
            ],
        };
        let w = task_sizing_warnings(&plan);
        assert_eq!(w, vec!["task T2 looks large for one worker; consider splitting it".to_string()]);
    }

    #[test]
    fn task_sizing_note_empty_for_small_plan() {
        let plan = Plan {
            goal: "g".into(), keep_going: false, max_turns: 40, context: String::new(),
            prepare: vec![], verify: vec![], tools: serde_json::Value::Null,
            tasks: vec![task_with_body("T1", "touch src/a.rs and src/b.rs")],
        };
        assert_eq!(task_sizing_note(&plan), String::new());
    }

    #[test]
    fn task_sizing_note_lists_big_task() {
        let plan = Plan {
            goal: "g".into(), keep_going: false, max_turns: 40, context: String::new(),
            prepare: vec![], verify: vec![], tools: serde_json::Value::Null,
            tasks: vec![task_with_body("T1", "touch src/a.rs, src/b.rs, src/c.rs and src/d.rs")],
        };
        let n = task_sizing_note(&plan);
        assert!(n.contains("task T1 looks large for one worker; consider splitting it"));
    }

    // ------------------------------------------------------------------ answer / status question section

    /// A minimal handoff run inside a throwaway git repo: the repo dir, and the run dir under it.
    /// `state` is the run's `state.json` contents. base == branch so the status diff stays empty.
    fn run_dir(id: &str, state: &Value) -> (PathBuf, PathBuf) {
        let repo = crate::test_dir(&format!("handoff-answer-{id}"));
        let g = |args: &[&str]| git(&repo, args).unwrap();
        g(&["init", "-q"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base"]);
        let head = g(&["rev-parse", "HEAD"]);
        let st = json!({
            "id": id, "goal": "do it", "repo": repo, "worktree": repo, "branch": "ldg/x",
            "base": &head, "snapshot": &head, "model": "test", "state": state["state"],
            "started": now(), "pid": state["pid"].as_u64().unwrap_or(0), "tasks": []});
        let run = runs_dir(&repo).join(id);
        std::fs::create_dir_all(&run).unwrap();
        let _ = save_state(&run, &st);
        (repo, run)
    }

    #[test]
    fn answer_fails_when_run_not_running() {
        // A finished run: the effective state is not running, so no answer is picked up.
        let (repo, _run) = run_dir("answer-stopped", &json!({"state": "finished", "pid": 0}));
        // A question is open, but nobody is running to read it.
        crate::question::post(&_run, "T1", 1,
            &crate::question::Question { question: "port?".into(), default: "8080".into() }, "report", "").unwrap();
        let err = answer(&repo, Some("answer-stopped"), "9443").unwrap_err().to_string();
        assert!(err.contains("nothing would pick the answer up"), "unexpected error: {err}");
        // The answer was refused: the question is still open, untouched.
        assert_eq!(crate::question::answer_of(&_run, "T1", 1), None);
    }

    #[test]
    fn status_shows_open_question_section() {
        let (repo, run) = run_dir("status-open", &json!({"state": "running", "pid": std::process::id()}));
        crate::question::post(&run, "T1", 1,
            &crate::question::Question { question: "port?".into(), default: "8080".into() }, "report", "").unwrap();
        let out = status(&repo, Some("status-open")).unwrap();
        assert!(out.contains("Questions waiting for an answer"), "open question not shown:\n{out}");
        assert!(out.contains("T1 asks: port?"), "question text not shown:\n{out}");
    }

    #[test]
    fn status_shows_answered_by_default_section() {
        let (repo, run) = run_dir("status-default", &json!({"state": "running", "pid": std::process::id()}));
        // No lease: nobody is watching, so the answer goes on with the default, recorded as "by default".
        crate::question::post(&run, "T1", 1,
            &crate::question::Question { question: "port?".into(), default: "8080".into() }, "report", "").unwrap();
        let _ = crate::question::give(&run, Some("T1"), "default", "default", false).unwrap();
        let out = status(&repo, Some("status-default")).unwrap();
        assert!(out.contains("Answered by default"), "default answer not shown:\n{out}");
        assert!(!out.contains("Questions waiting for an answer"), "a defaulted question is not open:\n{out}");
    }

    // ---- add: queue tasks for a running run ----

    fn add_tasks_md(id: &str) -> String {
        format!("### [ ] {id}: a new task\ndo the new thing\n")
    }

    #[test]
    fn add_rejects_when_run_not_running() {
        let (repo, _run) = run_dir("add-stopped", &json!({"state": "finished", "pid": 0}));
        let err = add(&repo, Some("add-stopped"), &add_tasks_md("T2")).unwrap_err().to_string();
        assert!(err.contains("the run is finished"), "unexpected error: {err}");
        // nothing was queued
        assert!(!_run.join("incoming").exists());
    }

    #[test]
    fn add_rejects_duplicate_id() {
        // The id is already in the run's plan task list.
        let repo = crate::test_dir("handoff-add-dup");
        let g = |args: &[&str]| git(&repo, args).unwrap();
        g(&["init", "-q"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base"]);
        let head = g(&["rev-parse", "HEAD"]);
        let st = json!({
            "id": "add-dup", "goal": "do it", "repo": repo, "worktree": repo, "branch": "ldg/x",
            "base": &head, "snapshot": &head, "model": "test", "state": "running",
            "started": now(), "pid": std::process::id(),
            "tasks": [{"id": "T2", "title": "old", "status": "todo"}]});
        let run = runs_dir(&repo).join("add-dup");
        std::fs::create_dir_all(&run).unwrap();
        save_state(&run, &st).unwrap();
        let err = add(&repo, Some("add-dup"), &add_tasks_md("T2")).unwrap_err().to_string();
        assert!(err.contains("T2"), "unexpected error: {err}");
        assert!(!run.join("incoming").exists());
    }

    #[test]
    fn add_writes_incoming_file() {
        // A running run (live pid) accepts a new task and drops the file in incoming/.
        let repo = crate::test_dir("handoff-add-writes");
        let g = |args: &[&str]| git(&repo, args).unwrap();
        g(&["init", "-q"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "base"]);
        let head = g(&["rev-parse", "HEAD"]);
        let st = json!({
            "id": "add-writes", "goal": "do it", "repo": repo, "worktree": repo, "branch": "ldg/x",
            "base": &head, "snapshot": &head, "model": "test", "state": "running",
            "started": now(), "pid": std::process::id(), "tasks": []});
        let run = runs_dir(&repo).join("add-writes");
        std::fs::create_dir_all(&run).unwrap();
        save_state(&run, &st).unwrap();
        let msg = add(&repo, Some("add-writes"), &add_tasks_md("T9")).unwrap();
        assert!(msg.contains("T9"), "unexpected msg: {msg}");
        let inc = run.join("incoming");
        let files: Vec<std::path::PathBuf> = std::fs::read_dir(&inc).unwrap()
            .flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 1, "exactly one incoming file");
        assert!(files[0].file_name().unwrap().to_string_lossy().ends_with(".md"));
        let body = std::fs::read_to_string(&files[0]).unwrap();
        assert!(body.contains("### [ ] T9"), "incoming file keeps the task markdown:\n{body}");
        // no temp file was left behind
        assert!(std::fs::read_dir(&inc).unwrap().flatten().all(|e| !e.path().extension().is_some_and(|x| x == "tmp")));
    }

    // ---- take_incoming ----

    /// A minimal plan text with one existing task T1.
    fn simple_plan_text() -> String {
        "# Handoff: test\n\n## Tasks\n### [ ] T1: first\ndo the first thing\n".to_string()
    }

    #[test]
    fn take_incoming_no_incoming_dir_returns_zero() {
        let run = crate::test_dir("handoff-take-none");
        let mut text = simple_plan_text();
        let mut plan = parse_plan(&text).unwrap();
        let mut statuses = plan.tasks.iter().map(|t| t.status).collect::<Vec<char>>();
        let mut state = json!({"id": "x", "tasks": [{"id": "T1", "title": "first", "status": "todo"}]});
        let n = take_incoming(&run, &mut text, &mut plan, &mut statuses, &mut state).unwrap();
        assert_eq!(n, 0);
        assert_eq!(plan.tasks.len(), 1);
    }

    #[test]
    fn take_incoming_appends_task_to_plan_and_state() {
        let run = crate::test_dir("handoff-take-append");
        // Create incoming dir with a task file.
        let inc = run.join("incoming");
        std::fs::create_dir_all(&inc).unwrap();
        let content = "### [ ] T2: second\ndo the second thing\n";
        std::fs::write(inc.join("1000-1.md"), content).unwrap();
        let mut text = simple_plan_text();
        let mut plan = parse_plan(&text).unwrap();
        let mut statuses = vec![' '];
        let mut state = json!({"id": "x", "tasks": [{"id": "T1", "title": "first", "status": "todo"}]});
        let n = take_incoming(&run, &mut text, &mut plan, &mut statuses, &mut state).unwrap();
        assert_eq!(n, 1);
        assert_eq!(plan.tasks.len(), 2);
        assert_eq!(plan.tasks[1].id, "T2");
        assert_eq!(plan.tasks[1].title, "second");
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[1], ' '); // todo
        // state task list grew
        let tasks_arr = state["tasks"].as_array().unwrap();
        assert_eq!(tasks_arr.len(), 2);
        assert_eq!(tasks_arr[1]["id"], "T2");
        assert_eq!(tasks_arr[1]["status"], "todo");
        // incoming file was deleted
        assert!(!inc.join("1000-1.md").exists());
        // plan text was updated on disk
        let disk = std::fs::read_to_string(run.join("plan.md")).unwrap();
        assert!(disk.contains("### [ ] T2:"), "plan.md on disk should contain T2:\n{disk}");
    }

    #[test]
    fn take_incoming_multiple_files_oldest_first() {
        let run = crate::test_dir("handoff-take-multi");
        let inc = run.join("incoming");
        std::fs::create_dir_all(&inc).unwrap();
        std::fs::write(inc.join("1000-1.md"), "### [ ] T2: second\ndo it two\n").unwrap();
        std::fs::write(inc.join("2000-2.md"), "### [ ] T3: third\ndo it three\n").unwrap();
        let mut text = simple_plan_text();
        let mut plan = parse_plan(&text).unwrap();
        let mut statuses = vec![' '];
        let mut state = json!({"id": "x", "tasks": [{"id": "T1", "title": "first", "status": "todo"}]});
        let n = take_incoming(&run, &mut text, &mut plan, &mut statuses, &mut state).unwrap();
        assert_eq!(n, 2);
        assert_eq!(plan.tasks.len(), 3);
        // oldest first: T2 then T3
        assert_eq!(plan.tasks[1].id, "T2");
        assert_eq!(plan.tasks[2].id, "T3");
        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses[1], ' ');
        assert_eq!(statuses[2], ' ');
        // all incoming files deleted
        let remaining: Vec<_> = std::fs::read_dir(&inc).unwrap().flatten().map(|e| e.path()).collect();
        assert!(remaining.is_empty(), "incoming dir should be empty: {remaining:?}");
    }

    #[test]
    fn take_incoming_ignores_unparseable_files() {
        let run = crate::test_dir("handoff-take-bad");
        let inc = run.join("incoming");
        std::fs::create_dir_all(&inc).unwrap();
        // A bad file (no title, no tasks)
        std::fs::write(inc.join("1000-bad.md"), "this is not a plan\n").unwrap();
        // A good file
        std::fs::write(inc.join("2000-good.md"), "### [ ] T2: ok\nbody text\n").unwrap();
        let mut text = simple_plan_text();
        let mut plan = parse_plan(&text).unwrap();
        let mut statuses = vec![' '];
        let mut state = json!({"id": "x", "tasks": [{"id": "T1", "title": "first", "status": "todo"}]});
        let n = take_incoming(&run, &mut text, &mut plan, &mut statuses, &mut state).unwrap();
        assert_eq!(n, 1); // only the good one
        assert_eq!(plan.tasks.len(), 2);
        assert_eq!(plan.tasks[1].id, "T2");
        // both files deleted (the bad one is skipped but still cleaned up)
        let remaining: Vec<_> = std::fs::read_dir(&inc).unwrap().flatten().map(|e| e.path()).collect();
        assert!(remaining.is_empty());
    }

    #[test]
    fn take_incoming_updates_existing_status_in_plan_md() {
        let run = crate::test_dir("handoff-take-status");
        let inc = run.join("incoming");
        std::fs::create_dir_all(&inc).unwrap();
        std::fs::write(inc.join("1000-1.md"), "### [ ] T2: second\ndo it\n").unwrap();
        // T1 is done ('x')
        let mut text = "# Handoff: test\n\n## Tasks\n### [x] T1: first\ndo the first thing\n".to_string();
        let mut plan = parse_plan(&text).unwrap();
        let mut statuses = vec!['x'];
        let mut state = json!({"id": "x", "tasks": [{"id": "T1", "title": "first", "status": "done"}]});
        let n = take_incoming(&run, &mut text, &mut plan, &mut statuses, &mut state).unwrap();
        assert_eq!(n, 1);
        // T1's status is preserved, T2 is new with ' '
        assert_eq!(statuses[0], 'x');
        assert_eq!(statuses[1], ' ');
        let disk = std::fs::read_to_string(run.join("plan.md")).unwrap();
        assert!(disk.contains("### [x] T1:"), "T1 status preserved:\n{disk}");
        assert!(disk.contains("### [ ] T2:"), "T2 added:\n{disk}");
    }

    #[test]
    fn check_depends_accepts_earlier_and_rejects_later_unknown_and_self() {
        let ok = vec![task_depends("T1", &[]), task_depends("T2", &["T1"])];
        assert!(check_depends(&ok, &[]).is_ok());
        let fwd = vec![task_depends("T1", &["T2"]), task_depends("T2", &[])];
        assert!(check_depends(&fwd, &[]).unwrap_err().to_string().contains("not an earlier task"));
        let unknown = vec![task_depends("T1", &["T9"])];
        assert!(check_depends(&unknown, &[]).unwrap_err().to_string().contains("T1 depends on T9"));
        assert!(check_depends(&[task_depends("T1", &["T1"])], &[]).is_err());
        // tasks added to a running run may depend on the run's existing tasks
        assert!(check_depends(&[task_depends("T5", &["T1"])], &["T1".to_string()]).is_ok());
    }

    #[test]
    fn parse_plan_protect_and_repeated_depends_lines() {
        let text = "# Handoff: x\n\n## Tasks\n### [ ] T1: a\ndo a\n### [ ] T2: b\ndo b\n### [ ] T3: c\n\
Depends: T1\nDepends: T2\nProtect: tests/**, src/*_tests.rs\ndo c\n";
        let p = parse_plan(text).unwrap();
        assert_eq!(p.tasks[2].depends, vec!["T1".to_string(), "T2".to_string()]);
        assert_eq!(p.tasks[2].protect, vec!["tests/**".to_string(), "src/*_tests.rs".to_string()]);
        assert!(!p.tasks[2].body.contains("Protect"));
        assert!(p.tasks[0].protect.is_empty());
        let bad = "# Handoff: x\n\n## Tasks\n### [ ] T1: a\nProtect: src/[\ndo a\n";
        assert!(parse_plan(bad).unwrap_err().to_string().contains("bad Protect glob"));
    }

    #[test]
    fn protected_change_in_handoff_worktree_is_reported() {
        let d = crate::test_dir("handoff-protect");
        let git = |a: &[&str]| { std::process::Command::new("git").args(a).current_dir(&d).output().unwrap(); };
        git(&["init", "-q"]);
        std::fs::create_dir_all(d.join("tests")).unwrap();
        std::fs::write(d.join("tests/a.rs"), "keep").unwrap();
        std::fs::write(d.join("lib.rs"), "x").unwrap();
        git(&["add", "-A"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        std::fs::write(d.join("lib.rs"), "y").unwrap();
        let globs = vec!["tests/**".to_string()];
        assert!(crate::batch::protected_changes(&d, &globs).is_empty());
        std::fs::write(d.join("tests/a.rs"), "changed").unwrap();
        let touched = crate::batch::protected_changes(&d, &globs);
        assert_eq!(touched, vec!["tests/a.rs".to_string()]);
        assert!(crate::batch::rejected_protected(&touched).starts_with("REJECTED"));
    }

    #[test]
    fn resume_point_is_first_unfinished_task_with_its_failed_commit() {
        let st = json!({"tasks": [
            {"id": "T1", "status": "done", "commit": "a1"},
            {"id": "T2", "status": "failed", "commit": "b2", "failed_branch": "ldg/x-failed-T2"},
            {"id": "T3", "status": "not started"}]});
        assert_eq!(resume_point(&st), Some((1, Some("b2".to_string()))));
        let st = json!({"tasks": [{"id": "T1", "status": "done"}, {"id": "T2", "status": "failed", "commit": "", "failed_branch": ""}]});
        assert_eq!(resume_point(&st), Some((1, None)));
        let st = json!({"tasks": [{"id": "T1", "status": "done"}]});
        assert_eq!(resume_point(&st), None);
    }

    #[test]
    fn last_attempt_takes_the_latest_section_and_clips_from_the_start() {
        let j = "# Journal\n\n## T1 a — attempt 1\nfirst\n\n## T2 b — attempt 1\nother\n\n## T1 a — attempt 2\nsecond try\nFAILED x\n";
        let s = last_attempt(j, "T1", 1500);
        assert!(s.starts_with("## T1 a — attempt 2") && s.ends_with("FAILED x"), "{s}");
        assert!(!s.contains("other"));
        assert_eq!(last_attempt(j, "T1", 8), "...FAILED x");
        assert_eq!(last_attempt(j, "T9", 100), "");
    }

    #[test]
    fn resume_plan_text_keeps_done_resets_others_and_appends_note() {
        let text = "# Handoff: g\n\n## Tasks\n\n### [x] T1: a\ndo a\n\n### [!] T2: b\ndo b\n\n### [ ] T3: c\ndo c\n";
        let st = json!({"tasks": [{"id": "T1", "status": "done"}, {"id": "T2", "status": "failed"}, {"id": "T3", "status": "not started"}]});
        let out = resume_plan_text(text, &st, 1, "NOTE");
        let p = parse_plan(&out).unwrap();
        assert_eq!(p.tasks.iter().map(|t| t.status).collect::<String>(), "x  ");
        assert!(p.tasks[1].body.contains("do b") && p.tasks[1].body.contains("NOTE"), "{out}");
        assert!(!p.tasks[0].body.contains("NOTE") && !p.tasks[2].body.contains("NOTE"));
        // the last task's note goes at the end
        let out = resume_plan_text(text, &st, 2, "LAST");
        assert!(parse_plan(&out).unwrap().tasks[2].body.contains("LAST"));
    }

    #[test]
    fn brief_shows_progress_while_running_and_tally_after() {
        let pid = std::process::id();
        let st = json!({"id": "20261207-161128", "state": "running", "pid": pid, "current": "T4", "tasks": [
            {"id": "T1", "status": "done"}, {"id": "T2", "status": "failed"}, {"id": "T3", "status": "done"},
            {"id": "T4", "status": "running"}, {"id": "T5", "status": "todo"}]});
        assert_eq!(brief(&st, Some("46s · turn 3 · bash: grep x · 15k tok")), "161128 T4 4/5 ✓2 ✗1 · 46s turn 3");
        assert_eq!(brief(&st, None), "161128 T4 4/5 ✓2 ✗1");
        let mut asked = st.clone();
        asked["tasks"][3]["status"] = "asked".into();
        assert!(brief(&asked, None).contains("QUESTION waiting"));
        let fin = json!({"id": "20261207-161128", "state": "finished", "tasks": [{"id": "T1", "status": "done"}, {"id": "T2", "status": "done"}]});
        assert_eq!(brief(&fin, None), "161128 finished ✓2/2");
    }
}
