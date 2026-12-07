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

    // Helper: create a fresh empty git repo under temp_dir/ldg-ckpt-<pid>/. Return its PathBuf.
    fn mk_repo() -> PathBuf {
        // unique per call: tests run in parallel in one process
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = crate::test_dir(&format!("ckpt-repo-{n}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let _ = git(&d, &["init", "-q"], None);
        d
    }

    // Helper: commit all files in the repo under <d> with the given message.
    fn commit_all(d: &Path, msg: &str) {
        let _ = git(d, &["add", "-A"], None);
        let _ = git(d, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", msg], None);
    }

    // Helper: read a file in the repo, return contents or empty string.
    fn read_file(d: &Path, f: &str) -> String {
        std::fs::read_to_string(d.join(f)).unwrap_or_default()
    }

    /// capture returns Some(tree) for a clean git repo with at least one file.
    #[test]
    fn capture_on_clean_repo_returns_some() {
        let d = mk_repo();
        std::fs::write(d.join("README.md"), "hello").unwrap();
        let tree = capture(&d, None);
        assert!(tree.is_some(), "capture should return Some for a clean repo with files");
        let tree = tree.unwrap();
        assert!(!tree.is_empty(), "tree hash should not be empty");
    }

    /// capture returns None for a directory that is not a git repo.
    #[test]
    fn capture_on_non_git_repo_returns_none() {
        let d = std::env::temp_dir().join(format!("ldg-ckpt-nongit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("file.txt"), "data").unwrap();
        assert!(capture(&d, None).is_none(), "capture should return None for non-git dir");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// capture includes untracked files but not ignored ones.
    #[test]
    fn capture_includes_untracked_excludes_ignored() {
        let d = mk_repo();
        // tracked file
        std::fs::write(d.join("tracked.txt"), "tracked").unwrap();
        // untracked file
        std::fs::write(d.join("untracked.txt"), "untracked").unwrap();
        // ignored file via .gitignore
        std::fs::write(d.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(d.join("ignored.txt"), "should_not_appear").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        // Verify the tree contains tracked and untracked but not ignored
        let _ = git(&d, &["read-tree", &tree], None);
        let listed = git(&d, &["ls-files"], None).unwrap();
        assert!(listed.contains("tracked.txt"), "tracked file should be in tree");
        assert!(listed.contains("untracked.txt"), "untracked file should be in tree");
        assert!(!listed.contains("ignored.txt"), "ignored file should NOT be in tree");
    }

    /// restore brings back a file that was deleted since capture.
    #[test]
    fn restore_brings_back_deleted_file() {
        let d = mk_repo();
        std::fs::write(d.join("keep.txt"), "keep").unwrap();
        std::fs::write(d.join("delete_me.txt"), "will_be_deleted").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        // Now delete the file
        std::fs::remove_file(d.join("delete_me.txt")).unwrap();
        assert!(!d.join("delete_me.txt").exists(), "file should be deleted");

        // Restore should bring it back
        restore(&d, &tree, None).unwrap();
        assert!(d.join("delete_me.txt").exists(), "deleted file should be restored");
        assert_eq!(read_file(&d, "delete_me.txt"), "will_be_deleted");
    }

    /// restore brings back a file that was modified since capture.
    #[test]
    fn restore_brings_back_modified_file() {
        let d = mk_repo();
        std::fs::write(d.join("file.txt"), "original").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        // Modify the file
        std::fs::write(d.join("file.txt"), "modified beyond recovery").unwrap();
        assert_eq!(read_file(&d, "file.txt"), "modified beyond recovery");

        // Restore should bring back the original
        restore(&d, &tree, None).unwrap();
        assert_eq!(read_file(&d, "file.txt"), "original", "modified file should be restored to original");
    }

    /// restore removes files that were created after the capture.
    #[test]
    fn restore_removes_new_files() {
        let d = mk_repo();
        std::fs::write(d.join("original.txt"), "original").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        // Create a new file after capture
        std::fs::write(d.join("new_file.txt"), "new content").unwrap();
        assert!(d.join("new_file.txt").exists(), "new file should exist");

        // Restore should remove it
        restore(&d, &tree, None).unwrap();
        assert!(!d.join("new_file.txt").exists(), "new file should be removed after restore");
    }

    /// restore does not move HEAD of the user's repo.
    #[test]
    fn restore_does_not_move_head() {
        let d = mk_repo();
        std::fs::write(d.join("file.txt"), "v1").unwrap();
        commit_all(&d, "first");

        let tree = capture(&d, None).unwrap();

        // Get the current HEAD
        let head_before = git(&d, &["rev-parse", "HEAD"], None).unwrap().trim().to_string();

        // Modify the file and restore
        std::fs::write(d.join("file.txt"), "v2").unwrap();
        restore(&d, &tree, None).unwrap();

        let head_after = git(&d, &["rev-parse", "HEAD"], None).unwrap().trim().to_string();
        assert_eq!(head_before, head_after, "HEAD should not move after restore");
    }

    /// restore does not change the index of the user's repo.
    #[test]
    fn restore_does_not_change_index() {
        let d = mk_repo();
        std::fs::write(d.join("file.txt"), "v1").unwrap();
        commit_all(&d, "first");

        let tree = capture(&d, None).unwrap();

        // Get the index state before
        let idx_before = git(&d, &["write-tree"], None).unwrap().trim().to_string();

        // Modify and restore
        std::fs::write(d.join("file.txt"), "v2").unwrap();
        restore(&d, &tree, None).unwrap();

        let idx_after = git(&d, &["write-tree"], None).unwrap().trim().to_string();
        assert_eq!(idx_before, idx_after, "index should not change after restore");
    }

    /// recover with no passing snapshot leaves the worktree untouched.
    #[test]
    fn recover_no_passing_snapshot_leaves_worktree_untouched() {
        let d = mk_repo();
        std::fs::write(d.join("file.txt"), "original").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        // Modify the worktree so it differs from the snapshot
        std::fs::write(d.join("file.txt"), "changed").unwrap();

        // All checkpoints fail verification
        let mut check = || (false, String::new());
        let result = recover(&d, &[(1, tree.clone())], None, "T", Duration::from_secs(60), &mut check);
        assert_eq!(result, None, "no passing snapshot should return None");

        // no snapshot passed: the worktree is put back as it was when recover was called
        assert_eq!(read_file(&d, "file.txt"), "changed");
    }

    /// capture handles files with spaces in names.
    #[test]
    fn capture_with_spaces_in_names() {
        let d = mk_repo();
        std::fs::write(d.join("file with spaces.txt"), "spaces content").unwrap();
        std::fs::write(d.join("normal.txt"), "normal").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        let _ = git(&d, &["read-tree", &tree], None);
        let listed = git(&d, &["ls-files"], None).unwrap();
        assert!(listed.contains("file with spaces.txt"), "file with spaces should be in tree");
        assert!(listed.contains("normal.txt"), "normal file should be in tree");
    }

    /// capture handles files with unicode names.
    #[test]
    fn capture_with_unicode_names() {
        let d = mk_repo();
        std::fs::write(d.join("файл.txt"), "cyrillic content").unwrap();
        std::fs::write(d.join("ファイル.txt"), "japanese content").unwrap();
        std::fs::write(d.join("normal.txt"), "normal").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        let _ = git(&d, &["read-tree", &tree], None);
        let listed = git(&d, &["-c", "core.quotePath=false", "ls-files"], None).unwrap();
        assert!(listed.contains("файл.txt"), "cyrillic file should be in tree");
        assert!(listed.contains("ファイル.txt"), "japanese file should be in tree");
        assert!(listed.contains("normal.txt"), "normal file should be in tree");
    }

    /// capture on a repo without files gives git's empty tree.
    #[test]
    fn capture_on_empty_repo_is_the_empty_tree() {
        let d = mk_repo();
        assert_eq!(capture(&d, None).as_deref(), Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904"));
    }

    /// restore with a non-existent tree returns an error.
    #[test]
    fn restore_with_invalid_tree_returns_error() {
        let d = mk_repo();
        std::fs::write(d.join("file.txt"), "content").unwrap();
        commit_all(&d, "initial");

        let result = restore(&d, "0000000000000000000000000000000000000000", None);
        assert!(result.is_err(), "restore with invalid tree should return error");
    }

    /// restore is a no-op when the tree matches the current state.
    #[test]
    fn restore_noop_when_tree_matches() {
        let d = mk_repo();
        std::fs::write(d.join("file.txt"), "content").unwrap();
        commit_all(&d, "initial");

        let tree = capture(&d, None).unwrap();

        // Restore the same tree should succeed silently
        let result = restore(&d, &tree, None);
        assert!(result.is_ok(), "restore matching tree should succeed");
    }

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
