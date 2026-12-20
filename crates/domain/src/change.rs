//! A working tree's uncommitted change, as a commit-message draft and the GUI read it.
//!
//! It travels on the wire and is never persisted.

use serde::{Deserialize, Serialize};

/// One path that differs from HEAD (staged, unstaged, or untracked).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeFile {
    /// Path relative to the worktree root.
    pub path: String,
    /// Short status letter(s), porcelain-style (`M`, `A`, `??`, …).
    pub status: String,
}

/// Snapshot of what is about to be committed or described in a PR.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeContext {
    /// Current branch, when not detached.
    pub branch: Option<String>,
    /// Suggested PR base (`origin/HEAD` / default branch), when known.
    pub default_branch: Option<String>,
    /// Whether the worktree has uncommitted changes.
    pub dirty: bool,
    /// Commits ahead of upstream, when an upstream is configured.
    pub ahead: Option<u32>,
    /// Commits behind upstream, when an upstream is configured.
    pub behind: Option<u32>,
    /// Changed paths (capped; see `truncated`).
    pub files: Vec<ChangeFile>,
    /// Combined `git diff --cached` and `git diff` text, capped.
    pub patch: String,
    /// True when `patch` was cut short to stay within the wire budget.
    pub truncated: bool,
}
