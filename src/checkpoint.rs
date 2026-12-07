//! Worktree checkpoints: keep the last state that passed verification.
//!
//! Handoff 20261206-211837: in 4 of the 6 failed tasks the worker's own run of the checks passed partway through
//! (turn 6, 9, 14, …); it then kept "improving" the code, broke it, and ran out of turns. That last broken state
//! was what got verified and committed. Now ldg snapshots the worktree each time the worker is about to run a
//! command after editing (the moment it tests an edit). When an attempt ends failing verification, ldg tries
//! those snapshots, newest first, and keeps the newest one that passes. Snapshots are git trees written through a
//! temporary index: the worktree and the real index are never touched while the worker runs.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Git tree of the worktree's current files (tracked and untracked, minus ignored and `excludes`), or None when
/// `wt` is not a git worktree or git fails.
pub fn capture(wt: &Path, excludes: Option<&Path>) -> Option<String> {
    let index = git(wt, &["rev-parse", "--path-format=absolute", "--git-path", "index"], None).ok()?;
    let tmp = std::env::temp_dir().join(format!("ldg-ckpt-{}-{}.index", std::process::id(), seq()));
    let _ = std::fs::copy(index.trim(), &tmp); // a copy keeps git's stat cache: only changed files get hashed
    let ex = excludes.map(|e| format!("core.excludesFile={}", e.display()));
    let mut add = vec![];
    if let Some(e) = &ex {
        add.extend(["-c", e.as_str()]);
    }
    add.extend(["add", "-A"]);
    let tree = git(wt, &add, Some(&tmp)).and_then(|_| git(wt, &["write-tree"], Some(&tmp))).ok();
    let _ = std::fs::remove_file(&tmp);
    tree.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// Make the worktree's files match `tree`: write every file in it and delete files `tree` lacks. Ignored files
/// are left alone. The real index is not touched (callers commit with `git add -A`).
pub fn restore(wt: &Path, tree: &str, excludes: Option<&Path>) -> anyhow::Result<()> {
    let cur = capture(wt, excludes).ok_or_else(|| anyhow::anyhow!("cannot snapshot {}", wt.display()))?;
    if cur == tree {
        return Ok(());
    }
    let tmp = std::env::temp_dir().join(format!("ldg-ckpt-{}-{}.index", std::process::id(), seq()));
    let r = git(wt, &["read-tree", tree], Some(&tmp)).and_then(|_| git(wt, &["checkout-index", "-a", "-f"], Some(&tmp)));
    let _ = std::fs::remove_file(&tmp);
    r?;
    for f in git(wt, &["diff", "--name-only", "--no-renames", "--diff-filter=A", tree, &cur], None)?.lines() {
        let _ = std::fs::remove_file(wt.join(f));
    }
    Ok(())
}

/// After a failed verification: try the snapshots newest first (skipping the failed final state and repeats),
/// keep the first that passes `verify`, and return (turn, verify output). If none passes within `budget`, the
/// worktree is put back as it was and None is returned. The final state is kept as a commit under
/// `refs/ldg/discarded/<name>` so the discarded later work stays reviewable.
pub fn recover(wt: &Path, checkpoints: &[(u64, String)], excludes: Option<&Path>, name: &str, budget: Duration,
               verify: &mut dyn FnMut() -> (bool, String)) -> Option<(u64, String)> {
    let last = capture(wt, excludes)?;
    let t0 = Instant::now();
    let mut seen = vec![last.clone()];
    for (turn, tree) in checkpoints.iter().rev() {
        if seen.contains(tree) {
            continue;
        }
        seen.push(tree.clone());
        if t0.elapsed() > budget || restore(wt, tree, excludes).is_err() {
            break;
        }
        let (ok, out) = verify();
        if ok {
            if let Ok(c) = git(wt, &["-c", "user.name=ldg", "-c", "user.email=ldg@localhost", "commit-tree", &last,
                                     "-m", &format!("ldg: discarded final state of {name} (failed verification)")], None) {
                let _ = git(wt, &["update-ref", &format!("refs/ldg/discarded/{name}"), c.trim()], None);
            }
            return Some((*turn, out));
        }
    }
    let _ = restore(wt, &last, excludes);
    None
}

fn seq() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn git(wt: &Path, args: &[&str], index: Option<&PathBuf>) -> anyhow::Result<String> {
    let mut c = Command::new("git");
    c.current_dir(wt).args(args);
    if let Some(i) = index {
        c.env("GIT_INDEX_FILE", i);
    }
    let o = c.output()?;
    anyhow::ensure!(o.status.success(), "git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
    Ok(String::from_utf8_lossy(&o.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recover_keeps_the_newest_passing_snapshot_and_restores_on_failure() {
        let d = std::env::temp_dir().join(format!("ldg-ckpt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let g = |a: &[&str]| git(&d, a, None).unwrap();
        g(&["init", "-q"]);
        std::fs::write(d.join(".gitignore"), "junk/\n").unwrap();
        std::fs::write(d.join("gen.js"), "v1 broken").unwrap();
        g(&["add", "-A"]);
        g(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "base"]);

        // the worker: a good state at turn 5 (plus a new file), better-looking but broken at turn 9, then worse
        std::fs::write(d.join("gen.js"), "v2 ok").unwrap();
        std::fs::write(d.join("helper.js"), "h").unwrap();
        let good = capture(&d, None).unwrap();
        std::fs::write(d.join("gen.js"), "v3 ok").unwrap();
        let better = capture(&d, None).unwrap();
        std::fs::write(d.join("gen.js"), "v4 broken").unwrap();
        std::fs::remove_file(d.join("helper.js")).unwrap();
        std::fs::write(d.join("scratch.mjs"), "s").unwrap();
        std::fs::create_dir_all(d.join("junk")).unwrap();
        std::fs::write(d.join("junk/x"), "ignored").unwrap();
        let broken = capture(&d, None).unwrap();
        assert!(g(&["diff", "--cached", "--name-only"]).is_empty(), "capture leaves the real index alone");

        let read = |f: &str| std::fs::read_to_string(d.join(f)).unwrap_or_default();
        let ckpts = vec![(5, good.clone()), (9, better.clone()), (12, broken.clone())];
        let mut calls = 0;
        let mut check = || { calls += 1; (read("gen.js").ends_with("ok"), format!("gen.js = {}", read("gen.js"))) };
        let r = recover(&d, &ckpts, None, "T1", Duration::from_secs(60), &mut check);
        assert_eq!(r, Some((9, "gen.js = v3 ok".to_string())));
        assert_eq!(calls, 1, "the failed final state is not re-verified");
        assert_eq!(read("helper.js"), "h", "deleted file restored");
        assert!(!d.join("scratch.mjs").exists(), "file added after the snapshot removed");
        assert_eq!(read("junk/x"), "ignored", "ignored files untouched");
        assert!(g(&["show", "refs/ldg/discarded/T1:gen.js"]).contains("v4 broken"), "final state kept under a ref");

        // nothing passes: the worktree is put back exactly
        std::fs::write(d.join("gen.js"), "v5 broken").unwrap();
        let mut never = || (false, String::new());
        assert_eq!(recover(&d, &[(5, good)], None, "T2", Duration::from_secs(60), &mut never), None);
        assert_eq!(read("gen.js"), "v5 broken");
        assert_eq!(read("helper.js"), "h");
        let _ = std::fs::remove_dir_all(&d);
    }
}
