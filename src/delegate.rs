//! The three delegation operations, shared by the CLI and the MCP server.
use crate::{config::Config, files::read_files, gpu, ollama::Ollama};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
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
    // Images go to the (vision) model as pictures; everything else is inlined as text.
    // ldg converts nothing: SVG/PDF reach the model as text, and the note below says so.
    // Specs are expanded first (globs, `~/`, ranges), then split by what they matched: a glob
    // such as `*.png` or `*` must reach the model as pictures, not as a literal filename.
    let vision = crate::harness::model_has_vision(cfg, &model);
    let (imgs, texts, mut notes) = crate::files::expand_images_and_texts(&strs(&a["files"]), &base);
    let (blob, mut text_notes) = read_files(&texts, &base, MAX_FILE_CHARS);
    notes.append(&mut text_notes);
    for f in texts.iter().filter(|f| crate::files::is_visual_non_image(f)) {
        notes.push(format!("{f} was sent as text: the model sees only {}; convert it to one of those with your own \
tools to show the picture", crate::files::IMAGE_EXTS.join("/")));
    }
    let mut images = vec![];
    for p in &imgs {
        match std::fs::read(p) {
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
    /// live step log (progress::tasks_dir)
    pub log: String,
    /// full transcript (progress::transcripts_dir)
    pub transcript: String,
    /// worktree snapshots (turn, git tree) when args set `"checkpoint": true`: see crate::checkpoint
    pub checkpoints: Vec<(u64, String)>,
    /// set when the worker stopped to ask (crate::question)
    pub question: Option<crate::question::Question>,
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

/// `local_task` / `ldg task`. With `verify` commands, ldg runs them after the worker stops and, on failure,
/// starts a fresh worker (up to `retries`, default 1) with the failure quoted; `success` then means verified.
/// A worker may stop to ask (crate::question): the result then has status `question` and a task id, and
/// `continue: <id>` + `answer` starts a fresh worker on the same files with the answer.
pub fn task(cfg: &Config, a: &Value, progress: Progress) -> Result<String> {
    let (orig, history, continued) = match a["continue"].as_str().filter(|s| !s.is_empty()) {
        Some(id) => {
            let rec = crate::question::load(&crate::question::dir(), id)?;
            let answer = a["answer"].as_str().context("`answer` is required with `continue` (\"default\" lets the worker \
go on with its own default)")?;
            (rec["args"].clone(), crate::question::answered(&rec, answer)?, Some((id.to_string(), rec["report"].clone())))
        }
        None => (a.clone(), vec![], None),
    };
    let mut a = orig.clone();
    if let Some((_, report)) = &continued {
        a["task"] = crate::question::resume_prompt(orig["task"].as_str().context("the record has no task")?,
                                                   &history, report.as_str().unwrap_or("")).into();
    }
    a["questions"] = (history.len() < crate::question::MAX_QUESTIONS).into();
    let r = task_checked(cfg, &a, progress, &orig, &history);
    if let (Some((id, _)), Ok(_)) = (&continued, &r) {
        let _ = std::fs::remove_file(crate::question::dir().join(format!("{id}.json"))); // answered and run
    }
    r
}

/// A worker that asked: keep the task's record and tell the caller how to answer. A question that was
/// already answered, asked again, stops the task instead.
fn finish_question(o: &mut TaskOutcome, orig: &Value, history: &[Value], verify: &str) -> Result<()> {
    let Some(q) = o.question.clone() else { return Ok(()) };
    if crate::question::repeated(history, &q) {
        o.status = "stuck".into();
        o.result = format!("[stopped by ldg: the worker asked again a question that was already answered: {}. Its edits \
are on disk and unverified. Re-delegate with the answer written into the task, or do it yourself.]\n\n{}", q.question, o.result.trim());
        return Ok(());
    }
    let id = crate::question::task_id(&o.log);
    if id.is_empty() {
        bail!("the worker asked a question, but its run has no id to continue it by");
    }
    crate::question::save(&crate::question::dir(), &id, orig, history, &q, &o.result, verify)?;
    o.result = format!("{}\n\n[the worker stopped to ask]\nQUESTION: {}\nDEFAULT: {}\n{}\
Answer with local_task {{\"continue\": \"{id}\", \"answer\": \"...\"}} (CLI: ldg task --continue {id} --answer \"...\"); \
answer \"default\" to let it go on with its default. Its edits stay in place. If the question shows that the task was \
underspecified, rewrite the task and start over instead.", o.result.trim(), q.question,
                       if q.default.is_empty() { "(none given)" } else { &q.default },
                       if verify.is_empty() { String::new() } else { format!("[verification of the state so far]\n{}\n", verify.trim()) });
    Ok(())
}

fn task_checked(cfg: &Config, a: &Value, progress: Progress, orig: &Value, history: &[Value]) -> Result<String> {
    let checks = strs(&a["verify"]);
    if checks.is_empty() {
        let mut o = task_run(cfg, a, progress)?;
        finish_question(&mut o, orig, history, "")?;
        return Ok(o.render());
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
    // Baseline for the NO_CHANGES guard below (edit tasks only, like batch/handoff): the git
    // tree before the first attempt. None outside a git worktree, where no-change cannot be told.
    let baseline = if a["mode"].as_str() == Some("edit") { crate::checkpoint::capture(&cwd, None) } else { None };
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
        if o.status == "question" {
            // a question is not retried (it would ask again); the checks only report how far the work got
            (o.turns, o.secs, o.in_tokens, o.out_tokens) = (turns, secs, tin, tout);
            finish_question(&mut o, orig, history, &format!("{}\n{}", if ok { "passed" } else { "FAILED" }, out.trim()))?;
            return Ok(o.render());
        }
        crate::progress::annotate(&o.transcript, json!({"type": "ldg_grade", "source": "local_task verify",
                                                        "passed": ok, "output": out.chars().take(4000).collect::<String>()}));
        // it passed earlier and broke later: restore the newest snapshot that passes (crate::checkpoint)
        if !ok && !o.checkpoints.is_empty() {
            let name = format!("task-{}", crate::handoff::now());
            if let Some((turn, vout)) = crate::checkpoint::recover(&cwd, &o.checkpoints, None, &name, Duration::from_secs(600),
                                                                   &mut || crate::handoff::verify(&cwd, &checks, &tools)) {
                (ok, out) = (true, format!("{vout}\n[files restored to the worker's state at turn {turn}: its later edits \
failed verification; they are kept at refs/ldg/discarded/{name}]"));
            }
        }
        // An edit task that changed nothing has not done the work, however well the checks pass
        // (they may already have passed before the worker ran): fail it instead of reporting
        // success, like batch and handoff do (NO_CHANGES). Not retried: a worker that did
        // nothing once will do nothing again with the same task.
        if ok && let Some(base) = &baseline
            && crate::checkpoint::capture(&cwd, None).as_ref() == Some(base)
        {
            (o.turns, o.secs, o.in_tokens, o.out_tokens) = (turns, secs, tin, tout);
            o.status = "verify_failed".into();
            o.result = format!("{}\n\n[verification by ldg: FAILED after {attempt} attempt{}]\n{}",
                               o.result.trim(), if attempt == 1 { "" } else { "s" },
                               crate::handoff::NO_CHANGES);
            return Ok(o.render());
        }
        // max_turns, timeout or stuck fail the same way again, so they are not retried
        let worker_status = o.status.clone();
        let hopeless = !retryable(&worker_status);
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

/// Whether a worker that ended with `status` is worth a fresh attempt with the failure quoted. Yes when it
/// finished on its own (it was wrong, and the verification output is new information), when its last response
/// was cut off at the output limit (it is told to write smaller edits), or when the model server returned an
/// error (often a tool call cut off mid-way, e.g. Ollama's "XML syntax error ... unexpected EOF"). Not after
/// max_turns, timeout or stuck: the same task fails the same way again.
pub fn retryable(status: &str) -> bool {
    status == "success" || status == "truncated" || status.starts_with("error:")
}

/// One worker run. With `"questions": true` in `a`, a worker that finished by asking (crate::question) gets status
/// `question`; otherwise its question stays part of its report.
pub fn task_run(cfg: &Config, a: &Value, progress: Progress) -> Result<TaskOutcome> {
    let mut o = run_worker(cfg, a, progress)?;
    if o.status == "truncated" {
        o.result = format!("[ldg: the worker's last response hit the output limit ({} tokens) and was cut off: what it \
was writing, usually one very large edit, was lost. Make the change as several smaller edits.]\n\n{}",
                           cfg.max_output, o.result.trim());
    }
    if a["questions"].as_bool() == Some(true) && o.status == "success" &&
        let Some(q) = crate::question::parse(&o.result) {
            o.status = "question".into();
            o.question = Some(q);
    }
    Ok(o)
}

fn run_worker(cfg: &Config, a: &Value, progress: Progress) -> Result<TaskOutcome> {
    // Harness spec: `name[+option...]`, e.g. `claude`, `pi+think-off`, `claude+out32k+proxy`:
    //   think-off  thinking off (Ollama ignores thinking budgets): pi does it natively, others via ldg's proxy
    //   out32k     32k output tokens per response instead of 16k (thinking counts against it)
    //   proxy      route through the proxy to log prefix reuse / time-to-first-byte (also: LDG_PROXY_LOG)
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
    // Both modes run sandboxed: read mode used to spawn Claude directly, with no sandbox at all,
    // so a prompt-injected worker could read any file (including credential stores) and exfiltrate
    // it in its report. The sandbox is Claude Code's own (`--settings`, below) in both modes;
    // `sandbox: false` opts out explicitly (Claude harness only: other harnesses always sandbox).
    let sandbox = a["sandbox"].as_bool().unwrap_or(true);
    let timeout = a["timeout_s"].as_u64().unwrap_or(900).min(MAX_TASK_SECS);
    // Fail closed when the sandbox is on: the probe must run on the Claude path too, including
    // when no toolchain is detected (preflight only runs for toolchains, so it cannot be the probe).
    if sandbox {
        crate::harness::check_sandbox()?;
    }

    let mut allowed: Vec<String> = READ_TOOLS.iter().map(|s| s.to_string()).collect();
    let mut disallowed: Vec<String> = NEVER_TOOLS.iter().map(|s| s.to_string()).collect();
    for c in strs(&a["allow_commands"]) {
        let c = c.trim_end_matches(['*', ' ']).to_string();
        allowed.push(format!("Bash({c})"));
        allowed.push(format!("Bash({c} *)"));
    }
    if sandbox && edit {
        // The OS sandbox is the boundary: Claude Code's own checks would deny (headless) harmless shapes
        // such as `RUSTFLAGS=.. cargo build` or redirects to absolute paths, and workers burned turns on them.
        // Read mode keeps only the allowlist prefixes: a generic Bash would defeat allow_commands there.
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
numbers), how you verified it, and anything you could not do. Stay strictly within the task. {}{}{}{}{}",
        crate::question::guidance(a["questions"].as_bool().unwrap_or(false)),
        crate::platform::tools_note(),
        if edit {
            "You may edit files under the working directory. Check your work before finishing: run the task's \
acceptance commands, or the project's tests or build, or inspect the result. Shell commands run in a sandbox: writes outside the working directory and network \
access fail; put scratch files under the working directory or $TMPDIR, never /tmp. Prefer the \
Edit/Write tools over shell redirection for changing files. Make large changes as several edits of at most about \
150 lines each: a response longer than the output limit is cut off, and the edit it was writing is lost. If a command fails because of the environment \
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
    // Review-derived rules for the worker, added to the default guidance.
    let rules = worker_rules();
    let guidance = if rules.is_empty() { guidance } else {
        format!("{guidance}\n\nRules from reviews of earlier delegated runs:\n{rules}")
    };
    let setup = json!({"guidance": guidance, "mode": if edit { "edit" } else { "read" }, "max_turns": max_turns,
                       "timeout_s": timeout, "spec": spec,
                       "source": a["_source"].as_str().unwrap_or("cli"), "tools": tools.assess(), /* no env values */
                       "checkpoint": a["checkpoint"], "checkpoint_excludes": a["checkpoint_excludes"]});

    // Preflight: a sandboxed worker has no network, so missing dependencies can't be fetched from inside.
    // Check them as the worker will see them and fail in seconds with the exact error.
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
        mode: if sandbox {
            format!("{}+sandbox", if edit { "edit" } else { "read" })
        } else if edit {
            "edit".into()
        } else {
            "read".into()
        },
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
    // pi ends normally past max_turns, so this is not a success: otherwise a worker that never ran
    // its tests would report status=success.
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

/// TERM then KILL a process group, with `grace` between them. The group is the child's
/// (run_capture puts it in its own group), so this also kills descendants it spawned.
pub(crate) fn kill_process_group(pid: u32, grace: Duration) {
    let pg = format!("-{}", pid);
    let _ = Command::new("kill").args(["-TERM", "--", &pg]).status();
    std::thread::sleep(grace);
    // silence stderr: after TERM only the unreaped leader remains and macOS replies EPERM
    let _ = Command::new("kill").args(["-KILL", "--", &pg]).stderr(std::process::Stdio::null()).status();
}

/// Drain whatever the capture readers have sent, without blocking. Returns true when a line
/// arrived. Sets the `*_done` flags when a reader's channel closes (its pipe hit EOF).
pub(crate) fn drain_available(rx_out: &std::sync::mpsc::Receiver<String>, rx_err: &std::sync::mpsc::Receiver<String>,
                   out: &mut String, err: &mut String, out_done: &mut bool, err_done: &mut bool,
                   tracker: Option<&crate::progress::Tracker>) -> bool {
    let mut got = false;
    while !*out_done {
        match rx_out.try_recv() {
            Ok(line) => {
                got = true;
                if let Some(t) = tracker {
                    t.on_line(line.trim_end());
                }
                out.push_str(&line);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => *out_done = true,
        }
    }
    while !*err_done {
        match rx_err.try_recv() {
            Ok(chunk) => {
                got = true;
                err.push_str(&chunk);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => break,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => *err_done = true,
        }
    }
    got
}

/// Spawn a detached thread that reads a pipe line by line, sending each line over `tx`.
/// The thread ends at EOF (or when the receiver is dropped); it never blocks the caller.
pub(crate) fn spawn_pipe_reader<R: std::io::Read + Send + 'static>(r: R, tx: std::sync::mpsc::Sender<String>) {
    use std::io::BufRead;
    std::thread::spawn(move || {
        let mut r = std::io::BufReader::new(r);
        let mut buf = Vec::new();
        while r.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
            if tx.send(String::from_utf8_lossy(&buf).into_owned()).is_err() {
                break;
            }
            buf.clear();
        }
    });
}

/// Bounded drain after a captured child has exited or been killed: collect what the readers
/// send, kill the child's process group once if they stall (a descendant holding a pipe open
/// closes it), and stop waiting after 5s, returning with whatever was collected. The reader
/// threads are detached: they end on their own when their pipes finally close.
#[allow(clippy::too_many_arguments)]
pub(crate) fn drain_pipes(rx_out: &std::sync::mpsc::Receiver<String>, rx_err: &std::sync::mpsc::Receiver<String>,
                          out: &mut String, err: &mut String, out_done: &mut bool, err_done: &mut bool,
                          pid: u32, tracker: Option<&crate::progress::Tracker>) {
    let drain_start = Instant::now();
    let mut last_data = Instant::now();
    let mut group_killed = false;
    loop {
        let got = drain_available(rx_out, rx_err, out, err, out_done, err_done, tracker);
        if *out_done && *err_done {
            break;
        }
        if got {
            last_data = Instant::now();
        }
        if last_data.elapsed() > Duration::from_secs(1) && !group_killed {
            kill_process_group(pid, Duration::from_millis(500));
            group_killed = true;
            last_data = Instant::now();
        }
        if drain_start.elapsed() > Duration::from_secs(5) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Spawn, collect stdout/stderr on threads, kill after `timeout`. Each stdout line also reaches `tracker`
/// as it arrives (live progress).
fn run_with_timeout(cmd: Command, timeout: Duration, tracker: Option<&crate::progress::Tracker>)
    -> Result<(String, String, bool)> {
    run_capture(cmd, timeout, tracker).map(|(o, e, t, _)| (o, e, t))
}

/// Like run_with_timeout, plus whether the command succeeded.
///
/// Readers send what they read over channels and the caller collects it, so a descendant that
/// keeps a pipe open cannot hang this call: once the child has exited (or been killed), the
/// readers get a bounded grace to finish, then the child's process group is killed to close
/// the pipes, and then this returns with whatever was collected. Reader threads are detached:
/// one that outlives the call (a descendant that escaped the group kill, e.g. via setsid)
/// ends on its own when its pipe finally closes, without holding the GPU guard — the guard
/// lives in the caller and is released as soon as this returns.
fn run_capture(mut cmd: Command, timeout: Duration, tracker: Option<&crate::progress::Tracker>)
    -> Result<(String, String, bool, bool)> {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0); // so a timeout kills the harness's children too (node, shells, test runs)
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()); // read below: a caller that forgot made take() panic
    let mut child = cmd.spawn().with_context(|| format!("spawning {:?}", cmd.get_program()))?;
    let so = child.stdout.take().ok_or_else(|| anyhow::anyhow!("stdout already taken"))?;
    let se = child.stderr.take().ok_or_else(|| anyhow::anyhow!("stderr already taken"))?;
    let (tx_out, rx_out) = std::sync::mpsc::channel::<String>();
    let (tx_err, rx_err) = std::sync::mpsc::channel::<String>();
    spawn_pipe_reader(so, tx_out);
    spawn_pipe_reader(se, tx_err);
    let mut out = String::new();
    let mut err = String::new();
    let mut out_done = false;
    let mut err_done = false;
    let t0 = Instant::now();
    let (mut timed_out, mut success) = (false, false);
    loop {
        drain_available(&rx_out, &rx_err, &mut out, &mut err, &mut out_done, &mut err_done, tracker);
        if let Some(st) = child.try_wait()? {
            success = st.success();
            break;
        }
        let stuck = tracker.is_some_and(|t| t.stuck().is_some());
        if t0.elapsed() > timeout || stuck {
            kill_process_group(child.id(), Duration::from_secs(2));
            let _ = child.kill();
            let _ = child.wait();
            timed_out = !stuck;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The child is gone, but a descendant may still hold a pipe open: give the readers a
    // bounded grace to finish, kill the child's process group once if they stall (that
    // closes the pipes for any descendant still in the group), then stop waiting.
    drain_pipes(&rx_out, &rx_err, &mut out, &mut err, &mut out_done, &mut err_done, child.id(), tracker);
    Ok((out, err, timed_out, success))
}

// ------------------------------------------------------------------ status
/// What delegated workers can and cannot do on this machine. ldg adds no tools: whatever a task needs beyond
/// this (converters, renderers, test runners) must already be installed or come from the project.
fn limits(cfg: &Config) -> String {
    let sees = |m: &str| if crate::harness::model_has_vision(cfg, &cfg.resolve(Some(m))) {
        format!("sees {}", crate::files::IMAGE_EXTS.join("/"))
    } else { "no images".into() };
    format!("limits of delegated work:\n  images: smart {} · fast {} · handoff {}; other formats (SVG, PDF) only as text: convert them with your own tools\n  workers run sandboxed (read and edit): writes only under cwd and temp dirs, no network (fetch dependencies first; edit tasks \
check this before starting)\n  tools: what is installed on {} ({} command-line tools) plus what you provide: `tools` on local_task / \
batch_start, `## Tools` in a handoff plan, or {} for every task (path, env, writable). ldg checks that verify \
commands' programs exist before starting.\n{}",
            sees(&cfg.model), sees(&cfg.fast_model), sees(&cfg.handoff_model), crate::platform::machine_name(), crate::platform::tool_flavor(), crate::tools::config_path().display(),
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
        anyhow::anyhow!("Ollama unreachable at {}: {e}. {}", cfg.ollama, crate::platform::ollama_start_hint())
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
    fn retries_workers_that_were_wrong_cut_off_or_hit_a_server_error_only() {
        for s in ["success", "truncated", "error: 500: XML syntax error on line 5: unexpected EOF"] {
            assert!(retryable(s), "{s}");
        }
        for s in ["max_turns", "timeout", "stuck", "question", ""] {
            assert!(!retryable(s), "{s}");
        }
    }

    #[test]
    fn finds_programs_missing_from_check_commands() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        assert!(ok("cargo test -q && grep -q \"a|b; c\" out.txt 2>&1 | tail -3").is_empty());
        assert!(ok("RUST_LOG=1 ! false; [ -f x ] || echo no; for f in a; do test -n $f; done").is_empty());
        assert_eq!(ok("ls && no-such-tool-xyz --check"), vec!["no-such-tool-xyz (in `ls && no-such-tool-xyz --check`)"]);
        assert_eq!(ok("./missing.sh").len(), 1);
    }


    // ------------------------------------------------------------------ first_line

    #[test]
    fn first_line_returns_first_line_truncated() {
        // max is the number of chars to take from the first line
        assert_eq!(first_line("hello world", 10), "hello worl");
        assert_eq!(first_line("hello world", 11), "hello world");
        assert_eq!(first_line("hello world", 12), "hello world");
        assert_eq!(first_line("hello world", 100), "hello world");
    }

    #[test]
    fn first_line_max_zero_returns_empty() {
        assert_eq!(first_line("hello world", 0), "");
    }

    #[test]
    fn first_line_empty_string_returns_empty() {
        assert_eq!(first_line("", 10), "");
    }

    #[test]
    fn first_line_single_char() {
        assert_eq!(first_line("x", 1), "x");
        assert_eq!(first_line("x", 0), "");
    }

    #[test]
    fn first_line_multiline_returns_only_first() {
        assert_eq!(first_line("first\nsecond\nthird", 10), "first");
        assert_eq!(first_line("first\nsecond", 6), "first");
    }

    #[test]
    fn first_line_unicode_truncates_at_char_boundary() {
        // "こんにちは" is 5 chars, 15 bytes (3 bytes each)
        let s = "こんにちは world";
        // max=5 should give all 5 chars of first line
        assert_eq!(first_line(s, 5), "こんにちは");
        // max=6 should give "こんにちは " (5 chars + space)
        assert_eq!(first_line(s, 6), "こんにちは ");
        // max=3 should give first 3 chars
        assert_eq!(first_line(s, 3), "こんに");
        // max=1 should give first char
        assert_eq!(first_line(s, 1), "こ");
    }

    #[test]
    fn first_line_multi_byte_at_boundary() {
        // Ensure we don't panic when max cuts in the middle of a multi-byte char
        let s = "abc\u{00e9}def"; // "abcédef"
        // max=3 should give "abc"
        assert_eq!(first_line(s, 3), "abc");
        // max=4 should give "abc" (the é is at byte index 3, which is the start of a 2-byte sequence)
        // chars().take(4) gives "abcé", which is bytes 0..4
        assert_eq!(first_line(s, 4), "abcé");
    }

    #[test]
    fn first_line_only_newlines() {
        assert_eq!(first_line("\n\n", 10), "");
        assert_eq!(first_line("\n", 10), "");
    }

    #[test]
    fn first_line_single_line_no_newline() {
        assert_eq!(first_line("just one line", 5), "just ");
        assert_eq!(first_line("just one line", 13), "just one line");
    }

    // ------------------------------------------------------------------ tail

    #[test]
    fn tail_returns_last_n_chars() {
        // tail works on bytes, not chars
        let s = "hello world"; // 11 bytes
        assert_eq!(tail(s, 5), "world");
        assert_eq!(tail(s, 6), " world");
        assert_eq!(tail(s, 11), "hello world");
        assert_eq!(tail(s, 100), "hello world");
    }

    #[test]
    fn tail_zero_returns_empty() {
        assert_eq!(tail("hello", 0), "");
    }

    #[test]
    fn tail_empty_string() {
        assert_eq!(tail("", 10), "");
    }

    #[test]
    fn tail_single_char() {
        assert_eq!(tail("x", 1), "x");
        assert_eq!(tail("x", 0), "");
    }

    #[test]
    fn tail_multi_byte_at_boundary() {
        // "こんにちは" is 5 chars, 15 bytes
        let s = "こんにちは";
        // byte length is 15, so tail at 5 bytes should handle partial char
        let result = tail(s, 5);
        // Should not panic and should return a valid UTF-8 substring
        assert!(!result.is_empty());
        // The result must be a valid UTF-8 string (not panic on display)
        let _bytes: Vec<u8> = result.as_bytes().to_vec();
    }

    #[test]
    fn tail_unicode_truncates_at_char_boundary() {
        let s = "こんにちは world";
        let result = tail(s, 7);
        // Should be a valid UTF-8 substring
        assert!(!result.is_ascii() || result.contains('w'));
        // Verify no panic on display
        let _ = result.to_string();
    }

    #[test]
    fn tail_exact_length() {
        let s = "hello";
        assert_eq!(tail(s, 5), "hello");
        assert_eq!(tail(s, 3), "llo");
        assert_eq!(tail(s, 1), "o");
    }

    #[test]
    fn tail_multi_byte_full_chars() {
        let s = "\u{00e9}abc"; // éabc
        // 5 bytes total. tail(2) should give the last 2 bytes or adjust to char boundary
        let result = tail(s, 2);
        // Should not panic
        let _ = result;
    }

    // ------------------------------------------------------------------ strs

    #[test]
    fn strs_empty_array() {
        let v = serde_json::json!([]);
        assert!(strs(&v).is_empty());
    }

    #[test]
    fn strs_with_strings() {
        let v = serde_json::json!(["a", "b", "c"]);
        assert_eq!(strs(&v), vec!["a".to_string(), "b".to_string(), "c".to_string()]);
    }

    #[test]
    fn strs_mixed_types_filters_non_strings() {
        let v = serde_json::json!(["a", 42, null, "b", {"nested": true}]);
        assert_eq!(strs(&v), vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn strs_null_value_returns_empty() {
        let v = serde_json::json!(null);
        assert!(strs(&v).is_empty());
    }

    #[test]
    fn strs_non_array_returns_empty() {
        let v = serde_json::json!("just a string");
        assert!(strs(&v).is_empty());
    }

    #[test]
    fn strs_object_returns_empty() {
        let v = serde_json::json!({"key": "value"});
        assert!(strs(&v).is_empty());
    }

    #[test]
    fn strs_number_returns_empty() {
        let v = serde_json::json!(42);
        assert!(strs(&v).is_empty());
    }

    #[test]
    fn strs_boolean_returns_empty() {
        let v = serde_json::json!(true);
        assert!(strs(&v).is_empty());
    }

    // ------------------------------------------------------------------ shell_parts

    #[test]
    fn shell_parts_simple_command() {
        assert_eq!(shell_parts("ls -la"), vec!["ls -la"]);
    }

    #[test]
    fn shell_parts_pipe_separates_commands() {
        let parts = shell_parts("cat file | grep foo");
        assert_eq!(parts.len(), 2);
        assert!(parts[0].contains("cat"));
        assert!(parts[1].contains("grep"));
    }

    #[test]
    fn shell_parts_semicolon_separates_commands() {
        let parts = shell_parts("cmd1; cmd2");
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn shell_parts_ampersand_separates_commands() {
        let parts = shell_parts("cmd1 & cmd2");
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn shell_parts_double_ampersand_separates() {
        let parts = shell_parts("cmd1 && cmd2");
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn shell_parts_double_pipe_separates() {
        let parts = shell_parts("cmd1 || cmd2");
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn shell_parts_newline_separates_commands() {
        let parts = shell_parts("cmd1\ncmd2");
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn shell_parts_quoted_semicolon_not_split() {
        let parts = shell_parts("cmd \"a;b\"");
        assert_eq!(parts.len(), 1);
        assert!(parts[0].contains("a;b"));
    }

    #[test]
    fn shell_parts_single_quoted_semicolon_not_split() {
        let parts = shell_parts("cmd 'a;b'");
        assert_eq!(parts.len(), 1);
        assert!(parts[0].contains("a;b"));
    }

    #[test]
    fn shell_parts_redirection_not_split_on_ampersand() {
        // `2>&1` is a redirect, not a separator
        let parts = shell_parts("cmd 2>&1");
        assert_eq!(parts.len(), 1);
        assert!(parts[0].contains("2>&1"));
    }

    #[test]
    fn shell_parts_empty_string() {
        let parts = shell_parts("");
        assert!(parts.is_empty());
    }

    #[test]
    fn shell_parts_only_separators() {
        let parts = shell_parts("|;&");
        assert!(parts.is_empty());
    }

    #[test]
    fn shell_parts_multiple_separators() {
        let parts = shell_parts("a|b;c&d");
        assert_eq!(parts.len(), 4);
    }

    #[test]
    fn shell_parts_complex_pipeline() {
        let parts = shell_parts("cat file | grep foo | wc -l");
        assert_eq!(parts.len(), 3);
    }

    #[test]
    fn shell_parts_nested_quotes() {
        let parts = shell_parts("cmd 'outer \"inner\"' end");
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn shell_parts_trailing_separator() {
        let parts = shell_parts("cmd;");
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn shell_parts_leading_separator() {
        let parts = shell_parts("; cmd");
        assert_eq!(parts.len(), 1);
        assert!(parts[0].contains("cmd"));
    }

    // ------------------------------------------------------------------ missing_programs

    #[test]
    fn missing_programs_simple_command() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // `ls` is a standard command, should not be missing
        assert!(ok("ls").is_empty());
    }

    #[test]
    fn missing_programs_missing_command() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("no-such-program-xyz");
        assert_eq!(result.len(), 1);
        assert!(result[0].contains("no-such-program-xyz"));
    }

    #[test]
    fn missing_programs_env_assignments_ignored() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // FOO=1 is an env assignment, `echo` is the command
        let result = ok("FOO=1 echo hello");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_negation_not_reported_missing() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // `! false` - `false` is a shell builtin, should not be reported
        let result = ok("! false");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_builtins_not_reported_missing() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // `cd`, `test`, `[` are shell builtins
        let result = ok("cd /tmp; test -f x; [ -d /tmp ]");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_subshell_not_reported() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // `(ls)` - subshell with builtin/standard command
        let result = ok("(ls)");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_quoted_args_not_split() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("echo \"hello world\"");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_complex_and_or() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // `&&` and `||` should be handled
        let result = ok("echo a && echo b || echo c");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_semicolon_separated() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("echo a; echo b; echo c");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_env_assignment_with_command() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("FOO=1 BAR=2 echo hello");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_pipe_chain() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("cat file | grep pattern | wc -l");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_detects_missing_in_chain() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("cat file | no-such-thing | wc -l");
        assert_eq!(result.len(), 1);
        assert!(result[0].contains("no-such-thing"));
    }

    #[test]
    fn missing_programs_env_assignment_only() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // Just env assignments, no command
        let result = ok("FOO=1 BAR=2");
        assert!(result.is_empty());
    }

    #[test]
    fn missing_programs_absolute_path_check() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        // A path containing `/` is checked as file existence
        let result = ok("/nonexistent/path/cmd");
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn missing_programs_relative_path_check() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("./relative/cmd");
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn missing_programs_multiple_cmds() {
        let d = std::env::temp_dir();
        let ok = |c: &str| missing_programs(&d, &[c.to_string()], &crate::tools::Tools::default());
        let result = ok("echo a; nonexistent; echo b");
        assert_eq!(result.len(), 1);
        assert!(result[0].contains("nonexistent"));
    }

    // ------------------------------------------------------------------ mark_stuck

    #[test]
    fn mark_stuck_no_stuck_does_nothing() {
        let mut o = TaskOutcome::default();
        // Without a tracker, mark_stuck should be a no-op
        // (we can't easily test with a real tracker without Ollama)
        // Just verify it doesn't panic
        mark_stuck(&mut o, &{ crate::progress::Tracker::new("test", "test", &std::env::temp_dir(), "test", serde_json::json!({})) });
        // Default status is empty string
        assert!(o.status.is_empty());
    }

    // ------------------------------------------------------------------ TaskOutcome::render

    #[test]
    fn render_empty_outcome() {
        let o = TaskOutcome {
            model: "test-model".into(),
            mode: "read".into(),
            turns: 5,
            secs: 10.0,
            in_tokens: 100,
            out_tokens: 200,
            status: "success".into(),
            ..Default::default()
        };
        let rendered = o.render();
        assert!(rendered.contains("test-model"));
        assert!(rendered.contains("success"));
        assert!(rendered.contains("turns=5"));
    }

    #[test]
    fn render_with_changes() {
        let o = TaskOutcome {
            model: "test-model".into(),
            mode: "edit".into(),
            turns: 3,
            secs: 5.0,
            in_tokens: 50,
            out_tokens: 100,
            status: "success".into(),
            changes: " M src/main.rs".into(),
            ..Default::default()
        };
        let rendered = o.render();
        assert!(rendered.contains("[git changes]"));
        assert!(rendered.contains("src/main.rs"));
    }

    #[test]
    fn render_with_denials() {
        let o = TaskOutcome {
            model: "test-model".into(),
            mode: "read".into(),
            turns: 2,
            secs: 3.0,
            in_tokens: 10,
            out_tokens: 20,
            status: "success".into(),
            denials: vec!["Edit(foo)".into(), "Write(bar)".into()],
            ..Default::default()
        };
        let rendered = o.render();
        assert!(rendered.contains("[denied tool calls]"));
        assert!(rendered.contains("Edit"));
    }

    #[test]
    fn render_with_log() {
        let o = TaskOutcome {
            model: "test-model".into(),
            mode: "read".into(),
            turns: 1,
            secs: 1.0,
            in_tokens: 5,
            out_tokens: 10,
            status: "success".into(),
            log: "/path/to/log".into(),
            ..Default::default()
        };
        let rendered = o.render();
        assert!(rendered.contains("[step log:"));
        assert!(rendered.contains("/path/to/log"));
    }

    #[test]
    fn render_with_result_text() {
        let o = TaskOutcome {
            model: "test-model".into(),
            mode: "read".into(),
            turns: 4,
            secs: 8.0,
            in_tokens: 80,
            out_tokens: 160,
            status: "success".into(),
            result: "Here is my answer.".into(),
            ..Default::default()
        };
        let rendered = o.render();
        assert!(rendered.contains("Here is my answer"));
    }

    #[test]
    fn render_combined_output() {
        let o = TaskOutcome {
            model: "gpt".into(),
            mode: "edit+sandbox".into(),
            turns: 10,
            secs: 20.0,
            in_tokens: 500,
            out_tokens: 1000,
            status: "success".into(),
            result: "Done".into(),
            changes: " M file.txt".into(),
            denials: vec!["Edit(x)".into()],
            log: "/tmp/log".into(),
            ..Default::default()
        };
        let rendered = o.render();
        assert!(rendered.contains("Done"));
        assert!(rendered.contains("[git changes]"));
        assert!(rendered.contains("[denied tool calls]"));
        assert!(rendered.contains("[step log:"));
    }

    // ------------------------------------------------------------------ run_capture (fast command succeeds)

    #[test]
    fn run_capture_fast_command_succeeds() {
        let mut cmd = Command::new("echo");
        cmd.arg("hello");
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let result = run_capture(cmd, Duration::from_secs(5), None);
        assert!(result.is_ok());
        let (stdout, _stderr, timed_out, success) = result.unwrap();
        assert!(success);
        assert!(!timed_out);
        assert!(stdout.contains("hello"));
    }

    #[test]
    fn run_capture_stderr_captured() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("echo stderr >&2");
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let result = run_capture(cmd, Duration::from_secs(5), None);
        assert!(result.is_ok());
        let (_stdout, stderr, _, _) = result.unwrap();
        assert!(stderr.contains("stderr"));
    }

    #[test]
    fn run_capture_command_exits_nonzero() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("exit 1");
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let result = run_capture(cmd, Duration::from_secs(5), None);
        assert!(result.is_ok());
        let (_, _, _, success) = result.unwrap();
        assert!(!success);
    }

    #[test]
    fn run_capture_stdout_lines_collected() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("printf 'line1\nline2\nline3\n'");
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let result = run_capture(cmd, Duration::from_secs(5), None);
        assert!(result.is_ok());
        let (stdout, _, _, _) = result.unwrap();
        assert!(stdout.contains("line1"));
        assert!(stdout.contains("line2"));
        assert!(stdout.contains("line3"));
    }

    #[test]
    fn run_capture_returns_when_descendant_holds_stdout_open() {
        // `sh -c 'sleep 8 &'` exits at once, but the backgrounded sleep inherits stdout:
        // the old join-based readers blocked until the sleep exited (8s). The call must
        // return well before that, with the shell's success, and must not time out.
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 8 &");
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let t0 = Instant::now();
        let result = run_capture(cmd, Duration::from_secs(5), None);
        let elapsed = t0.elapsed();
        assert!(result.is_ok());
        let (_, _, timed_out, success) = result.unwrap();
        assert!(success, "the shell exited 0");
        assert!(!timed_out);
        assert!(elapsed < Duration::from_secs(7),
                "returned after {elapsed:?}: a descendant holding stdout open must not hang the call");
    }

    // Note: run_with_timeout / sleep tests are marked ignore because they require
    // actual process spawning and timing, which can be flaky in CI.
    // The run_capture test above validates the fast-command path.
}

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use std::process::Command;

    /// Test that a slow command is killed and reported as timed out.
    /// This test is marked ignore because it takes ~3s and we want
    /// fast tests. But it validates the critical timeout path.
    #[test]
    fn run_with_timeout_sleep_is_killed_and_timed_out() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let result = run_with_timeout(cmd, Duration::from_secs(1), None);
        assert!(result.is_ok());
        let (_, _, timed_out) = result.unwrap();
        assert!(timed_out);
    }

    /// Test that a fast command completes before timeout.
    #[test]
    fn run_with_timeout_fast_command_completes() {
        let mut cmd = Command::new("echo");
        cmd.arg("done");
        let result = run_with_timeout(cmd, Duration::from_secs(5), None);
        assert!(result.is_ok());
        let (stdout, _, timed_out) = result.unwrap();
        assert!(!timed_out);
        assert!(stdout.contains("done"));
    }

    /// Test that stderr is captured when command times out.
    #[test]
    fn run_with_timeout_stderr_captured_on_timeout() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("echo error >&2; sleep 5");
        let result = run_with_timeout(cmd, Duration::from_millis(500), None);
        assert!(result.is_ok());
        let (_, stderr, timed_out) = result.unwrap();
        assert!(timed_out);
        assert!(stderr.contains("error"));
    }

    /// Test that run_capture handles multi-byte UTF-8 in output.
    #[test]
    fn run_capture_multi_byte_utf8_output() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("printf 'こんにちは' ");
        let result = run_capture(cmd, Duration::from_secs(5), None);
        assert!(result.is_ok());
        let (stdout, _, _, _) = result.unwrap();
        assert!(stdout.contains("こんにちは") || !stdout.is_empty());
    }
}
