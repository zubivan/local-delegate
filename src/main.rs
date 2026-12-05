//! `ldg` — delegate work from Claude to local models served by Ollama.
mod bench;
mod config;
mod delegate;
mod files;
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
    }
}
