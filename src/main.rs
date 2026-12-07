//! `ldg` — delegate work from Claude to local models served by Ollama.
mod bench;
mod checkpoint;
mod tools;
mod config;
mod delegate;
mod files;
mod handoff;
mod harness;
mod hooks;
mod mcp;
mod ollama;
mod batch;
mod gpu;
mod progress;
mod question;
mod platform;

/// Scratch directory for a test: `$TMPDIR/ldg-tests/<pid>/<name>`, empty. Directories of test processes that have
/// ended are removed on first use, so tests that don't clean up after themselves leave nothing behind for long.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> std::path::PathBuf {
    static CLEAN: std::sync::Once = std::sync::Once::new();
    let base = std::env::temp_dir().join("ldg-tests");
    CLEAN.call_once(|| {
        for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let pid = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok());
            if pid.is_some_and(|p| p != std::process::id() && !gpu::pid_alive(p)) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    });
    let d = base.join(std::process::id().to_string()).join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}
mod proxy;
mod toolchains;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "ldg", version, about = "Delegate work from Claude to local models (Ollama).")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the MCP server on stdio (register with `claude mcp add`).
    Mcp,
    /// Show Ollama status, models and aliases (--gpu: the machine-wide GPU gate instead).
    Status {
        /// Show the GPU gate: who holds it and who is waiting
        #[arg(long)]
        gpu: bool,
    },
    /// One-shot prompt to the local model; files are attached server-side.
    Ask {
        prompt: String,
        /// File, glob or path:START-END (repeatable)
        #[arg(short, long = "file")]
        files: Vec<String>,
        #[arg(short, long)]
        model: Option<String>,
        #[arg(long)]
        think: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, default_value_t = 4096)]
        max_tokens: u64,
    },
    /// Agentic task: a sandboxed worker agent (pi or headless Claude Code) driven by the local model.
    Task {
        /// The task (not needed with --continue)
        #[arg(default_value = "")]
        task: String,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        /// Allow editing files under --cwd
        #[arg(long)]
        edit: bool,
        /// Shell command prefix the worker may run (repeatable)
        #[arg(short, long = "allow")]
        allow: Vec<String>,
        #[arg(short, long)]
        model: Option<String>,
        /// Disable the OS sandbox (shell limited to --allow prefixes instead; Claude harness only)
        #[arg(long)]
        no_sandbox: bool,
        #[arg(long)]
        max_turns: Option<u64>,
        #[arg(long, default_value_t = 900)]
        timeout: u64,
        /// Worker harness spec name[+option..]: pi, claude, opencode, qwen, codex; options think-off, out32k, proxy,
        /// guards. Default LOCAL_DELEGATE_HARNESS, else pi+think-off (claude if pi isn't set up)
        #[arg(long)]
        harness: Option<String>,
        /// Command that must pass afterwards; ldg runs it itself (repeatable). The result says whether it passed.
        #[arg(long)]
        verify: Vec<String>,
        /// With --verify: fresh attempts after a failed verification, given the failure output (default 1)
        #[arg(long)]
        retries: Option<u64>,
        /// Max seconds to wait in the machine-wide GPU queue
        #[arg(long)]
        gpu_wait: Option<u64>,
        /// Tooling for the worker, as JSON: {"path": [dirs], "env": {"K": "v"}, "writable": [dirs]}
        #[arg(long)]
        tools: Option<String>,
        /// Continue a task that stopped with a question (its task id), with --answer
        #[arg(long = "continue")]
        continue_id: Option<String>,
        /// The answer to the worker's question ("default": go on with its default)
        #[arg(long)]
        answer: Option<String>,
    },
    /// Run a command in the OS sandbox used for non-Claude harnesses (Seatbelt on macOS, bubblewrap on
    /// Linux): writes only to --cwd
    /// (and ldg's private dir), network only to localhost, credential stores unreadable.
    Sandbox {
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        /// Deny writes to --cwd too
        #[arg(long)]
        read_only: bool,
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
    /// Logging/rewriting proxy between a harness and its model server: `serve` one, or `run` a command through it.
    Proxy {
        #[command(subcommand)]
        cmd: ProxyCmd,
    },
    /// Launch interactive Claude Code on the local model (args after -- go to claude).
    Claude {
        #[arg(short, long)]
        model: Option<String>,
        /// Route the session through ldg's proxy (logs prefix reuse, first-byte time, tokens)
        #[arg(long)]
        proxy: bool,
        /// With --proxy: force thinking off
        #[arg(long)]
        think_off: bool,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Benchmark models: speed, tool calling, quality, agentic tasks.
    Bench(bench::BenchOpts),
    /// Plan-driven unattended runs on the local model, resumable by a frontier session.
    Handoff {
        #[command(subcommand)]
        cmd: HandoffCmd,
    },
    /// Many independent tasks queued at once, each verified and committed on its own branch.
    Batch {
        #[command(subcommand)]
        cmd: BatchCmd,
    },
    /// Claude Code integration: install or remove ldg's hooks and status line, and their entry points.
    Hooks {
        #[command(subcommand)]
        cmd: HooksCmd,
    },
    /// List delegated-task transcripts, or render one as markdown (for review, e.g. by a model: skill
    /// analyze-delegations). Stored in ~/.local/state/ldg/transcripts.
    Transcripts {
        /// Transcript id to render (from the list)
        id: Option<String>,
        /// With an id: include thinking, worker instructions and longer tool output
        #[arg(long)]
        full: bool,
        /// Show the newest N
        #[arg(long, default_value_t = 30)]
        last: usize,
        /// Only runs that did not succeed or failed their grade (hidden tests, handoff verify)
        #[arg(long)]
        failed: bool,
        /// Only this source (substring): mcp, cli, handoff, bench
        #[arg(long)]
        source: Option<String>,
    },
}

#[derive(Subcommand)]
enum HooksCmd {
    /// Add ldg's hooks (+ status line) to a Claude Code settings.json, append-only with a backup; moves
    /// commands written by older versions to the current names.
    Install {
        /// Settings file (default: ~/.claude/settings.json)
        #[arg(long)]
        settings: Option<PathBuf>,
        #[arg(long)]
        no_statusline: bool,
    },
    /// Remove ldg's hooks and status line from a Claude Code settings.json (keeps everything else).
    Uninstall {
        /// Settings file (default: ~/.claude/settings.json)
        #[arg(long)]
        settings: Option<PathBuf>,
    },
    /// Hook entry point called by Claude Code: guard | session-start | pre-compact (JSON on stdin).
    Run { which: String },
    /// Status line called by Claude Code: records context/usage-limit telemetry for the guard, shows runs.
    Statusline,
}

#[derive(Subcommand)]
enum ProxyCmd {
    /// Serve the proxy on a port (prefix reuse, time to first byte, tokens; --think-off).
    Serve(ServeArgs),
    /// Run any command with its model traffic routed through the proxy (sets ANTHROPIC_BASE_URL,
    /// OPENAI_BASE_URL, OLLAMA_HOST, CODEX_OSS_BASE_URL); prints a summary when it exits.
    /// Example: ldg proxy run --upstream https://api.anthropic.com -- claude
    Run(RunArgs),
}

#[derive(clap::Args)]
struct ServeArgs {
    #[arg(long, default_value_t = 11435)]
    port: u16,
    #[arg(long)]
    think_off: bool,
    /// JSONL log of model requests
    #[arg(long)]
    log: Option<PathBuf>,
    /// Upstream base URL (default: the Ollama URL). https://api.anthropic.com observes a frontier session.
    #[arg(long)]
    upstream: Option<String>,
}

#[derive(clap::Args)]
struct RunArgs {
    /// Upstream base URL (default: the Ollama URL)
    #[arg(long)]
    upstream: Option<String>,
    #[arg(long)]
    think_off: bool,
    /// JSONL log (default: ~/.local/state/ldg/proxy/<time>.jsonl)
    #[arg(long)]
    log: Option<PathBuf>,
    #[arg(trailing_var_arg = true, required = true)]
    command: Vec<String>,
}

/// Print a command's result and succeed (`out` adds a newline, `out_raw` prints the text as is).
fn out(s: impl std::fmt::Display) -> Result<()> {
    println!("{s}");
    Ok(())
}

fn out_raw(s: impl std::fmt::Display) -> Result<()> {
    print!("{s}");
    Ok(())
}

fn settings_path(settings: Option<PathBuf>) -> PathBuf {
    settings.unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude/settings.json"))
}

fn run_hook(which: &str) -> Result<()> {
    match which {
        "guard" => hooks::guard(),
        "session-start" => hooks::session_start(),
        "pre-compact" => hooks::pre_compact(),
        other => anyhow::bail!("unknown hook {other}"),
    }
}

fn gpu_status() -> Result<()> {
    let gate = gpu::Gate::machine()?;
    out(gpu::describe(&gate, &gate.snapshot()))
}

#[derive(Subcommand)]
enum BatchCmd {
    /// Start a batch from a JSON file: {"tasks": [{"id", "task", "verify": [..], "mode"}], "context", "verify",
    /// "prepare", "model", "concurrency", ...} (same fields as the batch_start MCP tool).
    Start {
        spec: PathBuf,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Add tasks to a running batch: a JSON file with {"tasks": [...]}, same fields as batch_start.
    Add {
        spec: PathBuf,
        #[arg(long)]
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Internal: execute a batch directory.
    #[command(hide = true)]
    Run { dir: PathBuf },
    /// Progress of a batch (default latest), or one task's details.
    /// Wait until a batch (default latest) ends, then report. Run it in the background to be woken when it ends.
    Wait {
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        /// Give up after this many hours
        #[arg(long, default_value_t = 24)]
        hours: u64,
    },
    Status {
        id: Option<String>,
        #[arg(long)]
        task: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Cherry-pick passed tasks (or the listed ones) onto the current branch.
    Merge {
        id: Option<String>,
        #[arg(long, value_delimiter = ',')]
        tasks: Vec<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Stop a running batch.
    Stop {
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Answer the question of a task that stopped to ask ("default": go on with its default)
    Answer {
        /// [TASK] ANSWER: the task id may be left out when only one question is open
        #[arg(num_args = 1..=2, required = true)]
        args: Vec<String>,
        #[arg(long)]
        id: Option<String>,
        /// Also tell the tasks that have not started yet
        #[arg(long)]
        add_to_context: bool,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Mark reviewed, clean up worktrees (and with --delete-branches, the task branches).
    Done {
        id: Option<String>,
        #[arg(long)]
        delete_branches: bool,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
}

#[derive(Subcommand)]
enum HandoffCmd {
    /// Start a run from a plan file (detached unless --foreground).
    Start {
        plan: PathBuf,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(short, long)]
        model: Option<String>,
        /// Work on a new branch in the current checkout instead of a separate worktree
        #[arg(long)]
        in_place: bool,
        #[arg(long)]
        foreground: bool,
    },
    /// Internal: execute a run directory.
    #[command(hide = true)]
    Run { run_dir: PathBuf },
    /// Report on a run (default latest) for resuming.
    Status {
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Wait until a run (default latest) ends, then report. Run it in the background to be woken when it ends.
    Wait {
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        /// Give up after this many hours
        #[arg(long, default_value_t = 24)]
        hours: u64,
    },
    /// List runs in this repository.
    List {
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Stop a running run.
    Stop {
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Answer the question the run waits on ("default": go on with the worker's default)
    Answer {
        answer: String,
        #[arg(long)]
        run: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Mark reviewed and remove the worktree.
    Done {
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(long)]
        delete_branch: bool,
    },
    /// Continue a stopped or failed run in a new run, from the first unfinished task's failed attempt.
    Resume {
        id: Option<String>,
        /// Guidance added to the resumed task's instructions.
        #[arg(long)]
        note: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Queue more tasks for a running run (the tasks_markdown is a `### [ ] Tn: title` plan body).
    Add {
        #[arg(long)]
        run: Option<String>,
        /// A markdown file with `### [ ] Tn: title` task sections
        tasks: PathBuf,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
    },
    /// Print the plan format.
    Template,
    /// Check that a plan file parses.
    Validate { plan: PathBuf },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = config::Config::from_env();
    match cli.cmd {
        Cmd::Mcp => mcp::serve(cfg),
        Cmd::Status { gpu: true } => gpu_status(),
        Cmd::Status { gpu: false } => out(delegate::status(&cfg)?),
        Cmd::Ask { prompt, files, model, think, json, max_tokens } => {
            let a = json!({"prompt": prompt, "files": files, "model": model, "think": think,
                           "json": json, "max_tokens": max_tokens,
                           "cwd": std::env::current_dir()?.to_string_lossy()});
            out(delegate::ask(&cfg, &a, None)?)
        }
        Cmd::Task { continue_id: Some(id), answer, .. } => {
            let a = json!({"continue": id, "answer": answer});
            out(delegate::task(&cfg, &a, None)?)
        }
        Cmd::Task { task, cwd, edit, allow, model, no_sandbox, max_turns, timeout, harness, verify, retries, gpu_wait, tools, .. } => {
            anyhow::ensure!(!task.trim().is_empty(), "give the task (or --continue <id> --answer ...)");
            let tools: serde_json::Value = match tools { Some(t) => serde_json::from_str(&t).context("--tools must be JSON")?, None => serde_json::Value::Null };
            let a = json!({"task": task, "cwd": cwd.canonicalize()?.to_string_lossy(),
                           "mode": if edit { "edit" } else { "read" }, "allow_commands": allow,
                           "model": model, "max_turns": max_turns, "timeout_s": timeout,
                           "sandbox": !no_sandbox, "harness": harness, "verify": verify, "retries": retries,
                           "gpu_wait_s": gpu_wait, "tools": tools});
            out(delegate::task(&cfg, &a, None)?)
        }
        Cmd::Claude { model, proxy, think_off, args } => {
            use std::os::unix::process::CommandExt;
            let model = cfg.resolve(model.as_deref());
            let mut c = std::process::Command::new(&cfg.claude);
            c.args(["--model", &model]).args(&args).envs(cfg.claude_env(&model));
            if proxy || think_off {
                // the proxy lives in this process, so spawn and wait instead of exec
                std::process::exit(proxy::run_with(&cfg.ollama, think_off, None, c)?);
            }
            Err(c.exec().into())
        }
        Cmd::Proxy { cmd: ProxyCmd::Run(a) } => {
            let (prog, rest) = a.command.split_first().context("no command given")?;
            let mut c = std::process::Command::new(prog);
            c.args(rest);
            std::process::exit(proxy::run_with(a.upstream.as_deref().unwrap_or(&cfg.ollama), a.think_off, a.log, c)?)
        }
        Cmd::Bench(o) => bench::run(&cfg, &o),
        Cmd::Proxy { cmd: ProxyCmd::Serve(a) } =>
            proxy::serve(a.port, a.upstream.as_deref().unwrap_or(&cfg.ollama),
                         proxy::ProxyOpts { think_off: a.think_off, log: a.log, label: "manual".into() }),
        Cmd::Sandbox { cwd, read_only, command } => std::process::exit(harness::sandbox_cmd(&cwd, read_only, &command)?),
        Cmd::Batch { cmd } => {
            let r = match cmd {
                BatchCmd::Start { spec, cwd } => {
                    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&spec)?)?;
                    if v["cwd"].is_null() {
                        v["cwd"] = std::fs::canonicalize(&cwd)?.to_string_lossy().into_owned().into();
                    }
                    batch::start(&cfg, &v)
                }
                BatchCmd::Add { spec, id, cwd } => {
                    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&spec)?)?;
                    batch::add(&cwd, id.as_deref(), &v["tasks"])
                }
                BatchCmd::Run { dir } => batch::run(&cfg, &dir).map(|_| String::new()),
                BatchCmd::Status { id, task, cwd } => batch::status(&cwd, id.as_deref(), task.as_deref()),
                BatchCmd::Wait { id, cwd, hours } => batch::wait(&cwd, id.as_deref(), std::time::Duration::from_secs(hours * 3600)),
                BatchCmd::Merge { id, tasks, cwd } => batch::merge(&cwd, id.as_deref(), &tasks),
                BatchCmd::Stop { id, cwd } => batch::stop(&cwd, id.as_deref()),
                BatchCmd::Answer { args, id, add_to_context, cwd } => {
                    let (task, answer) = match &args[..] { [t, a] => (Some(t.as_str()), a.as_str()), [a] => (None, a.as_str()), _ => unreachable!() };
                    batch::answer(&cwd, id.as_deref(), task, answer, add_to_context)
                }
                BatchCmd::Done { id, delete_branches, cwd } => batch::done(&cwd, id.as_deref(), delete_branches),
            }?;
            if !r.is_empty() {
                println!("{r}");
            }
            Ok(())
        }
        Cmd::Handoff { cmd } => {
            let out = match cmd {
                HandoffCmd::Start { plan, cwd, model, in_place, foreground } => handoff::start(&cfg, handoff::StartOpts {
                    plan_text: std::fs::read_to_string(&plan)?, cwd: &cwd, model, in_place, foreground, resume: None }),
                HandoffCmd::Run { run_dir } => handoff::run_plan(&cfg, &run_dir).map(|_| String::new()),
                HandoffCmd::Status { id, cwd } => handoff::status(&cwd, id.as_deref()),
                HandoffCmd::Wait { id, cwd, hours } => handoff::wait(&cwd, id.as_deref(), std::time::Duration::from_secs(hours * 3600)),
                HandoffCmd::List { cwd } => handoff::list(&cwd),
                HandoffCmd::Stop { id, cwd } => handoff::stop(&cwd, id.as_deref()),
                HandoffCmd::Answer { answer, run, cwd } => handoff::answer(&cwd, run.as_deref(), &answer),
                HandoffCmd::Done { id, cwd, delete_branch } => handoff::done(&cwd, id.as_deref(), delete_branch),
                HandoffCmd::Resume { id, note, model, cwd } => handoff::resume(&cfg, &cwd, id.as_deref(), note.as_deref(), model),
                HandoffCmd::Add { run, tasks, cwd } => handoff::add(&cwd, run.as_deref(), &std::fs::read_to_string(tasks)?),
                HandoffCmd::Template => Ok(handoff::PLAN_FORMAT.to_string()),
                HandoffCmd::Validate { plan } => handoff::parse_plan(&std::fs::read_to_string(plan)?)
                    .and_then(|p| handoff::check_depends(&p.tasks, &[]).map(|_| p)).map(|p| {
                    let mut s = format!("OK: {} ({} tasks, policy {})\nprepare: {:?}\nverify: {:?}\n", p.goal,
                        p.tasks.len(), if p.keep_going { "continue" } else { "stop" }, p.prepare, p.verify);
                    for t in &p.tasks {
                        s += &format!("  [{}] {}: {} (mode {}, extra verify {:?}{}{})\n", t.status, t.id, t.title, t.mode, t.verify,
                            if t.depends.is_empty() { String::new() } else { format!(", depends on {}", t.depends.join(", ")) },
                            if t.protect.is_empty() { String::new() } else { format!(", protects {}", t.protect.join(", ")) });
                    }
                    s += &handoff::task_sizing_note(&p);
                    s
                }),
            }?;
            if !out.is_empty() { println!("{out}"); }
            Ok(())
        }
        Cmd::Hooks { cmd: HooksCmd::Run { which } } => run_hook(&which),
        Cmd::Hooks { cmd: HooksCmd::Statusline } => hooks::statusline(),
        Cmd::Hooks { cmd: HooksCmd::Install { settings, no_statusline } } => {
            let exe = std::env::current_exe()?;
            out(hooks::install(&settings_path(settings), &exe, !no_statusline)?)
        }
        Cmd::Hooks { cmd: HooksCmd::Uninstall { settings } } =>
            out(hooks::uninstall(&settings_path(settings))?),
        Cmd::Transcripts { id, full, last, failed, source } => match id {
            Some(id) => out_raw(progress::render_transcript(&id, full)?),
            None => out_raw(progress::list_transcripts(last, failed, source.as_deref())),
        },
    }
}
