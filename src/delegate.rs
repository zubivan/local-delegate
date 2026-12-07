//! The three delegation operations, shared by the CLI and the MCP server.
use crate::{config::Config, files::read_files, gpu, ollama::Ollama};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const MAX_FILE_CHARS: usize = 600_000; // ~150-180k tokens of attachments
pub const MAX_TASK_SECS: u64 = 1800;

const ASK_SYSTEM: &str = "You are a precise assistant working for a senior engineer. Answer exactly \
what is asked, concisely, without preamble. When referring to code, cite path:line.";

const READ_TOOLS: &[&str] = &["Read", "Grep", "Glob", "LS"];
const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit"];
// Server-side tools don't exist locally; subagents would just multiply local latency.
const NEVER_TOOLS: &[&str] = &["WebSearch", "WebFetch", "Agent", "Task", "NotebookEdit"];

/// Optional progress callback (MCP progress notifications).
pub type Progress<'a> = Option<&'a (dyn Fn(String) + Sync)>;

/// Run `f`, emitting a progress message every 10s while it runs.
pub fn heartbeat<T>(progress: Progress, label: &str, f: impl FnOnce() -> T) -> T {
    let done = AtomicBool::new(false);
    let t0 = Instant::now();
    std::thread::scope(|s| {
        if let Some(p) = progress {
            let done = &done;
            s.spawn(move || {
                let mut next = 10;
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    let el = t0.elapsed().as_secs();
                    if el >= next {
                        p(format!("{label}: {el}s"));
                        next += 10;
                    }
                }
            });
        }
        let r = f();
        done.store(true, Ordering::Relaxed);
        r
    })
}

/// Run `f`, sending the tracker's summary as progress: within ~3 s of each new step, and every 10 s regardless.
fn heartbeat_tracked<T>(progress: Progress, tracker: &crate::progress::Tracker, f: impl FnOnce() -> T) -> T {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        if let Some(p) = progress {
            let done = &done;
            s.spawn(move || {
                let (mut sent_v, mut sent_at) = (u64::MAX, Instant::now());
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    let v = tracker.version();
                    let since = sent_at.elapsed();
                    if (v != sent_v && since >= Duration::from_secs(3)) || since >= Duration::from_secs(10) {
                        p(format!("local_task {}", tracker.summary()));
                        (sent_v, sent_at) = (v, Instant::now());
                    }
                }
            });
        }
        let r = f();
        done.store(true, Ordering::Relaxed);
        r
    })
}

/// The worker rules file: `LOCAL_DELEGATE_RULES`, default `~/.config/ldg/worker-rules.md`. Appended to every
/// worker's instructions. Lines starting with `#` or `<!--` are notes for humans and are left out.
pub fn rules_path() -> PathBuf {
    std::env::var_os("LOCAL_DELEGATE_RULES").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/ldg/worker-rules.md")
    })
}

fn worker_rules() -> String {
    let text = std::fs::read_to_string(rules_path()).unwrap_or_default();
    text.lines().filter(|l| !l.trim_start().starts_with('#') && !l.trim_start().starts_with("<!--"))
        .collect::<Vec<_>>().join("\n").trim().to_string()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn first_line(s: &str, max: usize) -> String {
    s.lines().next().unwrap_or("").chars().take(max).collect()
}

// ------------------------------------------------------------------ ask
pub fn ask(cfg: &Config, a: &Value, progress: Progress) -> Result<String> {
    let model = cfg.resolve(a["model"].as_str());
    let prompt = a["prompt"].as_str().context("`prompt` is required")?;
    let base = match a["cwd"].as_str() {
        Some(c) => PathBuf::from(c),
        None => std::env::current_dir()?,
    };
    // image files go to the (vision) model as pictures; everything else is inlined as text. ldg converts nothing:
    // other formats (SVG, PDF) reach the model as their text, and the note says so.
    let vision = crate::harness::model_has_vision(cfg, &model);
    let (imgs, texts): (Vec<String>, Vec<String>) = strs(&a["files"]).into_iter().partition(|f| crate::files::is_image(f));
    let (blob, mut notes) = read_files(&texts, &base, MAX_FILE_CHARS);
    for f in texts.iter().filter(|f| crate::files::is_visual_non_image(f)) {
        notes.push(format!("{f} was sent as text: the model sees only {}; convert it to one of those with your own \
tools to show the picture", crate::files::IMAGE_EXTS.join("/")));
    }
    let mut images = vec![];
    for f in &imgs {
        let p = if Path::new(f).is_absolute() { PathBuf::from(f) } else { base.join(f) };
        match std::fs::read(&p) {
            Ok(b) => images.push(crate::files::base64(&b)),
            Err(e) => notes.push(format!("unreadable {}: {e}", p.display())),
        }
    }
    if !images.is_empty() && !vision {
        bail!("{model} cannot see images (no vision capability); pass only text files");
    }
    let user = if blob.is_empty() { prompt.to_string() } else { format!("{blob}\n\n{prompt}") };
    let mut body = json!({
        "model": model,
        "stream": false,
        "think": a["think"].as_bool().unwrap_or(false),
        "keep_alive": "30m",
        "messages": [
            {"role": "system", "content": a["system"].as_str().unwrap_or(ASK_SYSTEM)},
            {"role": "user", "content": user, "images": images},
        ],
        "options": {
            "num_predict": a["max_tokens"].as_u64().unwrap_or(4096),
            "temperature": a["temperature"].as_f64().unwrap_or(0.3),
        },
    });
    if let Some(n) = a["num_ctx"].as_u64() {
        body["options"]["num_ctx"] = n.into(); // note: changing num_ctx reloads the model
    }
    if a["json"].as_bool().unwrap_or(false) {
        body["format"] = "json".into();
    }

    let _gpu = gpu::enter(gpu::Gate::machine(), &format!("local_ask · {}", first_line(prompt, 60)), gpu::Kind::Shared,
                          Duration::from_secs(a["gpu_wait_s"].as_u64().unwrap_or(3600)),
                          &mut |w| if let Some(p) = progress { p(format!("local_ask {}", gpu::waiting_message(w))) },
                          &mut |m| cfg.log(json!({"tool": "local_ask", "gpu": m})))
        .map_err(|e| anyhow::anyhow!("{e}. The request was not sent."))?;
    let ol = Ollama::new(&cfg.ollama, Duration::from_secs(MAX_TASK_SECS));
    let t0 = Instant::now();
    let r = heartbeat(progress, &format!("local_ask[{model}]"), || ol.chat(body))?;
    let secs = t0.elapsed().as_secs_f64();
    let text = r["message"]["content"].as_str().unwrap_or("").trim().to_string();
    let (pin, pout) = (r["prompt_eval_count"].as_u64(), r["eval_count"].as_u64());
    cfg.log(json!({"tool": "local_ask", "model": model, "in": pin, "out": pout, "secs": secs}));
    let notes = if notes.is_empty() { String::new() } else { format!(" notes={}", notes.join("; ")) };
    Ok(format!(
        "{text}\n\n[local_ask model={model} in={} out={} {secs:.1}s{notes}]",
        pin.unwrap_or(0),
        pout.unwrap_or(0)
    ))
}

// ------------------------------------------------------------------ task
#[derive(Debug, Default)]
pub struct TaskOutcome {
    pub model: String,
    pub mode: String,
    pub result: String,
    pub status: String,
    pub turns: u64,
    pub secs: f64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub changes: String,
    pub denials: Vec<String>,
    pub timed_out: bool,
    /// the task's live log (progress::tasks_dir)
    pub log: String,
    /// the task's full transcript (progress::transcripts_dir)
    pub transcript: String,
    /// worktree snapshots (turn, git tree) when args had `"checkpoint": true`: see crate::checkpoint
    pub checkpoints: Vec<(u64, String)>,
}

impl TaskOutcome {
    pub fn render(&self) -> String {
        let mut s = self.result.trim().to_string();
        if !self.changes.is_empty() {
            s += &format!("\n\n[git changes]\n{}", self.changes.trim());
        }
        if !self.denials.is_empty() {
            s += &format!("\n\n[denied tool calls]\n{}", self.denials.join("\n"));
        }
        s += &format!(
            "\n\n[local_task model={} mode={} turns={} {:.0}s in={} out={} status={}]",
            self.model, self.mode, self.turns, self.secs, self.in_tokens, self.out_tokens, self.status
        );
        if !self.log.is_empty() {
            s += &format!("\n[step log: {}]", self.log);
        }
        s
    }
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let o = Command::new("git").arg("-C").arg(cwd).args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// `local_task` / `ldg task`. With `verify` commands, ldg runs them itself after the worker stops, and on failure
/// starts a fresh worker (up to `retries`, default 1) with the failure quoted: `success` then means verified.
pub fn task(cfg: &Config, a: &Value, progress: Progress) -> Result<String> {
    let checks = strs(&a["verify"]);
    if checks.is_empty() {
        return Ok(task_run(cfg, a, progress)?.render());
    }
    let cwd = PathBuf::from(a["cwd"].as_str().context("`cwd` is required")?);
    let tools = crate::tools::Tools::for_task(&a["tools"], &cwd)?;
    let missing = missing_programs(&cwd, &checks, &tools);
    if !missing.is_empty() {
        bail!("the verify commands need programs that are not installed: {}. No worker was started: install them, \
or use checks this machine can run.", missing.join(", "));
    }
    let retries = a["retries"].as_u64().unwrap_or(1).min(3);
    let base = format!("{}\n\nACCEPTANCE: these commands must pass when you are done (run them):\n{}",
                       a["task"].as_str().context("`task` is required")?.trim(),
                       checks.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n"));
    let mut a = a.clone();
    a["task"] = base.clone().into();
    a["checkpoint"] = (a["mode"].as_str() != Some("read")).into();
    let (mut turns, mut secs, mut tin, mut tout) = (0, 0.0, 0, 0);
    for attempt in 1..=retries + 1 {
        if attempt > 1 {
            a["_source"] = format!("{} retry {}", a["_source"].as_str().unwrap_or("cli"), attempt - 1).into();
        }
        let mut o = task_run(cfg, &a, progress)?;
        (turns, secs, tin, tout) = (turns + o.turns, secs + o.secs, tin + o.in_tokens, tout + o.out_tokens);
        if o.status == "preflight_failed" || o.status == "gpu_busy" {
            return Ok(o.render()); // no worker ran: nothing to verify
        }
        if let Some(p) = progress {
            p(format!("local_task attempt {attempt} finished ({}); running verification", o.status));
        }
        let (mut ok, mut out) = crate::handoff::verify(&cwd, &checks, &tools);
        crate::progress::annotate(&o.transcript, json!({"type": "ldg_grade", "source": "local_task verify",
                                                        "passed": ok, "output": out.chars().take(4000).collect::<String>()}));
        // passed earlier and broke it later: keep the newest snapshot that passes (crate::checkpoint)
        if !ok && !o.checkpoints.is_empty() {
            let name = format!("task-{}", crate::handoff::now());
            if let Some((turn, vout)) = crate::checkpoint::recover(&cwd, &o.checkpoints, None, &name, Duration::from_secs(600),
                                                                   &mut || crate::handoff::verify(&cwd, &checks, &tools)) {
                (ok, out) = (true, format!("{vout}\n[files restored to the worker's state at turn {turn}: its later edits \
failed verification; they are kept at refs/ldg/discarded/{name}]"));
            }
        }
        // a worker stopped by max_turns, timeout or stuck fails the same way again with the same task
        let worker_status = o.status.clone();
        let hopeless = worker_status != "success";
        if ok || attempt > retries || hopeless {
            (o.turns, o.secs, o.in_tokens, o.out_tokens) = (turns, secs, tin, tout);
            o.status = if ok { "success".into() } else { "verify_failed".into() };
            o.result = format!("{}\n\n[verification by ldg: {} after {attempt} attempt{}{}]\n{}", o.result.trim(),
                               if ok { "passed" } else { "FAILED" }, if attempt == 1 { "" } else { "s" },
                               if !ok && hopeless && attempt <= retries {
                                   format!("; not retried: the worker ended with {}, so a retry with the same task \
would likely fail the same way. Give it the missing information (exact algorithm, command) or do it yourself", worker_status.replace('_', " "))
                               } else { String::new() }, out.trim());
            return Ok(o.render());
        }
        if let Some(p) = progress {
            p(format!("local_task verification failed: retrying with a fresh worker (attempt {})", attempt + 1));
        }
        a["task"] = format!("{base}\n\nA PREVIOUS ATTEMPT DID NOT PASS. Its report:\n{}\n\nVerification output:\n{}\n\n\
Its edits are still in place: inspect the files, find the root cause and fix it.", o.result.trim(), out.trim()).into();
    }
    unreachable!()
}

pub fn task_run(cfg: &Config, a: &Value, progress: Progress) -> Result<TaskOutcome> {
    // Harness spec: `name[+option...]`, e.g. `claude`, `pi+think-off`, `claude+out32k+proxy`.
    //   think-off  thinking off (Ollama ignores thinking budgets): pi does it natively, other harnesses
    //              go through ldg's proxy, which rewrites each request
    //   out32k     32k output tokens per response instead of 16k (thinking counts against it)
    //   proxy      route through the proxy only to log prefix reuse / time-to-first-byte (also: LDG_PROXY_LOG)
    let spec = a["harness"].as_str().filter(|h| !h.is_empty()).unwrap_or(&cfg.harness).to_string();
    let mut parts = spec.split('+');
    let harness = parts.next().unwrap_or("claude").to_string();
    let opts: Vec<&str> = parts.collect();
    if !crate::harness::valid_spec(&spec) {
        bail!("bad harness spec {spec}: name in {:?}, options in {:?} (guards: pi only)",
              crate::harness::HARNESSES, crate::harness::OPTIONS);
    }
    let mut local = cfg.clone();
    if opts.contains(&"out32k") {
        local.max_output = 32000;
    }
    let log = std::env::var("LDG_PROXY_LOG").ok().filter(|s| !s.is_empty());
    let think_off = opts.contains(&"think-off");
    let native_off = think_off && harness == "pi";
    let _proxy = if (think_off && !native_off) || opts.contains(&"proxy") || log.is_some() {
        let p = crate::proxy::start(&cfg.ollama, crate::proxy::ProxyOpts {
            think_off: think_off && !native_off,
            log: log.map(PathBuf::from),
            label: spec.clone(),
        })?;
        local.ollama = p.url.clone();
        Some(p)
    } else {
        None
    };
    let cfg = &local;
    let model = cfg.resolve(a["model"].as_str());
    let prompt = a["task"].as_str().context("`task` is required")?;
    let cwd = PathBuf::from(a["cwd"].as_str().context("`cwd` is required")?);
    let cwd = cwd.canonicalize().with_context(|| format!("cwd {}", cwd.display()))?;
    if !cwd.is_dir() {
        bail!("cwd is not a directory: {}", cwd.display());
    }
    // tooling the caller provides (crate::tools): a directory that isn't there is the caller's mistake, said at once
    let tools = crate::tools::Tools::for_task(&a["tools"], &cwd)?;
    let tool_problems: Vec<String> = tools.assess().into_iter().filter(|l| l.starts_with("missing")).collect();
    if !tool_problems.is_empty() {
        bail!("provided tools are not usable: {}. No worker was started.", tool_problems.join("; "));
    }
    let edit = a["mode"].as_str() == Some("edit");
    let max_turns = a["max_turns"].as_u64().unwrap_or(if edit { 50 } else { 30 });
    // Edit mode: any shell command, but inside Claude Code's OS sandbox (Seatbelt on macOS):
    // writes confined to cwd (+ temp), no network. The allowlist still applies when sandbox=false.
    let sandbox = edit && a["sandbox"].as_bool().unwrap_or(true);
    let timeout = a["timeout_s"].as_u64().unwrap_or(900).min(MAX_TASK_SECS);

    let mut allowed: Vec<String> = READ_TOOLS.iter().map(|s| s.to_string()).collect();
    let mut disallowed: Vec<String> = NEVER_TOOLS.iter().map(|s| s.to_string()).collect();
    for c in strs(&a["allow_commands"]) {
        let c = c.trim_end_matches(['*', ' ']).to_string();
        allowed.push(format!("Bash({c})"));
        allowed.push(format!("Bash({c} *)"));
    }
    if sandbox {
        // The OS sandbox is the boundary: Claude Code's own command checks would still ask for approval
        // (= deny, headless) on harmless shapes such as `RUSTFLAGS=.. cargo build` or redirects to
        // absolute paths, and workers burned turns retrying them.
        allowed.push("Bash".into());
    }
    if edit {
        allowed.extend(EDIT_TOOLS.iter().map(|s| s.to_string()));
    } else {
        disallowed.extend(EDIT_TOOLS.iter().map(|s| s.to_string()));
    }
    let guidance = format!(
        "You are a delegated worker running on a local model. A supervising agent reads ONLY your final \
message, so make it a complete, self-contained report: what you found or changed (file paths, line \
numbers), how you verified it, and anything you could not do. Stay strictly within the task; do not \
ask questions, make reasonable assumptions and state them. This machine runs macOS: command-line tools are \
the BSD versions (no GNU-only flags such as `cat -A`, `sed -i` needs `''`, `grep -P` is missing). {}{}{}",
        if edit {
            "You may edit files under the working directory. Check your work before finishing: run the task's \
acceptance commands, or the project's tests or build, or inspect the result. Shell commands run in a sandbox: writes outside the working directory and network \
access fail; put scratch files under the working directory or $TMPDIR, never /tmp. Prefer the \
Edit/Write tools over shell redirection for changing files. If a command fails because of the environment \
rather than the code (no network, a dependency that is not downloaded, a missing tool, permission denied), do \
not look for workarounds: stop, and report the exact command and its error in your final message. \
Never make a check pass by editing the check or tests you were given, or by creating files it looks for: fix the \
code, or report why you cannot. Change only the code the task is about; never delete or rewrite unrelated code. \
There is no network: never try to download code or documentation. In your report, describe what your final checks \
actually showed (quote their output), not what you intended to build. "
        } else {
            "You are read-only: never attempt to modify anything. "
        },
        if crate::harness::model_has_vision(cfg, &model) {
            "You can see images: open png, jpg, gif, webp or bmp files with the read tool to look at them. Other \
formats (SVG, PDF) show only as text: convert them with a tool the task or project provides, and if there is none, \
say in your report that you could not look at the result. Transparent areas may look black: put the picture on a \
white background before judging it. Judge visual output by looking at it, not only from the code. "
        } else {
            "You cannot see images: if the task needs you to judge a picture, say so in your report instead of \
guessing from the code. "
        },
        tools.guidance() + a["system"].as_str().unwrap_or("")
    );
    // Rules learned from reviewing earlier runs' transcripts (skill analyze-delegations).
    let rules = worker_rules();
    let guidance = if rules.is_empty() { guidance } else {
        format!("{guidance}\n\nRules from reviews of earlier delegated runs:\n{rules}")
    };
    let setup = json!({"guidance": guidance, "mode": if edit { "edit" } else { "read" }, "max_turns": max_turns,
                       "timeout_s": timeout, "spec": spec,
                       "source": a["_source"].as_str().unwrap_or("cli"), "tools": tools.assess(), /* no env values */
                       "checkpoint": a["checkpoint"], "checkpoint_excludes": a["checkpoint_excludes"]});

    // Preflight: a worker in the sandbox has no network, so dependencies that are not downloaded can't be fixed
    // from inside. Check them as the worker will see them and fail in seconds with the exact error.
    if edit && (sandbox || harness != "claude") {
        for (what, argv) in crate::harness::preflight_checks(&cwd) {
            let mut c = crate::harness::sandboxed("preflight", &cwd, true, &argv)?;
            c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            let (_, err, _, ok) = run_capture(c, Duration::from_secs(120), None)?;
            if !ok {
                let msg = format!(
                    "Preflight failed: {what} are not available offline, so a sandboxed worker (no network) could \
not build or test this project. No worker was started.\n\n$ {} (in {}, worker sandbox)\n{}{}\n\nFix: run \
`cargo fetch` in that directory (it needs the network), then delegate again.",
                    argv.join(" "), cwd.display(), tail(&err, 1500), "");
                cfg.log(json!({"tool": "local_task", "harness": harness, "model": model, "status": "preflight_failed"}));
                return Ok(TaskOutcome { model, mode: "preflight".into(), result: msg, status: "preflight_failed".into(),
                                        ..Default::default() });
            }
        }
    }

    // one GPU queue for all sessions; held until the worker ends, and timing starts after the wait
    let label = format!("{} · {}", a["_source"].as_str().unwrap_or("cli"), first_line(a["task"].as_str().unwrap_or(""), 60));
    let _gpu = match gpu::enter(gpu::Gate::machine(), &label, gpu::Kind::Shared,
                                Duration::from_secs(a["gpu_wait_s"].as_u64().unwrap_or(3600)),
                                &mut |w| if let Some(p) = progress { p(format!("local_task {}", gpu::waiting_message(w))) },
                                &mut |m| cfg.log(json!({"tool": "local_task", "gpu": m}))) {
        Ok(g) => g,
        Err(msg) => {
            cfg.log(json!({"tool": "local_task", "harness": harness, "model": model, "status": "gpu_busy"}));
            return Ok(TaskOutcome { model, mode: "gpu".into(), result: format!("{msg}. No worker was started."),
                                    status: "gpu_busy".into(), ..Default::default() });
        }
    };

    if harness != "claude" {
        return other_harness(cfg, &harness, opts.contains(&"guards"), native_off, &model, prompt, &guidance, &cwd, edit,
                             !strs(&a["allow_commands"]).is_empty(), max_turns, timeout, setup, progress, &tools);
    }
    let mut cmd = Command::new(&cfg.claude);
    cmd.current_dir(&cwd)
        .args(["--bare", "-p", prompt, "--model", &model])
        // stream-json: one event per line, for live progress; its last line is the same result object as `json`
        .args(["--output-format", "stream-json", "--verbose", "--max-turns", &max_turns.to_string()])
        .args(["--permission-mode", if edit { "acceptEdits" } else { "default" }])
        .args(["--no-session-persistence", "--strict-mcp-config"])
        .args(["--append-system-prompt", &guidance])
        .args(if sandbox {
            vec!["--settings", r#"{"sandbox":{"enabled":true,"autoAllowBashIfSandboxed":true,"allowUnsandboxedCommands":false}}"#]
        } else {
            vec![]
        })
        .arg("--allowedTools")
        .args(&allowed)
        .arg("--disallowedTools")
        .args(&disallowed)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, _) in std::env::vars() {
        if k.starts_with("ANTHROPIC_") || k.starts_with("CLAUDE_CODE_") || k == "CLAUDECODE" {
            cmd.env_remove(k);
        }
    }
    cmd.envs(cfg.claude_env(&model));
    tools.apply(&mut cmd); // PATH and env; `writable` needs ldg's own sandbox (the other harnesses)

    let before = git(&cwd, &["status", "--porcelain"]);
    let t0 = Instant::now();
    let tracker = crate::progress::Tracker::new("claude", &model, &cwd, prompt, setup);
    let (stdout, stderr, timed_out) = heartbeat_tracked(progress, &tracker, || {
        run_with_timeout(cmd, Duration::from_secs(timeout), Some(&tracker))
    })?;
    let secs = t0.elapsed().as_secs_f64();
    let result_line = stdout.lines().rev()
        .find(|l| serde_json::from_str::<Value>(l).is_ok_and(|v| v["type"] == "result"))
        .unwrap_or("");

    let mut o = TaskOutcome {
        model: model.clone(),
        mode: if sandbox { "edit+sandbox" } else if edit { "edit" } else { "read" }.into(),
        secs,
        timed_out,
        ..Default::default()
    };
    match serde_json::from_str::<Value>(result_line) {
        Ok(v) => {
            o.result = v["result"].as_str().unwrap_or("").to_string();
            o.status = v["subtype"].as_str().unwrap_or("?").to_string();
            o.turns = v["num_turns"].as_u64().unwrap_or(0);
            let u = &v["usage"];
            o.in_tokens = u["input_tokens"].as_u64().unwrap_or(0) + u["cache_read_input_tokens"].as_u64().unwrap_or(0);
            o.out_tokens = u["output_tokens"].as_u64().unwrap_or(0);
            if let Some(d) = v["permission_denials"].as_array() {
                let mut names: Vec<String> = d
                    .iter()
                    .map(|x| {
                        let input = x["tool_input"].to_string();
                        format!("{}({})", x["tool_name"].as_str().unwrap_or("?"), &input[..input.len().min(100)])
                    })
                    .collect();
                names.sort();
                names.dedup();
                names.truncate(10);
                o.denials = names;
            }
        }
        Err(_) => {
            o.status = if timed_out { "timeout".into() } else { "error".into() };
            o.result = format!(
                "local_task produced no JSON result{}.\nstdout tail: {}\nstderr tail: {}",
                if timed_out { format!(" (timed out after {timeout}s; partial edits may be on disk)") } else { String::new() },
                tail(&stdout, 1500),
                tail(&stderr, 1500)
            );
        }
    }
    if o.timed_out {
        o.status = "timeout".into();
    }
    mark_stuck(&mut o, &tracker);
    let after = git(&cwd, &["status", "--porcelain"]);
    if after.is_some() && after != before {
        let stat = git(&cwd, &["diff", "--stat"]).unwrap_or_default();
        o.changes = format!("{}\n{}", after.unwrap_or_default().trim_end(), stat.trim_end());
    }
    tracker.finish(&o.status, o.turns, o.in_tokens, o.out_tokens, &o.result, &o.changes);
    o.log = tracker.log_path.to_string_lossy().into();
    o.transcript = tracker.transcript_path.to_string_lossy().into();
    o.checkpoints = tracker.checkpoints();
    cfg.log(json!({"tool": "local_task", "model": o.model, "mode": o.mode, "turns": o.turns,
                   "secs": o.secs, "status": o.status, "denials": o.denials.len(), "task_log": o.log}));
    Ok(o)
}

/// A worker stopped by stuck detection: say so, with the reason, instead of a generic error or missing report.
fn mark_stuck(o: &mut TaskOutcome, tracker: &crate::progress::Tracker) {
    if let Some(r) = tracker.stuck() {
        o.status = "stuck".into();
        let partial = if o.result.trim().is_empty() || o.result.starts_with("local_task produced no JSON") {
            String::new()
        } else {
            format!("\n\n{}", o.result.trim())
        };
        o.result = format!("[stopped by ldg: the worker looked stuck: {r}. Its edits so far are on disk and unverified. \
Re-delegate with the missing information (e.g. the exact algorithm or command), or do it yourself.]{partial}");
    }
}

#[allow(clippy::too_many_arguments)]
fn other_harness(cfg: &Config, harness: &str, guards: bool, think_off: bool, model: &str, prompt: &str, guidance: &str, cwd: &Path, edit: bool,
                 shell: bool, max_turns: u64, timeout: u64, setup: Value, progress: Progress,
                 tools: &crate::tools::Tools) -> Result<TaskOutcome> {
    let spec = crate::harness::Spec { model, prompt, guidance, cwd, edit, shell, max_turns, guards, think_off, tools };
    let (cmd, home) = crate::harness::command(cfg, harness, &spec)?;
    let before = git(cwd, &["status", "--porcelain"]);
    let t0 = Instant::now();
    let tracker = crate::progress::Tracker::new(harness, model, cwd, prompt, setup);
    let (stdout, stderr, timed_out) = heartbeat_tracked(progress, &tracker, || {
        run_with_timeout(cmd, Duration::from_secs(timeout), Some(&tracker))
    })?;
    let p = crate::harness::parse(harness, &stdout, &home);
    let mut o = TaskOutcome {
        model: model.to_string(),
        mode: format!("{}+seatbelt via {harness}", if edit { "edit" } else { "read" }),
        secs: t0.elapsed().as_secs_f64(),
        timed_out,
        result: p.result,
        status: if timed_out { "timeout".into() } else { p.status },
        turns: p.turns,
        in_tokens: p.in_tokens,
        out_tokens: p.out_tokens,
        ..Default::default()
    };
    // ldg's pi extension stops the agent past max_turns, and pi then ends normally: that is not a success
    // (incident 2026-12-06: a worker that never got its tests to run was reported as status=success).
    if !timed_out && max_turns > 0 && o.turns > max_turns {
        o.status = "max_turns".into();
        o.result = format!("[stopped at the turn limit ({max_turns}) before finishing; the work below is unverified]\n\n{}",
                           o.result);
    }
    mark_stuck(&mut o, &tracker);
    if o.result.trim().is_empty() {
        o.result = format!("{harness} produced no final message{}.\nstdout tail: {}\nstderr tail: {}",
            if timed_out { format!(" (timed out after {timeout}s; partial edits may be on disk)") } else { String::new() },
            tail(&stdout, 1500), tail(&stderr, 1500));
    }
    let after = git(cwd, &["status", "--porcelain"]);
    if after.is_some() && after != before {
        let stat = git(cwd, &["diff", "--stat"]).unwrap_or_default();
        o.changes = format!("{}\n{}", after.unwrap_or_default().trim_end(), stat.trim_end());
    }
    tracker.finish(&o.status, o.turns, o.in_tokens, o.out_tokens, &o.result, &o.changes);
    o.log = tracker.log_path.to_string_lossy().into();
    o.transcript = tracker.transcript_path.to_string_lossy().into();
    o.checkpoints = tracker.checkpoints();
    cfg.log(json!({"tool": "local_task", "harness": harness, "model": o.model, "mode": o.mode, "turns": o.turns,
                   "secs": o.secs, "status": o.status, "task_log": o.log}));
    Ok(o)
}

fn tail(s: &str, n: usize) -> &str {
    let mut i = s.len().saturating_sub(n);
    while !s.is_char_boundary(i) {
        i += 1;
    }
    &s[i..]
}

/// Spawn, collect stdout/stderr on threads, kill after `timeout`. Each stdout line also goes to `tracker` as it
/// arrives (live progress).
fn run_with_timeout(cmd: Command, timeout: Duration, tracker: Option<&crate::progress::Tracker>)
    -> Result<(String, String, bool)> {
    run_capture(cmd, timeout, tracker).map(|(o, e, t, _)| (o, e, t))
}

/// Like run_with_timeout, plus whether the command exited successfully.
fn run_capture(mut cmd: Command, timeout: Duration, tracker: Option<&crate::progress::Tracker>)
    -> Result<(String, String, bool, bool)> {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    cmd.process_group(0); // so a timeout kills the harness's children too (node, shells, test runs)
    let mut child = cmd.spawn().with_context(|| format!("spawning {:?}", cmd.get_program()))?;
    let so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    std::thread::scope(|sc| {
        let ho = sc.spawn(move || {
            let mut r = std::io::BufReader::new(so);
            let (mut all, mut buf) = (String::new(), Vec::new());
            while r.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
                let line = String::from_utf8_lossy(&buf);
                if let Some(t) = tracker {
                    t.on_line(line.trim_end());
                }
                all.push_str(&line);
                buf.clear();
            }
            all
        });
        let he = sc.spawn(move || {
            let mut s = String::new();
            let _ = se.read_to_string(&mut s);
            s
        });
        let t0 = Instant::now();
        let (mut timed_out, mut success) = (false, false);
        loop {
            if let Some(st) = child.try_wait()? {
                success = st.success();
                break;
            }
            let stuck = tracker.is_some_and(|t| t.stuck().is_some());
            if t0.elapsed() > timeout || stuck {
                let pg = format!("-{}", child.id());
                let _ = Command::new("kill").args(["-TERM", "--", &pg]).status();
                std::thread::sleep(Duration::from_secs(2));
                // stderr silenced: once TERM worked, only the unreaped leader is left and macOS answers EPERM
                let _ = Command::new("kill").args(["-KILL", "--", &pg]).stderr(std::process::Stdio::null()).status();
                let _ = child.kill();
                let _ = child.wait();
                timed_out = !stuck;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok((ho.join().unwrap_or_default(), he.join().unwrap_or_default(), timed_out, success))
    })
}

// ------------------------------------------------------------------ status
/// What delegated workers can and cannot do on this machine. ldg adds no tools of its own: whatever a task needs
/// beyond this (converters, renderers, test runners) must already be installed or come from the project.
fn limits(cfg: &Config) -> String {
    let sees = |m: &str| if crate::harness::model_has_vision(cfg, &cfg.resolve(Some(m))) {
        format!("sees {}", crate::files::IMAGE_EXTS.join("/"))
    } else { "no images".into() };
    format!("limits of delegated work:\n  images: smart {} · fast {} · handoff {}; other formats (SVG, PDF) only as text: convert them with your own tools\n  edit tasks run sandboxed: writes only under cwd and temp dirs, no network (fetch dependencies first; edit tasks \
check this before starting)\n  tools: what is installed on this Mac (BSD command-line tools) plus what you provide: `tools` on local_task / \
batch_start, `## Tools` in a handoff plan, or {} for every task (path, env, writable). ldg checks that verify \
commands' programs exist before starting.\n{}",
            sees(&cfg.model), sees(&cfg.fast_model), sees(&cfg.handoff_model), crate::tools::config_path().display(),
            match crate::tools::Tools::for_task(&Value::Null, Path::new("/")) {
                Err(e) => format!("  provided for every task: unreadable: {e:#}\n"),
                Ok(t) if t.is_empty() => String::new(),
                Ok(t) => t.assess().iter().map(|l| format!("  provided for every task: {l}\n")).collect(),
            })
}

/// Programs that `cmds` start and that cannot be found from `cwd` (first word after `VAR=x` assignments and `!`;
/// shell builtins count as found). A check that can't run would fail only after the whole task.
pub(crate) fn missing_programs(cwd: &Path, cmds: &[String], tools: &crate::tools::Tools) -> Vec<String> {
    let mut missing = vec![];
    for c in cmds {
        for part in shell_parts(c) {
            let Some(prog) = part.split_whitespace().find(|w| *w != "!" && !(w.contains('=') && !w.starts_with('='))) else { continue };
            let prog = prog.trim_matches(['(', ')', '"', '\'']);
            if prog.is_empty() || missing.iter().any(|m: &String| m.starts_with(&format!("{prog} "))) { continue; }
            let found = if prog.contains('/') { cwd.join(prog).exists() } else {
                let mut c = Command::new("sh");
                c.arg("-c").arg(format!("command -v {prog}")).current_dir(cwd).stdout(Stdio::null()).stderr(Stdio::null());
                tools.apply(&mut c);
                c.status().is_ok_and(|s| s.success())
            };
            if !found { missing.push(format!("{prog} (in `{c}`)")); }
        }
    }
    missing
}

/// The simple commands of a shell line: split at unquoted `|`, `;`, `&` (so `&&`, `||` too) and newlines.
fn shell_parts(c: &str) -> Vec<String> {
    let (mut parts, mut cur, mut quote) = (vec![], String::new(), None::<char>);
    let chars: Vec<char> = c.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        // `2>&1`, `&>f`, `<&3` are redirections, not command separators
        let redirect = ch == '&' && (i > 0 && matches!(chars[i - 1], '>' | '<') || chars.get(i + 1) == Some(&'>'));
        match (quote, ch) {
            (Some(q), _) if ch == q => { quote = None; cur.push(ch); }
            (Some(_), _) => cur.push(ch),
            (None, '\'' | '"') => { quote = Some(ch); cur.push(ch); }
            (None, '&') if redirect => cur.push(ch),
            (None, '|' | ';' | '&' | '\n') => parts.push(std::mem::take(&mut cur)),
            _ => cur.push(ch),
        }
    }
    parts.push(cur);
    parts.into_iter().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect()
}

pub fn status(cfg: &Config) -> Result<String> {
    let ol = Ollama::new(&cfg.ollama, Duration::from_secs(5));
    let ver = ol.get("/api/version").map_err(|e| {
        anyhow::anyhow!("Ollama unreachable at {}: {e}. Start it with `open -a Ollama`.", cfg.ollama)
    })?;
    let tags = ol.get("/api/tags")?;
    let ps = ol.get("/api/ps")?;
    let empty = vec![];
    let models = tags["models"].as_array().unwrap_or(&empty);
    let loaded = ps["models"].as_array().unwrap_or(&empty);
    let have = |n: &str| models.iter().any(|m| m["name"] == n || m["name"] == format!("{n}:latest"));
    let mut out = format!(
        "ollama {} at {}\nclaude binary: {}\naliases: smart={}{}  fast={}{}  handoff={}{}\nmodels:\n",
        ver["version"].as_str().unwrap_or("?"),
        cfg.ollama,
        cfg.claude,
        cfg.model,
        if have(&cfg.model) { "" } else { " (MISSING: run scripts/setup.sh)" },
        cfg.fast_model,
        if have(&cfg.fast_model) { "" } else { " (MISSING)" },
        cfg.handoff_model,
        if have(&cfg.handoff_model) { "" } else { " (MISSING: handoffs use smart)" },
    );
    for m in models {
        let name = m["name"].as_str().unwrap_or("?");
        let d = &m["details"];
        let l = loaded.iter().find(|x| x["name"] == name);
        out += &format!(
            "  {:44} {:5.1}GB {:>7} {:8}{}\n",
            name,
            m["size"].as_f64().unwrap_or(0.0) / 1e9,
            d["parameter_size"].as_str().unwrap_or(""),
            d["quantization_level"].as_str().unwrap_or(""),
            l.map(|l| format!("  [loaded ctx={} {:.1}GB]", l["context_length"], l["size"].as_f64().unwrap_or(0.0) / 1e9))
                .unwrap_or_default()
        );
    }
    if let Ok(gate) = gpu::Gate::machine() {
        out += &format!("{}\n", gpu::describe(&gate, &gate.snapshot()));
    }
    out += &limits(cfg);
    let tasks = crate::progress::list(3600);
    out += "local tasks (running, or finished in the last hour; live step log: tail -f <log>):\n";
    if tasks.is_empty() {
        out += "  none\n";
    }
    for t in tasks {
        out += &format!("  {t}\n");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_programs_missing_from_check_commands() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        assert!(ok("cargo test -q && grep -q \"a|b; c\" out.txt 2>&1 | tail -3").is_empty());
        assert!(ok("RUST_LOG=1 ! false; [ -f x ] || echo no; for f in a; do test -n $f; done").is_empty());
        assert_eq!(ok("ls && no-such-tool-xyz --check"), vec!["no-such-tool-xyz (in `ls && no-such-tool-xyz --check`)"]);
        assert_eq!(ok("./missing.sh").len(), 1);
    }
}
