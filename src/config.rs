//! Runtime configuration, read from the environment.
use serde_json::Value;
use std::{env, io::Write, path::PathBuf, time::SystemTime};

#[derive(Clone, Debug)]
pub struct Config {
    pub ollama: String,
    pub model: String,
    pub fast_model: String,
    pub handoff_model: String,
    pub harness: String,
    pub max_output: u32,
    pub claude: String,
    pub compact: String,
    pub log: Option<PathBuf>,
}

fn var(k: &str) -> Option<String> {
    env::var(k).ok().filter(|v| !v.is_empty())
}

fn which(bin: &str) -> Option<String> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

impl Config {
    pub fn from_env() -> Self {
        let home = env::var("HOME").unwrap_or_default();
        Self {
            ollama: var("LOCAL_DELEGATE_OLLAMA")
                .unwrap_or_else(|| "http://localhost:11434".into())
                .trim_end_matches('/')
                .to_string(),
            model: var("LOCAL_DELEGATE_MODEL").unwrap_or_else(|| "ld-coder".into()),
            fast_model: var("LOCAL_DELEGATE_FAST_MODEL").unwrap_or_else(|| "ld-fast".into()),
            handoff_model: var("LOCAL_DELEGATE_HANDOFF_MODEL").unwrap_or_else(|| "ld-handoff".into()),
            // Default from bench/results/2026-12-06-{experiments,confirm}: pi without thinking matched Claude
            // Code's pass rate in about a third of the time. Claude Code when pi isn't installed.
            harness: var("LOCAL_DELEGATE_HARNESS").unwrap_or_else(|| {
                if crate::harness::pi_ready() { "pi+think-off".into() } else { "claude".into() }
            }),
            max_output: var("LOCAL_DELEGATE_MAX_OUTPUT").and_then(|v| v.parse().ok()).unwrap_or(16000),
            claude: var("LOCAL_DELEGATE_CLAUDE")
                .or_else(|| which("claude"))
                .unwrap_or_else(|| format!("{home}/.local/bin/claude")),
            compact: var("LOCAL_DELEGATE_COMPACT").unwrap_or_else(|| "131072".into()),
            log: var("LOCAL_DELEGATE_LOG").map(PathBuf::from),
        }
    }

    /// Map an alias ("smart"/"default"/"fast") or explicit tag to an Ollama model name.
    pub fn resolve(&self, m: Option<&str>) -> String {
        match m {
            None | Some("") | Some("default") | Some("smart") => self.model.clone(),
            Some("fast") => self.fast_model.clone(),
            Some("handoff") => self.handoff_model.clone(),
            Some(x) => x.to_string(),
        }
    }

    /// Env vars that point a Claude Code process at the local Ollama server.
    pub fn claude_env(&self, model: &str) -> Vec<(&'static str, String)> {
        vec![
            ("ANTHROPIC_BASE_URL", self.ollama.clone()),
            ("ANTHROPIC_AUTH_TOKEN", "ollama".into()),
            ("ANTHROPIC_API_KEY", String::new()),
            // Background/small-model calls and subagents must also stay local.
            ("ANTHROPIC_DEFAULT_OPUS_MODEL", model.to_string()),
            ("ANTHROPIC_DEFAULT_SONNET_MODEL", model.to_string()),
            ("ANTHROPIC_DEFAULT_HAIKU_MODEL", self.fast_model.clone()),
            ("ANTHROPIC_SMALL_FAST_MODEL", self.fast_model.clone()),
            ("CLAUDE_CODE_SUBAGENT_MODEL", model.to_string()),
            // Claude Code assumes 1M context for unknown models; compact well before Ollama truncates.
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", self.compact.clone()),
            // Local models occasionally fall into repetition loops (observed: 26k tokens in one 5-minute response).
            // Cap the output per response and the wall time per request so a loop costs minutes, not the run.
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", self.max_output.to_string()),
            ("API_TIMEOUT_MS", "300000".into()),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into()),
            ("DISABLE_TELEMETRY", "1".into()),
        ]
    }

    pub fn log(&self, mut event: Value) {
        let Some(path) = &self.log else { return };
        let ts = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        event["ts"] = ts.into();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{event}");
        }
    }
}
