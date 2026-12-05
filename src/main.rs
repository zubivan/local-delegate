//! `ldg` — delegate work from Claude to local models served by Ollama.
mod bench;
mod config;
mod delegate;
mod files;
mod handoff;
mod hooks;
mod mcp;
mod ollama;

use anyhow::Result;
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
    /// Show Ollama status, models and aliases.
    Status,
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
    /// Agentic task: headless Claude Code driven by the local model.
    Task {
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
        /// Edit mode: disable the OS sandbox (shell limited to --allow prefixes instead)
        #[arg(long)]
        no_sandbox: bool,
        #[arg(long)]
        max_turns: Option<u64>,
        #[arg(long, default_value_t = 900)]
        timeout: u64,
    },
    /// Launch interactive Claude Code on the local model (args after -- go to claude).
    Claude {
        #[arg(short, long)]
        model: Option<String>,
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
    /// Claude Code hook entry points: guard | session-start | pre-compact (JSON on stdin).
    Hook { which: String },
    /// Claude Code status line (records context/usage-limit telemetry for the guard).
    Statusline,
    /// Add ldg hooks (+ status line) to a Claude Code settings.json, append-only with backup.
    InstallHooks {
        /// Settings file (default: ~/.claude/settings.json)
        #[arg(long)]
        settings: Option<PathBuf>,
        #[arg(long)]
        no_statusline: bool,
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
    /// Mark reviewed and remove the worktree.
    Done {
        id: Option<String>,
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(long)]
        delete_branch: bool,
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
        Cmd::Status => Ok(println!("{}", delegate::status(&cfg)?)),
        Cmd::Ask { prompt, files, model, think, json, max_tokens } => {
            let a = json!({"prompt": prompt, "files": files, "model": model, "think": think,
                           "json": json, "max_tokens": max_tokens,
                           "cwd": std::env::current_dir()?.to_string_lossy()});
            Ok(println!("{}", delegate::ask(&cfg, &a, None)?))
        }
        Cmd::Task { task, cwd, edit, allow, model, no_sandbox, max_turns, timeout } => {
            let a = json!({"task": task, "cwd": cwd.canonicalize()?.to_string_lossy(),
                           "mode": if edit { "edit" } else { "read" }, "allow_commands": allow,
                           "model": model, "max_turns": max_turns, "timeout_s": timeout,
                           "sandbox": !no_sandbox});
            Ok(println!("{}", delegate::task(&cfg, &a, None)?))
        }
        Cmd::Claude { model, args } => {
            use std::os::unix::process::CommandExt;
            let model = cfg.resolve(model.as_deref());
            let mut c = std::process::Command::new(&cfg.claude);
            c.args(["--model", &model]).args(&args).envs(cfg.claude_env(&model));
            Err(c.exec().into())
        }
        Cmd::Bench(o) => bench::run(&cfg, &o),
        Cmd::Handoff { cmd } => {
            let out = match cmd {
                HandoffCmd::Start { plan, cwd, model, in_place, foreground } => handoff::start(&cfg, handoff::StartOpts {
                    plan_text: std::fs::read_to_string(&plan)?, cwd: &cwd, model, in_place, foreground }),
                HandoffCmd::Run { run_dir } => handoff::run_plan(&cfg, &run_dir).map(|_| String::new()),
                HandoffCmd::Status { id, cwd } => handoff::status(&cwd, id.as_deref()),
                HandoffCmd::List { cwd } => handoff::list(&cwd),
                HandoffCmd::Stop { id, cwd } => handoff::stop(&cwd, id.as_deref()),
                HandoffCmd::Done { id, cwd, delete_branch } => handoff::done(&cwd, id.as_deref(), delete_branch),
                HandoffCmd::Template => Ok(handoff::PLAN_FORMAT.to_string()),
                HandoffCmd::Validate { plan } => handoff::parse_plan(&std::fs::read_to_string(plan)?).map(|p| {
                    let mut s = format!("OK: {} ({} tasks, policy {})\nprepare: {:?}\nverify: {:?}\n", p.goal,
                        p.tasks.len(), if p.keep_going { "continue" } else { "stop" }, p.prepare, p.verify);
                    for t in p.tasks {
                        s += &format!("  [{}] {}: {} (mode {}, extra verify {:?})\n", t.status, t.id, t.title, t.mode, t.verify);
                    }
                    s
                }),
            }?;
            if !out.is_empty() { println!("{out}"); }
            Ok(())
        }
        Cmd::Hook { which } => match which.as_str() {
            "guard" => hooks::guard(),
            "session-start" => hooks::session_start(),
            "pre-compact" => hooks::pre_compact(),
            other => anyhow::bail!("unknown hook {other}"),
        },
        Cmd::Statusline => hooks::statusline(),
        Cmd::InstallHooks { settings, no_statusline } => {
            let settings = settings.unwrap_or_else(|| {
                PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude/settings.json")
            });
            let exe = std::env::current_exe()?;
            Ok(println!("{}", hooks::install(&settings, &exe, !no_statusline)?))
        }
    }
}
