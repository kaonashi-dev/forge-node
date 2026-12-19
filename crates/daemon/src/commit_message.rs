//! Drafting a commit message: the change and the repository's recent subjects
//! become one prompt for the `[commit_message]` agent CLI. Everything here runs
//! on the drafting thread, off the core lock: `git log` and the agent are
//! subprocesses.

use std::path::Path;

use domain::{ChangeContext, ChangeFile, CommitMessageDraft, ResolvedEnvironment};

use crate::config::CommitMessageConfig;

/// What a draft needs once the request has been accepted.
pub(crate) struct Drafter {
    pub provider: String,
    pub program: std::path::PathBuf,
    pub env: ResolvedEnvironment,
    pub config: CommitMessageConfig,
}

impl Drafter {
    /// # Errors
    /// What went wrong, in words for the person.
    pub(crate) fn draft(
        &self,
        workspace: &Path,
        context: &ChangeContext,
    ) -> Result<CommitMessageDraft, String> {
        let subjects = git_service::recent_subjects(workspace, domain::MAX_RECENT_SUBJECTS)
            .unwrap_or_default();
        let prompt = domain::commit_message_prompt(context, &subjects);
        let answer = agents::commit_message::draft(
            &self.provider,
            &self.program,
            &self.config.model,
            &self.env,
            &std::env::temp_dir(),
            &prompt,
            self.config.timeout(),
        )?;
        CommitMessageDraft::parse(&answer)
            .ok_or_else(|| format!("{} answered with no commit message", self.provider))
    }
}

/// Map a `git-service` snapshot into the wire [`ChangeContext`].
#[must_use]
pub fn context_from_snapshot(snap: git_service::ChangeSnapshot) -> ChangeContext {
    ChangeContext {
        branch: snap.branch,
        default_branch: snap.default_branch,
        dirty: snap.dirty,
        ahead: snap.ahead,
        behind: snap.behind,
        files: snap
            .files
            .into_iter()
            .map(|(path, status)| ChangeFile { path, status })
            .collect(),
        patch: snap.patch,
        truncated: snap.truncated,
    }
}
