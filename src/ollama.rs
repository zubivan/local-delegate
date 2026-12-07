//! Minimal blocking client for Ollama's native API.
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::time::Duration;

pub struct Ollama {
    base: String,
    agent: ureq::Agent,
}

impl Ollama {
    pub fn new(base: &str, timeout: Duration) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build()
            .into();
        Self { base: base.to_string(), agent }
    }

    fn finish(path: &str, mut r: ureq::http::Response<ureq::Body>) -> Result<Value> {
        let status = r.status();
        let text = r
            .body_mut()
            .with_config()
            .limit(512 * 1024 * 1024)
            .read_to_string()
            .with_context(|| format!("reading {path}"))?;
        if !status.is_success() {
            bail!("{path}: HTTP {status}: {}", text.trim());
        }
        serde_json::from_str(&text).with_context(|| format!("decoding {path}"))
    }

    pub fn get(&self, path: &str) -> Result<Value> {
        let r = self
            .agent
            .get(&format!("{}{path}", self.base))
            .call()
            .with_context(|| format!("GET {}{path} (is Ollama running?)", self.base))?;
        Self::finish(path, r)
    }

    pub fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let r = self
            .agent
            .post(&format!("{}{path}", self.base))
            .send_json(body)
            .with_context(|| format!("POST {}{path} (is Ollama running?)", self.base))?;
        Self::finish(path, r)
    }

    /// /api/chat, retrying without `think` for models that reject a boolean think (e.g. gpt-oss).
    pub fn chat(&self, mut body: Value) -> Result<Value> {
        match self.post("/api/chat", &body) {
            Err(e) if body.get("think").is_some() && e.to_string().contains("think") => {
                if let Some(obj) = body.as_object_mut() { obj.remove("think"); }
                self.post("/api/chat", &body)
            }
            r => r,
        }
    }

    pub fn unload(&self, model: &str) {
        let _ = self.post("/api/generate", &serde_json::json!({"model": model, "keep_alive": 0}));
    }
}
