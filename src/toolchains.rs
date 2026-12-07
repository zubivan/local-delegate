//! One home for toolchain knowledge: which files mark a project, the preflight argv that confirms its
//! dependencies are available offline, the cache directories under `$HOME` a sandboxed worker needs read
//! (and the offline switches that go with them), and the interpreter program names that run code.
//!
//! Callers that today carry this knowledge inline (`crate::harness`'s preflight checks and sandbox cache
//! environment, `crate::progress`'s classification of shell commands) read from this table instead.
use std::path::Path;

/// A toolchain: a language or runtime with its markers, offline preflight, cache locations and interpreters.
#[derive(Debug, Clone)]
pub struct Toolchain {
    /// e.g. "rust", "node", "bun", "python", "go".
    pub name: &'static str,
    /// Files whose presence marks a project (checked in `cwd` and its ancestors by [`Toolchain::is_present`]).
    pub markers: &'static [&'static str],
    /// A program that reports whether the project's dependencies are available offline.
    /// `Some("rustc")`: the argv is prefixed with `rustc -vV`, whose `host:` line is inserted after
    /// `--filter-platform` (the cache is read-only, so only this host's crates must resolve).
    /// `None`: the argv after the program name is used as is.
    pub preflight: Option<(&'static str, &'static [&'static str])>,
    /// The program name that prints its target host (`"rustc"` prints `host: <triple>` on `rustc -vV`).
    pub host_program: Option<&'static str>,
    /// (env var, directory under `$HOME`) of the toolchain's read-only cache.
    pub cache: &'static [(&'static str, &'static str)],
    /// Env vars the sandbox sets so the toolchain stays offline (`off`/`true`, not a path under `$HOME`).
    pub offline_env: &'static [(&'static str, &'static str)],
    /// Whether the sandbox worker environment (crate::harness `toolchain_env`) applies this toolchain's
    /// offline switches to every worker. Off for toolchains whose offline state is implied by the private
    /// home and read-only root (so the worker environment is unchanged for them).
    /// Interpreter program names that run this toolchain's code in a shell (e.g. `node`, `python`).
    pub interpreters: &'static [&'static str],
}

/// The built-in toolchains. Names are unique; `cargo`, `npm`, `yarn`, `pip` are included only as
/// preflight programs, never as standalone entries, so a single project (one marker, one cache) is
/// listed once under its primary runtime.
pub fn builtin() -> Vec<Toolchain> {
    vec![
        Toolchain {
            name: "rust",
            markers: &["Cargo.toml", "Cargo.lock"],
            preflight: Some(("cargo", &["metadata", "--offline", "--format-version", "1"])),
            host_program: Some("rustc"),
            cache: &[("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")],
            offline_env: &[("CARGO_NET_OFFLINE", "true")],
            interpreters: &[],
        },
        Toolchain {
            name: "node",
            markers: &["package.json", "yarn.lock", "npm-shrinkwrap.json"],
            // No preflight: an install would change node_modules, and checks must only read.
            preflight: None,
            host_program: None,
            cache: &[],
            offline_env: &[],
            interpreters: &["node"],
        },
        Toolchain {
            name: "bun",
            markers: &["bun.lockb", "bun.lock"],
            preflight: None,
            host_program: None,
            // Bun's cache lives under XDG_CACHE_HOME, which the sandbox already points at the worker's private home.
            cache: &[],
            offline_env: &[],
            interpreters: &["bun"],
        },
        Toolchain {
            name: "python",
            markers: &["pyproject.toml", "requirements.txt", "setup.py"],
            // Python's build cache is under XDG_CACHE_HOME (already private); only the interpreter is named.
            preflight: None,
            host_program: None,
            cache: &[],
            offline_env: &[],
            interpreters: &["python", "python3"],
        },
        Toolchain {
            name: "go",
            markers: &["go.mod"],
            preflight: None,
            host_program: None,
            // The module cache lives under GOPATH (`go/pkg/mod`), which the sandbox points at the user's `$HOME/go`.
            cache: &[("GOMODCACHE", "go/pkg/mod")],
            offline_env: &[("GOPROXY", "off"), ("GOTOOLCHAIN", "local")],
            interpreters: &[],
        },
        Toolchain {
            name: "deno",
            markers: &["deno.json", "deno.jsonc", "deno.lock"],
            // Deno's cache is under DENO_DIR (`$HOME/.cache/deno`), which the sandbox points at the worker's private home.
            preflight: None,
            host_program: None,
            cache: &[],
            offline_env: &[],
            interpreters: &["deno"],
        },
    ]
}

impl Toolchain {
    /// Whether a marker file exists in `dir` or any of its ancestors (so a project is recognised from
    /// any subdirectory, including nested worktrees).
    pub fn is_present(&self, dir: &Path) -> bool {
        dir.ancestors().any(|d| self.markers.iter().any(|m| d.join(m).exists()))
    }
}

/// The built-in toolchains whose marker file exists in `cwd` or an ancestor, in the order
/// [`builtin()`] lists them.
pub fn detect(cwd: &Path) -> Vec<Toolchain> {
    builtin().into_iter().filter(|t| t.is_present(cwd)).collect()
}

/// Every built-in toolchain. Callers use it for whole-set operations such as the sandbox's
/// toolchain environment, where an entry applies even when its project is not the one being built.
pub fn all() -> Vec<Toolchain> {
    builtin()
}

/// The interpreter programs that run inline code in a shell (`-e`/`-c`/`--eval`/`-p`), across every
/// toolchain. `node`, `python`, `python3`, `deno` and `bun` come from the toolchain table; `ruby` and
/// `perl` are not in it yet, so they stay here as an extension list.
const INLINE_INTERPRETER_EXTRA: &[&str] = &["ruby", "perl"];

pub fn inline_interpreters() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = INLINE_INTERPRETER_EXTRA.to_vec();
    for t in builtin() {
        v.extend(t.interpreters);
    }
    v
}

/// Read the host triple from a program's `rustc -vV`-style output (`host: <triple>`), if any.
pub fn host_triple_from_output(output: &std::process::Output) -> Option<String> {
    String::from_utf8_lossy(&output.stdout).lines()
        .find_map(|l| l.strip_prefix("host: ").map(String::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn builtin_names_are_unique() {
        let names = builtin().iter().map(|t| t.name).collect::<Vec<_>>();
        let mut seen = Vec::new();
        for n in &names {
            assert!(!seen.contains(n), "duplicate builtin name {n:?}");
            seen.push(*n);
        }
    }

    #[test]
    fn builtin_covers_the_named_toolchains() {
        let names = builtin().iter().map(|t| t.name).collect::<Vec<_>>();
        for want in ["rust", "node", "bun", "python", "go", "deno"] {
            assert!(names.contains(&want), "missing builtin {want:?}");
        }
    }

    #[test]
    fn detect_finds_cargo_toml() {
        let d = crate::test_dir("toolchains-detect-cargo");
        fs::write(d.join("Cargo.toml"), "[package]\n").unwrap();
        let names = detect(&d).iter().map(|t| t.name).collect::<Vec<_>>();
        assert_eq!(names, vec!["rust"], "a Cargo.toml marks a Rust project: {names:?}");
    }

    #[test]
    fn detect_reads_markers_from_ancestors() {
        let root = crate::test_dir("toolchains-detect-ancestor");
        fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        let sub = root.join("src");
        fs::create_dir_all(&sub).unwrap();
        let names = detect(&sub).iter().map(|t| t.name).collect::<Vec<_>>();
        assert_eq!(names, vec!["rust"], "a marker in an ancestor marks the project: {names:?}");
    }

    #[test]
    fn detect_is_empty_for_a_plain_directory() {
        let d = crate::test_dir("toolchains-detect-empty");
        assert!(detect(&d).is_empty(), "no markers means no detected toolchain");
    }
}
