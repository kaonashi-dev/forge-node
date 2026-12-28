//! Merging a pull request from Forge: what the host is asked to do, and what
//! the merge message is drafted from.

use serde::{Deserialize, Serialize};

/// Longest subject a merge request carries; GitHub truncates past this anyway.
pub const MAX_MERGE_SUBJECT_BYTES: usize = 256;
/// Longest message body a merge request carries.
pub const MAX_MERGE_BODY_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum MergeMethod {
    #[default]
    Squash,
    Merge,
    Rebase,
}

impl MergeMethod {
    /// A rebase replays the commits as they are, so it carries no message.
    #[must_use]
    pub const fn takes_message(self) -> bool {
        !matches!(self, Self::Rebase)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeAuthor {
    pub name: String,
    pub email: String,
    pub login: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeCommit {
    pub headline: String,
    pub body: String,
    pub authors: Vec<MergeAuthor>,
}

/// What a merge message is drafted from, read from the host when the merge
/// dialog opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeContext {
    pub title: String,
    pub body: String,
    /// The pull request's author login.
    pub author: String,
    /// The head the message was drafted against; the merge is refused if it moved.
    pub head_oid: String,
    pub commits: Vec<MergeCommit>,
    /// Commits on the pull request; more than `commits.len()` when the read was capped.
    pub commits_total: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rebase_takes_no_message() {
        assert!(MergeMethod::Squash.takes_message());
        assert!(!MergeMethod::Rebase.takes_message());
    }
}
