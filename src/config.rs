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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_modelfiles_share_parameters() {
        // Same base + same parameters = same Ollama model id = one loaded runner for every tier.
        let params = |m: &'static str| m.lines().filter(|l| l.starts_with("PARAMETER")).collect::<Vec<_>>();
        let coder = params(include_str!("../modelfiles/ld-coder.Modelfile"));
        assert_eq!(params(include_str!("../modelfiles/ld-fast.Modelfile")), coder);
        assert_eq!(params(include_str!("../modelfiles/ld-handoff.Modelfile")), coder);
    }

    /// Build a Config with known values (avoids from_env which reads real env).
    fn cfg() -> Config {
        Config {
            ollama: "http://localhost:11434".into(),
            model: "ld-coder".into(),
            fast_model: "ld-fast".into(),
            handoff_model: "ld-handoff".into(),
            harness: "pi+think-off".into(),
            max_output: 16000,
            claude: "/usr/local/bin/claude".into(),
            compact: "131072".into(),
            log: None,
        }
    }

    // ── resolve ──────────────────────────────────────────────────────────────

    #[test]
    fn resolve_none_returns_model() {
        let c = cfg();
        assert_eq!(c.resolve(None), "ld-coder");
    }

    #[test]
    fn resolve_empty_string_returns_model() {
        let c = cfg();
        assert_eq!(c.resolve(Some("")), "ld-coder");
    }

    #[test]
    fn resolve_default_returns_model() {
        let c = cfg();
        assert_eq!(c.resolve(Some("default")), "ld-coder");
    }

    #[test]
    fn resolve_smart_returns_model() {
        let c = cfg();
        assert_eq!(c.resolve(Some("smart")), "ld-coder");
    }

    #[test]
    fn resolve_fast_returns_fast_model() {
        let c = cfg();
        assert_eq!(c.resolve(Some("fast")), "ld-fast");
    }

    #[test]
    fn resolve_handoff_returns_handoff_model() {
        let c = cfg();
        assert_eq!(c.resolve(Some("handoff")), "ld-handoff");
    }

    #[test]
    fn resolve_raw_tag_passes_through() {
        let c = cfg();
        assert_eq!(c.resolve(Some("qwen3.6:35b")), "qwen3.6:35b");
    }

    #[test]
    fn resolve_raw_tag_with_colon() {
        let c = cfg();
        assert_eq!(c.resolve(Some("model:latest")), "model:latest");
    }

    #[test]
    fn resolve_unicode_tag() {
        let c = cfg();
        assert_eq!(c.resolve(Some("模型:test")), "模型:test");
    }

    // ── claude_env ───────────────────────────────────────────────────────────

    #[test]
    fn claude_env_contains_base_url() {
        let c = cfg();
        let env = c.claude_env("ld-coder");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("ANTHROPIC_BASE_URL"), Some(&"http://localhost:11434"));
    }

    #[test]
    fn claude_env_contains_auth_token() {
        let c = cfg();
        let env = c.claude_env("ld-coder");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("ANTHROPIC_AUTH_TOKEN"), Some(&"ollama"));
    }

    #[test]
    fn claude_env_api_key_is_empty() {
        let c = cfg();
        let env = c.claude_env("ld-coder");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("ANTHROPIC_API_KEY"), Some(&""));
    }

    #[test]
    fn claude_env_sets_model_vars() {
        let c = cfg();
        let env = c.claude_env("my-model");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("ANTHROPIC_DEFAULT_OPUS_MODEL"), Some(&"my-model"));
        assert_eq!(map.get("ANTHROPIC_DEFAULT_SONNET_MODEL"), Some(&"my-model"));
        assert_eq!(map.get("CLAUDE_CODE_SUBAGENT_MODEL"), Some(&"my-model"));
    }

    #[test]
    fn claude_env_sets_fast_model_vars() {
        let c = cfg();
        let env = c.claude_env("ld-coder");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("ANTHROPIC_DEFAULT_HAIKU_MODEL"), Some(&"ld-fast"));
        assert_eq!(map.get("ANTHROPIC_SMALL_FAST_MODEL"), Some(&"ld-fast"));
    }

    #[test]
    fn claude_env_sets_compact_and_max_output() {
        let c = cfg();
        let env = c.claude_env("ld-coder");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW"), Some(&"131072"));
        assert_eq!(map.get("CLAUDE_CODE_MAX_OUTPUT_TOKENS"), Some(&"16000"));
    }

    #[test]
    fn claude_env_sets_timeouts() {
        let c = cfg();
        let env = c.claude_env("ld-coder");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("API_TIMEOUT_MS"), Some(&"300000"));
        assert_eq!(map.get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"), Some(&"1"));
        assert_eq!(map.get("DISABLE_TELEMETRY"), Some(&"1"));
    }

    #[test]
    fn claude_env_has_expected_count() {
        let c = cfg();
        let env = c.claude_env("ld-coder");
        assert_eq!(env.len(), 13);
    }

    #[test]
    fn claude_env_uses_custom_ollama_url() {
        let c = Config {
            ollama: "http://custom:9999".into(),
            ..cfg()
        };
        let env = c.claude_env("model");
        let map: std::collections::HashMap<&str, &str> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert_eq!(map.get("ANTHROPIC_BASE_URL"), Some(&"http://custom:9999"));
    }

    // ── which ────────────────────────────────────────────────────────────────

    #[test]
    fn which_finds_existing_binary() {
        // `sh` should be on every macOS system
        let result = which("sh");
        assert!(result.is_some(), "sh should be on PATH");
        assert!(result.as_ref().unwrap().contains("/bin/sh"));
    }

    #[test]
    fn which_returns_path_string() {
        let result = which("sh");
        if let Some(p) = result {
            assert!(p.contains('/'));
        }
    }

    #[test]
    fn which_missing_returns_none() {
        let result = which("nonexistent_binary_xyz");
        assert!(result.is_none());
    }

    #[test]
    fn which_empty_binary_name() {
        // Edge case: empty string should not find anything
        let result = which("");
        assert!(result.is_none());
    }

    // ── Config struct literal construction ───────────────────────────────────

    #[test]
    fn config_struct_literal_builds() {
        let c = Config {
            ollama: "http://test:1234".into(),
            model: "test-model".into(),
            fast_model: "test-fast".into(),
            handoff_model: "test-handoff".into(),
            harness: "test-harness".into(),
            max_output: 8192,
            claude: "/usr/bin/claude".into(),
            compact: "65536".into(),
            log: Some(PathBuf::from("/tmp/test.log")),
        };
        assert_eq!(c.ollama, "http://test:1234");
        assert_eq!(c.model, "test-model");
        assert_eq!(c.max_output, 8192);
    }

    // ── resolve edge cases ───────────────────────────────────────────────────

    #[test]
    fn resolve_multi_byte_unicode() {
        let c = cfg();
        // Multi-byte UTF-8 characters should pass through without byte-slicing issues
        let result = c.resolve(Some("🦀rust-model"));
        assert_eq!(result, "🦀rust-model");
    }

    #[test]
    fn resolve_whitespace_tag() {
        let c = cfg();
        // Whitespace is not a recognized alias, so it should pass through as-is
        let result = c.resolve(Some("  "));
        assert_eq!(result, "  ");
    }

    #[test]
    fn resolve_long_tag() {
        let c = cfg();
        let long_tag = "model-with-many-parts:tag:and:version:123";
        assert_eq!(c.resolve(Some(long_tag)), long_tag);
    }

    // ── log safety in tests ──────────────────────────────────────────────────

    #[test]
    fn log_with_none_path_is_noop() {
        let c = cfg();
        // When log is None, log should not write anything
        c.log(serde_json::json!({"event": "test"}));
        // No panic, no file written — just returns
    }

    #[test]
    fn log_with_path_appends_jsonl() {
        let tmp = std::env::temp_dir().join(format!("ldg-config-log-{}", std::process::id()));
        let c = Config {
            log: Some(tmp.clone()),
            ..cfg()
        };
        c.log(serde_json::json!({"test": true}));
        // Read back and verify
        let content = std::fs::read_to_string(&tmp).unwrap_or_default();
        assert!(content.contains("\"test\": true") || content.contains("\"test\":true"));
        // Clean up
        let _ = std::fs::remove_file(&tmp);
    }
}
