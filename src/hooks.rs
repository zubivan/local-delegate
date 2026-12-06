//! Claude Code integration that guarantees a handoff happens before a session runs out of tokens.
//!
//! * `ldg statusline` — status line command. Claude Code passes it `context_window.*` and
//!   `rate_limits.*` (hooks don't get these), so it records them per session for the guard, prints a compact
//!   line, and optionally chains to another status line command (LDG_STATUSLINE_CHAIN).
//! * `ldg hook guard` — UserPromptSubmit / PostToolUse / Stop. When context or plan usage crosses a
//!   threshold it injects instructions to write a handoff plan and launch it (once per level per session).
//! * `ldg hook session-start` — reminds a new/resumed/compacted session of handoff runs awaiting review.
//! * `ldg hook pre-compact` — tells the compaction summary to preserve handoff state.
//! * `ldg install-hooks` — merges all of the above into a settings.json (append-only, with a backup).
use crate::handoff;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

fn state_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg/sessions")
}

fn read_stdin() -> Value {
    let mut s = String::new();
    let _ = std::io::stdin().read_to_string(&mut s);
    serde_json::from_str(&s).unwrap_or(Value::Null)
}

fn env_f(k: &str, d: f64) -> f64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn safe_id(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect()
}

// ------------------------------------------------------------------ status line
pub fn statusline() -> Result<()> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let sid = safe_id(v["session_id"].as_str().unwrap_or(""));
    if !sid.is_empty() {
        let dir = state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let rec = json!({
            "ts": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            "context_window": v["context_window"], "rate_limits": v["rate_limits"], "model": v["model"]["id"],
            "cwd": v["cwd"],
        });
        let tmp = dir.join(format!("{sid}.status.tmp"));
        if std::fs::write(&tmp, rec.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, dir.join(format!("{sid}.status.json")));
        }
    }
    if let Ok(chain) = std::env::var("LDG_STATUSLINE_CHAIN") {
        if !chain.is_empty() {
            if let Ok(mut c) = std::process::Command::new("sh").args(["-c", &chain])
                .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn() {
                let _ = c.stdin.take().unwrap().write_all(raw.as_bytes());
                if let Ok(o) = c.wait_with_output() {
                    print!("{}", String::from_utf8_lossy(&o.stdout));
                    return Ok(());
                }
            }
        }
    }
    let pct = |x: &Value| x.as_f64().map(|p| format!("{p:.0}%")).unwrap_or("-".into());
    let mut parts = vec![format!("{}", v["model"]["display_name"].as_str().unwrap_or("?")),
                         format!("ctx {}", pct(&v["context_window"]["used_percentage"]))];
    if !v["rate_limits"]["five_hour"].is_null() {
        parts.push(format!("5h {}", pct(&v["rate_limits"]["five_hour"]["used_percentage"])));
    }
    if !v["rate_limits"]["seven_day"].is_null() {
        parts.push(format!("7d {}", pct(&v["rate_limits"]["seven_day"]["used_percentage"])));
    }
    if let Some(cwd) = v["cwd"].as_str() {
        let p = handoff::pending(Path::new(cwd));
        if !p.is_empty() {
            parts.push(format!("handoff: {}", p.iter().map(|(id, st, _)| format!("{id} {st}")).collect::<Vec<_>>().join(", ")));
        }
        for (id, st, c) in crate::batch::pending(Path::new(cwd)).iter().filter(|(_, st, _)| st == "running") {
            parts.push(format!("batch {id} {st}: {c}"));
        }
    }
    println!("{}", parts.join(" │ "));
    Ok(())
}

// ------------------------------------------------------------------ guard
/// Fallback when no status line record exists: estimate context from the transcript's last usage.
fn transcript_tokens(path: &str) -> Option<f64> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines().rev() {
        if !line.contains("\"usage\"") { continue; }
        let v: Value = serde_json::from_str(line).ok()?;
        let u = &v["message"]["usage"];
        if u.is_object() {
            let n = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"]
                .iter().map(|k| u[*k].as_f64().unwrap_or(0.0)).sum::<f64>();
            if n > 0.0 { return Some(n); }
        }
    }
    None
}

struct Pressure {
    level: u8, // 0 ok, 1 prepare, 2 hand off now
    why: String,
}

fn pressure(input: &Value) -> Pressure {
    let sid = safe_id(input["session_id"].as_str().unwrap_or(""));
    let rec: Value = std::fs::read_to_string(state_dir().join(format!("{sid}.status.json")))
        .ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    let (ctx_warn, ctx_now) = (env_f("LDG_CTX_WARN", 70.0), env_f("LDG_CTX_HANDOFF", 85.0));
    let (rl_warn, rl_now) = (env_f("LDG_LIMIT_WARN", 80.0), env_f("LDG_LIMIT_HANDOFF", 90.0));
    let mut level = 0u8;
    let mut why = vec![];
    let ctx = rec["context_window"]["used_percentage"].as_f64().or_else(|| {
        let window = env_f("LDG_CONTEXT_WINDOW", 400_000.0);
        transcript_tokens(input["transcript_path"].as_str()?).map(|t| t * 100.0 / window)
    });
    if let Some(c) = ctx {
        if c >= ctx_now { level = 2; why.push(format!("context {c:.0}% used")); }
        else if c >= ctx_warn { level = level.max(1); why.push(format!("context {c:.0}% used")); }
    }
    for w in ["five_hour", "seven_day"] {
        if let Some(p) = rec["rate_limits"][w]["used_percentage"].as_f64() {
            let name = if w == "five_hour" { "5-hour usage limit" } else { "weekly usage limit" };
            if p >= rl_now { level = 2; why.push(format!("{name} {p:.0}% used")); }
            else if p >= rl_warn { level = level.max(1); why.push(format!("{name} {p:.0}% used")); }
        }
    }
    Pressure { level, why: why.join(", ") }
}

const PREPARE: &str = "Session budget is getting low. Make sure the work can continue without you: keep a \
handoff plan current (skill `handoff`: plan written in the ldg format, saved under .ldg/), so that you can \
launch it with the `handoff_start` tool at short notice. Keep working on the task meanwhile.";

const NOW: &str = "Session budget is nearly exhausted. Stop starting new work. Now: (1) write the handoff plan for \
ALL remaining work in the ldg plan format (skill `handoff`): context the worker needs, verify commands, small \
verifiable tasks; (2) launch it with the `handoff_start` MCP tool (it runs on the local model in an isolated \
worktree and survives this session); (3) tell the user the run id and that a later session resumes with \
`handoff_status`. Do this before anything else.";

pub fn guard() -> Result<()> {
    let input = read_stdin();
    let event = input["hook_event_name"].as_str().unwrap_or("UserPromptSubmit").to_string();
    let p = pressure(&input);
    if p.level == 0 {
        return Ok(());
    }
    // once per level per session (re-arms if a handoff run is started? no: a new level is needed)
    let sid = safe_id(input["session_id"].as_str().unwrap_or("nosession"));
    let mark = state_dir().join(format!("{sid}.guard"));
    let fired: u8 = std::fs::read_to_string(&mark).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    if fired >= p.level {
        return Ok(());
    }
    // a handoff already running for this repo satisfies the requirement
    if let Some(cwd) = input["cwd"].as_str() {
        if handoff::pending(Path::new(cwd)).iter().any(|(_, st, _)| st == "running") {
            return Ok(());
        }
    }
    let _ = std::fs::create_dir_all(state_dir());
    let _ = std::fs::write(&mark, p.level.to_string());
    let msg = format!("[ldg handoff guard: {}] {}", p.why, if p.level == 2 { NOW } else { PREPARE });
    let out = if event == "Stop" {
        if p.level == 2 && input["stop_hook_active"] != true {
            json!({"decision": "block", "reason": msg})
        } else {
            json!({"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": msg}})
        }
    } else {
        json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": msg}})
    };
    println!("{out}");
    Ok(())
}

pub fn session_start() -> Result<()> {
    let input = read_stdin();
    let cwd = input["cwd"].as_str().map(PathBuf::from).unwrap_or(std::env::current_dir()?);
    let p = handoff::pending(&cwd);
    let b = crate::batch::pending(&cwd);
    if p.is_empty() && b.is_empty() {
        return Ok(());
    }
    let mut msg = String::new();
    if !p.is_empty() {
        let list = p.iter().map(|(id, st, g)| format!("{id} ({st}): {g}")).collect::<Vec<_>>().join("; ");
        msg += &format!("[ldg] Local handoff runs in this repo await frontier review: {list}. Before other work, \
call the `handoff_status` tool (or run `ldg handoff status`) and follow its resume checklist (skill \
`resume-handoff`). If a run is still in progress, tell the user and ask whether to wait.");
    }
    if !b.is_empty() {
        let list = b.iter().map(|(id, st, c)| format!("{id} ({st}): {c}")).collect::<Vec<_>>().join("; ");
        msg += &format!("{}[ldg] Local task batches in this repo await review: {list}. Check them with `batch_status`, \
review and integrate passed tasks with `batch_merge`, then `batch_done`. Mention them to the user.",
                        if msg.is_empty() { "" } else { "\n" });
    }
    println!("{}", json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": msg}}));
    Ok(())
}

pub fn pre_compact() -> Result<()> {
    let input = read_stdin();
    let cwd = input["cwd"].as_str().map(PathBuf::from).unwrap_or(std::env::current_dir()?);
    let p = handoff::pending(&cwd);
    let mut s = String::from("Preserve in the summary: the current task's goal, decisions made, what is done and what \
remains, and the path of any handoff plan file under .ldg/ being written.");
    if !p.is_empty() {
        s += &format!(" Active/unreviewed local handoff runs (keep their ids): {}.",
                      p.iter().map(|(id, st, _)| format!("{id} {st}")).collect::<Vec<_>>().join(", "));
    }
    let b = crate::batch::pending(&cwd);
    if !b.is_empty() {
        s += &format!(" Unreviewed local task batches (keep their ids): {}.",
                      b.iter().map(|(id, st, c)| format!("{id} {st} {c}")).collect::<Vec<_>>().join(", "));
    }
    println!("{s}");
    Ok(())
}

// ------------------------------------------------------------------ installer
pub fn install(settings: &Path, exe: &Path, statusline: bool) -> Result<String> {
    let mut v: Value = if settings.exists() {
        serde_json::from_str(&std::fs::read_to_string(settings)?).with_context(|| format!("parsing {}", settings.display()))?
    } else {
        json!({})
    };
    if settings.exists() {
        std::fs::copy(settings, settings.with_extension("json.ldg-backup"))?;
    }
    let exe = exe.to_string_lossy();
    let entries: [(&str, Option<&str>, String, u64); 5] = [
        ("UserPromptSubmit", None, format!("{exe} hook guard"), 10),
        ("PostToolUse", None, format!("{exe} hook guard"), 10),
        ("Stop", None, format!("{exe} hook guard"), 10),
        ("SessionStart", None, format!("{exe} hook session-start"), 10),
        ("PreCompact", None, format!("{exe} hook pre-compact"), 10),
    ];
    let mut added = vec![];
    if !v["hooks"].is_object() { v["hooks"] = json!({}); }
    for (event, matcher, cmd, timeout) in entries {
        let list = v["hooks"][event].as_array().cloned().unwrap_or_default();
        let present = list.iter().any(|g| g["hooks"].as_array().into_iter().flatten()
            .any(|h| h["command"].as_str().is_some_and(|c| c.contains(" hook ") && c.contains("ldg"))));
        if present { continue; }
        let mut group = json!({"hooks": [{"type": "command", "command": cmd, "timeout": timeout}]});
        if let Some(m) = matcher { group["matcher"] = m.into(); }
        let mut list = list;
        list.push(group);
        v["hooks"][event] = Value::Array(list);
        added.push(event);
    }
    let mut msg = format!("hooks added: {}", if added.is_empty() { "none (already present)".into() } else { added.join(", ") });
    if statusline {
        let cur = v["statusLine"]["command"].as_str().map(String::from);
        match cur {
            Some(c) if c.contains("ldg") => msg += "; statusLine already ldg",
            Some(c) => {
                v["statusLine"] = json!({"type": "command", "command": format!("LDG_STATUSLINE_CHAIN={} {exe} statusline", shell_quote(&c))});
                msg += "; statusLine wrapped (your previous command still renders)";
            }
            None => {
                v["statusLine"] = json!({"type": "command", "command": format!("{exe} statusline")});
                msg += "; statusLine set";
            }
        }
    }
    if let Some(d) = settings.parent() { std::fs::create_dir_all(d)?; }
    std::fs::write(settings, serde_json::to_string_pretty(&v)? + "\n")?;
    Ok(format!("{msg}\nwritten {} (backup: .ldg-backup)", settings.display()))
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn shell_unquote(s: &str) -> Option<String> {
    let inner = s.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(inner.replace(r"'\''", "'"))
}

fn is_ldg_hook(h: &Value) -> bool {
    h["command"].as_str().is_some_and(|c| c.contains("ldg") && c.contains(" hook "))
}

/// Inverse of `install`: removes only ldg's hook entries and status line, keeping everything else. A wrapped
/// status line gets its previous command back. Backup: .ldg-uninstall-backup.
pub fn uninstall(settings: &Path) -> Result<String> {
    if !settings.exists() {
        return Ok(format!("{} does not exist: nothing to remove", settings.display()));
    }
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(settings)?)
        .with_context(|| format!("parsing {}", settings.display()))?;
    std::fs::copy(settings, settings.with_extension("json.ldg-uninstall-backup"))?;
    let mut removed = vec![];
    if let Some(hooks) = v["hooks"].as_object_mut() {
        for (event, list) in hooks.iter_mut() {
            let Some(groups) = list.as_array_mut() else { continue };
            let before = groups.len();
            for g in groups.iter_mut() {
                if let Some(hs) = g["hooks"].as_array_mut() {
                    hs.retain(|h| !is_ldg_hook(h));
                }
            }
            groups.retain(|g| g["hooks"].as_array().is_none_or(|hs| !hs.is_empty()));
            if groups.len() != before {
                removed.push(event.clone());
            }
        }
        hooks.retain(|_, list| list.as_array().is_none_or(|l| !l.is_empty()));
    }
    if v["hooks"].as_object().is_some_and(|h| h.is_empty()) {
        v.as_object_mut().map(|o| o.remove("hooks"));
    }
    let mut msg = format!("hooks removed: {}", if removed.is_empty() { "none".into() } else { removed.join(", ") });
    if let Some(c) = v["statusLine"]["command"].as_str().map(String::from) {
        if let Some(rest) = c.strip_prefix("LDG_STATUSLINE_CHAIN=") {
            // format!("LDG_STATUSLINE_CHAIN={quoted} {exe} statusline"): the quoted part ends at "' "
            let end = rest.rfind("' ").map(|i| i + 1);
            match end.and_then(|e| shell_unquote(&rest[..e])) {
                Some(prev) => {
                    v["statusLine"]["command"] = prev.into();
                    msg += "; statusLine restored to your previous command";
                }
                None => msg += "; statusLine left as is (could not parse the chained command)",
            }
        } else if c.contains("ldg") && c.trim_end().ends_with(" statusline") {
            v.as_object_mut().map(|o| o.remove("statusLine"));
            msg += "; statusLine removed";
        }
    }
    std::fs::write(settings, serde_json::to_string_pretty(&v)? + "\n")?;
    Ok(format!("{msg}\nwritten {} (backup: .ldg-uninstall-backup)", settings.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_reverses_install_and_keeps_user_entries() {
        let dir = std::env::temp_dir().join(format!("ldg-hooks-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        let orig = json!({"model": "x", "statusLine": {"type": "command", "command": "echo 'it''s'"},
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "my-stop"}]}]}});
        std::fs::write(&s, orig.to_string()).unwrap();
        install(&s, Path::new("/x/ldg"), true).unwrap();
        let mid: Value = serde_json::from_str(&std::fs::read_to_string(&s).unwrap()).unwrap();
        assert!(mid["hooks"]["PreCompact"].is_array());
        uninstall(&s).unwrap();
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&s).unwrap()).unwrap();
        assert_eq!(after, orig);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
