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
                                    verify: vec![], body: String::new() });
                continue;
            }
            if let Some(task) = p.tasks.last_mut() {
                if let Some(m) = t.trim().strip_prefix("Mode:") {
                    task.mode = m.split_whitespace().next().unwrap_or("edit").to_lowercase();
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
}

pub fn start(cfg: &Config, o: StartOpts) -> Result<String> {
    let plan = parse_plan(&o.plan_text)?;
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
    let (head, snap, skipped) = snapshot(&repo, &artifact_excludes(&run))?;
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
run_in_background); it exits when the run ends, which wakes this session.{}{}",
        pid, plan.tasks.len(), wt.display(), &snap[..12.min(snap.len())], run.join("plan.md").display(), skipped_note(&skipped),
        missing_note(&repo, &plan.verify.iter().chain(plan.tasks.iter().flat_map(|t| &t.verify)).cloned().collect::<Vec<_>>(), &plan.tools)))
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
    for (i, t) in plan.tasks.iter().enumerate() {
        if t.status == 'x' || t.status == '-' {
            let _ = writeln!(progress, "- {} {} (done earlier)", t.id, t.title);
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
YOUR TASK — {}: {}\n{}\n\nACCEPTANCE: {}\nDo only this task; later tasks will be handled separately.",
            plan.goal, plan.context, if progress.is_empty() { "(none yet)\n".into() } else { progress.clone() },
            t.id, t.title, t.body.trim(),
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
            (ok, vout) = if t.mode == "read" { (o.status == "success", String::new()) }
                else if baseline.is_some() && crate::checkpoint::capture(&wt, Some(&artifact_excludes(run))) == baseline {
                    (false, NO_CHANGES.to_string())
                } else { verify(&wt, &checks, &tools) };
            crate::progress::annotate(&o.transcript, json!({"type": "ldg_grade", "source": "handoff verify",
                                                            "passed": ok, "output": vout.chars().take(4000).collect::<String>()}));
            // the worker may have passed the checks earlier and broken them later: keep that earlier state
            if !ok && t.mode != "read" && !o.checkpoints.is_empty() {
                let name = format!("{}-{}", st["id"].as_str().unwrap_or(""), t.id);
                if let Some((turn, out)) = crate::checkpoint::recover(&wt, &o.checkpoints, Some(&artifact_excludes(run)), &name,
                                                                      Duration::from_secs(600), &mut || verify(&wt, &checks, &tools)) {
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
        save_state(run, &st)?;
        if !ok && !plan.keep_going {
            for (j, tt) in plan.tasks.iter().enumerate().skip(i + 1) {
                if tt.status != 'x' { st["tasks"][j]["status"] = "not started".into(); }
            }
            st["state"] = "stopped".into();
            st["error"] = format!("{} failed verification after {attempts} attempts", t.id).into();
            break;
        }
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
}
