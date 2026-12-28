//! Passive domain and cell-grid replica, with no VT engine (ADR-011).
//! [`Store`] holds a snapshot; [`CellGrid::apply_delta`] enforces sequencing
//! and returns [`DeltaOutcome`] when the caller must reattach.

use std::sync::Arc;

use domain::{
    AgentProfile, Cursor, ExternalAgentSession, Project, ProjectAction, ProjectGroup,
    ProviderUsage, PtySize, PullRequestState, Row, Session, ShareRule, TermModes, TerminalDelta,
    TerminalSnapshot, Workspace, WorktreeIgnore,
};
use protocol::{ProviderInfo, Response};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeltaOutcome {
    /// `delta.seq == last_seq + 1`: the delta was applied and `last_seq`
    /// advanced.
    Applied,
    /// `delta.seq <= last_seq`: a duplicate/reordered delta, discarded.
    Stale,
    /// `delta.seq > last_seq + 1`: discarded; reattach to obtain a fresh snapshot.
    NeedsResync,
}

#[derive(Clone, Debug, Default)]
pub struct Store {
    /// Organizational groups shown above projects in the sidebar.
    pub project_groups: Vec<ProjectGroup>,
    pub projects: Vec<Project>,
    pub workspaces: Vec<Workspace>,
    pub sessions: Vec<Session>,
    /// Read-only agent sessions discovered on disk (e.g. Claude Code
    /// transcripts) that the daemon did not launch. Refreshed on each snapshot.
    pub external_agents: Vec<ExternalAgentSession>,
    pub providers: Vec<ProviderInfo>,
    /// In provider then name order.
    pub agent_profiles: Vec<AgentProfile>,
    /// In application order.
    pub worktree_shares: Vec<ShareRule>,
    pub worktree_ignores: Vec<WorktreeIgnore>,
    /// In display order.
    pub project_actions: Vec<ProjectAction>,
    pub app_state: Vec<(String, String)>,
    /// Latest usage per account: a provider reports one
    /// reading for its default login and one per profile that moved its config
    /// directory. Empty until a provider that declares a usage source reports.
    pub usage: Vec<ProviderUsage>,
    /// Complete cached pull-request state from the daemon.
    pub pull_requests: PullRequestState,
    /// Active orchestration runs from the snapshot.
    pub runs: Vec<domain::orchestration::RunView>,
    /// Every spec run, oldest first.
    pub spec_runs: Vec<domain::spec_run::model::SpecRunView>,
}

impl Store {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply_snapshot(&mut self, response: Response) {
        match response {
            Response::Snapshot {
                project_groups,
                projects,
                workspaces,
                sessions,
                providers,
                agent_profiles,
                worktree_shares,
                worktree_ignores,
                project_actions,
                app_state,
                external_agents,
                pull_requests,
                runs,
                spec_runs,
                usage,
            } => {
                self.project_groups = project_groups;
                self.projects = projects;
                self.workspaces = workspaces;
                self.sessions = sessions;
                self.providers = providers;
                self.agent_profiles = agent_profiles;
                self.worktree_shares = worktree_shares;
                self.worktree_ignores = worktree_ignores;
                self.project_actions = project_actions;
                self.app_state = app_state;
                self.external_agents = external_agents;
                self.pull_requests = *pull_requests;
                self.runs = runs;
                self.spec_runs = spec_runs;
                self.usage = usage;
            }
            _ => {
                tracing::warn!("apply_snapshot called with a non-Snapshot response");
            }
        }
    }
}

/// A passive terminal replica (ADR-011).
#[derive(Clone, Debug)]
pub struct CellGrid {
    /// The `rows` visible lines of the grid.
    pub visible: Vec<Row>,
    /// Total number of lines currently in the daemon's scrollback.
    pub scrollback_len: u64,
    pub scrollback_generation: u64,
    /// Cursor position and shape at `last_seq`.
    pub cursor: Cursor,
    /// Terminal modes (alt screen, mouse, ...) at `last_seq`.
    pub modes: TermModes,
    /// The sequence of the last snapshot/delta applied.
    pub last_seq: u64,
    /// The PTY size the grid was last sized to.
    pub size: PtySize,
    /// The latest terminal-reported (OSC 0/2) title, if any.
    pub title: Option<String>,
}

impl CellGrid {
    #[must_use]
    pub fn from_snapshot(snapshot: &TerminalSnapshot) -> Self {
        Self {
            visible: snapshot.visible.clone(),
            scrollback_len: snapshot.scrollback_len,
            scrollback_generation: snapshot.scrollback_generation,
            cursor: snapshot.cursor,
            modes: snapshot.modes,
            last_seq: snapshot.seq,
            size: snapshot.size,
            title: snapshot.title.clone(),
        }
    }

    /// Discard stale deltas; a sequence gap requires reattachment.
    ///
    /// - `seq <= last_seq`  → [`DeltaOutcome::Stale`] (discarded).
    /// - `seq == last_seq+1` → [`DeltaOutcome::Applied`]: damaged rows overwrite
    ///   `visible` by index, `scrollback_len`/`scrollback_generation` take the
    ///   delta's values, and cursor/modes/`last_seq` update.
    /// - `seq > last_seq+1`  → [`DeltaOutcome::NeedsResync`]: a gap; nothing is
    ///   applied and the caller must re-attach.
    /// - a damaged row outside the replica's current geometry →
    ///   [`DeltaOutcome::NeedsResync`]: a resize raced the replica; applying only
    ///   the rows that still fit would leave a permanently torn frame.
    #[must_use]
    pub fn apply_delta(&mut self, delta: &TerminalDelta) -> DeltaOutcome {
        if delta.seq <= self.last_seq {
            return DeltaOutcome::Stale;
        }
        if delta.seq > self.last_seq + 1 {
            return DeltaOutcome::NeedsResync;
        }

        if let Some((index, _)) = delta
            .rows
            .iter()
            .find(|(index, _)| usize::from(*index) >= self.visible.len())
        {
            tracing::warn!(
                index = *index,
                rows = self.visible.len(),
                seq = delta.seq,
                "terminal delta does not match replica geometry; requesting resync"
            );
            return DeltaOutcome::NeedsResync;
        }

        if delta.patches.iter().any(|patch| {
            self.visible.get(usize::from(patch.line)).is_none_or(|row| {
                usize::from(patch.first)
                    .checked_add(patch.row.cells.len())
                    .is_none_or(|end| end > row.cells.len())
            })
        }) {
            return DeltaOutcome::NeedsResync;
        }
        for (index, row) in &delta.rows {
            let i = *index as usize;
            self.visible[i] = row.clone();
        }
        for patch in &delta.patches {
            let row = &mut self.visible[usize::from(patch.line)];
            let first = usize::from(patch.first);
            Arc::make_mut(&mut row.cells)[first..first + patch.row.cells.len()]
                .clone_from_slice(&patch.row.cells);
            row.wrapped = patch.row.wrapped;
        }
        self.scrollback_len = delta.scrollback_len;
        self.scrollback_generation = delta.scrollback_generation;
        self.cursor = delta.cursor;
        self.modes = delta.modes;
        self.last_seq = delta.seq;
        DeltaOutcome::Applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use domain::{
        AgentProviderId, Project, ProjectId, PullRequest, PullRequestRelations, PullRequestState,
        ReviewDecision, Timestamp,
    };
    use std::path::PathBuf;

    fn sample_usage(provider: &str, used_percent: u8) -> ProviderUsage {
        ProviderUsage {
            provider_id: AgentProviderId::new(provider),
            profile_id: None,
            windows: vec![domain::UsageWindow {
                used_percent,
                window: "5h".to_string(),
                resets_at: None,
            }],
            collected_at: Timestamp::now(),
        }
    }

    fn sample_project(name: &str) -> Project {
        Project {
            id: ProjectId::new(),
            project_group_id: None,
            name: name.to_string(),
            icon: None,
            icon_image: None,
            root_path: PathBuf::from(format!("/home/dev/{name}")),
            git_root: None,
            created_at: Timestamp::now(),
            last_opened_at: Timestamp::now(),
        }
    }

    fn sample_pull_request_state(title: &str) -> PullRequestState {
        let now = Timestamp::now();
        PullRequestState {
            pull_requests: vec![PullRequest {
                project_id: Some(ProjectId::new()),
                repository: "forge/forge-node".to_string(),
                host: "github.com".to_string(),
                number: 42,
                title: title.to_string(),
                body: "Description".to_string(),
                body_truncated: false,
                url: "https://github.com/forge/forge-node/pull/42".to_string(),
                author: "octocat".to_string(),
                base_ref: "main".to_string(),
                head_ref: "feature/pull-requests".to_string(),
                is_draft: false,
                review_decision: Some(ReviewDecision::Approved),
                labels: vec![],
                assignees: vec![],
                review_requests: vec![],
                additions: 10,
                deletions: 2,
                changed_files: 3,
                comment_count: 1,
                created_at: now,
                updated_at: now,
                relations: PullRequestRelations {
                    assigned: false,
                    review_requested: true,
                    authored: false,
                },
            }],
            refreshed_at: Some(now),
            ..PullRequestState::default()
        }
    }

    fn snapshot(
        seq: u64,
        cols: u16,
        rows: u16,
        scrollback_len: u64,
        tail: usize,
    ) -> TerminalSnapshot {
        TerminalSnapshot {
            scrollback_generation: 0,
            seq,
            size: PtySize {
                cols,
                rows,
                pixel_width: 0,
                pixel_height: 0,
            },
            visible: vec![Row::blank(cols); rows as usize],
            scrollback_tail: vec![Row::blank(cols); tail],
            scrollback_len,
            cursor: Cursor::default(),
            modes: TermModes::default(),
            title: None,
        }
    }

    fn delta(seq: u64, rows: Vec<(u16, Row)>, scrollback_len: u64) -> TerminalDelta {
        TerminalDelta {
            patches: Vec::new(),
            scrollback_len,
            scrollback_generation: 0,
            seq,
            rows,
            scrolled_lines: 0,
            cursor: Cursor::default(),
            modes: TermModes::default(),
        }
    }

    #[test]
    fn snapshot_populates_domain_lists() {
        let mut store = Store::new();
        let project = sample_project("forge");
        let pull_requests = sample_pull_request_state("Snapshot PR");
        let response = Response::Snapshot {
            project_groups: vec![],
            projects: vec![project.clone()],
            workspaces: vec![],
            sessions: vec![],
            providers: vec![],
            agent_profiles: vec![],
            worktree_shares: vec![],
            project_actions: vec![],
            worktree_ignores: vec![],
            app_state: vec![("sidebar_width".to_string(), "280".to_string())],
            external_agents: vec![],
            pull_requests: Box::new(pull_requests.clone()),
            runs: vec![],
            spec_runs: Vec::new(),
            usage: vec![sample_usage("claude", 40)],
        };
        store.apply_snapshot(response);
        assert_eq!(store.projects, vec![project]);
        assert_eq!(store.app_state.len(), 1);
        assert_eq!(store.pull_requests, pull_requests);
        assert_eq!(store.usage.len(), 1);
        assert_eq!(store.usage[0].windows[0].used_percent, 40);
    }

    #[test]
    fn cellgrid_sequence_rules_match_10_5() {
        let mut grid = CellGrid::from_snapshot(&snapshot(5, 4, 3, 0, 0));
        assert_eq!(grid.last_seq, 5);

        // seq <= last_seq → stale, nothing changes.
        assert_eq!(grid.apply_delta(&delta(5, vec![], 0)), DeltaOutcome::Stale);
        assert_eq!(grid.last_seq, 5);

        // seq > last_seq + 1 → gap, not applied.
        assert_eq!(
            grid.apply_delta(&delta(7, vec![], 0)),
            DeltaOutcome::NeedsResync
        );
        assert_eq!(grid.last_seq, 5);

        // seq == last_seq + 1 → applied: damaged row at index 1, history length 2.
        let mut damaged = Row::blank(4);
        Arc::make_mut(&mut damaged.cells)[0].text = "X".into();
        assert_eq!(
            grid.apply_delta(&delta(6, vec![(1u16, damaged)], 2)),
            DeltaOutcome::Applied
        );
        assert_eq!(grid.last_seq, 6);
        assert_eq!(grid.scrollback_len, 2);
        assert_eq!(grid.visible[1].cells[0].text.as_str(), "X");
        // Untouched rows stay blank.
        assert_eq!(grid.visible[0].cells[0].text.as_str(), " ");
    }

    #[test]
    fn cellgrid_geometry_mismatch_requests_an_atomic_resync() {
        let mut grid = CellGrid::from_snapshot(&snapshot(5, 4, 3, 7, 0));
        let before = grid.clone();
        let mut damaged = Row::blank(4);
        Arc::make_mut(&mut damaged.cells)[0].text = "new geometry".into();

        assert_eq!(
            grid.apply_delta(&delta(6, vec![(3, damaged)], 7)),
            DeltaOutcome::NeedsResync
        );
        assert_eq!(grid.last_seq, before.last_seq);
        assert_eq!(grid.scrollback_len, before.scrollback_len);
        assert_eq!(grid.visible, before.visible);
    }

    #[test]
    fn a_column_patch_updates_only_the_named_cells() {
        let mut grid = CellGrid::from_snapshot(&snapshot(5, 4, 3, 0, 0));
        let mut patch_row = Row::blank(2);
        Arc::make_mut(&mut patch_row.cells)[0].text = "A".into();
        Arc::make_mut(&mut patch_row.cells)[1].text = "B".into();
        let mut next = delta(6, vec![], 0);
        next.patches = vec![domain::CellPatch {
            line: 1,
            first: 1,
            row: patch_row,
        }];
        assert_eq!(grid.apply_delta(&next), DeltaOutcome::Applied);
        assert_eq!(grid.visible[1].cells[0].text.as_str(), " ");
        assert_eq!(grid.visible[1].cells[1].text.as_str(), "A");
        assert_eq!(grid.visible[1].cells[2].text.as_str(), "B");
        assert_eq!(grid.visible[1].cells[3].text.as_str(), " ");
    }
}
