//! Tooling the caller provides to sandboxed workers. ldg ships no tools of its own: a project or machine supplies
//! them, and ldg passes them into the sandbox and says what is (and is not) there.
//!
//! Shape (all fields optional), from `~/.config/ldg/tools.json` (every task) merged with a call's `tools`:
//!   {"path": ["scripts", "~/bin/render"], "env": {"RENDER_DPI": "150"}, "writable": ["~/.cache/mytool"]}
//! * `path`: directories put first on the worker's PATH (relative ones are relative to the task's cwd);
//! * `env`: variables set for the worker and for ldg's verify commands (values never go into transcripts);
//! * `writable`: directories the sandboxed worker may also write to (caches, output folders).

use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone)]
pub struct Tools {
    pub path: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
    pub writable: Vec<PathBuf>,
}

pub fn config_path() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/ldg/tools.json")
}

impl Tools {
    /// The machine-wide file plus `call` (a task's `tools` value), with paths resolved against `cwd`.
    pub fn for_task(call: &Value, cwd: &Path) -> anyhow::Result<Tools> {
        Tools::for_run(call, cwd, None)
    }

    /// For handoff and batch runs, whose cwd is a worktree: a relative directory missing there (ignored, e.g.
    /// `node_modules/.bin`, so not in the snapshot) is taken from the user's checkout `repo`.
    pub fn for_run(call: &Value, cwd: &Path, repo: Option<&Path>) -> anyhow::Result<Tools> {
        let mut t = Tools::default();
        if let Ok(text) = std::fs::read_to_string(config_path()) {
            let v: Value = serde_json::from_str(&text)
                .map_err(|e| anyhow::anyhow!("{}: {e}", config_path().display()))?;
            t.add(&v, cwd, repo)?;
        }
        t.add(call, cwd, repo)?;
        Ok(t)
    }

    /// The resolved tools as a `tools` value (absolute paths), to hand on to a worker in another directory.
    pub fn to_value(&self) -> Value {
        let s = |v: &[PathBuf]| v.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
        serde_json::json!({"path": s(&self.path), "writable": s(&self.writable),
                           "env": self.env.iter().map(|(k, v)| (k.clone(), Value::from(v.as_str())))
                               .collect::<serde_json::Map<String, Value>>()})
    }

    fn add(&mut self, v: &Value, cwd: &Path, repo: Option<&Path>) -> anyhow::Result<()> {
        if v.is_null() {
            return Ok(());
        }
        anyhow::ensure!(v.is_object(), "`tools` must be an object with path, env, writable");
        let dirs = |k: &str| -> Vec<PathBuf> {
            v[k].as_array().into_iter().flatten().filter_map(|x| x.as_str()).map(|s| {
                let p = resolve(s, cwd);
                match repo.map(|r| resolve(s, r)) { Some(alt) if !p.exists() && alt.exists() => alt, _ => p }
            }).collect()
        };
        self.path.extend(dirs("path"));
        self.writable.extend(dirs("writable"));
        for (k, x) in v["env"].as_object().into_iter().flatten() {
            anyhow::ensure!(!k.is_empty() && !k.contains('=') && k != "PATH" && k != "HOME",
                            "tools.env: {k} cannot be set (use tools.path for PATH)");
            let val = x.as_str().map(String::from).unwrap_or_else(|| x.to_string());
            self.env.retain(|(k2, _)| k2 != k);
            self.env.push((k.clone(), val));
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.path.is_empty() && self.env.is_empty() && self.writable.is_empty()
    }

    /// PATH for workers and verify commands: the provided directories first, then `rest`.
    pub fn path_var(&self, rest: &str) -> String {
        let mut v: Vec<String> = self.path.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        if !rest.is_empty() {
            v.push(rest.to_string());
        }
        v.join(":")
    }

    /// Apply PATH (provided dirs before the current PATH) and env to a command run outside the sandbox (verify).
    pub fn apply(&self, cmd: &mut std::process::Command) {
        if !self.path.is_empty() {
            cmd.env("PATH", self.path_var(&std::env::var("PATH").unwrap_or_default()));
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
    }

    /// What was provided and whether it is usable, one line each; problems start with "missing".
    pub fn assess(&self) -> Vec<String> {
        let mut out = vec![];
        for d in &self.path {
            if !d.is_dir() {
                out.push(format!("missing tools.path directory {}", d.display()));
                continue;
            }
            let mut progs: Vec<String> = std::fs::read_dir(d).into_iter().flatten().flatten()
                .filter(|e| is_executable(&e.path()))
                .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            progs.sort();
            let n = progs.len();
            progs.truncate(15);
            out.push(format!("on PATH: {} ({n} program{}{}{})", d.display(), if n == 1 { "" } else { "s" },
                             if n == 0 { "" } else { ": " }, progs.join(", ") + if n > 15 { ", …" } else { "" }));
        }
        for d in &self.writable {
            out.push(if d.is_dir() { format!("writable: {}", d.display()) }
                     else { format!("missing tools.writable directory {}", d.display()) });
        }
        if !self.env.is_empty() {
            out.push(format!("env: {}", self.env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(", ")));
        }
        out
    }

    /// The part of the worker's instructions that tells it what it was given.
    pub fn guidance(&self) -> String {
        let usable: Vec<String> = self.assess().into_iter().filter(|l| !l.starts_with("missing")).collect();
        if usable.is_empty() {
            return String::new();
        }
        format!("Tools provided for this task (use them; nothing else is installed beyond the system's): {}. ",
                usable.join("; "))
    }
}

fn resolve(s: &str, cwd: &Path) -> PathBuf {
    let s = match s.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
        None => s.to_string(),
    };
    let p = Path::new(&s);
    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merges_resolves_and_assesses() {
        let d = std::env::temp_dir().join(format!("ldg-tools-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let tool = d.join("bin/frob");
        std::fs::write(&tool, "#!/bin/sh\necho frobbed\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut t = Tools::default();
        t.add(&json!({"path": ["bin", "nope"], "env": {"A": "1", "N": 2}, "writable": ["/no/such"]}), &d, None).unwrap();
        t.add(&json!({"env": {"A": "override"}}), &d, None).unwrap();
        assert_eq!(t.path, vec![d.join("bin"), d.join("nope")]);
        assert_eq!(t.env, vec![("N".to_string(), "2".to_string()), ("A".to_string(), "override".to_string())]);
        let a = t.assess().join("\n");
        assert!(a.contains("1 program: frob") && a.contains("missing tools.path directory")
                && a.contains("missing tools.writable") && a.contains("env: N, A") && !a.contains("override"), "{a}");
        assert!(t.guidance().contains("frob") && !t.guidance().contains("missing"));
        assert!(t.add(&json!({"env": {"PATH": "/x"}}), &d, None).is_err());
        assert!(t.path_var("/usr/bin").starts_with(&d.join("bin").to_string_lossy().into_owned()));

        // a worktree lacking an ignored dir falls back to the checkout; to_value round-trips
        let wt = d.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let r = Tools::for_run(&json!({"path": ["bin"]}), &wt, Some(&d)).unwrap();
        assert!(r.path.contains(&d.join("bin")), "{:?}", r.path);
        let mut back = Tools::default();
        back.add(&t.to_value(), Path::new("/elsewhere"), None).unwrap();
        assert_eq!((back.path.clone(), back.writable.clone()), (t.path.clone(), t.writable.clone()));
        assert!(back.env.contains(&("A".to_string(), "override".to_string())));

        // verify commands see the provided tools
        let mut c = std::process::Command::new("sh");
        c.args(["-c", "frob && echo $A"]);
        t.apply(&mut c);
        let out = String::from_utf8_lossy(&c.output().unwrap().stdout).to_string();
        assert_eq!(out, "frobbed\noverride\n");
        let _ = std::fs::remove_dir_all(&d);
    }
}
