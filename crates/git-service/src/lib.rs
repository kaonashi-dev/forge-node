//! Git and worktree operations on the system `git` CLI (ADR-008).
//!
//! Local commands use [`run_git`] with a 30 s timeout; network commands use
//! [`run_git_network`] with a separate budget and noninteractive SSH policy.
//! Neither runs inside a user PTY. Results are crate-local; the daemon maps
//! Git output into domain objects.

pub mod blob;
pub mod change;
pub mod command;
pub mod diff;
pub mod github;
pub mod marks;
pub mod rebase;
pub mod remote;
pub mod repository;
pub mod worktree;

pub use blob::read_blobs;
pub use change::{
    change_context, commit, push, recent_subjects, switch_new_branch, ChangeSnapshot, MAX_FILES,
    MAX_PATCH_BYTES,
};
pub use command::{
    run_git, run_git_bounded, run_git_network, run_git_prefix, GitError, GitOutput,
    GIT_NETWORK_TIMEOUT, GIT_TIMEOUT,
};
pub use diff::{
    change_summary, changed_lines, commit_count, commit_messages, commit_range_diff,
    commits_between, commits_since, snapshot_tree, working_tree_diff, ChangeSummaryLine,
    CommitEntry, CommitMessage, CommitMessages, FileChange, FileDiff, SummaryOfChanges,
    WorkingTreeDiff, DIFF_CONTEXT_LINES, MAX_DIFF_BYTES, MAX_DIFF_FILES, MAX_FILE_PATCH_BYTES,
    MAX_MESSAGE_BODY_BYTES, MAX_MESSAGE_COMMITS, MAX_SUMMARY_COMMITS,
};
pub use github::{
    create_pull_request, create_pull_request_with_cli, fetch_merge_context_with_cli,
    fetch_pull_request_with_cli, issue_markdown, list_pull_requests, list_pull_requests_with_cli,
    merge_pull_request_with_cli, parse_remote_url, GitHubCli, GitHubPullRequest, GitHubRepo,
    MergeContextRead, PullRequest, PullRequestLabel, PullRequestLifecycle, PullRequestPage,
    PullRequestReviewDecision, SinglePullRequest, GH_TIMEOUT, MAX_COMMIT_BODY_BYTES, MAX_PR_BODY,
};
pub use marks::{
    file_hunk, file_marks, hunk_at, marks_from_hunks, Hunk, Mark, MarkKind, MAX_DETAIL_LINES,
};
pub use rebase::{
    abort as abort_sequencer, continue_sequencer, mark_resolved, state as sequencer_state,
    Conflict, Continued, Sequencer, SequencerState, MAX_CONFLICTS,
};
pub use remote::{
    default_remote, delete_pull_request_refs, fetch, fetch_pull_request, has_remote,
    network_failure, FetchOutcome, FetchedPullRequest, PullRequestSource,
};
pub use repository::{
    changed_paths, commit_exists, common_dir, compare_base, current_branch, default_branch,
    discover_root, head_commit, ignored_paths, is_tracked, list_branches, list_refs, list_remotes,
    list_worktrees, merge_base, object_exists, set_local_excludes, short_commit, status,
    tree_entries, IgnoredPath, RefEntry, RepoStatus, WorktreeEntry,
};
pub use worktree::{
    create, move_worktree, precheck_remove, prune, remove, sequencer_in_progress, slugify,
    unique_slug, validate_branch_name, Force, RemovePrechecks,
};
