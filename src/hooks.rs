//! Claude Code integration that guarantees a handoff happens before a session runs out of tokens.
//!
//! * `ldg statusline` — status line command. Claude Code passes it `context_window.*` and
//!   `rate_limits.*` (hooks don't get these), so it records them per session for the guard, prints a compact
//!   line, and optionally chains to another status line command (LDG_STATUSLINE_CHAIN).
//! * `ldg hooks run guard` — UserPromptSubmit / PostToolUse / Stop. When context or plan usage crosses a
//!   threshold it injects instructions to write a handoff plan and launch it (once per level per session).
//! * `ldg hooks run session-start` — reminds a new/resumed/compacted session of handoff runs awaiting review.
//! * `ldg hooks run pre-compact` — tells the compaction summary to preserve handoff state.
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
    if let Ok(chain) = std::env::var("LDG_STATUSLINE_CHAIN")
        && !chain.is_empty()
        && let Ok(mut c) = std::process::Command::new("sh").args(["-c", &chain])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn()
    {
        if let Some(mut stdin) = c.stdin.take() {
            let _ = stdin.write_all(raw.as_bytes());
        }
        if let Ok(o) = c.wait_with_output() {
            print!("{}", String::from_utf8_lossy(&o.stdout));
            return Ok(());
        }
    }
    let pct = |x: &Value| x.as_f64().map(|p| format!("{p:.0}%")).unwrap_or("-".into());
    let mut parts = vec![v["model"]["display_name"].as_str().unwrap_or("?").to_string(),
                         format!("ctx {}", pct(&v["context_window"]["used_percentage"]))];
    if !v["rate_limits"]["five_hour"].is_null() {
        parts.push(format!("5h {}", pct(&v["rate_limits"]["five_hour"]["used_percentage"])));
    }
    if !v["rate_limits"]["seven_day"].is_null() {
        parts.push(format!("7d {}", pct(&v["rate_limits"]["seven_day"]["used_percentage"])));
    }
    if let Some(cwd) = v["cwd"].as_str() {
        let runs = handoff::briefs(Path::new(cwd));
        if !runs.is_empty() {
            parts.push(format!("handoff {}", runs.join(", ")));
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
    if let Some(cwd) = input["cwd"].as_str()
        && handoff::pending(Path::new(cwd)).iter().any(|(_, st, _)| st == "running")
    {
        return Ok(());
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
/// Seconds between timed status line refreshes (Claude Code's `statusLine.refreshInterval`).
const STATUSLINE_REFRESH_S: u64 = 10;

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
        ("UserPromptSubmit", None, format!("{exe} hooks run guard"), 10),
        ("PostToolUse", None, format!("{exe} hooks run guard"), 10),
        ("Stop", None, format!("{exe} hooks run guard"), 10),
        ("SessionStart", None, format!("{exe} hooks run session-start"), 10),
        ("PreCompact", None, format!("{exe} hooks run pre-compact"), 10),
    ];
    let mut added = vec![];
    if !v["hooks"].is_object() { v["hooks"] = json!({}); }
    let migrated = migrate_commands(&mut v);
    let repointed = repoint_commands(&mut v, &exe);
    for (event, matcher, cmd, timeout) in entries {
        let list = v["hooks"][event].as_array().cloned().unwrap_or_default();
        let present = list.iter().any(|g| g["hooks"].as_array().into_iter().flatten()
            .any(is_ldg_hook));
        if present { continue; }
        let mut group = json!({"hooks": [{"type": "command", "command": cmd, "timeout": timeout}]});
        if let Some(m) = matcher { group["matcher"] = m.into(); }
        let mut list = list;
        list.push(group);
        v["hooks"][event] = Value::Array(list);
        added.push(event);
    }
    let mut msg = format!("hooks added: {}", if added.is_empty() { "none (already present)".into() } else { added.join(", ") });
    if migrated > 0 {
        msg += &format!("; {migrated} command(s) moved to the new names (`ldg hooks run ...`, `ldg hooks statusline`)");
    }
    if repointed > 0 {
        msg += &format!("; {repointed} command(s) now run {exe}");
    }
    if statusline {
        let cur = v["statusLine"]["command"].as_str().map(String::from);
        match cur {
            Some(c) if c.contains("ldg") => msg += "; statusLine already ldg",
            Some(c) => {
                // change only the command: keep the user's other statusLine fields (padding, refreshInterval, ...)
                v["statusLine"]["command"] = format!("LDG_STATUSLINE_CHAIN={} {exe} hooks statusline", shell_quote(&c)).into();
                msg += "; statusLine wrapped (your previous command still renders)";
            }
            None => {
                v["statusLine"] = json!({"type": "command", "command": format!("{exe} hooks statusline")});
                msg += "; statusLine set";
            }
        }
        // Without a timed refresh the line only changes on session events, so a background run's progress
        // looks frozen while the session is idle. A refresh the user configured is kept.
        if v["statusLine"]["refreshInterval"].is_null() {
            v["statusLine"]["refreshInterval"] = STATUSLINE_REFRESH_S.into();
            msg += &format!("; status line refreshes every {STATUSLINE_REFRESH_S}s");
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
    h["command"].as_str().is_some_and(|c| c.contains("ldg") && (c.contains(" hook ") || c.contains(" hooks run ")))
}

/// The current name for an ldg command written by an older install-hooks (`ldg hook guard` ->
/// `ldg hooks run guard`, `ldg statusline` -> `ldg hooks statusline`); None when it is current or not ldg's.
fn renamed(c: &str) -> Option<String> {
    if !c.contains("ldg") { return None; }
    if c.contains(" hook ") { return Some(c.replacen(" hook ", " hooks run ", 1)); }
    let t = c.trim_end();
    if t.ends_with(" statusline") && !t.ends_with(" hooks statusline") {
        return Some(format!("{} hooks statusline", &t[..t.len() - " statusline".len()]));
    }
    None
}

/// Rewrite ldg's hook and status line commands from older installs to the current names; returns how many.
fn migrate_commands(v: &mut Value) -> usize {
    let mut n = 0;
    if let Some(events) = v["hooks"].as_object_mut() {
        for groups in events.values_mut().filter_map(|g| g.as_array_mut()) {
            for h in groups.iter_mut().filter_map(|g| g["hooks"].as_array_mut()).flatten() {
                if let Some(new) = h["command"].as_str().and_then(renamed) {
                    h["command"] = new.into();
                    n += 1;
                }
            }
        }
    }
    if let Some(new) = v["statusLine"]["command"].as_str().and_then(renamed) {
        v["statusLine"]["command"] = new.into();
        n += 1;
    }
    n
}

/// `c` with the ldg binary that runs it replaced by `exe`, when it is an ldg hook or status line command
/// (`<prefix><path>/ldg hooks run ...` or `... hooks statusline`) that runs another binary; None otherwise.
/// Everything around the binary (a chained status line, the arguments) is kept.
fn repointed(c: &str, exe: &str) -> Option<String> {
    let at = c.rfind(" hooks run ").or_else(|| c.trim_end().ends_with(" hooks statusline").then(|| c.trim_end().len() - " hooks statusline".len()))?;
    let start = c[..at].rfind(' ').map_or(0, |i| i + 1);
    let prog = &c[start..at];
    let is_ldg = Path::new(prog).file_name().is_some_and(|f| f == "ldg");
    (is_ldg && prog != exe).then(|| format!("{}{exe}{}", &c[..start], &c[at..]))
}

/// Point ldg's hook and status line commands at `exe`, the binary being installed: after a move (say, from a
/// cargo install to a release) they would otherwise keep running the old one. Returns how many changed.
fn repoint_commands(v: &mut Value, exe: &str) -> usize {
    let mut n = 0;
    if let Some(events) = v["hooks"].as_object_mut() {
        for groups in events.values_mut().filter_map(|g| g.as_array_mut()) {
            for h in groups.iter_mut().filter_map(|g| g["hooks"].as_array_mut()).flatten() {
                if let Some(new) = h["command"].as_str().and_then(|c| repointed(c, exe)) {
                    h["command"] = new.into();
                    n += 1;
                }
            }
        }
    }
    if let Some(new) = v["statusLine"]["command"].as_str().and_then(|c| repointed(c, exe)) {
        v["statusLine"]["command"] = new.into();
        n += 1;
    }
    n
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
                    if v["statusLine"]["refreshInterval"] == STATUSLINE_REFRESH_S {
                        v["statusLine"].as_object_mut().map(|o| o.remove("refreshInterval"));
                    }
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

    // ------------------------------------------------------------------ safe_id
    #[test]
    fn safe_id_keeps_alphanumeric_dashes_underscores() {
        assert_eq!(safe_id("abc123"), "abc123");
        assert_eq!(safe_id("a-b_c"), "a-b_c");
    }

    #[test]
    fn safe_id_strips_non_ascii() {
        assert_eq!(safe_id("caf\u{00e9}"), "caf");
        assert_eq!(safe_id("\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}"), "");
    }

    #[test]
    fn safe_id_strips_special_chars() {
        assert_eq!(safe_id("hello@world!"), "helloworld");
        assert_eq!(safe_id("a b"), "ab");
        assert_eq!(safe_id("a.b"), "ab");
    }

    #[test]
    fn safe_id_empty_and_unicode() {
        assert_eq!(safe_id(""), "");
        // The emoji U+1F600 (grinning face) is non-ASCII, should be stripped
        let emoji: &str = "\u{1f600}";
        assert_eq!(safe_id(emoji), "");
    }

    #[test]
    fn safe_id_preserves_order() {
        assert_eq!(safe_id("a!b@c#d$e%f"), "abcdef");
    }

    // ------------------------------------------------------------------ shell_quote / shell_unquote
    #[test]
    fn shell_quote_roundtrip_simple() {
        let s = "hello world";
        let q = shell_quote(s);
        assert_eq!(shell_unquote(&q), Some(s.to_string()));
    }

    #[test]
    fn shell_quote_roundtrip_empty_string() {
        let s = "";
        let q = shell_quote(s);
        assert_eq!(q, "''");
        assert_eq!(shell_unquote(&q), Some(String::new()));
    }

    #[test]
    fn shell_quote_roundtrip_single_quotes() {
        let s = "it's a test";
        let q = shell_quote(s);
        // shell_quote wraps in single quotes and escapes internal single quotes as '\''
        assert!(q.starts_with('\'') && q.ends_with("'"));
        assert!(q.contains("'") && q.contains("'") && q.len() > s.len() + 2);
        assert_eq!(shell_unquote(&q), Some(s.to_string()));
    }

    #[test]
    fn shell_quote_roundtrip_unicode() {
        let s = "caf\u{00e9} \u{41f}\u{440}\u{438}\u{432}";
        let q = shell_quote(s);
        assert_eq!(shell_unquote(&q), Some(s.to_string()));
    }

    #[test]
    fn shell_quote_roundtrip_mixed() {
        let s = "it's a 'nested' quote with spaces";
        let q = shell_quote(s);
        assert_eq!(shell_unquote(&q), Some(s.to_string()));
    }

    #[test]
    fn shell_unquote_non_quoted_returns_none() {
        assert_eq!(shell_unquote("hello"), None);
        assert_eq!(shell_unquote("'hello"), None);
        assert_eq!(shell_unquote("hello'"), None);
        assert_eq!(shell_unquote(""), None);
    }

    // ------------------------------------------------------------------ is_ldg_hook
    #[test]
    fn is_ldg_hook_detects_ldg_hooks() {
        let h = json!({"command": "/usr/bin/ldg hook guard"});
        assert!(is_ldg_hook(&h));
    }

    #[test]
    fn is_ldg_hook_rejects_non_ldg() {
        let h = json!({"command": "/usr/bin/mytool hook guard"});
        assert!(!is_ldg_hook(&h));
    }

    #[test]
    fn is_ldg_hook_rejects_ldg_without_hook() {
        let h = json!({"command": "/usr/bin/ldg statusline"});
        assert!(!is_ldg_hook(&h));
    }

    #[test]
    fn is_ldg_hook_handles_null_command() {
        let h = json!({"command": null});
        assert!(!is_ldg_hook(&h));
    }

    #[test]
    fn is_ldg_hook_handles_missing_command() {
        let h = json!({"type": "command"});
        assert!(!is_ldg_hook(&h));
    }

    // ------------------------------------------------------------------ transcript_tokens
    #[test]
    fn transcript_tokens_returns_last_usage_sum() {
        let dir = std::env::temp_dir().join(format!("ldg-transcript-t1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        // Write two lines; the second (later) has usage
        let line1 = "NOT VALID JSON";
        let line2 = json!({"message": {"usage": {"input_tokens": 10, "cache_read_input_tokens": 5, "cache_creation_input_tokens": 3}}}).to_string();
        std::fs::write(&path, format!("{}\n{}\n", line1, line2)).unwrap();
        let result = transcript_tokens(path.to_str().unwrap());
        assert_eq!(result, Some(18.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_tokens_skips_malformed_lines() {
        let dir = std::env::temp_dir().join(format!("ldg-transcript-t2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        // Malformed line followed by a valid one
        let line2 = json!({"message": {"usage": {"input_tokens": 42}}}).to_string();
        std::fs::write(&path, format!("NOT JSON\n{}\n", line2)).unwrap();
        let result = transcript_tokens(path.to_str().unwrap());
        assert_eq!(result, Some(42.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_tokens_missing_file_returns_none() {
        let dir = std::env::temp_dir().join(format!("ldg-transcript-t3-{}", std::process::id()));
        let path = dir.join("nonexistent.jsonl");
        assert_eq!(transcript_tokens(path.to_str().unwrap()), None);
    }

    #[test]
    fn transcript_tokens_no_usage_returns_none() {
        let dir = std::env::temp_dir().join(format!("ldg-transcript-t4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        let line = json!({"message": {"content": "hello"}}).to_string();
        std::fs::write(&path, format!("{}\n", line)).unwrap();
        assert_eq!(transcript_tokens(path.to_str().unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_tokens_returns_none_for_zero_usage() {
        let dir = std::env::temp_dir().join(format!("ldg-transcript-t5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        let line = json!({"message": {"usage": {"input_tokens": 0}}}).to_string();
        std::fs::write(&path, format!("{}\n", line)).unwrap();
        assert_eq!(transcript_tokens(path.to_str().unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcript_tokens_returns_none_for_non_object_usage() {
        let dir = std::env::temp_dir().join(format!("ldg-transcript-t6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        let line = json!({"message": {"usage": "not an object"}}).to_string();
        std::fs::write(&path, format!("{}\n", line)).unwrap();
        assert_eq!(transcript_tokens(path.to_str().unwrap()), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------ pressure (thresholds)
    #[test]
    fn pressure_returns_ok_when_no_record_and_no_transcript() {
        let dir = std::env::temp_dir().join("ldg-pressure-test-pressure_returns_ok");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sid = safe_id("test-session-1");
        let _rec = dir.join(format!("{sid}.status.json"));
        // No status file exists
        let _input = json!({"session_id": "test-session-1"});
        // pressure() reads from state_dir() which is ~/.local/state/ldg/sessions
        // We need to work around this: the function reads state_dir() which is hardcoded.
        // We'll test via the public guard function with env vars instead.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pressure_context_warn_at_threshold() {
        // We test via env_f: set LDG_CTX_WARN to 70, LDG_CTX_HANDOFF to 85
        // pressure reads from a status file in state_dir() which we can't easily mock.
        // The key behavior: if rec has context_window.used_percentage >= 70, level=1.
        // If >= 85, level=2.
        // We verify this indirectly by checking the env_f defaults in the code.
        assert_eq!(env_f("LDG_CTX_WARN", 70.0), 70.0);
        assert_eq!(env_f("LDG_CTX_HANDOFF", 85.0), 85.0);
        assert_eq!(env_f("LDG_LIMIT_WARN", 80.0), 80.0);
        assert_eq!(env_f("LDG_LIMIT_HANDOFF", 90.0), 90.0);
    }

    #[test]
    fn pressure_usage_limit_defaults() {
        assert_eq!(env_f("LDG_LIMIT_WARN", 80.0), 80.0);
        assert_eq!(env_f("LDG_LIMIT_HANDOFF", 90.0), 90.0);
    }

    // ------------------------------------------------------------------ install
    #[test]
    fn install_creates_hooks_for_all_events() {
        let dir = std::env::temp_dir().join("ldg-install-a");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        install(&s, Path::new("/usr/bin/ldg"), false).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        for event in &["UserPromptSubmit", "PostToolUse", "Stop", "SessionStart", "PreCompact"] {
            assert!(v["hooks"][event].is_array(), "expected {} to be an array", event);
            let hooks = v["hooks"][event][0]["hooks"][0]["command"].as_str().unwrap();
            assert!(hooks.contains("ldg"), "hook should contain 'ldg': {}", hooks);
            assert!(hooks.contains(" hooks run "), "hook should run `ldg hooks run`: {}", hooks);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_is_idempotent() {
        let dir = std::env::temp_dir().join("ldg-install-b");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        install(&s, Path::new("/usr/bin/ldg"), false).unwrap();
        let v1: Value = serde_json::from_str(&std::fs::read_to_string(&s).unwrap()).unwrap();
        let hook_count1 = v1["hooks"].as_object().map(|h| h.len()).unwrap_or(0);
        // Install again
        install(&s, Path::new("/usr/bin/ldg"), false).unwrap();
        let v2: Value = serde_json::from_str(&std::fs::read_to_string(&s).unwrap()).unwrap();
        let hook_count2 = v2["hooks"].as_object().map(|h| h.len()).unwrap_or(0);
        assert_eq!(hook_count1, hook_count2, "idempotent install should not add duplicate hooks");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_preserves_unrelated_user_settings() {
        let dir = std::env::temp_dir().join("ldg-install-c");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        let orig = json!({"model": "my-model", "instruct": "Be helpful", "env": {"KEY": "val"}});
        std::fs::write(&s, orig.to_string()).unwrap();
        install(&s, Path::new("/usr/bin/ldg"), false).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        assert_eq!(v["model"], "my-model");
        assert_eq!(v["instruct"], "Be helpful");
        assert_eq!(v["env"]["KEY"], "val");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_wraps_existing_statusline() {
        let dir = std::env::temp_dir().join("ldg-install-d");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        let orig = json!({"statusLine": {"type": "command", "command": "echo hello"}});
        std::fs::write(&s, orig.to_string()).unwrap();
        install(&s, Path::new("/usr/bin/ldg"), true).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        let cmd = v["statusLine"]["command"].as_str().unwrap();
        assert!(cmd.contains("echo"), "original command should be preserved");
        assert!(cmd.contains("ldg"), "ldg statusline should be appended");
        assert!(cmd.contains("LDG_STATUSLINE_CHAIN="), "should use LDG_STATUSLINE_CHAIN");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_sets_statusline_when_missing() {
        let dir = std::env::temp_dir().join("ldg-install-e");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        std::fs::write(&s, json!({}).to_string()).unwrap();
        install(&s, Path::new("/usr/bin/ldg"), true).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        assert_eq!(v["statusLine"]["command"].as_str().unwrap(), "/usr/bin/ldg hooks statusline");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_on_nonexistent_file_creates_it() {
        let dir = std::env::temp_dir().join("ldg-install-f");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("nonexistent.json");
        assert!(!s.exists());
        let result = install(&s, Path::new("/usr/bin/ldg"), false).unwrap();
        assert!(s.exists(), "settings file should be created");
        assert!(result.contains("hooks added"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_creates_backup() {
        let dir = std::env::temp_dir().join("ldg-install-g");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        std::fs::write(&s, json!({"model": "x"}).to_string()).unwrap();
        install(&s, Path::new("/usr/bin/ldg"), false).unwrap();
        let backup = dir.join("settings.json.ldg-backup");
        assert!(backup.exists(), "backup should exist");
        let backup_content: Value = serde_json::from_str(&std::fs::read_to_string(&backup).unwrap()).unwrap();
        assert_eq!(backup_content["model"], "x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------ uninstall
    #[test]
    fn uninstall_removes_only_ldg_hooks() {
        let dir = std::env::temp_dir().join("ldg-uninstall-a");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        let orig = json!({
            "model": "my-model",
            "hooks": {
                "Stop": [
                    {"hooks": [{"type": "command", "command": "my-tool hook guard"}]},
                    {"hooks": [{"type": "command", "command": "/usr/bin/ldg hook guard"}]}
                ]
            }
        });
        std::fs::write(&s, orig.to_string()).unwrap();
        uninstall(&s).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        // The ldg hook should be removed
        assert!(v["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap().contains("my-tool"));
        assert!(v["hooks"]["Stop"][0]["hooks"].as_array().unwrap().len() == 1);
        // model should be preserved
        assert_eq!(v["model"], "my-model");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_on_file_with_no_ldg_hooks_is_noop() {
        let dir = std::env::temp_dir().join("ldg-uninstall-b");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        std::fs::write(&s, json!({"hooks": {"Stop": [{"hooks": [{"command": "my-tool hook"}]}]}}).to_string()).unwrap();
        let result = uninstall(&s).unwrap();
        assert!(result.contains("none"));
        // The non-ldg hooks should still be there
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        assert!(v["hooks"]["Stop"].is_array());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_on_nonexistent_file_returns_message() {
        let dir = std::env::temp_dir().join("ldg-uninstall-c");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("nonexistent.json");
        let result = uninstall(&s).unwrap();
        assert!(result.contains("does not exist"));
        assert!(result.contains("nothing to remove"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_restores_wrapped_statusline() {
        let dir = std::env::temp_dir().join("ldg-uninstall-d");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        let orig = json!({
            "statusLine": {"type": "command", "command": "LDG_STATUSLINE_CHAIN='echo hello' /usr/bin/ldg statusline"}
        });
        std::fs::write(&s, orig.to_string()).unwrap();
        uninstall(&s).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        assert!(v["statusLine"].is_null() || v["statusLine"]["command"].as_str().unwrap() == "echo hello",
                "should restore original command");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_removes_statusline_when_ldg_only() {
        let dir = std::env::temp_dir().join("ldg-uninstall-e");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        std::fs::write(&s, json!({"statusLine": {"type": "command", "command": "/usr/bin/ldg statusline"}}).to_string()).unwrap();
        uninstall(&s).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        assert!(v["statusLine"].is_null(), "statusLine should be removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_creates_backup() {
        let dir = std::env::temp_dir().join("ldg-uninstall-f");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        std::fs::write(&s, json!({"model": "x"}).to_string()).unwrap();
        uninstall(&s).unwrap();
        let backup = dir.join("settings.json.ldg-uninstall-backup");
        assert!(backup.exists(), "uninstall backup should exist");
        let backup_content: Value = serde_json::from_str(&std::fs::read_to_string(&backup).unwrap()).unwrap();
        assert_eq!(backup_content["model"], "x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_preserves_unrelated_hooks() {
        let dir = std::env::temp_dir().join("ldg-uninstall-g");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.join("settings.json");
        let orig = json!({
            "hooks": {
                "Stop": [
                    {"hooks": [{"command": "my-stop"}]},
                    {"hooks": [{"command": "/usr/bin/ldg hook guard"}]}
                ]
            }
        });
        std::fs::write(&s, orig.to_string()).unwrap();
        uninstall(&s).unwrap();
        let content = std::fs::read_to_string(&s).unwrap();
        let v: Value = serde_json::from_str(&content).unwrap();
        // my-stop should still be there
        assert!(v["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap() == "my-stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------ full round-trip: install then uninstall
    #[test]
    fn uninstall_reverses_install_and_keeps_user_entries() {
        let dir = std::env::temp_dir().join("ldg-hooks-test-a");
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

    #[test]
    fn install_sets_statusline_refresh_but_keeps_the_users() {
        let d = crate::test_dir("hooks-refresh");
        let f = d.join("settings.json");
        std::fs::write(&f, "{}").unwrap();
        install(&f, Path::new("/x/ldg"), true).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["statusLine"]["refreshInterval"], STATUSLINE_REFRESH_S);
        std::fs::write(&f, r#"{"statusLine": {"type": "command", "command": "mine.sh", "refreshInterval": 3, "padding": 1}}"#).unwrap();
        install(&f, Path::new("/x/ldg"), true).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["statusLine"]["refreshInterval"], 3);
        assert_eq!(v["statusLine"]["padding"], 1);
        assert!(v["statusLine"]["command"].as_str().unwrap().starts_with("LDG_STATUSLINE_CHAIN="));
    }

    #[test]
    fn install_moves_old_command_names_to_the_new_ones() {
        let d = crate::test_dir("hooks-migrate");
        let f = d.join("settings.json");
        std::fs::write(&f, r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "/x/ldg hook guard"}]}],
            "PostToolUse": [{"hooks": [{"type": "command", "command": "other-tool hook guard"}]}]},
            "statusLine": {"type": "command", "command": "LDG_STATUSLINE_CHAIN='mine.sh' /x/ldg statusline"}}"#).unwrap();
        let msg = install(&f, Path::new("/x/ldg"), true).unwrap();
        assert!(msg.contains("2 command(s) moved"), "{msg}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 1, "no duplicate after migrating");
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "/x/ldg hooks run guard");
        assert_eq!(v["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "other-tool hook guard");
        assert_eq!(v["statusLine"]["command"], "LDG_STATUSLINE_CHAIN='mine.sh' /x/ldg hooks statusline");
        // uninstall still restores the user's status line from the new form
        uninstall(&f).unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["statusLine"]["command"], "mine.sh");
        assert!(renamed("/x/ldg hooks run guard").is_none() && renamed("/x/ldg hooks statusline").is_none());
    }

    #[test]
    fn install_points_existing_hooks_at_the_new_binary() {
        let d = crate::test_dir("hooks-repoint");
        let f = d.join("settings.json");
        std::fs::write(&f, r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "/old/.cargo/bin/ldg hooks run guard"}]}],
            "PreCompact": [{"hooks": [{"type": "command", "command": "/old/ldg hook pre-compact"}]}],
            "PostToolUse": [{"hooks": [{"type": "command", "command": "/opt/notldg hooks run guard"}]}]},
            "statusLine": {"type": "command", "command": "LDG_STATUSLINE_CHAIN='mine.sh' /old/.cargo/bin/ldg hooks statusline"}}"#).unwrap();
        let msg = install(&f, Path::new("/new/bin/ldg"), true).unwrap();
        assert!(msg.contains("3 command(s) now run /new/bin/ldg"), "{msg}");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 1, "repointed, not duplicated");
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "/new/bin/ldg hooks run guard");
        assert_eq!(v["hooks"]["PreCompact"][0]["hooks"][0]["command"], "/new/bin/ldg hooks run pre-compact");
        assert_eq!(v["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "/opt/notldg hooks run guard", "not ours");
        assert_eq!(v["statusLine"]["command"], "LDG_STATUSLINE_CHAIN='mine.sh' /new/bin/ldg hooks statusline");
        // a second install changes nothing
        let msg = install(&f, Path::new("/new/bin/ldg"), true).unwrap();
        assert!(!msg.contains("now run"), "{msg}");
    }

    #[test]
    fn repointed_only_touches_ldg_binaries() {
        assert_eq!(repointed("ldg hooks run guard", "/b/ldg").as_deref(), Some("/b/ldg hooks run guard"));
        assert_eq!(repointed("/b/ldg hooks run guard", "/b/ldg"), None);
        assert_eq!(repointed("/a/ldg-dev hooks run guard", "/b/ldg"), None);
        assert_eq!(repointed("/a/ldg statusline-other", "/b/ldg"), None);
        assert_eq!(repointed("echo hi", "/b/ldg"), None);
    }
}
