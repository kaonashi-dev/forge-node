//! Working-tree diffs and local commits for the commit dialog, plus [`push`].
//!
//! Read paths stay local ([`crate::run_git`]). [`push`] opens a socket, so it goes
//! through [`crate::run_git_network`] like [`crate::fetch`], and it is never
//! automatic: only an explicit user-confirmed request may call it, never a sweeper.

use crate::command::{run_git, run_git_network, run_git_prefix, GitError, GIT_NETWORK_TIMEOUT};
use crate::repository::{current_branch, default_branch, status};
use std::path::Path;
use std::time::Duration;

/// Soft ceiling for patch text sent over IPC or into a commit-message prompt.
pub const MAX_PATCH_BYTES: usize = 48 * 1024;

/// Soft ceiling for how many changed paths are listed.
pub const MAX_FILES: usize = 200;

/// A change snapshot ready for a commit-message draft or the GUI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeSnapshot {
    pub branch: Option<String>,
    pub default_branch: Option<String>,
    pub dirty: bool,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    pub files: Vec<(String, String)>,
    pub patch: String,
    pub truncated: bool,
}

/// Collect status + a bounded patch for `repo`.
///
/// # Errors
/// [`GitError::CommandFailed`] when git cannot describe the tree.
pub fn change_context(repo: &Path) -> Result<ChangeSnapshot, GitError> {
    let st = status(repo)?;
    let branch = st.branch.clone();
    let default = default_branch(repo).ok().flatten();
    let files = list_changed_files(repo)?;
    let (patch, truncated) = collect_patch(repo)?;

    Ok(ChangeSnapshot {
        branch,
        default_branch: default,
        dirty: st.dirty,
        ahead: st.ahead,
        behind: st.behind,
        files,
        patch,
        truncated,
    })
}

/// Stage everything under `repo` (tracked + untracked) and create a commit.
///
/// # Errors
/// - [`GitError::CommandFailed`] when there is nothing to commit or git fails.
/// - [`GitError::InvalidBranchName`] is unused here; reserved for callers that
///   validate messages themselves.
pub fn commit(repo: &Path, message: &str) -> Result<String, GitError> {
    let message = message.trim();
    if message.is_empty() {
        return Err(GitError::CommandFailed {
            args: vec!["commit".into()],
            status: -1,
            stderr: "commit message is empty".into(),
        });
    }

    // Stage the whole tree: the commit dialog commits what is dirty and has no
    // staging UI. `-A` includes deletions and untracked files.
    const ADD: [&str; 2] = ["add", "-A"];
    run_git(Some(repo), &ADD)?.ok(&ADD)?;

    let args = ["commit", "-m", message];
    let out = run_git(Some(repo), &args)?.ok(&args)?;
    // `git commit` prints the subject on stdout; fall back to HEAD.
    let sha = tip_sha(repo).unwrap_or_else(|_| out.stdout_trimmed().to_string());
    tracing::debug!(target: "git", %sha, "change.commit");
    Ok(sha)
}

/// Create `branch` at `HEAD` and switch to it, carrying uncommitted changes.
///
/// # Errors
/// [`GitError::InvalidBranchName`] for a name git would not accept;
/// [`GitError::CommandFailed`] when the branch already exists.
pub fn switch_new_branch(repo: &Path, branch: &str) -> Result<(), GitError> {
    crate::worktree::validate_branch_name(branch)?;
    let args = ["switch", "-c", branch];
    run_git(Some(repo), &args)?.ok(&args)?;
    tracing::debug!(target: "git", %branch, "change.switch_new_branch");
    Ok(())
}

/// Push the current branch to `remote`, setting upstream when missing.
///
/// # Errors
/// Same class as [`crate::fetch`]: network, auth, and timeout.
pub fn push(repo: &Path, remote: &str, timeout: Option<Duration>) -> Result<(), GitError> {
    if remote.starts_with('-') {
        return Err(GitError::InvalidBranchName {
            branch: remote.to_string(),
            reason: "remote name may not start with '-' (it would parse as a git option)"
                .to_string(),
        });
    }
    let branch = current_branch(repo)?.ok_or_else(|| GitError::CommandFailed {
        args: vec!["push".into()],
        status: -1,
        stderr: "detached HEAD: refuse to push without an explicit ref".into(),
    })?;

    let args = ["push", "-u", "--", remote, &branch];
    run_git_network(Some(repo), &args, timeout.unwrap_or(GIT_NETWORK_TIMEOUT))?.ok(&args)?;
    tracing::debug!(target: "git", remote, %branch, "change.push");
    Ok(())
}

/// The subjects of the last `limit` non-merge commits on `HEAD`, newest first;
/// empty in a repository with no commits.
///
/// # Errors
/// [`GitError`] when git cannot run.
pub fn recent_subjects(repo: &Path, limit: usize) -> Result<Vec<String>, GitError> {
    let limit = format!("-n{limit}");
    let out = run_git(Some(repo), &["log", &limit, "--no-merges", "--format=%s"])?;
    if !out.success() {
        return Ok(Vec::new());
    }
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|subject| !subject.is_empty())
        .map(str::to_owned)
        .collect())
}

fn tip_sha(repo: &Path) -> Result<String, GitError> {
    const ARGS: [&str; 2] = ["rev-parse", "HEAD"];
    let out = run_git(Some(repo), &ARGS)?.ok(&ARGS)?;
    Ok(out.stdout_trimmed().to_string())
}

fn list_changed_files(repo: &Path) -> Result<Vec<(String, String)>, GitError> {
    const ARGS: [&str; 2] = ["status", "--porcelain"];
    let out = run_git(Some(repo), &ARGS)?.ok(&ARGS)?.complete()?;
    let mut files = Vec::new();
    for line in out.stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let status = line[..2].trim().to_string();
        let path = line[3..].trim().to_string();
        if path.is_empty() {
            continue;
        }
        files.push((path, status));
        if files.len() >= MAX_FILES {
            break;
        }
    }
    Ok(files)
}

fn collect_patch(repo: &Path) -> Result<(String, bool), GitError> {
    // Staged first, then unstaged, so a draft sees both. Untracked content is
    // summarized by path only (diffing every untracked file is unbounded).
    let mut patch = String::new();
    let mut truncated = false;

    for args in [
        ["diff", "--cached", "--"].as_slice(),
        ["diff", "--"].as_slice(),
    ] {
        // One byte past what is left, so a patch that fills the rest exactly
        // is not mistaken for one that overflowed it.
        let room = (MAX_PATCH_BYTES + 1).saturating_sub(patch.len());
        let (out, cut) = run_git_prefix(Some(repo), args, room)?;
        if !cut && !out.success() {
            // An empty repo with no commits yet fails `diff --cached`; skip.
            continue;
        }
        if !out.stdout.is_empty() {
            if !patch.is_empty() {
                patch.push('\n');
            }
            patch.push_str(&out.stdout);
        }
        if cut || patch.len() > MAX_PATCH_BYTES {
            let mut end = MAX_PATCH_BYTES.min(patch.len());
            while !patch.is_char_boundary(end) {
                end -= 1;
            }
            patch.truncate(end);
            truncated = true;
            break;
        }
    }

    Ok((patch, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::tempdir;

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-c")
            .arg("commit.gpgsign=false")
            .args(args)
            .current_dir(repo)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn change_context_sees_dirty_file() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(repo, &["add", "a.txt"]);
        git(repo, &["commit", "-m", "init"]);
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();

        let snap = change_context(repo).unwrap();
        assert!(snap.dirty);
        assert!(snap.files.iter().any(|(p, _)| p == "a.txt"));
        assert!(snap.patch.contains("two") || snap.patch.contains("a.txt"));
    }

    #[test]
    fn recent_subjects_are_newest_first_without_merges_and_empty_when_unborn() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init", "-b", "main"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
        assert_eq!(recent_subjects(repo, 5).unwrap(), Vec::<String>::new());

        git(repo, &["commit", "--allow-empty", "-m", "First"]);
        git(repo, &["switch", "-c", "side"]);
        git(repo, &["commit", "--allow-empty", "-m", "Side work"]);
        git(repo, &["switch", "main"]);
        git(
            repo,
            &["commit", "--allow-empty", "-m", "Second\n\nBody text"],
        );
        git(repo, &["merge", "--no-ff", "-m", "Merge side", "side"]);

        let subjects = recent_subjects(repo, 2).unwrap();
        assert_eq!(subjects.len(), 2);
        assert!(!subjects.iter().any(|s| s.starts_with("Merge")));
        assert!(!subjects.iter().any(|s| s.contains("Body text")));
        assert_eq!(recent_subjects(repo, 10).unwrap().len(), 3);
    }

    #[test]
    fn patch_budget_can_end_inside_a_multibyte_character() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "base\n").unwrap();
        git(repo, &["add", "a.txt"]);
        git(repo, &["commit", "-m", "base"]);

        for staged in [false, true] {
            for character in ['é', '界', '🦀'] {
                git(repo, &["reset", "--quiet"]);
                std::fs::write(repo.join("a.txt"), "MARKER\n").unwrap();
                let patch = run_git(Some(repo), &["diff", "--"]).unwrap().stdout;
                let prefix = patch.find("+MARKER").unwrap() + 1;
                let text = format!(
                    "{}{}\n",
                    "a".repeat(MAX_PATCH_BYTES - prefix - 1),
                    character
                );
                std::fs::write(repo.join("a.txt"), text).unwrap();
                if staged {
                    git(repo, &["add", "a.txt"]);
                }
                let (patch, truncated) = collect_patch(repo).unwrap();
                assert!(truncated);
                assert_eq!(patch.len(), MAX_PATCH_BYTES - 1);
            }
        }
    }

    #[test]
    fn commit_stages_and_records_message() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(repo, &["add", "a.txt"]);
        git(repo, &["commit", "-m", "init"]);
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();

        let sha = commit(repo, "fix: update a").unwrap();
        assert!(!sha.is_empty());
        let snap = change_context(repo).unwrap();
        assert!(!snap.dirty);
    }
}
