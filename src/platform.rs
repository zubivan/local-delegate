//! Platform helpers: the bits that differ between macOS and Linux. Every function is a small pure
//! wrapper around `#[cfg]` branches so the platform choice (and its argv / text) can be unit-tested on
//! every OS by comparing against the literal the caller would otherwise hard-code.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The argv that keeps the machine awake while a detached runner runs, then runs it.
///
/// macOS: `caffeinate -i <program> <args>` — prevent idle sleep while the runner is alive.
/// Linux: `systemd-inhibit --what=idle:sleep --who=ldg --why=<label> <program> <args>` when
/// `systemd-inhibit` is on PATH, else just `<program> <args>`. The label carries the run's purpose.
/// Returns the full argv (program first) so the platform choice is a pure, testable vector.
pub fn keep_awake(program: &Path, args: &[String], label: &str) -> Vec<String> {
    let tail: Vec<String> = std::iter::once(program.to_string_lossy().into_owned()).chain(args.iter().cloned()).collect();
    if cfg!(target_os = "macos") {
        let mut v = vec!["caffeinate".to_string(), "-i".to_string()];
        v.extend(tail);
        v
    } else if inhibit_available() {
        let mut v = vec![
            "systemd-inhibit".to_string(),
            "--what=idle:sleep".to_string(),
            "--who=ldg".to_string(),
            format!("--why={label}"),
        ];
        v.extend(tail);
        v
    } else {
        tail
    }
}

/// Whether a non-macOS host can keep the machine awake via `systemd-inhibit`. Pure over PATH lookup,
/// so the argv a caller builds can be asserted on every OS.
#[cfg(not(target_os = "macos"))]
pub fn inhibit_available() -> bool {
    Command::new("systemd-inhibit").arg("--help").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
}

/// On macOS `caffeinate` provides the keep-awake; there is no `systemd-inhibit` fallback to choose.
#[cfg(target_os = "macos")]
pub fn inhibit_available() -> bool {
    false
}

/// Build the argv for a desktop notification: `osascript` (macOS) or `notify-send` (Linux, when
/// present). Returns `None` when no notifier is available, in which case the caller stays silent.
pub fn notify_cmd(title: &str, msg: &str) -> Option<Vec<String>> {
    if cfg!(target_os = "macos") {
        Some(vec![
            "osascript".to_string(),
            "-e".to_string(),
            format!("display notification {:?} with title {:?}", msg, title),
        ])
    } else {
        // Linux: notify-send when on PATH, else nothing.
        let ok = Command::new("notify-send").arg("--help")
            .stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok();
        if ok {
            Some(vec!["notify-send".to_string(), title.to_string(), msg.to_string()])
        } else {
            None
        }
    }
}

/// The per-user system temp dir on macOS (`getconf DARWIN_USER_TEMP_DIR`), `None` on other OSes.
/// macOS frameworks some tools use write scratch files directly here, which `TMPDIR` does not redirect.
pub fn user_tmp_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        let t = Command::new("getconf").arg("DARWIN_USER_TEMP_DIR").output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_end_matches('/').to_string())
            .unwrap_or_default();
        t.is_empty().then(|| PathBuf::from(t))
    } else {
        None
    }
}

/// Worker guidance about the host's command-line tools: BSD caveats on macOS, GNU on Linux.
pub fn tools_note() -> &'static str {
    if cfg!(target_os = "macos") {
        "This machine runs macOS: command-line tools are \
the BSD versions (no GNU-only flags such as `cat -A`, `sed -i` needs `''`, `grep -P` is missing)."
    } else {
        "This machine runs Linux: command-line tools are the GNU versions."
    }
}

/// How to start Ollama, in the error message when it is unreachable.
pub fn ollama_start_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Start it with `open -a Ollama`."
    } else {
        "Start it with `ollama serve` (or `systemctl start ollama`)."
    }
}

/// The machine's name in user-facing text: "this Mac" on macOS, "this machine" elsewhere.
pub fn machine_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "this Mac"
    } else {
        "this machine"
    }
}

/// The command-line tool flavor word used in the `limits` text: "BSD" on macOS, "GNU" on Linux.
pub fn tool_flavor() -> &'static str {
    if cfg!(target_os = "macos") {
        "BSD"
    } else {
        "GNU"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The argv / text helpers are pure and must match the literals the callers used to hard-code,
    // on every OS: so the macOS branch is asserted here and the Linux branch is asserted here too.
    #[test]
    fn tools_note_text() {
        if cfg!(target_os = "macos") {
            assert_eq!(tools_note(),
                "This machine runs macOS: command-line tools are \
the BSD versions (no GNU-only flags such as `cat -A`, `sed -i` needs `''`, `grep -P` is missing).");
        } else {
            assert_eq!(tools_note(), "This machine runs Linux: command-line tools are the GNU versions.");
        }
    }

    #[test]
    fn ollama_start_hint_text() {
        if cfg!(target_os = "macos") {
            assert_eq!(ollama_start_hint(), "Start it with `open -a Ollama`.");
        } else {
            assert_eq!(ollama_start_hint(), "Start it with `ollama serve` (or `systemctl start ollama`).");
        }
    }

    #[test]
    fn machine_name_text() {
        if cfg!(target_os = "macos") {
            assert_eq!(machine_name(), "this Mac");
        } else {
            assert_eq!(machine_name(), "this machine");
        }
    }

    #[test]
    fn user_tmp_dir_is_none_off_macos() {
        if !cfg!(target_os = "macos") {
            assert!(user_tmp_dir().is_none());
        }
    }

    #[test]
    fn keep_awake_argv() {
        let prog = Path::new("/bin/echo");
        let args = vec!["-i".to_string(), "run".to_string()];
        let v = keep_awake(prog, &args, "a run");
        // The program and its args are always the tail of the argv, on every OS.
        assert_eq!(&v[v.len() - 3..], &["/bin/echo".to_string(), "-i".to_string(), "run".to_string()]);
        if cfg!(target_os = "macos") {
            assert_eq!(&v[..2], &["caffeinate".to_string(), "-i".to_string()]);
            assert_eq!(v.len(), 5);
        } else {
            // Linux: either systemd-inhibit (when on PATH) or the bare program.
            match v[0].as_str() {
                "systemd-inhibit" => {
                    assert_eq!(&v[..4], &[
                        "systemd-inhibit".to_string(),
                        "--what=idle:sleep".to_string(),
                        "--who=ldg".to_string(),
                        "--why=a run".to_string(),
                    ]);
                    assert_eq!(v.len(), 7);
                }
                _ => assert_eq!(v, vec!["/bin/echo".to_string(), "-i".to_string(), "run".to_string()]),
            }
        }
    }

    #[test]
    fn notify_cmd_macos_uses_osascript() {
        if cfg!(target_os = "macos") {
            assert_eq!(notify_cmd("t", "m"), Some(vec!["osascript".to_string(), "-e".to_string(),
                format!("display notification {:?} with title {:?}", "m", "t")]));
        }
    }

    #[test]
    fn notify_cmd_off_macos_is_none_or_notify_send() {
        if !cfg!(target_os = "macos") {
            match notify_cmd("t", "m") {
                Some(v) => assert_eq!(v, vec!["notify-send".to_string(), "t".to_string(), "m".to_string()]),
                None => {} // no notifier on PATH: stay silent
            }
        }
    }
}
