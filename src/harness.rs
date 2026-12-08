//! Alternative worker harnesses for `local_task`: pi, opencode, qwen-code and Codex, alongside the default
//! Claude Code (`claude --bare -p`, see delegate.rs).
//!
//! Every non-Claude harness runs under an OS sandbox: pi and opencode have none of their own, and comparisons
//! need identical confinement. The sandbox allows:
//! * writes only to the task directory (edit mode) and the harness's private home
//!   `~/.local/state/ldg/hhome/<harness>` (its config, caches and TMPDIR);
//! * no reads of credential stores (~/.ssh, ~/.aws, keychains, ...);
//! * a clean environment: nothing from the parent except PATH/locale/user, so no API keys leak.
//!
//! macOS: Seatbelt (`/usr/bin/sandbox-exec -p <profile>`) denies all writes except cwd/home/extra dirs and all
//! reads of the secret stores, and allows network only to localhost (Ollama). Outbound is matched on the *remote*
//! address only, because `(allow network* (local ip "localhost:*"))` with the mDNSResponder socket lets ordinary
//! outbound connections through. The harness's own sandbox is off (Seatbelt profiles cannot nest).
//!
//! Linux: bubblewrap (`bwrap`) makes root read-only (`--ro-bind / /`), with `/dev`, a private `/tmp`,
//! cwd (edit mode) and the home/extra writable dirs bound writable, and each secret dir hidden with `--tmpfs`.
//! The worker runs in its own PID namespace, so `/proc` shows only the sandbox's processes. Network is
//! *not* isolated (workers reach Ollama on localhost; isolating it needs a proxy).
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::Config;

pub const HARNESSES: &[&str] = &["claude", "pi", "opencode", "qwen", "codex"];

/// Validate a harness spec `name[+option...]` (options are handled in delegate::task_run).
pub const OPTIONS: &[&str] = &["think-off", "out32k", "proxy", "guards"];

/// Loaded into every pi run: a default bash timeout and a turn limit.
const PI_EXTENSION: &str = include_str!("assets/pi-ldg.ts");

pub fn valid_spec(spec: &str) -> bool {
    let mut p = spec.split('+');
    let h = p.next().unwrap_or("");
    HARNESSES.contains(&h) && p.all(|o| OPTIONS.contains(&o) && (o != "guards" || h == "pi"))
}

pub struct Spec<'a> {
    pub model: &'a str,
    pub prompt: &'a str,
    pub guidance: &'a str,
    pub cwd: &'a Path,
    pub edit: bool,
    /// read mode: allow a shell anyway (the caller listed allow_commands; cwd stays read-only)
    pub shell: bool,
    pub max_turns: u64,
    /// pi only: load little-coder's guard extensions (see GUARD_EXTENSIONS)
    pub guards: bool,
    /// pi only: switch thinking off natively (`--thinking off` → `reasoning_effort: "none"`), no proxy needed
    pub think_off: bool,
    /// tooling the caller provides (crate::tools)
    pub tools: &'a crate::tools::Tools,
}

/// Result-oriented guards from the `pi-little-coder` package (`scripts/setup-harnesses.sh --guards`):
/// repair malformed tool calls, catch empty/looping output, read-before-edit, no whole-file overwrites,
/// and a client-side thinking cap (Ollama ignores thinking budgets). No network or process spawning.
pub const GUARD_EXTENSIONS: &[&str] = &["output-parser", "quality-monitor", "read-guard-edit", "write-guard",
                                       "thinking-budget"];

fn guards_dir() -> PathBuf {
    state_dir().join("harnesses/pkgs/plc/package/extensions")
}

#[derive(Debug, Default)]
pub struct Parsed {
    pub result: String,
    pub status: String,
    pub turns: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
}

fn state_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg")
}

/// Where `scripts/setup-harnesses.sh` installs qwen-code and codex (private npm prefix).
fn private_bin() -> PathBuf {
    state_dir().join("harnesses/node_modules/.bin")
}

/// pi is installed and has rg/fd for its grep/find tools (it can't download them offline in the sandbox).
pub fn pi_ready() -> bool {
    let bin = state_dir().join("hhome/pi/.pi/agent/bin");
    find_bin("pi").is_some() && bin.join("rg").is_file() && bin.join("fd").is_file()
}

pub fn find_bin(name: &str) -> Option<PathBuf> {
    let p = private_bin().join(name);
    if p.is_file() {
        return Some(p);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

fn sbpl_str(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"")
}

/// The Seatbelt profile shared by all non-Claude harnesses.
/// macOS frameworks some tools use (e.g. ImageIO behind `sips`) write scratch files in the per-user system
/// temp dir, which TMPDIR does not redirect. Allow only its top level: subdirectories hold other apps' state.
fn user_tmp_rule() -> String {
    let Some(t) = crate::platform::user_tmp_dir() else { return String::new(); };
    let real = std::fs::canonicalize(&t).map(|p| p.to_string_lossy().into_owned()).unwrap_or(t.to_string_lossy().into_owned());
    let rx: String = real.chars().map(|c| if c.is_ascii_alphanumeric() || c == '/' { c.to_string() } else { format!("\\{c}") }).collect();
    format!("\n  (regex #\"^{rx}/[^/]+$\")")
}

pub fn profile(cwd: &Path, home: &Path, edit: bool, writable: &[PathBuf]) -> String {
    let real_home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let secrets = secret_paths(&real_home);
    let mut deny_read = String::new();
    for p in &secrets {
        deny_read += &format!("  (subpath \"{}\")\n", sbpl_str(p));
    }
    format!(
        r#"(version 1)
(allow default)
(deny file-read*
{deny_read})
(deny file-write*)
(allow file-write*
  {cwd_rule}
  (subpath "{home}"){extra}
  (literal "/dev/null") (literal "/dev/zero") (literal "/dev/dtracehelper")
  (regex #"^/dev/tty") (regex #"^/dev/fd/"){user_tmp})
(deny network*)
(allow network-outbound (remote ip "localhost:*"))
(allow network-bind network-inbound (local ip "localhost:*"))
"#,
        cwd_rule = if edit { format!("(subpath \"{}\")", sbpl_str(cwd)) } else { String::new() },
        home = sbpl_str(home),
        extra = writable.iter().map(|p| format!("\n  (subpath \"{}\")", sbpl_str(&std::fs::canonicalize(p).unwrap_or(p.clone()))))
            .collect::<String>(),
        user_tmp = user_tmp_rule(),
    )
}

/// Credential-store paths the sandbox keeps unreadable, joined onto `home`. Shared by the Seatbelt profile
/// (deny-read) and the bubblewrap args (`--tmpfs`), so both platforms hide the same stores.
fn secret_paths(home: &Path) -> Vec<PathBuf> {
    [".ssh", ".aws", ".gnupg", ".config/gh", ".netrc", ".docker", ".kube", "Library/Keychains",
     ".claude", ".claude.json", ".cargo/credentials", ".cargo/credentials.toml", ".codex", ".pi", ".qwen", ".config/opencode", ".local/share/opencode"]
        .into_iter().map(|s| home.join(s)).collect()
}

/// The system temp dir, canonicalized (`/tmp` on Linux, `/private/tmp` on macOS).
fn system_tmp_dir() -> PathBuf {
    std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
}

/// A directory that, bound into the sandbox, would replace the private `/tmp` tmpfs with the
/// host's `/tmp` — and so must never be bound. Only the temp dir itself does that: a worktree
/// *under* /tmp is fine, since only its own subdirectory is bound and the rest of /tmp stays
/// the tmpfs (verified live: cwd `/tmp/myproj` sees only `myproj` in `/tmp`). `cwd` is only
/// bound in edit mode, so it only counts there; `home` and `writable` dirs are always bound.
/// Returns the offending path, if any.
fn clobbers_private_tmp(cwd: &Path, home: &Path, edit: bool, writable: &[PathBuf]) -> Option<PathBuf> {
    let tmp = system_tmp_dir();
    let is_tmp = |p: &Path| {
        let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        real == tmp || real == Path::new("/tmp")
    };
    if edit && is_tmp(cwd) {
        return Some(cwd.to_path_buf());
    }
    if is_tmp(home) {
        return Some(home.to_path_buf());
    }
    writable.iter().find(|p| is_tmp(p)).cloned()
}

/// Fail closed when a bound dir would replace the sandbox's private /tmp (see
/// `clobbers_private_tmp`): there is no mount arrangement that both lets the worker read/write
/// its worktree (/tmp) and keeps the rest of /tmp private, so the task must run from a
/// subdirectory (or anywhere else) instead. A cwd under /tmp is fine.
fn ensure_private_tmp(cwd: &Path, home: &Path, edit: bool, writable: &[PathBuf]) -> Result<()> {
    if let Some(p) = clobbers_private_tmp(cwd, home, edit, writable) {
        anyhow::bail!("{} is the system temp dir itself: binding it into the sandbox would replace \
                       the private /tmp with the host's /tmp, so the worker could read every other \
                       process's temp files. Run the task from a subdirectory of /tmp (or anywhere \
                       else) instead.", p.display());
    }
    Ok(())
}

/// Bubblewrap argv (ending in `--`, so the wrapped command follows) confining a Linux worker:
/// root read-only, with `/dev`, `/proc` and a private `/tmp`, cwd (edit mode only), the private home and
/// every extra writable dir bound writable, and each secret dir hidden (`--tmpfs`). The worker gets its
/// own PID namespace (`--unshare-pid`), so `/proc` shows only the sandbox's processes: without it a
/// worker could read other processes' environment (including ldg's) from `/proc/*/environ`, bypassing
/// the env-clearing. Network is shared, not isolated: workers reach Ollama on localhost, and a new
/// network namespace would make the host's localhost unreachable (its loopback is a different
/// interface), cutting the worker off from the model. Real network isolation needs a bridge that
/// forwards the model traffic into the namespace (a Unix-socket bridge into the sandbox); that is
/// deliberately not attempted here.
///
/// The caller must check `clobbers_private_tmp` first: a `--bind` of `/tmp` itself (cwd in edit mode,
/// the private home, or a writable dir) would mount the host's `/tmp` over the private tmpfs here,
/// since mounts apply in order. A cwd *under* /tmp is fine — only that subdirectory is bound.
pub fn bwrap_args(cwd: &Path, home: &Path, edit: bool, writable: &[PathBuf], secrets: &[PathBuf]) -> Vec<String> {
    let mut v = vec![
        "--ro-bind".into(), "/".into(), "/".into(),
        "--dev".into(), "/dev".into(),
        "--unshare-pid".into(),
        "--proc".into(), "/proc".into(),
        "--tmpfs".into(), "/tmp".into(),
        "--die-with-parent".into(),
    ];
    if edit {
        v.extend(["--bind".into(), cwd.to_string_lossy().into_owned(), cwd.to_string_lossy().into_owned()]);
    }
    v.extend(["--bind".into(), home.to_string_lossy().into_owned(), home.to_string_lossy().into_owned()]);
    for p in writable {
        let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        v.extend(["--bind".into(), real.to_string_lossy().into_owned(), real.to_string_lossy().into_owned()]);
    }
    for s in secrets {
        // a directory is hidden under an empty tmpfs; a file (.netrc, .claude.json) under /dev/null
        if s.is_file() {
            v.extend(["--ro-bind".into(), "/dev/null".into(), s.to_string_lossy().into_owned()]);
        } else {
            v.extend(["--tmpfs".into(), s.to_string_lossy().into_owned()]);
        }
    }
    v.push("--".into());
    v
}

/// Whether `bwrap` is on PATH (a pure lookup, so no spawn in the platform choice).
fn bwrap_available() -> bool {
    let path = match std::env::var_os("PATH") { Some(p) => p, None => return false };
    std::env::split_paths(&path).any(|d| d.join("bwrap").is_file())
}

/// The probe argv that verifies the OS sandbox works. Pure: the same vector on every platform,
/// unit-testable without spawning.
/// macOS: `/usr/bin/sandbox-exec -p '(version 1)(allow default)' /usr/bin/true`
/// Linux: `bwrap --ro-bind / / true` (meaningful only when bwrap is available)
pub fn sandbox_probe_argv() -> Vec<String> {
    if cfg!(target_os = "macos") {
        vec![
            "/usr/bin/sandbox-exec".into(),
            "-p".into(),
            "(version 1)(allow default)".into(),
            "/usr/bin/true".into(),
        ]
    } else {
        vec![
            "bwrap".into(),
            "--unshare-pid".into(),
            "--ro-bind".into(),
            "/".into(),
            "/".into(),
            "true".into(),
        ]
    }
}

/// Run the sandbox probe once per process, caching the result. `Ok(())` on success, `Err` with a
/// message including the probe's stderr. Never run in tests (they call `sandbox_probe_argv` directly).
/// Called for every sandboxed worker, including the Claude path (delegate.rs), so a broken or missing
/// sandbox fails the task before any worker starts instead of running unsandboxed.
pub(crate) fn check_sandbox() -> Result<()> {
    static PROBE: std::sync::OnceLock<Result<(), anyhow::Error>> = std::sync::OnceLock::new();
    let cached = PROBE.get_or_init(|| {
        let argv = sandbox_probe_argv();
        let prog = argv[0].clone();
        let rest = &argv[1..];
        let out = Command::new(&prog).args(rest).output();
        match out {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
                let info = if !stderr.is_empty() { stderr } else { stdout };
                Err(anyhow::anyhow!("the OS sandbox is not available: {info}; no worker was started"))
            }
            Err(e) => Err(anyhow::anyhow!(
                "the OS sandbox is not available: {e}; no worker was started")),
        }
    });
    match cached {
        Ok(()) => Ok(()),
        Err(e) => Err(anyhow::anyhow!("{e}")),
    }
}

/// Whether Ollama reports the "vision" capability for `model`.
pub fn model_has_vision(cfg: &Config, model: &str) -> bool {
    crate::ollama::Ollama::new(&cfg.ollama, std::time::Duration::from_secs(10))
        .post("/api/show", &json!({"model": model})).ok()
        .is_some_and(|v| v["capabilities"].as_array().is_some_and(|c| c.iter().any(|x| x == "vision")))
}

/// Build the sandboxed command for `harness`. Returns the command plus the private home, for parsing
/// side files such as codex's last-message file.
pub fn command(cfg: &Config, harness: &str, s: &Spec) -> Result<(Command, PathBuf)> {
    let home = state_dir().join("hhome").join(harness);
    let tmp = home.join("tmp");
    std::fs::create_dir_all(&tmp)?;
    let home = home.canonicalize()?;
    let tmp = tmp.canonicalize()?;
    let v1 = format!("{}/v1", cfg.ollama);
    // Harnesses without a system-prompt flag get the guidance prepended to the task.
    let with_guidance = format!("{}\n\n{}", s.guidance.trim(), s.prompt);

    let (bin, args): (PathBuf, Vec<String>) = match harness {
        "pi" => {
            anyhow::ensure!(pi_ready(), "pi or its rg/fd tools are missing: run scripts/setup-harnesses.sh");
            let dir = home.join(".pi/agent");
            std::fs::create_dir_all(&dir)?;
            // Vision models get images: pi's read tool attaches png/jpg/gif/webp/bmp only if the model lists "image"
            let input = if model_has_vision(cfg, s.model) { json!(["text", "image"]) } else { json!(["text"]) };
            std::fs::write(dir.join("models.json"), serde_json::to_string_pretty(&json!({"providers": {"ollama": {
                "api": "openai-completions", "apiKey": "ollama", "baseUrl": v1,
                // With guards or think-off, pi must be able to switch thinking off (thinking-budget does it on
                // overrun), so reasoning effort is sent; otherwise the model's default applies, as in other harnesses.
                "compat": {"supportsDeveloperRole": false, "supportsReasoningEffort": s.guards || s.think_off,
                           // Ollama ignores max_completion_tokens (pi's default): without this pi runs uncapped.
                           "maxTokensField": "max_tokens"},
                "models": [{"id": s.model, "input": input, "contextWindow": 131072, "maxTokens": cfg.max_output,
                            "reasoning": s.guards || s.think_off,
                            "thinkingLevelMap": {"off": "none"}}]}}}))?)?;
            std::fs::write(dir.join("settings.json"), r#"{"quietStartup": true}"#)?;
            let mut a: Vec<String> = ["-p", "--mode", "json", "--no-session", "--no-extensions", "--no-skills",
                "--no-prompt-templates", "--no-context-files", "--no-themes", "--offline", "--provider", "ollama"]
                .iter().map(|x| x.to_string()).collect();
            a.extend(["--model".into(), s.model.into(), "--append-system-prompt".into(), s.guidance.into()]);
            if !s.edit {
                a.extend(["--tools".into(), if s.shell { "read,grep,find,ls,bash" } else { "read,grep,find,ls" }.into()]);
            }
            if s.guards {
                let d = guards_dir();
                anyhow::ensure!(d.is_dir(), "pi guards not installed: scripts/setup-harnesses.sh --guards");
                for e in GUARD_EXTENSIONS {
                    a.extend(["-e".into(), d.join(e).join("index.ts").to_string_lossy().into()]);
                }
                a.extend(["--thinking".into(), "medium".into()]);
            } else if s.think_off {
                a.extend(["--thinking".into(), "off".into()]);
            }
            // ldg's own extension: bash timeout and a turn limit (src/assets/pi-ldg.ts)
            let ext = dir.join("ldg-ext.ts");
            std::fs::write(&ext, PI_EXTENSION)?;
            a.extend(["-e".into(), ext.to_string_lossy().into()]);
            a.push(s.prompt.into());
            (find_bin("pi").context("pi not found (npm i -g @earendil-works/pi-coding-agent)")?, a)
        }
        "opencode" => {
            let conf = home.join("opencode.json");
            std::fs::write(&conf, serde_json::to_string_pretty(&json!({
                "$schema": "https://opencode.ai/config.json",
                "autoupdate": false, "share": "disabled",
                "provider": {"ollama": {"npm": "@ai-sdk/openai-compatible", "name": "Ollama",
                    "options": {"baseURL": v1},
                    "models": {s.model: {"name": s.model, "limit": {"context": 131072, "output": cfg.max_output}}}}},
                "permission": {"edit": if s.edit { "allow" } else { "deny" }, "bash": "allow", "webfetch": "deny"},
            }))?)?;
            let mut a: Vec<String> = vec!["run".into(), "--format".into(), "json".into(), "--pure".into(),
                "--auto".into(), "-m".into(), format!("ollama/{}", s.model), "--dir".into(),
                s.cwd.to_string_lossy().into()];
            if !s.edit {
                a.extend(["--agent".into(), "plan".into()]);
            }
            a.push(with_guidance);
            (find_bin("opencode").or_else(|| {
                let p = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".opencode/bin/opencode");
                p.is_file().then_some(p)
            }).context("opencode not found")?, a)
        }
        "qwen" => {
            let dir = home.join(".qwen");
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&json!({
                "security": {"auth": {"selectedType": "openai"}},
                "privacy": {"usageStatisticsEnabled": false},
                "general": {"disableAutoUpdate": true, "disableUpdateNag": true},
                "telemetry": {"enabled": false},
            }))?)?;
            let a = vec!["--approval-mode".into(), if s.edit { "yolo" } else { "plan" }.into(),
                         "--output-format".into(), "json".into(), "--model".into(), s.model.into(),
                         "--openai-base-url".into(), v1.clone(), "--openai-api-key".into(), "ollama".into(),
                         "--max-session-turns".into(), s.max_turns.to_string(), with_guidance];
            (find_bin("qwen").context("qwen not found (scripts/setup-harnesses.sh)")?, a)
        }
        "codex" => {
            let dir = home.join(".codex");
            std::fs::create_dir_all(&dir)?;
            // the built-in `ollama` provider (--oss) cannot be redefined; it reads CODEX_OSS_BASE_URL
            std::fs::write(dir.join("config.toml"),
                format!("model_context_window = 131072\nmodel_max_output_tokens = {}\n", cfg.max_output))?;
            let last = home.join("last-message.txt");
            let _ = std::fs::remove_file(&last);
            // codex matches the exact name from /api/tags (aliases appear as `name:latest`) and
            // otherwise tries to *pull* the model
            let m = if s.model.contains(':') { s.model.to_string() } else { format!("{}:latest", s.model) };
            let a = vec!["exec".into(), "--oss".into(), "--local-provider".into(), "ollama".into(),
                         "-m".into(), m, "--json".into(), "--skip-git-repo-check".into(),
                         // our Seatbelt profile is the boundary; Codex's own cannot nest inside it
                         "-s".into(), "danger-full-access".into(),
                         "-c".into(), "approval_policy=\"never\"".into(),
                         "-c".into(), "tools.web_search=false".into(),
                         "-C".into(), s.cwd.to_string_lossy().into(),
                         "--output-last-message".into(), last.to_string_lossy().into(), with_guidance];
            (find_bin("codex").context("codex not found (scripts/setup-harnesses.sh)")?, a)
        }
        other => bail!("unknown harness {other} (one of {})", HARNESSES.join(", ")),
    };

    let prog = bin.to_string_lossy().into_owned();
    ensure_private_tmp(s.cwd, &home, s.edit, &s.tools.writable)?;
    let cmd = sandbox_command(
        s.cwd,
        &home,
        s.edit,
        &s.tools.writable,
        &prog,
        &args,
    )
    .context("sandboxing this harness needs a supported OS sandbox; on Linux install the `bubblewrap` package")?;
    let mut cmd = cmd;
    cmd.current_dir(s.cwd)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    worker_env(&mut cmd, &home, &tmp);
    cmd.env("OPENCODE_CONFIG", home.join("opencode.json"))
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("CODEX_HOME", home.join(".codex"))
        .env("CODEX_OSS_BASE_URL", &v1)
        .env("OLLAMA_HOST", &cfg.ollama)
        .env("PI_OFFLINE", "1").env("PI_TELEMETRY", "0").env("PI_SKIP_VERSION_CHECK", "1")
        .env("LDG_MAX_TURNS", s.max_turns.to_string()).env("LDG_BASH_TIMEOUT", "120");
    // private bin dir first, so `qwen`/`codex` resolve even when not on the user's PATH;
    // then the caller's tools (crate::tools), then the user's PATH
    let path = format!("{}:{}", private_bin().display(), s.tools.path_var(&std::env::var("PATH").unwrap_or_default()));
    cmd.env("PATH", path);
    for (k, v) in &s.tools.env {
        cmd.env(k, v);
    }
    Ok((cmd, home))
}

/// The environment every sandboxed worker (and `ldg sandbox`) gets: nothing inherited except PATH, locale and
/// user; private HOME/TMPDIR/XDG dirs; and the user's real toolchain caches, which the profile leaves readable.
/// 2026-12-06: a private, empty CARGO_HOME made every `cargo` call try to download crates, which the network-less
/// sandbox blocks, and the worker spent 50 turns trying to work around it.
fn worker_env(cmd: &mut Command, home: &Path, tmp: &Path) {
    cmd.env_clear();
    for k in ["PATH", "LANG", "LC_ALL", "LC_CTYPE", "USER", "LOGNAME", "SHELL"] {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    cmd.env("HOME", home).env("TMPDIR", tmp).env("TERM", "dumb").env("NO_COLOR", "1")
        .env("XDG_CONFIG_HOME", home.join(".config")).env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache")).env("XDG_STATE_HOME", home.join(".local/state"));
    for (k, v) in toolchain_env() {
        cmd.env(k, v);
    }
}

/// Real toolchain locations and offline switches (no network in the sandbox, so fail fast and clearly).
/// Every built-in toolchain applies to any worker, so this iterates `toolchains::all()` rather than the
/// detected project: a worker may need any of them even when only some are present in the tree.
pub fn toolchain_env() -> Vec<(&'static str, String)> {
    let real_home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let mut v = vec![];
    // A toolchain's offline switches always apply; its cache locations are read-only under the sandbox and
    // set only when the directory exists (a worker that needs it gets a clear "not downloaded" error).
    for t in crate::toolchains::all() {
        for (var, rel) in t.cache {
            let p = std::env::var_os(var).map(PathBuf::from).unwrap_or(real_home.join(rel));
            if p.is_dir() {
                v.push((*var, p.to_string_lossy().into_owned()));
            }
        }
        for (k, val) in t.offline_env {
            v.push((k, val.to_string()));
        }
    }
    v
}

/// `ldg sandbox`: run any command under the harness profile (private home "manual"), inheriting stdio.
pub fn sandbox_cmd(cwd: &Path, read_only: bool, argv: &[String]) -> Result<i32> {
    Ok(sandboxed("manual", cwd, !read_only, argv)?.status()?.code().unwrap_or(1))
}

/// A command under the worker profile and environment, with private home `hhome/<home_name>`.
pub fn sandboxed(home_name: &str, cwd: &Path, edit: bool, argv: &[String]) -> Result<Command> {
    let home = state_dir().join("hhome").join(home_name);
    std::fs::create_dir_all(home.join("tmp"))?;
    let home = home.canonicalize()?;
    let cwd = cwd.canonicalize()?;
    let (prog, rest) = argv.split_first().context("no command given")?;
    let tools = crate::tools::Tools::for_task(&Value::Null, &cwd)?; // the machine-wide tools.json
    ensure_private_tmp(&cwd, &home, edit, &tools.writable)?;
    let mut cmd = sandbox_command(
        &cwd,
        &home,
        edit,
        &tools.writable,
        prog,
        rest,
    )
    .context("sandboxing needs a supported OS sandbox; on Linux install the `bubblewrap` package")?;
    worker_env(&mut cmd, &home, &home.join("tmp")); // exactly what workers get
    cmd.env("PATH", tools.path_var(&std::env::var("PATH").unwrap_or_default()));
    for (k, v) in &tools.env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

/// Build the OS sandbox command wrapping `prog` + `args` with cwd, home and writable dirs. macOS uses
/// Seatbelt (`/usr/bin/sandbox-exec -p <profile>`); Linux uses bubblewrap (`bwrap`, failing clearly if the
/// `bubblewrap` package is not installed). The caller sets the wrapped command's own stdio and current_dir.
/// The private home's secret stores stay unreadable on both platforms (Seatbelt deny-read vs.
/// bubblewrap `--tmpfs`), via the shared `secret_paths` list.
fn sandbox_command(
    cwd: &Path,
    home: &Path,
    edit: bool,
    writable: &[PathBuf],
    prog: &str,
    args: &[String],
) -> Result<Command> {
    // Callers must check ensure_private_tmp first: a --bind of /tmp itself would mount the
    // host's /tmp over the private tmpfs in bwrap_args (mounts apply in order).
    check_sandbox()?;
    let real_home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let mut cmd = Command::new(if cfg!(target_os = "macos") { "/usr/bin/sandbox-exec" } else { "bwrap" });
    if cfg!(target_os = "macos") {
        cmd.arg("-p").arg(profile(cwd, home, edit, writable));
    } else {
        anyhow::ensure!(
            bwrap_available(),
            "bubblewrap (the `bwrap` binary) is not on PATH; install the `bubblewrap` package"
        );
        // only existing ones: bwrap cannot create mount points on the read-only root
        let secrets: Vec<PathBuf> = secret_paths(&real_home).into_iter().filter(|p| p.exists()).collect();
        cmd.args(bwrap_args(cwd, home, edit, writable, &secrets));
    }
    cmd.arg(prog).args(args).current_dir(cwd);
    Ok(cmd)
}

/// Pre-task checks for a sandboxed edit: (what, argv) per toolchain the project uses. They catch
/// dependencies not downloaded, which a worker without network cannot fix.
pub fn preflight_checks(cwd: &Path) -> Vec<(&'static str, Vec<String>)> {
    let mut v = vec![];
    for t in crate::toolchains::detect(cwd) {
        let Some((prog, args)) = t.preflight else { continue };
        let host = t.host_program.and_then(|hp| Command::new(hp).arg("-vV").output().ok())
            .and_then(|o| crate::toolchains::host_triple_from_output(&o));
        let mut argv: Vec<String> = [prog].map(String::from).into_iter().chain(args.iter().copied().map(String::from)).collect();
        // Only this host's target: `cargo fetch` would unpack every platform's crates into the read-only
        // cache and fail, although the build needs none of them.
        if let Some(h) = host {
            argv.extend(["--filter-platform".into(), h]);
        }
        v.push((match t.name { "rust" => "Rust dependencies", "go" => "Go dependencies", "node" => "Node dependencies", "bun" => "Bun dependencies", "deno" => "Deno dependencies", other => other }, argv));
    }
    v
}

fn u(v: &Value, keys: &[&str]) -> u64 {
    keys.iter().find_map(|k| v[*k].as_u64()).unwrap_or(0)
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn jsonl(stdout: &str) -> impl Iterator<Item = Value> + '_ {
    stdout.lines().filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
}

/// Turn a harness's stdout into the common outcome fields.
pub fn parse(harness: &str, stdout: &str, home: &Path) -> Parsed {
    let mut p = Parsed::default();
    match harness {
        "pi" => {
            let mut cut_off = false;
            for ev in jsonl(stdout) {
                match ev["type"].as_str() {
                    Some("turn_end") => p.turns += 1,
                    Some("message_end") if ev["message"]["role"] == "assistant" => {
                        let m = &ev["message"];
                        p.in_tokens += u(&m["usage"], &["input", "input_tokens"]) + u(&m["usage"], &["cacheRead"]);
                        p.out_tokens += u(&m["usage"], &["output", "output_tokens"]);
                        let t = text_of(&m["content"]);
                        if !t.trim().is_empty() {
                            p.result = t;
                        }
                        if let Some(e) = m["errorMessage"].as_str() {
                            p.status = format!("error: {e}");
                        }
                        cut_off = m["stopReason"] == "length";
                    }
                    // Last response hit the output limit: what it was writing (often a whole file of edits in one
                    // tool call) was dropped, and pi ends as if the model had finished
                    Some("agent_end") if p.status.is_empty() => p.status = if cut_off { "truncated" } else { "success" }.into(),
                    _ => {}
                }
            }
        }
        "opencode" => {
            for ev in jsonl(stdout) {
                let part = &ev["part"];
                match ev["type"].as_str() {
                    Some("step_finish") => {
                        p.turns += 1;
                        let t = &part["tokens"];
                        p.in_tokens += u(t, &["input"]) + u(&t["cache"], &["read"]);
                        p.out_tokens += u(t, &["output"]) + u(t, &["reasoning"]);
                    }
                    Some("text") => {
                        if let Some(t) = part["text"].as_str()
                            && !t.trim().is_empty()
                        {
                            p.result = t.to_string();
                        }
                    }
                    Some("error") => p.status = format!("error: {}", ev["error"]),
                    _ => {}
                }
            }
            // No default to "success" here: the shared fallback below makes an empty
            // result an error, like pi/qwen/codex. An opencode run that produced no
            // final message (e.g. it crashed) must not report success.
        }
        "qwen" => {
            // --output-format json: one JSON document (an array of messages, or an object with `response`)
            let v: Value = serde_json::from_str(stdout.trim()).unwrap_or(Value::Null);
            let items: Vec<Value> = match &v {
                Value::Array(a) => a.clone(),
                Value::Object(_) => vec![v.clone()],
                _ => jsonl(stdout).collect(),
            };
            for it in &items {
                if it["type"] == "assistant" {
                    p.turns += 1;
                    let t = text_of(&it["message"]["content"]);
                    if !t.trim().is_empty() {
                        p.result = t;
                    }
                }
                if it["type"] == "result" || !it["response"].is_null() {
                    if let Some(r) = it["result"].as_str().or(it["response"].as_str()) {
                        p.result = r.to_string();
                    }
                    let us = if it["usage"].is_null() { &it["stats"] } else { &it["usage"] };
                    p.in_tokens = u(us, &["input_tokens", "prompt_tokens"]).max(p.in_tokens);
                    p.out_tokens = u(us, &["output_tokens", "completion_tokens"]).max(p.out_tokens);
                    if let Some(n) = it["num_turns"].as_u64() {
                        p.turns = n;
                    }
                    p.status = if it["is_error"] == true { "error".into() } else { "success".into() };
                }
            }
        }
        "codex" => {
            for ev in jsonl(stdout) {
                match ev["type"].as_str() {
                    Some("turn.completed") => {
                        p.status = "success".into();
                        let us = &ev["usage"];
                        p.in_tokens += u(us, &["input_tokens"]) + u(us, &["cached_input_tokens"]);
                        p.out_tokens += u(us, &["output_tokens"]);
                    }
                    Some("item.completed") => {
                        let it = &ev["item"];
                        // one model step per tool call/message
                        if it["type"] != "reasoning" {
                            p.turns += 1;
                        }
                        if it["type"] == "agent_message"
                            && let Some(t) = it["text"].as_str()
                        {
                            p.result = t.to_string();
                        }
                    }
                    Some("turn.failed") | Some("error") => p.status = format!("error: {}", ev),
                    _ => {}
                }
            }
            if let Ok(t) = std::fs::read_to_string(home.join("last-message.txt"))
                && !t.trim().is_empty()
            {
                p.result = t;
            }
        }
        _ => {}
    }
    if p.status.is_empty() {
        p.status = if p.result.is_empty() { "error".into() } else { "success".into() };
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_confines_writes() {
        let p = profile(Path::new("/w/repo"), Path::new("/h/pi"), true, &[PathBuf::from("/c/cache")]);
        assert!(p.contains("(deny file-write*)") && p.contains("(subpath \"/w/repo\")") && p.contains("(subpath \"/h/pi\")"));
        assert!(p.contains("(deny network*)") && p.contains("localhost:*"));
        let r = profile(Path::new("/w/repo"), Path::new("/h/pi"), false, &[]);
        assert!(!r.contains("(subpath \"/w/repo\")"));
    }

    #[test]
    fn a_final_response_cut_off_at_the_output_limit_is_truncated_not_success() {
        let cut = r#"{"type":"turn_start"}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Now let me write the tests."}],"stopReason":"length","usage":{"output":16000}}}
{"type":"turn_end"}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", cut, Path::new("/nonexistent"));
        assert_eq!((p.status.as_str(), p.result.as_str()), ("truncated", "Now let me write the tests."));
        // cut off earlier but finished normally: success
        let recovered = format!("{}\n{}", cut.replace(r#"{"type":"agent_end","messages":[]}"#, ""),
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}}
{"type":"agent_end","messages":[]}"#);
        assert_eq!(parse("pi", &recovered, Path::new("/nonexistent")).status, "success");
    }

    #[test]
    fn parses_pi_events() {
        let out = r#"{"type":"session"}
{"type":"turn_start"}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done: fixed x"}],"usage":{"input":100,"output":20,"cacheRead":50}}}
{"type":"turn_end"}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        assert_eq!((p.turns, p.in_tokens, p.out_tokens, p.status.as_str()), (1, 150, 20, "success"));
        assert_eq!(p.result, "done: fixed x");
    }


    // ── valid_spec tests ──────────────────────────────────────────────

    #[test]
    fn valid_spec_all_harness_names() {
        for h in HARNESSES {
            assert!(valid_spec(h), "harness '{}' should be valid", h);
        }
    }

    #[test]
    fn valid_spec_all_options() {
        // All options are valid with a valid harness
        assert!(valid_spec(&format!("claude+{}", "think-off")));
        assert!(valid_spec(&format!("claude+{}", "out32k")));
        assert!(valid_spec(&format!("claude+{}", "proxy")));
        // guards is only valid for pi
        assert!(valid_spec(&format!("pi+{}", "guards")));
    }

    #[test]
    fn valid_spec_combinations() {
        assert!(valid_spec("claude+think-off+out32k"));
        assert!(valid_spec("pi+think-off+guards"));
        assert!(valid_spec("opencode+proxy+out32k"));
        assert!(valid_spec("qwen+think-off"));
        assert!(valid_spec("codex+proxy"));
    }

    #[test]
    fn valid_spec_rejects_unknown_harness() {
        assert!(!valid_spec("unknown"));
        assert!(!valid_spec("claude-code"));
        assert!(!valid_spec(""));
        assert!(!valid_spec("claude+") || !valid_spec("claude+"));
    }

    #[test]
    fn valid_spec_rejects_unknown_options() {
        assert!(!valid_spec("claude+foo"));
        assert!(!valid_spec("claude+think-off+bar"));
        assert!(!valid_spec("claude+out32k+invalid"));
    }

    #[test]
    fn valid_spec_rejects_guards_on_non_pi() {
        assert!(!valid_spec("claude+guards"));
        assert!(!valid_spec("opencode+guards"));
        assert!(!valid_spec("qwen+guards"));
        assert!(!valid_spec("codex+guards"));
    }

    #[test]
    fn valid_spec_guards_only_on_pi() {
        assert!(valid_spec("pi+guards"));
        assert!(valid_spec("pi+think-off+guards"));
        assert!(valid_spec("pi+guards+think-off"));
    }

    #[test]
    fn valid_spec_empty_spec() {
        assert!(!valid_spec(""));
    }

    // ── sbpl_str tests (Seatbelt profile string escaping; macOS only) ──
    #[cfg(target_os = "macos")]
    #[test]
    fn sbpl_str_escapes_backslashes() {
        let p = Path::new(r"C:\Users\test");
        let s = sbpl_str(p);
        assert!(s.contains("\\\\"), "backslashes should be doubled, got: {}", s);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sbpl_str_escapes_quotes() {
        let p = Path::new(r#"path/with"quotes""#);
        let s = sbpl_str(p);
        assert!(s.contains(r#"\""#), "quotes should be escaped, got: {}", s);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sbpl_str_empty_path() {
        let p = Path::new("");
        let s = sbpl_str(p);
        assert_eq!(s, "");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sbpl_str_normal_path() {
        let p = Path::new("/normal/path");
        let s = sbpl_str(p);
        assert_eq!(s, "/normal/path");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sbpl_str_mixed_escapes() {
        let p = Path::new(r#"path\with"both""#);
        let s = sbpl_str(p);
        // both backslashes and quotes escaped
        assert!(s.contains(r#"\\"#), "backslashes should be escaped, got: {}", s);
        assert!(s.contains(r#"\""#), "quotes should be escaped, got: {}", s);
    }

    // ── profile tests (Seatbelt SBPL profile; macOS only) ──
    #[cfg(target_os = "macos")]
    #[test]
    fn profile_with_spaces_in_path() {
        let p = profile(
            Path::new("/w/repo with spaces"),
            Path::new("/h/pi"),
            true,
            &[],
        );
        assert!(p.contains("repo with spaces"));
        assert!(p.contains("(subpath"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_with_quotes_in_path() {
        let p = profile(
            Path::new(r#"/w/rep"o"#),
            Path::new("/h/pi"),
            true,
            &[],
        );
        // quotes escaped inside the profile
        assert!(p.contains(r#"\""#));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_edit_false_excludes_cwd_rule() {
        let p = profile(Path::new("/w/repo"), Path::new("/h/pi"), false, &[]);
        assert!(!p.contains("(subpath \"/w/repo\")"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_edit_true_includes_cwd_rule() {
        let p = profile(Path::new("/w/repo"), Path::new("/h/pi"), true, &[]);
        assert!(p.contains("(subpath \"/w/repo\")"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_deny_secrets() {
        let p = profile(Path::new("/w/repo"), Path::new("/h/pi"), false, &[]);
        // deny reading common secret paths
        assert!(p.contains(".ssh") || p.contains(".aws") || p.contains(".gnupg"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_network_rules() {
        let p = profile(Path::new("/w/repo"), Path::new("/h/pi"), false, &[]);
        assert!(p.contains("(deny network*)"));
        assert!(p.contains("(allow network-outbound (remote ip"));
        assert!(p.contains("localhost"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_version_header() {
        let p = profile(Path::new("/w/repo"), Path::new("/h/pi"), false, &[]);
        assert!(p.starts_with("(version 1)"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn profile_writable_paths() {
        let tmp = std::env::temp_dir().join(format!("ldg-test-profile-writable-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let p = profile(Path::new("/w/repo"), Path::new("/h/pi"), false, std::slice::from_ref(&tmp));
        // the writable path appears as a subpath
        let tmp_canonical = tmp.canonicalize().unwrap();
        assert!(p.contains(&format!("(subpath \"{}\")", tmp_canonical.display())));
        std::fs::remove_dir_all(&tmp).ok();
    }

    // ── text_of tests ────────────────────────────────────────────────

    #[test]
    fn text_of_string_value() {
        let val = json!("hello world");
        assert_eq!(text_of(&val), "hello world");
    }

    #[test]
    fn text_of_array_of_text_blocks() {
        let val = json!([
            {"type": "text", "text": "first"},
            {"type": "image", "image": "data"},
            {"type": "text", "text": "second"}
        ]);
        assert_eq!(text_of(&val), "first\nsecond");
    }

    #[test]
    fn text_of_empty_array() {
        let val = json!([]);
        assert_eq!(text_of(&val), "");
    }

    #[test]
    fn text_of_null_value() {
        let val = json!(null);
        assert_eq!(text_of(&val), "");
    }

    #[test]
    fn text_of_number_value() {
        let val = json!(42);
        assert_eq!(text_of(&val), "");
    }

    #[test]
    fn text_of_object_value() {
        let val = json!({"key": "value"});
        assert_eq!(text_of(&val), "");
    }

    #[test]
    fn text_of_array_with_no_text_blocks() {
        let val = json!([
            {"type": "image", "image": "data"},
            {"type": "other", "data": "x"}
        ]);
        assert_eq!(text_of(&val), "");
    }

    #[test]
    fn text_of_unicode() {
        let val = json!("こんにちは世界");
        assert_eq!(text_of(&val), "こんにちは世界");
    }

    #[test]
    fn text_of_array_unicode() {
        let val = json!([
            {"type": "text", "text": "こんにちは"},
            {"type": "text", "text": "世界"}
        ]);
        assert_eq!(text_of(&val), "こんにちは\n世界");
    }

    #[test]
    fn text_of_array_with_missing_text_field() {
        let val = json!([
            {"type": "text"},
            {"type": "text", "text": "hello"}
        ]);
        assert_eq!(text_of(&val), "hello");
    }

    // ── jsonl tests ──────────────────────────────────────────────────

    #[test]
    fn jsonl_parses_valid_json_lines() {
        let out = r#"{"a":1}
{"b":2}
{"c":3}"#;
        let items: Vec<Value> = jsonl(out).collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["a"], 1);
        assert_eq!(items[1]["b"], 2);
        assert_eq!(items[2]["c"], 3);
    }

    #[test]
    fn jsonl_skips_non_json_lines() {
        let out = r#"{"a":1}
not json at all
{"b":2}
some text
{"c":3}"#;
        let items: Vec<Value> = jsonl(out).collect();
        assert_eq!(items.len(), 3);
    }

    #[test]
    fn jsonl_empty_string() {
        let items: Vec<Value> = jsonl("").collect();
        assert_eq!(items.len(), 0);
    }

    #[test]
    fn jsonl_all_non_json() {
        let out = "not json\nmore not json\n";
        let items: Vec<Value> = jsonl(out).collect();
        assert_eq!(items.len(), 0);
    }

    #[test]
    fn jsonl_single_line() {
        let items: Vec<Value> = jsonl(r#"{"x":1}"#).collect();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["x"], 1);
    }

    #[test]
    fn jsonl_whitespace_lines() {
        let out = r#"{"a":1}
   
{"b":2}"#;
        let items: Vec<Value> = jsonl(out).collect();
        assert_eq!(items.len(), 2);
    }

    // ── parse tests ──────────────────────────────────────────────────

    // pi harness

    #[test]
    fn parse_pi_basic() {
        let out = r#"{"type":"session"}
{"type":"turn_start"}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"usage":{"input":100,"output":20,"cacheRead":50}}}
{"type":"turn_end"}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        assert_eq!(p.turns, 1);
        assert_eq!(p.in_tokens, 150);
        assert_eq!(p.out_tokens, 20);
        assert_eq!(p.result, "done");
        assert_eq!(p.status, "success");
    }

    #[test]
    fn parse_pi_error_status() {
        let out = r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"err"}],"errorMessage":"timeout"}}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        assert!(p.status.starts_with("error:"));
    }

    #[test]
    fn parse_pi_no_message() {
        let out = r#"{"type":"session"}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        // agent_end with no errors is success
        assert_eq!(p.status, "success");
    }

    #[test]
    fn parse_pi_empty_output() {
        let p = parse("pi", "", Path::new("/nonexistent"));
        assert_eq!(p.status, "error");
        assert_eq!(p.result, "");
    }

    #[test]
    fn parse_pi_multiple_turns() {
        let out = r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"first"}],"usage":{"input":10,"output":5}}}
{"type":"turn_end"}
{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"second"}],"usage":{"input":10,"output":5}}}
{"type":"turn_end"}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        assert_eq!(p.turns, 2);
        // last non-empty result wins
        assert_eq!(p.result, "second");
    }

    #[test]
    fn parse_pi_empty_text_keeps_previous_result() {
        let out = r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"keep me"}],"usage":{"input":10,"output":5}}}
{"type":"message_end","message":{"role":"assistant","content":[],"usage":{"input":10,"output":5}}}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "keep me");
    }

    // opencode harness

    #[test]
    fn parse_opencode_basic() {
        let out = r#"{"type":"text","part":{"text":"hello world"}}
{"type":"step_finish","part":{"tokens":{"input":100,"output":20}}}
{"type":"step_finish","part":{"tokens":{"cache":{"read":50}}}}"#;
        let p = parse("opencode", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "hello world");
        assert_eq!(p.status, "success");
    }

    #[test]
    fn parse_opencode_error() {
        let out = r#"{"type":"error","error":"something failed"}"#;
        let p = parse("opencode", out, Path::new("/nonexistent"));
        assert!(p.status.starts_with("error:"));
    }

    #[test]
    fn parse_opencode_empty() {
        let p = parse("opencode", "", Path::new("/nonexistent"));
        // opencode with no output at all produced no final message: error, like the
        // other harnesses (previously this defaulted to "success")
        assert_eq!(p.status, "error");
    }

    #[test]
    fn parse_opencode_reasoning_tokens() {
        let out = r#"{"type":"step_finish","part":{"tokens":{"reasoning":30}}}
{"type":"text","part":{"text":"result"}}"#;
        let p = parse("opencode", out, Path::new("/nonexistent"));
        assert_eq!(p.out_tokens, 30);
    }

    #[test]
    fn parse_opencode_empty_result_becomes_error() {
        let out = r#"{"type":"step_finish","part":{"tokens":{"input":10}}}"#;
        let p = parse("opencode", out, Path::new("/nonexistent"));
        // step_finish with no text result: the worker produced no final message
        assert_eq!(p.status, "error");
    }

    // qwen harness

    #[test]
    fn parse_qwen_array_format() {
        let out = r#"[{"type":"assistant","message":{"content":[{"type":"text","text":"answer"}]}},{"type":"result","response":"answer","usage":{"input_tokens":10,"output_tokens":5}}]"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "answer");
        assert_eq!(p.status, "success");
    }

    #[test]
    fn parse_qwen_object_format() {
        let out = r#"{"type":"result","response":"hello","usage":{"input_tokens":10,"output_tokens":5}}"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "hello");
        assert_eq!(p.status, "success");
    }

    #[test]
    fn parse_qwen_error_status() {
        let out = r#"{"type":"result","is_error":true,"response":"fail"}"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        assert_eq!(p.status, "error");
    }

    #[test]
    fn parse_qwen_num_turns() {
        let out = r#"{"type":"result","num_turns":3,"response":"ok"}"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        assert_eq!(p.turns, 3);
    }

    #[test]
    fn parse_qwen_stats_fallback() {
        // when usage is null, falls back to stats
        let out = r#"{"type":"result","response":"ok","stats":{"input_tokens":10,"output_tokens":5}}"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        assert_eq!(p.in_tokens, 10);
        assert_eq!(p.out_tokens, 5);
    }

    #[test]
    fn parse_qwen_empty() {
        let p = parse("qwen", "", Path::new("/nonexistent"));
        assert_eq!(p.status, "error");
    }

    #[test]
    fn parse_qwen_multiline_jsonl_fallback() {
        let out = r#"{"type":"result","response":"a"}
{"type":"result","response":"b"}"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        // when top-level is not an array, falls to jsonl
        assert!(p.result.contains("a") || p.result.contains("b"));
    }

    // codex harness

    #[test]
    fn parse_codex_basic() {
        let out = r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":5,"output_tokens":20}}
{"type":"item.completed","item":{"type":"agent_message","text":"hello"}}"#;
        let p = parse("codex", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "hello");
        assert_eq!(p.status, "success");
    }

    #[test]
    fn parse_codex_error() {
        let out = r#"{"type":"turn.failed"}
{"type":"error","error":"boom"}"#;
        let p = parse("codex", out, Path::new("/nonexistent"));
        assert!(p.status.starts_with("error:"));
    }

    #[test]
    fn parse_codex_empty() {
        let p = parse("codex", "", Path::new("/nonexistent"));
        assert_eq!(p.status, "error");
    }

    #[test]
    fn parse_codex_reasoning_not_counted() {
        // reasoning items do not increment turns
        let out = r#"{"type":"item.completed","item":{"type":"reasoning","text":"thinking"}}
{"type":"item.completed","item":{"type":"agent_message","text":"done"}}"#;
        let p = parse("codex", out, Path::new("/nonexistent"));
        assert_eq!(p.turns, 1);
    }

    #[test]
    fn parse_codex_last_message_file() {
        let tmp = std::env::temp_dir().join(format!("ldg-test-codex-last-msg-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let last_msg = tmp.join("last-message.txt");
        std::fs::write(&last_msg, "from file").unwrap();
        let p = parse("codex", "", &tmp);
        assert_eq!(p.result, "from file");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn parse_codex_last_message_overrides() {
        let tmp = std::env::temp_dir().join(format!("ldg-test-codex-last-msg-override-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let last_msg = tmp.join("last-message.txt");
        std::fs::write(&last_msg, "from file").unwrap();
        let out = r#"{"type":"item.completed","item":{"type":"agent_message","text":"from stdout"}}"#;
        let p = parse("codex", out, &tmp);
        // last-message.txt is read after jsonl parsing
        assert_eq!(p.result, "from file");
        std::fs::remove_dir_all(&tmp).ok();
    }

    // ── Edge cases ───────────────────────────────────────────────────

    #[test]
    fn parse_unknown_harness() {
        let p = parse("unknown", "anything", Path::new("/nonexistent"));
        assert_eq!(p.status, "error");
    }

    #[test]
    fn parse_pi_multibyte_unicode() {
        let out = r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"こんにちは"}],"usage":{"input":10,"output":5}}}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "こんにちは");
    }

    #[test]
    fn parse_opencode_multibyte_unicode() {
        let out = r#"{"type":"text","part":{"text":"你好世界"}}
{"type":"step_finish","part":{"tokens":{"input":10}}}"#;
        let p = parse("opencode", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "你好世界");
    }

    #[test]
    fn parse_qwen_multibyte_unicode() {
        let out = r#"{"type":"result","response":"مرحبا","usage":{"input_tokens":10,"output_tokens":5}}"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "مرحبا");
    }

    #[test]
    fn parse_codex_multibyte_unicode() {
        let out = r#"{"type":"item.completed","item":{"type":"agent_message","text":"Привет"}}"#;
        let p = parse("codex", out, Path::new("/nonexistent"));
        assert_eq!(p.result, "Привет");
    }

    #[test]
    fn parse_pi_only_counts_assistant_messages() {
        // message_end for user does not count
        let out = r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"hi"}],"usage":{"input":10,"output":0}}}
{"type":"agent_end","messages":[]}"#;
        let p = parse("pi", out, Path::new("/nonexistent"));
        // no assistant message, no turns, but agent_end sets success
        assert_eq!(p.turns, 0);
        assert_eq!(p.status, "success");
    }

    #[test]
    fn parse_opencode_result_from_text_blocks() {
        let out = r#"{"type":"text","part":{"text":"first"}}
{"type":"text","part":{"text":"second"}}
{"type":"step_finish","part":{"tokens":{"input":10}}}"#;
        let p = parse("opencode", out, Path::new("/nonexistent"));
        // last non-empty text wins
        assert_eq!(p.result, "second");
    }

    #[test]
    fn parse_qwen_result_from_array_items() {
        let out = r#"[{"type":"assistant","message":{"content":[{"type":"text","text":"a"}]}},{"type":"result","response":"b"}]"#;
        let p = parse("qwen", out, Path::new("/nonexistent"));
        // "b" is the last result
        assert_eq!(p.result, "b");
    }

    #[test]
    fn bwrap_hides_secret_files_under_dev_null_and_dirs_under_tmpfs() {
        let d = crate::test_dir("harness-bwrap-secrets");
        std::fs::write(d.join(".netrc"), "x").unwrap();
        std::fs::create_dir_all(d.join(".ssh")).unwrap();
        let a = bwrap_args(Path::new("/w"), Path::new("/h"), true, &[], &[d.join(".netrc"), d.join(".ssh")]);
        let j = a.join(" ");
        assert!(j.contains(&format!("--ro-bind /dev/null {}", d.join(".netrc").display())), "{j}");
        assert!(j.contains(&format!("--tmpfs {}", d.join(".ssh").display())), "{j}");
        // own PID namespace: /proc shows only the sandbox's processes, so a worker cannot
        // read other processes' environment from /proc/*/environ
        assert!(j.contains("--unshare-pid"), "{j}");
        assert!(!j.contains("--unshare-net"), "{j}"); // network stays shared: Ollama is on localhost
    }

    #[test]
    fn clobbers_private_tmp_only_for_the_temp_dir_itself() {
        // cwd == /tmp in edit mode would bind the host's /tmp over the private tmpfs
        assert_eq!(
            clobbers_private_tmp(Path::new("/tmp"), Path::new("/h"), true, &[]),
            Some(PathBuf::from("/tmp"))
        );
        // in read mode cwd is not bound, so /tmp stays private
        assert_eq!(clobbers_private_tmp(Path::new("/tmp"), Path::new("/h"), false, &[]), None);
        // a worktree *under* /tmp only binds its own subdirectory
        assert_eq!(clobbers_private_tmp(Path::new("/tmp/myproj"), Path::new("/h"), true, &[]), None);
        // a writable dir of /tmp is bound in both modes, as is the private home
        assert_eq!(
            clobbers_private_tmp(Path::new("/w"), Path::new("/h"), false, &[PathBuf::from("/tmp")]),
            Some(PathBuf::from("/tmp"))
        );
        assert_eq!(
            clobbers_private_tmp(Path::new("/w"), Path::new("/tmp"), false, &[]),
            Some(PathBuf::from("/tmp"))
        );
        assert_eq!(clobbers_private_tmp(Path::new("/w"), Path::new("/h"), true, &[]), None);
    }

    // ── sandbox_probe_argv tests ────────────────────────────────────────────

    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_probe_argv_macos() {
        let argv = sandbox_probe_argv();
        assert_eq!(argv, vec![
            "/usr/bin/sandbox-exec".to_string(),
            "-p".to_string(),
            "(version 1)(allow default)".to_string(),
            "/usr/bin/true".to_string(),
        ]);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn sandbox_probe_argv_linux() {
        let argv = sandbox_probe_argv();
        assert_eq!(argv, vec![
            "bwrap".to_string(),
            "--unshare-pid".to_string(),
            "--ro-bind".to_string(),
            "/".to_string(),
            "/".to_string(),
            "true".to_string(),
        ]);
    }
}
