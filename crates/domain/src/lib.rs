//! Shared serializable model: ids, projects, workspaces, sessions, agents,
//! and the terminal grid wire types.
//!
//! No I/O, Git, or PTY. Glossary: `docs/domain.md`.

pub mod action;
pub mod agent;
pub mod branch;
pub mod change;
pub mod commit_message;
pub mod conflict_prompt;
pub mod context;
pub mod diff;
pub mod editor_frame;
pub mod external;
pub mod file;
pub mod ids;
pub mod orchestration;
pub mod pr_merge;
pub mod pr_review;
pub mod pr_task;
pub mod project;
pub mod pull_request;
pub mod rebase;
pub mod review;
pub mod session;
pub mod share;
pub mod spec_run;
pub mod terminal;
pub mod usage;
pub mod workspace;
pub mod worktree_ignore;

// Re-export the most commonly used types at the crate root.
pub use action::{
    resolve_command, ActionKind, ActionPort, ActionReadiness, ActionReady, ActionRun, ActionSource,
    ActionSuggestion, ProjectAction, RepoActionsFile, ACTION_PORT_SPAN, MAX_ACTION_COMMAND_BYTES,
    MAX_ACTION_DEPENDENCIES, MAX_ACTION_LABEL_BYTES, MAX_PROJECT_ACTIONS, MAX_READY_PATTERN_BYTES,
    MAX_READY_TIMEOUT_SECS, PORT_PLACEHOLDER,
};
pub use agent::{
    AgentCapabilities, AgentDescriptor, AgentLaunchOptions, AgentProfile, ChildWorkspacePolicy,
    ConfigDirSpec, DetectionResult, DetectionStatus, EffortSpec, EffortSpelling, EnvSource,
    FlagSpec, LaunchAgentRequest, PromptStyle, ProviderUsage, PtySize, ResolvedEnvironment,
    ResumeStyle, ReviewStyle, SpawnSpec, StructuredReview, StructuredReviewStyle, UsageProbe,
    UsageSource, UsageWindow, VersionProbe, RESERVED_PROFILE_VARS,
};
pub use branch::{BranchRef, RefScope, Remote};
pub use change::{ChangeContext, ChangeFile};
pub use commit_message::{commit_message_prompt, CommitMessageDraft, MAX_RECENT_SUBJECTS};
pub use context::{
    ContextArtifactKind, ContextArtifactRef, ContextEnvelope, ContextKind, GitContextRef,
};
pub use diff::{
    BaseOrigin, BranchCompare, ChangeSummary, ChangeSummaryFile, CommitLine, DiffFile, DiffStatus,
    SessionChanges, WorkspaceDiff,
};
pub use editor_frame::{
    editor_modifiers, EditorDecoration, EditorDecorationKind, EditorFold, EditorFrame,
    EditorInputEvent, EditorKey, EditorMark, EditorPlace, EditorPointer, EditorRange, EditorRow,
    EditorScope, EditorSeverity, EditorSpan, MAX_EDITOR_INPUT_EVENTS, MAX_EDITOR_TEXT_BYTES,
};
pub use external::{
    ExternalAgentSession, ExternalSessionEntry, ExternalTranscript, TranscriptStore,
};
pub use file::{
    DirectoryListing, FileContents, FileEntry, FileKind, FileTree, ImageContents, SearchKind,
    SearchMatch, SearchResults, SymlinkTarget,
};
pub use ids::{
    AgentProfileId, AgentProviderId, AttemptId, ClientId, ContextId, ProjectActionId,
    ProjectGroupId, ProjectId, ReviewId, RunId, SessionId, ShareRuleId, SpecRunId, TaskId,
    TerminalId, Timestamp, WorkspaceId,
};
pub use pr_merge::{
    compose_merge_message, CoAuthors, MergeAuthor, MergeCommit, MergeContext, MergeMessage,
    MergeMethod,
};
pub use pr_review::{
    builtin_recipes, compose_review_prompt, explainer_path, recipe_or_default, ReviewRecipe,
    CUSTOM_RECIPE, SHOW_ME_RECIPE,
};
pub use pr_task::{
    agent_prompt, branch_step, effective_system_prompt, BranchFacts, BranchStep, CommitPlan,
    PullRequestDraft, DEFAULT_SYSTEM_PROMPT, MAX_DRAFT_FIELD_BYTES, MAX_PROMPT_PATCH,
};
pub use project::{
    is_icon_image_path, is_valid_icon, InvalidIcon, InvalidIconImage, Project, ProjectGroup,
    ICON_IMAGE_EXTENSIONS, MAX_ICON_CHARS, MAX_ICON_IMAGE_PATH_BYTES,
};
pub use pull_request::{
    PullRequest, PullRequestFailure, PullRequestFailureKind, PullRequestLabel,
    PullRequestRelations, PullRequestSource, PullRequestSourceStatus, PullRequestState,
    PullRequestViewer, ReviewDecision,
};
pub use rebase::{ConflictFile, RebaseState, SequencerOp};
pub use review::{
    Coverage, Diagram, DiagramEdge, DiagramKind, DiagramNode, EdgeKind, Explored, Finding,
    FindingDecision, FindingReaction, GraphFormat, GraphNode, GraphQuery, GraphStats, Hypothesis,
    HypothesisChoice, IntentCoverage, KbFile, Lineage, NodeKind, Reachability, ReachabilityKind,
    ReviewPreset, ReviewRequest, ReviewRule, ReviewRun, ReviewSettings, ReviewStage, ReviewStats,
    ReviewStatus, ReviewSuppression, ReviewTarget, ReviewerOptions, SandboxRun, SandboxTarget,
    SchemaVersion, Severity, SuppressionKind, Tier, TierLatency, Verdict, CUSTOM_PRESET,
    MAX_DECISION_REASON_BYTES, MAX_HYPOTHESIS_NAME,
};
pub use session::{
    ActivityEvidence, ActivityState, AgentActivity, ConversationTurn, EditorFind,
    EditorFindCommand, EditorState, Session, SessionConversation, SessionKind, SessionRole,
    SessionState, SessionTitle, SessionTranscript, TurnRole, MAX_EDITOR_FIND_PATTERN_BYTES,
    MAX_GRAPH_DEPTH,
};
pub use share::{
    ShareAction, ShareCandidate, ShareClass, ShareCleanup, ShareRule, ShareState, ShareStatusEntry,
    ShareStrategy, ShareTrigger, ShareVerb, MAX_SHARE_RULES,
};
pub use terminal::{
    Cell, CellFlags, CellPatch, Color, Cursor, CursorShape, Damage, MouseMode, Row, ScrollbackRows,
    TermModes, TerminalDelta, TerminalSnapshot, DEFAULT_SCROLLBACK_TAIL,
};
pub use usage::{
    AccountAnalytics, DailyUsage, ProviderAnalytics, TokenTotals, UsageAnalytics, MICROS_PER_USD,
};
pub use workspace::{Workspace, WorkspaceKind, WorkspaceStatus};
pub use worktree_ignore::{IgnoreScope, WorktreeIgnore, MAX_WORKTREE_IGNORES};
