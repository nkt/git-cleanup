//! Throwaway git repositories driven through the git CLI, and a JSON scan
//! of them by the built binary.

#![allow(dead_code)]

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Environment that keeps the user's git config and identity out.
const GIT_ENV: [(&str, &str); 8] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_AUTHOR_NAME", "Test"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "Test"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("NO_COLOR", "1"),
];

pub struct Repo {
    pub dir: PathBuf,
    root: PathBuf,
}

impl Repo {
    /// An empty repository on `main` with one commit and a GitHub-looking
    /// `origin` that is never contacted (scans run with `--no-fetch`).
    pub fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "git-cleanup-test-{}-{name}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("repo");
        std::fs::create_dir_all(&dir).expect("create test dir");
        let repo = Self { dir, root };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["remote", "add", "origin", "https://github.com/acme/demo.git"]);
        repo.write("README.md", "demo\n");
        repo.commit_all("initial");
        repo
    }

    pub fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .envs(GIT_ENV)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    pub fn write(&self, path: &str, content: &str) {
        let full = self.dir.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(full, content).expect("write file");
    }

    /// Stage everything and commit; returns the new commit id.
    pub fn commit_all(&self, msg: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", msg]);
        self.rev("HEAD")
    }

    /// Write one file and commit it.
    pub fn commit_file(&self, path: &str, content: &str, msg: &str) -> String {
        self.write(path, content);
        self.commit_all(msg)
    }

    pub fn rev(&self, rev: &str) -> String {
        self.git(&["rev-parse", rev])
    }

    pub fn checkout(&self, branch: &str) {
        self.git(&["checkout", "-q", branch]);
    }

    pub fn new_branch(&self, branch: &str, from: &str) {
        self.git(&["checkout", "-q", "-b", branch, from]);
    }

    /// Squash-merge `branch` into the checked-out branch, as GitHub does.
    pub fn squash_merge(&self, branch: &str, msg: &str) -> String {
        self.git(&["merge", "-q", "--squash", branch]);
        self.git(&["commit", "-q", "-m", msg]);
        self.rev("HEAD")
    }

    /// Point `branch` at an upstream on origin that does not exist.
    pub fn set_gone_upstream(&self, branch: &str) {
        self.git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"]);
        self.git(&["config", &format!("branch.{branch}.remote"), "origin"]);
        self.git(&["config", &format!("branch.{branch}.merge"), &format!("refs/heads/{branch}")]);
    }

    /// A fake `gh` that prints `json` for any call, for `GIT_CLEANUP_GH`.
    pub fn fake_gh(&self, json: &str) -> PathBuf {
        let data = self.root.join("gh.json");
        std::fs::write(&data, json).expect("write gh json");
        let script = self.root.join("gh");
        std::fs::write(&script, format!("#!/bin/sh\ncat '{}'\n", data.display()))
            .expect("write fake gh");
        make_executable(&script);
        script
    }

    /// `git cleanup --list --json --no-fetch <args>` with `gh` set to `gh`
    /// (a path; a missing path means gh is not installed).
    pub fn scan_with(&self, args: &[&str], gh: &Path) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_git-cleanup"))
            .args(["--list", "--json", "--no-fetch"])
            .args(args)
            .current_dir(&self.dir)
            .envs(GIT_ENV)
            .env("GIT_CLEANUP_GH", gh)
            .output()
            .expect("run git-cleanup");
        assert!(
            out.status.success(),
            "git-cleanup failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("json output")
    }

    /// Scan with no `gh` available.
    pub fn scan(&self, args: &[&str]) -> Value {
        self.scan_with(args, &self.root.join("no-such-gh"))
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod fake gh");
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

/// The candidate object for `branch`, if listed.
pub fn candidate<'a>(scan: &'a Value, branch: &str) -> Option<&'a Value> {
    scan["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .find(|c| c["name"] == branch)
}

/// The category `branch` was listed under, or None when it was kept.
pub fn category(scan: &Value, branch: &str) -> Option<String> {
    candidate(scan, branch).map(|c| c["category"].as_str().expect("category").to_string())
}
