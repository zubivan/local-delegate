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

    // ── for_task / for_run: construction from JSON ──

    #[test]
    fn for_task_null_call_returns_empty() {
        let t = Tools::for_task(&Value::Null, Path::new("/tmp")).unwrap();
        assert!(t.is_empty());
    }

    #[test]
    fn for_task_empty_object_returns_empty() {
        let t = Tools::for_task(&json!({}), Path::new("/tmp")).unwrap();
        assert!(t.is_empty());
    }

    #[test]
    fn for_task_with_path_and_env() {
        let d = std::env::temp_dir().join(format!("ldg-tools-tpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let t = Tools::for_task(
            &json!({"path": ["bin"], "env": {"FOO": "bar"}}),
            &d,
        ).unwrap();
        assert_eq!(t.path, vec![d.join("bin")]);
        assert_eq!(t.env, vec![("FOO".to_string(), "bar".to_string())]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn for_task_relative_path_resolved_against_cwd() {
        let d = std::env::temp_dir().join(format!("ldg-tools-tpath2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        let t = Tools::for_task(&json!({"path": ["scripts"]}), &d).unwrap();
        assert_eq!(t.path, vec![d.join("scripts")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn for_run_repo_fallback_when_dir_missing_in_cwd() {
        let d = std::env::temp_dir().join(format!("ldg-tools-forun-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        // cwd is a different dir that lacks "bin"
        let wt = d.join("worktree");
        std::fs::create_dir_all(&wt).unwrap();
        let r = Tools::for_run(&json!({"path": ["bin"]}), &wt, Some(&d)).unwrap();
        // Should fall back to d/bin since wt/bin doesn't exist
        assert!(r.path.contains(&d.join("bin")), "{:?}", r.path);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn for_run_repo_not_used_when_dir_exists_in_cwd() {
        let d = std::env::temp_dir().join(format!("ldg-tools-forun2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let wt = d.join("worktree");
        std::fs::create_dir_all(wt.join("bin")).unwrap();
        let r = Tools::for_run(&json!({"path": ["bin"]}), &wt, Some(&d)).unwrap();
        // Should use wt/bin, not d/bin
        assert_eq!(r.path, vec![wt.join("bin")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn for_run_null_call_is_empty() {
        let r = Tools::for_run(&Value::Null, Path::new("/tmp"), None).unwrap();
        assert!(r.is_empty());
    }

    #[test]
    fn for_run_empty_object_is_empty() {
        let r = Tools::for_run(&json!({}), Path::new("/tmp"), None).unwrap();
        assert!(r.is_empty());
    }

    // ── add: merge behaviour ──

    #[test]
    fn add_null_is_noop() {
        let mut t = Tools::default();
        t.add(&Value::Null, Path::new("/"), None).unwrap();
        assert!(t.is_empty());
    }

    #[test]
    fn add_non_object_fails() {
        let mut t = Tools::default();
        assert!(t.add(&json!([1, 2]), Path::new("/"), None).is_err());
        assert!(t.add(&json!("string"), Path::new("/"), None).is_err());
        assert!(t.add(&json!(42), Path::new("/"), None).is_err());
        assert!(t.add(&json!(true), Path::new("/"), None).is_err());
    }

    #[test]
    fn add_env_keys_override() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"A": "first", "B": "only"}}), Path::new("/"), None).unwrap();
        t.add(&json!({"env": {"A": "second"}}), Path::new("/"), None).unwrap();
        assert_eq!(t.env, vec![("B".to_string(), "only".to_string()), ("A".to_string(), "second".to_string())]);
    }

    #[test]
    fn add_env_rejects_path_and_home() {
        let mut t = Tools::default();
        assert!(t.add(&json!({"env": {"PATH": "/x"}}), Path::new("/"), None).is_err());
        assert!(t.add(&json!({"env": {"HOME": "/x"}}), Path::new("/"), None).is_err());
    }

    #[test]
    fn add_env_rejects_key_with_equals() {
        let mut t = Tools::default();
        assert!(t.add(&json!({"env": {"A=B": "v"}}), Path::new("/"), None).is_err());
    }

    #[test]
    fn add_env_rejects_empty_key() {
        let mut t = Tools::default();
        assert!(t.add(&json!({"env": {"": "v"}}), Path::new("/"), None).is_err());
    }

    #[test]
    fn add_env_non_string_value_converted_to_string() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"NUM": 42}}), Path::new("/"), None).unwrap();
        assert_eq!(t.env, vec![("NUM".to_string(), "42".to_string())]);
    }

    #[test]
    fn add_path_concatenates_without_duplicates() {
        let d = std::env::temp_dir().join(format!("ldg-tools-addpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let mut t = Tools::default();
        t.add(&json!({"path": ["bin"]}), &d, None).unwrap();
        t.add(&json!({"path": ["bin"]}), &d, None).unwrap();
        // Path entries are extended (not deduped) — this is the current behavior
        assert_eq!(t.path.len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn add_writable_merges() {
        let d = std::env::temp_dir().join(format!("ldg-tools-addwr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("cache")).unwrap();
        let mut t = Tools::default();
        t.add(&json!({"writable": ["cache"]}), &d, None).unwrap();
        t.add(&json!({"writable": ["cache"]}), &d, None).unwrap();
        assert_eq!(t.writable.len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn add_empty_object_is_noop() {
        let mut t = Tools::default();
        t.add(&json!({}), Path::new("/"), None).unwrap();
        assert!(t.is_empty());
    }

    #[test]
    fn add_partial_object_only_merges_present_fields() {
        let mut t = Tools::default();
        t.add(&json!({"path": ["bin"]}), Path::new("/"), None).unwrap();
        t.add(&json!({"env": {"A": "1"}}), Path::new("/"), None).unwrap();
        assert_eq!(t.path.len(), 1);
        assert_eq!(t.env.len(), 1);
        assert!(t.writable.is_empty());
    }

    // ── to_value round-trip ──

    #[test]
    fn to_value_roundtrip_empty() {
        let t = Tools::default();
        let v = t.to_value();
        let mut back = Tools::default();
        back.add(&v, Path::new("/"), None).unwrap();
        assert!(back.is_empty());
    }

    #[test]
    fn to_value_roundtrip_preserves_paths() {
        let d = std::env::temp_dir().join(format!("ldg-tools-tvround-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let mut t = Tools::default();
        t.add(&json!({"path": ["bin"]}), &d, None).unwrap();
        let v = t.to_value();
        let mut back = Tools::default();
        back.add(&v, Path::new("/elsewhere"), None).unwrap();
        assert_eq!(back.path, t.path);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn to_value_roundtrip_preserves_env() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"A": "1", "B": "2"}}), Path::new("/"), None).unwrap();
        let v = t.to_value();
        let mut back = Tools::default();
        back.add(&v, Path::new("/"), None).unwrap();
        assert!(back.env.contains(&("A".to_string(), "1".to_string())));
        assert!(back.env.contains(&("B".to_string(), "2".to_string())));
    }

    #[test]
    fn to_value_roundtrip_preserves_writable() {
        let d = std::env::temp_dir().join(format!("ldg-tools-tvwr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("cache")).unwrap();
        let mut t = Tools::default();
        t.add(&json!({"writable": ["cache"]}), &d, None).unwrap();
        let v = t.to_value();
        let mut back = Tools::default();
        back.add(&v, Path::new("/elsewhere"), None).unwrap();
        assert_eq!(back.writable, t.writable);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn to_value_roundtrip_full() {
        let d = std::env::temp_dir().join(format!("ldg-tools-tvfull-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        std::fs::create_dir_all(d.join("cache")).unwrap();
        let mut t = Tools::default();
        t.add(&json!({"path": ["bin"], "env": {"X": "1"}, "writable": ["cache"]}), &d, None).unwrap();
        let v = t.to_value();
        let mut back = Tools::default();
        back.add(&v, Path::new("/elsewhere"), None).unwrap();
        assert_eq!(back.path, t.path);
        assert_eq!(back.writable, t.writable);
        assert_eq!(back.env, t.env);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn to_value_roundtrip_empty_object() {
        let t = Tools::default();
        let v = t.to_value();
        assert!(v.is_object());
        assert!(v["path"].is_array());
        assert!(v["writable"].is_array());
        assert!(v["env"].is_object());
    }

    // ── is_empty ──

    #[test]
    fn is_empty_default() {
        assert!(Tools::default().is_empty());
    }

    #[test]
    fn is_empty_with_path() {
        let mut t = Tools::default();
        t.path.push(PathBuf::from("/bin"));
        assert!(!t.is_empty());
    }

    #[test]
    fn is_empty_with_env() {
        let mut t = Tools::default();
        t.env.push(("A".to_string(), "b".to_string()));
        assert!(!t.is_empty());
    }

    #[test]
    fn is_empty_with_writable() {
        let mut t = Tools::default();
        t.writable.push(PathBuf::from("/cache"));
        assert!(!t.is_empty());
    }

    // ── path_var ──

    #[test]
    fn path_var_empty_tools() {
        let t = Tools::default();
        assert_eq!(t.path_var("/usr/bin"), "/usr/bin");
    }

    #[test]
    fn path_var_empty_rest() {
        let mut t = Tools::default();
        t.path.push(PathBuf::from("/bin"));
        assert_eq!(t.path_var(""), "/bin");
    }

    #[test]
    fn path_var_multiple_dirs() {
        let mut t = Tools::default();
        t.path.push(PathBuf::from("/a"));
        t.path.push(PathBuf::from("/b"));
        assert_eq!(t.path_var("/usr/bin"), "/a:/b:/usr/bin");
    }

    #[test]
    fn path_var_single_dir_no_rest() {
        let mut t = Tools::default();
        t.path.push(PathBuf::from("/a"));
        assert_eq!(t.path_var(""), "/a");
    }

    #[test]
    fn path_var_respects_order() {
        let mut t = Tools::default();
        t.path.push(PathBuf::from("/first"));
        t.path.push(PathBuf::from("/second"));
        let pv = t.path_var("/rest");
        let parts: Vec<&str> = pv.split(':').collect();
        assert_eq!(parts[0], "/first");
        assert_eq!(parts[1], "/second");
        assert_eq!(parts[2], "/rest");
    }

    // ── apply ──

    #[test]
    fn apply_sets_path() {
        let d = std::env::temp_dir().join(format!("ldg-tools-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let t = Tools::for_task(&json!({"path": ["bin"]}), &d).unwrap();
        let mut cmd = std::process::Command::new("sh");
        t.apply(&mut cmd);
        let envs: Vec<(&str, &str)> = cmd.get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        let path_entry = envs.iter().find(|(k, _)| *k == "PATH");
        assert!(path_entry.is_some(), "PATH should be set");
        let (_, val) = path_entry.unwrap();
        assert!(val.starts_with(d.join("bin").to_string_lossy().as_ref()));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn apply_sets_env_vars() {
        let t = Tools::for_task(&json!({"env": {"FOO": "bar"}}), Path::new("/tmp")).unwrap();
        let mut cmd = std::process::Command::new("sh");
        t.apply(&mut cmd);
        let envs: Vec<(&str, &str)> = cmd.get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        let foo_entry = envs.iter().find(|(k, _)| *k == "FOO");
        assert!(foo_entry.is_some(), "FOO should be set");
        assert_eq!(foo_entry.unwrap().1, "bar");
    }

    #[test]
    fn apply_noop_when_empty() {
        let t = Tools::default();
        let mut cmd = std::process::Command::new("sh");
        t.apply(&mut cmd);
        // With empty tools, no env vars should be set
        let envs: Vec<(&str, &str)> = cmd.get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        assert!(envs.is_empty(), "no env vars should be set for empty Tools");
    }

    // ── assess ──

    #[test]
    fn assess_empty_tools() {
        let t = Tools::default();
        let a = t.assess();
        assert!(a.is_empty());
    }

    #[test]
    fn assess_reports_missing_path_dir() {
        let t = Tools::for_task(&json!({"path": ["/no/such/dir"]}), Path::new("/tmp")).unwrap();
        let a = t.assess();
        assert!(a.iter().any(|l| l.starts_with("missing tools.path directory")));
    }

    #[test]
    fn assess_reports_writable_missing() {
        let t = Tools::for_task(&json!({"writable": ["/no/such/dir"]}), Path::new("/tmp")).unwrap();
        let a = t.assess();
        assert!(a.iter().any(|l| l.starts_with("missing tools.writable directory")));
    }

    #[test]
    fn assess_reports_env_names() {
        let t = Tools::for_task(&json!({"env": {"A": "1", "B": "2"}}), Path::new("/tmp")).unwrap();
        let a = t.assess();
        let combined = a.join(" ");
        assert!(combined.contains("A"));
        assert!(combined.contains("B"));
    }

    #[test]
    fn assess_reports_executables_in_path() {
        let d = std::env::temp_dir().join(format!("ldg-tools-assess-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let tool = d.join("bin/mytool");
        std::fs::write(&tool, "#!/bin/sh\ntrue\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let t = Tools::for_task(&json!({"path": ["bin"]}), &d).unwrap();
        let a = t.assess();
        let combined = a.join(" ");
        assert!(combined.contains("mytool"));
        assert!(combined.contains("1 program"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn assess_reports_writable_ok() {
        let d = std::env::temp_dir().join(format!("ldg-tools-assesswr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("cache")).unwrap();
        let t = Tools::for_task(&json!({"writable": ["cache"]}), &d).unwrap();
        let a = t.assess();
        assert!(a.iter().any(|l| l.starts_with("writable:")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn assess_path_nonexistent_dir_no_panic() {
        let t = Tools::for_task(&json!({"path": ["/does/not/exist"]}), Path::new("/tmp")).unwrap();
        let a = t.assess();
        assert!(!a.is_empty());
    }

    #[test]
    fn assess_empty_env_not_shown() {
        let t = Tools::for_task(&json!({"path": ["bin"]}), Path::new("/tmp")).unwrap();
        let a = t.assess();
        let combined = a.join(" ");
        assert!(!combined.contains("env:"));
    }

    // ── guidance ──

    #[test]
    fn guidance_empty_when_nothing_usable() {
        let t = Tools::for_task(&json!({"path": ["/no/such"]}), Path::new("/tmp")).unwrap();
        assert!(t.guidance().is_empty());
    }

    #[test]
    fn guidance_includes_usable_items() {
        let d = std::env::temp_dir().join(format!("ldg-tools-gui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let t = Tools::for_task(&json!({"path": ["bin"]}), &d).unwrap();
        let g = t.guidance();
        assert!(!g.is_empty());
        assert!(g.contains("Tools provided for this task"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn guidance_excludes_missing_lines() {
        let d = std::env::temp_dir().join(format!("ldg-tools-guid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let t = Tools::for_task(&json!({"path": ["bin", "/no/such"]}), &d).unwrap();
        let g = t.guidance();
        assert!(!g.contains("missing"));
        assert!(g.contains("bin"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn guidance_mentions_provided_tools() {
        let d = std::env::temp_dir().join(format!("ldg-tools-gm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("bin")).unwrap();
        let tool = d.join("bin/foob");
        std::fs::write(&tool, "#!/bin/sh\necho foob\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Tools::for_task(&json!({"path": ["bin"]}), &d).unwrap();
        let g = t.guidance();
        assert!(g.contains("foob"));
        let _ = std::fs::remove_dir_all(&d);
    }

    // ── config_path ──

    #[test]
    fn config_path_returns_expected_location() {
        let home = std::env::var("HOME").unwrap_or_default();
        let p = config_path();
        assert!(p.to_string_lossy().ends_with(".config/ldg/tools.json"));
        assert!(p.to_string_lossy().starts_with(&home));
    }

    // ── Edge cases: unicode, empty strings, boundaries ──

    #[test]
    fn add_env_unicode_value() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"UNICODE": "こんにちは世界"}}), Path::new("/"), None).unwrap();
        assert_eq!(t.env, vec![("UNICODE".to_string(), "こんにちは世界".to_string())]);
    }

    #[test]
    fn add_env_empty_value_allowed() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"EMPTY": ""}}), Path::new("/"), None).unwrap();
        assert!(t.env.contains(&("EMPTY".to_string(), "".to_string())));
    }

    #[test]
    fn add_env_non_string_null_value() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"NULL_VAL": null}}), Path::new("/"), None).unwrap();
        // null becomes "null" string via to_string()
        assert!(t.env.contains(&("NULL_VAL".to_string(), "null".to_string())));
    }

    #[test]
    fn add_env_array_value_converted_to_string() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"ARR": [1, 2]}}), Path::new("/"), None).unwrap();
        assert!(t.env.contains(&("ARR".to_string(), "[1,2]".to_string())));
    }

    #[test]
    fn add_path_with_unicode_dir() {
        let d = std::env::temp_dir().join(format!("ldg-tools-unicode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("日本語")).unwrap();
        let t = Tools::for_task(&json!({"path": ["日本語"]}), &d).unwrap();
        assert_eq!(t.path, vec![d.join("日本語")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn add_env_key_with_unicode() {
        let mut t = Tools::default();
        t.add(&json!({"env": {"日本語": "value"}}), Path::new("/"), None).unwrap();
        assert!(t.env.iter().any(|(k, _)| k == "日本語"));
    }

    // ── for_run with repo fallback edge cases ──

    #[test]
    fn for_run_repo_fallback_only_when_cwd_missing() {
        let d = std::env::temp_dir().join(format!("ldg-tools-repo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("shared")).unwrap();
        let wt = d.join("worktree");
        std::fs::create_dir_all(&wt).unwrap();
        // wt doesn't have "shared", so it should fall back to d/shared
        let r = Tools::for_run(&json!({"path": ["shared"]}), &wt, Some(&d)).unwrap();
        assert!(r.path.contains(&d.join("shared")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn for_run_repo_not_used_when_cwd_has_dir() {
        let d = std::env::temp_dir().join(format!("ldg-tools-repo2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let wt = d.join("worktree");
        std::fs::create_dir_all(wt.join("shared")).unwrap();
        let r = Tools::for_run(&json!({"path": ["shared"]}), &wt, Some(&d)).unwrap();
        assert_eq!(r.path, vec![wt.join("shared")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn for_run_repo_both_missing_no_error() {
        let wt = std::env::temp_dir().join(format!("ldg-tools-repo3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt);
        std::fs::create_dir_all(&wt).unwrap();
        let r = Tools::for_run(&json!({"path": ["nope"]}), &wt, Some(&PathBuf::from("/nope/repo"))).unwrap();
        assert!(r.path.contains(&wt.join("nope")));
        let _ = std::fs::remove_dir_all(&wt);
    }

    // ── Clone / Default / Debug ──

    #[test]
    fn tools_clone_is_deep() {
        let mut t = Tools::default();
        t.path.push(PathBuf::from("/bin"));
        t.env.push(("A".to_string(), "1".to_string()));
        t.writable.push(PathBuf::from("/cache"));
        let mut clone = t.clone();
        assert_eq!(clone.path, t.path);
        assert_eq!(clone.env, t.env);
        assert_eq!(clone.writable, t.writable);
        // Mutating clone doesn't affect original
        clone.path.push(PathBuf::from("/other"));
        assert_eq!(t.path.len(), 1);
    }

    #[test]
    fn tools_default_fields_empty() {
        let t = Tools::default();
        assert!(t.path.is_empty());
        assert!(t.env.is_empty());
        assert!(t.writable.is_empty());
    }

    // ── Existing test (kept as-is) ──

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
