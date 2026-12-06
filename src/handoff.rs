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

pub const PLAN_FORMAT: &str = r#"# Handoff: <one-line goal>

Policy: stop        <- optional: stop (default) or continue after a failed task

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
    pub context: String,
    pub prepare: Vec<String>,
    pub verify: Vec<String>,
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
    let mut p = Plan { goal: String::new(), keep_going: false, context: String::new(), prepare: vec![],
                       verify: vec![], tasks: vec![] };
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
            }
            "context" => {
                p.context.push_str(t);
                p.context.push('\n');
            }
            "prepare" => p.prepare.extend(section_cmd(t, fence)),
            "verify" => p.verify.extend(section_cmd(t, fence)),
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
pub(crate) fn snapshot(repo: &Path, excludes: &Path) -> Result<(String, String)> {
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
    let tree = run(&["write-tree"])?;
    let _ = std::fs::remove_file(&idx);
    let head_tree = git(repo, &["rev-parse", "HEAD^{tree}"])?;
    if tree == head_tree {
        return Ok((head.clone(), head));
    }
    let c = sh_out(repo, "git", &["-c", "user.name=ldg", "-c", "user.email=ldg@localhost", "commit-tree", &tree,
                                  "-p", &head, "-m", "ldg: snapshot of uncommitted work at handoff"])?;
    Ok((head, c))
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
    let (head, snap) = snapshot(&repo, &artifact_excludes(&run))?;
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
    let mut c = Command::new("caffeinate"); // keep the Mac awake while the run is in progress
    c.arg("-i").arg(&exe).args(["handoff", "run"]).arg(&run)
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
It keeps running after this session ends. Resume later with `ldg handoff status` (or the handoff_status tool).",
        pid, plan.tasks.len(), wt.display(), &snap[..12.min(snap.len())], run.join("plan.md").display()))
}

// ------------------------------------------------------------------ runner
pub(crate) fn run_cmd(cwd: &Path, cmd: &str, timeout: Duration) -> (bool, String) {
    use std::io::Read;
    let child = Command::new("sh").args(["-c", cmd]).current_dir(cwd)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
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

pub(crate) fn verify(wt: &Path, cmds: &[String]) -> (bool, String) {
    let mut all = true;
    let mut out = String::new();
    for c in cmds {
        let (ok, o) = run_cmd(wt, c, Duration::from_secs(900));
        all &= ok;
        let _ = writeln!(out, "{o}\n[{}]", if ok { "ok" } else { "FAILED" });
        if !ok { break; }
    }
    (all, out)
}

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
    let _ = Command::new("osascript")
        .args(["-e", &format!("display notification {:?} with title \"ldg handoff\"", msg)])
        .stdout(Stdio::null()).stderr(Stdio::null()).status();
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

    for c in &plan.prepare {
        let (ok, out) = run_cmd(&wt, c, Duration::from_secs(1800));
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
        let base_prompt = format!(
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
        while attempts < 2 && !ok {
            attempts += 1;
            let prompt = if attempts == 1 { base_prompt.clone() } else {
                format!("{base_prompt}\n\nA PREVIOUS ATTEMPT AT THIS TASK DID NOT PASS. Its report:\n{last_report}\n\n\
Verification output:\n{vout}\n\nInspect the current state of the files (the previous attempt's edits are still there), \
find the root cause and fix it.")
            };
            // the retry gets a smaller budget: if one focused fix doesn't do it, the frontier model should look
            let (timeout_s, max_turns) = if attempts == 1 { (1200, 60) } else { (900, 30) };
            let a = json!({"task": prompt, "cwd": wt, "mode": t.mode, "model": model,
                           "timeout_s": timeout_s, "max_turns": max_turns,
                           "gpu_wait_s": 86400, /* unattended: wait out other GPU work */ "_source": format!("handoff {} {} attempt {attempts}", st["id"].as_str().unwrap_or(""), t.id)});
            let o = delegate::task_run(cfg, &a, None)?;
            turns += o.turns;
            secs += o.secs;
            last_report = o.result.clone();
            let quoted: String = o.result.trim().lines().map(|l| format!("> {l}\n")).collect();
            journal(run, &format!("\n## {} {} — attempt {attempts} ({} turns, {:.0}s, {})\n\n{quoted}",
                                  t.id, t.title, o.turns, o.secs, o.status));
            (ok, vout) = if t.mode == "read" { (o.status == "success", String::new()) } else { verify(&wt, &checks) };
            crate::progress::annotate(&o.transcript, json!({"type": "ldg_grade", "source": "handoff verify",
                                                            "passed": ok, "output": vout.chars().take(4000).collect::<String>()}));
            if !vout.is_empty() {
                journal(run, &format!("\nVerification ({}):\n```\n{}\n```", if ok { "passed" } else { "FAILED" }, vout.trim()));
            }
        }
        // commit whatever the task produced, pass or fail, so it's reviewable
        let mut commit = String::new();
        if git(&wt, &["status", "--porcelain"]).map(|s| !s.is_empty()).unwrap_or(false) {
            let msg = format!("ldg {}: {}{}\n\nHandoff run {} (local model {model}). Verification: {}.",
                              t.id, t.title, if ok { "" } else { " [verification FAILED]" },
                              st["id"].as_str().unwrap_or(""), if ok { "passed" } else { "failed" });
            let ex = artifact_excludes(run);
            let _ = git(&wt, &["-c", &format!("core.excludesFile={}", ex.display()), "add", "-A"]);
            if git(&wt, &["-c", "user.name=ldg (local model)", "-c", "user.email=ldg@localhost",
                          "commit", "-q", "--no-verify", "-m", &msg]).is_ok() {
                commit = git(&wt, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
            }
        }
        statuses[i] = if ok { 'x' } else { '!' };
        text = set_statuses(&text, &statuses);
        std::fs::write(run.join("plan.md"), &text)?;
        st["tasks"][i] = json!({"id": t.id, "title": t.title, "status": if ok { "done" } else { "failed" },
                                "attempts": attempts, "turns": turns, "secs": secs.round(), "commit": commit});
        let summary: String = last_report.lines().take(6).collect::<Vec<_>>().join(" ");
        let _ = writeln!(progress, "- {} {}: {} — {}", t.id, t.title, if ok { "done" } else { "FAILED" },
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
        let (ok, out) = verify(&wt, &plan.verify);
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
    if state == "crashed" { let _ = writeln!(o, "The runner died unexpectedly: see {}", run.join("run.log").display()); }
    let _ = writeln!(o, "\n| task | status | attempts | turns | secs | commit |\n|---|---|---|---|---|---|");
    for t in st["tasks"].as_array().into_iter().flatten() {
        let _ = writeln!(o, "| {} {} | {} | {} | {} | {} | {} |", t["id"].as_str().unwrap_or(""), t["title"].as_str().unwrap_or(""),
                         t["status"].as_str().unwrap_or(""), t["attempts"], t["turns"], t["secs"], t["commit"].as_str().unwrap_or(""));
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
}
