//! Per-file working-tree patches for the GUI's diff view.
//!
//! The sibling of [`crate::change`], and deliberately not the same thing:
//! `change_context` produces *one* bounded blob for a commit-message draft, while this
//! module produces one patch per file, with its own stats, for a human to
//! review. Both are read-only and local, so both stay on [`run_git`].
//!
//! The command set is the one a diff viewer actually needs, and it is chosen
//! to keep the subprocess count flat rather than linear in the number of
//! changed files: `status` names them, `numstat` counts them, and a **single**
//! `diff --patch` produces every tracked patch at once, split afterwards on
//! its own `diff --git ` markers. Only untracked files cost a process each,
//! because git has no batch form for them — `--no-index` takes one pair of
//! paths.
//!
//! Both entry points take an optional base. Against `HEAD` the file list comes
//! from `status`; against an older commit it has to come from
//! `diff --name-status`, because `status` cannot see a path that a commit
//! changed and left clean. [`change_summary`] is the patchless form, and it
//! stays flat even for untracked files: a panel that refreshes itself must not
//! cost a process per file the agent creates.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use crate::command::{
    run_git, run_git_bounded, run_git_prefix, run_git_with_index, GitError, GitOutput,
};
use crate::repository::current_branch;

/// Context lines around each hunk.
///
/// Wider than git's own default of three: this feeds a window, not a terminal
/// pager, and a reviewer reading a hunk in a GUI has the room for it.
pub const DIFF_CONTEXT_LINES: u32 = 12;

/// Ceiling for a caller-supplied context width. Past it a hunk is the whole
/// file, and the request would be sizing git's output with a wire number.
pub const MAX_DIFF_CONTEXT_LINES: u32 = 200;

/// Soft ceiling for the whole diff, across every file.
pub const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;

/// Soft ceiling for one file's patch.
pub const MAX_FILE_PATCH_BYTES: usize = 256 * 1024;

/// Soft ceiling for how many changed files are described.
pub const MAX_DIFF_FILES: usize = 500;

/// Most of a path-listing command held before it is cut and the result is
/// marked truncated. Far above 500 paths, so the file cap is what normally
/// stops the parse; this only bounds a repository whose output is pathological.
const MAX_PATH_LIST_BYTES: usize = 4 * 1024 * 1024;

/// Most one batched `diff --patch` may write before it is abandoned for
/// narrower reads. The batch covers every changed path, not only the ones the
/// budgets keep, so this bounds the peak rather than the answer.
const MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// What happened to one path, as a diff viewer needs to label it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChange {
    /// The path is new: untracked, or added to the index.
    Added,
    /// The path exists on both sides.
    Modified,
    /// The path is gone from the working tree.
    Deleted,
    /// The path is unmerged: a stopped rebase, merge or cherry-pick left both
    /// sides in it. It stops being one the moment it is staged, so nothing
    /// caches this — see [`crate::rebase`].
    Conflicted,
}

/// One changed path and the patch that describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    /// Repository-relative path, exactly as git spells it.
    pub path: String,
    /// How the path changed.
    pub status: FileChange,
    /// Added lines.
    pub additions: u32,
    /// Removed lines.
    pub deletions: u32,
    /// Unified patch text, or empty when there is nothing to show.
    pub patch: String,
    /// Whether git reported the content as binary.
    pub binary: bool,
    /// Whether the patch was dropped for exceeding a budget. A patch is never
    /// cut in half: half a patch is not a patch, so it is dropped whole and
    /// the viewer says so.
    pub truncated: bool,
}

/// Everything uncommitted in one checkout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkingTreeDiff {
    /// Current branch, when not detached.
    pub branch: Option<String>,
    /// Changed paths in git's own order, capped at [`MAX_DIFF_FILES`].
    pub files: Vec<FileDiff>,
    /// Whether files were dropped from the list, or a patch from a file.
    pub truncated: bool,
}

/// Collect the working-tree diff of `repo` with `context` lines around each
/// hunk.
///
/// "Working tree" means everything not committed: staged, unstaged and
/// untracked, against `HEAD`. A repository with no commits yet has no `HEAD`
/// to compare with, so every path is treated as new.
///
/// `base` widens that to "everything since a commit", which is what a session
/// asks for: its own commits count as its changes. It also changes where the
/// file list comes from — see [`changed_paths`].
///
/// # Errors
/// [`GitError::CommandFailed`] when git cannot describe the working tree at
/// all. A single file whose patch git refuses to produce is reported with an
/// empty patch instead of failing the whole read: one unreadable path must not
/// cost the user the other forty.
pub fn working_tree_diff(
    repo: &Path,
    base: Option<&str>,
    context: u32,
) -> Result<WorkingTreeDiff, GitError> {
    let context = context.min(MAX_DIFF_CONTEXT_LINES);
    // A recorded base is itself a commit, so it proves there is history to
    // diff against even where `HEAD` alone would not.
    let head = base.is_some() || has_head(repo);
    let revs = [base.unwrap_or("HEAD")];
    let (entries, truncated) = changed_paths(repo, base)?;
    assemble(repo, entries, truncated, &revs, head, context)
}

/// Collect the committed diff from `base` to `head`, ignoring the working tree.
///
/// What a pull request would show: two commits, so uncommitted and untracked
/// paths are not part of it. Callers wanting GitHub's three-dot view pass the
/// merge base as `base`.
///
/// # Errors
/// [`GitError::CommandFailed`] when git cannot be run.
pub fn commit_range_diff(
    repo: &Path,
    base: &str,
    head: &str,
    context: u32,
) -> Result<WorkingTreeDiff, GitError> {
    let context = context.min(MAX_DIFF_CONTEXT_LINES);
    let revs = [base, head];
    let (entries, truncated) = named_paths(repo, &revs)?;
    assemble(repo, entries, truncated, &revs, true, context)
}

/// Write `paths` as they are in the working tree, over the checkout's index,
/// into a tree object, leaving that index untouched; a path left out keeps its
/// indexed version. [`commit_range_diff`] from a base to the returned oid reads
/// the change again exactly as it was. `scratch` holds the throwaway index and
/// is removed before returning.
///
/// The tree is unreachable, so a `git gc` may prune it once
/// `gc.pruneExpire` (two weeks by default) has passed.
///
/// # Errors
/// [`GitError::Io`] if the index cannot be copied, [`GitError::CommandFailed`]
/// if git refuses a path or the tree.
pub fn snapshot_tree(repo: &Path, paths: &[&str], scratch: &Path) -> Result<String, GitError> {
    match crate::command::git_path(repo, "index") {
        Some(index) => {
            std::fs::copy(index, scratch)?;
        }
        None => {
            let _ = std::fs::remove_file(scratch);
        }
    }
    let written = write_snapshot(repo, paths, scratch);
    let _ = std::fs::remove_file(scratch);
    written
}

fn literal(paths: &[&str]) -> Vec<String> {
    paths
        .iter()
        .map(|path| format!(":(literal){path}"))
        .collect()
}

/// `add -A` refuses a pathspec that matches nothing, and a path in neither
/// the working tree nor the index is already absent from the tree.
fn write_snapshot(repo: &Path, paths: &[&str], index: &Path) -> Result<String, GitError> {
    let (mut present, gone): (Vec<&str>, Vec<&str>) = paths
        .iter()
        .partition(|path| repo.join(path).symlink_metadata().is_ok());
    if !gone.is_empty() {
        let specs = literal(&gone);
        let mut args = vec!["ls-files", "-z", "--cached", "--"];
        args.extend(specs.iter().map(String::as_str));
        let out = run_git_with_index(repo, index, &args)?.ok(&args)?;
        let indexed: Vec<&str> = out.stdout.split('\0').collect();
        present.extend(gone.into_iter().filter(|path| indexed.contains(path)));
    }
    if !present.is_empty() {
        let specs = literal(&present);
        let mut args = vec!["add", "-A", "--"];
        args.extend(specs.iter().map(String::as_str));
        run_git_with_index(repo, index, &args)?.ok(&args)?;
    }
    let args = ["write-tree"];
    let out = run_git_with_index(repo, index, &args)?.ok(&args)?;
    Ok(out.stdout_trimmed().to_string())
}

fn assemble(
    repo: &Path,
    entries: Vec<Entry>,
    mut truncated: bool,
    revs: &[&str],
    head: bool,
    context: u32,
) -> Result<WorkingTreeDiff, GitError> {
    let branch = current_branch(repo).ok().flatten();
    truncated |= entries.len() > MAX_DIFF_FILES;
    let entries: Vec<Entry> = entries.into_iter().take(MAX_DIFF_FILES).collect();

    let stats = if head {
        numstat(repo, revs)?
    } else {
        HashMap::new()
    };
    let mut batch = if head {
        batch_patches(repo, revs, context, &entries, &stats)
    } else {
        Batch::default()
    };

    let mut total = 0usize;
    let mut files = Vec::with_capacity(entries.len());
    for entry in entries {
        let fetched = if entry.untracked || !head {
            untracked_patch(repo, &entry.path, context)
        } else if let Some(ranges) = batch.chunks.remove(&entry.path) {
            Patch::Text(batch.slice(&ranges))
        } else if batch.over_budget.contains(&entry.path) || total >= MAX_DIFF_BYTES {
            Patch::OverBudget
        } else {
            // git listed the path but the batch did not describe it: ask for
            // that one file rather than showing the user an empty diff.
            tracked_patch(repo, revs, &entry.path, context)
        };

        let stat = stats.get(&entry.path).copied();
        let (patch, binary, counted) = match fetched {
            Patch::Text(patch) => {
                let over_budget =
                    patch.len() > MAX_FILE_PATCH_BYTES || total + patch.len() > MAX_DIFF_BYTES;
                // `numstat` is the authority when it saw the file; an untracked
                // one it never saw is judged by what git wrote in the patch.
                let binary = stat.map_or_else(|| is_binary_patch(&patch), |(_, _, b)| b);
                let counted = stat.map_or_else(|| count_changed_lines(&patch), |(a, d, _)| (a, d));
                let kept = (!over_budget).then(|| patch.into_owned());
                (kept, binary, counted)
            }
            // Only a text patch outgrows the budget; git's binary notice is a
            // line. An untracked file's patch adds every line it has.
            Patch::OverBudget => match stat {
                Some((additions, deletions, binary)) => (None, binary, (additions, deletions)),
                None if entry.untracked || !head => {
                    (None, false, (untracked_lines(repo, &entry.path).0, 0))
                }
                None => (None, false, (0, 0)),
            },
        };
        let (additions, deletions) = counted;
        let over_budget = patch.is_none();
        match &patch {
            Some(patch) => total += patch.len(),
            None => truncated = true,
        }

        files.push(FileDiff {
            path: entry.path,
            status: entry.status,
            additions,
            deletions,
            patch: patch.unwrap_or_default(),
            binary,
            truncated: over_budget,
        });
    }

    tracing::debug!(target: "git", files = files.len(), truncated, "diff.working_tree");
    Ok(WorkingTreeDiff {
        branch,
        files,
        truncated,
    })
}

/// One line of `git status --porcelain`.
struct Entry {
    path: String,
    status: FileChange,
    untracked: bool,
}

fn has_head(repo: &Path) -> bool {
    const ARGS: [&str; 3] = ["rev-parse", "--verify", "HEAD"];
    run_git(Some(repo), &ARGS).is_ok_and(|out| out.success())
}

/// Every path git considers changed, untracked ones included, in git's order.
///
/// `-z` is what makes this safe: a path with a space, a quote or a newline is
/// delimited by a NUL instead of being shell-quoted, so no unescaping is
/// needed and no path is silently mangled. `--no-renames` keeps one record per
/// path, which is what a per-file viewer can display.
fn changed_paths(repo: &Path, base: Option<&str>) -> Result<(Vec<Entry>, bool), GitError> {
    let (mut entries, mut truncated) = match base {
        // `status` only ever describes the working tree against `HEAD`.
        // Against an older base it would miss every path a commit changed
        // and left clean, which is most of what a session did.
        Some(base) => named_paths(repo, &[base])?,
        None => (Vec::new(), false),
    };
    let mut seen: HashSet<String> = entries.iter().map(|entry| entry.path.clone()).collect();
    let (status, status_cut) = status_paths(repo)?;
    truncated |= status_cut;
    for entry in status {
        // With a base, `status` is only here for the untracked files git's
        // own `diff` cannot see; everything else it would say is already
        // covered, and covered against the right side.
        if base.is_some() && !entry.untracked {
            continue;
        }
        if !seen.insert(entry.path.clone()) {
            continue;
        }
        if entries.len() > MAX_DIFF_FILES {
            truncated = true;
            break;
        }
        entries.push(entry);
    }
    Ok((entries, truncated))
}

/// Everything that differs between `revs`, in git's order: one rev compares
/// with the working tree, two compare commits.
fn named_paths(repo: &Path, revs: &[&str]) -> Result<(Vec<Entry>, bool), GitError> {
    let args = diff_args(
        &["--no-ext-diff", "--no-renames", "--name-status", "-z"],
        revs,
        ".",
    );
    let (out, cut) = run_git_prefix(Some(repo), &args, MAX_PATH_LIST_BYTES)?;
    if !cut && !out.success() {
        // An unreachable base is the caller's problem to report, not a
        // reason to fail the read: it falls back and says which base it used.
        return Ok((Vec::new(), false));
    }
    // A cut buffer may end mid-record; keep only complete NUL-terminated ones.
    let stdout = complete_records(&out.stdout, cut);

    // With `-z` the status letter and the path are two separate NUL fields,
    // which is what makes a path with a newline in it survive the trip.
    let mut entries = Vec::new();
    let mut truncated = cut;
    let mut fields = stdout.split('\0');
    while let (Some(code), Some(path)) = (fields.next(), fields.next()) {
        if code.is_empty() || path.is_empty() {
            continue;
        }
        if entries.len() > MAX_DIFF_FILES {
            truncated = true;
            break;
        }
        entries.push(Entry {
            path: path.to_string(),
            status: classify_name_status(code),
            untracked: false,
        });
    }
    Ok((entries, truncated))
}

/// One letter of `diff --name-status`, in the viewer's vocabulary.
fn classify_name_status(code: &str) -> FileChange {
    match code.chars().next() {
        Some('A') => FileChange::Added,
        Some('D') => FileChange::Deleted,
        Some('U') => FileChange::Conflicted,
        _ => FileChange::Modified,
    }
}

/// Every path git's `status` considers changed, untracked ones included.
fn status_paths(repo: &Path) -> Result<(Vec<Entry>, bool), GitError> {
    const ARGS: [&str; 7] = [
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--no-renames",
        "-z",
        "--",
        ".",
    ];
    let (out, cut) = run_git_prefix(Some(repo), &ARGS, MAX_PATH_LIST_BYTES)?;
    let out = if cut { out } else { out.ok(&ARGS)? };
    let stdout = complete_records(&out.stdout, cut);

    let mut entries = Vec::new();
    let mut truncated = cut;
    for record in stdout.split('\0') {
        // `XY <path>`: two status columns, a space, then the path.
        if record.len() < 4 {
            continue;
        }
        if entries.len() > MAX_DIFF_FILES {
            truncated = true;
            break;
        }
        let (code, path) = record.split_at(3);
        let path = path.to_string();
        if path.is_empty() {
            continue;
        }
        let untracked = code.starts_with("??");
        entries.push(Entry {
            path,
            status: classify(code),
            untracked,
        });
    }
    Ok((entries, truncated))
}

/// Drop a trailing partial record from a prefix capture.
fn complete_records(bytes: &str, cut: bool) -> &str {
    if !cut {
        return bytes;
    }
    match bytes.rfind('\0') {
        Some(end) => &bytes[..=end],
        None => "",
    }
}

/// Map a porcelain `XY` pair onto what the viewer shows.
///
/// The working tree is what is on screen, so its column decides: a path staged
/// as added and then deleted on disk (`AD`) is gone, and calling it "added"
/// would offer the user a file that is not there.
fn classify(code: &str) -> FileChange {
    let mut chars = code.chars();
    let index = chars.next().unwrap_or(' ');
    let worktree = chars.next().unwrap_or(' ');
    // Unmerged first: `DU`, `UD` and `AA` all read as an ordinary delete or add
    // on one column, and calling a live conflict "deleted" offers the reviewer
    // a resolution that would throw one side away.
    if index == 'U'
        || worktree == 'U'
        || (index == 'A' && worktree == 'A')
        || (index == 'D' && worktree == 'D')
    {
        return FileChange::Conflicted;
    }
    if worktree == 'D' || (worktree == ' ' && index == 'D') {
        return FileChange::Deleted;
    }
    if index == 'A' || index == '?' || worktree == '?' {
        return FileChange::Added;
    }
    FileChange::Modified
}

/// `path -> (additions, deletions, binary)` for everything tracked.
fn numstat(repo: &Path, revs: &[&str]) -> Result<HashMap<String, (u32, u32, bool)>, GitError> {
    let args = diff_args(
        &["--no-ext-diff", "--no-renames", "--numstat", "-z"],
        revs,
        ".",
    );
    let (out, cut) = run_git_prefix(Some(repo), &args, MAX_PATH_LIST_BYTES)?;
    if !cut && !out.success() {
        return Ok(HashMap::new());
    }
    let stdout = complete_records(&out.stdout, cut);

    let mut stats = HashMap::new();
    for record in stdout.split('\0') {
        if stats.len() > MAX_DIFF_FILES {
            break;
        }
        // `<added>\t<deleted>\t<path>`, and `-` in place of a count is git's
        // way of saying "binary, there are no lines to count".
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let binary = added == "-" || deleted == "-";
        stats.insert(
            path.to_string(),
            (
                added.parse().unwrap_or(0),
                deleted.parse().unwrap_or(0),
                binary,
            ),
        );
    }
    Ok(stats)
}

/// A path's patch, or the proof that it was over budget without holding it.
enum Patch<'a> {
    Text(Cow<'a, str>),
    OverBudget,
}

/// Every tracked patch git wrote in one subprocess: the text once, and where
/// each path's chunks sit in it, so only the patches that are kept are copied.
#[derive(Default)]
struct Batch {
    text: String,
    chunks: HashMap<String, Vec<Range<usize>>>,
    /// Paths `numstat` already proves over the per-file budget.
    over_budget: HashSet<String>,
}

impl Batch {
    fn slice(&self, ranges: &[Range<usize>]) -> Cow<'_, str> {
        match ranges {
            [range] => Cow::Borrowed(&self.text[range.clone()]),
            _ => Cow::Owned(
                ranges
                    .iter()
                    .map(|range| &self.text[range.clone()])
                    .collect(),
            ),
        }
    }
}

/// Every tracked patch in as few subprocesses as the budget allows.
///
/// Best effort on purpose: a batch that fails leaves the caller one bounded
/// command per file, which is slower but still correct. A batch that outgrows
/// [`MAX_BATCH_BYTES`] is retried once over only the listed paths, minus those
/// whose `numstat` proves them over the per-file budget — a changed line is at
/// least its sign and its newline, so `2 × (added + deleted)` bytes is a floor
/// on its patch.
fn batch_patches(
    repo: &Path,
    revs: &[&str],
    context: u32,
    entries: &[Entry],
    stats: &HashMap<String, (u32, u32, bool)>,
) -> Batch {
    let unified = format!("--unified={context}");
    let flags = ["--patch", "--no-ext-diff", "--no-renames", unified.as_str()];
    match run_batch(repo, &diff_args(&flags, revs, ".")) {
        Ok(Some(batch)) => return batch,
        Ok(None) => {}
        Err(()) => return Batch::default(),
    }

    let mut over_budget = HashSet::new();
    let mut paths = Vec::new();
    for entry in entries.iter().filter(|entry| !entry.untracked) {
        let lines = stats.get(&entry.path).map_or(0, |(added, deleted, _)| {
            u64::from(*added) + u64::from(*deleted)
        });
        if lines.saturating_mul(2) > MAX_FILE_PATCH_BYTES as u64 {
            over_budget.insert(entry.path.clone());
        } else {
            paths.push(entry.path.as_str());
        }
    }
    let mut batch = if paths.is_empty() {
        Batch::default()
    } else {
        // Named paths are paths, not patterns: a `*` in a file name must not
        // widen the batch back to the whole tree.
        let mut args = vec!["--literal-pathspecs", "diff"];
        args.extend_from_slice(&flags);
        args.extend_from_slice(revs);
        args.push("--");
        args.extend(paths);
        run_batch(repo, &args).ok().flatten().unwrap_or_default()
    };
    batch.over_budget = over_budget;
    batch
}

/// `Ok(None)` when the batch outgrew [`MAX_BATCH_BYTES`]; `Err` when git could
/// not produce it at all.
fn run_batch(repo: &Path, args: &[&str]) -> Result<Option<Batch>, ()> {
    match run_git_bounded(Some(repo), args, MAX_BATCH_BYTES) {
        Ok(out) if out.success() => Ok(Some(split_patch(out.stdout))),
        Err(GitError::OutputLimit { .. }) => Ok(None),
        _ => Err(()),
    }
}

fn diff_args<'a>(flags: &[&'a str], revs: &[&'a str], path: &'a str) -> Vec<&'a str> {
    let mut args = Vec::with_capacity(flags.len() + revs.len() + 3);
    args.push("diff");
    args.extend_from_slice(flags);
    args.extend_from_slice(revs);
    args.extend(["--", path]);
    args
}

/// Split a multi-file patch on its `diff --git ` markers.
fn split_patch(text: String) -> Batch {
    let starts: Vec<usize> = line_offsets(&text)
        .filter(|(_, line)| line.starts_with("diff --git "))
        .map(|(index, _)| index)
        .collect();
    let mut chunks: HashMap<String, Vec<Range<usize>>> = HashMap::new();
    for (position, start) in starts.iter().enumerate() {
        let end = starts.get(position + 1).copied().unwrap_or(text.len());
        let Some(path) = path_from_chunk(&text[*start..end]) else {
            continue;
        };
        chunks.entry(path).or_default().push(*start..end);
    }
    Batch {
        text,
        chunks,
        over_budget: HashSet::new(),
    }
}

/// `(byte offset, line)` for every line of `text`.
fn line_offsets(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    text.split_inclusive('\n').map(move |line| {
        let start = offset;
        offset += line.len();
        (start, line.trim_end_matches('\n'))
    })
}

/// The path one chunk of a multi-file patch describes.
///
/// `+++ b/<path>` first, because it is the side that still exists and it is
/// never abbreviated; `--- a/<path>` for a deletion, where the `+++` line is
/// `/dev/null`. The `diff --git` header is the last resort: for a path with a
/// space it is genuinely ambiguous, which is why git puts the same information
/// on two unambiguous lines below it.
fn path_from_chunk(chunk: &str) -> Option<String> {
    let mut fallback = None;
    for (_, line) in line_offsets(chunk) {
        if let Some(rest) = line.strip_prefix("+++ ") {
            if rest != "/dev/null" {
                return Some(strip_prefix(rest));
            }
        } else if let Some(rest) = line.strip_prefix("--- ") {
            if rest != "/dev/null" {
                fallback = Some(strip_prefix(rest));
            }
        } else if line.starts_with("@@") {
            break;
        }
    }
    fallback.or_else(|| {
        let header = chunk.lines().next()?.strip_prefix("diff --git ")?;
        let separator = header.find(" b/")?;
        Some(strip_prefix(&header[separator + 1..]))
    })
}

/// Drop git's `a/` / `b/` diff prefix.
fn strip_prefix(path: &str) -> String {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
        .to_string()
}

/// One tracked file's patch, for when the batch did not cover it.
fn tracked_patch(repo: &Path, revs: &[&str], path: &str, context: u32) -> Patch<'static> {
    let unified = format!("--unified={context}");
    let mut args = vec!["--literal-pathspecs"];
    args.extend(diff_args(
        &["--patch", "--no-ext-diff", "--no-renames", &unified],
        revs,
        path,
    ));
    match run_git_bounded(Some(repo), &args, MAX_FILE_PATCH_BYTES) {
        Ok(out) if out.success() => Patch::Text(Cow::Owned(out.stdout)),
        Err(GitError::OutputLimit { .. }) => Patch::OverBudget,
        _ => Patch::Text(Cow::Borrowed("")),
    }
}

/// An untracked file's patch, produced against `/dev/null`.
///
/// `--no-index` exits **1** when the two inputs differ, which for a new file is
/// always. That is the success case here, so only a status above 1 — git's own
/// error range — is treated as a failure.
fn untracked_patch(repo: &Path, path: &str, context: u32) -> Patch<'static> {
    let unified = format!("--unified={context}");
    let args = [
        "diff",
        "--no-index",
        "--patch",
        "--no-ext-diff",
        "--no-renames",
        &unified,
        "--",
        "/dev/null",
        path,
    ];
    match run_git_bounded(Some(repo), &args, MAX_FILE_PATCH_BYTES) {
        Ok(GitOutput { stdout, status, .. }) if status == 0 || status == 1 => {
            Patch::Text(Cow::Owned(stdout))
        }
        Err(GitError::OutputLimit { .. }) => Patch::OverBudget,
        _ => Patch::Text(Cow::Borrowed("")),
    }
}

fn is_binary_patch(patch: &str) -> bool {
    patch
        .lines()
        .any(|line| line.starts_with("Binary files ") || line.starts_with("GIT binary patch"))
}

/// `(additions, deletions)` read off a patch, for the files `numstat` never
/// covers — the untracked ones.
fn count_changed_lines(patch: &str) -> (u32, u32) {
    let mut additions = 0;
    let mut deletions = 0;
    let mut in_hunk = false;
    for line in patch.lines() {
        if line.starts_with("@@") {
            in_hunk = true;
            continue;
        }
        if !in_hunk {
            continue;
        }
        match line.as_bytes().first() {
            Some(b'+') => additions += 1,
            Some(b'-') => deletions += 1,
            _ => {}
        }
    }
    (additions, deletions)
}

// ---------------------------------------------------------------- summary ---

/// How many commits a summary lists before it says "and more".
pub const MAX_SUMMARY_COMMITS: usize = 50;

/// How many bytes of an untracked file are read to count its lines.
///
/// A summary needs a number, not the file. Reading a capped prefix keeps the
/// subprocess count flat — the alternative is one `--no-index` per untracked
/// path — and a file bigger than this reports what it counted and says so.
const MAX_UNTRACKED_SCAN_BYTES: u64 = 256 * 1024;

/// One changed path, without its patch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeSummaryLine {
    pub path: String,
    pub status: FileChange,
    pub additions: u32,
    pub deletions: u32,
    pub binary: bool,
}

/// One commit between a base and `HEAD`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitEntry {
    pub short_id: String,
    pub subject: String,
}

/// What changed since a base, counted rather than rendered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SummaryOfChanges {
    pub branch: Option<String>,
    pub files: Vec<ChangeSummaryLine>,
    pub commits: Vec<CommitEntry>,
    pub commit_count: u32,
    pub truncated: bool,
}

/// Everything that changed since `base`, with no patches.
///
/// Four subprocesses whatever the number of changed files — `name-status`,
/// `status`, `numstat` and `log` — because this is what a panel beside a live
/// terminal refreshes on its own, and a per-file cost there would scale with
/// the work the agent is doing. Untracked additions are counted from a capped
/// read rather than a fifth process per file.
///
/// # Errors
/// [`GitError::CommandFailed`] when git cannot describe the working tree.
pub fn change_summary(repo: &Path, base: Option<&str>) -> Result<SummaryOfChanges, GitError> {
    let branch = current_branch(repo).ok().flatten();
    let head = base.is_some() || has_head(repo);
    let (entries, cut) = changed_paths(repo, base)?;
    let mut truncated = cut || entries.len() > MAX_DIFF_FILES;
    let entries: Vec<Entry> = entries.into_iter().take(MAX_DIFF_FILES).collect();

    let stats = if head {
        numstat(repo, &[base.unwrap_or("HEAD")])?
    } else {
        HashMap::new()
    };

    let mut files = Vec::with_capacity(entries.len());
    for entry in entries {
        // `numstat` is the authority wherever it saw the path. It never sees an
        // untracked one, which is what the capped read below is for.
        let (additions, deletions, binary) = match stats.get(&entry.path) {
            Some(&stat) => stat,
            None if entry.untracked => {
                let (lines, capped) = untracked_lines(repo, &entry.path);
                truncated |= capped;
                (lines, 0, false)
            }
            None => (0, 0, false),
        };
        files.push(ChangeSummaryLine {
            path: entry.path,
            status: entry.status,
            additions,
            deletions,
            binary,
        });
    }

    let (commits, commit_count) = match base {
        Some(base) if head => commits_since(repo, base),
        _ => (Vec::new(), 0),
    };
    truncated |= commits.len() < commit_count as usize;

    tracing::debug!(target: "git", files = files.len(), commit_count, truncated, "diff.summary");
    Ok(SummaryOfChanges {
        branch,
        files,
        commits,
        commit_count,
        truncated,
    })
}

/// `(lines, capped)` for an untracked file, read no further than the cap.
///
/// `metadata()` before the read, and a `take` on the reader: the size is a
/// number off the filesystem and is clamped before anything is allocated, not
/// after a 4 GB file is already resident.
fn untracked_lines(repo: &Path, path: &str) -> (u32, bool) {
    use std::io::Read;

    let full = repo.join(path);
    let Ok(meta) = std::fs::metadata(&full) else {
        return (0, false);
    };
    if !meta.is_file() {
        return (0, false);
    }
    let capped = meta.len() > MAX_UNTRACKED_SCAN_BYTES;
    let Ok(file) = std::fs::File::open(&full) else {
        return (0, false);
    };
    let mut buffer = Vec::with_capacity(meta.len().min(MAX_UNTRACKED_SCAN_BYTES) as usize);
    if file
        .take(MAX_UNTRACKED_SCAN_BYTES)
        .read_to_end(&mut buffer)
        .is_err()
    {
        return (0, capped);
    }
    let newlines = u32::try_from(bytecount(&buffer, b'\n')).unwrap_or(u32::MAX);
    // A last line with no trailing newline is still a line.
    let trailing = u32::from(!buffer.is_empty() && buffer.last() != Some(&b'\n'));
    (newlines.saturating_add(trailing), capped)
}

fn bytecount(haystack: &[u8], needle: u8) -> usize {
    haystack.iter().filter(|byte| **byte == needle).count()
}

/// [`commits_between`] `base` and `HEAD`.
#[must_use]
pub fn commits_since(repo: &Path, base: &str) -> (Vec<CommitEntry>, u32) {
    commits_between(repo, base, "HEAD")
}

/// `(the newest commits, how many there are)` in `base..head`.
///
/// The list is capped at [`MAX_SUMMARY_COMMITS`]; the count is not, so a
/// caller can say "and 40 more" without holding all of them.
#[must_use]
pub fn commits_between(repo: &Path, base: &str, head: &str) -> (Vec<CommitEntry>, u32) {
    let range = format!("{base}..{head}");
    let limit = format!("-n{}", MAX_SUMMARY_COMMITS + 1);
    let args = [
        "log",
        "--no-color",
        "--format=%h%x00%s",
        "-z",
        &limit,
        &range,
    ];
    let Ok(out) = run_git(Some(repo), &args) else {
        return (Vec::new(), 0);
    };
    if !out.success() {
        return (Vec::new(), 0);
    }

    let mut entries = Vec::new();
    for record in out.stdout.split('\0') {
        // `-z` separates records, and `%x00` separates the two fields inside
        // one, so a record is `<short id>` and the next is `<subject>`.
        if record.is_empty() {
            continue;
        }
        entries.push(record.to_string());
    }

    let mut commits = Vec::new();
    let mut fields = entries.into_iter();
    while let (Some(short_id), Some(subject)) = (fields.next(), fields.next()) {
        commits.push(CommitEntry {
            short_id,
            subject: subject.trim_start_matches('\n').to_string(),
        });
    }

    let count = u32::try_from(commits.len()).unwrap_or(u32::MAX);
    commits.truncate(MAX_SUMMARY_COMMITS);
    (commits, count)
}

/// Most commits [`commit_messages`] reads, newest first.
pub const MAX_MESSAGE_COMMITS: usize = 50;
/// Bytes of one commit body [`commit_messages`] keeps.
pub const MAX_MESSAGE_BODY_BYTES: usize = 4 * 1024;
/// Bytes of `git log` output [`commit_messages`] reads before it stops the command.
const MAX_MESSAGES_OUTPUT_BYTES: usize = 256 * 1024;

/// One non-merge commit's message, its body cut to [`MAX_MESSAGE_BODY_BYTES`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitMessage {
    pub short_id: String,
    pub subject: String,
    pub body: String,
    pub body_truncated: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommitMessages {
    /// Oldest first.
    pub commits: Vec<CommitMessage>,
    /// Older commits in the range were not read: past [`MAX_MESSAGE_COMMITS`]
    /// or past the output budget.
    pub more: bool,
}

/// The messages of the non-merge commits in `base..head`, subject and body,
/// the newest [`MAX_MESSAGE_COMMITS`] at most.
///
/// # Errors
/// As [`run_git_prefix`], and [`GitError::CommandFailed`] when `git log` exits non-zero.
pub fn commit_messages(repo: &Path, base: &str, head: &str) -> Result<CommitMessages, GitError> {
    let range = format!("{base}..{head}");
    let limit = format!("-n{}", MAX_MESSAGE_COMMITS + 1);
    let args = [
        "log",
        "--no-color",
        "--no-merges",
        "-z",
        "--format=%h%x00%s%x00%b",
        &limit,
        &range,
        "--",
    ];
    let (out, cut) = run_git_prefix(Some(repo), &args, MAX_MESSAGES_OUTPUT_BYTES)?;
    let out = if cut { out } else { out.ok(&args)? };
    // `-z` ends every record with a NUL and `%x00` separates its three fields,
    // so whatever follows the last NUL is a field the prefix cut. A cut body
    // keeps its record: otherwise one huge newest body would hide every message.
    let mut fields: Vec<&str> = out.stdout.split('\0').collect();
    let partial = fields.pop();
    let cut_body = cut && fields.len() % 3 == 2;
    if cut_body {
        fields.extend(partial);
    }
    let mut commits: Vec<CommitMessage> = fields
        .chunks_exact(3)
        .map(|record| {
            let body = record[2].trim_end();
            let kept = clip_utf8(body, MAX_MESSAGE_BODY_BYTES);
            CommitMessage {
                short_id: record[0].to_owned(),
                subject: record[1].to_owned(),
                body: kept.to_owned(),
                body_truncated: kept.len() < body.len(),
            }
        })
        .collect();
    if let Some(last) = commits.last_mut().filter(|_| cut_body) {
        last.body_truncated = true;
    }
    let more = cut || commits.len() > MAX_MESSAGE_COMMITS;
    commits.truncate(MAX_MESSAGE_COMMITS);
    commits.reverse();
    Ok(CommitMessages { commits, more })
}

fn clip_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// How many commits `base..HEAD` holds, without listing them.
///
/// One subprocess per call, so a caller with many bases caps how many it
/// asks about rather than letting the count scale with the session list.
#[must_use]
pub fn commit_count(repo: &Path, base: &str) -> u32 {
    let range = format!("{base}..HEAD");
    let args = ["rev-list", "--count", &range];
    let Ok(out) = run_git(Some(repo), &args) else {
        return 0;
    };
    if !out.success() {
        return 0;
    }
    out.stdout_trimmed().parse().unwrap_or(0)
}

/// Most `changed_lines` reads of `git diff -U0`; past it the answer is refused, not guessed.
const MAX_CHANGED_LINES_BYTES: usize = 1024 * 1024;

/// New-side `(first, last)` lines of each path that changed from `from` to `to`, both
/// commit-ish or tree oids. A pure deletion marks the line it sits after.
///
/// # Errors
/// A failed `git diff`, or output over 1 MiB.
pub fn changed_lines(
    repo: &Path,
    from: &str,
    to: &str,
    paths: &[&str],
) -> Result<HashMap<String, Vec<(u32, u32)>>, GitError> {
    let mut args = vec!["diff", "-U0", "--no-color", "--no-ext-diff", from, to, "--"];
    args.extend(paths);
    let out = run_git_bounded(Some(repo), &args, MAX_CHANGED_LINES_BYTES)?.ok(&args)?;
    let mut changed: HashMap<String, Vec<(u32, u32)>> = HashMap::new();
    let mut current: Option<String> = None;
    for line in out.stdout.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            current = Some(path.to_owned());
        } else if line.starts_with("+++ ") {
            current = None;
        } else if let (Some(path), Some(rest)) = (&current, line.strip_prefix("@@ -")) {
            let Some(new) = rest.split_whitespace().find(|part| part.starts_with('+')) else {
                continue;
            };
            let mut parts = new[1..].splitn(2, ',');
            let Some(start) = parts.next().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            let count = parts.next().map_or(Some(1), |n| n.parse::<u32>().ok());
            let range = match count {
                Some(0) => (start.max(1), start + 1),
                Some(count) => (start, start + count - 1),
                None => continue,
            };
            changed.entry(path.clone()).or_default().push(range);
        }
    }
    Ok(changed)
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

    fn repo_with_commit(repo: &Path) {
        git(repo, &["init"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        git(repo, &["add", "a.txt"]);
        git(repo, &["commit", "-m", "init"]);
    }

    #[test]
    fn changed_lines_reports_new_side_ranges_per_path() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        std::fs::write(repo.join("a.txt"), "one\nTWO\nthree\nfour\n").unwrap();
        std::fs::write(repo.join("b.txt"), "b\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "change"]);
        let changed = changed_lines(repo, "HEAD~1", "HEAD", &[]).unwrap();
        assert_eq!(changed["a.txt"], vec![(2, 2), (4, 4)]);
        assert_eq!(changed["b.txt"], vec![(1, 1)]);
        let only_a = changed_lines(repo, "HEAD~1", "HEAD", &["a.txt"]).unwrap();
        assert!(!only_a.contains_key("b.txt"));
    }

    #[test]
    fn a_commit_range_ignores_the_working_tree() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        git(repo, &["branch", "-M", "main"]);
        git(repo, &["checkout", "-b", "feature"]);
        std::fs::write(repo.join("b.txt"), "new\n").unwrap();
        git(repo, &["add", "b.txt"]);
        git(repo, &["commit", "-m", "add b"]);
        std::fs::write(repo.join("a.txt"), "uncommitted\n").unwrap();
        std::fs::write(repo.join("c.txt"), "untracked\n").unwrap();

        let base = crate::repository::compare_base(repo, None).expect("main resolves");
        assert_eq!(base, "main");
        let diff = commit_range_diff(repo, &base, "HEAD", 3).unwrap();
        let paths: Vec<&str> = diff.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["b.txt"]);
        assert_eq!(diff.files[0].status, FileChange::Added);
        assert_eq!(diff.files[0].additions, 1);
        assert!(diff.files[0].patch.contains("+new"));
    }

    #[test]
    fn a_modified_file_carries_its_own_patch_and_counts() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        std::fs::write(repo.join("a.txt"), "one\nTWO\nthree\n").unwrap();

        let diff = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        assert_eq!(diff.files.len(), 1);
        let file = &diff.files[0];
        assert_eq!(file.path, "a.txt");
        assert_eq!(file.status, FileChange::Modified);
        assert_eq!((file.additions, file.deletions), (1, 1));
        assert!(file.patch.contains("+TWO"));
        assert!(file.patch.contains("-two"));
        assert!(!diff.truncated);
    }

    /// Over budget is decided by the bounded capture, so the patch is never
    /// resident, and the count still says how much the file adds.
    #[test]
    fn an_untracked_file_over_budget_is_flagged_and_counted_without_its_patch() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        let lines = MAX_FILE_PATCH_BYTES / 4;
        std::fs::write(repo.join("big.log"), "abc\n".repeat(lines) + "tail").unwrap();

        let diff = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        let big = diff
            .files
            .iter()
            .find(|file| file.path == "big.log")
            .unwrap();
        assert!(big.truncated && diff.truncated);
        assert!(big.patch.is_empty());
        assert!(!big.binary);
        assert_eq!(
            big.additions,
            u32::try_from(MAX_UNTRACKED_SCAN_BYTES / 4).unwrap(),
            "the count is a floor of the scanned prefix"
        );
        assert_eq!(big.deletions, 0);
    }

    /// A batch past its own budget is retried without the file `numstat`
    /// already proves too big, so the small patch beside it still arrives.
    #[test]
    fn a_batch_over_its_budget_keeps_the_patches_that_fit() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        std::fs::write(repo.join("huge.txt"), "x\n".repeat(MAX_BATCH_BYTES / 2 + 1)).unwrap();
        std::fs::write(repo.join("a.txt"), "one\nTWO\nthree\n").unwrap();

        let diff = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        let huge = diff
            .files
            .iter()
            .find(|file| file.path == "huge.txt")
            .unwrap();
        assert!(huge.truncated && huge.patch.is_empty());
        assert_eq!(
            huge.additions as u64,
            MAX_UNTRACKED_SCAN_BYTES / 2,
            "the count is a floor of the scanned prefix"
        );
        let small = diff.files.iter().find(|file| file.path == "a.txt").unwrap();
        assert!(small.patch.contains("+TWO"), "{small:?}");
        assert!(!small.truncated);
    }

    #[test]
    fn a_wire_sized_context_width_is_clamped_before_git_sees_it() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        let numbered = |middle: &str| -> String {
            (0..1000)
                .map(|n| {
                    if n == 500 {
                        format!("{middle}\n")
                    } else {
                        format!("line {n}\n")
                    }
                })
                .collect()
        };
        std::fs::write(repo.join("a.txt"), numbered("line 500")).unwrap();
        git(repo, &["add", "a.txt"]);
        git(repo, &["commit", "-m", "long"]);
        std::fs::write(repo.join("a.txt"), numbered("CHANGED")).unwrap();

        let diff = working_tree_diff(repo, None, u32::MAX).unwrap();

        let patch = &diff.files[0].patch;
        assert!(patch.contains("+CHANGED"));
        assert!(patch.contains("line 400"), "inside the clamp window");
        assert!(
            !patch.contains("line 100\n"),
            "outside it: not the whole file"
        );
    }

    #[test]
    fn staged_unstaged_and_untracked_all_appear() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        std::fs::write(repo.join("staged.txt"), "s\n").unwrap();
        git(repo, &["add", "staged.txt"]);
        std::fs::write(repo.join("a.txt"), "one\ntwo\nfour\n").unwrap();
        std::fs::write(repo.join("new.txt"), "fresh\n").unwrap();

        let diff = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        let paths: Vec<&str> = diff.files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"staged.txt"), "{paths:?}");
        assert!(paths.contains(&"a.txt"), "{paths:?}");
        assert!(paths.contains(&"new.txt"), "{paths:?}");

        // An untracked file has no `numstat`, so its counts come off the patch.
        let new = diff.files.iter().find(|f| f.path == "new.txt").unwrap();
        assert_eq!(new.status, FileChange::Added);
        assert_eq!((new.additions, new.deletions), (1, 0));
        assert!(new.patch.contains("+fresh"));
    }

    #[test]
    fn a_deleted_file_is_reported_as_deleted() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        std::fs::remove_file(repo.join("a.txt")).unwrap();

        let diff = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        assert_eq!(diff.files[0].status, FileChange::Deleted);
        assert_eq!(diff.files[0].deletions, 3);
    }

    #[test]
    fn a_repository_without_commits_treats_everything_as_new() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        git(repo, &["init"]);
        git(repo, &["config", "user.email", "t@example.com"]);
        git(repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();

        let diff = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].status, FileChange::Added);
        assert!(diff.files[0].patch.contains("+one"));
    }

    #[test]
    fn a_path_with_a_space_survives_the_round_trip() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        std::fs::write(repo.join("two words.txt"), "hello\n").unwrap();
        git(repo, &["add", "two words.txt"]);
        git(repo, &["commit", "-m", "add"]);
        std::fs::write(repo.join("two words.txt"), "goodbye\n").unwrap();

        let diff = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        assert_eq!(diff.files[0].path, "two words.txt");
        assert!(diff.files[0].patch.contains("+goodbye"));
    }

    #[test]
    fn a_multi_file_patch_splits_by_path() {
        let text = "diff --git a/one.rs b/one.rs\n\
                    index 111..222 100644\n\
                    --- a/one.rs\n\
                    +++ b/one.rs\n\
                    @@ -1 +1 @@\n\
                    -a\n\
                    +b\n\
                    diff --git a/two.rs b/two.rs\n\
                    deleted file mode 100644\n\
                    --- a/two.rs\n\
                    +++ /dev/null\n\
                    @@ -1 +0,0 @@\n\
                    -gone\n";
        let batch = split_patch(text.to_owned());
        assert_eq!(batch.chunks.len(), 2);
        assert!(batch.slice(&batch.chunks["one.rs"]).contains("+b"));
        assert!(batch.slice(&batch.chunks["two.rs"]).contains("-gone"));
    }

    #[test]
    fn the_worktree_column_decides_what_a_status_pair_means() {
        assert_eq!(classify("?? "), FileChange::Added);
        assert_eq!(classify("A  "), FileChange::Added);
        assert_eq!(classify("AD "), FileChange::Deleted);
        assert_eq!(classify("D  "), FileChange::Deleted);
        assert_eq!(classify(" M "), FileChange::Modified);
        assert_eq!(classify("MM "), FileChange::Modified);
    }

    /// The trap this whole `base` path exists for: `status` cannot see a file
    /// that a commit changed and left clean, so against a base the file list
    /// has to come from `diff --name-status` or the session's own commits
    /// vanish from its diff.
    #[test]
    fn a_base_sees_what_a_commit_changed_and_left_clean() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        let base = crate::repository::head_commit(repo).unwrap();

        std::fs::write(repo.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        git(repo, &["commit", "-am", "change a"]);

        // Nothing is dirty, so the working-tree read is empty…
        let clean = working_tree_diff(repo, None, DIFF_CONTEXT_LINES).unwrap();
        assert!(clean.files.is_empty());

        // …but the change is still what this session did.
        let since = working_tree_diff(repo, Some(&base), DIFF_CONTEXT_LINES).unwrap();
        assert_eq!(since.files.len(), 1);
        assert_eq!(since.files[0].path, "a.txt");
        assert_eq!(since.files[0].status, FileChange::Modified);
        assert!(since.files[0].patch.contains("+TWO"));
    }

    #[test]
    fn more_changed_files_than_the_cap_are_reported_as_truncated() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        let base = crate::repository::head_commit(repo).unwrap();
        for index in 0..MAX_DIFF_FILES + 5 {
            std::fs::write(repo.join(format!("file-{index}.txt")), "one\n").unwrap();
        }
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-m", "many files"]);
        let head = crate::repository::head_commit(repo).unwrap();

        let diff = commit_range_diff(repo, &base, &head, DIFF_CONTEXT_LINES).unwrap();
        assert_eq!(diff.files.len(), MAX_DIFF_FILES);
        assert!(diff.truncated);
    }

    #[test]
    fn a_summary_counts_commits_and_untracked_lines_without_patches() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        let base = crate::repository::head_commit(repo).unwrap();

        std::fs::write(repo.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        git(repo, &["commit", "-am", "change a"]);
        std::fs::write(repo.join("new.txt"), "x\ny\n").unwrap();

        let summary = change_summary(repo, Some(&base)).unwrap();
        assert_eq!(summary.commit_count, 1);
        assert_eq!(summary.commits[0].subject, "change a");

        let mut paths: Vec<&str> = summary.files.iter().map(|f| f.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["a.txt", "new.txt"]);

        let tracked = summary.files.iter().find(|f| f.path == "a.txt").unwrap();
        assert_eq!((tracked.additions, tracked.deletions), (1, 1));
        // Untracked files are never in `numstat`; the capped read is what counts
        // them, and it counts a last line with no trailing newline too.
        let untracked = summary.files.iter().find(|f| f.path == "new.txt").unwrap();
        assert_eq!(untracked.additions, 2);
        assert_eq!(untracked.status, FileChange::Added);
        assert!(!summary.truncated);
    }

    #[test]
    fn a_summary_with_no_base_reports_the_working_tree_and_no_commits() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        std::fs::write(repo.join("a.txt"), "one\nTWO\nthree\n").unwrap();

        let summary = change_summary(repo, None).unwrap();
        assert_eq!(summary.commit_count, 0);
        assert!(summary.commits.is_empty());
        assert_eq!(summary.files.len(), 1);
        assert_eq!(
            (summary.files[0].additions, summary.files[0].deletions),
            (1, 1)
        );
    }

    #[test]
    fn commit_messages_read_bodies_oldest_first_without_merges_and_say_what_they_cut() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        git(repo, &["branch", "-M", "main"]);
        let base = crate::repository::head_commit(repo).unwrap();
        git(
            repo,
            &[
                "commit",
                "--allow-empty",
                "-m",
                "Add the flag",
                "-m",
                "It reads --dry-run.\n\nCo-authored-by: A <a@x>",
            ],
        );
        git(repo, &["checkout", "-qb", "side"]);
        git(repo, &["commit", "--allow-empty", "-m", "Side work"]);
        git(repo, &["checkout", "-q", "main"]);
        git(
            repo,
            &["merge", "--no-ff", "-q", "-m", "Merge side", "side"],
        );
        let long = format!("{}\u{e9}tail", "b".repeat(MAX_MESSAGE_BODY_BYTES - 1));
        git(
            repo,
            &["commit", "--allow-empty", "-m", "Long", "-m", &long],
        );

        let read = commit_messages(repo, &base, "HEAD").unwrap();
        let mut subjects: Vec<&str> = read.commits.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects.last(), Some(&"Long"), "oldest first");
        subjects.sort_unstable();
        assert_eq!(
            subjects,
            ["Add the flag", "Long", "Side work"],
            "the merge is left out"
        );
        let by = |subject: &str| read.commits.iter().find(|c| c.subject == subject).unwrap();
        assert_eq!(
            by("Add the flag").body,
            "It reads --dry-run.\n\nCo-authored-by: A <a@x>"
        );
        assert!(by("Side work").body.is_empty());
        assert!(by("Long").body_truncated);
        assert_eq!(
            by("Long").body.len(),
            MAX_MESSAGE_BODY_BYTES - 1,
            "cut before the split char"
        );
        assert!(!read.more);

        for n in 0..MAX_MESSAGE_COMMITS {
            git(repo, &["commit", "--allow-empty", "-qm", &format!("c{n}")]);
        }
        let read = commit_messages(repo, &base, "HEAD").unwrap();
        assert_eq!(read.commits.len(), MAX_MESSAGE_COMMITS);
        assert!(read.more);
        assert_eq!(
            read.commits.last().map(|c| c.subject.as_str()),
            Some("c49"),
            "the newest are kept"
        );
    }

    #[test]
    fn a_newest_body_past_the_output_budget_keeps_its_commit_clipped() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        repo_with_commit(repo);
        let base = crate::repository::head_commit(repo).unwrap();
        git(repo, &["commit", "--allow-empty", "-qm", "Older"]);
        let message = repo.join("message");
        std::fs::write(
            &message,
            format!("Huge\n\n{}", "x".repeat(MAX_MESSAGES_OUTPUT_BYTES + 1024)),
        )
        .unwrap();
        git(
            repo,
            &[
                "commit",
                "--allow-empty",
                "-q",
                "-F",
                message.to_str().unwrap(),
            ],
        );

        let read = commit_messages(repo, &base, "HEAD").unwrap();
        assert!(read.more, "the older commit was not read");
        assert_eq!(read.commits.len(), 1, "the huge body keeps its commit");
        let huge = &read.commits[0];
        assert_eq!(huge.subject, "Huge");
        assert!(huge.body_truncated);
        assert_eq!(huge.body.len(), MAX_MESSAGE_BODY_BYTES);
    }
}
