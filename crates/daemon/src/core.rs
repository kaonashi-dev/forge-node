//! In-memory domain state, request dispatch, and the terminal-runtime methods
//! the PTY loop calls.
//!
//! Domain state lives behind one `Mutex<Inner>`; slow reads keep their own locks
//! (`external_agents`, `pull_requests`, `usage_stats`, `file_index`,
//! `editor_conflicts`) so they never queue behind it. Handlers are synchronous
//! and run via `spawn_blocking`, so the lock is never held across an `.await`.
//! Lock order is `inner` -> `registry` / `pending_notices`;
//! `editor_file_operations` is taken before `inner`, never from inside it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use agents::AgentRegistry;
use domain::{
    AgentActivity, AgentDescriptor, AgentProfile, AgentProfileId, AgentProviderId,
    ChildWorkspacePolicy, ContextArtifactRef, ContextEnvelope, ContextId, DetectionResult,
    DetectionStatus, EnvSource, IgnoreScope, LaunchAgentRequest, Project, ProjectAction,
    ProjectActionId, ProjectGroup, ProjectGroupId, ProjectId, PtySize, ResolvedEnvironment,
    ScrollbackRows, Session, SessionId, SessionKind, SessionRole, SessionState, SessionTitle,
    ShareCleanup, ShareRule, ShareRuleId, ShareStrategy, ShareTrigger, SpawnSpec, TerminalId,
    Timestamp, Workspace, WorkspaceId, WorkspaceKind, WorkspaceStatus, WorktreeIgnore,
    DEFAULT_SCROLLBACK_TAIL, MAX_GRAPH_DEPTH, MAX_SHARE_RULES, MAX_WORKTREE_IGNORES,
};
use persistence::Db;
use protocol::{
    ClientKind, DaemonEvent, DaemonStats, ErrorCode, NoticeLevel, ProtocolError, ProviderInfo,
    RemoveProjectPolicy, Request, Response, SendContextSpawn, SessionsByState, Signal,
};
use terminal_core::{AlacrittyEngine, DeltaBuilder, PtyBackend, TerminalEngine};

use crate::config::Config;
use crate::environment::ShellEnvironmentService;
use crate::paths::canonical_or_self;
use crate::shares::{self, apply as share_apply, ShareContext};
use crate::terminal::{pty_loop, TerminalRuntime};
use crate::terminfo::{self, TermSelection};
use crate::worktrees::{self, IgnoreRule, Known, Listed};

/// ADR-008: at most one `git status` per workspace every 2 s.
const GIT_STATUS_THROTTLE: Duration = Duration::from_secs(2);

/// Caps one `FetchScrollback` so a wire `u32` cannot materialise the grid.
const MAX_SCROLLBACK_FETCH: u32 = 4_096;

/// Caps the cells behind one `FetchScrollback`: 4 096 rows of a wide terminal
/// would not fit in one frame, and the encoder failing on it drops the
/// connection after the conversion already ran under the core lock. Fewer rows
/// than asked is an answer the client already handles.
const MAX_SCROLLBACK_FETCH_CELLS: u32 = 512 * 1024;

/// Caps notices queued before the first client connects.
const MAX_PENDING_NOTICES: usize = 64;

/// Lines a handoff capture reads back when the caller names no number.
const DEFAULT_TRANSCRIPT_LINES: u32 = 800;

/// Caps one capture so a wire `u32` cannot materialise the whole scrollback.
const MAX_TRANSCRIPT_LINES: u32 = 4_096;

/// Bytes a handoff capture returns when the caller names no number.
///
/// The prompt built from this becomes one trailing argv entry, and Linux caps
/// a single argument at 128 KiB (`MAX_ARG_STRLEN`). This leaves room for the
/// rest of the prompt inside that.
const DEFAULT_TRANSCRIPT_BYTES: u32 = 36_000;

/// Hard cap on one capture, well inside the smallest per-argument limit.
const MAX_TRANSCRIPT_BYTES: u32 = 96_000;

/// Longest ref name `GetBranchCompare` accepts off the wire.
const MAX_COMPARE_REF_BYTES: usize = 256;

pub(crate) struct Inner {
    pub(crate) db: Db,
    project_groups: HashMap<ProjectGroupId, ProjectGroup>,
    pub(crate) projects: HashMap<ProjectId, Project>,
    pub(crate) workspaces: HashMap<WorkspaceId, Workspace>,
    pub(crate) sessions: HashMap<SessionId, Session>,
    pub(crate) terminals: HashMap<TerminalId, TerminalRuntime>,
    pub(crate) agents: AgentRegistry,
    /// Provider then name — the order every launch menu shows.
    profiles: Vec<AgentProfile>,
    env: ShellEnvironmentService,
    /// Cached per provider so a single-provider refresh does not rerun `detect_all`.
    detections: HashMap<AgentProviderId, DetectionResult>,
    /// Already reported by the idle sweeper; one quiet spell produces one notice.
    idle_warned: HashSet<SessionId>,
    /// Provider session id this launch was resumed from. Runtime-only, like `terminal_id`.
    resumed_from: HashMap<SessionId, String>,
    /// Sessions launched in the provider's read-only mode. Startup also seeds
    /// it from persisted review runs, so a `persist_history` restart cannot
    /// make a reviewer writable.
    read_only: HashSet<SessionId>,
    /// Workspaces whose rows are being removed. Session creation refuses them
    /// under the same lock that sets this, closing the check-then-delete race.
    pub(crate) removing: HashSet<WorkspaceId>,
    launch_options: HashMap<SessionId, domain::AgentLaunchOptions>,
    pub(crate) pending_prompts: HashMap<SessionId, crate::prompts::PendingPrompt>,
    pub(crate) prompt_gates: HashMap<SessionId, Arc<Mutex<()>>>,
    /// Coalesces `FetchRemote` per project. The worker clears this on exit.
    fetching: HashSet<ProjectId>,
    /// Coalesces `CreatePullRequest` per workspace (push + `gh`).
    pub(crate) pr_opening: HashSet<WorkspaceId>,
    /// Workspaces with a commit-message draft in flight, coalesced like `pr_opening`.
    drafting: HashSet<WorkspaceId>,
    /// Background "Open PR" agents and the draft each has handed over, once
    /// it has; `submit_pull_request_draft` fills the slot instead of
    /// broadcasting. Runtime-only.
    pub(crate) pr_agents: HashMap<SessionId, Option<domain::PullRequestDraft>>,
    /// Queued or running reviews by slot: the workspace id, or `<workspace id>#pr<number>`
    /// for a pull request. The worker's guard releases its entry.
    pub(crate) reviews_running: HashMap<String, crate::review::RunningReview>,
    /// Reviews asked to stop, including ones a newer head superseded.
    pub(crate) review_cancel: HashSet<domain::ReviewId>,
    /// Review worker threads alive, superseded ones included; what
    /// `MAX_RUNNING_REVIEWS` bounds. Not cleared by a factory reset: each
    /// worker still releases its own claim when it ends.
    pub(crate) review_workers: usize,
    /// Workspaces with a `RunSandboxChecks` in flight; its guard clears the entry.
    pub(crate) sandboxes: HashSet<WorkspaceId>,
    /// Workspaces with a fix loop, and whether it was asked to stop.
    pub(crate) fix_loops: HashMap<WorkspaceId, bool>,
    /// The `RefreshPullRequests` in flight; one worker runs at a time.
    pr_refreshing: Option<crate::pull_requests::RefreshAsk>,
    /// The refresh that worker runs next, from an ask the running one does not answer.
    pr_refresh_next: Option<crate::pull_requests::RefreshAsk>,
    /// A `RefreshAgentDetection` worker is running.
    detecting: bool,
    /// A refresh arrived while `detecting`; the worker runs one more full pass
    /// instead of dropping it, since the running one may cover one provider.
    detect_again: bool,
    /// Coalesces `ApplyShares` per workspace. A second request rides
    /// the first one's run rather than queueing a second copy of it.
    provisioning: HashSet<WorkspaceId>,
    /// Last `git status` per workspace (ADR-008 throttle).
    status_checks: HashMap<WorkspaceId, Instant>,
    /// Last usage reading per *account* — one provider can report several
    /// `GetSnapshot` must not re-probe CLIs. Kept in probe order so
    /// a later reader does not reshuffle between sweeps.
    usage: Vec<domain::ProviderUsage>,
    /// Login-shell fallback notice, once per daemon rather than once per spawn.
    env_fallback_noticed: bool,
    /// Project worktree-ignore rules, keyed by project and loaded once.
    /// The rescan reads them without a query; `SetWorktreeIgnores` replaces a
    /// project's list in the same critical section as its rows.
    worktree_ignores: HashMap<ProjectId, Vec<WorktreeIgnore>>,
    /// Project actions in display order, loaded once and replaced with their
    /// rows, so `RunAction` decides under the lock without a query.
    pub(crate) project_actions: HashMap<ProjectId, Vec<ProjectAction>>,
    /// Wakes for tasks waiting on their dependencies; pinged on every session
    /// state or readiness change, non-blocking, and empty while none waits.
    pub(crate) task_waiters: Vec<flume::Sender<()>>,
    /// Tasks a client stopped, closed once they exit. Runtime-only.
    pub(crate) close_on_exit: HashSet<SessionId>,
    /// Live editor control ports. Runtime-only; dropped when the supervisor
    /// ends. A full queue answers busy rather than dropping a request_id.
    editors: HashMap<SessionId, crate::editor::CommandPort>,
    /// Read-only editors holding a file outside the checkout, by the id
    /// `definitions` minted for it. Runtime-only, like `editors`.
    external_editors: HashMap<SessionId, u64>,
    pub(crate) ledger: crate::orchestration::Ledger,
}

/// Resolved Forge paths, plus the one value `config.toml` can override.
///
/// Immutable for the life of the daemon (`GetPaths` re-checks only `legacy`), and
/// `agent-plugins`/`runs` never derive from the worktrees root.
#[derive(Clone, Debug)]
pub struct DaemonPaths {
    pub forge: client::ForgePaths,
    pub worktrees_root: PathBuf,
}

/// Shared as `Arc<Daemon>` across the accept loop and PTY threads.
pub struct Daemon {
    pub(crate) context_writer: persistence::db::ContextWriter,
    pub(crate) review_store: persistence::ReviewStore,
    /// Own locks: indexing reads every file of a checkout.
    pub(crate) graphs: crate::graph::Graphs,
    pub(crate) spec_runs: crate::spec_runs::SpecRuns,
    inner: Mutex<Inner>,
    pub(crate) registry: crate::registry::ClientRegistry,
    /// Replaced whole by `ReloadConfig`; a reader clones the `Arc` and never holds the lock.
    config: std::sync::RwLock<Arc<Config>>,
    pty_backend: Box<dyn PtyBackend>,
    paths: DaemonPaths,
    /// Queued while no client is connected; replayed on the first snapshot.
    pending_notices: Mutex<Vec<DaemonEvent>>,
    /// Own lock: transcript scan is filesystem IO and must not sit on the core lock.
    external_agents: Mutex<crate::external_agents::Cache>,
    /// Set by an agent exit and spent by the next snapshot, so the PTY thread
    /// never queues behind a transcript scan holding `external_agents`.
    external_agents_stale: AtomicBool,
    /// Own lock: `gh` must not serialize PTY work.
    pull_requests: Mutex<crate::pull_requests::Cache>,
    /// Own lock: a month of JSONL must not sit in front of a keystroke.
    usage_stats: Mutex<crate::usage_stats::Cache>,
    /// Own lock: where each agent session's conversation is recorded.
    conversations: crate::conversation::Transcripts,
    /// Own lock: `git ls-files` must not sit on the core lock or re-walk every
    /// palette keystroke. Invalidated on `FileChanged` and path mutations.
    file_index: crate::file_index::Cache,
    /// Go to definition: providers, in-flight lookups and external places,
    /// each behind its own lock.
    pub(crate) definitions: crate::definitions::Definitions,
    /// Language servers; own lock, and only a definition lookup starts one.
    lsp: crate::lsp::Manager,
    /// The two sides of a refused editor save, per session.
    ///
    /// Own lock, like `pull_requests` and for the same reason: `GetEditorConflict`
    /// reads the disk, and a filesystem read must not serialize PTY work. The
    /// draft lives in the editor process everywhere else — this is the one
    /// place the daemon keeps a copy, because the write it refused is the only
    /// moment it has one, and a person cannot compare what nobody kept.
    /// Bounded: one entry per editor session, each at most the document budget,
    /// dropped when the save succeeds or the session ends.
    editor_conflicts: Mutex<HashMap<SessionId, EditorConflict>>,
    // Acquire before inner, never from inside it; serializes editor disk work with moves.
    editor_file_operations: Mutex<()>,
    // Acquire before inner, never from inside it: one login-shell capture at a time.
    env_capture: Mutex<()>,
    pub instance_id: String,
    pub version: String,
    pub started_at: Timestamp,
    shutdown: crate::shutdown::Shutdown,
    /// Set by whoever starts the idle sweeper, at startup or by a reload that enables it.
    idle_sweeper: AtomicBool,
    pub(crate) resetting: AtomicBool,
    /// Ids for the control requests the daemon mints, off the core lock: a
    /// reveal must not take the lock just to number itself.
    editor_requests: std::sync::atomic::AtomicU64,
    /// Absolute paths of the Forge attention assets, or `None` when install
    /// failed. Injected at launch by [`agents::inject_attention`].
    attention_assets: Option<agents::AttentionAssets>,
    /// The `forgectl` beside this binary when `[orchestration] mcp` is on;
    /// registered as an MCP server in writable agent launches.
    forge_mcp: Option<PathBuf>,
    /// The socket this process is actually listening on, injected into PTYs.
    bound_socket: Mutex<Option<PathBuf>>,
    /// `TERM`/`TERMINFO` for shells. Resolved once, off the core lock.
    term_selection: OnceLock<TermSelection>,
}

struct ResetGuard<'a>(&'a AtomicBool);

impl Drop for ResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Daemon {
    /// Load state, reconcile paths and worktrees, then start background sweepers.
    /// Runs before the socket is bound: notices raised here queue until the first snapshot.
    pub fn start(
        db: Db,
        config: Config,
        paths: DaemonPaths,
        instance_id: String,
        version: String,
    ) -> Result<Arc<Daemon>, String> {
        let daemon = Self::load(db, config, paths, instance_id, version)?;

        daemon.validate_known_paths();
        daemon.rescan_worktrees();

        {
            // One thread, in this order: a sweeper started beside the warm-up
            // reaches `resolved_env` first and captures the login shell under
            // the core lock, and its first sweep would read no detections.
            let d = daemon.clone();
            std::thread::spawn(move || {
                d.ensure_env();
                let results = d.detect_agents();
                d.registry
                    .broadcast_domain(DaemonEvent::AgentDetectionChanged { results });
                d.run_usage_sweeper();
            });
        }

        if daemon.config().idle_policy().is_enabled() || daemon.config().lsp.enabled {
            daemon.start_idle_sweeper();
        }

        if daemon.config().github.refresh_secs > 0 {
            let d = daemon.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("forge-pr-auto-refresh".into())
                .spawn(move || d.run_pull_request_sweeper())
            {
                tracing::warn!(%error, "could not start pull-request refresh timer");
            }
        }

        Ok(daemon)
    }

    /// Load caches without startup scans or background threads (used by tests).
    pub(crate) fn load(
        db: Db,
        config: Config,
        paths: DaemonPaths,
        instance_id: String,
        version: String,
    ) -> Result<Arc<Daemon>, String> {
        Self::load_with_backend(
            db,
            config,
            paths,
            instance_id,
            version,
            Box::new(terminal_core::PortablePtyBackend::new()),
        )
    }

    /// [`Daemon::load`] with an explicit [`PtyBackend`] (tests inject `FakePtyBackend`).
    pub fn load_with_backend(
        db: Db,
        config: Config,
        paths: DaemonPaths,
        instance_id: String,
        version: String,
        pty_backend: Box<dyn PtyBackend>,
    ) -> Result<Arc<Daemon>, String> {
        // A PTY never survives the daemon. Default: drop session rows. Opt-in: mark them Orphaned.
        crate::orchestration::reconcile_startup(&db, &config.orchestration.limits())
            .map_err(|error| error.to_string())?;
        // No reviewer process survives the daemon, whatever `persist_history` says.
        let review_store = db.review_store().map_err(|e| e.to_string())?;
        let spec_runs =
            crate::spec_runs::SpecRuns::load(db.spec_run_store().map_err(|e| e.to_string())?)?;
        let interrupted = review_store
            .interrupt_unfinished()
            .map_err(|e| e.to_string())?;
        if interrupted > 0 {
            tracing::info!(interrupted, "interrupted reviews left in flight");
        }
        crate::review::sweep_packs(&paths.forge.home);
        crate::sandbox::sweep(&paths.forge.home);
        let reviewer_sessions = review_store
            .reviewer_sessions()
            .map_err(|e| e.to_string())?;
        if config.sessions.persist_history {
            let orphaned = db.reconcile_orphaned().map_err(|e| e.to_string())?;
            if orphaned > 0 {
                tracing::info!(orphaned, "reconciled orphaned sessions on startup");
            }
        } else {
            let dropped = db.purge_sessions().map_err(|e| e.to_string())?;
            if dropped > 0 {
                tracing::info!(dropped, "dropped the session history on startup");
            }
        }

        let project_groups = db
            .project_groups()
            .list()
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|group| (group.id, group))
            .collect::<HashMap<_, _>>();
        let projects = db
            .projects()
            .list()
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|p| (p.id, p))
            .collect::<HashMap<_, _>>();
        let mut workspaces = HashMap::new();
        for p in projects.keys() {
            for w in db
                .workspaces()
                .list_by_project(*p)
                .map_err(|e| e.to_string())?
            {
                workspaces.insert(w.id, w);
            }
        }
        let sessions = db
            .sessions()
            .list()
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|s| (s.id, s))
            .collect::<HashMap<_, _>>();

        let shell_override = if config.sessions.shell.is_empty() {
            None
        } else {
            Some(config.sessions.shell.clone())
        };

        let mut agents = AgentRegistry::new();
        for (provider_id, path) in db.provider_overrides().list().map_err(|e| e.to_string())? {
            agents.set_override(&provider_id, Some(path));
        }

        let profiles = db.agent_profiles().list().map_err(|e| e.to_string())?;
        let ledger = crate::orchestration::load_ledger(&db, &config.orchestration.limits())
            .map_err(|e| e.to_string())?;

        let mut worktree_ignores: HashMap<ProjectId, Vec<WorktreeIgnore>> = HashMap::new();
        for rule in db.ignores().list_all().map_err(|e| e.to_string())? {
            worktree_ignores
                .entry(rule.project_id)
                .or_default()
                .push(rule);
        }

        let mut project_actions: HashMap<ProjectId, Vec<ProjectAction>> = HashMap::new();
        for action in db.actions().list_all().map_err(|e| e.to_string())? {
            project_actions
                .entry(action.project_id)
                .or_default()
                .push(action);
        }

        let context_writer = db.context_writer().map_err(|e| e.to_string())?;
        let read_only = reviewer_sessions
            .into_iter()
            .filter(|id| sessions.contains_key(id))
            .collect();
        let inner = Inner {
            db,
            project_groups,
            projects,
            workspaces,
            sessions,
            terminals: HashMap::new(),
            agents,
            profiles,
            env: ShellEnvironmentService::new(shell_override),
            detections: HashMap::new(),
            idle_warned: HashSet::new(),
            resumed_from: HashMap::new(),
            read_only,
            removing: HashSet::new(),
            launch_options: HashMap::new(),
            pending_prompts: HashMap::new(),
            prompt_gates: HashMap::new(),
            fetching: HashSet::new(),
            pr_opening: HashSet::new(),
            pr_agents: HashMap::new(),
            drafting: HashSet::new(),
            reviews_running: HashMap::new(),
            review_cancel: HashSet::new(),
            review_workers: 0,
            sandboxes: HashSet::new(),
            fix_loops: HashMap::new(),
            pr_refreshing: None,
            pr_refresh_next: None,
            detecting: false,
            detect_again: false,
            provisioning: HashSet::new(),
            status_checks: HashMap::new(),
            usage: Vec::new(),
            env_fallback_noticed: false,
            worktree_ignores,
            project_actions,
            task_waiters: Vec::new(),
            close_on_exit: HashSet::new(),
            editors: HashMap::new(),
            external_editors: HashMap::new(),
            ledger,
        };

        let attention_assets = install_attention_assets(&paths.forge.agent_plugins);
        let forge_mcp = config.orchestration.mcp.then(sibling_forgectl).flatten();
        let definitions = crate::definitions::Definitions::new(&config.definitions);
        let lsp = crate::lsp::Manager::new(&config.lsp);

        Ok(Arc::new(Daemon {
            context_writer,
            review_store,
            graphs: crate::graph::Graphs::default(),
            spec_runs,
            inner: Mutex::new(inner),
            registry: crate::registry::ClientRegistry::new(),
            config: std::sync::RwLock::new(Arc::new(config)),
            pty_backend,
            paths,
            pending_notices: Mutex::new(Vec::new()),
            external_agents: Mutex::new(crate::external_agents::Cache::default()),
            external_agents_stale: AtomicBool::new(false),
            pull_requests: Mutex::new(crate::pull_requests::Cache::default()),
            usage_stats: Mutex::new(crate::usage_stats::Cache::default()),
            conversations: crate::conversation::Transcripts::default(),
            file_index: crate::file_index::Cache::default(),
            definitions,
            lsp,
            instance_id,
            version,
            started_at: Timestamp::now(),
            shutdown: crate::shutdown::Shutdown::default(),
            idle_sweeper: AtomicBool::new(false),
            resetting: AtomicBool::new(false),
            // Past the handshake's 1 and the editor's own 1_000 block.
            editor_requests: std::sync::atomic::AtomicU64::new(2_000),
            editor_conflicts: Mutex::new(HashMap::new()),
            editor_file_operations: Mutex::new(()),
            env_capture: Mutex::new(()),
            attention_assets,
            forge_mcp,
            bound_socket: Mutex::new(None),
            term_selection: OnceLock::new(),
        }))
    }

    pub fn note_bound_socket(&self, path: PathBuf) {
        *self
            .bound_socket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
    }

    pub(crate) fn bound_socket_path(&self) -> Option<PathBuf> {
        self.bound_socket()
    }

    fn bound_socket(&self) -> Option<PathBuf> {
        self.bound_socket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn registry(&self) -> &crate::registry::ClientRegistry {
        &self.registry
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.is_set()
    }

    /// Signal-path shutdown: the accept loop stops and unlinks its socket.
    pub fn request_shutdown(&self) {
        self.shutdown.trigger();
    }

    /// Resolves once shutdown is requested, without polling.
    pub async fn shutdown_requested(&self) {
        self.shutdown.wait().await;
    }

    // --- Notices ---

    /// Log and broadcast a notice; queue it if no client is connected yet.
    pub(crate) fn notice(&self, level: NoticeLevel, message: impl Into<String>) {
        let message = message.into();
        match level {
            NoticeLevel::Error => tracing::error!(%message, "daemon notice"),
            NoticeLevel::Info => tracing::info!(%message, "daemon notice"),
            _ => tracing::warn!(%message, "daemon notice"),
        }
        let event = DaemonEvent::DaemonNotice { level, message };
        if self.registry.client_count() > 0 {
            self.registry.broadcast_domain(event);
            return;
        }
        if let Ok(mut queued) = self.pending_notices.lock() {
            if queued.len() < MAX_PENDING_NOTICES {
                queued.push(event);
            }
        }
    }

    fn take_pending_notices(&self) -> Vec<DaemonEvent> {
        match self.pending_notices.lock() {
            Ok(mut queued) => std::mem::take(&mut *queued),
            // Poisoned notice queue is not worth taking the daemon down.
            Err(_) => Vec::new(),
        }
    }

    // --- Startup reconciliation ---

    /// Missing project/main-workspace paths are kept (unmounted volume) and noticed.
    /// Git worktrees are [`Self::rescan_worktrees`]'s job: it drops a vanished
    /// worktree, so warning here would toast rows that disappear a moment later.
    fn validate_known_paths(&self) {
        let missing: Vec<String> = {
            let inner = self.lock();
            let projects = inner
                .projects
                .values()
                .filter(|p| !p.root_path.exists())
                .map(|p| format!("project \"{}\" ({})", p.name, p.root_path.display()));
            let workspaces = inner
                .workspaces
                .values()
                .filter(|w| w.kind != WorkspaceKind::GitWorktree && !w.path.exists())
                .map(|w| format!("workspace {}", w.path.display()));
            projects.chain(workspaces).collect()
        };
        for what in missing {
            self.notice(
                NoticeLevel::Warning,
                format!("{what} no longer exists on disk; keeping it in the model"),
            );
        }
    }

    /// Re-list git worktrees and add/drop `Workspace` rows. Never deletes from disk.
    fn rescan_worktrees(self: &Arc<Self>) {
        let projects: Vec<(ProjectId, PathBuf, PathBuf)> = {
            let inner = self.lock();
            inner
                .projects
                .values()
                .filter_map(|p| p.git_root.clone().map(|gr| (p.id, gr, p.root_path.clone())))
                .collect()
        };

        for (project_id, git_root, root_path) in projects {
            self.rescan_project_worktrees(project_id, &git_root, &root_path);
        }
    }

    fn rescan_project_worktrees(
        self: &Arc<Self>,
        project_id: ProjectId,
        git_root: &Path,
        root_path: &Path,
    ) {
        if !git_root.exists() {
            return;
        }
        let entries = match git_service::list_worktrees(git_root) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!(git_root = %git_root.display(), error = %e, "worktree rescan failed");
                return;
            }
        };

        let main_path = canonical_or_self(root_path);
        let listed: Vec<Listed> = entries
            .into_iter()
            .filter(|e| !e.bare)
            .filter_map(|e| {
                let path = canonical_or_self(&e.path);
                if path == main_path {
                    return None; // the main checkout, not a worktree
                }
                Some(Listed {
                    stale: e.is_stale(),
                    path,
                    branch: e.branch,
                })
            })
            .collect();

        let (added, removed) = self.reconcile_project_worktrees(project_id, git_root, &listed);
        for ws in added {
            let workspace_id = ws.id;
            self.registry
                .broadcast_domain(DaemonEvent::WorkspaceCreated(ws));
            // A worktree made in a terminal needs the project's files as much
            // as one Forge created; the difference was only who ran `git`.
            self.start_provisioning(workspace_id, ShareTrigger::Adopted, None);
        }
        for workspace_id in removed {
            self.registry
                .broadcast_domain(DaemonEvent::WorkspaceRemoved { workspace_id });
        }
    }

    /// The rules that apply to one project: its stored rows plus the global
    /// `[worktrees] ignore` entries, each resolved against `git_root`.
    ///
    /// Filesystem work (a `stat` per rule), so it is only ever called before
    /// the core lock is taken. Stored paths are canonical as of the write, so
    /// they are used as they are — the GC deletes by stored path.
    fn project_ignore_rules(&self, git_root: &Path, stored: &[WorktreeIgnore]) -> Vec<IgnoreRule> {
        let mut rules: Vec<IgnoreRule> = stored
            .iter()
            .map(|rule| IgnoreRule {
                scope: rule.scope,
                path: rule.path.clone(),
                on_disk: rule.path.exists(),
            })
            .collect();

        for entry in &self.config().worktrees.ignore {
            let configured = PathBuf::from(entry);
            let candidate = if configured.is_absolute() {
                configured
            } else {
                git_root.join(configured)
            };
            let path = canonical_or_self(&candidate);
            // A rule may not hide the project's own checkout. The config is
            // machine-wide, so a bad entry is skipped with a warning rather
            // than refusing every project on the machine.
            if path == git_root || git_root.starts_with(&path) {
                tracing::warn!(entry = %entry, "ignoring the project root in [worktrees] ignore");
                continue;
            }
            rules.push(IgnoreRule {
                scope: IgnoreScope::Subtree,
                on_disk: path.exists(),
                path,
            });
        }
        rules
    }

    /// Filesystem work: off the core lock, and only on a History rescan.
    fn history_orphans(
        &self,
        projects: &[Project],
        stored: &[WorktreeIgnore],
    ) -> Vec<(ProjectId, PathBuf)> {
        let mut orphans = Vec::new();
        for project in projects {
            let Some(git_root) = project.git_root.as_deref() else {
                continue;
            };
            let stored: Vec<WorktreeIgnore> = stored
                .iter()
                .filter(|rule| rule.project_id == project.id)
                .cloned()
                .collect();
            let rules = self.project_ignore_rules(&canonical_or_self(git_root), &stored);
            orphans.extend(
                worktrees::history_orphan_paths(self.worktrees_root_path(), project, &rules)
                    .into_iter()
                    .map(|path| (project.id, path)),
            );
        }
        orphans
    }

    /// One reconcile pass: adopt, drop, and collect tombstones.
    ///
    /// The core lock is taken twice with all `stat`/`canonicalize` work between
    /// them, so no filesystem call ever runs under it.
    fn reconcile_project_worktrees(
        self: &Arc<Self>,
        project_id: ProjectId,
        git_root: &Path,
        listed: &[Listed],
    ) -> (Vec<Workspace>, Vec<WorkspaceId>) {
        // Snapshot under the lock; observe outside it.
        let (raw_known, stored_rules) = {
            let inner = self.lock();
            let raw_known: Vec<(WorkspaceId, PathBuf, bool)> = inner
                .workspaces
                .values()
                .filter(|w| w.project_id == project_id && w.kind == WorkspaceKind::GitWorktree)
                .map(|w| {
                    let has_sessions = inner.sessions.values().any(|s| s.workspace_id == w.id);
                    (w.id, w.path.clone(), has_sessions)
                })
                .collect();
            let rules = inner
                .worktree_ignores
                .get(&project_id)
                .cloned()
                .unwrap_or_default();
            (raw_known, rules)
        };

        let known: Vec<Known> = raw_known
            .into_iter()
            .map(|(id, path, has_sessions)| Known {
                id,
                on_disk: path.exists(),
                path: canonical_or_self(&path),
                has_sessions,
            })
            .collect();
        let rules = self.project_ignore_rules(git_root, &stored_rules);
        let decision = worktrees::plan(listed, &known, &rules);

        let mut added = Vec::new();
        let mut removed = Vec::new();
        let mut keep_notices = Vec::new();
        {
            let mut inner = self.lock();
            for entry in &decision.adopt {
                let ws = Workspace {
                    id: WorkspaceId::new(),
                    project_id,
                    kind: WorkspaceKind::GitWorktree,
                    path: entry.path.clone(),
                    branch: entry.branch.clone(),
                    display_name: inferred_display_name(&entry.path, entry.branch.as_deref()),
                    managed_by_app: false,
                    created_at: Timestamp::now(),
                    status: WorkspaceStatus::default(),
                };
                if let Err(e) = inner.db.workspaces().upsert(&ws) {
                    tracing::warn!(path = %ws.path.display(), error = %e, "persist rescanned worktree");
                    continue;
                }
                inner.workspaces.insert(ws.id, ws.clone());
                added.push(ws);
            }

            for workspace_id in &decision.drop {
                // A session can appear between the two lock sections; the FK is
                // the last word and the row waits for the next pass.
                if inner
                    .sessions
                    .values()
                    .any(|s| s.workspace_id == *workspace_id)
                {
                    keep_notices.push(format!(
                        "worktree of workspace {workspace_id} is gone but still has sessions; keeping it"
                    ));
                    continue;
                }
                let managed = inner
                    .workspaces
                    .get(workspace_id)
                    .is_some_and(|w| w.managed_by_app);
                // A managed row the user's own rule just hid is not a surprise;
                // one that vanished behind the app's back is worth a notice.
                let explicitly_ignored = known
                    .iter()
                    .find(|k| k.id == *workspace_id)
                    .is_some_and(|k| worktrees::ignores(&rules, &k.path));
                if let Err(e) = inner.db.workspaces().delete(*workspace_id) {
                    tracing::warn!(%workspace_id, error = %e, "drop vanished worktree");
                    continue;
                }
                inner.workspaces.remove(workspace_id);
                crate::orchestration::forget_workspace(&mut inner, *workspace_id);
                // One owner, one deletion path: the throttle table follows the row.
                inner.status_checks.remove(workspace_id);
                self.file_index.forget(*workspace_id);
                if managed && !explicitly_ignored {
                    keep_notices.push(format!(
                        "worktree {workspace_id} created by Forge was removed outside the app"
                    ));
                }
                removed.push(*workspace_id);
            }

            keep_notices.extend(decision.kept_with_sessions.iter().map(|workspace_id| {
                format!(
                    "worktree of workspace {workspace_id} would be forgotten but still has sessions; keeping it"
                )
            }));

            // D7: an `Exact` tombstone whose worktree is really gone has done
            // its job. A `Subtree` rule is policy and is never collected.
            for path in &decision.stale_rules {
                if let Err(e) = inner.db.ignores().delete(project_id, path) {
                    tracing::warn!(path = %path.display(), error = %e, "collect worktree ignore");
                    continue;
                }
                if let Some(rules) = inner.worktree_ignores.get_mut(&project_id) {
                    rules.retain(|rule| rule.path != *path);
                }
            }
        }

        if !decision.stale_rules.is_empty() {
            // Clients hold the rule list; they must see the tombstone go.
            let rules = self
                .lock()
                .worktree_ignores
                .get(&project_id)
                .cloned()
                .unwrap_or_default();
            self.registry
                .broadcast_domain(DaemonEvent::ProjectWorktreeIgnoresChanged { project_id, rules });
        }
        for message in keep_notices {
            self.notice(NoticeLevel::Warning, message);
        }
        crate::orchestration::flush_events(self);
        (added, removed)
    }

    // --- Request dispatch ---

    pub fn handle_request(self: &Arc<Self>, request: Request) -> Result<Response, ProtocolError> {
        self.handle_request_from(ClientKind::Gui, request)
    }

    /// [`Daemon::handle_request`] for a connection of a known kind. A CLI
    /// snapshot leaves out discovered agent history: no CLI command reads it,
    /// and gathering it is a transcript scan once the cache has expired.
    pub fn handle_request_from(
        self: &Arc<Self>,
        client_kind: ClientKind,
        request: Request,
    ) -> Result<Response, ProtocolError> {
        if self.resetting.load(Ordering::SeqCst) && !matches!(&request, Request::FactoryReset) {
            return Err(ProtocolError::conflict("factory reset is in progress"));
        }
        match request {
            Request::GetSnapshot => Ok(self.snapshot(client_kind != ClientKind::Cli)),
            Request::StartSpecRun {
                workspace_id,
                name,
                source,
                planner,
                coder,
                options,
                draft,
            } => crate::spec_runs::start(
                self,
                workspace_id,
                name,
                source,
                planner,
                coder,
                options,
                draft,
            ),
            Request::SaveSpecArtifact {
                spec_run_id,
                caller_session_id,
                kind,
                content,
                artifact_url,
            } => crate::spec_runs::save(
                self,
                spec_run_id,
                caller_session_id,
                kind,
                content,
                artifact_url,
            ),
            Request::SubmitSpecReport {
                spec_run_id,
                caller_session_id,
                content,
                artifact_url,
            } => crate::spec_runs::report(
                self,
                spec_run_id,
                caller_session_id,
                content,
                artifact_url,
            ),
            Request::SpecRound {
                spec_run_id,
                caller_session_id,
                findings,
            } => crate::spec_runs::round(self, spec_run_id, caller_session_id, findings),
            Request::SpecGate {
                spec_run_id,
                caller_session_id,
                gate,
                decision,
            } => crate::spec_runs::gate(self, spec_run_id, caller_session_id, gate, decision),
            Request::GetSpecRun { spec_run_id } => crate::spec_runs::detail(self, spec_run_id),
            Request::StopDaemon { kill_sessions } => self.stop_daemon(kill_sessions),
            Request::FactoryReset => self.factory_reset(),
            Request::GetAppState { key } => self.get_app_state(&key),
            Request::SetAppState { key, value } => self.set_app_state(&key, &value),
            Request::RefreshPullRequests { force, project_id } => {
                self.refresh_pull_requests(force, project_id)
            }
            Request::GetPullRequestMergeContext {
                host,
                repository,
                number,
            } => crate::pull_requests::read_merge_context(self, &host, &repository, number),
            Request::MergePullRequest {
                host,
                repository,
                number,
                method,
                subject,
                body,
                head_oid,
                delete_branch,
            } => crate::pull_requests::merge(
                self,
                crate::pull_requests::MergeAsk {
                    host,
                    repository,
                    number,
                    method,
                    subject,
                    body,
                    head_oid,
                    delete_branch,
                },
            ),
            Request::FetchPullRequest {
                host,
                repository,
                number,
            } => crate::pull_requests::fetch(self, &host, &repository, number),
            Request::GetStats => Ok(Response::DaemonStats(self.collect_stats())),
            Request::GetPaths => Ok(Response::Paths {
                paths: self.current_forge_paths(),
                worktrees_root: self.paths.worktrees_root.clone(),
            }),
            Request::GetConfig => Ok(self.config_response()),
            Request::ReloadConfig => self.reload_config(),

            Request::AddProject { path } => self.add_project(&path),
            Request::AddProjectToGroup {
                path,
                project_group_id,
            } => self.add_project_to_group(&path, project_group_id),
            Request::CreateProjectGroup { name } => self.create_project_group(&name),
            Request::RenameProjectGroup {
                project_group_id,
                name,
            } => self.rename_project_group(project_group_id, &name),
            Request::RemoveProjectGroup { project_group_id } => {
                self.remove_project_group(project_group_id)
            }
            Request::MoveProject {
                project_id,
                project_group_id,
            } => self.move_project(project_id, project_group_id),
            Request::RemoveProject { project_id, policy } => {
                self.remove_project(project_id, policy)
            }
            Request::RefreshProject { project_id } => self.refresh_project(project_id),
            Request::RenameProject { project_id, name } => self.rename_project(project_id, &name),
            Request::SetProjectIcon { project_id, icon } => {
                self.set_project_icon(project_id, icon.as_deref())
            }
            Request::SetProjectIconImage { project_id, path } => {
                self.set_project_icon_image(project_id, path.as_deref())
            }

            Request::ListWorkspaces { project_id } => self.list_workspaces(project_id),
            Request::CreateWorktree {
                project_id,
                branch,
                base,
                name,
            } => self.create_worktree(project_id, &branch, base.as_deref(), name.as_deref()),
            Request::RemoveWorktree {
                workspace_id,
                force,
            } => self.remove_worktree(workspace_id, force),
            Request::RenameWorkspace {
                workspace_id,
                display_name,
            } => self.rename_workspace(workspace_id, display_name),
            Request::RefreshWorkspaceStatus { workspace_id } => {
                self.refresh_workspace_status(workspace_id)
            }

            Request::ListBranches { project_id } => self.list_branches(project_id),
            Request::FetchRemote { project_id, remote } => {
                self.fetch_remote(project_id, remote.as_deref())
            }
            Request::GetChangeContext { workspace_id } => self.get_change_context(workspace_id),
            Request::GetWorkspaceDiff {
                workspace_id,
                context_lines,
            } => self.get_workspace_diff(workspace_id, context_lines),
            Request::GetSessionChanges { session_id } => self.get_session_changes(session_id),
            Request::StartReview {
                target,
                tier,
                provider,
                profile_id,
                preset,
                instructions,
                model,
                effort,
                reviewers,
            } => self.start_review(
                target,
                tier,
                provider,
                profile_id,
                preset,
                instructions,
                domain::AgentLaunchOptions { model, effort },
                reviewers,
            ),
            Request::GetReviewConfig { workspace_id } => self.get_review_config(workspace_id),
            Request::CancelReview { review_id } => self.cancel_review(review_id),
            Request::GetReview { review_id } => self.get_review(review_id),
            Request::ListReviews {
                workspace_id,
                limit,
            } => self.list_reviews(workspace_id, limit),
            Request::GetReviewDiff { review_id } => self.get_review_diff(review_id),
            Request::SetFindingDecision {
                review_id,
                finding_id,
                decision,
                reason,
            } => self.set_finding_decision(review_id, finding_id, decision, reason.as_deref()),
            Request::SetFindingFeedback {
                review_id,
                finding_id,
                reaction,
            } => self.set_finding_feedback(review_id, finding_id, reaction),
            Request::ClearReviewSuppression {
                workspace_id,
                suppression,
            } => self.clear_review_suppression(workspace_id, &suppression),
            Request::GetReviewDiagram { review_id, kind } => {
                self.get_review_diagram(review_id, kind)
            }
            Request::GetReviewStats { workspace_id } => self.review_stats(workspace_id),
            Request::StartFixLoop {
                review_id,
                max_iterations,
                provider,
                profile_id,
            } => self.start_fix_loop(review_id, max_iterations, provider, profile_id),
            Request::CancelFixLoop { workspace_id } => self.cancel_fix_loop(workspace_id),
            Request::RunSandboxChecks {
                workspace_id,
                target,
            } => self.run_sandbox_checks(workspace_id, target),
            Request::GetSandboxChecks { sandbox_run_id } => {
                self.get_sandbox_checks(&sandbox_run_id)
            }
            Request::ApproveSandboxChecks {
                workspace_id,
                file_hash,
            } => self.approve_sandbox_checks(workspace_id, &file_hash),
            Request::GetKb { workspace_id } => self.get_kb(workspace_id),
            Request::UpdateKbEntry {
                workspace_id,
                file,
                content,
            } => self.update_kb_entry(workspace_id, &file, &content),
            Request::ClearKbEntry { workspace_id, file } => {
                self.clear_kb_entry(workspace_id, &file)
            }
            Request::ExportKb { workspace_id } => self.export_kb(workspace_id),
            Request::RebuildGraph { workspace_id, full } => self.rebuild_graph(workspace_id, full),
            Request::QueryGraph {
                workspace_id,
                query,
            } => self.query_graph(workspace_id, &query),
            Request::ExportGraph {
                workspace_id,
                format,
            } => self.export_graph(workspace_id, format),
            Request::GetBranchCompare {
                workspace_id,
                base,
                context_lines,
            } => self.get_branch_compare(workspace_id, base, context_lines),
            Request::GetSessionTranscript {
                session_id,
                max_lines,
                max_bytes,
            } => self.get_session_transcript(session_id, max_lines, max_bytes),
            Request::GetSessionConversation {
                session_id,
                max_turns,
                max_bytes,
            } => self.get_session_conversation(session_id, max_turns, max_bytes),
            Request::GetExternalTranscript {
                session_id,
                provider,
                profile_id,
                max_turns,
                max_bytes,
            } => self.get_external_transcript(
                &session_id,
                &provider,
                profile_id,
                max_turns,
                max_bytes,
            ),
            Request::DeleteExternalSession {
                session_id,
                provider,
                profile_id,
            } => self.delete_external_session(&session_id, &provider, profile_id),
            Request::ListExternalSessions { project_id } => {
                crate::cross_profile::list(self, project_id, None)
            }
            Request::AdoptExternalSession {
                session_id,
                provider,
                profile_id,
                title,
                force,
            } => {
                crate::cross_profile::adopt(self, &session_id, &provider, profile_id, title, force)
            }
            Request::ListFiles { workspace_id } => self.list_files(workspace_id),
            Request::ListDirectory { workspace_id, path } => {
                self.list_directory(workspace_id, &path)
            }
            Request::ReadFile { workspace_id, path } => self.read_file(workspace_id, &path),
            Request::ReadImage { workspace_id, path } => self.read_image(workspace_id, &path),
            Request::WriteFile {
                workspace_id,
                path,
                text,
                expected_revision,
            } => self.write_file(workspace_id, &path, &text, &expected_revision),
            Request::CreatePath {
                workspace_id,
                path,
                directory,
            } => self.create_path(workspace_id, &path, directory),
            Request::RenamePath {
                workspace_id,
                from,
                to,
            } => self.rename_path(workspace_id, &from, &to),
            Request::DeletePath { workspace_id, path } => self.delete_path(workspace_id, &path),
            Request::CopyPath {
                workspace_id,
                from,
                to,
            } => self.copy_path(workspace_id, &from, &to),
            Request::SearchFiles {
                workspace_id,
                query,
                kind,
                limit,
            } => self.search_files(workspace_id, &query, kind, limit),
            Request::DraftCommitMessage { workspace_id } => self.draft_commit_message(workspace_id),
            Request::GetRebaseState { workspace_id } => self.get_rebase_state(workspace_id),
            Request::ContinueRebase { workspace_id } => self.continue_rebase(workspace_id),
            Request::AbortRebase { workspace_id } => self.abort_rebase(workspace_id),
            Request::MarkConflictResolved {
                workspace_id,
                paths,
            } => self.mark_conflict_resolved(workspace_id, &paths),
            Request::CreateCommit {
                workspace_id,
                message,
            } => self.create_commit(workspace_id, &message),
            Request::CreatePullRequest {
                workspace_id,
                title,
                body,
                base,
            } => self.create_pull_request(workspace_id, title, body, base, false, None),
            Request::CommitAndOpenPullRequest {
                workspace_id,
                commit,
                title,
                body,
                base,
            } => self.create_pull_request(workspace_id, title, body, base, false, Some(commit)),
            Request::SubmitPullRequestDraft { session_id, draft } => {
                self.submit_pull_request_draft(session_id, draft)
            }
            Request::OpenPullRequestWithAgent {
                workspace_id,
                provider_id,
                profile_id,
                draft,
            } => self.open_pull_request_with_agent(workspace_id, provider_id, profile_id, draft),

            Request::CreateShellSession {
                workspace_id,
                parent,
                role,
                title,
            } => self.create_session_with_options(
                workspace_id,
                SessionKind::Shell,
                None,
                None,
                parent,
                role,
                None,
                None,
                false,
                Default::default(),
                title,
                None,
                false,
            ),
            Request::CreateAgentSession {
                workspace_id,
                provider_id,
                profile_id,
                parent,
                role,
                resume,
                initial_prompt,
                read_only,
                model,
                effort,
                title,
            } => self.create_session_with_options(
                workspace_id,
                SessionKind::Agent,
                Some(provider_id),
                profile_id,
                parent,
                role,
                resume,
                initial_prompt,
                read_only,
                domain::AgentLaunchOptions { model, effort },
                title,
                None,
                false,
            ),
            Request::TrustReviewPacks {
                workspace_id,
                provider_id,
                profile_id,
            } => self.trust_review_packs(workspace_id, provider_id, profile_id),
            Request::SendShellCommand {
                caller_session_id,
                session_id,
                command,
            } => crate::prompts::send_shell(self, caller_session_id, session_id, command),
            Request::SendSessionPrompt {
                caller_session_id,
                session_id,
                text,
                submit,
                when,
            } => crate::prompts::send(self, caller_session_id, session_id, text, submit, when),
            Request::CreateEditorSession {
                workspace_id,
                path,
                line,
                read_only,
                autosave,
            } => self.create_editor_session(workspace_id, &path, line, read_only, autosave),
            Request::SetEditorAutosave {
                session_id,
                autosave,
            } => {
                let request_id = self.next_editor_request_id();
                self.send_editor_command(
                    session_id,
                    crate::editor::Outgoing::SetAutosave {
                        request_id,
                        autosave,
                    },
                )?;
                Ok(Response::Ack)
            }
            Request::RevealInEditorSession {
                session_id,
                line,
                column,
            } => self.reveal_in_editor_session(session_id, line, column),
            Request::SendEditorInput { session_id, events } => {
                self.send_editor_input(session_id, events)
            }
            Request::SetEditorView {
                session_id,
                first_line,
                line_count,
            } => self.set_editor_view(session_id, first_line, line_count),
            Request::EditorFind {
                session_id,
                command,
            } => self.editor_find(session_id, command),
            Request::GetEditorConflict { session_id } => self.editor_conflict(session_id),
            Request::ReloadEditorBuffer { session_id } => self.reload_editor_buffer(session_id),
            Request::OverwriteEditorBuffer { session_id } => {
                self.overwrite_editor_buffer(session_id)
            }
            Request::CreateChildSession {
                parent_session_id,
                kind,
                provider_id,
                profile_id,
                role,
                workspace_policy,
                initial_prompt,
            } => self.create_child_session(
                parent_session_id,
                kind,
                provider_id,
                profile_id,
                role,
                workspace_policy,
                initial_prompt,
            ),
            Request::KillSession { session_id } => self.stop_session(session_id),
            Request::CloseSession { session_id } => self.close_session(session_id),
            Request::RestartSession { session_id } => self.restart_session(session_id),
            Request::RenameSession { session_id, title } => self.rename_session(session_id, title),
            Request::SetSessionRole { session_id, role } => self.set_session_role(session_id, role),
            Request::CreateContextEnvelope { envelope } => {
                let inner = self.lock();
                let Some(source) = envelope.source_session_id else {
                    return Err(ProtocolError::invalid_request(
                        "a stored handoff needs a source session",
                    ));
                };
                if !inner.sessions.contains_key(&source) {
                    return Err(ProtocolError::not_found("source session"));
                }
                if let Some(target) = envelope.target_session_id {
                    if !inner.sessions.contains_key(&target) {
                        return Err(ProtocolError::not_found("target session"));
                    }
                }
                inner.db.context().insert(&envelope).map_err(db_err)?;
                Ok(Response::Ack)
            }
            Request::SendContext {
                source_session_id,
                target_session_id,
                spawn,
                summary,
                instructions,
                include_transcript,
                max_transcript_bytes,
            } => self.send_context(
                source_session_id,
                target_session_id,
                spawn,
                summary,
                instructions,
                include_transcript,
                max_transcript_bytes,
            ),
            Request::ListContextEnvelopes { session_id } => {
                let inner = self.lock();
                if !inner.sessions.contains_key(&session_id) {
                    return Err(ProtocolError::not_found("session"));
                }
                let envelopes = inner
                    .db
                    .context()
                    .list_for_session(session_id)
                    .map_err(db_err)?;
                Ok(Response::ContextEnvelopes(envelopes))
            }

            Request::AttachTerminal { terminal_id, size } => {
                self.attach_terminal(terminal_id, size, None)
            }
            Request::DetachTerminal { .. } => Ok(Response::Ack),
            Request::WriteTerminalInput { terminal_id, bytes } => {
                self.write_terminal_input(terminal_id, &bytes)
            }
            Request::ResizeTerminal { terminal_id, size } => {
                self.resize_terminal(terminal_id, size)
            }
            Request::FetchScrollback {
                terminal_id,
                from_line,
                count,
            } => self.fetch_scrollback(terminal_id, from_line, count),
            Request::SendSignal {
                session_id,
                signal,
                foreground,
            } => self.send_signal(session_id, signal, foreground),

            Request::ListAgentProviders => Ok(Response::Providers(self.provider_infos())),
            Request::GetUsageAnalytics { window_days } => Ok(Response::UsageAnalytics(Box::new(
                self.usage_analytics(window_days.unwrap_or(0)),
            ))),
            Request::ListProviderUsage => {
                let usage = self.collect_usage();
                self.registry
                    .broadcast_domain(DaemonEvent::ProviderUsageChanged {
                        usage: usage.clone(),
                    });
                Ok(Response::ProviderUsage(usage))
            }
            Request::RefreshAgentDetection { provider_id } => {
                self.refresh_agent_detection(provider_id)
            }
            Request::SetProviderExecutable { provider_id, path } => {
                {
                    let mut inner = self.lock();
                    inner.agents.set_override(&provider_id, path.clone());
                    inner
                        .db
                        .provider_overrides()
                        .set(&provider_id, path.as_ref())
                        .map_err(db_err)?;
                }
                let results = self.detect_agents();
                self.registry
                    .broadcast_domain(DaemonEvent::AgentDetectionChanged { results });
                Ok(Response::Ack)
            }
            Request::SaveAgentProfile { profile } => self.save_agent_profile(profile),
            Request::RemoveAgentProfile { profile_id } => self.remove_agent_profile(profile_id),

            Request::DetectShareCandidates { project_id } => {
                self.detect_share_candidates(project_id)
            }
            Request::SuggestActions { workspace_id } => self.suggest_actions(workspace_id),
            Request::RunAction {
                workspace_id,
                action_id,
            } => self.run_action(workspace_id, action_id),
            Request::SetProjectActions {
                project_id,
                actions,
            } => self.set_project_actions(project_id, actions),
            Request::SetProjectShares { project_id, rules } => {
                self.set_project_shares(project_id, rules)
            }
            Request::RemoveShareRule {
                project_id,
                rule_id,
                cleanup,
            } => self.remove_share_rule(project_id, rule_id, cleanup),
            Request::PreviewShares { workspace_id } => self.preview_shares(workspace_id),
            Request::GetShareStatus { workspace_id } => self.share_status(workspace_id),
            Request::ApplyShares { workspace_id, only } => self.apply_shares(workspace_id, only),
            Request::AdoptIntoShareStore { project_id, path } => {
                self.adopt_into_share_store(project_id, path)
            }
            Request::MaterializeFromShareStore {
                project_id,
                path,
                workspace_id,
            } => self.materialize_from_share_store(project_id, path, workspace_id),

            Request::ListWorktreeIgnores { project_id } => self.list_worktree_ignores(project_id),
            Request::SetWorktreeIgnores { project_id, rules } => {
                self.set_worktree_ignores(project_id, rules)
            }

            request if crate::orchestration::handles(&request) => {
                crate::orchestration::handle(self, request)
            }
            _ => Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "unsupported request in this daemon build",
            )),
        }
    }

    /// Runtime counters. Lock order `inner → registry`; neither lock across I/O.
    fn collect_stats(&self) -> DaemonStats {
        let (sessions_by_state, open_terminals) = {
            let inner = self.lock();
            let mut sessions_by_state = SessionsByState {
                starting: 0,
                running: 0,
                exited: 0,
                failed: 0,
                orphaned: 0,
            };
            for session in inner.sessions.values() {
                match &session.state {
                    SessionState::Starting => sessions_by_state.starting += 1,
                    SessionState::Running => sessions_by_state.running += 1,
                    SessionState::Exited { .. } => sessions_by_state.exited += 1,
                    SessionState::Failed { .. } => sessions_by_state.failed += 1,
                    SessionState::Orphaned => sessions_by_state.orphaned += 1,
                    _ => {}
                }
            }
            let open_terminals = inner.terminals.len() as u64;
            (sessions_by_state, open_terminals)
        };
        let connected_clients = self.registry.client_count() as u64;
        let elapsed = Timestamp::now().as_offset() - self.started_at.as_offset();
        let uptime_secs = elapsed.whole_seconds().max(0) as u64;
        DaemonStats {
            uptime_secs,
            sessions_by_state,
            open_terminals,
            connected_clients,
        }
    }

    /// The configuration as of now; [`Self::reload_config`] swaps it whole between two reads.
    pub(crate) fn config(&self) -> Arc<Config> {
        Arc::clone(
            &self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Re-read `config.toml` and swap it in. A key read only while the daemon
    /// starts keeps its running value and is named in `restart_required`.
    fn reload_config(self: &Arc<Self>) -> Result<Response, ProtocolError> {
        let path = self.paths.forge.config_file.clone();
        let next = Config::load(&path).map_err(|error| {
            ProtocolError::invalid_request(format!(
                "{}: {error}; the running configuration is unchanged",
                path.display()
            ))
        })?;
        let reload = crate::config::reload(&self.config(), next)
            .map_err(|error| ProtocolError::new(ErrorCode::Internal, error))?;
        let idle = reload.config.idle_policy().is_enabled();
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(reload.config);
        if idle {
            self.start_idle_sweeper();
        }
        tracing::info!(changed = ?reload.changed, restart_required = ?reload.restart_required, "configuration reloaded");
        Ok(Response::ConfigReloaded {
            path,
            changed: reload.changed,
            restart_required: reload.restart_required,
        })
    }

    pub(crate) fn orchestration_config(&self) -> crate::config::OrchestrationConfig {
        self.config().orchestration.clone()
    }

    pub(crate) fn worktrees_root_path(&self) -> &std::path::Path {
        &self.paths.worktrees_root
    }

    /// The startup paths, except that a home layout drops `legacy` once
    /// `migrate-home --remove-legacy` has deleted the old `app.db`: that runs
    /// beside a live daemon, and a stale value keeps offering the removal.
    fn config_response(&self) -> Response {
        Response::Config {
            path: self.paths.forge.config_file.clone(),
            toml: self
                .config()
                .to_display_toml()
                .unwrap_or_else(|error| format!("# could not show the configuration: {error}\n")),
            pull_request_prompt: domain::effective_system_prompt(
                &self.config().pull_requests.system_prompt,
            )
            .to_owned(),
        }
    }

    fn current_forge_paths(&self) -> client::ForgePaths {
        let mut paths = self.paths.forge.clone();
        if paths.layout == client::Layout::Home
            && paths
                .legacy
                .as_ref()
                .is_some_and(|legacy| !legacy.join("app.db").is_file())
        {
            paths.legacy = None;
        }
        paths
    }

    /// `gh` with the login shell's `PATH`, captured off the core lock first.
    pub(crate) fn github_cli(&self) -> git_service::GitHubCli {
        self.config().github.cli(self.launch_path_entries())
    }

    /// The login shell's `PATH`, the one sessions are launched with; captured off the lock.
    pub(crate) fn launch_path_entries(&self) -> Vec<PathBuf> {
        self.ensure_env();
        let mut inner = self.lock();
        self.resolved_env(&mut inner).path_entries
    }

    /// The login-shell environment a launched process gets, captured off the core lock first.
    pub(crate) fn launch_environment(&self) -> ResolvedEnvironment {
        self.ensure_env();
        let mut inner = self.lock();
        self.resolved_env(&mut inner)
    }

    pub(crate) fn forge_paths(&self) -> &client::ForgePaths {
        &self.paths.forge
    }

    /// Recover from poison: `Inner` is a cache over SQLite, not an invariant a
    /// panicking handler can silently corrupt. `expect` here made one bad
    /// request a permanently dead daemon.
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| {
            tracing::error!("daemon core lock was poisoned by a panicking handler; recovering");
            poisoned.into_inner()
        })
    }

    // --- Global ---

    fn snapshot(&self, with_history: bool) -> Response {
        let limits = self.orchestration_config().limits();
        let (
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
            usage,
            runs,
        ) = {
            let inner = self.lock();
            let providers = self.provider_infos_locked(&inner);
            let app_state = inner.db.app_state().list().unwrap_or_default();
            let worktree_shares = inner.db.shares().list_all().unwrap_or_default();
            // The cache is a map, so order it: a snapshot that reshuffles the
            // rule list would re-render it for nothing.
            let mut worktree_ignores: Vec<WorktreeIgnore> =
                inner.worktree_ignores.values().flatten().cloned().collect();
            worktree_ignores.sort_by(|a, b| {
                a.project_id
                    .cmp(&b.project_id)
                    .then_with(|| a.path.cmp(&b.path))
            });
            let mut project_actions: Vec<ProjectAction> =
                inner.project_actions.values().flatten().cloned().collect();
            project_actions.sort_by(|a, b| {
                a.project_id
                    .cmp(&b.project_id)
                    .then_with(|| a.position.cmp(&b.position))
            });
            (
                inner.project_groups.values().cloned().collect::<Vec<_>>(),
                inner.projects.values().cloned().collect::<Vec<_>>(),
                inner.workspaces.values().cloned().collect::<Vec<_>>(),
                inner.sessions.values().cloned().collect::<Vec<_>>(),
                providers,
                inner.profiles.clone(),
                worktree_shares,
                worktree_ignores,
                project_actions,
                app_state,
                inner.usage.clone(),
                crate::orchestration::active_run_views(&inner, &limits),
            )
        };
        // Filesystem IO: after the core lock, through the TTL cache.
        let external_agents = if with_history {
            self.discover_external(&projects, &workspaces, &agent_profiles, &worktree_ignores)
        } else {
            Vec::new()
        };
        // Clone-only: no git/`gh` on this path.
        let pull_requests = self
            .pull_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot();
        let response = Response::Snapshot {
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
            pull_requests: Box::new(pull_requests),
            runs,
            spec_runs: self.spec_runs.list(),
            usage,
        };
        for event in self.take_pending_notices() {
            self.registry.broadcast_domain(event);
        }
        response
    }

    fn stop_daemon(self: &Arc<Self>, kill_sessions: bool) -> Result<Response, ProtocolError> {
        let live: Vec<SessionId> = {
            let inner = self.lock();
            inner
                .sessions
                .values()
                .filter(|s| s.state.is_active())
                .map(|s| s.id)
                .collect()
        };
        if !live.is_empty() && !kill_sessions {
            return Err(ProtocolError::precondition_failed(format!(
                "{} live session(s); pass kill_sessions to stop anyway",
                live.len()
            )));
        }
        for id in live {
            let _ = self.kill_session(id);
        }
        self.shutdown.trigger();
        self.registry
            .broadcast_domain(DaemonEvent::DaemonShuttingDown {
                reason: "StopDaemon requested".into(),
            });
        Ok(Response::Ack)
    }

    fn factory_reset(self: &Arc<Self>) -> Result<Response, ProtocolError> {
        if self.resetting.swap(true, Ordering::SeqCst) {
            return Err(ProtocolError::conflict(
                "factory reset is already in progress",
            ));
        }
        let _reset = ResetGuard(&self.resetting);

        let (session_ids, managed_worktrees) = {
            let inner = self.lock();
            let session_ids = inner.sessions.keys().copied().collect::<Vec<_>>();
            let managed_worktrees = inner
                .workspaces
                .values()
                .filter(|workspace| workspace.managed_by_app)
                .map(|workspace| {
                    let git_root = inner
                        .projects
                        .get(&workspace.project_id)
                        .and_then(|project| project.git_root.clone());
                    (workspace.path.clone(), git_root)
                })
                .collect::<Vec<_>>();
            (session_ids, managed_worktrees)
        };

        self.kill_groups_blocking(&self.kill_targets(&session_ids));

        {
            let mut inner = self.lock();
            inner.db.reset().map_err(db_err)?;
            inner.project_groups.clear();
            inner.projects.clear();
            inner.workspaces.clear();
            inner.sessions.clear();
            inner.agents = AgentRegistry::new();
            inner.profiles.clear();
            inner.detections.clear();
            inner.idle_warned.clear();
            inner.resumed_from.clear();
            inner.read_only.clear();
            inner.removing.clear();
            inner.launch_options.clear();
            inner.pending_prompts.clear();
            inner.prompt_gates.clear();
            inner.fetching.clear();
            inner.pr_opening.clear();
            inner.pr_agents.clear();
            inner.drafting.clear();
            inner.reviews_running.clear();
            inner.review_cancel.clear();
            inner.provisioning.clear();
            inner.pr_refreshing = None;
            inner.pr_refresh_next = None;
            inner.status_checks.clear();
            inner.usage.clear();
            inner.worktree_ignores.clear();
            // PTY threads remove and reap their own runtimes after the group
            // kills above reach EOF; dropping them here would leak children.
        }

        let mut failed_worktrees = Vec::new();
        for (path, git_root) in managed_worktrees {
            let result = git_root.as_deref().map_or_else(
                || Err("its repository is no longer available".to_owned()),
                |root| {
                    git_service::remove(root, &path, git_service::Force::Yes)
                        .map_err(|error| error.to_string())
                },
            );
            if let Err(error) = result {
                tracing::warn!(worktree = %path.display(), %error, "factory reset could not remove a managed worktree");
                failed_worktrees.push(path);
            }
        }

        self.external_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate();
        *self
            .pull_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            crate::pull_requests::Cache::default();
        *self
            .usage_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            crate::usage_stats::Cache::default();
        self.file_index.clear();
        self.spec_runs.clear(&self.forge_paths().home);

        self.registry.broadcast_domain(DaemonEvent::FactoryReset);
        if !failed_worktrees.is_empty() {
            self.notice(
                NoticeLevel::Warning,
                format!(
                    "factory reset completed, but {} managed worktree(s) could not be removed; see the daemon log",
                    failed_worktrees.len()
                ),
            );
        }

        let daemon = Arc::clone(self);
        if let Err(error) = std::thread::Builder::new()
            .name("forge-reset-detection".into())
            .spawn(move || {
                let results = daemon.detect_agents();
                daemon
                    .registry
                    .broadcast_domain(DaemonEvent::AgentDetectionChanged { results });
            })
        {
            tracing::warn!(%error, "could not refresh agent detection after factory reset");
        }

        Ok(Response::Ack)
    }

    fn get_app_state(&self, key: &str) -> Result<Response, ProtocolError> {
        let inner = self.lock();
        let value = inner.db.app_state().get(key).map_err(db_err)?;
        Ok(Response::AppState { value })
    }

    fn set_app_state(&self, key: &str, value: &str) -> Result<Response, ProtocolError> {
        let inner = self.lock();
        inner.db.app_state().set(key, value).map_err(db_err)?;
        Ok(Response::Ack)
    }

    // --- Projects ---

    fn add_project(&self, path: &Path) -> Result<Response, ProtocolError> {
        self.add_project_in_group(path, None)
    }

    fn add_project_to_group(
        &self,
        path: &Path,
        project_group_id: ProjectGroupId,
    ) -> Result<Response, ProtocolError> {
        self.add_project_in_group(path, Some(project_group_id))
    }

    fn create_project_group(&self, name: &str) -> Result<Response, ProtocolError> {
        let name = validate_project_group_name(name)?;

        let group = ProjectGroup {
            id: ProjectGroupId::new(),
            name: name.to_owned(),
            created_at: Timestamp::now(),
        };
        let mut inner = self.lock();
        inner.db.project_groups().upsert(&group).map_err(db_err)?;
        inner.project_groups.insert(group.id, group.clone());
        drop(inner);
        self.registry
            .broadcast_domain(DaemonEvent::ProjectGroupCreated(group));
        Ok(Response::Ack)
    }

    fn rename_project_group(
        &self,
        project_group_id: ProjectGroupId,
        name: &str,
    ) -> Result<Response, ProtocolError> {
        let name = validate_project_group_name(name)?;
        let mut inner = self.lock();
        let mut group = inner
            .project_groups
            .get(&project_group_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("project group"))?;
        group.name = name.to_owned();
        inner.db.project_groups().upsert(&group).map_err(db_err)?;
        inner.project_groups.insert(group.id, group.clone());
        drop(inner);
        self.registry
            .broadcast_domain(DaemonEvent::ProjectGroupUpdated(group));
        Ok(Response::Ack)
    }

    fn remove_project_group(
        &self,
        project_group_id: ProjectGroupId,
    ) -> Result<Response, ProtocolError> {
        let mut inner = self.lock();
        if !inner.project_groups.contains_key(&project_group_id) {
            return Err(ProtocolError::not_found("project group"));
        }
        let removed = inner
            .db
            .project_groups()
            .delete(project_group_id)
            .map_err(db_err)?;
        if !removed {
            return Err(ProtocolError::not_found("project group"));
        }
        inner.project_groups.remove(&project_group_id);
        let mut moved_projects = Vec::new();
        for project in inner.projects.values_mut() {
            if project.project_group_id == Some(project_group_id) {
                project.project_group_id = None;
                moved_projects.push(project.clone());
            }
        }
        drop(inner);

        for project in moved_projects {
            self.registry
                .broadcast_domain(DaemonEvent::ProjectUpdated(project));
        }
        self.registry
            .broadcast_domain(DaemonEvent::ProjectGroupRemoved { project_group_id });
        Ok(Response::Ack)
    }

    fn move_project(
        &self,
        project_id: ProjectId,
        project_group_id: Option<ProjectGroupId>,
    ) -> Result<Response, ProtocolError> {
        let mut inner = self.lock();
        if project_group_id.is_some_and(|id| !inner.project_groups.contains_key(&id)) {
            return Err(ProtocolError::not_found("project group"));
        }
        let mut project = inner
            .projects
            .get(&project_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("project"))?;
        if project.project_group_id == project_group_id {
            return Ok(Response::Ack);
        }
        project.project_group_id = project_group_id;
        inner.db.projects().upsert(&project).map_err(db_err)?;
        inner.projects.insert(project.id, project.clone());
        drop(inner);
        self.registry
            .broadcast_domain(DaemonEvent::ProjectUpdated(project));
        Ok(Response::Ack)
    }

    fn add_project_in_group(
        &self,
        path: &Path,
        project_group_id: Option<ProjectGroupId>,
    ) -> Result<Response, ProtocolError> {
        let _span = tracing::info_span!("project.add").entered();
        let root = std::fs::canonicalize(path).map_err(|e| {
            ProtocolError::new(
                ErrorCode::IoError,
                format!("canonicalize {}: {e}", path.display()),
            )
        })?;

        let git_root = git_service::discover_root(&root).ok();
        let (branch, listed) = match &git_root {
            Some(gr) => {
                let main_path = root.clone();
                let listed: Vec<Listed> = git_service::list_worktrees(gr)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|e| !e.bare)
                    .filter_map(|e| {
                        let path = canonical_or_self(&e.path);
                        if path == main_path {
                            return None; // the main checkout, already added below
                        }
                        Some(Listed {
                            stale: e.is_stale(),
                            path,
                            branch: e.branch,
                        })
                    })
                    .collect();
                (git_service::current_branch(gr).ok().flatten(), listed)
            }
            None => (None, Vec::new()),
        };
        // `[worktrees] ignore` filters adoption from the first scan, not only
        // for a project that already has rows; a fresh project has no stored
        // rules for the plan to apply.
        let adopt = match &git_root {
            Some(gr) => {
                let rules = self.project_ignore_rules(gr, &[]);
                worktrees::plan(&listed, &[], &rules).adopt
            }
            None => Vec::new(),
        };

        let mut inner = self.lock();
        if project_group_id.is_some_and(|id| !inner.project_groups.contains_key(&id)) {
            return Err(ProtocolError::not_found("project group"));
        }
        if inner.projects.values().any(|p| p.root_path == root) {
            return Err(ProtocolError::conflict(format!(
                "project already added: {}",
                root.display()
            )));
        }

        let mut warnings: Vec<String> = inner
            .projects
            .values()
            .filter(|p| root.starts_with(&p.root_path) || p.root_path.starts_with(&root))
            .map(|p| {
                format!(
                    "project {} is nested with the already registered \"{}\" ({})",
                    root.display(),
                    p.name,
                    p.root_path.display()
                )
            })
            .collect();

        // Protocol has no confirmation field; warn for paths outside $HOME instead of refusing.
        if let Some(home) = home_dir() {
            if !root.starts_with(&home) {
                warnings.push(format!(
                    "project {} is outside {}",
                    root.display(),
                    home.display()
                ));
            }
        }

        let now = Timestamp::now();
        let project = Project {
            id: ProjectId::new(),
            project_group_id,
            name: root
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.display().to_string()),
            icon: None,
            icon_image: None,
            root_path: root.clone(),
            git_root: git_root.clone(),
            created_at: now,
            last_opened_at: now,
        };
        inner.db.projects().upsert(&project).map_err(db_err)?;
        inner.projects.insert(project.id, project.clone());

        let mut created = Vec::new();
        let main = Workspace {
            id: WorkspaceId::new(),
            project_id: project.id,
            kind: WorkspaceKind::Main,
            path: root.clone(),
            branch,
            display_name: None,
            managed_by_app: false,
            created_at: now,
            status: WorkspaceStatus::default(),
        };
        inner.db.workspaces().upsert(&main).map_err(db_err)?;
        inner.workspaces.insert(main.id, main.clone());
        created.push(main);

        if git_root.is_some() {
            for wt in adopt {
                let ws = Workspace {
                    id: WorkspaceId::new(),
                    project_id: project.id,
                    kind: WorkspaceKind::GitWorktree,
                    path: wt.path.clone(),
                    branch: wt.branch.clone(),
                    display_name: inferred_display_name(&wt.path, wt.branch.as_deref()),
                    managed_by_app: false,
                    created_at: now,
                    status: WorkspaceStatus::default(),
                };
                inner.db.workspaces().upsert(&ws).map_err(db_err)?;
                inner.workspaces.insert(ws.id, ws.clone());
                created.push(ws);
            }
        }
        drop(inner);

        self.registry
            .broadcast_domain(DaemonEvent::ProjectAdded(project));
        for ws in created {
            self.registry
                .broadcast_domain(DaemonEvent::WorkspaceCreated(ws));
        }
        for message in warnings {
            self.notice(NoticeLevel::Warning, message);
        }
        Ok(Response::Ack)
    }

    fn remove_project(
        self: &Arc<Self>,
        project_id: ProjectId,
        policy: RemoveProjectPolicy,
    ) -> Result<Response, ProtocolError> {
        let (ws_ids, session_ids, managed_worktrees, git_root) = {
            let mut inner = self.lock();
            if !inner.projects.contains_key(&project_id) {
                return Err(ProtocolError::not_found("project"));
            }
            let ws_ids: Vec<WorkspaceId> = inner
                .workspaces
                .values()
                .filter(|w| w.project_id == project_id)
                .map(|w| w.id)
                .collect();
            let session_ids: Vec<SessionId> = inner
                .sessions
                .values()
                .filter(|s| ws_ids.contains(&s.workspace_id))
                .map(|s| s.id)
                .collect();
            let managed_worktrees: Vec<(WorkspaceId, PathBuf)> = inner
                .workspaces
                .values()
                .filter(|w| w.project_id == project_id && w.managed_by_app)
                .map(|w| (w.id, w.path.clone()))
                .collect();
            let git_root = inner.projects[&project_id].git_root.clone();
            if ws_ids.iter().any(|id| inner.removing.contains(id)) {
                return Err(ProtocolError::conflict(
                    "a workspace in this project is already being removed",
                ));
            }
            for id in &ws_ids {
                inner.removing.insert(*id);
            }
            (ws_ids, session_ids, managed_worktrees, git_root)
        };
        let _removing = RemovingGuard {
            daemon: Arc::clone(self),
            workspaces: ws_ids.clone(),
        };

        let has_running = {
            let inner = self.lock();
            session_ids
                .iter()
                .any(|id| inner.sessions.get(id).is_some_and(|s| s.state.is_active()))
        };

        match policy {
            RemoveProjectPolicy::KeepEverything if has_running => {
                return Err(ProtocolError::precondition_failed(
                    "project has running sessions; kill them or choose another policy",
                ));
            }
            RemoveProjectPolicy::KeepEverything => {}
            RemoveProjectPolicy::KillSessionsKeepWorktrees
            | RemoveProjectPolicy::KillSessionsRemoveManagedWorktrees => {
                // Groups must be dead before rows and managed worktrees go (P1).
                self.kill_groups_blocking(&self.kill_targets(&session_ids));
            }
            _ => {
                return Err(ProtocolError::invalid_request(
                    "unknown remove-project policy",
                ))
            }
        }

        if matches!(
            policy,
            RemoveProjectPolicy::KillSessionsRemoveManagedWorktrees
        ) {
            if let Some(gr) = &git_root {
                for (_id, path) in &managed_worktrees {
                    let _ = git_service::remove(gr, path, git_service::Force::Yes);
                }
            }
        }

        // FK order: sessions → workspaces → project. Fail before caches diverge.
        let mut inner = self.lock();
        for id in &session_ids {
            inner.db.sessions().delete(*id).map_err(db_err)?;
        }
        for id in &ws_ids {
            inner.db.workspaces().delete(*id).map_err(db_err)?;
        }
        inner.db.projects().delete(project_id).map_err(db_err)?;

        crate::orchestration::forget_project(&mut inner, project_id);
        for id in &session_ids {
            Self::remove_session_cache(&mut inner, *id);
        }
        for id in &ws_ids {
            inner.workspaces.remove(id);
            inner.status_checks.remove(id);
            self.file_index.forget(*id);
        }
        inner.projects.remove(&project_id);
        // The rows cascade in SQLite; the cache is not a table.
        inner.worktree_ignores.remove(&project_id);
        inner.project_actions.remove(&project_id);
        drop(inner);
        self.spec_runs
            .forget_project(project_id, &self.forge_paths().home);

        // Replica drops by id: sessions before their workspace/project.
        for session_id in session_ids {
            self.registry
                .broadcast_domain(DaemonEvent::SessionRemoved { session_id });
        }
        for id in ws_ids {
            self.registry
                .broadcast_domain(DaemonEvent::WorkspaceRemoved { workspace_id: id });
        }
        self.registry
            .broadcast_domain(DaemonEvent::ProjectRemoved { project_id });
        crate::orchestration::flush_events(self);
        Ok(Response::Ack)
    }

    /// Re-detect git root, branches, and worktrees. Git runs with the core lock released.
    fn refresh_project(self: &Arc<Self>, project_id: ProjectId) -> Result<Response, ProtocolError> {
        let project = {
            let inner = self.lock();
            inner
                .projects
                .get(&project_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("project"))?
        };

        let git_root = git_service::discover_root(&project.root_path).ok();

        let mut inner = self.lock();
        let mut updated = inner
            .projects
            .get(&project_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("project"))?;
        updated.git_root.clone_from(&git_root);
        inner.db.projects().upsert(&updated).map_err(db_err)?;
        inner.projects.insert(project_id, updated.clone());
        let workspace_paths: Vec<(WorkspaceId, PathBuf)> = inner
            .workspaces
            .values()
            .filter(|ws| ws.project_id == project_id)
            .map(|ws| (ws.id, ws.path.clone()))
            .collect();
        drop(inner);

        self.registry
            .broadcast_domain(DaemonEvent::ProjectUpdated(updated));

        if let Some(git_root) = git_root {
            self.rescan_project_worktrees(project_id, &git_root, &project.root_path);
            for (workspace_id, path) in workspace_paths {
                let Ok(status) = git_service::status(&path) else {
                    continue;
                };
                self.apply_workspace_status(workspace_id, &status);
            }
        }
        Ok(Response::Ack)
    }

    /// Persist `branch` (a column); [`WorkspaceStatus`] is runtime-only.
    fn apply_workspace_status(&self, workspace_id: WorkspaceId, status: &git_service::RepoStatus) {
        let (updated, moved) = {
            let mut inner = self.lock();
            let Some(mut ws) = inner.workspaces.get(&workspace_id).cloned() else {
                return;
            };
            let moved = ws.status.head != status.head
                || ws.branch != status.branch
                || ws.status.dirty != status.dirty;
            // `None` is a measured detached HEAD, not a failed branch read.
            ws.branch = status.branch.clone();
            ws.status = WorkspaceStatus {
                dirty: status.dirty,
                head: status.head.clone(),
                ahead: status.ahead,
                behind: status.behind,
                measured_at: Some(Timestamp::now()),
            };
            if let Err(e) = inner.db.workspaces().upsert(&ws) {
                tracing::warn!(%workspace_id, error = %e, "persist workspace branch");
                return;
            }
            inner.workspaces.insert(workspace_id, ws.clone());
            (ws, moved)
        };
        if moved {
            self.invalidate_editor_files(workspace_id, "");
        }
        self.registry
            .broadcast_domain(DaemonEvent::WorkspaceUpdated(updated));
    }

    /// `None` or whitespace clears to initials. An invalid mark is refused, not cleared.
    fn set_project_icon(
        &self,
        project_id: ProjectId,
        icon: Option<&str>,
    ) -> Result<Response, ProtocolError> {
        let icon = match icon {
            Some(raw) => Project::normalize_icon(raw).map_err(|error| {
                ProtocolError::new(ErrorCode::InvalidRequest, error.to_string())
            })?,
            None => None,
        };
        let mut inner = self.lock();
        let mut project = inner
            .projects
            .get(&project_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("project"))?;
        project.icon = icon;
        inner.db.projects().upsert(&project).map_err(db_err)?;
        inner.projects.insert(project_id, project.clone());
        drop(inner);
        self.registry
            .broadcast_domain(DaemonEvent::ProjectUpdated(project));
        Ok(Response::Ack)
    }

    fn set_project_icon_image(
        &self,
        project_id: ProjectId,
        path: Option<&str>,
    ) -> Result<Response, ProtocolError> {
        let invalid = |message: String| ProtocolError::new(ErrorCode::InvalidRequest, message);
        let path = match path {
            Some(raw) => Project::normalize_icon_image(raw).map_err(|e| invalid(e.to_string()))?,
            None => None,
        };
        if let Some(relative) = &path {
            let root = self
                .lock()
                .projects
                .get(&project_id)
                .map(|project| project.root_path.clone())
                .ok_or_else(|| ProtocolError::not_found("project"))?;
            fs_service::check_image(&root, relative).map_err(|e| invalid(e.to_string()))?;
        }
        let mut inner = self.lock();
        let mut project = inner
            .projects
            .get(&project_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("project"))?;
        project.icon_image = path;
        inner.db.projects().upsert(&project).map_err(db_err)?;
        inner.projects.insert(project_id, project.clone());
        drop(inner);
        self.registry
            .broadcast_domain(DaemonEvent::ProjectUpdated(project));
        Ok(Response::Ack)
    }

    fn rename_project(&self, project_id: ProjectId, name: &str) -> Result<Response, ProtocolError> {
        let mut inner = self.lock();
        let mut project = inner
            .projects
            .get(&project_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("project"))?;
        project.name = name.to_owned();
        inner.db.projects().upsert(&project).map_err(db_err)?;
        inner.projects.insert(project_id, project.clone());
        drop(inner);
        self.registry
            .broadcast_domain(DaemonEvent::ProjectUpdated(project));
        Ok(Response::Ack)
    }

    // --- Workspaces ---

    fn list_workspaces(&self, project_id: ProjectId) -> Result<Response, ProtocolError> {
        let inner = self.lock();
        let list = inner
            .workspaces
            .values()
            .filter(|w| w.project_id == project_id)
            .cloned()
            .collect();
        Ok(Response::Workspaces(list))
    }

    /// Local refs only. `FetchRemote` is the separate step that talks to the network.
    fn list_branches(&self, project_id: ProjectId) -> Result<Response, ProtocolError> {
        let (git_root, workspaces) = {
            let inner = self.lock();
            let project = inner
                .projects
                .get(&project_id)
                .ok_or_else(|| ProtocolError::not_found("project"))?;
            let git_root = project.git_root.clone().ok_or_else(|| {
                ProtocolError::new(ErrorCode::GitError, "project is not a git repo")
            })?;
            let workspaces: HashMap<String, WorkspaceId> = inner
                .workspaces
                .values()
                .filter(|ws| ws.project_id == project_id)
                .filter_map(|ws| ws.branch.clone().map(|b| (b, ws.id)))
                .collect();
            (git_root, workspaces)
        };

        let refs = git_service::list_refs(&git_root).map_err(git_err)?;
        let remotes = git_service::list_remotes(&git_root).map_err(git_err)?;
        let default_branch = git_service::default_branch(&git_root)
            .ok()
            .flatten()
            .or_else(|| git_service::current_branch(&git_root).ok().flatten());

        let branches = refs
            .into_iter()
            .map(|entry| {
                let scope = match entry.remote {
                    Some(remote) => domain::RefScope::Remote { remote },
                    None => domain::RefScope::Local,
                };
                let checked_out_in = match scope {
                    domain::RefScope::Local => workspaces.get(&entry.name).copied(),
                    _ => None,
                };
                domain::BranchRef {
                    name: entry.name,
                    scope,
                    upstream: entry.upstream,
                    committed_at: entry.committed_at.and_then(unix_to_timestamp),
                    subject: entry.subject,
                    checked_out_in,
                }
            })
            .collect();

        Ok(Response::Branches {
            branches,
            remotes: remotes
                .into_iter()
                .map(|(name, url)| domain::Remote { name, url })
                .collect(),
            default_branch,
        })
    }

    /// Ack when the fetch *starts*. A synchronous network write would freeze typing.
    fn fetch_remote(
        self: &Arc<Self>,
        project_id: ProjectId,
        remote: Option<&str>,
    ) -> Result<Response, ProtocolError> {
        let git_root = {
            let inner = self.lock();
            let project = inner
                .projects
                .get(&project_id)
                .ok_or_else(|| ProtocolError::not_found("project"))?;
            project.git_root.clone().ok_or_else(|| {
                ProtocolError::new(ErrorCode::GitError, "project is not a git repo")
            })?
        };

        let remote = match remote {
            Some(name) => name.to_string(),
            None => git_service::default_remote(&git_root)
                .map_err(git_err)?
                .ok_or_else(|| {
                    ProtocolError::new(ErrorCode::GitError, "the repository has no remote")
                })?,
        };

        {
            let mut inner = self.lock();
            if !inner.fetching.insert(project_id) {
                tracing::debug!(%project_id, remote, "fetch already in flight; coalescing");
                return Ok(Response::Ack);
            }
        }

        let daemon = Arc::clone(self);
        let timeout = self.config().git.fetch_timeout();
        std::thread::Builder::new()
            .name("forge-fetch".into())
            .spawn(move || {
                let _guard = FetchingGuard {
                    daemon: Arc::clone(&daemon),
                    project_id,
                };
                let outcome = git_service::fetch(&git_root, &remote, Some(timeout));
                let event = match outcome {
                    Ok(outcome) => DaemonEvent::RemoteRefsUpdated {
                        project_id,
                        remote,
                        updated: u32::try_from(outcome.updated.len()).unwrap_or(u32::MAX),
                        error: None,
                    },
                    Err(e) => {
                        tracing::warn!(%project_id, error = %e, "fetch failed");
                        DaemonEvent::RemoteRefsUpdated {
                            project_id,
                            remote,
                            updated: 0,
                            error: Some(e.to_string()),
                        }
                    }
                };
                daemon.registry.broadcast_domain(event);
            })
            .map_err(|e| {
                let mut inner = self.lock();
                inner.fetching.remove(&project_id);
                ProtocolError::new(ErrorCode::IoError, format!("cannot start fetch: {e}"))
            })?;

        Ok(Response::Ack)
    }

    pub(crate) fn pull_request_cache(
        &self,
    ) -> std::sync::MutexGuard<'_, crate::pull_requests::Cache> {
        self.pull_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Each project's git root (only `scope`'s when one is named), and the
    /// login-shell `PATH` `gh` is found on.
    pub(crate) fn pull_request_inputs(
        &self,
        scope: Option<ProjectId>,
    ) -> (Vec<crate::pull_requests::ProjectSource>, Vec<PathBuf>) {
        self.ensure_env();
        let mut inner = self.lock();
        let projects = inner
            .projects
            .values()
            .filter(|project| scope.is_none_or(|id| project.id == id))
            .map(|project| (project.id, project.git_root.clone()))
            .collect();
        let env = self.resolved_env(&mut inner);
        (projects, env.path_entries)
    }

    /// The login-shell `PATH` `gh` is found on: a GUI launched from Finder
    /// has neither Homebrew nor a user bin directory.
    pub(crate) fn gh_path_entries(&self) -> Vec<PathBuf> {
        self.ensure_env();
        let mut inner = self.lock();
        self.resolved_env(&mut inner).path_entries
    }

    /// Ack when the refresh *starts*. One worker runs at a time; an ask it
    /// does not answer runs after it (`pull_requests::next_refresh`).
    fn refresh_pull_requests(
        self: &Arc<Self>,
        force: bool,
        scope: Option<ProjectId>,
    ) -> Result<Response, ProtocolError> {
        let asked = crate::pull_requests::RefreshAsk { scope, force };
        {
            let mut inner = self.lock();
            if scope.is_some_and(|id| !inner.projects.contains_key(&id)) {
                return Err(ProtocolError::invalid_request("unknown project"));
            }
            if let Some(running) = inner.pr_refreshing {
                inner.pr_refresh_next =
                    crate::pull_requests::next_refresh(running, inner.pr_refresh_next, asked);
                tracing::debug!("pull-request refresh already in flight; coalescing");
                return Ok(Response::Ack);
            }
            inner.pr_refreshing = Some(asked);
        }
        self.spawn_pull_request_refresh(asked)
    }

    /// A refresh the daemon asks for itself: the sweeper's, or the re-read
    /// after a mutation (`after_mutation`), which no read already running answers.
    ///
    /// It narrows to the scope a client asked for last (queued, running, else
    /// completed) and never replaces a client's queued ask: the GUI asks once
    /// per project and would not ask again.
    fn refresh_pull_requests_in_background(self: &Arc<Self>, after_mutation: bool) {
        let completed = self.pull_request_cache().scope();
        let asked = {
            let mut inner = self.lock();
            if inner.pr_refresh_next.is_some() {
                return;
            }
            let scope = inner
                .pr_refreshing
                .map_or(completed, |running| running.scope)
                .filter(|id| inner.projects.contains_key(id));
            let asked = crate::pull_requests::RefreshAsk {
                scope,
                force: after_mutation,
            };
            if let Some(running) = inner.pr_refreshing {
                inner.pr_refresh_next = if after_mutation {
                    Some(asked)
                } else {
                    crate::pull_requests::next_refresh(running, None, asked)
                };
                return;
            }
            inner.pr_refreshing = Some(asked);
            asked
        };
        if let Err(error) = self.spawn_pull_request_refresh(asked) {
            tracing::warn!(error = %error.message, "could not start a pull-request refresh");
        }
    }

    /// Runs `asked`, then whatever was queued behind it; `pr_refreshing` is already set.
    fn spawn_pull_request_refresh(
        self: &Arc<Self>,
        asked: crate::pull_requests::RefreshAsk,
    ) -> Result<Response, ProtocolError> {
        let guard = PrRefreshingGuard {
            daemon: Arc::clone(self),
            released: false,
        };
        std::thread::Builder::new()
            .name("forge-pr-refresh".into())
            .spawn(move || {
                let mut guard = guard;
                let daemon = Arc::clone(&guard.daemon);
                let mut ask = asked;
                loop {
                    let state = crate::pull_requests::read_listing(&daemon, ask);
                    daemon
                        .registry
                        .broadcast_domain(DaemonEvent::PullRequestsUpdated { state });
                    // Taken and cleared under one lock, so an ask landing
                    // between the broadcast and the exit is never lost.
                    let next = {
                        let mut inner = daemon.lock();
                        let next = inner.pr_refresh_next.take();
                        inner.pr_refreshing = next;
                        next
                    };
                    let Some(next) = next else {
                        guard.released = true;
                        break;
                    };
                    ask = next;
                }
            })
            .map_err(|error| {
                ProtocolError::new(
                    ErrorCode::IoError,
                    format!("cannot start pull-request refresh: {error}"),
                )
            })?;

        Ok(Response::Ack)
    }

    fn get_change_context(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let snap = git_service::change_context(&path).map_err(git_err)?;
        let context = crate::commit_message::context_from_snapshot(snap);
        Ok(Response::ChangeContext(context))
    }

    /// Core lock released before git runs.
    fn get_workspace_diff(
        &self,
        workspace_id: WorkspaceId,
        context_lines: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let context = context_lines.unwrap_or(git_service::DIFF_CONTEXT_LINES);
        let diff = git_service::working_tree_diff(&path, None, context).map_err(git_err)?;
        Ok(Response::WorkspaceDiff(domain::WorkspaceDiff {
            workspace_id,
            branch: diff.branch,
            files: diff.files.into_iter().map(diff_file).collect(),
            truncated: diff.truncated,
        }))
    }

    /// Core lock released before git runs.
    ///
    /// A recorded baseline that git no longer resolves falls back to `HEAD`
    /// and says so through [`domain::BaseOrigin`]: a silent fallback would
    /// present a much smaller diff as if it were everything the session did.
    pub(crate) fn get_session_changes(
        &self,
        session_id: SessionId,
    ) -> Result<Response, ProtocolError> {
        let (path, base, sharing) = {
            let inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            let workspace_id = session.workspace_id;
            let base = session.base_commit.clone();
            let path = inner
                .workspaces
                .get(&workspace_id)
                .map(|ws| ws.path.clone())
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;
            let sharing = inner
                .sessions
                .values()
                .filter(|other| {
                    other.id != session_id
                        && other.workspace_id == workspace_id
                        && other.state.is_active()
                })
                .count();
            (path, base, u32::try_from(sharing).unwrap_or(u32::MAX))
        };

        let (base, origin) = resolve_base(&path, base.as_deref());
        let summary = git_service::change_summary(&path, base.as_deref()).map_err(git_err)?;
        Ok(Response::SessionChanges(domain::SessionChanges {
            session_id,
            origin,
            summary: change_summary(base.as_deref(), summary),
            sharing_sessions: sharing,
        }))
    }

    fn get_branch_compare(
        &self,
        workspace_id: WorkspaceId,
        base: Option<String>,
        context_lines: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        if base
            .as_ref()
            .is_some_and(|base| base.len() > MAX_COMPARE_REF_BYTES)
        {
            return Err(ProtocolError::invalid_request("base ref too long"));
        }
        let base_ref = git_service::compare_base(&path, base.as_deref());
        if base.is_some() && base_ref.is_none() {
            return Err(ProtocolError::invalid_request(
                "base ref does not name a commit",
            ));
        }
        let merge_base = base_ref
            .as_ref()
            .and_then(|base| git_service::merge_base(&path, &[base.clone(), "HEAD".into()]));

        let context = context_lines.unwrap_or(git_service::DIFF_CONTEXT_LINES);
        let (diff, commits, commit_count) = match merge_base.as_deref() {
            // Against the working tree, not `HEAD`: opening the pull request
            // commits every uncommitted and untracked change first.
            Some(from) => {
                let diff =
                    git_service::working_tree_diff(&path, Some(from), context).map_err(git_err)?;
                let (commits, count) = git_service::commits_since(&path, from);
                (diff, commits, count)
            }
            None => (
                git_service::WorkingTreeDiff {
                    branch: git_service::current_branch(&path).ok().flatten(),
                    files: Vec::new(),
                    truncated: false,
                },
                Vec::new(),
                0,
            ),
        };

        Ok(Response::BranchCompare(Box::new(domain::BranchCompare {
            workspace_id,
            base_ref,
            merge_base: merge_base.as_deref().map(git_service::short_commit),
            commits: commits.into_iter().map(commit_line).collect(),
            commit_count,
            diff: domain::WorkspaceDiff {
                workspace_id,
                branch: diff.branch,
                files: diff.files.into_iter().map(diff_file).collect(),
                truncated: diff.truncated,
            },
        })))
    }

    /// The tail of a session's terminal as plain text.
    ///
    /// The rows are decoded cells, so this is a fold and not a parse: the VT
    /// engine consumed every escape sequence on the way in, and nothing here
    /// has to strip one. The lock is held for the row clone and released
    /// before the text is built.
    fn get_session_transcript(
        &self,
        session_id: SessionId,
        max_lines: Option<u32>,
        max_bytes: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        // Clamped before the clone, not after: an unclamped wire `u32` would
        // otherwise ask the engine to materialise millions of rows under the
        // core lock.
        let lines = max_lines
            .unwrap_or(DEFAULT_TRANSCRIPT_LINES)
            .min(MAX_TRANSCRIPT_LINES) as usize;
        let budget = max_bytes
            .unwrap_or(DEFAULT_TRANSCRIPT_BYTES)
            .min(MAX_TRANSCRIPT_BYTES) as usize;

        let snapshot = {
            let inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            let terminal_id = session
                .terminal_id
                .ok_or_else(|| ProtocolError::not_found("terminal"))?;
            let rt = inner
                .terminals
                .get(&terminal_id)
                .ok_or_else(|| ProtocolError::not_found("terminal"))?;
            rt.engine.snapshot(lines)
        };

        let mut rows: Vec<String> = snapshot
            .scrollback_tail
            .iter()
            .chain(snapshot.visible.iter())
            .map(row_text)
            .collect();
        // A pane that has just been cleared is mostly blank rows; they carry
        // nothing and would spend the whole budget.
        while rows.last().is_some_and(String::is_empty) {
            rows.pop();
        }

        // Walk back from the newest line so the budget bounds what is built
        // rather than trimming what was already allocated.
        let mut kept = 0usize;
        let mut size = 0usize;
        for row in rows.iter().rev() {
            let next = size + row.len() + 1;
            if kept > 0 && next > budget {
                break;
            }
            size = next;
            kept += 1;
        }
        let truncated = kept < rows.len();
        let text = rows[rows.len() - kept..].join("\n");

        Ok(Response::SessionTranscript(domain::SessionTranscript {
            session_id,
            text,
            lines: u32::try_from(kept).unwrap_or(u32::MAX),
            truncated,
        }))
    }

    /// An agent session's conversation as chat turns, off its provider's own
    /// transcript. The core lock is held only to clone the session's launch
    /// facts; the registry read and the parse run after it is released.
    fn get_session_conversation(
        &self,
        session_id: SessionId,
        max_turns: Option<u32>,
        max_bytes: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        let turns = max_turns
            .unwrap_or(crate::external_agents::DEFAULT_CONVERSATION_TURNS)
            .min(crate::external_agents::MAX_CONVERSATION_TURNS);
        let budget = max_bytes
            .unwrap_or(crate::external_agents::DEFAULT_CONVERSATION_BYTES)
            .min(crate::external_agents::MAX_CONVERSATION_BYTES);
        let unavailable = || {
            Ok(Response::SessionConversation(
                domain::SessionConversation::unavailable(session_id),
            ))
        };

        let launch = {
            let mut inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            let agent = match (session.kind, session.agent_provider_id.clone()) {
                (SessionKind::Agent, Some(provider)) => Some((
                    provider,
                    session.agent_profile_id,
                    session.workspace_id,
                    session.terminal_id,
                )),
                _ => None,
            };
            agent.and_then(|(provider, profile_id, workspace_id, terminal_id)| {
                let cwd = inner.workspaces.get(&workspace_id)?.path.clone();
                let pid = terminal_id
                    .and_then(|id| inner.terminals.get(&id))
                    .map(|rt| rt.child_pid);
                let config_dir = session_config_dir(&mut inner, &provider, profile_id);
                Some((provider, cwd, pid, config_dir))
            })
        };
        let Some((provider, cwd, pid, config_dir)) = launch else {
            return unavailable();
        };

        let transcript = self.conversations.resolve(session_id, pid, |pid| {
            crate::external_agents::running_transcript(
                provider.as_str(),
                config_dir.as_deref(),
                &cwd,
                pid,
            )
        });
        let Some(transcript) = transcript else {
            return unavailable();
        };
        Ok(Response::SessionConversation(
            crate::external_agents::read_conversation(
                session_id,
                provider.as_str(),
                &transcript,
                turns,
                budget,
            ),
        ))
    }

    /// A discovered run's conversation, read off disk.
    ///
    /// The core lock is never taken: the run is resolved against the external
    /// scanner's own cache, and the transcript read is filesystem IO.
    fn get_external_transcript(
        &self,
        session_id: &str,
        provider: &str,
        profile_id: Option<domain::AgentProfileId>,
        max_turns: Option<u32>,
        max_bytes: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        // Clamped before the read, not after: an unclamped wire `u32` would
        // otherwise fold a year of history into one allocation.
        let turns = max_turns
            .unwrap_or(crate::external_agents::DEFAULT_EXTERNAL_TURNS)
            .min(crate::external_agents::MAX_EXTERNAL_TURNS);
        let budget = max_bytes
            .unwrap_or(DEFAULT_TRANSCRIPT_BYTES)
            .min(MAX_TRANSCRIPT_BYTES) as usize;

        let session = self.find_external(session_id, provider, profile_id)?;
        Ok(Response::ExternalTranscript(
            crate::external_agents::read_transcript(&session, turns, budget),
        ))
    }

    /// Remove a discovered run's transcript from disk.
    ///
    /// No event: `external_agents` reaches a client only through
    /// `Response::Snapshot`, so the GUI re-reads the snapshot rather than
    /// waiting for a broadcast that does not exist. The cache is invalidated so
    /// that re-read does not answer from the pass taken before the delete.
    fn delete_external_session(
        &self,
        session_id: &str,
        provider: &str,
        profile_id: Option<domain::AgentProfileId>,
    ) -> Result<Response, ProtocolError> {
        let session = self.find_external(session_id, provider, profile_id)?;
        crate::external_agents::delete_transcript(&session).map_err(|error| match error {
            crate::external_agents::DeleteError::Shared => ProtocolError::invalid_request(
                "this run is recorded in a database shared with every other opencode session",
            ),
            crate::external_agents::DeleteError::Io(error) => {
                ProtocolError::internal(format!("could not remove the transcript: {error}"))
            }
            _ => ProtocolError::internal("could not remove the transcript"),
        })?;

        self.external_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate();
        Ok(Response::Ack)
    }

    /// Resolve an external run by identity against the last discovery pass,
    /// running one first on a miss: a CLI snapshot never fills the cache.
    pub(crate) fn find_external(
        &self,
        session_id: &str,
        provider: &str,
        profile_id: Option<domain::AgentProfileId>,
    ) -> Result<domain::ExternalAgentSession, ProtocolError> {
        let cached = self
            .external_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find(session_id, provider, profile_id);
        cached
            .or_else(|| {
                self.external_sessions().0.into_iter().find(|run| {
                    run.session_id == session_id
                        && run.provider == provider
                        && run.profile_id == profile_id
                })
            })
            .ok_or_else(|| ProtocolError::not_found("session"))
    }

    /// Every discovered run, and the profiles discovery scanned, through the TTL cache.
    pub(crate) fn external_sessions(
        &self,
    ) -> (Vec<domain::ExternalAgentSession>, Vec<AgentProfile>) {
        let (projects, workspaces, profiles, ignores) = {
            let inner = self.lock();
            (
                inner.projects.values().cloned().collect::<Vec<_>>(),
                inner.workspaces.values().cloned().collect::<Vec<_>>(),
                inner.profiles.clone(),
                inner
                    .worktree_ignores
                    .values()
                    .flatten()
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        let runs = self.discover_external(&projects, &workspaces, &profiles, &ignores);
        (runs, profiles)
    }

    /// Never under the core lock: a rescan reads transcripts.
    fn discover_external(
        &self,
        projects: &[Project],
        workspaces: &[Workspace],
        profiles: &[AgentProfile],
        ignores: &[WorktreeIgnore],
    ) -> Vec<domain::ExternalAgentSession> {
        let orphans = || self.history_orphans(projects, ignores);
        let mut cache = self
            .external_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.external_agents_stale.swap(false, Ordering::AcqRel) {
            cache.invalidate();
        }
        cache.discover(projects, workspaces, profiles, orphans)
    }

    pub(crate) fn invalidate_external(&self) {
        self.external_agents_stale.store(true, Ordering::Release);
    }

    pub(crate) fn agent_profiles(&self) -> Vec<AgentProfile> {
        self.lock().profiles.clone()
    }

    /// Core lock released before git runs.
    fn get_rebase_state(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let state = git_service::sequencer_state(&path).map_err(git_err)?;
        Ok(Response::RebaseState(rebase_state(workspace_id, state)))
    }

    /// Unmerged paths come back as `RebaseState`, not a protocol error.
    fn continue_rebase(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let continued = git_service::continue_sequencer(&path).map_err(git_err)?;

        match &continued {
            git_service::Continued::Finished(_) => {
                self.notice(NoticeLevel::Info, "Rebase finished");
            }
            git_service::Continued::Stopped { state, message } => {
                let detail = if message.is_empty() {
                    format!("Rebase still stopped: {} unresolved", state.conflicts.len())
                } else {
                    message.lines().next().unwrap_or(message).to_string()
                };
                self.notice(NoticeLevel::Warning, detail);
            }
        }

        if let Ok(status) = git_service::status(&path) {
            self.apply_workspace_status(workspace_id, &status);
        }
        Ok(Response::RebaseState(rebase_state(
            workspace_id,
            continued.state().clone(),
        )))
    }

    fn abort_rebase(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        git_service::abort_sequencer(&path).map_err(git_err)?;
        if let Ok(status) = git_service::status(&path) {
            self.apply_workspace_status(workspace_id, &status);
        }
        self.notice(NoticeLevel::Info, "Rebase aborted");
        Ok(Response::Ack)
    }

    fn mark_conflict_resolved(
        &self,
        workspace_id: WorkspaceId,
        paths: &[String],
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        git_service::mark_resolved(&path, paths).map_err(git_err)?;
        let state = git_service::sequencer_state(&path).map_err(git_err)?;
        Ok(Response::RebaseState(rebase_state(workspace_id, state)))
    }

    /// List files under a workspace (ADR-012). Lock released before IO.
    fn list_files(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let tree = self.navigation_tree(workspace_id, &path)?;
        Ok(Response::FileTree(file_tree_response(
            workspace_id,
            tree.as_ref().clone(),
        )))
    }

    /// Shared `git ls-files` listing for `ListFiles` and name search.
    fn navigation_tree(
        &self,
        workspace_id: WorkspaceId,
        root: &Path,
    ) -> Result<std::sync::Arc<fs_service::FileTree>, ProtocolError> {
        if let Some(tree) = self.file_index.get(workspace_id, root) {
            return Ok(tree);
        }
        let generation = self.file_index.begin(workspace_id);
        let tree = fs_service::list_files(root).map_err(fs_err)?;
        Ok(self
            .file_index
            .put(workspace_id, root.to_owned(), tree, generation))
    }

    pub(crate) fn invalidate_file_index(&self, workspace_id: WorkspaceId) {
        self.file_index.invalidate(workspace_id);
    }

    /// Immediate children on disk; the workspace lookup releases the lock before IO.
    fn list_directory(
        &self,
        workspace_id: WorkspaceId,
        relative: &str,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let tree = fs_service::list_directory(&path, relative).map_err(fs_err)?;
        Ok(Response::DirectoryListing(domain::DirectoryListing {
            path: tree.path,
            entries: tree.entries.into_iter().map(file_entry_response).collect(),
            truncated: tree.truncated,
        }))
    }

    /// Read one file (ADR-012). Lock released before IO.
    fn read_file(
        &self,
        workspace_id: WorkspaceId,
        relative: &str,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let contents = fs_service::read_file(&path, relative).map_err(fs_err)?;
        Ok(Response::FileContents(domain::FileContents {
            workspace_id,
            path: contents.path,
            text: contents.text,
            revision: contents.revision,
            language: contents.language,
            binary: contents.binary,
            too_large: contents.too_large,
        }))
    }

    /// Read one image for a Markdown preview (ADR-012). Lock released before IO.
    fn read_image(
        &self,
        workspace_id: WorkspaceId,
        relative: &str,
    ) -> Result<Response, ProtocolError> {
        use base64::Engine as _;
        let path = self.workspace_path(workspace_id)?;
        let image = fs_service::read_image(&path, relative).map_err(fs_err)?;
        Ok(Response::ImageContents(domain::ImageContents {
            workspace_id,
            path: image.path,
            mime: image.mime.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(&image.bytes),
        }))
    }

    /// Create an empty file or a directory (ADR-012).
    fn create_path(
        &self,
        workspace_id: WorkspaceId,
        relative: &str,
        directory: bool,
    ) -> Result<Response, ProtocolError> {
        let root = self.workspace_path(workspace_id)?;
        let kind = if directory {
            fs_service::PathKind::Directory
        } else {
            fs_service::PathKind::File
        };
        fs_service::create_path(&root, relative, kind).map_err(fs_err)?;
        self.invalidate_file_index(workspace_id);
        Ok(Response::Ack)
    }

    /// Move one path to another inside the same checkout (ADR-012).
    fn rename_path(
        &self,
        workspace_id: WorkspaceId,
        from: &str,
        to: &str,
    ) -> Result<Response, ProtocolError> {
        let _operation = self.editor_file_operation();
        let root = self.workspace_path(workspace_id)?;
        let movement = fs_service::prepare_rename(&root, from, to).map_err(fs_err)?;
        let editors: Vec<_> = self
            .lock()
            .sessions
            .values()
            .filter(|s| s.workspace_id == workspace_id && s.kind == SessionKind::Editor)
            .filter_map(|s| s.editor.as_ref().map(|e| (s.id, e.path.clone())))
            .collect();
        let mut targets = Vec::new();
        for (id, path) in editors {
            if let Some(target) = movement.retarget(&path).map_err(fs_err)? {
                targets.push((id, target));
            }
        }
        movement.apply().map_err(fs_err)?;
        {
            let mut conflicts = self
                .editor_conflicts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (id, path) in &targets {
                if let Some(conflict) = conflicts.get_mut(id) {
                    conflict.path.clone_from(path);
                }
            }
        }
        let mut inner = self.lock();
        for (id, path) in targets {
            if let Some(port) = inner.editors.get(&id) {
                port.retarget(path.clone());
            }
            if let Some(session) = inner.sessions.get_mut(&id) {
                if let Some(editor) = session.editor.as_mut() {
                    editor.path = path;
                }
                self.registry
                    .broadcast_domain(DaemonEvent::SessionUpdated(session.clone()));
            }
        }
        self.invalidate_file_index(workspace_id);
        for path in [from, to] {
            self.registry.broadcast_domain(DaemonEvent::FileChanged {
                workspace_id,
                path: path.to_owned(),
            });
        }
        Ok(Response::Ack)
    }

    /// Delete one path, recursively for a directory (ADR-012).
    fn delete_path(
        &self,
        workspace_id: WorkspaceId,
        relative: &str,
    ) -> Result<Response, ProtocolError> {
        let operation = self.editor_file_operation();
        let root = self.workspace_path(workspace_id)?;
        fs_service::delete_path(&root, relative).map_err(fs_err)?;
        drop(operation);
        self.invalidate_file_index(workspace_id);
        self.invalidate_editor_files(workspace_id, relative);
        self.registry.broadcast_domain(DaemonEvent::FileChanged {
            workspace_id,
            path: relative.to_owned(),
        });
        Ok(Response::Ack)
    }

    /// Copy one file inside the checkout (ADR-012). Lock released before IO.
    fn copy_path(
        &self,
        workspace_id: WorkspaceId,
        from: &str,
        to: &str,
    ) -> Result<Response, ProtocolError> {
        let root = self.workspace_path(workspace_id)?;
        fs_service::copy_path(&root, from, to).map_err(fs_err)?;
        self.invalidate_file_index(workspace_id);
        Ok(Response::Ack)
    }

    /// Write one file conditioned on a revision (ADR-012).
    fn write_file(
        &self,
        workspace_id: WorkspaceId,
        relative: &str,
        text: &str,
        expected_revision: &str,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        match fs_service::write_file(&path, relative, text, expected_revision) {
            Ok(()) => {
                self.invalidate_file_index(workspace_id);
                Ok(Response::Ack)
            }
            Err(fs_service::FsError::RevisionMismatch { .. }) => {
                Err(ProtocolError::precondition_failed(
                    "file changed on disk while you were editing it",
                ))
            }
            Err(e) => Err(fs_err(e)),
        }
    }

    /// Search files by name, content or declaration (ADR-012).
    fn search_files(
        &self,
        workspace_id: WorkspaceId,
        query: &str,
        kind: domain::SearchKind,
        limit: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let limit = limit
            .map(|n| n as usize)
            .unwrap_or(fs_service::MAX_SEARCH_RESULTS);
        let kind = match kind {
            domain::SearchKind::Name => fs_service::SearchKind::Name,
            domain::SearchKind::Content => fs_service::SearchKind::Content,
            domain::SearchKind::Definition => fs_service::SearchKind::Definition,
            _ => {
                return Err(ProtocolError::invalid_request("unknown search kind"));
            }
        };
        let results = match kind {
            fs_service::SearchKind::Name => {
                let tree = self.navigation_tree(workspace_id, &path)?;
                fs_service::search_names(&tree, query, limit)
            }
            fs_service::SearchKind::Content | fs_service::SearchKind::Definition => {
                fs_service::search_files(&path, query, kind, limit).map_err(fs_err)?
            }
        };
        Ok(Response::SearchResults(domain::SearchResults {
            workspace_id,
            query: query.to_string(),
            matches: results
                .matches
                .into_iter()
                .map(|m| domain::SearchMatch {
                    path: m.path,
                    line: m.line,
                    column: m.column,
                    text: m.text,
                    before: m.before,
                    after: m.after,
                })
                .collect(),
            truncated: results.truncated,
        }))
    }

    /// Acks when the draft *starts*; the text or the failure arrives as
    /// `CommitMessageDrafted`, coalesced per workspace like `FetchRemote`.
    ///
    /// The change context is read synchronously first, because a clean tree
    /// has to refuse the draft with an error the caller can act on rather than
    /// with an event; so is a provider that cannot draft at all.
    fn draft_commit_message(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let snap = git_service::change_context(&path).map_err(git_err)?;
        let context = crate::commit_message::context_from_snapshot(snap);
        if !context.dirty {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "nothing to commit: working tree is clean",
            ));
        }
        let config = self.config().commit_message.clone();
        let provider = AgentProviderId::new(config.provider.trim());
        let can_draft = self
            .lock()
            .agents
            .descriptor(&provider)
            .map(|descriptor| descriptor.capabilities.supports_commit_message);
        match can_draft {
            Some(true) => {}
            Some(false) => {
                return Err(ProtocolError::invalid_request(format!(
                    "`{provider}` cannot draft commit messages; choose another \
                     [commit_message] provider"
                )))
            }
            None => {
                return Err(ProtocolError::invalid_request(format!(
                    "unknown [commit_message] provider `{provider}`"
                )))
            }
        }

        {
            let mut inner = self.lock();
            if !inner.drafting.insert(workspace_id) {
                return Ok(Response::Ack);
            }
        }
        let guard = DraftingGuard {
            daemon: Arc::clone(self),
            workspace_id,
        };
        std::thread::Builder::new()
            .name("forge-commit-message".into())
            .spawn(move || {
                let daemon = Arc::clone(&guard.daemon);
                let result = daemon
                    .verified_agent_executable(&provider)
                    .map_err(|error| error.message)
                    .and_then(|program| {
                        let drafter = crate::commit_message::Drafter {
                            provider: provider.to_string(),
                            program,
                            env: daemon.launch_environment(),
                            config,
                        };
                        drafter.draft(&path, &context)
                    });
                // Released before the broadcast, so a client that asks again on
                // the event is not coalesced into the run that just ended.
                drop(guard);
                let (draft, error) = match result {
                    Ok(draft) => (Some(draft), None),
                    Err(error) => (None, Some(error)),
                };
                daemon
                    .registry
                    .broadcast_domain(DaemonEvent::CommitMessageDrafted {
                        workspace_id,
                        draft,
                        error,
                    });
            })
            .map_err(|e| {
                ProtocolError::new(
                    ErrorCode::IoError,
                    format!("cannot start the commit-message draft: {e}"),
                )
            })?;
        Ok(Response::Ack)
    }

    /// Local commit only. Never pushes.
    fn create_commit(
        &self,
        workspace_id: WorkspaceId,
        message: &str,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let sha = git_service::commit(&path, message).map_err(git_err)?;
        if let Ok(status) = git_service::status(&path) {
            self.apply_workspace_status(workspace_id, &status);
        }
        self.notice(
            NoticeLevel::Info,
            format!("Committed {}", &sha[..sha.len().min(7)]),
        );
        Ok(Response::Ack)
    }

    /// Hand an agent's pull-request text to the background worker that launched
    /// it, or broadcast it to the clients; Forge stores none of it.
    fn submit_pull_request_draft(
        &self,
        session_id: SessionId,
        draft: domain::PullRequestDraft,
    ) -> Result<Response, ProtocolError> {
        let fields = [
            &draft.title,
            &draft.body,
            &draft.branch,
            &draft.commit_message,
        ];
        if fields
            .iter()
            .any(|field| field.len() > domain::MAX_DRAFT_FIELD_BYTES)
        {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "a draft field exceeds {} bytes",
                    domain::MAX_DRAFT_FIELD_BYTES
                ),
            ));
        }
        if draft.title.trim().is_empty() || draft.commit_message.trim().is_empty() {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "a draft needs a title and a commit message",
            ));
        }
        let workspace_id = {
            let mut inner = self.lock();
            let workspace_id = inner
                .sessions
                .get(&session_id)
                .map(|session| session.workspace_id)
                .ok_or_else(|| {
                    ProtocolError::new(ErrorCode::NotFound, format!("no session {session_id}"))
                })?;
            if let Some(slot) = inner.pr_agents.get_mut(&session_id) {
                *slot = Some(draft);
                crate::actions::run::wake_waiters(&mut inner);
                return Ok(Response::Ack);
            }
            workspace_id
        };
        self.registry
            .broadcast_domain(DaemonEvent::PullRequestDraftReady {
                workspace_id,
                session_id,
                draft,
            });
        Ok(Response::Ack)
    }

    /// Ack when the commit+push+`gh` *starts*.
    pub(crate) fn create_pull_request(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        title: String,
        body: String,
        base: Option<String>,
        draft: bool,
        commit: Option<domain::CommitPlan>,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        if !self.lock().pr_opening.insert(workspace_id) {
            return Ok(Response::Ack);
        }
        let daemon = Arc::clone(self);
        std::thread::Builder::new()
            .name("forge-pr".into())
            .spawn(move || {
                let _guard = PrOpeningGuard {
                    daemon: Arc::clone(&daemon),
                    workspace_id,
                };
                daemon.finish_pull_request(
                    &path,
                    workspace_id,
                    &title,
                    &body,
                    base.as_deref(),
                    draft,
                    commit.as_ref(),
                    None,
                );
            })
            .map_err(|e| {
                let mut inner = self.lock();
                inner.pr_opening.remove(&workspace_id);
                ProtocolError::new(
                    ErrorCode::IoError,
                    format!("cannot start pull request: {e}"),
                )
            })?;

        Ok(Response::Ack)
    }

    /// Commit (when asked), push and `gh pr create`, then broadcast
    /// `PullRequestOpened` either way. Blocks on git and the network, so it
    /// runs on a worker that already holds the workspace's `pr_opening`.
    #[allow(
        clippy::too_many_arguments,
        reason = "the wire request's fields plus the drafting session, passed through"
    )]
    pub(crate) fn finish_pull_request(
        self: &Arc<Self>,
        path: &Path,
        workspace_id: WorkspaceId,
        title: &str,
        body: &str,
        base: Option<&str>,
        draft: bool,
        commit: Option<&domain::CommitPlan>,
        session_id: Option<SessionId>,
    ) {
        self.ensure_env();
        let path_entries = {
            let mut inner = self.lock();
            self.resolved_env(&mut inner).path_entries
        };
        let timeout = self.config().git.fetch_timeout();
        let github_cli = self.config().github.cli(path_entries);
        let result = (|| -> Result<String, git_service::GitError> {
            if let Some(plan) = commit {
                commit_for_pull_request(path, plan)?;
            }
            let remote = git_service::default_remote(path)?.ok_or_else(|| {
                git_service::GitError::CommandFailed {
                    args: vec!["push".into()],
                    status: -1,
                    stderr: "the repository has no remote".into(),
                }
            })?;
            git_service::push(path, &remote, Some(timeout))?;
            let pr = git_service::create_pull_request_with_cli(
                &github_cli,
                path,
                title,
                body,
                base,
                draft,
            )?;
            Ok(pr.url)
        })();
        // A commit or a new branch may have landed before a failure; the GUI
        // must not keep showing them as dirty.
        if let Ok(status) = git_service::status(path) {
            self.apply_workspace_status(workspace_id, &status);
        }
        match result {
            Ok(url) => {
                self.registry
                    .broadcast_domain(DaemonEvent::PullRequestOpened {
                        workspace_id,
                        url: Some(url),
                        error: None,
                        session_id,
                    });
                self.pull_request_cache().invalidate();
                self.refresh_pull_requests_in_background(true);
            }
            Err(error) => {
                self.registry
                    .broadcast_domain(DaemonEvent::PullRequestOpened {
                        workspace_id,
                        url: None,
                        error: Some(error.to_string()),
                        session_id,
                    });
            }
        }
    }

    pub(crate) fn workspace_path(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<PathBuf, ProtocolError> {
        let inner = self.lock();
        inner
            .workspaces
            .get(&workspace_id)
            .map(|ws| ws.path.clone())
            .ok_or_else(|| ProtocolError::not_found("workspace"))
    }

    fn create_worktree(
        self: &Arc<Self>,
        project_id: ProjectId,
        branch: &str,
        base: Option<&str>,
        name: Option<&str>,
    ) -> Result<Response, ProtocolError> {
        self.create_managed_worktree(project_id, branch, base, name)?;
        Ok(Response::Ack)
    }

    /// Shared with `CreateChildSession` (`NewManagedWorktree`).
    pub(crate) fn create_managed_worktree(
        self: &Arc<Self>,
        project_id: ProjectId,
        branch: &str,
        base: Option<&str>,
        name: Option<&str>,
    ) -> Result<Workspace, ProtocolError> {
        let _span = tracing::info_span!("worktree.create", %project_id).entered();
        let (git_root, existing_slugs, project_dir_name) = {
            let inner = self.lock();
            let project = inner
                .projects
                .get(&project_id)
                .ok_or_else(|| ProtocolError::not_found("project"))?;
            let gr = project.git_root.clone().ok_or_else(|| {
                ProtocolError::new(ErrorCode::GitError, "project is not a git repo")
            })?;
            let slugs: HashSet<String> = inner
                .workspaces
                .values()
                .filter(|w| w.project_id == project_id && w.managed_by_app)
                .filter_map(|w| w.path.file_name().map(|s| s.to_string_lossy().into_owned()))
                .collect();
            (
                gr,
                slugs,
                crate::worktrees::project_dir_name(&project.root_path, project_id),
            )
        };

        git_service::validate_branch_name(branch).map_err(git_err)?;
        let project_dir = self.worktrees_root_path().join(project_dir_name);
        let mut taken = existing_slugs;
        let slug = loop {
            let candidate = match name {
                Some(n) => git_service::unique_slug(&taken, n),
                None => git_service::unique_slug(&taken, branch),
            };
            if std::fs::symlink_metadata(project_dir.join(&candidate)).is_err() {
                break candidate;
            }
            taken.insert(candidate);
        };
        let path = project_dir.join(&slug);
        crate::paths::ensure_private_dir(&project_dir)
            .map_err(|e| ProtocolError::new(ErrorCode::IoError, e.to_string()))?;

        git_service::create(&git_root, &path, branch, base).map_err(git_err)?;

        let display_name = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .or_else(|| inferred_display_name(&path, Some(branch)));
        let ws = Workspace {
            id: WorkspaceId::new(),
            project_id,
            kind: WorkspaceKind::GitWorktree,
            path,
            branch: Some(branch.to_owned()),
            display_name,
            managed_by_app: true,
            created_at: Timestamp::now(),
            status: WorkspaceStatus::default(),
        };
        let cleared_ignore = {
            let mut inner = self.lock();
            inner.db.workspaces().upsert(&ws).map_err(db_err)?;
            inner.workspaces.insert(ws.id, ws.clone());
            // A tombstone on this path — an earlier worktree the user forgot,
            // or a half-done removal — would hide the checkout just created.
            // Stored rules are canonical, so the lookup is too.
            let canonical = canonical_or_self(&ws.path);
            match inner.db.ignores().delete(project_id, &canonical) {
                Ok(cleared) => {
                    if let Some(rules) = inner.worktree_ignores.get_mut(&project_id) {
                        rules.retain(|rule| rule.path != canonical);
                    }
                    cleared
                }
                Err(e) => {
                    tracing::warn!(path = %ws.path.display(), error = %e, "clear worktree ignore");
                    false
                }
            }
        };
        if cleared_ignore {
            let rules = self
                .lock()
                .worktree_ignores
                .get(&project_id)
                .cloned()
                .unwrap_or_default();
            self.registry
                .broadcast_domain(DaemonEvent::ProjectWorktreeIgnoresChanged { project_id, rules });
        }
        self.registry
            .broadcast_domain(DaemonEvent::WorkspaceCreated(ws.clone()));
        // After the row exists and the event is out: the worktree is visible
        // immediately in a "setting up" state instead of the request thread
        // freezing for as long as a setup script takes.
        self.start_provisioning(ws.id, ShareTrigger::Created, None);
        Ok(ws)
    }

    /// The rules that apply to a project: its own, or the global
    /// `[worktrees]` list synthesised into rules when it has none.
    ///
    /// One engine, two sources. Merging the two would make it impossible to
    /// *remove* an inherited entry, so a project with rules ignores the global
    /// list entirely and the GUI says which layer is in effect.
    fn rules_for_project(&self, project_id: ProjectId) -> Vec<ShareRule> {
        let stored = {
            let inner = self.lock();
            inner
                .db
                .shares()
                .list_for_project(project_id)
                .unwrap_or_default()
        };
        if !stored.is_empty() {
            return stored;
        }

        let mut synthesised = Vec::new();
        for (position, path) in self.config().worktrees.copy.iter().enumerate() {
            synthesised.push(ShareRule {
                id: ShareRuleId::new(),
                project_id,
                path: path.clone(),
                strategy: ShareStrategy::Copy,
                enabled: true,
                position: u32::try_from(position).unwrap_or(u32::MAX),
                created_at: Timestamp::now(),
            });
        }
        let config = self.config();
        let script = config.worktrees.setup_script.trim();
        if !script.is_empty() {
            synthesised.push(ShareRule {
                id: ShareRuleId::new(),
                project_id,
                // The legacy script has no path of its own: it runs when the
                // worktree is new, which is what an absent `.forge-setup`
                // marker means.
                path: ".forge-setup".to_owned(),
                strategy: ShareStrategy::Run {
                    command: script.to_owned(),
                    timeout_secs: self.config().worktrees.setup_timeout().as_secs(),
                },
                enabled: true,
                position: u32::MAX,
                created_at: Timestamp::now(),
            });
        }
        synthesised
    }

    /// Where one workspace's shares come from and go to.
    ///
    /// The source is the project's `Main` workspace — the primary checkout,
    /// whatever branch it has out — and the store lives in the repository's
    /// common git dir, which every workspace of the project resolves to the
    /// same path.
    fn share_context(
        &self,
        workspace_id: WorkspaceId,
        explicit: bool,
    ) -> Result<(ShareContext, ProjectId), ProtocolError> {
        let (project_id, target, source, git_root) = {
            let inner = self.lock();
            let workspace = inner
                .workspaces
                .get(&workspace_id)
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;
            let project_id = workspace.project_id;
            let target = workspace.path.clone();
            let project = inner
                .projects
                .get(&project_id)
                .ok_or_else(|| ProtocolError::not_found("project"))?;
            let source = inner
                .workspaces
                .values()
                .find(|w| w.project_id == project_id && w.kind == WorkspaceKind::Main)
                .map_or_else(|| project.root_path.clone(), |w| w.path.clone());
            (project_id, target, source, project.git_root.clone())
        };

        // Filesystem and subprocess work, deliberately after the lock is gone.
        let store_root = git_root
            .as_deref()
            .and_then(|root| git_service::common_dir(root).ok());
        let caps = share_apply::capabilities(&source, &target);
        Ok((
            ShareContext {
                store: store_root.as_ref().map(|dir| dir.join(shares::STORE_DIR)),
                backups: store_root.map(|dir| dir.join(shares::BACKUP_DIR)),
                source,
                target,
                caps,
                explicit,
            },
            project_id,
        ))
    }

    /// Bounded reads of the workspace root, off the core lock.
    fn suggest_actions(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let (root, saved) = {
            let inner = self.lock();
            let ws = inner
                .workspaces
                .get(&workspace_id)
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;
            let saved = inner
                .project_actions
                .get(&ws.project_id)
                .cloned()
                .unwrap_or_default();
            (ws.path.clone(), saved)
        };
        let (files, truncated) = crate::actions::detect::read_root(&root);
        let mut suggestions = crate::actions::detect::suggest(&files);
        crate::actions::detect::mark_saved(&mut suggestions, &saved);
        let repo_file = crate::actions::repo::read(&root, &saved);
        Ok(Response::ActionSuggestions {
            workspace_id,
            suggestions,
            repo_file,
            truncated,
        })
    }

    fn set_project_actions(
        &self,
        project_id: ProjectId,
        actions: Vec<ProjectAction>,
    ) -> Result<Response, ProtocolError> {
        let actions = crate::actions::validate_set(project_id, actions)
            .map_err(|e| ProtocolError::new(ErrorCode::InvalidRequest, e.0))?;
        let untagged = {
            let mut inner = self.lock();
            if !inner.projects.contains_key(&project_id) {
                return Err(ProtocolError::not_found("project"));
            }
            inner
                .db
                .actions()
                .replace_for_project(project_id, &actions)
                .map_err(|e| {
                    ProtocolError::new(ErrorCode::Conflict, format!("cannot save actions: {e}"))
                })?;
            let kept: HashSet<ProjectActionId> = actions.iter().map(|a| a.id).collect();
            let workspaces: HashSet<WorkspaceId> = inner
                .workspaces
                .values()
                .filter(|ws| ws.project_id == project_id)
                .map(|ws| ws.id)
                .collect();
            let gone: Vec<SessionId> = inner
                .sessions
                .values()
                .filter(|session| {
                    workspaces.contains(&session.workspace_id)
                        && session
                            .action
                            .as_ref()
                            .is_some_and(|run| !kept.contains(&run.action_id))
                })
                .map(|session| session.id)
                .collect();
            let mut untagged = Vec::with_capacity(gone.len());
            for session_id in gone {
                // A queued task has no process to keep running untagged, and its
                // waiter stops watching once the tag is gone: fail it instead.
                let queued = inner.sessions.get(&session_id).is_some_and(|session| {
                    session.state == SessionState::Starting && session.terminal_id.is_none()
                });
                if queued {
                    Self::set_session_state(
                        &mut inner,
                        session_id,
                        SessionState::Failed {
                            reason: "its action was removed".to_owned(),
                        },
                        None,
                    );
                }
                if let Some(session) = inner.sessions.get_mut(&session_id) {
                    // `launch_command` holds the template; untagged, it must be
                    // the command that ran, port and all, for a later restart.
                    if let (Some(run), Some(command)) =
                        (session.action.take(), session.launch_command.as_mut())
                    {
                        *command = domain::resolve_command(command, run.port);
                    }
                    let snapshot = session.clone();
                    let _ = inner.db.sessions().upsert(&snapshot);
                    untagged.push(snapshot);
                }
            }
            let positioned = actions
                .iter()
                .cloned()
                .zip(0u32..)
                .map(|(action, position)| ProjectAction { position, ..action })
                .collect();
            inner.project_actions.insert(project_id, positioned);
            untagged
        };
        self.broadcast_actions(project_id);
        for session in untagged {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
        Ok(Response::Ack)
    }

    fn broadcast_actions(&self, project_id: ProjectId) {
        let actions = self
            .lock()
            .project_actions
            .get(&project_id)
            .cloned()
            .unwrap_or_default();
        self.registry
            .broadcast_domain(DaemonEvent::ProjectActionsChanged {
                project_id,
                actions,
            });
    }

    fn broadcast_shares(&self, project_id: ProjectId) {
        let rules = {
            let inner = self.lock();
            inner
                .db
                .shares()
                .list_for_project(project_id)
                .unwrap_or_default()
        };
        self.registry
            .broadcast_domain(DaemonEvent::ProjectSharesChanged { project_id, rules });
    }

    /// Keep the managed block of `info/exclude` in step with the rules.
    ///
    /// Without it every provisioned worktree reads as dirty: what Forge injects
    /// is untracked by construction, and a rail full of dirty dots teaches the
    /// user to ignore the one that means something.
    fn sync_local_excludes(&self, project_id: ProjectId, rules: &[ShareRule]) {
        let git_root = {
            let inner = self.lock();
            inner
                .projects
                .get(&project_id)
                .and_then(|p| p.git_root.clone())
        };
        let Some(git_root) = git_root else {
            return;
        };
        let patterns: Vec<String> = rules
            .iter()
            .filter_map(|rule| share_apply::validate(&rule.path).ok())
            .map(|path| format!("/{path}"))
            .collect();
        if let Err(e) = git_service::set_local_excludes(&git_root, &patterns) {
            tracing::warn!(%project_id, error = %e, "could not update info/exclude");
        }
    }

    fn detect_share_candidates(&self, project_id: ProjectId) -> Result<Response, ProtocolError> {
        let (source, git_root) = {
            let inner = self.lock();
            let project = inner
                .projects
                .get(&project_id)
                .ok_or_else(|| ProtocolError::not_found("project"))?;
            let source = inner
                .workspaces
                .values()
                .find(|w| w.project_id == project_id && w.kind == WorkspaceKind::Main)
                .map_or_else(|| project.root_path.clone(), |w| w.path.clone());
            (source, project.git_root.clone())
        };
        let Some(git_root) = git_root else {
            return Err(ProtocolError::new(
                ErrorCode::GitError,
                "project is not a git repo",
            ));
        };

        let reported = git_service::ignored_paths(&git_root).map_err(git_err)?;
        let rules = self.rules_for_project(project_id);
        let (candidates, truncated) = shares::detect::candidates(&source, &reported, &rules);
        Ok(Response::ShareCandidates {
            project_id,
            candidates,
            truncated,
        })
    }

    fn set_project_shares(
        &self,
        project_id: ProjectId,
        rules: Vec<ShareRule>,
    ) -> Result<Response, ProtocolError> {
        if rules.len() > MAX_SHARE_RULES {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!("at most {MAX_SHARE_RULES} rules per project"),
            ));
        }
        let mut normalized = Vec::with_capacity(rules.len());
        for mut rule in rules {
            rule.project_id = project_id;
            rule.path = share_apply::validate(&rule.path)
                .map_err(|e| ProtocolError::new(ErrorCode::InvalidRequest, e.0))?;
            normalized.push(rule);
        }

        {
            let inner = self.lock();
            if !inner.projects.contains_key(&project_id) {
                return Err(ProtocolError::not_found("project"));
            }
            inner
                .db
                .shares()
                .replace_for_project(project_id, &normalized)
                .map_err(db_err)?;
        }
        self.sync_local_excludes(project_id, &normalized);
        self.broadcast_shares(project_id);
        Ok(Response::Ack)
    }

    /// Drop one rule, saying what happens to what it already wrote.
    ///
    /// The cleanup runs over every workspace of the project before the row
    /// goes, and its result is the answer: a removal that silently left files
    /// behind, or silently deleted an agent's edited `.env`, would be equally
    /// wrong.
    fn remove_share_rule(
        &self,
        project_id: ProjectId,
        rule_id: ShareRuleId,
        cleanup: ShareCleanup,
    ) -> Result<Response, ProtocolError> {
        let rules = {
            let inner = self.lock();
            inner
                .db
                .shares()
                .list_for_project(project_id)
                .map_err(db_err)?
        };
        let rule = rules
            .iter()
            .find(|rule| rule.id == rule_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("share rule"))?;

        let workspaces: Vec<WorkspaceId> = {
            let inner = self.lock();
            inner
                .workspaces
                .values()
                .filter(|w| w.project_id == project_id)
                .map(|w| w.id)
                .collect()
        };
        let mut actions = Vec::new();
        if cleanup != ShareCleanup::Leave {
            for workspace_id in workspaces {
                let Ok((ctx, _)) = self.share_context(workspace_id, true) else {
                    continue;
                };
                actions.push(share_apply::clean_up(&ctx, &rule, cleanup));
            }
        }

        let kept: Vec<ShareRule> = rules.into_iter().filter(|r| r.id != rule_id).collect();
        {
            let inner = self.lock();
            inner
                .db
                .shares()
                .replace_for_project(project_id, &kept)
                .map_err(db_err)?;
        }
        self.sync_local_excludes(project_id, &kept);
        self.broadcast_shares(project_id);
        Ok(Response::SharePlan {
            workspace_id: None,
            actions,
        })
    }

    fn preview_shares(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let (ctx, project_id) = self.share_context(workspace_id, true)?;
        let rules = self.rules_for_project(project_id);
        Ok(Response::SharePlan {
            workspace_id: Some(workspace_id),
            actions: share_apply::preview(&ctx, &rules),
        })
    }

    fn share_status(&self, workspace_id: WorkspaceId) -> Result<Response, ProtocolError> {
        let (ctx, project_id) = self.share_context(workspace_id, false)?;
        let rules = self.rules_for_project(project_id);
        Ok(Response::ShareStatus {
            workspace_id,
            entries: share_apply::status(&ctx, &rules),
        })
    }

    fn adopt_into_share_store(
        &self,
        project_id: ProjectId,
        path: String,
    ) -> Result<Response, ProtocolError> {
        let main = {
            let inner = self.lock();
            inner
                .workspaces
                .values()
                .find(|w| w.project_id == project_id && w.kind == WorkspaceKind::Main)
                .map(|w| w.id)
                .ok_or_else(|| ProtocolError::not_found("main workspace"))?
        };
        let (ctx, _) = self.share_context(main, true)?;
        share_apply::adopt_into_store(&ctx, &path)
            .map_err(|e| ProtocolError::new(ErrorCode::IoError, e.to_string()))?;
        Ok(Response::Ack)
    }

    fn materialize_from_share_store(
        &self,
        project_id: ProjectId,
        path: String,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<Response, ProtocolError> {
        let targets: Vec<WorkspaceId> = match workspace_id {
            Some(id) => vec![id],
            None => {
                let inner = self.lock();
                inner
                    .workspaces
                    .values()
                    .filter(|w| w.project_id == project_id)
                    .map(|w| w.id)
                    .collect()
            }
        };
        for target in targets {
            let (ctx, _) = self.share_context(target, true)?;
            if let Err(e) = share_apply::materialize(&ctx, &path) {
                tracing::debug!(%target, error = %e, "materialize skipped");
            }
        }
        Ok(Response::Ack)
    }

    fn list_worktree_ignores(&self, project_id: ProjectId) -> Result<Response, ProtocolError> {
        let inner = self.lock();
        if !inner.projects.contains_key(&project_id) {
            return Err(ProtocolError::not_found("project"));
        }
        let rules = inner
            .worktree_ignores
            .get(&project_id)
            .cloned()
            .unwrap_or_default();
        Ok(Response::WorktreeIgnores(rules))
    }

    /// Replace a project's whole ignore set, then rescan it retroactively.
    ///
    /// Paths are resolved and canonicalized here, exactly as `RemoveWorktree`
    /// writes its tombstone: the plan compares them against git's canonical
    /// paths, and the GC deletes by them.
    fn set_worktree_ignores(
        self: &Arc<Self>,
        project_id: ProjectId,
        rules: Vec<WorktreeIgnore>,
    ) -> Result<Response, ProtocolError> {
        if rules.len() > MAX_WORKTREE_IGNORES {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!("at most {MAX_WORKTREE_IGNORES} rules per project"),
            ));
        }
        let (git_root, existing) = {
            let inner = self.lock();
            let project = inner
                .projects
                .get(&project_id)
                .ok_or_else(|| ProtocolError::not_found("project"))?;
            let git_root = project.git_root.as_deref().map(canonical_or_self);
            let existing = inner
                .worktree_ignores
                .get(&project_id)
                .cloned()
                .unwrap_or_default();
            (git_root, existing)
        };

        let mut normalized: Vec<WorktreeIgnore> = Vec::with_capacity(rules.len());
        for mut rule in rules {
            let configured = rule.path.clone();
            let resolved = match (&git_root, configured.is_absolute()) {
                (Some(gr), false) => gr.join(configured),
                _ => configured,
            };
            let path = canonical_or_self(&resolved);
            if let Some(gr) = &git_root {
                if path == *gr || gr.starts_with(&path) {
                    return Err(ProtocolError::new(
                        ErrorCode::InvalidRequest,
                        "a rule cannot ignore the project's own checkout",
                    ));
                }
            }
            rule.project_id = project_id;
            rule.path = path;
            // Created-at is the daemon's: a path is the identity, and a client
            // re-sending its list must not age the rules it kept.
            rule.created_at = existing
                .iter()
                .find(|old| old.path == rule.path)
                .map_or_else(Timestamp::now, |old| old.created_at);
            normalized.retain(|kept| kept.path != rule.path);
            normalized.push(rule);
        }

        {
            let mut inner = self.lock();
            inner
                .db
                .ignores()
                .replace_for_project(project_id, &normalized)
                .map_err(db_err)?;
            inner
                .worktree_ignores
                .insert(project_id, normalized.clone());
        }
        self.registry
            .broadcast_domain(DaemonEvent::ProjectWorktreeIgnoresChanged {
                project_id,
                rules: normalized,
            });
        // Naming a folder is a request to stop seeing what is under it *now*,
        // not from the next restart on.
        self.rescan_project(project_id);
        // History's orphan roots follow the rules, which its cache fingerprint
        // does not cover.
        self.external_agents_stale.store(true, Ordering::Release);
        Ok(Response::Ack)
    }

    /// Ack when the work *starts*; the outcome arrives as `SharesApplied`.
    ///
    /// A `Run` rule is a subprocess of up to an hour and the GUI drains one
    /// command channel on one thread — the same channel that carries every
    /// keystroke. Provisioning therefore never happens on the request thread,
    /// and never under the core lock.
    fn apply_shares(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        only: Option<Vec<ShareRuleId>>,
    ) -> Result<Response, ProtocolError> {
        // Validates the workspace before anything is spawned.
        let (_, _) = self.share_context(workspace_id, true)?;
        self.start_provisioning(workspace_id, ShareTrigger::Requested, only);
        Ok(Response::Ack)
    }

    /// Provision a workspace on a worker thread, coalescing per workspace.
    pub(crate) fn start_provisioning(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        trigger: ShareTrigger,
        only: Option<Vec<ShareRuleId>>,
    ) {
        {
            let mut inner = self.lock();
            if !inner.provisioning.insert(workspace_id) {
                tracing::debug!(%workspace_id, "provisioning already in flight; coalescing");
                return;
            }
        }

        let daemon = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("forge-shares".into())
            .spawn(move || {
                // The flag is released by a guard: `Daemon::lock` recovers from
                // poisoning, and a panicked worker would otherwise latch it for
                // the life of the daemon.
                let _guard = ProvisioningGuard {
                    daemon: Arc::clone(&daemon),
                    workspace_id,
                };
                let event = daemon.provision_now(workspace_id, trigger, only.as_deref());
                daemon.registry.broadcast_domain(event);
            });
        if let Err(e) = spawned {
            let mut inner = self.lock();
            inner.provisioning.remove(&workspace_id);
            drop(inner);
            self.notice(
                NoticeLevel::Warning,
                format!("could not start provisioning: {e}"),
            );
        }
    }

    fn provision_now(
        &self,
        workspace_id: WorkspaceId,
        trigger: ShareTrigger,
        only: Option<&[ShareRuleId]>,
    ) -> DaemonEvent {
        let (ctx, project_id) = match self.share_context(workspace_id, only.is_some()) {
            Ok(pair) => pair,
            Err(e) => {
                return DaemonEvent::SharesApplied {
                    workspace_id,
                    trigger,
                    actions: Vec::new(),
                    error: Some(e.message),
                }
            }
        };
        let mut rules = self.rules_for_project(project_id);
        if let Some(only) = only {
            rules.retain(|rule| only.contains(&rule.id));
        }
        let actions = share_apply::apply_rules(&ctx, &rules);

        // A run that could do nothing at all is worth a notice; one that
        // skipped a file is not — the checkout exists and is usable either
        // way, which is the rule provisioning has always followed.
        for action in &actions {
            if action.fallback {
                self.notice(
                    NoticeLevel::Info,
                    format!(
                        "{} was copied instead of cloned: this volume has no copy-on-write",
                        action.path
                    ),
                );
            }
        }
        DaemonEvent::SharesApplied {
            workspace_id,
            trigger,
            actions,
            error: None,
        }
    }

    pub(crate) fn remove_worktree(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        force: bool,
    ) -> Result<Response, ProtocolError> {
        let _span = tracing::info_span!("worktree.remove", %workspace_id).entered();
        let (ws, git_root, running) = {
            let mut inner = self.lock();
            let ws = inner
                .workspaces
                .get(&workspace_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;
            let git_root = ws.project_id;
            let git_root = inner
                .projects
                .get(&git_root)
                .and_then(|p| p.git_root.clone());
            let running = inner
                .sessions
                .values()
                .any(|s| s.workspace_id == workspace_id && s.state.is_active());
            if inner.removing.contains(&workspace_id) {
                return Err(ProtocolError::conflict(
                    "the workspace is already being removed",
                ));
            }
            inner.removing.insert(workspace_id);
            (ws, git_root, running)
        };
        let _removing = RemovingGuard {
            daemon: Arc::clone(self),
            workspaces: vec![workspace_id],
        };

        if ws.kind != WorkspaceKind::GitWorktree {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "not a worktree",
            ));
        }
        let git_root = git_root
            .ok_or_else(|| ProtocolError::new(ErrorCode::GitError, "project is not a git repo"))?;

        // Ended sessions (`Exited`/`Failed`/`Orphaned`) are not a reason to refuse.
        if !force {
            let checks = git_service::precheck_remove(&git_root, &ws.path).map_err(git_err)?;
            if running || checks.dirty || checks.merge_or_rebase_in_progress {
                return Err(ProtocolError::precondition_failed(format!(
                    "cannot remove: running_sessions={running}, dirty={}, merge_or_rebase={}",
                    checks.dirty, checks.merge_or_rebase_in_progress
                )));
            }
        }

        // Kill synchronously before rows (and cwd) go: detached SIGKILL would skip (P1).
        if force {
            let session_ids: Vec<SessionId> = {
                let inner = self.lock();
                inner
                    .sessions
                    .values()
                    .filter(|s| s.workspace_id == workspace_id)
                    .map(|s| s.id)
                    .collect()
            };
            self.kill_groups_blocking(&self.kill_targets(&session_ids));
        }

        // DB first (`ON DELETE RESTRICT`). Disk-then-row left a workspace pointing at a gone path.
        let (removed_sessions, updated_sessions) = self.drop_workspace_rows(&ws)?;

        // Replica drops by id: sessions before their workspace.
        for session in updated_sessions {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
        for session_id in removed_sessions {
            self.registry
                .broadcast_domain(DaemonEvent::SessionRemoved { session_id });
        }
        self.registry
            .broadcast_domain(DaemonEvent::WorkspaceRemoved { workspace_id });
        crate::orchestration::flush_events(self);

        // Unmanaged: drop the model row, never someone else's directory. A
        // directory already gone leaves only git's dead bookkeeping, and
        // pruning that is not touching the directory.
        if ws.managed_by_app {
            let force = if force {
                git_service::Force::Yes
            } else {
                git_service::Force::No
            };
            git_service::remove(&git_root, &ws.path, force).map_err(git_err)?;
            worktrees::remove_emptied_project_dir(&ws.path, self.worktrees_root_path());
        } else if !ws.path.exists() {
            git_service::prune(&git_root).map_err(git_err)?;
        }
        Ok(Response::Ack)
    }

    /// FK order. Returns `(removed session ids, re-parented sessions)`. No broadcast.
    fn drop_workspace_rows(
        &self,
        ws: &Workspace,
    ) -> Result<(Vec<SessionId>, Vec<Session>), ProtocolError> {
        let workspace_id = ws.id;
        let mut inner = self.lock();
        let session_ids: Vec<SessionId> = inner
            .sessions
            .values()
            .filter(|s| s.workspace_id == workspace_id)
            .map(|s| s.id)
            .collect();

        // `sessions.workspace_id` is `ON DELETE RESTRICT`.
        let mut updated: Vec<Session> = Vec::new();
        for id in &session_ids {
            updated.extend(Self::delete_session_locked(&mut inner, *id)?);
        }
        inner.db.workspaces().delete(workspace_id).map_err(db_err)?;
        inner.workspaces.remove(&workspace_id);
        crate::orchestration::forget_workspace(&mut inner, workspace_id);
        // One owner, one deletion path.
        inner.status_checks.remove(&workspace_id);
        self.file_index.forget(workspace_id);

        // Row and tombstone fall together: without the rule the next rescan
        // adopts the worktree right back, since neither its directory nor its
        // git registration is Forge's to delete. Written for managed worktrees
        // too — a half-done `git worktree remove` is exactly the case the GC
        // exists for.
        let rule = WorktreeIgnore {
            project_id: ws.project_id,
            path: canonical_or_self(&ws.path),
            scope: IgnoreScope::Exact,
            created_at: Timestamp::now(),
        };
        inner.db.ignores().upsert(&rule).map_err(db_err)?;
        let rules = inner.worktree_ignores.entry(ws.project_id).or_default();
        rules.retain(|old| old.path != rule.path);
        rules.push(rule);

        // Re-parented-on-the-way-out: no update event.
        updated.retain(|s| !session_ids.contains(&s.id));
        Ok((session_ids, updated))
    }

    /// Empty/whitespace clears the label. Never touches the git branch.
    fn rename_workspace(
        &self,
        workspace_id: WorkspaceId,
        display_name: Option<String>,
    ) -> Result<Response, ProtocolError> {
        let mut inner = self.lock();
        let mut workspace = inner
            .workspaces
            .get(&workspace_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("workspace"))?;
        workspace.display_name = display_name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        inner.db.workspaces().upsert(&workspace).map_err(db_err)?;
        inner.workspaces.insert(workspace_id, workspace.clone());
        drop(inner);
        self.registry
            .broadcast_domain(DaemonEvent::WorkspaceUpdated(workspace));
        Ok(Response::Ack)
    }

    /// Git runs with the core lock released.
    fn refresh_workspace_status(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
    ) -> Result<Response, ProtocolError> {
        let (path, project_id) = {
            let mut inner = self.lock();
            let ws = inner
                .workspaces
                .get(&workspace_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;

            // ADR-008: at most one `git status` per workspace every 2 s.
            if !Self::status_check_due(&mut inner, workspace_id, Instant::now()) {
                return Ok(Response::Ack);
            }
            (ws.path, ws.project_id)
        };

        // Missing directory: reconcile now. Ack-and-wait left a dead row until restart.
        let Ok(status) = git_service::status(&path) else {
            if !path.exists() {
                self.rescan_project(project_id);
            }
            return Ok(Response::Ack);
        };
        self.apply_workspace_status(workspace_id, &status);
        Ok(Response::Ack)
    }

    /// Repair path: no-op if the project is gone or not a git repo.
    fn rescan_project(self: &Arc<Self>, project_id: ProjectId) {
        let project = {
            let inner = self.lock();
            inner.projects.get(&project_id).cloned()
        };
        let Some(project) = project else { return };
        let Some(git_root) = project.git_root.clone() else {
            return;
        };
        self.rescan_project_worktrees(project_id, &git_root, &project.root_path);
    }

    /// ADR-008 throttle.
    fn status_check_due(inner: &mut Inner, workspace_id: WorkspaceId, now: Instant) -> bool {
        let due = inner
            .status_checks
            .get(&workspace_id)
            .is_none_or(|last| now.duration_since(*last) >= GIT_STATUS_THROTTLE);
        if due {
            inner.status_checks.insert(workspace_id, now);
        }
        due
    }

    // --- Sessions ---

    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is a separate fact the caller resolved; a parameter struct would only rename them"
    )]
    pub(crate) fn create_session(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        kind: SessionKind,
        provider_id: Option<AgentProviderId>,
        profile_id: Option<AgentProfileId>,
        parent: Option<SessionId>,
        role: SessionRole,
        resume: Option<String>,
        initial_prompt: Option<String>,
        read_only: bool,
    ) -> Result<Response, ProtocolError> {
        self.create_session_with_options(
            workspace_id,
            kind,
            provider_id,
            profile_id,
            parent,
            role,
            resume,
            initial_prompt,
            read_only,
            Default::default(),
            None,
            None,
            false,
        )
    }

    fn trust_review_packs(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        provider_id: AgentProviderId,
        profile_id: Option<AgentProfileId>,
    ) -> Result<Response, ProtocolError> {
        let takes_pack = self
            .lock()
            .agents
            .descriptor(&provider_id)
            .and_then(|descriptor| descriptor.structured_review.as_ref())
            .is_some_and(|style| !style.prints_answer());
        if !takes_pack {
            return Err(ProtocolError::invalid_request(format!(
                "{provider_id} does not use interactive review pack trust"
            )));
        }
        let root = crate::review::packs_root(&self.forge_paths().home);
        crate::review::create_pack_dir(&root).map_err(|error| {
            ProtocolError::new(
                ErrorCode::IoError,
                format!("cannot create {}: {error}", root.display()),
            )
        })?;
        self.create_session_in(
            workspace_id,
            SessionKind::Agent,
            Some(provider_id),
            profile_id,
            None,
            SessionRole::Generic,
            None,
            None,
            false,
            domain::AgentLaunchOptions::default(),
            Some("Trust Forge Review packs".into()),
            None,
            false,
            Some(root),
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "existing internal callers have no model overrides or title; IPC resolves them explicitly"
    )]
    pub(crate) fn create_session_with_options(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        kind: SessionKind,
        provider_id: Option<AgentProviderId>,
        profile_id: Option<AgentProfileId>,
        parent: Option<SessionId>,
        role: SessionRole,
        resume: Option<String>,
        initial_prompt: Option<String>,
        read_only: bool,
        options: domain::AgentLaunchOptions,
        title: Option<String>,
        structured_review: Option<domain::StructuredReview>,
        background: bool,
    ) -> Result<Response, ProtocolError> {
        self.create_session_in(
            workspace_id,
            kind,
            provider_id,
            profile_id,
            parent,
            role,
            resume,
            initial_prompt,
            read_only,
            options,
            title,
            structured_review,
            background,
            None,
        )
    }

    /// `cwd` overrides the workspace's own path for this launch only; a restart
    /// runs in the workspace.
    #[allow(
        clippy::too_many_arguments,
        reason = "the same launch fields as create_session_with_options, plus the directory"
    )]
    fn create_session_in(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        kind: SessionKind,
        provider_id: Option<AgentProviderId>,
        profile_id: Option<AgentProfileId>,
        parent: Option<SessionId>,
        role: SessionRole,
        resume: Option<String>,
        initial_prompt: Option<String>,
        read_only: bool,
        options: domain::AgentLaunchOptions,
        title: Option<String>,
        structured_review: Option<domain::StructuredReview>,
        background: bool,
        cwd: Option<PathBuf>,
    ) -> Result<Response, ProtocolError> {
        let title = title
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty());
        // Take before any validation: an early return must not leave the
        // orchestration variables on a pooled worker for the next session.
        let extra_env = crate::orchestration::take_spawn_env();
        self.ensure_env();
        if let Some(provider) = &provider_id {
            let descriptor = self
                .lock()
                .agents
                .descriptor(provider)
                .cloned()
                .ok_or_else(|| ProtocolError::invalid_request("unknown provider"))?;
            if structured_review.is_some() {
                agents::launch_options::validate_review(&descriptor, &options)
            } else {
                agents::launch_options::validate(&descriptor, &options)
            }
            .map_err(|e| ProtocolError::invalid_request(e.to_string()))?;
        }
        let _span = tracing::info_span!("session.create", %workspace_id, ?kind).entered();

        let profile = self.launch_profile(kind, provider_id.as_ref(), profile_id)?;

        // Version probe is a subprocess: never under the core lock.
        let verified_program = match (kind, provider_id.as_ref()) {
            (SessionKind::Agent, Some(_)) if profile_has_executable(profile.as_ref()) => None,
            (SessionKind::Agent, Some(id)) => Some(self.verified_agent_executable(id)?),
            _ => None,
        };

        // End the guard's temporary lifetime before running the Git subprocess.
        let baseline_path = self
            .lock()
            .workspaces
            .get(&workspace_id)
            .map(|ws| ws.path.clone())
            .ok_or_else(|| ProtocolError::not_found("workspace"))?;
        self.ensure_profile_config_dir(profile.as_ref())?;
        let base_commit = git_service::head_commit(&baseline_path);

        let (cwd, spawn_spec, session) = {
            let mut inner = self.lock();
            let ws = inner
                .workspaces
                .get(&workspace_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;
            if inner.removing.contains(&workspace_id) {
                return Err(ProtocolError::conflict(
                    "the workspace is being removed; no session can start in it",
                ));
            }

            let (parent_id, root_id) = Self::graph_placement(&inner, parent, workspace_id)?;

            let id = SessionId::new();
            let root_session_id = root_id.unwrap_or(id);

            let cwd = cwd.unwrap_or_else(|| ws.path.clone());
            let spec = self.build_spawn_spec(
                &mut inner,
                kind,
                AgentLaunch::new(
                    provider_id.clone(),
                    profile.clone(),
                    verified_program,
                    resume.clone(),
                    initial_prompt.clone(),
                    read_only,
                )
                .map(|launch| {
                    launch
                        .with_options(options.clone())
                        .with_structured_review(structured_review.clone())
                }),
                None,
                None,
                &cwd,
                id,
                &extra_env,
            )?;

            let now = Timestamp::now();
            let session = Session {
                id,
                workspace_id,
                kind,
                role,
                parent_session_id: parent_id,
                root_session_id,
                terminal_id: None,
                editor: None,
                agent_provider_id: provider_id,
                agent_profile_id: profile.as_ref().map(|p| p.id),
                title: SessionTitle {
                    user: title,
                    ..SessionTitle::default()
                },
                state: SessionState::Starting,
                created_at: now,
                launch_command: None,
                last_activity_at: now,
                ended_at: None,
                base_commit,
                activity: if kind == SessionKind::Agent {
                    AgentActivity::starting(now)
                } else {
                    AgentActivity::unknown()
                },
                action: None,
                background,
            };
            inner.db.sessions().upsert(&session).map_err(db_err)?;
            inner.sessions.insert(id, session.clone());
            if let Some(resume) = resume {
                inner.resumed_from.insert(id, resume);
            }
            if read_only {
                inner.read_only.insert(id);
            }
            if options != domain::AgentLaunchOptions::default() {
                inner.launch_options.insert(id, options);
            }
            // Registered with the session, before anyone can learn its id: a
            // draft handed over before the worker waits must still reach it.
            if background {
                inner.pr_agents.insert(id, None);
            }
            (cwd, spec, session)
        };

        self.registry
            .broadcast_domain(DaemonEvent::SessionCreated(session.clone()));

        match self.spawn_terminal(session.id, spawn_spec, true) {
            Ok(terminal_id) => Ok(Response::SessionCreated {
                session_id: session.id,
                terminal_id,
            }),
            Err(reason) => {
                self.mark_session_failed(session.id, reason.clone());
                let _ = cwd;
                Err(ProtocolError::new(ErrorCode::SpawnError, reason))
            }
        }
    }

    /// Open a workspace file in a new editor session.
    ///
    /// The buffer is read here, through `fs-service`, off the core lock; the
    /// editor process never touches the checkout. The control socket is bound
    /// before the spawn, and the supervisor that answers the handshake owns the
    /// socket file for the session's whole life.
    fn create_editor_session(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        relative: &str,
        line: Option<u32>,
        read_only: bool,
        autosave: bool,
    ) -> Result<Response, ProtocolError> {
        self.ensure_env();
        let _span = tracing::info_span!("editor.create", %workspace_id, path = %relative).entered();
        let _operation = self.editor_file_operation();

        // Refusals must not leave a row or a socket, so the read comes first.
        let root = self.workspace_path(workspace_id)?;
        if std::fs::metadata(root.join(relative))
            .map(|meta| meta.is_dir())
            .unwrap_or(false)
        {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!("{relative} is a directory"),
            ));
        }
        let opened = fs_service::read_file(&root, relative).map_err(fs_err)?;
        if opened.binary {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!("{relative} is binary; the terminal editor opens text only"),
            ));
        }
        if opened.too_large {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "{relative} is larger than the editor's {}-byte budget",
                    editor_control::MAX_DOCUMENT_BYTES
                ),
            ));
        }
        self.spawn_editor_session(workspace_id, opened, line, read_only, autosave, None)
    }

    /// Bind, register and spawn an editor for a buffer already read.
    fn spawn_editor_session(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        opened: fs_service::FileContents,
        line: Option<u32>,
        read_only: bool,
        autosave: bool,
        external: Option<u64>,
    ) -> Result<Response, ProtocolError> {
        self.ensure_env();
        let session_id = SessionId::new();
        let supervisor = crate::editor::Supervisor::bind(session_id).map_err(|e| {
            ProtocolError::new(
                ErrorCode::IoError,
                format!("could not bind the editor control socket: {e}"),
            )
        })?;
        let (commands_tx, commands_rx) = flume::bounded(crate::editor::COMMAND_QUEUE);

        let (spec, session) = {
            let mut inner = self.lock();
            let ws = inner
                .workspaces
                .get(&workspace_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;
            if inner.removing.contains(&workspace_id) {
                return Err(ProtocolError::conflict(
                    "the workspace is being removed; no session can start in it",
                ));
            }

            let now = Timestamp::now();
            let session = Session {
                id: session_id,
                workspace_id,
                kind: SessionKind::Editor,
                role: SessionRole::Generic,
                parent_session_id: None,
                root_session_id: session_id,
                terminal_id: None,
                editor: Some(domain::EditorState {
                    path: opened.path.clone(),
                    read_only,
                    ..Default::default()
                }),
                agent_provider_id: None,
                agent_profile_id: None,
                title: SessionTitle::default(),
                state: SessionState::Starting,
                created_at: now,
                launch_command: None,
                last_activity_at: now,
                ended_at: None,
                base_commit: None,
                activity: AgentActivity::unknown(),
                action: None,
                background: false,
            };
            let spec = self.build_spawn_spec(
                &mut inner,
                SessionKind::Editor,
                None,
                Some(EditorLaunch {
                    control_socket: supervisor.socket().to_path_buf(),
                    display_path: opened.path.clone(),
                    line,
                    read_only,
                }),
                None,
                &ws.path,
                session_id,
                &[],
            )?;
            inner.db.sessions().upsert(&session).map_err(db_err)?;
            inner.sessions.insert(session_id, session.clone());
            inner
                .editors
                .insert(session_id, crate::editor::CommandPort::new(commands_tx));
            if let Some(id) = external {
                inner.external_editors.insert(session_id, id);
            }
            (spec, session)
        };

        self.registry
            .broadcast_domain(DaemonEvent::SessionCreated(session.clone()));

        match self.spawn_terminal(
            session.id, spec,
            // `Starting` until the control handshake opens the buffer.
            false,
        ) {
            Ok(terminal_id) => {
                let supervised = supervisor.supervise(
                    self.clone(),
                    crate::editor::OpenSpec {
                        buffer: opened,
                        line,
                        read_only,
                        autosave,
                    },
                    commands_rx,
                );
                if let Err(error) = supervised {
                    let reason = format!("cannot start the editor supervisor: {error}");
                    self.drop_editor_port(session.id);
                    self.mark_session_failed(session.id, reason.clone());
                    let _ = self.kill_session(session.id);
                    return Err(ProtocolError::new(ErrorCode::SpawnError, reason));
                }
                Ok(Response::SessionCreated {
                    session_id: session.id,
                    terminal_id,
                })
            }
            Err(reason) => {
                self.drop_editor_port(session.id);
                self.mark_session_failed(session.id, reason.clone());
                Err(ProtocolError::new(ErrorCode::SpawnError, reason))
            }
        }
    }

    /// Move the caret in a live editor session (R13).
    ///
    /// The command travels the control channel the supervisor already owns, so
    /// nothing here blocks: a saturated queue is `PreconditionFailed` and the
    /// caller retries rather than the request id being dropped.
    fn reveal_in_editor_session(
        &self,
        session_id: SessionId,
        line: u32,
        column: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        let request_id = self.next_editor_request_id();
        self.send_editor_command(
            session_id,
            crate::editor::Outgoing::Reveal {
                request_id,
                line,
                column,
                utf16: false,
                from: None,
            },
        )?;
        Ok(Response::Ack)
    }

    /// Take disk: re-read the file and hand it to the editor as the buffer.
    ///
    /// Read here rather than reusing the conflict's copy, because the point of
    /// the gesture is *what is on disk*, and a third writer may have landed
    /// since the refusal.
    fn reload_editor_buffer(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Result<Response, ProtocolError> {
        let _operation = self.editor_file_operation();
        let (workspace_id, relative) = self.editor_target(session_id)?;
        let root = self.workspace_path(workspace_id)?;
        let opened = match fs_service::read_file(&root, &relative) {
            Ok(opened) => opened,
            Err(fs_service::FsError::NotFound(_)) => {
                self.send_editor_command(
                    session_id,
                    crate::editor::Outgoing::DiscardDeleted {
                        request_id: self.next_editor_request_id(),
                        path: relative,
                    },
                )?;
                return Ok(Response::Ack);
            }
            Err(error) => return Err(fs_err(error)),
        };
        if opened.binary || opened.too_large {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "the file on disk is no longer text this editor can hold",
            ));
        }
        let request_id = self.next_editor_request_id();
        self.send_editor_command(
            session_id,
            crate::editor::Outgoing::Reload {
                request_id,
                text: opened.text,
                revision: Some(opened.revision),
            },
        )?;
        Ok(Response::Ack)
    }

    /// Forward what the person did in a DOM surface.
    ///
    /// Clamped at this boundary, not only in the editor: a client is what can
    /// reach this, and an oversized burst or paste is truncated before it is
    /// forwarded rather than after it is allocated. An empty batch is not sent
    /// at all — it would still cost a frame on the other side.
    fn send_editor_input(
        self: &Arc<Self>,
        session_id: SessionId,
        events: Vec<domain::EditorInputEvent>,
    ) -> Result<Response, ProtocolError> {
        let events = crate::editor_wire::input_to_wire(events);
        if events.is_empty() {
            return Ok(Response::Ack);
        }
        self.send_editor_command(session_id, crate::editor::Outgoing::Input { events })?;
        Ok(Response::Ack)
    }

    /// Tell the editor which lines its surface is showing.
    fn set_editor_view(
        self: &Arc<Self>,
        session_id: SessionId,
        first_line: u32,
        line_count: u32,
    ) -> Result<Response, ProtocolError> {
        let request_id = self.next_editor_request_id();
        self.send_editor_command(
            session_id,
            crate::editor::Outgoing::SetView {
                request_id,
                first_line,
                line_count,
            },
        )?;
        Ok(Response::Ack)
    }

    /// Forward a find-panel command; the answer is the session's next state.
    fn editor_find(
        self: &Arc<Self>,
        session_id: SessionId,
        command: domain::EditorFindCommand,
    ) -> Result<Response, ProtocolError> {
        let command = crate::editor_wire::find_command_to_wire(command)
            .map_err(|reason| ProtocolError::new(ErrorCode::InvalidRequest, reason))?;
        self.send_editor_command(session_id, crate::editor::Outgoing::Find { command })?;
        Ok(Response::Ack)
    }

    /// Keep mine: ask the editor for its draft again.
    ///
    /// The daemon does not hold the draft as state it may write — the copy it
    /// kept is for comparing — so the write stays a request the editor makes,
    /// against the disk revision the refusal already taught it.
    fn overwrite_editor_buffer(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Result<Response, ProtocolError> {
        let request_id = self.next_editor_request_id();
        self.send_editor_command(session_id, crate::editor::Outgoing::Save { request_id })?;
        Ok(Response::Ack)
    }

    /// The workspace and path one editor session is holding.
    pub(crate) fn editor_target(
        &self,
        session_id: SessionId,
    ) -> Result<(WorkspaceId, String), ProtocolError> {
        let inner = self.lock();
        let session = inner
            .sessions
            .get(&session_id)
            .ok_or_else(|| ProtocolError::not_found("session"))?;
        if session.kind != SessionKind::Editor {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "not an editor session",
            ));
        }
        let path = session
            .editor
            .as_ref()
            .map(|state| state.path.clone())
            .ok_or_else(|| ProtocolError::precondition_failed("the buffer has not opened yet"))?;
        Ok((session.workspace_id, path))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "same shape as create_session: separate resolved facts, no natural grouping"
    )]
    fn create_child_session(
        self: &Arc<Self>,
        parent_session_id: SessionId,
        kind: SessionKind,
        provider_id: Option<AgentProviderId>,
        profile_id: Option<AgentProfileId>,
        role: SessionRole,
        policy: ChildWorkspacePolicy,
        initial_prompt: Option<String>,
    ) -> Result<Response, ProtocolError> {
        let (parent_workspace_id, project_id) = {
            let inner = self.lock();
            let parent = inner
                .sessions
                .get(&parent_session_id)
                .ok_or_else(|| ProtocolError::not_found("parent session"))?;
            let workspace_id = parent.workspace_id;
            let project_id = inner.workspaces.get(&workspace_id).map(|w| w.project_id);
            (workspace_id, project_id)
        };

        let workspace_id = match policy {
            ChildWorkspacePolicy::SameWorkspace => parent_workspace_id,
            ChildWorkspacePolicy::ExistingWorkspace(ws) => {
                if !self.lock().workspaces.contains_key(&ws) {
                    return Err(ProtocolError::not_found("workspace"));
                }
                ws
            }
            ChildWorkspacePolicy::NewManagedWorktree { branch_hint, base } => {
                let project_id = project_id.ok_or_else(|| ProtocolError::not_found("workspace"))?;
                let branch = match branch_hint {
                    Some(hint) if !hint.trim().is_empty() => hint,
                    // v7 uuid leading bytes are a timestamp; the tail is unique per call.
                    _ => {
                        let id = SessionId::new().to_string();
                        format!("forge/child-{}", &id[id.len() - 12..])
                    }
                };
                self.create_managed_worktree(project_id, &branch, base.as_deref(), None)?
                    .id
            }
            _ => {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "unsupported child workspace policy",
                ));
            }
        };
        self.create_session(
            workspace_id,
            kind,
            provider_id,
            profile_id,
            Some(parent_session_id),
            role,
            None,
            initial_prompt,
            // A child writes code; only a pull-request review asks for the
            // provider's read-only mode.
            false,
        )
    }

    /// Persist an envelope and either paste it into a live PTY or spawn a child
    /// that starts with it.
    #[allow(
        clippy::too_many_arguments,
        reason = "same shape as create_session: separate resolved facts, no natural grouping"
    )]
    fn send_context(
        self: &Arc<Self>,
        source_session_id: SessionId,
        target_session_id: Option<SessionId>,
        spawn: Option<SendContextSpawn>,
        summary: Option<String>,
        instructions: Option<String>,
        include_transcript: bool,
        max_transcript_bytes: Option<u32>,
    ) -> Result<Response, ProtocolError> {
        match (&target_session_id, &spawn) {
            (Some(_), None) | (None, Some(_)) => {}
            (None, None) => {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "SendContext needs target_session_id or spawn",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "SendContext takes target_session_id or spawn, not both",
                ));
            }
        }

        let summary = crate::context_xfer::clamp_field(summary);
        let instructions = crate::context_xfer::clamp_field(instructions);
        if summary.is_none() && instructions.is_none() && !include_transcript {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "SendContext needs summary, instructions, or include_transcript",
            ));
        }

        let source_label = {
            let inner = self.lock();
            let source = inner
                .sessions
                .get(&source_session_id)
                .ok_or_else(|| ProtocolError::not_found("source session"))?;
            source.title.resolve("session").to_owned()
        };

        let transcript_text = if include_transcript {
            match self.get_session_transcript(source_session_id, None, max_transcript_bytes)? {
                Response::SessionTranscript(t) if !t.text.trim().is_empty() => Some(t.text),
                Response::SessionTranscript(_) => None,
                _ => None,
            }
        } else {
            None
        };

        let mut artifacts: Vec<ContextArtifactRef> = Vec::new();
        if let Some(text) = transcript_text.as_deref() {
            artifacts.push(crate::context_xfer::transcript_artifact(text));
        }

        if let Some(spec) = spawn {
            let prompt = {
                let draft = ContextEnvelope {
                    id: ContextId::new(),
                    source_session_id: Some(source_session_id),
                    target_session_id: None,
                    summary: summary.clone(),
                    instructions: instructions.clone(),
                    artifacts: artifacts.clone(),
                    git_context: None,
                    created_at: Timestamp::now(),
                    run_id: None,
                    task_id: None,
                    kind: None,
                    in_reply_to: None,
                    acked_at: None,
                };
                crate::context_xfer::format_delivery(
                    &draft,
                    &source_label,
                    transcript_text.as_deref(),
                )
            };
            let created = self.create_child_session(
                source_session_id,
                spec.kind,
                spec.provider_id,
                spec.profile_id,
                spec.role,
                spec.workspace_policy,
                Some(prompt),
            )?;
            let (child_id, _) = match &created {
                Response::SessionCreated {
                    session_id,
                    terminal_id,
                } => (*session_id, *terminal_id),
                _ => {
                    return Err(ProtocolError::new(
                        ErrorCode::Internal,
                        "CreateChildSession did not return SessionCreated",
                    ));
                }
            };
            let envelope = ContextEnvelope {
                id: ContextId::new(),
                source_session_id: Some(source_session_id),
                target_session_id: Some(child_id),
                summary,
                instructions,
                artifacts,
                git_context: None,
                created_at: Timestamp::now(),
                run_id: None,
                task_id: None,
                kind: None,
                in_reply_to: None,
                acked_at: None,
            };
            self.lock().db.context().insert(&envelope).map_err(db_err)?;
            return Ok(created);
        }

        let Some(target_id) = target_session_id else {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "SendContext needs target_session_id or spawn",
            ));
        };
        if target_id == source_session_id {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "cannot send context to the same session",
            ));
        }
        let terminal_id = {
            let inner = self.lock();
            let target = inner
                .sessions
                .get(&target_id)
                .ok_or_else(|| ProtocolError::not_found("target session"))?;
            target.terminal_id
        };

        let envelope = ContextEnvelope {
            id: ContextId::new(),
            source_session_id: Some(source_session_id),
            target_session_id: Some(target_id),
            summary,
            instructions,
            artifacts,
            git_context: None,
            created_at: Timestamp::now(),
            run_id: None,
            task_id: None,
            kind: None,
            in_reply_to: None,
            acked_at: None,
        };
        let paste = crate::context_xfer::format_delivery(
            &envelope,
            &source_label,
            transcript_text.as_deref(),
        );
        self.lock().db.context().insert(&envelope).map_err(db_err)?;

        if let Some(terminal_id) = terminal_id {
            let modes = self
                .lock()
                .terminals
                .get(&terminal_id)
                .map(|rt| rt.engine.modes())
                .unwrap_or_default();
            let bytes = crate::context_xfer::encode_context_paste(&paste, &source_label, &modes);
            let _ = self.write_terminal_input(terminal_id, &bytes);
        }
        Ok(Response::Ack)
    }

    /// ADR-010: no cycle, depth ≤ 8, same project.
    fn graph_placement(
        inner: &Inner,
        parent: Option<SessionId>,
        workspace_id: WorkspaceId,
    ) -> Result<(Option<SessionId>, Option<SessionId>), ProtocolError> {
        let Some(parent_id) = parent else {
            return Ok((None, None));
        };
        let parent = inner
            .sessions
            .get(&parent_id)
            .ok_or_else(|| ProtocolError::not_found("parent session"))?;

        let child_project = inner.workspaces.get(&workspace_id).map(|w| w.project_id);
        let parent_project = inner
            .workspaces
            .get(&parent.workspace_id)
            .map(|w| w.project_id);
        if child_project.is_none() || child_project != parent_project {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "child must be in the same project as its parent",
            ));
        }

        let mut depth = 1u32;
        let mut cur = Some(parent_id);
        let mut seen = HashSet::new();
        while let Some(id) = cur {
            if !seen.insert(id) {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "cycle in session graph",
                ));
            }
            depth += 1;
            if depth > MAX_GRAPH_DEPTH {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "session graph too deep",
                ));
            }
            cur = inner.sessions.get(&id).and_then(|s| s.parent_session_id);
        }
        Ok((Some(parent_id), Some(parent.root_session_id)))
    }

    /// Invalid transitions are races (EOF after `Failed`); log and keep the current state.
    pub(crate) fn set_session_state(
        inner: &mut Inner,
        session_id: SessionId,
        next: SessionState,
        terminal_id: Option<TerminalId>,
    ) -> Option<Session> {
        let Some(session) = inner.sessions.get(&session_id) else {
            tracing::warn!(%session_id, "state transition for an unknown session");
            return None;
        };
        if !session.state.can_transition_to(&next) {
            tracing::warn!(
                %session_id,
                from = ?session.state,
                to = ?next,
                "invalid session state transition rejected"
            );
            return None;
        }

        let now = Timestamp::now();
        let ended_at = next.is_terminal().then_some(now);
        let restarting = matches!(next, SessionState::Starting);
        let snapshot = {
            let session = inner.sessions.get_mut(&session_id)?;
            session.state = next;
            session.terminal_id = terminal_id;
            session.ended_at = ended_at;
            if restarting {
                session.last_activity_at = now;
                if session.kind == SessionKind::Agent {
                    session.activity = AgentActivity::starting(now);
                }
            }
            session.clone()
        };
        inner.idle_warned.remove(&session_id);
        if restarting || snapshot.state.is_terminal() {
            inner.pending_prompts.remove(&session_id);
            inner.prompt_gates.remove(&session_id);
            inner.ledger.pointer.remove(&session_id);
            inner
                .ledger
                .subscriptions
                .notify(session_id, protocol::request::SessionEvent::Exit);
        }
        let _ = inner
            .db
            .sessions()
            .update_state(session_id, &snapshot.state, ended_at);
        crate::actions::run::wake_waiters(inner);
        Some(snapshot)
    }

    /// `KillSession` from a client. A stopped `Task` is closed once it has
    /// exited: kept, it would be an exited row, and opening one runs it again.
    /// Internal kills (a restart, a sweep) go through [`Self::kill_session`]
    /// and keep the row.
    fn stop_session(self: &Arc<Self>, session_id: SessionId) -> Result<Response, ProtocolError> {
        {
            let mut inner = self.lock();
            let live_task = inner.sessions.get(&session_id).is_some_and(|session| {
                session.kind == SessionKind::Task && session.state.is_active()
            });
            if live_task {
                inner.close_on_exit.insert(session_id);
            }
        }
        match self.kill_session(session_id) {
            Ok(response) => {
                // A queued task is failed synchronously; it has no exit to wait for.
                self.close_if_stopped(session_id);
                Ok(response)
            }
            Err(error) => {
                self.lock().close_on_exit.remove(&session_id);
                Err(error)
            }
        }
    }

    /// Close a session [`Self::stop_session`] marked, once it is terminal.
    fn close_if_stopped(self: &Arc<Self>, session_id: SessionId) {
        let due = {
            let mut inner = self.lock();
            let ended = inner
                .sessions
                .get(&session_id)
                .is_some_and(|session| session.state.is_terminal());
            ended && inner.close_on_exit.remove(&session_id)
        };
        if due {
            if let Err(error) = self.close_session(session_id) {
                tracing::warn!(%session_id, %error, "could not close a stopped task");
            }
        }
    }

    pub(crate) fn kill_session(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Result<Response, ProtocolError> {
        let _span = tracing::info_span!("session.kill", %session_id).entered();
        let (pgid, kind) = {
            let inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            let Some(term_id) = session.terminal_id else {
                // A task waiting on its dependencies, or one whose PTY is still
                // spawning, has no process yet; the spawn reaps what it started.
                let waiting =
                    session.kind == SessionKind::Task && session.state == SessionState::Starting;
                drop(inner);
                if waiting {
                    self.mark_session_failed(session_id, "stopped before it started".to_owned());
                }
                return Ok(Response::Ack);
            };
            let rt = inner.terminals.get(&term_id);
            (rt.map(|r| r.process_group), session.kind)
        };

        let Some(pgid) = pgid else {
            return Ok(Response::Ack);
        };

        signal_group(pgid, first_kill_signal(kind));

        // Re-check pgid before SIGKILL: the kernel may have recycled it.
        let grace = self.kill_grace();
        let daemon = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(grace);
            if daemon.session_still_owns_pgid(session_id, pgid) {
                signal_group(pgid, nix::sys::signal::Signal::SIGKILL);
            }
        });
        Ok(Response::Ack)
    }

    /// How long a stopped session has between SIGTERM (or SIGHUP) and SIGKILL.
    pub(crate) fn kill_grace(&self) -> Duration {
        self.config().kill_grace()
    }

    /// Guards the delayed SIGKILL in [`Daemon::kill_session`].
    fn session_still_owns_pgid(&self, session_id: SessionId, pgid: i32) -> bool {
        let inner = self.lock();
        inner
            .sessions
            .get(&session_id)
            .and_then(|s| s.terminal_id)
            .and_then(|t| inner.terminals.get(&t))
            .is_some_and(|rt| rt.process_group == pgid)
    }

    /// Blocking kill on shutdown. Detached SIGKILL dies with the process.
    pub fn shutdown_sessions(&self) {
        self.lsp.shutdown_all();
        // Snapshot first: killing is the point of no return, and a command
        // recorded after it would be the shell's, not the program's.
        self.snapshot_launch_commands();
        let targets: Vec<(i32, SessionKind)> = {
            let inner = self.lock();
            inner
                .sessions
                .values()
                .filter(|s| s.state.is_active())
                .filter_map(|s| {
                    let rt = inner.terminals.get(&s.terminal_id?)?;
                    Some((rt.process_group, s.kind))
                })
                .collect()
        };
        if targets.is_empty() {
            return;
        }
        tracing::info!(
            sessions = targets.len(),
            "killing live sessions on shutdown"
        );
        self.kill_groups_blocking(&targets);
    }

    /// Record what each live shell session is running, for resurrect on boot.
    ///
    /// Shells only: an agent session relaunches from its provider and profile,
    /// while a shell that only ever prompted stores nothing and restarts
    /// fresh. A command that cannot be read is not an error — the session
    /// simply restarts as a fresh shell.
    fn snapshot_launch_commands(&self) {
        let shells: Vec<(SessionId, u32)> = {
            let inner = self.lock();
            inner
                .sessions
                .values()
                .filter(|s| s.kind == SessionKind::Shell && s.state.is_active())
                .filter_map(|s| {
                    let rt = inner.terminals.get(&s.terminal_id?)?;
                    Some((s.id, rt.child_pid))
                })
                .collect()
        };
        if shells.is_empty() {
            return;
        }
        let commands = foreground_commands(&shells);
        if commands.is_empty() {
            return;
        }
        let mut inner = self.lock();
        for (id, command) in &commands {
            let Some(session) = inner.sessions.get_mut(id) else {
                continue;
            };
            session.launch_command = Some(command.clone());
            let snap = session.clone();
            if let Err(error) = inner.db.sessions().upsert(&snap) {
                tracing::warn!(%id, %error, "could not persist a session's launch command");
            }
        }
    }

    /// Active sessions that still own a live terminal.
    fn kill_targets(&self, session_ids: &[SessionId]) -> Vec<(i32, SessionKind)> {
        let inner = self.lock();
        session_ids
            .iter()
            .filter_map(|id| {
                let s = inner.sessions.get(id)?;
                s.state.is_active().then_some(())?;
                let rt = inner.terminals.get(&s.terminal_id?)?;
                Some((rt.process_group, s.kind))
            })
            .collect()
    }

    /// Blocking counterpart to [`Daemon::kill_session`]. Use before deleting rows
    /// so detached SIGKILL cannot skip a still-live child (P1).
    fn kill_groups_blocking(&self, targets: &[(i32, SessionKind)]) {
        if targets.is_empty() {
            return;
        }
        for (pgid, kind) in targets {
            signal_group(*pgid, first_kill_signal(*kind));
        }

        let deadline = Instant::now() + self.config().kill_grace();
        while Instant::now() < deadline {
            if !targets.iter().any(|(pgid, _)| group_alive(*pgid)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        for (pgid, _) in targets {
            if group_alive(*pgid) {
                tracing::warn!(pgid, "process group survived the kill grace; SIGKILL");
                signal_group(*pgid, nix::sys::signal::Signal::SIGKILL);
            }
        }
    }

    pub(crate) fn close_session(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Result<Response, ProtocolError> {
        {
            let inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            if session.state.is_active() {
                return Err(ProtocolError::precondition_failed(
                    "session is active; kill it before closing",
                ));
            }
        }

        let updated = {
            let mut inner = self.lock();
            if !inner.sessions.contains_key(&session_id) {
                return Err(ProtocolError::not_found("session"));
            }
            Self::delete_session_locked(&mut inner, session_id)?
        };

        for session in updated {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
        self.registry
            .broadcast_domain(DaemonEvent::SessionRemoved { session_id });
        crate::orchestration::flush_events(self);
        Ok(Response::Ack)
    }

    /// Kills and closes in one call. [`Daemon::close_session`] refuses an
    /// active session, and the state only turns terminal on the PTY's EOF, so
    /// the process group is stopped synchronously and the row goes directly,
    /// as a forced worktree removal does.
    pub(crate) fn kill_and_close_session(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Result<Response, ProtocolError> {
        self.kill_groups_blocking(&self.kill_targets(&[session_id]));
        let updated = {
            let mut inner = self.lock();
            if !inner.sessions.contains_key(&session_id) {
                return Err(ProtocolError::not_found("session"));
            }
            Self::delete_session_locked(&mut inner, session_id)?
        };
        for session in updated {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
        self.registry
            .broadcast_domain(DaemonEvent::SessionRemoved { session_id });
        crate::orchestration::flush_events(self);
        Ok(Response::Ack)
    }

    /// Re-parent children (ADR-010) before deleting. Shared with workspace drop.
    fn delete_session_locked(
        inner: &mut Inner,
        session_id: SessionId,
    ) -> Result<Vec<Session>, ProtocolError> {
        let Some(session) = inner.sessions.get(&session_id).cloned() else {
            return Ok(Vec::new());
        };
        let grandparent = session.parent_session_id;
        let new_root =
            grandparent.and_then(|gp| inner.sessions.get(&gp).map(|s| s.root_session_id));

        let children: Vec<SessionId> = inner
            .sessions
            .values()
            .filter(|s| s.parent_session_id == Some(session_id))
            .map(|s| s.id)
            .collect();

        let mut updated: Vec<Session> = Vec::new();
        for cid in children {
            let Some(child) = inner.sessions.get_mut(&cid) else {
                continue;
            };
            child.parent_session_id = grandparent;
            child.root_session_id = new_root.unwrap_or(cid);
            let root = child.root_session_id;
            updated.push(child.clone());
            updated.extend(Self::rewrite_subtree_root(inner, cid, root));
        }
        // FK: persist re-parented subtree before deleting the closed row.
        for s in &updated {
            let _ = inner.db.sessions().upsert(s);
        }
        inner.db.sessions().delete(session_id).map_err(db_err)?;
        Self::remove_session_cache(inner, session_id);
        Ok(updated)
    }

    fn remove_session_cache(inner: &mut Inner, session_id: SessionId) {
        crate::orchestration::forget_session(inner, session_id);
        inner.sessions.remove(&session_id);
        inner.close_on_exit.remove(&session_id);
        inner.idle_warned.remove(&session_id);
        inner.resumed_from.remove(&session_id);
        inner.read_only.remove(&session_id);
        inner.launch_options.remove(&session_id);
        inner.pending_prompts.remove(&session_id);
        inner.prompt_gates.remove(&session_id);
        inner.pr_agents.remove(&session_id);
        // Runtime is reaped on PTY EOF. Dropping it here races that and leaks a zombie (P1).
    }

    /// Iterative: a corrupted DB row must not hang the daemon.
    fn rewrite_subtree_root(inner: &mut Inner, from: SessionId, root: SessionId) -> Vec<Session> {
        let mut children_by_parent: HashMap<SessionId, Vec<SessionId>> = HashMap::new();
        for s in inner.sessions.values() {
            if let Some(parent) = s.parent_session_id {
                children_by_parent.entry(parent).or_default().push(s.id);
            }
        }

        let mut updated = Vec::new();
        let mut seen: HashSet<SessionId> = HashSet::from([from]);
        let mut stack: Vec<SessionId> = children_by_parent.get(&from).cloned().unwrap_or_default();
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                tracing::warn!(session_id = %id, "cycle in session graph while re-parenting");
                continue;
            }
            if let Some(session) = inner.sessions.get_mut(&id) {
                if session.root_session_id != root {
                    session.root_session_id = root;
                    updated.push(session.clone());
                }
            }
            if let Some(children) = children_by_parent.get(&id) {
                stack.extend(children.iter().copied());
            }
        }
        updated
    }

    fn restart_session(self: &Arc<Self>, session_id: SessionId) -> Result<Response, ProtocolError> {
        let is_task = self
            .lock()
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.kind == SessionKind::Task);
        if is_task {
            return self.restart_action_session(session_id);
        }
        self.ensure_env();
        let (provider_id, profile_id, kind) = {
            let inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            if !session.state.is_terminal() {
                return Err(ProtocolError::precondition_failed(
                    "session is not in a terminal state",
                ));
            }
            match session.kind {
                SessionKind::Agent => (
                    session.agent_provider_id.clone(),
                    session.agent_profile_id,
                    session.kind,
                ),
                kind => (None, None, kind),
            }
        };
        // Missing profile is a refusal: dropping `CLAUDE_CONFIG_DIR` would log into someone else.
        let profile = self.launch_profile(kind, provider_id.as_ref(), profile_id)?;
        let verified_program = match provider_id.as_ref() {
            Some(_) if profile_has_executable(profile.as_ref()) => None,
            Some(id) => Some(self.verified_agent_executable(id)?),
            None => None,
        };
        self.ensure_profile_config_dir(profile.as_ref())?;

        let (spec, session) = {
            let mut inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            // An editor's file path and draft are not daemon state, so there is
            // nothing to replay; reopening from Files is the way back.
            if session.kind == SessionKind::Editor {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "an editor session restarts by reopening its file; the buffer is not daemon state",
                ));
            }
            if !session.state.is_terminal() {
                return Err(ProtocolError::precondition_failed(
                    "session is not in a terminal state",
                ));
            }
            let ws = inner
                .workspaces
                .get(&session.workspace_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("workspace"))?;
            if inner.removing.contains(&session.workspace_id) {
                return Err(ProtocolError::conflict(
                    "the workspace is being removed; the session cannot restart in it",
                ));
            }
            let cwd = ws.path.clone();
            let shell_command = session.launch_command.clone();
            let resume = inner.resumed_from.get(&session_id).cloned();
            let read_only = inner.read_only.contains(&session_id);
            let options = inner
                .launch_options
                .get(&session_id)
                .cloned()
                .unwrap_or_default();
            let spec = self.build_spawn_spec(
                &mut inner,
                session.kind,
                AgentLaunch::new(
                    session.agent_provider_id.clone(),
                    profile.clone(),
                    verified_program,
                    resume,
                    None,
                    read_only,
                )
                .map(|launch| launch.with_options(options)),
                None,
                shell_command.as_deref(),
                &cwd,
                session_id,
                &[],
            )?;

            let updated =
                Self::set_session_state(&mut inner, session_id, SessionState::Starting, None)
                    .ok_or_else(|| {
                        ProtocolError::precondition_failed(
                            "session cannot restart from its current state",
                        )
                    })?;
            // Consumed, not remembered: the command was unfinished business
            // from before the daemon went down. Once re-run it dissolves back
            // into a plain shell instead of haunting every later restart.
            if inner
                .sessions
                .get_mut(&session_id)
                .and_then(|s| s.launch_command.take())
                .is_some()
            {
                let snap = inner
                    .sessions
                    .get(&session_id)
                    .cloned()
                    .ok_or_else(|| ProtocolError::not_found("session"))?;
                inner.db.sessions().upsert(&snap).map_err(db_err)?;
            }
            (spec, updated)
        };

        self.registry
            .broadcast_domain(DaemonEvent::SessionUpdated(session));

        match self.spawn_terminal(session_id, spec, true) {
            Ok(_) => Ok(Response::Ack),
            Err(reason) => {
                self.mark_session_failed(session_id, reason.clone());
                Err(ProtocolError::new(ErrorCode::SpawnError, reason))
            }
        }
    }

    fn rename_session(
        self: &Arc<Self>,
        session_id: SessionId,
        title: Option<String>,
    ) -> Result<Response, ProtocolError> {
        let session = {
            let mut inner = self.lock();
            let session = inner
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            session.title.user = title;
            let snap = session.clone();
            inner.db.sessions().upsert(&snap).map_err(db_err)?;
            snap
        };
        self.registry
            .broadcast_domain(DaemonEvent::SessionUpdated(session));
        Ok(Response::Ack)
    }

    fn set_session_role(
        self: &Arc<Self>,
        session_id: SessionId,
        role: SessionRole,
    ) -> Result<Response, ProtocolError> {
        let session = {
            let mut inner = self.lock();
            let session = inner
                .sessions
                .get_mut(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            session.role = role;
            let snap = session.clone();
            inner.db.sessions().upsert(&snap).map_err(db_err)?;
            snap
        };
        self.registry
            .broadcast_domain(DaemonEvent::SessionUpdated(session));
        Ok(Response::Ack)
    }

    // --- Terminals ---

    /// Resolve `forge-editor` for an integrated session: `[editor] executable`
    /// when set, else the name on the login-shell `PATH`, else the binary
    /// sitting next to this `forge-daemon`. A Finder/Dock launch's login-shell
    /// `PATH` does not include `Contents/MacOS` (or `target/debug`), which is
    /// where the package and `scripts/dev daemon` both lay the editor.
    fn editor_program(&self, env: &ResolvedEnvironment) -> Result<PathBuf, ProtocolError> {
        let config = self.config();
        let configured = config.editor.executable.trim();
        let daemon_exe = std::env::current_exe().ok();
        editor_program_from(configured, env, daemon_exe.as_deref()).ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::SpawnError,
                format!(
                    "forge-editor is not runnable (configured: {configured:?}); build it with \
                     `scripts/dev editor build` or point `[editor] executable` at it"
                ),
            )
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "kind, launch, cwd, and the orchestration env are independent inputs"
    )]
    pub(crate) fn build_spawn_spec(
        &self,
        inner: &mut Inner,
        kind: SessionKind,
        agent: Option<AgentLaunch>,
        editor: Option<EditorLaunch>,
        shell_command: Option<&str>,
        cwd: &Path,
        session_id: SessionId,
        extra_env: &[(String, String)],
    ) -> Result<SpawnSpec, ProtocolError> {
        let env: ResolvedEnvironment = self.resolved_env(inner);
        let mut forge_mcp_for: Option<domain::AgentProviderId> = None;
        let mut spec = match kind {
            SessionKind::Shell | SessionKind::Task => {
                let mut vars: Vec<(String, String)> = env.vars.clone();
                let term = self.session_term(&vars);
                upsert_var(&mut vars, "TERM", &term.term);
                if let Some(dir) = &term.terminfo_dir {
                    upsert_var(&mut vars, "TERMINFO", &dir.to_string_lossy());
                }
                upsert_var(&mut vars, "COLORTERM", "truecolor");
                let mut args = if self.config().sessions.login_shell {
                    vec!["-l".to_owned()]
                } else {
                    vec![]
                };
                // `-c` takes the whole line as one argument, so a command with
                // spaces and pipes survives intact. Without one a shell prompts.
                if let Some(command) = shell_command.map(str::trim).filter(|c| !c.is_empty()) {
                    args.push("-c".to_owned());
                    args.push(command.to_owned());
                }
                SpawnSpec {
                    program: env.shell.clone(),
                    args,
                    cwd: cwd.to_path_buf(),
                    env: vars,
                }
            }
            SessionKind::Agent => {
                let AgentLaunch {
                    provider_id,
                    profile,
                    verified_program,
                    resume,
                    initial_prompt,
                    read_only,
                    options,
                    structured_review,
                } = agent.ok_or_else(|| {
                    ProtocolError::new(ErrorCode::InvalidRequest, "agent session needs a provider")
                })?;
                let profile = profile.as_ref();
                let _span =
                    tracing::info_span!("agent.spawn", provider_id = %provider_id, %session_id)
                        .entered();
                // Never re-pick off PATH by *candidate*: only the probed binary,
                // or the one the profile names, may run. A profile's bare name
                // is still looked up on PATH — that is where the wrapper script
                // standing in for a shell alias lives.
                let program = match profile.and_then(|p| p.executable.clone()) {
                    Some(path) => agents::resolve_executable(&path, &env)
                        .filter(|resolved| is_executable_file(resolved))
                        .ok_or_else(|| {
                            ProtocolError::new(
                                ErrorCode::ProviderNotInstalled,
                                format!(
                                    "the profile's executable is gone or not runnable: {}",
                                    path.display()
                                ),
                            )
                        })?,
                    None => verified_program.ok_or_else(|| {
                        ProtocolError::new(
                            ErrorCode::ProviderNotInstalled,
                            format!("no verified executable for agent provider `{provider_id}`"),
                        )
                    })?,
                };
                let config_dir = profile.and_then(|p| profile_config_dir(p, &env));
                let req = LaunchAgentRequest {
                    provider_id,
                    cwd: cwd.to_path_buf(),
                    extra_args: profile.map(|p| p.args.clone()).unwrap_or_default(),
                    executable_override: Some(program),
                    resume_session_id: resume,
                    initial_prompt,
                    read_only,
                    options,
                    structured_review,
                };
                let mut spec = inner
                    .agents
                    .build_launch_with_config_dir(&req, &env, config_dir.as_deref())
                    .map_err(|e| match e {
                        agents::AgentError::NotInstalled(_) => {
                            ProtocolError::new(ErrorCode::ProviderNotInstalled, e.to_string())
                        }
                        agents::AgentError::ResumeUnsupported(_)
                        | agents::AgentError::PromptUnsupported(_)
                        | agents::AgentError::ReviewUnsupported(_) => {
                            ProtocolError::new(ErrorCode::InvalidRequest, e.to_string())
                        }
                        agents::AgentError::InvalidLaunchOptions(_) => {
                            ProtocolError::new(ErrorCode::InvalidRequest, e.to_string())
                        }
                        _ => ProtocolError::new(ErrorCode::SpawnError, e.to_string()),
                    })?;
                // Provider-shaped: agents decides whether this launch needs an
                // attention adapter. Daemon only supplies the on-disk assets (P2).
                if let Some(assets) = &self.attention_assets {
                    if let Some(descriptor) = inner.agents.descriptor(&req.provider_id) {
                        agents::inject_attention(descriptor, &mut spec, assets);
                    }
                }
                if !req.read_only {
                    forge_mcp_for = Some(req.provider_id.clone());
                }
                spec
            }
            SessionKind::Editor => {
                let EditorLaunch {
                    control_socket,
                    display_path,
                    line,
                    read_only,
                } = editor.ok_or_else(|| {
                    ProtocolError::new(
                        ErrorCode::InvalidRequest,
                        "an editor session is created by CreateEditorSession",
                    )
                })?;
                let mut vars: Vec<(String, String)> = env.vars.clone();
                let term = self.session_term(&vars);
                upsert_var(&mut vars, "TERM", &term.term);
                if let Some(dir) = &term.terminfo_dir {
                    upsert_var(&mut vars, "TERMINFO", &dir.to_string_lossy());
                }
                upsert_var(&mut vars, "COLORTERM", "truecolor");
                // The socket rides the environment, not argv: a path in argv is
                // visible in `ps`, and the editor takes the env as its default.
                upsert_var(
                    &mut vars,
                    "FORGE_EDITOR_CONTROL",
                    &control_socket.to_string_lossy(),
                );
                // `--control` is how the binary selects integrated mode; the
                // env names the same socket so a `ps` of the child still shows
                // it, and so a wrapper that dropped argv can recover.
                let mut args = vec![
                    "--control".to_owned(),
                    control_socket.to_string_lossy().into_owned(),
                ];
                // The DOM surface's editor never paints: no raw mode, no ANSI,
                // and the PTY it still runs under carries nothing. The PTY
                // stays because it is how every session is spawned and reaped.
                if self.config().editor.surface == crate::config::EditorSurface::Dom {
                    args.push("--headless".to_owned());
                }
                if read_only {
                    args.push("--read-only".to_owned());
                }
                if let Some(line) = line {
                    args.push(format!("+{line}"));
                }
                args.push("--".to_owned());
                args.push(display_path);
                SpawnSpec {
                    program: self.editor_program(&env)?,
                    args,
                    cwd: cwd.to_path_buf(),
                    env: vars,
                }
            }
            _ => {
                return Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "unsupported session kind",
                ))
            }
        };
        upsert_var(&mut spec.env, "FORGE_SESSION_ID", &session_id.to_string());
        upsert_var(&mut spec.env, "FORGE_WORKSPACE", &cwd.to_string_lossy());
        if let Some(socket) = self.bound_socket() {
            upsert_var(&mut spec.env, "FORGE_SOCKET", &socket.to_string_lossy());
        }
        for (key, value) in extra_env {
            upsert_var(&mut spec.env, key, value);
        }
        if let Some((run, task, attempt)) = crate::orchestration::identity_for(inner, session_id) {
            upsert_var(&mut spec.env, "FORGE_RUN_ID", &run);
            if let Some(task) = task {
                upsert_var(&mut spec.env, "FORGE_TASK_ID", &task);
            }
            if let Some(attempt) = attempt {
                upsert_var(&mut spec.env, "FORGE_ATTEMPT_ID", &attempt);
            }
            upsert_var(&mut spec.env, "FORGECTL_JSON", "1");
        }
        // Agents call `forge-daemon session|context …` with FORGE_SESSION_ID;
        // the daemon binary's directory must be on PATH inside the PTY.
        prepend_daemon_bin_to_path(&mut spec.env);
        // After the env above: the server's identity is the session's final one.
        if let (Some(provider_id), Some(command)) = (forge_mcp_for, &self.forge_mcp) {
            if let Some(descriptor) = inner.agents.descriptor(&provider_id) {
                let env = spec
                    .env
                    .iter()
                    .filter(|(key, _)| FORGE_MCP_ENV.contains(&key.as_str()))
                    .cloned()
                    .collect();
                agents::inject_forge_mcp(
                    descriptor,
                    &mut spec,
                    &agents::ForgeMcp {
                        command: command.clone(),
                        env,
                    },
                );
            }
        }
        Ok(spec)
    }

    /// How a launch of `provider_id` will reach Forge, so its prompt names
    /// what it has; matches the injection in [`Self::build_spawn_spec`].
    pub(crate) fn tool_surface(
        &self,
        inner: &Inner,
        provider_id: &domain::AgentProviderId,
        read_only: bool,
    ) -> domain::orchestration::ToolSurface {
        let mcp = !read_only
            && self.forge_mcp.is_some()
            && inner
                .agents
                .descriptor(provider_id)
                .is_some_and(agents::accepts_forge_mcp);
        if mcp {
            domain::orchestration::ToolSurface::Mcp
        } else {
            domain::orchestration::ToolSurface::Cli
        }
    }

    pub(crate) fn spawn_terminal(
        self: &Arc<Self>,
        session_id: SessionId,
        spec: SpawnSpec,
        run_to_running: bool,
    ) -> Result<TerminalId, String> {
        self.spawn_terminal_watching(session_id, spec, run_to_running, None)
    }

    /// [`Self::spawn_terminal`] with an action's output watch, handed to the
    /// PTY thread before it reads so the first line cannot slip past it.
    pub(crate) fn spawn_terminal_watching(
        self: &Arc<Self>,
        session_id: SessionId,
        spec: SpawnSpec,
        run_to_running: bool,
        watch: Option<crate::actions::ready::OutputWatch>,
    ) -> Result<TerminalId, String> {
        let _span = tracing::info_span!("terminal.spawn", %session_id).entered();
        let size = PtySize {
            cols: 80,
            rows: 24,
            pixel_width: 0,
            pixel_height: 0,
        }
        .sanitized();
        let scrollback = self.config().effective_scrollback() as usize;
        let mut handle = self
            .pty_backend
            .spawn(&spec, size)
            .map_err(|e| e.to_string())?;
        let reader = handle.reader();
        let writer: crate::terminal::SharedWriter = Arc::new(Mutex::new(handle.writer()));
        let child_pid = handle.child_pid();
        let process_group = handle.process_group();
        let terminal_id = TerminalId::new();

        let runtime = TerminalRuntime {
            id: terminal_id,
            session_id,
            pty: handle,
            writer,
            engine: AlacrittyEngine::with_scrollback(size, scrollback),
            delta_builder: DeltaBuilder::new(),
            emit_seq: 0,
            last_emit: None,
            pending_damage: false,
            size,
            child_pid,
            process_group,
            last_title: None,
            last_activity_broadcast: Instant::now(),
        };

        let session = {
            let mut inner = self.lock();
            inner.terminals.insert(terminal_id, runtime);
            // An editor session stays `Starting` until its control handshake
            // opens the buffer: the supervisor flips it to `Running`, or fails
            // it when the editor never answers. Everything else runs the
            // moment its PTY exists.
            let session = if run_to_running {
                Self::set_session_state(
                    &mut inner,
                    session_id,
                    SessionState::Running,
                    Some(terminal_id),
                )
            } else {
                inner.sessions.get_mut(&session_id).map(|session| {
                    session.terminal_id = Some(terminal_id);
                    session.clone()
                })
            };
            match session {
                Some(snapshot) => snapshot,
                None => {
                    let orphan = inner.terminals.remove(&terminal_id);
                    drop(inner);
                    // A stop that landed while the PTY was spawning wins: no
                    // `pty_loop` will reap this child, so it is killed and reaped here.
                    if let Some(mut orphan) = orphan {
                        signal_group(orphan.process_group, nix::sys::signal::Signal::SIGKILL);
                        reap_child(orphan.child_pid, orphan.pty.as_mut());
                    }
                    return Err("session left Starting during spawn".into());
                }
            }
        };

        self.registry
            .broadcast_domain(DaemonEvent::SessionUpdated(session));

        let daemon = self.clone();
        std::thread::spawn(move || pty_loop(daemon, terminal_id, reader, watch));

        Ok(terminal_id)
    }

    /// `AttachTerminal` from `client`, subscribed together with its snapshot.
    /// The server must call [`crate::registry::ClientRegistry::finish_attach`] once the
    /// `AttachAck` is queued, or the client never receives a delta.
    pub(crate) fn attach_client(
        &self,
        client: domain::ClientId,
        terminal_id: TerminalId,
        size: PtySize,
    ) -> Result<Response, ProtocolError> {
        if self.resetting.load(Ordering::SeqCst) {
            return Err(ProtocolError::conflict("factory reset is in progress"));
        }
        self.attach_terminal(terminal_id, size, Some(client))
    }

    /// Adopt `size` only for the first subscriber. Later attaches use `ResizeTerminal`.
    fn attach_terminal(
        &self,
        terminal_id: TerminalId,
        size: PtySize,
        client: Option<domain::ClientId>,
    ) -> Result<Response, ProtocolError> {
        let _span = tracing::info_span!("terminal.attach", %terminal_id).entered();
        let size = size.sanitized();
        let shared = self.registry.subscriber_count(terminal_id) > 0;
        let (snapshot, update) = {
            let mut inner = self.lock();
            let rt = inner
                .terminals
                .get_mut(&terminal_id)
                .ok_or_else(|| ProtocolError::not_found("terminal"))?;
            if rt.size != size && !shared {
                let _ = rt.pty.resize(size);
                rt.engine.resize(size);
                rt.size = size;
            }
            let mut snap = rt
                .delta_builder
                .snapshot(&rt.engine, DEFAULT_SCROLLBACK_TAIL);
            snap.seq = rt.emit_seq;
            if let Some(client) = client {
                self.registry.begin_attach(client, terminal_id);
            }
            let update = Self::touch_activity(&mut inner, terminal_id, false);
            (snap, update)
        };
        if let Some(session) = update {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
        Ok(Response::AttachAck { snapshot })
    }

    /// Clone the writer and release the core lock before the write: a full PTY buffer blocks.
    fn write_terminal_input(
        &self,
        terminal_id: TerminalId,
        bytes: &[u8],
    ) -> Result<Response, ProtocolError> {
        let writer = {
            let inner = self.lock();
            inner
                .terminals
                .get(&terminal_id)
                .map(|rt| Arc::clone(&rt.writer))
                .ok_or_else(|| ProtocolError::not_found("terminal"))?
        };
        // User input invalidates idle before a competing prompt can decide to submit.
        let mut writer = writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session_id = {
            let inner = self.lock();
            inner.terminals.get(&terminal_id).and_then(|rt| {
                // Switching panes can batch focus reports, but never edits a draft.
                let focus_only = bytes
                    .chunks(3)
                    .all(|chunk| matches!(chunk, b"\x1b[I" | b"\x1b[O"))
                    && rt.engine.modes().focus_events;
                (!focus_only).then_some(rt.session_id)
            })
        };
        let moved = session_id.and_then(|id| {
            crate::orchestration::note_user_input(self, id).map(|state| (id, state))
        });
        let written = writer
            .write_all(bytes)
            .and_then(|_| writer.flush())
            .map_err(|e| ProtocolError::new(ErrorCode::IoError, e.to_string()));
        drop(writer);
        // The run's row is written to SQLite, so never under the PTY writer lock.
        if let Some((id, state)) = moved {
            crate::spec_runs::note_activity(self, id, state);
        }
        written?;
        self.note_client_activity(terminal_id);
        Ok(Response::Ack)
    }

    fn resize_terminal(
        &self,
        terminal_id: TerminalId,
        size: PtySize,
    ) -> Result<Response, ProtocolError> {
        let size = size.sanitized();
        let mut inner = self.lock();
        let rt = inner
            .terminals
            .get_mut(&terminal_id)
            .ok_or_else(|| ProtocolError::not_found("terminal"))?;
        rt.pty
            .resize(size)
            .map_err(|e| ProtocolError::new(ErrorCode::IoError, e.to_string()))?;
        rt.engine.resize(size);
        rt.size = size;
        let update = Self::touch_activity(&mut inner, terminal_id, false);
        drop(inner);
        if let Some(session) = update {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
        Ok(Response::Ack)
    }

    /// Clamp wire `from_line`/`count` before `rows` allocates under the core lock.
    fn fetch_scrollback(
        &self,
        terminal_id: TerminalId,
        from_line: i64,
        count: u32,
    ) -> Result<Response, ProtocolError> {
        if count == 0 {
            return Ok(Response::ScrollbackRows(ScrollbackRows {
                snapshot: None,
                generation: 0,
                from_line,
                rows: Vec::new(),
            }));
        }
        if count > MAX_SCROLLBACK_FETCH {
            return Err(ProtocolError::invalid_request(format!(
                "count {count} exceeds the maximum of {MAX_SCROLLBACK_FETCH} rows per fetch"
            )));
        }
        if from_line < 0 {
            return Err(ProtocolError::invalid_request(
                "from_line is an absolute scrollback index and cannot be negative",
            ));
        }

        let inner = self.lock();
        let rt = inner
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| ProtocolError::not_found("terminal"))?;
        let count = count.min(MAX_SCROLLBACK_FETCH_CELLS / u32::from(rt.size.cols.max(1)));
        let len = rt.engine.scrollback_len() as i64;
        let start = from_line
            .checked_sub(len)
            .ok_or_else(|| ProtocolError::invalid_request("from_line is out of range"))?;
        // Stops at the live screen: a client caches these rows by absolute index, and a
        // screen row cached that way would stand in for the history it later becomes.
        let end = start
            .checked_add(i64::from(count))
            .ok_or_else(|| ProtocolError::invalid_request("from_line + count is out of range"))?
            .min(0);
        let rows = if start < end {
            rt.engine.rows(start..end)
        } else {
            Vec::new()
        };
        Ok(Response::ScrollbackRows(ScrollbackRows {
            snapshot: None,
            generation: rt.engine.scrollback_generation(),
            from_line,
            rows,
        }))
    }

    fn send_signal(
        &self,
        session_id: SessionId,
        signal: Signal,
        foreground: bool,
    ) -> Result<Response, ProtocolError> {
        let Some(num) = signal.number() else {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "unknown signal",
            ));
        };
        let pgid = {
            let inner = self.lock();
            let session = inner
                .sessions
                .get(&session_id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            session
                .terminal_id
                .and_then(|t| inner.terminals.get(&t))
                // `tcgetpgrp` is one non-blocking ioctl; it may run under the core lock.
                .map(|r| {
                    foreground
                        .then(|| r.pty.foreground_process_group())
                        .flatten()
                        .filter(|group| *group > 0)
                        .unwrap_or(r.process_group)
                })
        };
        if let Some(pgid) = pgid {
            if let Ok(sig) = nix::sys::signal::Signal::try_from(num) {
                signal_group(pgid, sig);
            }
        }
        Ok(Response::Ack)
    }

    // --- PTY thread callbacks ---

    pub fn has_subscribers(&self, terminal_id: TerminalId) -> bool {
        self.registry.has_subscribers(terminal_id)
    }

    pub(crate) fn recover_client(&self, client: domain::ClientId) {
        let inner = self.lock();
        self.registry.recover(client, |terminal_id| {
            let rt = inner.terminals.get(&terminal_id)?;
            let mut snapshot = rt.engine.snapshot(DEFAULT_SCROLLBACK_TAIL);
            snapshot.seq = rt.emit_seq;
            Some(DaemonEvent::TerminalResync {
                terminal_id,
                snapshot,
            })
        });
    }

    /// Feed and publish immediately, without ending an open synchronized frame.
    pub fn pump_terminal(
        self: &Arc<Self>,
        terminal_id: TerminalId,
        bytes: &[u8],
        note: bool,
    ) -> bool {
        self.pump_terminal_batch(terminal_id, bytes, note, true, false)
            .subscribed
    }

    pub(crate) fn pump_terminal_batch(
        self: &Arc<Self>,
        terminal_id: TerminalId,
        bytes: &[u8],
        note: bool,
        force_emit: bool,
        eof: bool,
    ) -> crate::terminal::PumpStatus {
        let mut next_wake = None;
        let subscribed;

        let mut reply = None;
        let bell;
        let mut session_update = None;
        let mut title_write = None;
        let clipboard;

        {
            let mut inner = self.lock();
            // Read under the core lock with the attach that subscribes: sampled
            // before it, a paint that lands after the attach snapshot is fed and
            // then dropped with no delta and no wake to publish it.
            subscribed = self.registry.has_subscribers(terminal_id);
            let Some(rt) = inner.terminals.get_mut(&terminal_id) else {
                return crate::terminal::PumpStatus {
                    subscribed,
                    next_wake,
                };
            };

            let (replies, publish_damage) = rt.feed(bytes);
            rt.pending_damage |= publish_damage;
            if eof {
                rt.pending_damage |= rt.engine.finish_sync();
            }
            if !replies.is_empty() {
                reply = Some((Arc::clone(&rt.writer), replies));
            }
            // Independent of the emit clock: a copy is a gesture, not damage.
            clipboard = rt.take_clipboard();
            // Attention must reach the rail even when nobody watches the grid.
            bell = rt.engine.take_bell();

            let now = Instant::now();
            let emit_at = rt
                .last_emit
                .map_or(now, |last| last + crate::terminal::FRAME);
            let emit = subscribed && rt.pending_damage && (force_emit || now >= emit_at);
            if emit {
                rt.pending_damage = false;
                rt.last_emit = Some(now);
            }
            next_wake = rt.engine.sync_deadline();
            if subscribed && rt.pending_damage {
                next_wake = Some(next_wake.map_or(emit_at, |sync| sync.min(emit_at)));
            }
            if emit {
                // Once per emitted delta, not per engine feed.
                rt.emit_seq += 1;
                let seq = rt.emit_seq;
                let mut delta = rt.delta_builder.delta(&mut rt.engine);
                delta.seq = seq;
                // Empty OSC 2 is a reset, stored as `None` so resolve falls back.
                // `is_some()` on the raw string pinned a stale title; `Some("")`
                // would pin an empty one and blank the rail row.
                let title = SessionTitle::osc_str(rt.engine.title());
                let new_title = (title != rt.last_title.as_deref()).then(|| {
                    rt.last_title = title.map(str::to_owned);
                    rt.last_title.clone()
                });
                let session_id = rt.session_id;
                let delta_event = DaemonEvent::TerminalDelta { terminal_id, delta };

                {
                    let inner_ref = &*inner;
                    self.registry
                        .route_terminal_delta(terminal_id, &delta_event, || {
                            let rt = inner_ref
                                .terminals
                                .get(&terminal_id)
                                .expect("terminal exists while its delta is routed");
                            let mut snap = rt.engine.snapshot(DEFAULT_SCROLLBACK_TAIL);
                            snap.seq = seq;
                            DaemonEvent::TerminalResync {
                                terminal_id,
                                snapshot: snap,
                            }
                        });
                }

                if let Some(title) = new_title {
                    if let Some(session) = inner.sessions.get_mut(&session_id) {
                        session.title.terminal = title.clone();
                        session_update = Some(session.clone());
                        // Rows are purged at the next start unless history persists.
                        if self.config().sessions.persist_history {
                            title_write = Some((session_id, title));
                        }
                    }
                }
            }

            if note {
                if let Some(session) =
                    Self::touch_activity(&mut inner, terminal_id, session_update.is_some())
                {
                    session_update = Some(session);
                }
            }
            // Enqueue under inner so activity snapshots cannot overtake editor retargets.
            if let Some(session) = session_update.take() {
                self.registry
                    .broadcast_domain(DaemonEvent::SessionUpdated(session));
            }
        }

        if let Some((writer, replies)) = reply {
            let _ = crate::terminal::write_pty(&writer, &replies);
        }
        if let Some((session_id, title)) = title_write {
            if let Err(error) = self
                .context_writer
                .set_terminal_title(session_id, title.as_deref())
            {
                tracing::debug!(%error, "terminal title not persisted");
            }
        }
        if bell {
            self.registry
                .broadcast_domain(DaemonEvent::TerminalBell { terminal_id });
        }
        if let Some(text) = clipboard {
            self.registry
                .broadcast_domain(DaemonEvent::ClipboardStore { terminal_id, text });
        }
        if note && !subscribed {
            self.registry
                .notify_non_subscribers(terminal_id, DaemonEvent::TerminalActivity { terminal_id });
        }
        crate::terminal::PumpStatus {
            subscribed,
            next_wake,
        }
    }

    /// Runtime-only `last_activity_at`. Never touches the DB. Caller holds the core lock.
    fn touch_activity(inner: &mut Inner, terminal_id: TerminalId, force: bool) -> Option<Session> {
        let now = Timestamp::now();
        let rt = inner.terminals.get_mut(&terminal_id)?;
        let session_id = rt.session_id;
        let due =
            force || rt.last_activity_broadcast.elapsed() >= crate::terminal::ACTIVITY_BROADCAST;
        if due {
            rt.last_activity_broadcast = Instant::now();
        }
        let session = inner.sessions.get_mut(&session_id)?;
        session.last_activity_at = now;
        let snapshot = due.then(|| session.clone());
        // Next quiet spell is a new event.
        inner.idle_warned.remove(&session_id);
        snapshot
    }

    /// Client-driven activity (keystrokes, attach, resize). Without this a quiet reader ages.
    fn note_client_activity(&self, terminal_id: TerminalId) {
        let mut inner = self.lock();
        let update = Self::touch_activity(&mut inner, terminal_id, false);
        if let Some(session) = update {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
    }

    pub fn on_terminal_exited(self: &Arc<Self>, terminal_id: TerminalId) {
        // Reap outside the core lock.
        let Some(mut rt) = ({
            let mut inner = self.lock();
            if let Some(rt) = inner.terminals.get(&terminal_id) {
                self.registry.finish_terminal(terminal_id, || {
                    let mut snapshot = rt.engine.snapshot(DEFAULT_SCROLLBACK_TAIL);
                    snapshot.seq = rt.emit_seq;
                    DaemonEvent::TerminalResync {
                        terminal_id,
                        snapshot,
                    }
                });
            }
            inner.terminals.remove(&terminal_id)
        }) else {
            return;
        };
        let session_id = rt.session_id;
        let status = reap_child(rt.child_pid, rt.pty.as_mut());
        let state = SessionState::Exited {
            code: status.code,
            signal: status.signal,
        };

        let session = {
            let mut inner = self.lock();
            // Failed-spawn racing EOF stays Failed.
            Self::set_session_state(&mut inner, session_id, state, None)
        };
        if let Some(session) = session {
            crate::orchestration::note_session_exit(self, session.id);
            crate::spec_runs::note_session_exit(self, session.id);
            // Transcript just finished: invalidate so History does not wait the TTL.
            if session.kind == SessionKind::Agent {
                self.external_agents_stale.store(true, Ordering::Release);
            }
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
            self.close_if_stopped(session_id);
        }
    }

    /// The editor's control handshake completed: the buffer is open and the
    /// session may run. Keeps the terminal id `set_session_state` would clear.
    pub(crate) fn set_editor_running(self: &Arc<Self>, session_id: SessionId) -> Option<Session> {
        let mut inner = self.lock();
        let terminal_id = inner.sessions.get(&session_id)?.terminal_id;
        let session =
            Self::set_session_state(&mut inner, session_id, SessionState::Running, terminal_id)?;
        self.registry
            .broadcast_domain(DaemonEvent::SessionUpdated(session.clone()));
        Some(session)
    }

    /// Publish metadata under the state lock so a queued old path cannot follow a move.
    pub(crate) fn record_editor_state(
        self: &Arc<Self>,
        session_id: SessionId,
        mut state: domain::EditorState,
    ) {
        let mut inner = self.lock();
        let Some(session) = inner.sessions.get_mut(&session_id) else {
            return;
        };
        if let Some(current) = &session.editor {
            state.path.clone_from(&current.path);
        }
        session.editor = Some(state);
        self.registry
            .broadcast_domain(DaemonEvent::SessionUpdated(session.clone()));
    }

    /// Which surface an integrated editor session presents.
    ///
    /// Read for the handshake: the GUI has to know which pane to mount before
    /// an editor session exists, and the config is not otherwise public.
    #[must_use]
    pub fn editor_surface(&self) -> crate::config::EditorSurface {
        self.config().editor.surface
    }

    /// The next id for a request the daemon mints on a control channel.
    ///
    /// The handshake uses 1 and the editor's own requests start at 1_000, so
    /// this counter starts above both: an id in a log names one side.
    pub(crate) fn next_editor_request_id(&self) -> u64 {
        use std::sync::atomic::Ordering;
        self.editor_requests.fetch_add(1, Ordering::Relaxed)
    }

    /// Gutter marks for an editor's buffer, or `None` when git cannot say.
    ///
    /// `git diff` is a subprocess, so it runs on the supervisor thread and off
    /// the core lock — the lock is taken only to clone the workspace root. A
    /// failure is `None` rather than an error: a gutter is decoration, and
    /// losing the buffer over it would be the wrong trade.
    pub(crate) fn editor_git_marks(
        self: &Arc<Self>,
        session_id: SessionId,
        relative: &str,
        text: &str,
    ) -> Option<Vec<editor_control::WireMark>> {
        let workspace_id = {
            let inner = self.lock();
            inner.sessions.get(&session_id)?.workspace_id
        };
        let root = self.workspace_path(workspace_id).ok()?;
        let lines = u32::try_from(text.lines().count()).unwrap_or(u32::MAX);
        if lines as usize > crate::editor::MAX_GIT_MARKS {
            tracing::warn!(%session_id, lines, "editor gutter marks skipped: over budget");
            return Some(Vec::new());
        }
        let marks = git_service::file_marks(&root, relative, lines).ok()?;
        Some(
            marks
                .into_iter()
                .map(|mark| editor_control::WireMark {
                    line: mark.line,
                    kind: match mark.kind {
                        git_service::MarkKind::Added => editor_control::WireMarkKind::Added,
                        git_service::MarkKind::Modified => editor_control::WireMarkKind::Modified,
                        git_service::MarkKind::Deleted => editor_control::WireMarkKind::Deleted,
                    },
                })
                .collect(),
        )
    }

    /// Where a symbol is declared, for the editor's go-to-definition.
    ///
    /// Runs on its own lookup thread, never under the core lock: the lock is
    /// taken only to read the session's target and root.
    pub(crate) fn editor_definitions(
        self: &Arc<Self>,
        session_id: SessionId,
        request: crate::definitions::Request,
        cancel: &AtomicBool,
    ) -> editor_control::DaemonMessage {
        let crate::definitions::Request {
            request_id,
            symbol,
            position,
            text,
        } = request;
        let answer = |places, truncated, exact, source: &str, note| {
            editor_control::DaemonMessage::Definitions {
                request_id,
                symbol: symbol.clone(),
                places,
                truncated,
                exact,
                source: source.to_owned(),
                note,
            }
        };
        let Ok((workspace_id, relative)) = self.editor_target(session_id) else {
            return answer(Vec::new(), false, false, "", None);
        };
        if self.editor_external_id(session_id).is_some() {
            return answer(
                Vec::new(),
                false,
                false,
                "",
                Some("this file is outside the checkout".to_owned()),
            );
        }
        let Some(root) = self
            .workspace_path(workspace_id)
            .ok()
            .and_then(|root| root.canonicalize().ok())
        else {
            return answer(Vec::new(), false, false, "", None);
        };
        let query = fs_service::definition::DefinitionQuery {
            root: &root,
            source: &relative,
            symbol: &symbol,
            position: position.map(|at| fs_service::definition::Position {
                line: at.line,
                utf16_column: at.column,
            }),
            buffer: text.as_deref(),
            limit: editor_control::MAX_PLACES,
            deadline: Instant::now() + self.definitions.timeout(),
            cancel,
        };
        self.ensure_env();
        let env = self.lock().env.get().clone();
        let lsp = self.lsp.enabled().then(|| crate::lsp::LspProvider {
            manager: &self.lsp,
            env: &env,
            definition_timeout: self.config().lsp.definition_timeout(),
        });
        let first = lsp
            .as_ref()
            .map(|provider| provider as &dyn fs_service::definition::DefinitionProvider);
        let chain = self.definitions.chain(first, &env.path_entries);
        let resolved = fs_service::definition::resolve(&chain, &query);
        let exact = resolved.is_exact();
        let places = resolved
            .candidates
            .into_iter()
            .map(|candidate| {
                let (path, external) = match candidate.target {
                    fs_service::definition::Target::Workspace(path) => (path, None),
                    fs_service::definition::Target::External(path) => {
                        let place = self.definitions.mint(workspace_id, path);
                        (place.display, Some(place.id))
                    }
                };
                editor_control::WirePlace {
                    path,
                    line: candidate.line,
                    text: candidate.text,
                    column: candidate.column,
                    external,
                }
            })
            .collect();
        let note = (!resolved.notes.is_empty()).then(|| resolved.notes.join("; "));
        answer(
            places,
            resolved.truncated,
            exact,
            resolved.decided_by.unwrap_or("search"),
            note,
        )
    }

    /// Run the configured checker and keep what it said about this buffer.
    ///
    /// `None` means no checker is configured, which is different from finding
    /// nothing — the editor says so rather than showing a clean gutter it has
    /// no grounds for. Spawns on the editor's own control thread, off the core
    /// lock, with the whole process group killed on a timeout.
    pub(crate) fn editor_diagnostics(
        self: &Arc<Self>,
        session_id: SessionId,
        relative: &str,
    ) -> Option<Vec<editor_control::WireDiagnostic>> {
        let command = &self.config().editor.diagnostics_command;
        if command.is_empty() {
            return None;
        }
        let workspace_id = {
            let inner = self.lock();
            inner.sessions.get(&session_id)?.workspace_id
        };
        let root = self.workspace_path(workspace_id).ok()?;
        crate::diagnostics::run(&root, command, relative)
    }

    /// What the changed block at `line` replaced, for the editor's gutter.
    ///
    /// A `git diff` on the editor's own control thread, off the core lock —
    /// the same rule the definition search runs under, for the same reason.
    pub(crate) fn editor_change_details(
        self: &Arc<Self>,
        session_id: SessionId,
        relative: &str,
        line: u32,
    ) -> Option<git_service::Hunk> {
        let workspace_id = {
            let inner = self.lock();
            inner.sessions.get(&session_id)?.workspace_id
        };
        let root = self.workspace_path(workspace_id).ok()?;
        git_service::file_hunk(&root, relative, line).ok().flatten()
    }

    /// Follow a definition out of an editor that cannot open a second file.
    ///
    /// The editor that already holds the file moves its caret (one buffer per
    /// file, never a rival draft); otherwise a new editor opens, read-only when
    /// the file is outside the checkout. Either way the GUI is asked to show
    /// it, because only the GUI has tabs.
    pub(crate) fn editor_open_path(
        self: &Arc<Self>,
        session_id: SessionId,
        target: crate::editor::OpenTarget,
    ) -> Result<(), ProtocolError> {
        let workspace_id = {
            let inner = self.lock();
            inner
                .sessions
                .get(&session_id)
                .map(|s| s.workspace_id)
                .ok_or_else(|| ProtocolError::invalid_request("no such editor session"))?
        };
        let external = match target.external {
            Some(id) => Some(
                self.definitions
                    .external(workspace_id, id)
                    .ok_or_else(|| ProtocolError::not_found("that place is no longer known"))?,
            ),
            None => None,
        };
        let path = external
            .as_ref()
            .map_or_else(|| target.path.clone(), |place| place.display.clone());
        let from = target.from.map(|mut from| {
            if let Some(id) = self.editor_external_id(session_id) {
                from.external = Some(id);
            }
            from
        });
        let live = {
            let inner = self.lock();
            inner
                .sessions
                .values()
                .find(|session| {
                    session.kind == SessionKind::Editor
                        && session.workspace_id == workspace_id
                        && !session.state.is_terminal()
                        && inner.editors.contains_key(&session.id)
                        && session
                            .editor
                            .as_ref()
                            .is_some_and(|editor| editor.path == path)
                        && inner.external_editors.get(&session.id).copied()
                            == external.as_ref().map(|place| place.id)
                })
                .map(|session| session.id)
        };
        let shown = match live {
            Some(id) => id,
            None => {
                let created = match &external {
                    Some(place) => self.create_external_editor_session(place, target.line)?,
                    None => self.create_editor_session(
                        workspace_id,
                        &target.path,
                        Some(target.line),
                        false,
                        false,
                    )?,
                };
                match created {
                    Response::SessionCreated { session_id, .. } => session_id,
                    _ => return Ok(()),
                }
            }
        };
        let request_id = self.next_editor_request_id();
        self.send_editor_command(
            shown,
            crate::editor::Outgoing::Reveal {
                request_id,
                line: target.line,
                column: Some(target.column),
                utf16: true,
                from,
            },
        )?;
        self.registry
            .broadcast_domain(DaemonEvent::EditorFocusRequested {
                session_id: shown,
                workspace_id,
                path,
            });
        Ok(())
    }

    /// The external-place id a read-only editor was opened for, if any.
    pub(crate) fn editor_external_id(&self, session_id: SessionId) -> Option<u64> {
        self.lock().external_editors.get(&session_id).copied()
    }

    /// Open a file outside the checkout that a resolver named, read-only.
    ///
    /// Read through `fs-service` with the file's own directory as the root, so
    /// the document budget, the binary check and the symlink refusal are the
    /// ones every other read gets.
    fn create_external_editor_session(
        self: &Arc<Self>,
        place: &crate::definitions::ExternalPlace,
        line: u32,
    ) -> Result<Response, ProtocolError> {
        let (Some(dir), Some(name)) = (
            place.path.parent(),
            place.path.file_name().and_then(|name| name.to_str()),
        ) else {
            return Err(ProtocolError::invalid_request("not a file"));
        };
        let _operation = self.editor_file_operation();
        let mut opened = fs_service::read_file(dir, name).map_err(fs_err)?;
        if opened.binary || opened.too_large {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!("{} is not text this editor can hold", place.display),
            ));
        }
        opened.path.clone_from(&place.display);
        self.spawn_editor_session(
            place.workspace_id,
            opened,
            Some(line),
            true,
            false,
            Some(place.id),
        )
    }

    pub(crate) fn drop_editor_port(&self, session_id: SessionId) {
        {
            let mut inner = self.lock();
            inner.editors.remove(&session_id);
            inner.external_editors.remove(&session_id);
        }
        self.definitions.forget_session(session_id);
        self.clear_editor_conflict(session_id);
    }

    pub(crate) fn editor_file_operation(&self) -> std::sync::MutexGuard<'_, ()> {
        self.editor_file_operations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn take_editor_retarget(&self, session_id: SessionId) -> Option<String> {
        self.lock().editors.get(&session_id)?.take_retarget()
    }

    pub(crate) fn take_editor_disk_refresh(&self, session_id: SessionId) -> bool {
        self.lock()
            .editors
            .get(&session_id)
            .is_some_and(|port| port.take_disk_refresh())
    }

    pub(crate) fn refresh_editor_disk(&self, session_id: SessionId) {
        if let Some(port) = self.lock().editors.get(&session_id) {
            port.refresh_disk();
        }
    }

    pub(crate) fn invalidate_editor_files(&self, workspace_id: WorkspaceId, path: &str) {
        let inner = self.lock();
        for session in inner.sessions.values() {
            if session.workspace_id != workspace_id {
                continue;
            }
            let Some(editor) = &session.editor else {
                continue;
            };
            if path.is_empty() || Path::new(&editor.path).starts_with(path) {
                if let Some(port) = inner.editors.get(&session.id) {
                    port.refresh_disk();
                }
            }
        }
    }

    /// Remember the two sides of a refused save, so they can be compared.
    pub(crate) fn record_editor_conflict(&self, session_id: SessionId, conflict: EditorConflict) {
        self.editor_conflicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id, conflict);
        self.publish_editor_conflict(session_id, true);
    }

    /// Forget it: the save went through, or the session is gone.
    pub(crate) fn clear_editor_conflict(&self, session_id: SessionId) {
        self.editor_conflicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session_id);
        self.publish_editor_conflict(session_id, false);
    }

    fn publish_editor_conflict(&self, session_id: SessionId, conflict: bool) {
        let mut inner = self.lock();
        let Some(session) = inner.sessions.get_mut(&session_id) else {
            return;
        };
        let Some(state) = session.editor.as_mut() else {
            return;
        };
        if state.conflict == conflict {
            return;
        }
        state.conflict = conflict;
        self.registry
            .broadcast_domain(DaemonEvent::SessionUpdated(session.clone()));
    }

    pub(crate) fn finish_editor_reload(
        &self,
        session_id: SessionId,
        request_id: u64,
    ) -> Option<Option<String>> {
        self.lock()
            .editors
            .get(&session_id)?
            .finish_reload(request_id)
    }

    /// Answer `GetEditorConflict` with the two sides, if a save is refused.
    fn editor_conflict(&self, session_id: SessionId) -> Result<Response, ProtocolError> {
        let conflict = self
            .editor_conflicts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&session_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("editor conflict"))?;
        Ok(Response::EditorConflict {
            path: conflict.path,
            disk: conflict.disk,
            mine: conflict.mine,
        })
    }

    /// Write an editor buffer to the checkout, answering the editor's request.
    ///
    /// `relative` and `expected_revision` are the supervisor's — the path the
    /// daemon opened and the revision it last wrote — never what the editor
    /// named, so a compromised or buggy editor cannot redirect the write out of
    /// its own buffer. The `fs-service` call runs off the core lock like every
    /// other workspace read (ADR-012); the lock is taken only to clone the root.
    ///
    /// A revision mismatch is a refusal, not an error: an agent wrote the same
    /// path, and the editor says so rather than overwriting it. The refusal
    /// carries the revision that *is* on disk, so the next save is a decision
    /// the person makes rather than one the daemon can no longer allow — see
    /// [`SaveOutcome::Stale`].
    pub(crate) fn save_editor_buffer(
        self: &Arc<Self>,
        session_id: SessionId,
        relative: &str,
        text: &str,
        expected_revision: &str,
    ) -> SaveOutcome {
        if text.len() > editor_control::MAX_DOCUMENT_BYTES {
            return SaveOutcome::Failed("the document exceeds the editor's size budget".to_owned());
        }
        let workspace_id = {
            let inner = self.lock();
            let Some(session) = inner.sessions.get(&session_id) else {
                return SaveOutcome::Failed("the editor session is gone".to_owned());
            };
            if session.kind != SessionKind::Editor {
                return SaveOutcome::Failed("not an editor session".to_owned());
            }
            session.workspace_id
        };
        let root = match self.workspace_path(workspace_id) {
            Ok(root) => root,
            Err(error) => return SaveOutcome::Failed(error.message),
        };
        match fs_service::write_file(&root, relative, text, expected_revision) {
            Ok(()) => SaveOutcome::Written {
                revision: fs_service::revision_of(text.as_bytes()),
            },
            Err(fs_service::FsError::RevisionMismatch { current }) => SaveOutcome::Stale {
                revision: current.revision,
                disk: current.text,
                reason: "the file changed on disk — save again to overwrite it".to_owned(),
            },
            Err(error) => SaveOutcome::Failed(error.to_string()),
        }
    }

    /// Enqueue a control request for a live editor. A full queue is busy, never
    /// a silent drop: the request_id would otherwise go unanswered.
    ///
    /// `RevealInEditorSession` is what drives this today; `GetState` arrives on
    /// the same seam. The saturation behaviour it owns is what
    /// `a_full_control_queue_answers_busy_on_the_daemon` asserts.
    pub(crate) fn send_editor_command(
        &self,
        session_id: SessionId,
        command: crate::editor::Outgoing,
    ) -> Result<(), ProtocolError> {
        let inner = self.lock();
        let port = inner
            .editors
            .get(&session_id)
            .ok_or_else(|| ProtocolError::not_found("editor session"))?;
        port.try_send(command).map_err(|_| {
            ProtocolError::precondition_failed("the editor is busy; retry the request")
        })
    }

    pub(crate) fn publish_editor_git_marks(
        &self,
        session_id: SessionId,
        path: &str,
        marks: Vec<editor_control::WireMark>,
    ) {
        let inner = self.lock();
        if inner
            .sessions
            .get(&session_id)
            .and_then(|session| session.editor.as_ref())
            .is_none_or(|editor| editor.path != path)
        {
            return;
        }
        if let Some(port) = inner.editors.get(&session_id) {
            let _ = port.try_send(crate::editor::Outgoing::GitMarks {
                request_id: 0,
                marks,
            });
        }
    }

    pub(crate) fn mark_session_failed(self: &Arc<Self>, session_id: SessionId, reason: String) {
        let session = {
            let mut inner = self.lock();
            // Anything other than Starting → Failed is a race.
            Self::set_session_state(
                &mut inner,
                session_id,
                SessionState::Failed { reason },
                None,
            )
        };
        if let Some(session) = session {
            self.registry
                .broadcast_domain(DaemonEvent::SessionUpdated(session));
        }
    }

    // --- Agents ---

    /// Core lock released: probes are subprocesses and can take seconds.
    fn detect_agents(&self) -> Vec<DetectionResult> {
        self.ensure_env();
        let _span = tracing::info_span!("agent.detect").entered();
        let (descriptors, overrides, env) = {
            let mut inner = self.lock();
            let env = self.resolved_env(&mut inner);
            let descriptors: Vec<domain::AgentDescriptor> =
                inner.agents.descriptors().into_iter().cloned().collect();
            // Registry overrides match the persisted `SetProviderExecutable` rows.
            let overrides: HashMap<AgentProviderId, PathBuf> = inner
                .db
                .provider_overrides()
                .list()
                .unwrap_or_default()
                .into_iter()
                .collect();
            (descriptors, overrides, env)
        };

        let results: Vec<DetectionResult> = descriptors
            .iter()
            .map(|descriptor| {
                let over = overrides.get(&descriptor.id).map(PathBuf::as_path);
                agents::detect(descriptor, &env, over)
            })
            .collect();

        let mut inner = self.lock();
        for result in &results {
            inner
                .detections
                .insert(result.provider_id.clone(), result.clone());
        }
        results
    }

    /// Core lock released: each usage probe is a subprocess or HTTP call.
    ///
    /// One provider can be several logins: the default account plus every
    /// profile that moved its config directory. Each is probed on its
    /// own, because each has its own allowance — reporting only the default one
    /// is what showed a profile's meter as somebody else's numbers. Profiles
    /// are few and the sweep is every five minutes, so the extra calls are
    /// bounded by what the user configured.
    fn collect_usage(&self) -> Vec<domain::ProviderUsage> {
        self.ensure_env();
        let (sources, env) = {
            let mut inner = self.lock();
            let env = self.resolved_env(&mut inner);
            let sources: Vec<UsageSource> = inner
                .agents
                .descriptors()
                .into_iter()
                .filter(|descriptor| descriptor.usage_source.is_some())
                .map(|descriptor| {
                    let executable = match inner.detections.get(&descriptor.id).map(|d| &d.status) {
                        Some(DetectionStatus::Installed { executable, .. }) => {
                            Some(executable.clone())
                        }
                        _ => None,
                    };
                    let mut accounts = vec![(None, None)];
                    accounts.extend(
                        inner
                            .profiles
                            .iter()
                            .filter(|profile| profile.provider_id == descriptor.id)
                            .filter_map(|profile| {
                                Some((Some(profile.id), Some(profile_config_dir(profile, &env)?)))
                            }),
                    );
                    UsageSource {
                        descriptor: descriptor.clone(),
                        executable,
                        accounts,
                    }
                })
                .collect();
            (sources, env)
        };

        let readings: Vec<domain::ProviderUsage> = sources
            .iter()
            .flat_map(|source| {
                source.accounts.iter().filter_map(|(profile_id, dir)| {
                    agents::collect_usage(
                        &source.descriptor,
                        source.executable.as_deref(),
                        &env,
                        &agents::UsageAccount {
                            profile_id: *profile_id,
                            config_dir: dir.as_deref(),
                        },
                    )
                })
            })
            .collect();

        self.lock().usage.clone_from(&readings);
        readings
    }

    /// Synchronous read behind [`crate::usage_stats::Cache`]. Core lock released.
    fn usage_analytics(&self, window_days: u16) -> domain::UsageAnalytics {
        self.ensure_env();
        let window_days = match window_days {
            0 => agents::usage::analytics::DEFAULT_WINDOW_DAYS,
            days => days.min(agents::usage::analytics::MAX_WINDOW_DAYS),
        };
        if let Some(cached) = self
            .usage_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fresh(window_days)
        {
            return cached;
        }

        let (env, profiles) = {
            let mut inner = self.lock();
            let env = self.resolved_env(&mut inner);
            let profiles = inner.profiles.clone();
            (env, profiles)
        };
        // Every account, not just the default one: a profile moves the
        // transcripts this reads along with the config directory.
        let analytics = agents::collect_analytics(window_days, &env, &profiles);
        self.usage_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update(window_days, analytics.clone());
        analytics
    }

    /// Broadcast only when readings change. `collected_at` advancing is not a change.
    fn run_usage_sweeper(&self) {
        const PERIOD: Duration = Duration::from_secs(300);
        let mut previous: Vec<domain::ProviderUsage> = Vec::new();

        loop {
            let readings = self.collect_usage();
            if !same_usage(&previous, &readings) {
                self.registry
                    .broadcast_domain(DaemonEvent::ProviderUsageChanged {
                        usage: readings.clone(),
                    });
                previous = readings;
            }

            let jitter =
                Duration::from_millis((Timestamp::now().as_offset().nanosecond() % 30_000).into());
            if self.shutdown.sleep(PERIOD + jitter) {
                return;
            }
        }
    }

    fn run_pull_request_sweeper(self: &Arc<Self>) {
        let period = Duration::from_secs(self.config().github.refresh_secs);
        loop {
            if self.shutdown.sleep(period) {
                return;
            }
            self.refresh_pull_requests_in_background(false);
        }
    }

    // --- Idle ---

    /// Evaluate under the core lock; effects (`kill_session`) run without it.
    pub fn sweep_idle_sessions(self: &Arc<Self>) -> usize {
        let policy = self.config().idle_policy();
        if !policy.is_enabled() {
            return 0;
        }
        let now = Timestamp::now();

        let (warn, stop) = {
            let mut inner = self.lock();

            let settled: Vec<SessionId> = inner
                .idle_warned
                .iter()
                .filter(|id| {
                    inner
                        .sessions
                        .get(id)
                        .is_none_or(|s| policy.is_settled(s, now))
                })
                .copied()
                .collect();
            for id in settled {
                inner.idle_warned.remove(&id);
            }

            let attached_terminals = self.registry.subscribed_terminals();

            let mut warn: Vec<(Session, crate::idle::IdleReason)> = Vec::new();
            let mut stop: Vec<(Session, crate::idle::IdleReason)> = Vec::new();
            for session in inner.sessions.values() {
                let attached = session
                    .terminal_id
                    .is_some_and(|t| attached_terminals.contains(&t));
                let warned = inner.idle_warned.contains(&session.id);
                match policy.evaluate(session, now, attached, warned) {
                    crate::idle::IdleAction::Keep => {}
                    crate::idle::IdleAction::Warn(reason) => warn.push((session.clone(), reason)),
                    crate::idle::IdleAction::Stop(reason) => stop.push((session.clone(), reason)),
                }
            }
            for (session, _) in &warn {
                inner.idle_warned.insert(session.id);
            }
            (warn, stop)
        };

        for (session, reason) in warn {
            self.notice(
                NoticeLevel::Info,
                Self::describe_idle(&session, reason, false),
            );
        }

        let stopped = stop.len();
        for (session, reason) in stop {
            self.notice(
                NoticeLevel::Warning,
                Self::describe_idle(&session, reason, true),
            );
            if let Err(e) = self.kill_session(session.id) {
                tracing::warn!(session_id = %session.id, error = %e.message, "idle stop failed");
            }
        }
        stopped
    }

    fn describe_idle(session: &Session, reason: crate::idle::IdleReason, stopping: bool) -> String {
        let what = match session.kind {
            SessionKind::Agent => session
                .agent_provider_id
                .as_ref()
                .map_or("Agent", |p| p.as_str()),
            SessionKind::Editor => "Editor",
            SessionKind::Task => session
                .action
                .as_ref()
                .map_or("Task", |run| run.label.as_str()),
            _ => "Shell",
        };
        let name = session.title.resolve(what);
        let how_long = crate::idle::humanize(reason.duration());
        match (reason, stopping) {
            (crate::idle::IdleReason::Inactive(_), false) => {
                format!("\"{name}\" has been idle for {how_long}.")
            }
            (crate::idle::IdleReason::Inactive(_), true) => {
                format!("Stopping \"{name}\": idle for {how_long} (sessions.idle_stop_after_secs).")
            }
            (crate::idle::IdleReason::LongRunning(_), _) => {
                format!("\"{name}\" has been open for {how_long}.")
            }
        }
    }

    fn start_idle_sweeper(self: &Arc<Self>) {
        if self.idle_sweeper.swap(true, Ordering::AcqRel) {
            return;
        }
        let daemon = Arc::clone(self);
        std::thread::spawn(move || daemon.run_idle_sweeper());
    }

    fn run_idle_sweeper(self: &Arc<Self>) {
        const PERIOD: Duration = Duration::from_secs(30);
        loop {
            if self.is_shutting_down() {
                return;
            }
            self.sweep_idle_sessions();
            self.lsp.sweep(Instant::now());
            if self.shutdown.sleep(PERIOD) {
                return;
            }
        }
    }

    fn detect_agent(
        &self,
        provider_id: &AgentProviderId,
    ) -> Result<DetectionResult, ProtocolError> {
        self.ensure_env();
        let (descriptor, over, env) = {
            let mut inner = self.lock();
            let descriptor = inner
                .agents
                .descriptors()
                .into_iter()
                .find(|d| d.id == *provider_id)
                .cloned()
                .ok_or_else(|| ProtocolError::not_found("agent provider"))?;
            let over = inner
                .db
                .provider_overrides()
                .get(provider_id)
                .ok()
                .flatten();
            let env = self.resolved_env(&mut inner);
            (descriptor, over, env)
        };

        let result = agents::detect(&descriptor, &env, over.as_deref());

        self.lock()
            .detections
            .insert(result.provider_id.clone(), result.clone());
        Ok(result)
    }

    /// Profile must belong to the provider being launched.
    fn launch_profile(
        &self,
        kind: SessionKind,
        provider_id: Option<&AgentProviderId>,
        profile_id: Option<AgentProfileId>,
    ) -> Result<Option<AgentProfile>, ProtocolError> {
        let Some(profile_id) = profile_id else {
            return Ok(None);
        };
        if kind != SessionKind::Agent {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "only an agent session can use a launch profile",
            ));
        }
        let profile = self
            .lock()
            .profiles
            .iter()
            .find(|p| p.id == profile_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("agent profile"))?;
        if provider_id != Some(&profile.provider_id) {
            return Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "profile `{}` belongs to provider `{}`",
                    profile.name, profile.provider_id
                ),
            ));
        }
        Ok(Some(profile))
    }

    /// `profile`'s config directory as its launch resolves it; `None` when it
    /// shares the provider's default account.
    pub(crate) fn profile_config_dir(&self, profile: &AgentProfile) -> Option<PathBuf> {
        profile_config_dir(profile, self.lock().env.get())
    }

    /// Create a profile's config directory before the core lock is taken.
    /// Call it after the launch is validated, so a refusal leaves no directory.
    fn ensure_profile_config_dir(
        &self,
        profile: Option<&AgentProfile>,
    ) -> Result<(), ProtocolError> {
        let Some(profile) = profile.filter(|p| p.config_dir.is_some()) else {
            return Ok(());
        };
        let target = {
            let mut inner = self.lock();
            let descriptor = inner.agents.descriptor(&profile.provider_id).cloned();
            descriptor.zip(profile_config_dir(profile, inner.env.get()))
        };
        let Some((descriptor, dir)) = target else {
            return Ok(());
        };
        agents::ensure_config_dir(&descriptor, &dir).map_err(|error| {
            ProtocolError::new(
                ErrorCode::IoError,
                format!(
                    "could not create `{}` for profile `{}`: {error}",
                    dir.display(),
                    profile.name
                ),
            )
        })
    }

    /// Validate here so a broken profile never looks saved.
    fn save_agent_profile(&self, profile: AgentProfile) -> Result<Response, ProtocolError> {
        self.ensure_env();
        let descriptor = self
            .lock()
            .agents
            .descriptor(&profile.provider_id)
            .cloned()
            .ok_or_else(|| ProtocolError::not_found("agent provider"))?;
        let profile = validate_profile(profile, &descriptor)?;

        // Probe is a subprocess: core lock released.
        if let Some(path) = profile.executable.clone() {
            let env = {
                let mut inner = self.lock();
                self.resolved_env(&mut inner)
            };
            // A bare name is probed where it will actually be found at launch —
            // on the login shell's PATH, not under the daemon's cwd.
            let resolved = agents::resolve_executable(&path, &env).unwrap_or_else(|| path.clone());
            let status = agents::detect(&descriptor, &env, Some(&resolved)).status;
            if !status.is_installed() {
                return Err(ProtocolError::with_details(
                    ErrorCode::ProviderNotInstalled,
                    format!(
                        "`{}` is not a usable {} executable",
                        path.display(),
                        descriptor.display_name
                    ),
                    describe_detection(&status),
                ));
            }
        }

        {
            let mut inner = self.lock();
            inner
                .db
                .agent_profiles()
                .upsert(&profile)
                .map_err(|e| profile_db_err(&profile.name, e))?;
            inner.profiles = inner.db.agent_profiles().list().map_err(db_err)?;
        }
        self.forget_account_scans();
        self.broadcast_profiles();
        Ok(Response::Ack)
    }

    /// Does not kill running sessions.
    fn remove_agent_profile(&self, profile_id: AgentProfileId) -> Result<Response, ProtocolError> {
        {
            let mut inner = self.lock();
            if !inner
                .db
                .agent_profiles()
                .delete(profile_id)
                .map_err(db_err)?
            {
                return Err(ProtocolError::not_found("agent profile"));
            }
            inner.profiles = inner.db.agent_profiles().list().map_err(db_err)?;
        }
        self.forget_account_scans();
        self.broadcast_profiles();
        Ok(Response::Ack)
    }

    /// Drop the scans that read a provider's own directories, because the set
    /// of profiles is the set of accounts they cover. Discovery keys on
    /// the profiles itself; the token scan only knows its window.
    fn forget_account_scans(&self) {
        self.usage_stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate();
    }

    /// Whole list: a merge would strand a deleted profile.
    fn broadcast_profiles(&self) {
        let profiles = self.lock().profiles.clone();
        self.registry
            .broadcast_domain(DaemonEvent::AgentProfilesChanged { profiles });
    }

    /// The probed `Installed` binary. Never re-walk PATH. Probe now if detection has not run.
    pub(crate) fn verified_agent_executable(
        &self,
        provider_id: &AgentProviderId,
    ) -> Result<PathBuf, ProtocolError> {
        let cached = self.lock().detections.get(provider_id).cloned();
        let detection = match cached {
            Some(detection) => detection,
            None => {
                // Probe now; broadcast so the picker matches.
                let result = self.detect_agent(provider_id)?;
                self.registry
                    .broadcast_domain(DaemonEvent::AgentDetectionChanged {
                        results: vec![result.clone()],
                    });
                result
            }
        };
        match detection.status {
            DetectionStatus::Installed { executable, .. } => Ok(executable),
            other => Err(ProtocolError::new(
                ErrorCode::ProviderNotInstalled,
                format!(
                    "agent provider `{provider_id}` is not installed: {}",
                    describe_detection(&other)
                ),
            )),
        }
    }

    /// Cached. Fallback for a caller that skipped `ensure_env`, which resolves
    /// this off the core lock.
    fn session_term(&self, vars: &[(String, String)]) -> TermSelection {
        self.term_selection
            .get_or_init(|| self.resolve_term(vars))
            .clone()
    }

    /// Ack when the refresh *starts*; results arrive as `AgentDetectionChanged`.
    ///
    /// Re-capturing `$SHELL -l -i` and re-probing every CLI takes seconds, and
    /// the GUI sends this from the thread that also carries typing.
    fn refresh_agent_detection(
        self: &Arc<Self>,
        provider_id: Option<AgentProviderId>,
    ) -> Result<Response, ProtocolError> {
        {
            let mut inner = self.lock();
            if let Some(id) = &provider_id {
                if !inner.agents.descriptors().iter().any(|d| d.id == *id) {
                    return Err(ProtocolError::not_found("agent provider"));
                }
            }
            if inner.detecting {
                inner.detect_again = true;
                return Ok(Response::Ack);
            }
            inner.detecting = true;
        }

        let daemon = Arc::clone(self);
        std::thread::Builder::new()
            .name("forge-detect".into())
            .spawn(move || {
                let mut guard = DetectingGuard {
                    daemon: Arc::clone(&daemon),
                    released: false,
                };
                daemon.refresh_env();
                let mut results = match &provider_id {
                    Some(id) => daemon.detect_agent(id).map(|result| vec![result]),
                    None => Ok(daemon.detect_agents()),
                };
                loop {
                    match results {
                        Ok(results) => daemon
                            .registry
                            .broadcast_domain(DaemonEvent::AgentDetectionChanged { results }),
                        Err(error) => tracing::warn!(%error, "agent detection refresh failed"),
                    }
                    // Checked and cleared under one lock, so a request landing
                    // between the check and the guard's drop is never lost.
                    let again = {
                        let mut inner = daemon.lock();
                        let again = std::mem::take(&mut inner.detect_again);
                        inner.detecting = again;
                        again
                    };
                    if !again {
                        guard.released = true;
                        break;
                    }
                    daemon.refresh_env();
                    results = Ok(daemon.detect_agents());
                }
            })
            .map_err(|e| {
                self.lock().detecting = false;
                ProtocolError::new(ErrorCode::IoError, format!("cannot start detection: {e}"))
            })?;
        Ok(Response::Ack)
    }

    /// Resolve the shell environment once, off the core lock, so the first
    /// `resolved_env` does not run the capture while holding it.
    /// Capture the login-shell environment off the core lock, unless it is
    /// already resolved.
    ///
    /// Every path into [`Daemon::resolved_env`] calls this first, so the lazy
    /// capture behind `&mut Inner` is only a fallback. `env_capture` makes a
    /// request that arrives during the startup capture wait for it rather than
    /// start a second shell, or a first one under the lock.
    pub(crate) fn ensure_env(&self) {
        if self.lock().env.is_resolved() {
            self.ensure_term_selection();
            return;
        }
        let _capture = self
            .env_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resolved = self.lock().env.is_resolved();
        if resolved {
            self.ensure_term_selection();
            return;
        }
        let mut env = self.lock().env.clone();
        env.get();
        let mut inner = self.lock();
        if !inner.env.is_resolved() {
            inner.env = env;
        }
        drop(inner);
        self.ensure_term_selection();
    }

    /// Resolve `TERM`/`TERMINFO` once, off the core lock.
    fn ensure_term_selection(&self) {
        if self.term_selection.get().is_some() {
            return;
        }
        let vars = {
            let mut inner = self.lock();
            self.resolved_env(&mut inner).vars
        };
        self.term_selection.get_or_init(|| self.resolve_term(&vars));
    }

    /// Probes the terminfo database; a fallback raises a notice rather than
    /// silently ignoring `[sessions].term`.
    fn resolve_term(&self, vars: &[(String, String)]) -> TermSelection {
        let selection = terminfo::resolve(
            &self.config().sessions.term,
            self.config().terminfo_dir(),
            vars,
        );
        if let Some(requested) = &selection.fell_back_from {
            self.notice(
                NoticeLevel::Warning,
                format!(
                    "no terminfo entry for `{requested}`; shell sessions will use \
                     `{}` instead. Install the entry or point \
                     `[sessions].terminfo_dir` at the database that has it.",
                    selection.term
                ),
            );
        } else {
            tracing::info!(
                term = %selection.term,
                terminfo = ?selection.terminfo_dir,
                "resolved the session TERM"
            );
        }
        selection
    }

    /// Re-capture the shell environment off the core lock.
    fn refresh_env(&self) {
        let _capture = self
            .env_capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut env = self.lock().env.clone();
        env.refresh();
        self.lock().env = env;
    }

    /// A variable of the cached login-shell environment; `None` before
    /// `ensure_env` captured it, so the lock never waits on a capture.
    pub(crate) fn launch_var(&self, name: &str) -> Option<String> {
        let mut inner = self.lock();
        if !inner.env.is_resolved() {
            return None;
        }
        inner
            .env
            .get()
            .vars
            .iter()
            .find(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.clone())
    }

    /// Cached login-shell env. Fallback notice once per daemon.
    fn resolved_env(&self, inner: &mut Inner) -> ResolvedEnvironment {
        // Every caller runs `ensure_env` first, which captures off the lock;
        // reaching here unresolved would run `$SHELL -l -i` under it.
        debug_assert!(
            inner.env.is_resolved(),
            "resolved_env before ensure_env: a login-shell capture under the core lock"
        );
        if !inner.env.is_resolved() {
            tracing::warn!("capturing the login-shell environment under the core lock");
        }
        let env = inner.env.get().clone();
        if env.source == EnvSource::ProcessFallback && !inner.env_fallback_noticed {
            inner.env_fallback_noticed = true;
            self.notice(
                NoticeLevel::Warning,
                format!(
                    "could not read the login-shell environment from {}; \
                     using the daemon environment with a widened PATH. \
                     Agent CLIs installed only in your shell profile may not be found.",
                    env.shell.display()
                ),
            );
        }
        env
    }

    fn provider_infos(&self) -> Vec<ProviderInfo> {
        let inner = self.lock();
        self.provider_infos_locked(&inner)
    }

    fn provider_infos_locked(&self, inner: &Inner) -> Vec<ProviderInfo> {
        inner
            .agents
            .descriptors()
            .into_iter()
            .map(|descriptor| {
                let detection = inner
                    .detections
                    .get(&descriptor.id)
                    .cloned()
                    .unwrap_or_else(|| DetectionResult {
                        provider_id: descriptor.id.clone(),
                        status: DetectionStatus::NotFound,
                        checked_at: Timestamp::now(),
                    });
                ProviderInfo {
                    descriptor: descriptor.clone(),
                    detection,
                }
            })
            .collect()
    }
}

/// Client-facing reason a provider is not launchable.
fn describe_detection(status: &DetectionStatus) -> String {
    match status {
        DetectionStatus::NotFound => "no candidate binary was found on PATH".to_owned(),
        DetectionStatus::Rejected { candidate, reason } => {
            format!("candidate `{candidate}` failed its version probe: {reason}")
        }
        DetectionStatus::ProbeTimeout => "the version probe timed out".to_owned(),
        // `Installed` never gets here.
        _ => "detection did not confirm an executable".to_owned(),
    }
}

/// Releases a workspace's provisioning flag however the worker ends.
///
/// `Daemon::lock` recovers from poisoning, so a panicked worker that left the
/// flag set would make that workspace unprovisionable until the daemon
/// restarted. `fetching`, `pr_opening`, and `pr_refreshing` use the same shape.
struct ProvisioningGuard {
    daemon: Arc<Daemon>,
    workspace_id: WorkspaceId,
}

/// Releases a project's fetch flag however the worker ends.
struct FetchingGuard {
    daemon: Arc<Daemon>,
    project_id: ProjectId,
}

/// Releases a workspace's PR-open flag however the worker ends.
pub(crate) struct PrOpeningGuard {
    daemon: Arc<Daemon>,
    workspace_id: WorkspaceId,
}

impl PrOpeningGuard {
    pub(crate) fn new(daemon: Arc<Daemon>, workspace_id: WorkspaceId) -> Self {
        Self {
            daemon,
            workspace_id,
        }
    }
}

/// Clears the PR-refresh flags if the worker panics or never starts. A worker
/// that finishes hands them over itself and must not clear a newer worker's.
struct PrRefreshingGuard {
    daemon: Arc<Daemon>,
    released: bool,
}

/// Clears a removal's workspace marks however the request ends.
struct RemovingGuard {
    daemon: Arc<Daemon>,
    workspaces: Vec<WorkspaceId>,
}

impl Drop for RemovingGuard {
    fn drop(&mut self) {
        let mut inner = self.daemon.lock();
        for id in &self.workspaces {
            inner.removing.remove(id);
        }
    }
}

/// Releases a workspace's commit-message flag however the worker ends, for the reason
/// [`ProvisioningGuard`] exists: a panic under a recovered lock would otherwise
/// leave that workspace unable to draft until the daemon restarted.
struct DraftingGuard {
    daemon: Arc<Daemon>,
    workspace_id: WorkspaceId,
}

impl Drop for DraftingGuard {
    fn drop(&mut self) {
        let mut inner = self.daemon.lock();
        inner.drafting.remove(&self.workspace_id);
    }
}

impl Drop for ProvisioningGuard {
    fn drop(&mut self) {
        let mut inner = self.daemon.lock();
        inner.provisioning.remove(&self.workspace_id);
    }
}

impl Drop for FetchingGuard {
    fn drop(&mut self) {
        let mut inner = self.daemon.lock();
        inner.fetching.remove(&self.project_id);
    }
}

impl Drop for PrOpeningGuard {
    fn drop(&mut self) {
        let mut inner = self.daemon.lock();
        inner.pr_opening.remove(&self.workspace_id);
    }
}

impl Drop for PrRefreshingGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut inner = self.daemon.lock();
        inner.pr_refreshing = None;
        inner.pr_refresh_next = None;
    }
}

/// Releases the detection flags if the worker panics. A worker that finishes
/// clears them itself, and must not clear them again after a newer worker
/// has set them.
struct DetectingGuard {
    daemon: Arc<Daemon>,
    released: bool,
}

impl Drop for DetectingGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let mut inner = self.daemon.lock();
        inner.detecting = false;
        inner.detect_again = false;
    }
}

/// How long the shutdown snapshot waits for `ps`.
const SNAPSHOT_PS_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest command line remembered for resurrect.
const MAX_COMMAND_BYTES: usize = 4096;
/// Largest `ps` dump parsed; the table is consumed per line and dropped.
const MAX_PS_LINES: usize = 16_384;
/// Largest `ps` dump read; the rest of the pipe is discarded.
const MAX_PS_BYTES: usize = 8 * 1024 * 1024;

/// Foreground command of each `(session, shell pid)` pair.
///
/// The deepest descendant of the shell wins; the shell itself means a fresh
/// prompt and yields nothing. Empty on any failure: a command that cannot be
/// read relaunches a fresh shell, which is the safe fallback, never an error.
fn foreground_commands(shells: &[(SessionId, u32)]) -> HashMap<SessionId, String> {
    let output = run_ps_table().unwrap_or_default();
    let table = parse_ps_table(&output);
    let mut out = HashMap::new();
    for (id, shell) in shells {
        if let Some(command) = foreground_below(*shell, &table) {
            out.insert(*id, command);
        }
    }
    out
}

/// One `ps -eo pid,ppid,args` snapshot, or `None` when it fails or stalls.
///
/// Same spawn discipline as `shares::apply`'s runner: own process group, bounded
/// wait, negative-pgid kill. This runs once per shutdown, never per frame.
fn run_ps_table() -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new("ps")
        .args(["-eo", "pid,ppid,args"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = (&mut stdout)
                .take(MAX_PS_BYTES as u64)
                .read_to_end(&mut out);
            // Past the cap the rest is drained, not left in the pipe, so `ps`
            // can finish and be reaped.
            let _ = std::io::copy(&mut stdout, &mut std::io::sink());
        }
        let _ = tx.send(child.wait().map(|status| (status, out)));
    });
    match rx.recv_timeout(SNAPSHOT_PS_TIMEOUT) {
        Ok(Ok((status, mut out))) if status.success() => {
            // A cut final line would resurrect a truncated command.
            if out.len() >= MAX_PS_BYTES {
                let end = out.iter().rposition(|byte| *byte == b'\n').unwrap_or(0);
                out.truncate(end);
            }
            let text = String::from_utf8_lossy(&out);
            Some(
                text.lines()
                    .take(MAX_PS_LINES)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
        // Stalled: kill the group so no `ps` outlives the daemon. Only here:
        // on any other answer the child is already reaped and its pgid may
        // belong to someone else by now.
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if let Ok(raw) = i32::try_from(pid) {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(-raw),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            None
        }
        _ => None,
    }
}

/// `pid -> (ppid, args)` from a `ps -eo pid,ppid,args` dump.
///
/// Pure, so the shutdown path's parsing is unit-testable without spawning.
/// Argument spacing is preserved verbatim: collapsing it would rewrite quoted
/// strings before the relaunched shell ever saw them.
fn parse_ps_table(output: &str) -> HashMap<u32, (u32, String)> {
    let mut table = HashMap::new();
    for line in output.lines() {
        if let Some((pid, ppid, args)) = split_ps_line(line) {
            table.insert(pid, (ppid, args.to_owned()));
        }
    }
    table
}

/// One `ps` row: two leading pids, then the command line untouched.
fn split_ps_line(line: &str) -> Option<(u32, u32, &str)> {
    let line = line.trim_start();
    let pid_end = line.find(char::is_whitespace)?;
    let pid: u32 = line[..pid_end].parse().ok()?;
    let rest = line[pid_end..].trim_start();
    let ppid_end = rest.find(char::is_whitespace)?;
    let ppid: u32 = rest[..ppid_end].parse().ok()?;
    let args = rest[ppid_end..].trim_start();
    if args.is_empty() {
        return None;
    }
    Some((pid, ppid, args))
}

/// Deepest descendant of `shell` and its command line, or `None` when the
/// shell itself is the youngest (a fresh prompt) or the tree is unknown.
fn foreground_below(shell: u32, table: &HashMap<u32, (u32, String)>) -> Option<String> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, (ppid, _)) in table {
        children.entry(*ppid).or_default().push(*pid);
    }
    let mut best: Option<(usize, u32)> = None;
    let mut stack = vec![(shell, 0usize)];
    // A process table is not a tree: `ps` reports the kernel as `0 0`, its own
    // parent, and a reparented row can point back up. Without this the walk
    // pushes that row forever — a spin at 100% of a core, inside the path that
    // names a session after what it is running.
    let mut seen: HashSet<u32> = HashSet::new();
    while let Some((pid, depth)) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        if pid != shell {
            let replace = match best {
                None => true,
                Some((best_depth, best_pid)) => (depth, pid) > (best_depth, best_pid),
            };
            if replace {
                best = Some((depth, pid));
            }
        }
        if let Some(kids) = children.get(&pid) {
            let mut kids = kids.clone();
            kids.sort_unstable();
            for kid in kids {
                stack.push((kid, depth + 1));
            }
        }
    }
    best.and_then(|(_, pid)| table.get(&pid).map(|(_, args)| clamp_command(args)))
}

/// Cap a remembered command line before it is stored.
fn clamp_command(args: &str) -> String {
    let trimmed = args.trim();
    match trimmed.char_indices().nth(MAX_COMMAND_BYTES) {
        Some((idx, _)) => trimmed[..idx].to_owned(),
        None => trimmed.to_owned(),
    }
}

/// Out-of-range git dates become `None` rather than failing the listing.
fn unix_to_timestamp(secs: i64) -> Option<Timestamp> {
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .map(Timestamp::from_offset)
}

/// Seed a display name from the directory basename when it is shorter than the branch.
fn inferred_display_name(path: &Path, branch: Option<&str>) -> Option<String> {
    let basename = path.file_name()?.to_string_lossy();
    let basename = basename.trim();
    if basename.is_empty() {
        return None;
    }
    match branch {
        Some(branch) if basename == branch => None,
        Some(_) | None => Some(basename.to_owned()),
    }
}

/// One provider's usage probe and every login it should be run for.
struct UsageSource {
    descriptor: domain::AgentDescriptor,
    executable: Option<PathBuf>,
    /// The default account first (`(None, None)`), then one entry per profile
    /// that moved the config directory.
    accounts: Vec<(Option<domain::AgentProfileId>, Option<PathBuf>)>,
}

/// The provider's config directory as a session's launch got it: its
/// profile's, else the descriptor's variable in the login-shell environment.
/// `None` before that environment is resolved, rather than capturing it here.
fn session_config_dir(
    inner: &mut Inner,
    provider: &AgentProviderId,
    profile_id: Option<domain::AgentProfileId>,
) -> Option<PathBuf> {
    if !inner.env.is_resolved() {
        return None;
    }
    let env = inner.env.get();
    let profile = profile_id.and_then(|id| inner.profiles.iter().find(|p| p.id == id));
    if let Some(dir) = profile.and_then(|profile| profile_config_dir(profile, env)) {
        return Some(dir);
    }
    let var = inner
        .agents
        .descriptor(provider)?
        .config_dir
        .as_ref()?
        .vars
        .first()?;
    env.vars
        .iter()
        .find(|(key, value)| key == var && !value.is_empty())
        .map(|(_, value)| PathBuf::from(value))
}

/// A profile's config directory as an absolute path, or `None` when it
/// shares the provider's default account.
///
/// Resolved against the *user's* home, not the daemon's working directory:
/// launchd starts it in `/`, where a relative `.claude-personal` fails on a
/// read-only file system.
fn profile_config_dir(profile: &AgentProfile, env: &ResolvedEnvironment) -> Option<PathBuf> {
    let dir = profile.config_dir.as_deref()?;
    let home = env.get("HOME").map(PathBuf::from).or_else(home_dir);
    Some(match home.as_deref() {
        Some(home) => AgentProfile::resolve_config_dir(dir, home),
        None => dir.to_path_buf(),
    })
}

/// Used for the out-of-home warning.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// SIGHUP for shells; SIGTERM for agents and tasks, which a server such as
/// `docker compose up` treats as a request to shut down cleanly.
fn first_kill_signal(kind: SessionKind) -> nix::sys::signal::Signal {
    if kind == SessionKind::Shell {
        nix::sys::signal::Signal::SIGHUP
    } else {
        nix::sys::signal::Signal::SIGTERM
    }
}

/// `kill(-pgid, 0)`.
fn group_alive(pgid: i32) -> bool {
    pgid > 0 && nix::sys::signal::kill(nix::unistd::Pid::from_raw(-pgid), None).is_ok()
}

/// Negative pid: a single-pid kill orphans grandchildren. A non-positive
/// group would target the daemon's own process group.
pub(crate) fn signal_group(pgid: i32, sig: nix::sys::signal::Signal) {
    if pgid <= 0 {
        tracing::warn!(pgid, "refusing to signal a non-positive process group");
        return;
    }
    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(-pgid), sig);
}

/// Semantic equality: `collected_at` advancing is not a change.
fn same_usage(a: &[domain::ProviderUsage], b: &[domain::ProviderUsage]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(left, right)| left.same_reading(right))
}

const REAP_WINDOW: Duration = Duration::from_millis(500);
const REAP_POLL: Duration = Duration::from_millis(5);

/// EOF and child exit are unordered; one `try_wait` leaves a zombie. `waitpid`
/// supplies the signal number (`portable-pty` only has the name). `try_wait`
/// remains the fallback for fakes and `ECHILD`.
fn reap_child(child_pid: u32, pty: &mut dyn terminal_core::PtyHandle) -> terminal_core::ExitStatus {
    use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};

    // `waitpid(0)` is "any child in my group". Pid 0 must not reap an unrelated child.
    if child_pid == 0 {
        return pty.try_wait().ok().flatten().unwrap_or_default();
    }
    let pid = nix::unistd::Pid::from_raw(child_pid as i32);

    let deadline = Instant::now() + REAP_WINDOW;
    loop {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, code)) => {
                return terminal_core::ExitStatus {
                    code: Some(code),
                    signal: None,
                }
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                return terminal_core::ExitStatus {
                    code: None,
                    signal: Some(sig as i32),
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                pid = child_pid,
                "pty reached EOF but the child is still alive; reaping in the background"
            );
            std::thread::spawn(move || {
                let _ = waitpid(pid, None);
            });
            break;
        }
        std::thread::sleep(REAP_POLL);
    }

    pty.try_wait().ok().flatten().unwrap_or_default()
}

/// Insert or replace a `KEY=VALUE` pair.
fn upsert_var(vars: &mut Vec<(String, String)>, key: &str, value: &str) {
    match vars.iter_mut().find(|(k, _)| k == key) {
        Some((_, v)) => *v = value.to_owned(),
        None => vars.push((key.to_owned(), value.to_owned())),
    }
}

/// Commit everything uncommitted once, on the branch [`domain::branch_step`] picks.
///
/// A clean tree on a branch that already exists is success. The commit may
/// have landed on an earlier attempt whose push failed, and refusing here
/// would leave that commit unpushed.
fn commit_for_pull_request(
    path: &Path,
    plan: &domain::CommitPlan,
) -> Result<(), git_service::GitError> {
    let current = git_service::current_branch(path)?;
    let default = git_service::default_branch(path)?;
    let step = domain::branch_step(
        current.as_deref(),
        default.as_deref(),
        plan.branch.as_deref(),
    )
    .map_err(|reason| git_service::GitError::CommandFailed {
        args: vec!["switch".into()],
        status: -1,
        stderr: reason.into(),
    })?;
    let dirty = git_service::status(path)?.dirty;
    if let domain::BranchStep::Create(branch) = &step {
        if !dirty {
            return Err(git_service::GitError::CommandFailed {
                args: vec!["commit".into()],
                status: -1,
                stderr: "nothing to commit".into(),
            });
        }
        git_service::switch_new_branch(path, branch)?;
    }
    if dirty {
        git_service::commit(path, &plan.message)?;
    }
    Ok(())
}

/// Put the running `forge-daemon` binary's directory first on PATH.
fn prepend_daemon_bin_to_path(vars: &mut Vec<(String, String)>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let dir = dir.to_string_lossy();
    match vars.iter_mut().find(|(k, _)| k == "PATH") {
        Some((_, path)) => {
            if path.split(':').any(|entry| entry == dir) {
                return;
            }
            *path = format!("{dir}:{path}");
        }
        None => vars.push(("PATH".to_owned(), dir.into_owned())),
    }
}

/// `[editor] executable` / login-shell `PATH`, then `forge-editor` beside the
/// daemon. A configured miss must not fall through to the sibling — the user
/// named a specific binary.
fn editor_program_from(
    configured: &str,
    env: &ResolvedEnvironment,
    daemon_exe: Option<&Path>,
) -> Option<PathBuf> {
    let requested = if configured.is_empty() {
        Path::new("forge-editor")
    } else {
        Path::new(configured)
    };
    if let Some(path) = agents::resolve_executable(requested, env).filter(|p| is_executable_file(p))
    {
        return Some(path);
    }
    if !configured.is_empty() {
        return None;
    }
    let sibling = daemon_exe.and_then(|exe| exe.parent().map(|dir| dir.join("forge-editor")))?;
    is_executable_file(&sibling).then_some(sibling)
}

/// What `forgectl mcp` needs to act as the session that started it.
const FORGE_MCP_ENV: &[&str] = &[
    "FORGE_SOCKET",
    "FORGE_SESSION_ID",
    "FORGE_WORKSPACE",
    "FORGE_RUN_ID",
    "FORGE_TASK_ID",
    "FORGE_ATTEMPT_ID",
];

pub(crate) fn sibling_forgectl() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("forgectl"))
        .filter(|path| is_executable_file(path))
}

/// Install Forge attention assets in the resolved `agent-plugins` directory.
///
/// The directory is independent of the worktrees root: a custom
/// `[worktrees] root` must never put plugins beside the user's checkouts.
fn install_attention_assets(dir: &Path) -> Option<agents::AttentionAssets> {
    match agents::attention::install_assets_with_ctl(dir, sibling_forgectl().as_deref()) {
        Ok(assets) => Some(assets),
        Err(error) => {
            tracing::warn!(
                %error,
                dir = %dir.display(),
                "could not install agent attention assets"
            );
            None
        }
    }
}

pub(crate) fn db_err(e: persistence::DbError) -> ProtocolError {
    ProtocolError::new(ErrorCode::Internal, format!("persistence: {e}"))
}

fn validate_project_group_name(name: &str) -> Result<&str, ProtocolError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "workspace name cannot be empty",
        ));
    }
    if name.chars().count() > 128 {
        return Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "workspace name cannot exceed 128 characters",
        ));
    }
    Ok(name)
}

pub(crate) struct AgentLaunch {
    provider_id: AgentProviderId,
    profile: Option<AgentProfile>,
    /// `None` when the profile brings its own binary.
    verified_program: Option<PathBuf>,
    resume: Option<String>,
    /// Fresh launch only. A restart must not re-send the original prompt.
    initial_prompt: Option<String>,
    read_only: bool,
    options: domain::AgentLaunchOptions,
    /// Fresh launch only: a provider refuses a reused session id, and a
    /// restarted reviewer is no longer the run's reviewer.
    structured_review: Option<domain::StructuredReview>,
}

impl AgentLaunch {
    #[allow(
        clippy::too_many_arguments,
        reason = "a launch is these independent facts; the constructor is the one place they meet"
    )]
    fn new(
        provider_id: Option<AgentProviderId>,
        profile: Option<AgentProfile>,
        verified_program: Option<PathBuf>,
        resume: Option<String>,
        initial_prompt: Option<String>,
        read_only: bool,
    ) -> Option<Self> {
        Some(Self {
            provider_id: provider_id?,
            profile,
            verified_program,
            resume,
            initial_prompt,
            read_only,
            options: Default::default(),
            structured_review: None,
        })
    }

    fn with_options(mut self, options: domain::AgentLaunchOptions) -> Self {
        self.options = options;
        self
    }

    fn with_structured_review(mut self, review: Option<domain::StructuredReview>) -> Self {
        self.structured_review = review;
        self
    }
}

/// The two sides of a save the daemon refused.
///
/// `mine` is the text the editor asked to write; `disk` is what was there
/// instead. Both are held only while the conflict stands.
#[derive(Clone, Debug)]
pub struct EditorConflict {
    pub path: String,
    pub disk: String,
    pub mine: String,
}

/// What came of one editor save.
///
/// `Stale` is separate from `Failed` because it is the only one that hands
/// back a revision: the write did not happen, but the daemon now knows what is
/// on disk, and remembering it is what keeps a refusal from being permanent.
/// Conditioning the next save on a revision that can never match again would
/// leave a draft nobody can ever write — worse than asking twice.
pub(crate) enum SaveOutcome {
    Written {
        revision: String,
    },
    Stale {
        revision: String,
        /// What is on disk instead, so the refusal can be compared against the
        /// draft without a second read that might see a third version.
        disk: String,
        reason: String,
    },
    Failed(String),
}

/// What one editor spawn needs that the session row cannot carry.
pub(crate) struct EditorLaunch {
    /// The supervisor's control socket, bound before the spawn.
    control_socket: PathBuf,
    /// Workspace-relative display path; the buffer's real content arrives over
    /// the control channel, and the editor never resolves this on disk.
    display_path: String,
    /// 1-based line to reveal at startup.
    line: Option<u32>,
    read_only: bool,
}

fn profile_has_executable(profile: Option<&AgentProfile>) -> bool {
    profile.is_some_and(|p| p.executable.is_some())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn validate_profile(
    mut profile: AgentProfile,
    descriptor: &AgentDescriptor,
) -> Result<AgentProfile, ProtocolError> {
    profile.name = profile.name.trim().to_owned();
    if profile.name.is_empty() {
        return Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "a profile needs a name",
        ));
    }
    if profile.name.chars().count() > 64 {
        return Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "a profile name cannot exceed 64 characters",
        ));
    }
    profile.config_dir = profile.config_dir.and_then(|dir| {
        let trimmed = dir.to_string_lossy().trim().to_owned();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    });
    // A directory the provider is never told about would look saved and change
    // nothing, which is the failure this whole screen exists to avoid.
    if profile.config_dir.is_some() && descriptor.config_dir.is_none() {
        return Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            format!(
                "{} has no config directory of its own to move",
                descriptor.display_name
            ),
        ));
    }
    profile.executable = profile.executable.and_then(|path| {
        let trimmed = path.to_string_lossy().trim().to_owned();
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    });
    Ok(profile)
}

/// Turn a profile write error into a protocol error, recognizing the unique
/// index on `(provider_id, name)` as a name clash rather than an internal fault.
fn profile_db_err(name: &str, e: persistence::DbError) -> ProtocolError {
    let message = e.to_string();
    if message.contains("UNIQUE constraint failed") {
        return ProtocolError::conflict(format!(
            "another profile of this agent is already called `{name}`"
        ));
    }
    db_err(e)
}

/// `(base to diff against, why it is that)` for a recorded baseline.
fn resolve_base(
    repo: &std::path::Path,
    recorded: Option<&str>,
) -> (Option<String>, domain::BaseOrigin) {
    match recorded {
        None => (None, domain::BaseOrigin::Missing),
        Some(base) if git_service::commit_exists(repo, base) => {
            (Some(base.to_owned()), domain::BaseOrigin::Recorded)
        }
        // A rebase or an amend can leave a baseline pointing at nothing. The
        // read still answers, against `HEAD`, and the caller shows why.
        Some(_) => (None, domain::BaseOrigin::Unreachable),
    }
}

pub(crate) fn commit_line(entry: git_service::CommitEntry) -> domain::CommitLine {
    domain::CommitLine {
        short_id: entry.short_id,
        subject: entry.subject,
    }
}

fn change_summary(
    base: Option<&str>,
    summary: git_service::SummaryOfChanges,
) -> domain::ChangeSummary {
    domain::ChangeSummary {
        branch: summary.branch,
        base: base.map(git_service::short_commit),
        files: summary
            .files
            .into_iter()
            .map(|file| domain::ChangeSummaryFile {
                path: file.path,
                status: file_change(file.status),
                additions: file.additions,
                deletions: file.deletions,
                binary: file.binary,
            })
            .collect(),
        commits: summary.commits.into_iter().map(commit_line).collect(),
        commit_count: summary.commit_count,
        truncated: summary.truncated,
    }
}

fn file_change(status: git_service::FileChange) -> domain::DiffStatus {
    match status {
        git_service::FileChange::Added => domain::DiffStatus::Added,
        git_service::FileChange::Deleted => domain::DiffStatus::Deleted,
        git_service::FileChange::Modified => domain::DiffStatus::Modified,
        git_service::FileChange::Conflicted => domain::DiffStatus::Conflicted,
    }
}

/// One terminal row as plain text, with its trailing blanks dropped.
///
/// A wide grapheme's continuation cell carries no text, so pushing
/// every cell's `&str` is already correct for it — and allocates nothing per
/// cell beyond the string being built.
fn row_text(row: &domain::Row) -> String {
    let mut out = String::new();
    for cell in row.cells.iter() {
        out.push_str(cell.text.as_str());
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

pub(crate) fn diff_file(file: git_service::FileDiff) -> domain::DiffFile {
    domain::DiffFile {
        path: file.path,
        status: file_change(file.status),
        additions: file.additions,
        deletions: file.deletions,
        patch: file.patch,
        binary: file.binary,
        truncated: file.truncated,
    }
}

fn rebase_state(
    workspace_id: WorkspaceId,
    state: git_service::SequencerState,
) -> domain::RebaseState {
    domain::RebaseState {
        workspace_id,
        operation: state.operation.map(|op| match op {
            git_service::Sequencer::Rebase => domain::SequencerOp::Rebase,
            git_service::Sequencer::Merge => domain::SequencerOp::Merge,
            git_service::Sequencer::CherryPick => domain::SequencerOp::CherryPick,
            git_service::Sequencer::Revert => domain::SequencerOp::Revert,
        }),
        head: state.head,
        branch: state.branch,
        onto: state.onto,
        step: state.step,
        total: state.total,
        conflicts: state
            .conflicts
            .into_iter()
            .map(|c| domain::ConflictFile {
                path: c.path,
                code: c.code,
            })
            .collect(),
        truncated: state.truncated,
    }
}

pub(crate) fn git_err(e: git_service::GitError) -> ProtocolError {
    use git_service::GitError;
    match e {
        GitError::Conflict { .. } => ProtocolError::conflict(e.to_string()),
        GitError::InvalidBranchName { .. } => {
            ProtocolError::new(ErrorCode::InvalidRequest, e.to_string())
        }
        _ => ProtocolError::new(ErrorCode::GitError, e.to_string()),
    }
}

fn fs_err(e: fs_service::FsError) -> ProtocolError {
    match e {
        fs_service::FsError::EscapesWorkspace(_)
        | fs_service::FsError::NotFound(_)
        | fs_service::FsError::AlreadyExists(_) => {
            ProtocolError::new(ErrorCode::InvalidRequest, e.to_string())
        }
        fs_service::FsError::TooLarge { .. }
        | fs_service::FsError::Binary
        | fs_service::FsError::NotAFile(_)
        | fs_service::FsError::NotAnImage(_) => {
            ProtocolError::new(ErrorCode::InvalidRequest, e.to_string())
        }
        fs_service::FsError::RevisionMismatch { .. } => {
            ProtocolError::precondition_failed(e.to_string())
        }
        fs_service::FsError::Git(g) => git_err(g),
        fs_service::FsError::Io(io) => ProtocolError::new(ErrorCode::IoError, io.to_string()),
        other => ProtocolError::new(ErrorCode::IoError, other.to_string()),
    }
}

fn file_tree_response(workspace_id: WorkspaceId, tree: fs_service::FileTree) -> domain::FileTree {
    domain::FileTree {
        workspace_id,
        entries: tree.entries.into_iter().map(file_entry_response).collect(),
        truncated: tree.truncated,
    }
}

fn file_entry_response(e: fs_service::FileEntry) -> domain::FileEntry {
    domain::FileEntry {
        path: e.path,
        kind: match e.kind {
            fs_service::EntryKind::File => domain::FileKind::File,
            fs_service::EntryKind::Directory => domain::FileKind::Directory,
        },
        ignored: e.ignored,
        symlink: e.symlink.map(|target| match target {
            fs_service::SymlinkTarget::File => domain::SymlinkTarget::File,
            fs_service::SymlinkTarget::Directory => domain::SymlinkTarget::Directory,
            fs_service::SymlinkTarget::External => domain::SymlinkTarget::External,
            fs_service::SymlinkTarget::Broken => domain::SymlinkTarget::Broken,
            fs_service::SymlinkTarget::Unavailable => domain::SymlinkTarget::Unavailable,
        }),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use domain::ClientId;
    use protocol::DaemonMessage;
    use test_support::FakePtyBackend;

    fn usage(provider: &str, percent: u8) -> domain::ProviderUsage {
        domain::ProviderUsage {
            provider_id: AgentProviderId::new(provider),
            profile_id: None,
            windows: vec![domain::UsageWindow {
                used_percent: percent,
                window: "5h".to_owned(),
                resets_at: None,
            }],
            collected_at: Timestamp::now(),
        }
    }

    /// The sweeper only broadcasts when the reading changes; `collected_at`
    /// advancing on every sweep must not count as a change.
    #[test]
    fn same_usage_ignores_collected_at_but_not_windows() {
        let a = usage("claude", 40);
        let mut later = a.clone();
        later.collected_at = Timestamp::now();
        assert!(
            same_usage(std::slice::from_ref(&a), std::slice::from_ref(&later)),
            "only the clock moved"
        );

        let changed = usage("claude", 55);
        assert!(
            !same_usage(std::slice::from_ref(&a), std::slice::from_ref(&changed)),
            "a different percent is a real change"
        );
        assert!(
            !same_usage(std::slice::from_ref(&a), &[]),
            "a provider dropping out is a real change"
        );
    }

    /// A daemon core over an in-memory DB, without startup scans or
    /// the agent-detection thread. The `TempDir` backs `worktrees_root` and is
    /// returned so it outlives the daemon.
    pub(crate) fn test_daemon() -> (Arc<Daemon>, tempfile::TempDir) {
        let (daemon, tmp, _backend) = test_daemon_with_pty(FakePtyBackend::empty());
        (daemon, tmp)
    }

    /// A daemon core driving a [`FakePtyBackend`], so the session lifecycle can
    /// be exercised without spawning real processes. The
    /// backend handle is returned so a test can assert on what was written to
    /// the PTY and decide when the "child" exits.
    fn test_daemon_with_pty(
        backend: FakePtyBackend,
    ) -> (Arc<Daemon>, tempfile::TempDir, FakePtyBackend) {
        // `[sessions].term` defaults to Ghostty's entry, which exists on some
        // machines and not others; pinning it keeps the spawn assertions from
        // depending on what the test host has installed.
        let mut config = Config::default();
        config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
        test_daemon_with_config(backend, config)
    }

    fn test_daemon_with_config(
        backend: FakePtyBackend,
        config: Config,
    ) -> (Arc<Daemon>, tempfile::TempDir, FakePtyBackend) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db = Db::open_in_memory().expect("open db");
        let forge = client::paths::resolve(&client::paths::PathInputs {
            home: Some(tmp.path().to_path_buf()),
            forge_home: Some(tmp.path().join("forge-home").into_os_string()),
            ..client::paths::PathInputs::default()
        })
        .expect("resolve test forge paths");
        let daemon = Daemon::load_with_backend(
            db,
            config,
            DaemonPaths {
                forge,
                worktrees_root: tmp.path().join("worktrees"),
            },
            "test-instance".to_string(),
            "0.0.0-test".to_string(),
            Box::new(backend.clone()),
        )
        .expect("load daemon core");
        // The gate must not depend on the terminal it was launched from: a
        // resolved login shell inherits Forge's own exports (FORGE_*,
        // OPENCODE_CONFIG_CONTENT) from an agent PTY.
        {
            let mut inner = daemon.lock();
            inner.env.set_for_test(
                PathBuf::from("/bin/sh"),
                vec![
                    ("HOME".to_owned(), tmp.path().to_string_lossy().into_owned()),
                    (
                        "PATH".to_owned(),
                        "/usr/bin:/bin:/usr/sbin:/sbin".to_owned(),
                    ),
                ],
            );
        }
        (daemon, tmp, backend)
    }

    /// Seed a project in the model and the DB (foreign keys are ON, so the rows
    /// have to exist before workspaces and sessions can reference them).
    pub(crate) fn add_project_row(daemon: &Daemon, name: &str, root: Option<PathBuf>) -> ProjectId {
        let id = ProjectId::new();
        let now = Timestamp::now();
        let project = Project {
            id,
            project_group_id: None,
            name: name.to_string(),
            icon: None,
            icon_image: None,
            // Deliberately non-existent unless the caller says otherwise.
            root_path: root.unwrap_or_else(|| PathBuf::from(format!("/nonexistent/forge/{id}"))),
            git_root: None,
            created_at: now,
            last_opened_at: now,
        };
        let mut inner = daemon.lock();
        inner
            .db
            .projects()
            .upsert(&project)
            .expect("persist project");
        inner.projects.insert(id, project);
        id
    }

    pub(crate) fn add_workspace_row(
        daemon: &Daemon,
        project_id: ProjectId,
        managed: bool,
    ) -> WorkspaceId {
        let id = WorkspaceId::new();
        let ws = Workspace {
            id,
            project_id,
            kind: WorkspaceKind::Main,
            path: PathBuf::from(format!("/nonexistent/forge/ws/{id}")),
            branch: None,
            display_name: None,
            managed_by_app: managed,
            created_at: Timestamp::now(),
            status: WorkspaceStatus::default(),
        };
        let mut inner = daemon.lock();
        inner
            .db
            .workspaces()
            .upsert(&ws)
            .expect("persist workspace");
        inner.workspaces.insert(id, ws);
        id
    }

    fn add_session_row(
        daemon: &Daemon,
        workspace_id: WorkspaceId,
        parent: Option<SessionId>,
        state: SessionState,
    ) -> SessionId {
        let mut inner = daemon.lock();
        let id = SessionId::new();
        let root_session_id = parent
            .and_then(|p| inner.sessions.get(&p).map(|s| s.root_session_id))
            .unwrap_or(id);
        let session = Session {
            id,
            workspace_id,
            kind: SessionKind::Shell,
            role: SessionRole::Generic,
            parent_session_id: parent,
            root_session_id,
            terminal_id: None,
            editor: None,
            agent_provider_id: None,
            agent_profile_id: None,
            title: SessionTitle::default(),
            state,
            created_at: Timestamp::now(),
            launch_command: None,
            last_activity_at: Timestamp::now(),
            ended_at: None,
            base_commit: None,
            activity: AgentActivity::unknown(),
            action: None,
            background: false,
        };
        inner
            .db
            .sessions()
            .upsert(&session)
            .expect("persist session");
        inner.sessions.insert(id, session);
        id
    }

    /// Backdate a session's idle clock without waiting for real time.
    fn backdate_activity(daemon: &Daemon, session_id: SessionId, secs: i64) {
        let mut inner = daemon.lock();
        let session = inner.sessions.get_mut(&session_id).expect("session");
        session.last_activity_at =
            Timestamp::from_offset(Timestamp::now().as_offset() - time::Duration::seconds(secs));
    }

    #[test]
    fn cross_profile_policy_is_enforced_per_connection_caller() {
        let refused = |result: &Result<Response, ProtocolError>| {
            result.as_ref().err().is_some_and(|error| {
                error
                    .details
                    .as_deref()
                    .is_some_and(|d| d.contains("policy:cross_profile"))
            })
        };
        for (mode, may_read, may_control) in [
            ("off", false, false),
            ("read", true, false),
            ("full", true, true),
        ] {
            let mut config = Config::default();
            config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
            config.orchestration.cross_profile = mode.to_owned();
            let (daemon, _tmp, _pty) = test_daemon_with_config(FakePtyBackend::empty(), config);
            let project = add_project_row(&daemon, "api", None);
            let workspace = add_workspace_row(&daemon, project, false);
            let work = Some(AgentProfileId::new());
            let agent = |profile: Option<AgentProfileId>| {
                let id = add_session_row(&daemon, workspace, None, SessionState::Running);
                let mut inner = daemon.lock();
                let session = inner.sessions.get_mut(&id).expect("session");
                session.kind = SessionKind::Agent;
                session.agent_profile_id = profile;
                id
            };
            let caller = agent(work);
            let sibling = agent(work);
            let other = agent(None);
            let shell = add_session_row(&daemon, workspace, None, SessionState::Running);
            let as_caller = |request: Request| {
                crate::cross_profile::handle(&daemon, ClientKind::Cli, Some(caller), request)
            };
            let read = |session_id| Request::GetSessionChanges { session_id };
            let control = |session_id| Request::SendSignal {
                session_id,
                signal: protocol::Signal::SigInt,
                foreground: false,
            };

            assert_eq!(refused(&as_caller(read(other))), !may_read, "{mode} read");
            assert_eq!(
                refused(&as_caller(control(other))),
                !may_control,
                "{mode} control"
            );
            assert!(!refused(&as_caller(control(sibling))), "{mode} own account");
            assert!(!refused(&as_caller(control(shell))), "{mode} accountless");
            let context = |source, target, include_transcript| Request::SendContext {
                source_session_id: source,
                target_session_id: Some(target),
                spawn: None,
                summary: None,
                instructions: None,
                include_transcript,
                max_transcript_bytes: None,
            };
            let steering = [
                Request::RenameSession {
                    session_id: other,
                    title: Some("x".into()),
                },
                Request::SetSessionRole {
                    session_id: other,
                    role: SessionRole::Tester,
                },
                Request::CreateChildSession {
                    parent_session_id: other,
                    kind: SessionKind::Shell,
                    provider_id: None,
                    profile_id: None,
                    role: SessionRole::Generic,
                    workspace_policy: domain::ChildWorkspacePolicy::SameWorkspace,
                    initial_prompt: None,
                },
                context(caller, other, false),
            ];
            for request in steering {
                let name = format!("{request:?}");
                assert_eq!(refused(&as_caller(request)), !may_control, "{mode} {name}");
            }
            assert_eq!(
                refused(&as_caller(context(other, shell, true))),
                !may_read,
                "{mode} context reading another account's transcript"
            );
            assert!(!refused(&as_caller(context(other, shell, false))));
            assert!(
                !refused(&crate::cross_profile::handle(
                    &daemon,
                    ClientKind::Cli,
                    None,
                    control(other)
                )),
                "{mode} human"
            );
            let Ok(Response::Snapshot { sessions, .. }) = as_caller(Request::GetSnapshot) else {
                panic!("snapshot");
            };
            assert_eq!(
                sessions.iter().any(|s| s.id == other),
                may_read,
                "{mode} snapshot"
            );
            assert!(sessions.iter().any(|s| s.id == shell));
        }
    }

    #[test]
    fn a_reload_changes_the_cross_profile_policy_without_a_restart() {
        let mut config = Config::default();
        config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
        let (daemon, _tmp, _pty) = test_daemon_with_config(FakePtyBackend::empty(), config);
        let project = add_project_row(&daemon, "api", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let agent = |profile: Option<AgentProfileId>| {
            let id = add_session_row(&daemon, workspace, None, SessionState::Running);
            let mut inner = daemon.lock();
            let session = inner.sessions.get_mut(&id).expect("session");
            session.kind = SessionKind::Agent;
            session.agent_profile_id = profile;
            id
        };
        let caller = agent(Some(AgentProfileId::new()));
        let other = agent(None);
        let read_other = || {
            crate::cross_profile::handle(
                &daemon,
                ClientKind::Cli,
                Some(caller),
                Request::GetSessionChanges { session_id: other },
            )
        };
        let reload = |caller| {
            crate::cross_profile::handle(&daemon, ClientKind::Cli, caller, Request::ReloadConfig)
        };
        let policy = |result: &Result<Response, ProtocolError>| {
            result.as_ref().err().is_some_and(|error| {
                error
                    .details
                    .as_deref()
                    .is_some_and(|d| d.contains("policy:cross_profile"))
            })
        };
        assert!(!policy(&read_other()), "the default `read` lets it read");

        let file = daemon.paths.forge.config_file.clone();
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        // The fixture runs with a fallback `term`; a file without it would change that too.
        let off = format!(
            "[sessions]\nterm = \"{}\"\n[orchestration]\ncross_profile = \"off\"\n",
            terminfo::FALLBACK_TERM
        );
        std::fs::write(&file, off).expect("config");
        let refused = reload(Some(caller)).expect_err("an agent cannot reload");
        assert_eq!(refused.code, ErrorCode::PreconditionFailed);
        assert!(!policy(&read_other()), "still the running policy");

        match reload(None).expect("a person reloads") {
            Response::ConfigReloaded {
                changed,
                restart_required,
                ..
            } => {
                assert_eq!(changed, ["orchestration.cross_profile"]);
                assert!(restart_required.is_empty());
            }
            other => panic!("{other:?}"),
        }
        assert!(policy(&read_other()), "`off` applies at once");

        std::fs::write(&file, "[orchestration\n").expect("config");
        let broken = reload(None).expect_err("a file that does not parse");
        assert_eq!(broken.code, ErrorCode::InvalidRequest);
        assert!(policy(&read_other()), "the running configuration stays");
    }

    #[test]
    fn a_live_agent_session_may_not_approve_sandbox_checks_or_start_a_fix_loop() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "api", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let agent = |state| {
            let id = add_session_row(&daemon, workspace, None, state);
            daemon.lock().sessions.get_mut(&id).expect("session").kind = SessionKind::Agent;
            id
        };
        let live = agent(SessionState::Running);
        let exited = agent(SessionState::Exited {
            code: Some(0),
            signal: None,
        });
        let shell = add_session_row(&daemon, workspace, None, SessionState::Running);
        let person_only = || {
            [
                Request::ApproveSandboxChecks {
                    workspace_id: workspace,
                    file_hash: "h".into(),
                },
                Request::StartFixLoop {
                    review_id: domain::ReviewId::new(),
                    max_iterations: None,
                    provider: None,
                    profile_id: None,
                },
            ]
        };
        let answer = |caller, request| {
            crate::cross_profile::handle(&daemon, ClientKind::Cli, caller, request)
        };
        for request in person_only() {
            let refused = answer(Some(live), request);
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.code == ErrorCode::PreconditionFailed
                        && error.message.ends_with("is a person's action")),
                "{refused:?}"
            );
        }
        for caller in [None, Some(shell), Some(exited)] {
            for request in person_only() {
                let reached = answer(caller, request);
                assert!(
                    !reached
                        .as_ref()
                        .is_err_and(|error| error.message.contains("person's action")),
                    "{caller:?}: {reached:?}"
                );
            }
        }
    }

    fn idle_config(warn_secs: u64, stop_secs: u64) -> Config {
        let mut config = Config::default();
        config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
        config.sessions.idle_warn_after_secs = warn_secs;
        config.sessions.idle_stop_after_secs = stop_secs;
        // Every session in these tests is a shell over the fake PTY.
        config.sessions.idle_include_shells = true;
        config
    }

    // ---------------------------------------------------------------
    // Idle sessions (see [`crate::idle`])
    // ---------------------------------------------------------------

    #[test]
    fn a_quiet_session_is_reported_once_and_left_running() {
        let (daemon, tmp, _b) =
            test_daemon_with_config(FakePtyBackend::empty(), idle_config(60, 0));
        let ws = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session_id = only_session(&daemon).id;

        assert_eq!(daemon.sweep_idle_sessions(), 0, "brand new: nothing to do");
        assert!(daemon.take_pending_notices().is_empty());

        backdate_activity(&daemon, session_id, 3600);
        assert_eq!(daemon.sweep_idle_sessions(), 0, "warning never stops");
        let notices = daemon.take_pending_notices();
        assert_eq!(notices.len(), 1, "one notice for the quiet spell");
        assert!(
            matches!(&notices[0], DaemonEvent::DaemonNotice { message, .. } if message.contains("idle for")),
            "{:?}",
            notices[0]
        );
        assert!(
            only_session(&daemon).state.is_active(),
            "warning must not touch the process"
        );

        // Still quiet on the next pass: reported once, not once per sweep.
        daemon.sweep_idle_sessions();
        assert!(daemon.take_pending_notices().is_empty());
    }

    #[test]
    fn a_session_that_wakes_up_is_reported_again_next_time_it_goes_quiet() {
        let (daemon, tmp, _b) =
            test_daemon_with_config(FakePtyBackend::empty(), idle_config(60, 0));
        let ws = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session_id = only_session(&daemon).id;

        backdate_activity(&daemon, session_id, 3600);
        daemon.sweep_idle_sessions();
        assert_eq!(daemon.take_pending_notices().len(), 1);

        // The child produces output: the session is in use again.
        let terminal_id = only_session(&daemon).terminal_id.expect("terminal");
        daemon.pump_terminal(terminal_id, b"working\n", true);
        assert!(
            daemon.lock().idle_warned.is_empty(),
            "activity clears the flag"
        );

        // ...and then goes quiet a second time: a new event, so a new notice.
        backdate_activity(&daemon, session_id, 3600);
        daemon.sweep_idle_sessions();
        assert_eq!(daemon.take_pending_notices().len(), 1);
    }

    #[test]
    fn an_idle_session_is_stopped_only_when_a_stop_threshold_is_set() {
        let (daemon, tmp, backend) =
            test_daemon_with_config(FakePtyBackend::empty(), idle_config(60, 600));
        let ws = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session_id = only_session(&daemon).id;

        // Past the warning but short of the stop threshold: warn only.
        backdate_activity(&daemon, session_id, 120);
        assert_eq!(daemon.sweep_idle_sessions(), 0);
        assert!(only_session(&daemon).state.is_active());
        let _ = daemon.take_pending_notices();

        // Past the stop threshold: the session is killed through the normal path.
        backdate_activity(&daemon, session_id, 3600);
        assert_eq!(daemon.sweep_idle_sessions(), 1);
        let notices = daemon.take_pending_notices();
        assert!(
            notices.iter().any(|n| matches!(
                n,
                DaemonEvent::DaemonNotice { message, .. } if message.contains("Stopping")
            )),
            "the stop is announced, never silent: {notices:?}"
        );
        let _ = backend;
    }

    #[test]
    fn the_default_policy_never_stops_an_idle_session() {
        // The shipped defaults warn and nothing more, however long the silence.
        let mut config = Config::default();
        config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
        config.sessions.idle_include_shells = true;
        let (daemon, tmp, _b) = test_daemon_with_config(FakePtyBackend::empty(), config);
        let ws = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session_id = only_session(&daemon).id;

        backdate_activity(&daemon, session_id, 30 * 24 * 3600);
        assert_eq!(daemon.sweep_idle_sessions(), 0);
        assert!(only_session(&daemon).state.is_active());
    }

    #[test]
    fn an_agent_session_is_swept_even_when_shells_are_exempt() {
        let mut config = idle_config(60, 0);
        config.sessions.idle_include_shells = false;
        let (daemon, tmp, _b) = test_daemon_with_config(FakePtyBackend::empty(), config);
        let ws = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let shell_id = only_session(&daemon).id;
        backdate_activity(&daemon, shell_id, 3600);
        daemon.sweep_idle_sessions();
        assert!(
            daemon.take_pending_notices().is_empty(),
            "a shell at a prompt is the resting state of a terminal"
        );

        // The same session, relabelled as an agent, is not exempt.
        daemon
            .lock()
            .sessions
            .get_mut(&shell_id)
            .expect("session")
            .kind = SessionKind::Agent;
        daemon.sweep_idle_sessions();
        assert_eq!(daemon.take_pending_notices().len(), 1);
    }

    #[test]
    fn terminal_output_advances_the_idle_clock() {
        let (daemon, tmp, _b) =
            test_daemon_with_config(FakePtyBackend::empty(), idle_config(60, 0));
        let ws = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session = only_session(&daemon);
        let terminal_id = session.terminal_id.expect("terminal");

        backdate_activity(&daemon, session.id, 3600);
        let before = only_session(&daemon).last_activity_at;

        // `note = false` is the ≤1/s coalescing case: it must not pay for a
        // clock read, so the timestamp does not move.
        daemon.pump_terminal(terminal_id, b"quiet\n", false);
        assert_eq!(only_session(&daemon).last_activity_at, before);

        daemon.pump_terminal(terminal_id, b"loud\n", true);
        assert!(only_session(&daemon).last_activity_at > before);
    }

    #[test]
    fn restarting_a_session_restarts_its_idle_clock() {
        let (daemon, tmp, backend) =
            test_daemon_with_config(FakePtyBackend::empty(), idle_config(60, 0));
        let ws = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session_id = only_session(&daemon).id;

        backdate_activity(&daemon, session_id, 3600);
        daemon.sweep_idle_sessions();
        assert_eq!(daemon.take_pending_notices().len(), 1);

        // Kill it, then bring it back: the restart is the session being used.
        let terminal_id = only_session(&daemon).terminal_id.expect("terminal");
        daemon.kill_session(session_id).expect("kill");
        backend.set_exited(terminal_core::ExitStatus::default());
        daemon.on_terminal_exited(terminal_id);
        daemon.restart_session(session_id).expect("restart");

        let restarted = only_session(&daemon);
        assert!(restarted.idle_for(Timestamp::now()) < Duration::from_secs(5));
        daemon.sweep_idle_sessions();
        assert!(
            daemon.take_pending_notices().is_empty(),
            "a session just restarted is not idle"
        );
    }

    #[test]
    fn a_shell_alone_means_a_fresh_prompt_not_a_command() {
        let table = parse_ps_table("  PID  PPID COMMAND\n  100   1 -zsh\n");
        assert_eq!(foreground_below(100, &table), None);
    }

    #[test]
    fn the_deepest_descendant_wins_and_spacing_survives() {
        let table = parse_ps_table(
            "  PID  PPID COMMAND\n    1     0 /sbin/launchd\n  100     1 -zsh\n  200   100 npm run  dev\n  300   200 node  server.js\n",
        );
        assert_eq!(
            foreground_below(100, &table).as_deref(),
            Some("node  server.js")
        );
    }

    #[test]
    fn an_unknown_tree_and_a_kernel_row_yield_nothing() {
        let table = parse_ps_table("  PID  PPID COMMAND\n    0     0 [kernel]\n");
        assert_eq!(foreground_below(999, &table), None);
        assert_eq!(foreground_below(0, &table), None);
    }

    #[test]
    fn a_cycle_in_the_process_table_terminates_instead_of_spinning() {
        // `ps` reports the kernel as its own parent, and a reparented row can
        // point back up. The walk used to push such a row forever — a spin at
        // 100% of a core inside the path that names a session.
        let table = parse_ps_table(
            "  PID  PPID COMMAND\n  100     1 -zsh\n  200   100 node\n  100   200 -zsh\n",
        );
        assert!(foreground_below(100, &table).is_some());

        let self_parent = parse_ps_table("  PID  PPID COMMAND\n   42    42 loop\n");
        assert_eq!(foreground_below(42, &self_parent), None);
    }

    #[test]
    fn a_remembered_command_is_capped_before_it_is_stored() {
        let long = format!("node {}", "x".repeat(MAX_COMMAND_BYTES + 100));
        let table = parse_ps_table(&format!(
            "  PID  PPID COMMAND\n  100     1 -zsh\n  200   100 {long}\n"
        ));
        let command = foreground_below(100, &table).expect("a command");
        assert!(command.len() <= MAX_COMMAND_BYTES);
        assert!(command.starts_with("node "));
    }

    // ---------------------------------------------------------------

    /// A workspace whose path really exists, so a spawn can use it as its cwd.
    fn seeded_workspace(daemon: &Daemon, dir: &std::path::Path) -> WorkspaceId {
        let project = add_project_row(daemon, "p", Some(dir.to_path_buf()));
        let id = WorkspaceId::new();
        let ws = Workspace {
            id,
            project_id: project,
            kind: WorkspaceKind::Main,
            path: dir.to_path_buf(),
            branch: None,
            display_name: None,
            managed_by_app: false,
            created_at: Timestamp::now(),
            status: WorkspaceStatus::default(),
        };
        let mut inner = daemon.lock();
        inner
            .db
            .workspaces()
            .upsert(&ws)
            .expect("persist workspace");
        inner.workspaces.insert(id, ws);
        id
    }

    fn only_session(daemon: &Daemon) -> Session {
        let inner = daemon.lock();
        let mut all: Vec<Session> = inner.sessions.values().cloned().collect();
        assert_eq!(all.len(), 1, "expected exactly one session");
        all.remove(0)
    }

    fn dispatch_agent(daemon: &Arc<Daemon>, dir: &Path, read_only: bool) -> Session {
        let workspace = seeded_workspace(daemon, dir);
        let provider = AgentProviderId::new("claude");
        let executable = test_support::write_fake_agent(dir, "claude", "1.0.0");
        daemon.lock().detections.insert(
            provider.clone(),
            DetectionResult {
                provider_id: provider.clone(),
                status: DetectionStatus::Installed {
                    executable,
                    version: None,
                },
                checked_at: Timestamp::now(),
            },
        );
        daemon
            .create_session(
                workspace,
                SessionKind::Agent,
                Some(provider),
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                read_only,
            )
            .unwrap();
        only_session(daemon)
    }

    fn hook_activity(daemon: &Arc<Daemon>, id: SessionId, state: domain::ActivityState) {
        daemon
            .handle_request(Request::ReportAgentActivity {
                session_id: id,
                state,
                source: "test".into(),
                question: false,
            })
            .unwrap();
    }

    #[test]
    fn dispatch_prompt_requires_idle_evidence_and_audits_sanitized_text() {
        use domain::ActivityState;
        use protocol::PromptDelivery;
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let session = dispatch_agent(&daemon, tmp.path(), true);
        let send = |text: &str, when| {
            daemon.handle_request(Request::SendSessionPrompt {
                caller_session_id: None,
                session_id: session.id,
                text: text.into(),
                submit: true,
                when,
            })
        };
        assert_eq!(
            send("work", PromptDelivery::IfIdle).unwrap_err().code,
            ErrorCode::PreconditionFailed
        );
        {
            let mut inner = daemon.lock();
            let activity = &mut inner.sessions.get_mut(&session.id).unwrap().activity;
            activity.state = ActivityState::Idle;
            activity.evidence = None;
        }
        assert_eq!(
            send("work", PromptDelivery::IfIdle).unwrap_err().code,
            ErrorCode::PreconditionFailed
        );
        hook_activity(&daemon, session.id, ActivityState::Working);
        hook_activity(&daemon, session.id, ActivityState::Idle);
        let response = send("hello\r\x1b[Z\nworld", PromptDelivery::IfIdle).unwrap();
        assert!(matches!(
            response,
            Response::PromptDelivery {
                delivered: true,
                submitted: true,
                queued: false,
                ..
            }
        ));
        assert_eq!(backend.written(), b"hello[Z world\r");
        assert_eq!(only_session(&daemon).activity.state, ActivityState::Working);
        let envelopes = daemon
            .lock()
            .db
            .context()
            .list_for_target(session.id)
            .unwrap();
        assert_eq!(envelopes.len(), 1);
        assert_eq!(envelopes[0].instructions.as_deref(), Some("hello[Z\nworld"));
        let before = backend.written();
        hook_activity(&daemon, session.id, ActivityState::Waiting);
        assert_eq!(
            send("permission", PromptDelivery::IfIdle).unwrap_err().code,
            ErrorCode::PreconditionFailed
        );
        assert_eq!(backend.written(), before);
        let response = send("text\n\tno-approval", PromptDelivery::Now).unwrap();
        assert!(matches!(
            response,
            Response::PromptDelivery {
                submitted: false,
                ..
            }
        ));
        assert!(backend.written().ends_with(b"text  no-approval"));
        assert_eq!(only_session(&daemon).activity.state, ActivityState::Waiting);
        assert_eq!(
            send(&"x".repeat(8_193), PromptDelivery::Now)
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            send("future", PromptDelivery::Unknown).unwrap_err().code,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn dispatch_queue_is_one_slot_delivered_on_hook_and_cleared_on_exit() {
        use domain::ActivityState;
        use protocol::PromptDelivery;
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let session = dispatch_agent(&daemon, tmp.path(), false);
        hook_activity(&daemon, session.id, ActivityState::Working);
        let send = |text: &str| {
            daemon.handle_request(Request::SendSessionPrompt {
                caller_session_id: None,
                session_id: session.id,
                text: text.into(),
                submit: true,
                when: PromptDelivery::Queue,
            })
        };
        assert!(matches!(
            send("queued").unwrap(),
            Response::PromptDelivery {
                queued: true,
                delivered: false,
                ..
            }
        ));
        assert_eq!(send("replacement").unwrap_err().code, ErrorCode::Conflict);
        assert!(backend.written().is_empty());
        hook_activity(&daemon, session.id, ActivityState::Waiting);
        assert!(backend.written().is_empty());
        hook_activity(&daemon, session.id, ActivityState::Idle);
        assert_eq!(backend.written(), b"queued\r");
        assert!(daemon.lock().pending_prompts.is_empty());
        assert_eq!(
            daemon
                .lock()
                .db
                .context()
                .list_for_target(session.id)
                .unwrap()
                .len(),
            1
        );
        assert!(matches!(
            send("do-not-replay").unwrap(),
            Response::PromptDelivery { queued: true, .. }
        ));
        backend.set_exited(terminal_core::ExitStatus::default());
        daemon.on_terminal_exited(session.terminal_id.unwrap());
        assert!(daemon.lock().pending_prompts.is_empty());
        daemon.restart_session(session.id).unwrap();
        assert_eq!(
            only_session(&daemon).activity.state,
            ActivityState::Starting
        );
        hook_activity(&daemon, session.id, ActivityState::Idle);
        assert_eq!(backend.written(), b"queued\r");
    }

    #[test]
    fn dispatch_bracketed_paste_preserves_newlines_without_submit_when_requested() {
        use domain::ActivityState;
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let session = dispatch_agent(&daemon, tmp.path(), true);
        daemon
            .lock()
            .terminals
            .get_mut(&session.terminal_id.unwrap())
            .unwrap()
            .engine
            .feed(b"\x1b[?2004h");
        hook_activity(&daemon, session.id, ActivityState::Idle);
        let response = daemon
            .handle_request(Request::SendSessionPrompt {
                caller_session_id: None,
                session_id: session.id,
                text: "line one\nline two\tend".into(),
                submit: false,
                when: protocol::PromptDelivery::IfIdle,
            })
            .unwrap();
        assert!(matches!(
            response,
            Response::PromptDelivery {
                submitted: false,
                ..
            }
        ));
        assert_eq!(
            backend.written(),
            b"\x1b[200~line one\nline two\tend\x1b[201~"
        );
        assert_eq!(only_session(&daemon).activity.state, ActivityState::Working);
    }

    #[test]
    fn focus_reports_preserve_hook_idle_but_a_batched_keystroke_invalidates_it() {
        use domain::ActivityState;
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let session = dispatch_agent(&daemon, tmp.path(), false);
        let terminal = session.terminal_id.unwrap();
        daemon
            .lock()
            .terminals
            .get_mut(&terminal)
            .unwrap()
            .engine
            .feed(b"\x1b[?1004h");
        hook_activity(&daemon, session.id, ActivityState::Idle);
        daemon
            .write_terminal_input(terminal, b"\x1b[O\x1b[I")
            .unwrap();
        assert_eq!(backend.written(), b"\x1b[O\x1b[I");
        assert_eq!(only_session(&daemon).activity.state, ActivityState::Idle);
        daemon
            .write_terminal_input(terminal, b"\x1b[Idraft")
            .unwrap();
        assert_eq!(only_session(&daemon).activity.state, ActivityState::Working);
    }

    #[test]
    fn inbox_pointer_can_resume_after_an_automatically_submitted_turn() {
        use domain::ActivityState;
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let session = dispatch_agent(&daemon, tmp.path(), false);
        daemon
            .context_writer
            .insert(&domain::ContextEnvelope {
                id: domain::ContextId::new(),
                source_session_id: None,
                target_session_id: Some(session.id),
                summary: None,
                instructions: Some("private".into()),
                artifacts: vec![],
                git_context: None,
                created_at: Timestamp::now(),
                run_id: None,
                task_id: None,
                kind: Some(domain::ContextKind::Message),
                in_reply_to: None,
                acked_at: None,
            })
            .unwrap();
        daemon
            .lock()
            .terminals
            .get_mut(&session.terminal_id.unwrap())
            .unwrap()
            .engine
            .feed(b"\x1b[?2004h");
        daemon.lock().ledger.pointer.insert(
            session.id,
            crate::orchestration::PointerSlot {
                queued: true,
                typed_this_idle: false,
            },
        );
        hook_activity(&daemon, session.id, ActivityState::Idle);
        assert_eq!(only_session(&daemon).activity.state, ActivityState::Working);
        let line = domain::orchestration::pointer_line(1);
        assert_eq!(
            backend.written(),
            format!("\x1b[200~{line}\x1b[201~\r").as_bytes()
        );
        daemon
            .lock()
            .ledger
            .pointer
            .get_mut(&session.id)
            .unwrap()
            .queued = true;
        hook_activity(&daemon, session.id, ActivityState::Working);
        hook_activity(&daemon, session.id, ActivityState::Idle);
        assert_eq!(backend.written().iter().filter(|b| **b == b'\r').count(), 2);
        assert_eq!(only_session(&daemon).activity.state, ActivityState::Working);
    }

    #[test]
    fn dispatch_concurrent_senders_cannot_replace_a_queue_or_submit_twice() {
        for queued in [true, false] {
            let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
            let session = dispatch_agent(&daemon, tmp.path(), false);
            hook_activity(
                &daemon,
                session.id,
                if queued {
                    domain::ActivityState::Working
                } else {
                    domain::ActivityState::Idle
                },
            );
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let senders: Vec<_> = (0..2)
                .map(|n| {
                    let daemon = Arc::clone(&daemon);
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        daemon.handle_request(Request::SendSessionPrompt {
                            caller_session_id: None,
                            session_id: session.id,
                            text: format!("sender-{n}"),
                            submit: true,
                            when: if queued {
                                protocol::PromptDelivery::Queue
                            } else {
                                protocol::PromptDelivery::IfIdle
                            },
                        })
                    })
                })
                .collect();
            barrier.wait();
            let results: Vec<_> = senders.into_iter().map(|t| t.join().unwrap()).collect();
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
            let error = results.into_iter().find_map(Result::err).unwrap();
            assert_eq!(
                error.code,
                if queued {
                    ErrorCode::Conflict
                } else {
                    ErrorCode::PreconditionFailed
                }
            );
            assert_eq!(
                daemon
                    .lock()
                    .db
                    .context()
                    .list_for_target(session.id)
                    .unwrap()
                    .len(),
                1
            );
            if queued {
                hook_activity(&daemon, session.id, domain::ActivityState::Idle);
            }
            assert_eq!(backend.written().iter().filter(|b| **b == b'\r').count(), 1);
        }
    }

    #[test]
    fn dispatch_failed_queued_write_is_consumed_without_replay() {
        struct BrokenWriter;
        impl std::io::Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let session = dispatch_agent(&daemon, tmp.path(), false);
        daemon
            .handle_request(Request::SendSessionPrompt {
                caller_session_id: None,
                session_id: session.id,
                text: "queued".into(),
                submit: true,
                when: protocol::PromptDelivery::Queue,
            })
            .unwrap();
        let writer = {
            let inner = daemon.lock();
            Arc::clone(
                &inner
                    .terminals
                    .get(&session.terminal_id.unwrap())
                    .unwrap()
                    .writer,
            )
        };
        let original = std::mem::replace(&mut *writer.lock().unwrap(), Box::new(BrokenWriter));
        hook_activity(&daemon, session.id, domain::ActivityState::Idle);
        assert!(daemon.lock().pending_prompts.is_empty());
        *writer.lock().unwrap() = original;
        hook_activity(&daemon, session.id, domain::ActivityState::Idle);
        assert!(backend.written().is_empty());
    }

    #[test]
    fn dispatch_blocked_pty_does_not_hold_the_core_lock_and_orders_hooks_after_submit() {
        struct BlockingWriter {
            original: Box<dyn std::io::Write + Send>,
            entered: std::sync::mpsc::Sender<()>,
            release: Option<std::sync::mpsc::Receiver<()>>,
        }
        impl std::io::Write for BlockingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(release) = self.release.take() {
                    self.entered.send(()).unwrap();
                    release.recv().unwrap();
                }
                self.original.write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.original.flush()
            }
        }
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let session = dispatch_agent(&daemon, tmp.path(), false);
        hook_activity(&daemon, session.id, domain::ActivityState::Idle);
        let writer = {
            let inner = daemon.lock();
            Arc::clone(
                &inner
                    .terminals
                    .get(&session.terminal_id.unwrap())
                    .unwrap()
                    .writer,
            )
        };
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let original = std::mem::replace(&mut *writer.lock().unwrap(), Box::new(std::io::sink()));
        *writer.lock().unwrap() = Box::new(BlockingWriter {
            original,
            entered: entered_tx,
            release: Some(release_rx),
        });
        let sending = Arc::clone(&daemon);
        let sender = std::thread::spawn(move || {
            sending.handle_request(Request::SendSessionPrompt {
                caller_session_id: None,
                session_id: session.id,
                text: "ordered".into(),
                submit: true,
                when: protocol::PromptDelivery::IfIdle,
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (read_tx, read_rx) = std::sync::mpsc::channel();
        let reading = Arc::clone(&daemon);
        let reader =
            std::thread::spawn(move || read_tx.send(reading.lock().sessions.len()).unwrap());
        let reporting = Arc::clone(&daemon);
        let hook = std::thread::spawn(move || {
            hook_activity(&reporting, session.id, domain::ActivityState::Waiting)
        });
        let core_read = read_rx.recv_timeout(Duration::from_secs(1));
        release_tx.send(()).unwrap();
        reader.join().unwrap();
        assert!(
            core_read.is_ok(),
            "a blocked PTY must not serialize core reads"
        );
        assert!(matches!(
            sender.join().unwrap().unwrap(),
            Response::PromptDelivery {
                submitted: true,
                ..
            }
        ));
        hook.join().unwrap();
        assert_eq!(backend.written(), b"ordered\r");
        assert_eq!(
            only_session(&daemon).activity.state,
            domain::ActivityState::Waiting
        );
    }

    #[test]
    fn dispatch_model_effort_and_read_only_survive_session_restart() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let provider = AgentProviderId::new("claude");
        let executable = test_support::write_fake_agent(tmp.path(), "claude", "1.0.0");
        daemon.lock().detections.insert(
            provider.clone(),
            DetectionResult {
                provider_id: provider.clone(),
                status: DetectionStatus::Installed {
                    executable,
                    version: None,
                },
                checked_at: Timestamp::now(),
            },
        );
        daemon
            .handle_request(Request::CreateAgentSession {
                workspace_id: workspace,
                provider_id: provider,
                profile_id: None,
                parent: None,
                role: SessionRole::Reviewer,
                resume: None,
                initial_prompt: Some("fresh prompt".into()),
                read_only: true,
                model: Some("opus".into()),
                effort: Some("high".into()),
                title: None,
            })
            .unwrap();
        let spec = backend.last_spawn().unwrap();
        assert_eq!(
            spec.args[..7],
            [
                "--model",
                "opus",
                "--effort",
                "high",
                "--permission-mode",
                "plan",
                "fresh prompt"
            ]
        );
        let session = only_session(&daemon);
        backend.set_exited(terminal_core::ExitStatus::default());
        daemon.on_terminal_exited(session.terminal_id.unwrap());
        daemon.restart_session(session.id).unwrap();
        let spec = backend.last_spawn().unwrap();
        assert_eq!(
            spec.args[..6],
            [
                "--model",
                "opus",
                "--effort",
                "high",
                "--permission-mode",
                "plan"
            ]
        );
        assert!(!spec.args.iter().any(|arg| arg == "fresh prompt"));
    }

    #[test]
    fn trusting_review_packs_starts_the_provider_in_the_pack_root_with_nothing_to_do() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let provider = AgentProviderId::new("claude");
        let executable = test_support::write_fake_agent(tmp.path(), "claude", "1.0.0");
        daemon.lock().detections.insert(
            provider.clone(),
            DetectionResult {
                provider_id: provider.clone(),
                status: DetectionStatus::Installed {
                    executable,
                    version: None,
                },
                checked_at: Timestamp::now(),
            },
        );
        let refused = daemon
            .handle_request(Request::TrustReviewPacks {
                workspace_id: workspace,
                provider_id: AgentProviderId::new("opencode"),
                profile_id: None,
            })
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidRequest);

        daemon
            .handle_request(Request::TrustReviewPacks {
                workspace_id: workspace,
                provider_id: provider,
                profile_id: None,
            })
            .unwrap();
        let root = crate::review::packs_root(&daemon.forge_paths().home);
        assert!(root.is_dir());
        let spec = backend.last_spawn().unwrap();
        assert_eq!(spec.cwd, root);
        assert!(
            !spec.args.iter().any(|arg| arg == "--add-dir"
                || arg == "--session-id"
                || arg == "--permission-mode"),
            "no pack, no review mode: {:?}",
            spec.args
        );
        let follows_a_flag = |at: usize| {
            at.checked_sub(1)
                .is_some_and(|before| spec.args[before].starts_with("--"))
        };
        assert!(
            spec.args
                .iter()
                .enumerate()
                .all(|(at, arg)| arg.starts_with("--") || follows_a_flag(at)),
            "every value belongs to a flag, so no prompt: {:?}",
            spec.args
        );
    }

    /// A `[sessions].term` with no terminfo entry must not reach the child: an
    /// unknown `TERM` leaves every ncurses program without capabilities.
    #[test]
    fn an_unresolvable_term_falls_back_and_never_exports_terminfo() {
        // An empty database, so `term` cannot resolve however the host is set up.
        let db = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.sessions.term = "xterm-nonesuch".to_owned();
        config.sessions.terminfo_dir = db.path().to_string_lossy().into_owned();
        config.sessions.login_shell = false;
        let (daemon, tmp, backend) = test_daemon_with_config(FakePtyBackend::empty(), config);
        let workspace = seeded_workspace(&daemon, tmp.path());

        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create shell session");

        let spec = backend.last_spawn().expect("a spawn happened");
        let var = |k: &str| {
            spec.env
                .iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(var("TERM").as_deref(), Some(terminfo::FALLBACK_TERM));
        // Whatever the login-shell environment carried stays untouched: the
        // failed probe must not point the child at the database it just missed.
        assert_ne!(
            var("TERMINFO").as_deref(),
            Some(db.path().to_string_lossy().as_ref())
        );
        // `login_shell = false` is the escape hatch for shells that reject `-l`.
        assert!(spec.args.is_empty());
    }

    #[test]
    fn refreshing_detection_uses_the_updated_login_path_for_new_agents() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let old_dir = tmp.path().join("old");
        let new_dir = tmp.path().join("new");
        std::fs::create_dir(&old_dir).unwrap();
        std::fs::create_dir(&new_dir).unwrap();
        let old = test_support::write_fake_agent(&old_dir, "claude", "1.0.0");
        let new = test_support::write_fake_agent(&new_dir, "claude", "2.0.0");
        let shell = tmp.path().join("login-shell");
        std::fs::write(
            &shell,
            format!(
                "#!/bin/sh\nPATH='{}:/usr/bin:/bin'; export PATH\nwhile [ \"$1\" != \"-c\" ] && [ $# -gt 0 ]; do shift; done\nshift\nexec /bin/sh -c \"$1\"\n",
                new_dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut config = Config::default();
        config.sessions.shell = shell.to_string_lossy().into_owned();
        config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
        let (daemon, project, backend) = test_daemon_with_config(FakePtyBackend::empty(), config);
        let workspace = seeded_workspace(&daemon, project.path());
        let provider = AgentProviderId::new("claude");
        daemon.lock().env.set_for_test(
            shell,
            vec![(
                "PATH".to_owned(),
                format!("{}:/usr/bin:/bin", old_dir.display()),
            )],
        );
        let before = daemon.detect_agent(&provider).unwrap();
        assert!(matches!(
            before.status,
            DetectionStatus::Installed { executable, .. } if executable == old
        ));

        let rx = daemon.registry.register(ClientId::new());
        daemon
            .handle_request(Request::RefreshAgentDetection {
                provider_id: Some(provider.clone()),
            })
            .unwrap();
        // The request acks when the refresh starts; the answer is the event.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let message = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("detection event");
            if matches!(
                message,
                DaemonMessage::Event(DaemonEvent::AgentDetectionChanged { .. })
            ) {
                break;
            }
        }
        let after = daemon.lock().detections.get(&provider).cloned().unwrap();
        assert!(matches!(
            after.status,
            DetectionStatus::Installed { executable, version }
                if executable == new && version.as_deref() == Some("2.0.0")
        ));

        daemon
            .create_session(
                workspace,
                SessionKind::Agent,
                Some(provider),
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .unwrap();
        let spec = backend.last_spawn().unwrap();
        assert_eq!(spec.program, new);
        assert!(spec
            .env
            .iter()
            .any(|(key, value)| key == "PATH" && value.contains(new_dir.to_str().unwrap())));
    }

    /// Clicking a discovered transcript re-enters the conversation: the launch
    /// carries the provider's own resume arguments, and a restart of
    /// that session stays on the same conversation instead of quietly opening a
    /// blank one under a title that says otherwise.
    #[test]
    fn a_resumed_agent_relaunches_on_the_same_conversation() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let provider = AgentProviderId::new("claude");
        let executable = test_support::write_fake_agent(tmp.path(), "claude", "1.0.0");
        {
            let mut inner = daemon.lock();
            inner.detections.insert(
                provider.clone(),
                DetectionResult {
                    provider_id: provider.clone(),
                    status: DetectionStatus::Installed {
                        executable: executable.clone(),
                        version: Some("1.0.0".to_owned()),
                    },
                    checked_at: Timestamp::now(),
                },
            );
        }

        daemon
            .create_session(
                workspace,
                SessionKind::Agent,
                Some(provider),
                None,
                None,
                SessionRole::Generic,
                Some("39c2ae5c-4fe3".to_owned()),
                None,
                false,
            )
            .expect("create a resumed agent session");

        let spec = backend.last_spawn().expect("a spawn happened");
        assert_eq!(spec.program.file_name().unwrap(), "claude");
        // Attention appends `--settings`; the resume spelling is the assertion.
        assert_eq!(spec.args[..2], ["--resume", "39c2ae5c-4fe3"]);

        let session = only_session(&daemon);
        let terminal_id = session
            .terminal_id
            .expect("a running session has a terminal");
        daemon.kill_session(session.id).expect("kill");
        backend.set_exited(terminal_core::ExitStatus::default());
        daemon.on_terminal_exited(terminal_id);
        daemon.restart_session(session.id).expect("restart");

        let respawn = backend.last_spawn().expect("a respawn happened");
        assert_eq!(respawn.args[..2], ["--resume", "39c2ae5c-4fe3"]);
    }

    #[test]
    fn cursor_history_resumes_the_requested_chat() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let provider = AgentProviderId::new("cursor");
        let executable = test_support::write_fake_agent(tmp.path(), "cursor-agent", "cursor 1.0");
        {
            let mut inner = daemon.lock();
            inner.detections.insert(
                provider.clone(),
                DetectionResult {
                    provider_id: provider.clone(),
                    status: DetectionStatus::Installed {
                        executable,
                        version: None,
                    },
                    checked_at: Timestamp::now(),
                },
            );
        }

        daemon
            .create_session(
                workspace,
                SessionKind::Agent,
                Some(provider),
                None,
                None,
                SessionRole::Generic,
                Some("chat-1".to_owned()),
                None,
                false,
            )
            .expect("resume cursor chat");
        let spec = backend.last_spawn().expect("a spawn happened");
        assert_eq!(spec.program.file_name().unwrap(), "cursor-agent");
        assert_eq!(spec.args, ["--resume", "chat-1"]);
    }

    /// A pull-request review starts in a checkout the user is working in, so
    /// the read-only flags are the difference between a reader and something
    /// that can edit it — and a restart that dropped them would quietly turn
    /// one into the other.
    #[test]
    fn a_read_only_agent_session_keeps_its_flags_across_a_restart() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let provider = AgentProviderId::new("claude");
        let executable = test_support::write_fake_agent(tmp.path(), "claude", "1.0.0");
        {
            let mut inner = daemon.lock();
            inner.detections.insert(
                provider.clone(),
                DetectionResult {
                    provider_id: provider.clone(),
                    status: DetectionStatus::Installed {
                        executable,
                        version: Some("1.0.0".to_owned()),
                    },
                    checked_at: Timestamp::now(),
                },
            );
        }

        daemon
            .create_session(
                workspace,
                SessionKind::Agent,
                Some(provider),
                None,
                None,
                SessionRole::Reviewer,
                None,
                Some("review it".to_owned()),
                true,
            )
            .expect("create a read-only agent session");

        let spec = backend.last_spawn().expect("a spawn happened");
        // Attention appends `--settings`; the read-only flags are the assertion.
        assert_eq!(spec.args[..3], ["--permission-mode", "plan", "review it"]);

        let session = only_session(&daemon);
        let terminal_id = session
            .terminal_id
            .expect("a running session has a terminal");
        daemon.kill_session(session.id).expect("kill");
        backend.set_exited(terminal_core::ExitStatus::default());
        daemon.on_terminal_exited(terminal_id);
        daemon.restart_session(session.id).expect("restart");

        // The prompt is deliberately gone — a restart must not re-ask — while
        // the read-only mode is deliberately still there.
        let respawn = backend.last_spawn().expect("a respawn happened");
        assert_eq!(respawn.args[..2], ["--permission-mode", "plan"]);
    }

    /// OpenCode never rings BEL itself; Claude / Cursor need a
    /// Forge adapter too. Each launch carries its provider's attention wiring.
    #[test]
    fn an_opencode_launch_carries_the_attention_plugin() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let assets = daemon
            .attention_assets
            .as_ref()
            .expect("attention assets installed beside the worktrees root");
        assert!(assets.opencode_plugin.exists());

        let provider = AgentProviderId::new("opencode");
        let executable = test_support::write_fake_agent(tmp.path(), "opencode", "1.18.29");
        {
            let mut inner = daemon.lock();
            inner.detections.insert(
                provider.clone(),
                DetectionResult {
                    provider_id: provider.clone(),
                    status: DetectionStatus::Installed {
                        executable,
                        version: Some("1.18.29".to_owned()),
                    },
                    checked_at: Timestamp::now(),
                },
            );
        }

        daemon
            .create_session(
                workspace,
                SessionKind::Agent,
                Some(provider),
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create an opencode session");

        let spec = backend.last_spawn().expect("a spawn happened");
        let content = spec
            .env
            .iter()
            .find(|(k, _)| k == "OPENCODE_CLI_CONFIG_CONTENT")
            .map(|(_, v)| v.as_str())
            .expect("OPENCODE_CLI_CONFIG_CONTENT");
        assert!(
            content.contains(&assets.opencode_plugin.to_string_lossy().into_owned()),
            "plugin path missing from {content}"
        );
    }

    #[test]
    fn a_claude_launch_carries_forge_settings() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let settings = daemon
            .attention_assets
            .as_ref()
            .expect("attention assets")
            .claude_settings
            .clone();
        let provider = AgentProviderId::new("claude");
        let executable = test_support::write_fake_agent(tmp.path(), "claude", "1.0.0");
        {
            let mut inner = daemon.lock();
            inner.detections.insert(
                provider.clone(),
                DetectionResult {
                    provider_id: provider.clone(),
                    status: DetectionStatus::Installed {
                        executable,
                        version: Some("1.0.0".to_owned()),
                    },
                    checked_at: Timestamp::now(),
                },
            );
        }

        daemon
            .create_session(
                workspace,
                SessionKind::Agent,
                Some(provider),
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create a claude session");

        let spec = backend.last_spawn().expect("a spawn happened");
        assert!(spec
            .args
            .windows(2)
            .any(|w| { w[0] == "--settings" && w[1] == settings.to_string_lossy() }));
    }

    #[test]
    fn creating_a_shell_session_spawns_a_pty_and_marks_it_running() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());

        let response = daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create shell session");

        let session = only_session(&daemon);
        assert_eq!(session.state, SessionState::Running);
        let terminal_id = session
            .terminal_id
            .expect("a running session has a terminal");
        // The response carries the freshly minted ids so a client can attach
        // without reloading the snapshot to guess which session is new (L3).
        assert_eq!(
            response,
            Response::SessionCreated {
                session_id: session.id,
                terminal_id,
            }
        );

        // The spawn carries a complete environment with the daemon's own
        // variables injected, and runs in the workspace directory.
        let spec = backend.last_spawn().expect("a spawn happened");
        assert_eq!(spec.cwd, tmp.path());
        let var = |k: &str| {
            spec.env
                .iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(var("TERM").as_deref(), Some("xterm-256color"));
        assert_eq!(var("COLORTERM").as_deref(), Some("truecolor"));
        // Shell sessions are login shells by default, so they source the
        // same profile the user's own terminal does.
        assert_eq!(spec.args, ["-l"]);
        assert_eq!(var("FORGE_SESSION_ID"), Some(session.id.to_string()));
        assert_eq!(
            var("FORGE_WORKSPACE"),
            Some(tmp.path().to_string_lossy().into_owned())
        );

        // Input reaches the PTY.
        daemon
            .write_terminal_input(terminal_id, b"echo hi\n")
            .expect("write input");
        assert_eq!(backend.written(), b"echo hi\n");
        backend.set_exited(terminal_core::ExitStatus::default());
    }

    #[test]
    fn an_active_session_cannot_be_closed_but_a_terminal_one_can() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session = only_session(&daemon);

        let err = daemon
            .close_session(session.id)
            .expect_err("a Running session must not be closed");
        assert_eq!(err.code, ErrorCode::PreconditionFailed);

        // The child exits: the single exit path marks the session Exited.
        let terminal_id = session.terminal_id.expect("terminal");
        daemon.on_terminal_exited(terminal_id);
        let exited = only_session(&daemon);
        assert!(exited.state.is_terminal(), "state is {:?}", exited.state);
        assert!(exited.terminal_id.is_none());
        assert!(exited.ended_at.is_some());

        daemon.close_session(session.id).expect("close after exit");
        assert!(daemon.lock().sessions.is_empty());
        backend.set_exited(terminal_core::ExitStatus::default());
    }

    #[test]
    fn a_closed_session_survives_a_context_envelope() {
        // Regression: `context_envelopes.source_session_id` had no referential
        // action, so a session that had produced an envelope could never be
        // deleted — `CloseSession` failed with a constraint error, permanently.
        let (daemon, tmp, _backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        let session_id = add_session_row(&daemon, workspace, None, SessionState::Orphaned);

        let envelope = domain::ContextEnvelope {
            id: domain::ContextId::new(),
            source_session_id: Some(session_id),
            target_session_id: None,
            summary: Some("hand-off".to_string()),
            instructions: None,
            artifacts: vec![],
            git_context: None,
            created_at: Timestamp::now(),
            run_id: None,
            task_id: None,
            kind: None,
            in_reply_to: None,
            acked_at: None,
        };
        daemon
            .lock()
            .db
            .context()
            .insert(&envelope)
            .expect("insert envelope");

        daemon
            .close_session(session_id)
            .expect("a session with an envelope must still be closeable");
        assert!(daemon.lock().sessions.is_empty());
    }

    #[test]
    fn send_context_pastes_into_a_live_target_and_lists_the_envelope() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("source");
        let source = only_session(&daemon).id;
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("target");
        let target = daemon
            .lock()
            .sessions
            .values()
            .find(|s| s.id != source)
            .map(|s| s.id)
            .expect("target id");

        daemon
            .send_context(
                source,
                Some(target),
                None,
                Some("hand this over".into()),
                Some("do the next step".into()),
                false,
                None,
            )
            .expect("send");

        let bytes = backend.written();
        let written = String::from_utf8_lossy(&bytes);
        assert!(written.contains("--- forge context ---"));
        assert!(written.contains("Summary: hand this over"));
        assert!(written.contains("do the next step"));

        let listed = match daemon
            .handle_request(Request::ListContextEnvelopes { session_id: source })
            .expect("list")
        {
            Response::ContextEnvelopes(list) => list,
            other => panic!("expected ContextEnvelopes, got {other:?}"),
        };
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].target_session_id, Some(target));
        assert_eq!(listed[0].summary.as_deref(), Some("hand this over"));
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn fetch_scrollback_rejects_bad_ranges_and_stops_at_the_live_screen() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let terminal_id = only_session(&daemon).terminal_id.expect("terminal");

        // An unchecked `count` allocated one Row per index under the core lock:
        // u32::MAX rows hangs the daemon and then exhausts memory.
        let err = daemon
            .fetch_scrollback(terminal_id, 0, u32::MAX)
            .expect_err("an oversized count must be rejected");
        assert_eq!(err.code, ErrorCode::InvalidRequest);

        // An extreme `from_line` overflowed the index arithmetic — a panic under
        // the guard, which poisoned the core lock for every later request.
        let err = daemon
            .fetch_scrollback(terminal_id, i64::MIN, 1)
            .expect_err("a negative from_line must be rejected");
        assert_eq!(err.code, ErrorCode::InvalidRequest);

        let fetch = |from_line, count| {
            let response = daemon
                .fetch_scrollback(terminal_id, from_line, count)
                .expect("an in-range fetch succeeds");
            let Response::ScrollbackRows(block) = response else {
                panic!("expected ScrollbackRows");
            };
            assert_eq!(block.from_line, from_line);
            block
                .rows
                .iter()
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                })
                .map(|text| text.trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        assert!(fetch(0, 4).is_empty(), "no history yet");

        let output: String = (0..100).map(|n| format!("line {n}\r\n")).collect();
        daemon.pump_terminal(terminal_id, output.as_bytes(), false);
        let len = {
            let inner = daemon.lock();
            let rt = inner.terminals.get(&terminal_id).expect("live terminal");
            rt.engine.scrollback_len() as i64
        };
        assert!(len > 4, "the output scrolled into history");
        assert_eq!(fetch(0, 2), ["line 0", "line 1"]);
        let tail = fetch(len - 2, 512);
        assert_eq!(
            tail.len(),
            2,
            "a block reaching past history stops before the live screen"
        );
        assert_eq!(tail[1], format!("line {}", len - 1));
        assert!(fetch(len, 4).is_empty());
        backend.set_exited(terminal_core::ExitStatus::default());
    }

    /// The capture is a fold, not a parse: the engine already consumed the
    /// escape sequences, so nothing that reaches the prompt can carry one.
    #[test]
    fn a_transcript_is_decoded_text_with_no_escape_sequences_left() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session = only_session(&daemon);
        let terminal_id = session.terminal_id.expect("terminal");

        // Colour, a cursor move and a title: everything a TUI agent paints with.
        daemon.pump_terminal(terminal_id, b"\x1b]0;title\x07", false);
        daemon.pump_terminal(terminal_id, b"\x1b[31mred\x1b[0m line\r\n", false);
        daemon.pump_terminal(terminal_id, b"second line\r\n", false);

        let Response::SessionTranscript(transcript) = daemon
            .get_session_transcript(session.id, None, None)
            .expect("transcript")
        else {
            panic!("expected SessionTranscript");
        };
        assert!(transcript.text.contains("red line"));
        assert!(transcript.text.contains("second line"));
        assert!(!transcript.text.contains('\x1b'));
        assert!(!transcript.text.contains("31m"));
        // Trailing blank rows are dropped rather than spending the budget.
        assert!(!transcript.text.ends_with('\n'));
        backend.set_exited(terminal_core::ExitStatus::default());
    }

    /// An unclamped wire `u32` asked the engine to materialise the whole
    /// scrollback under the core lock. The budget bounds what is built.
    #[test]
    fn a_transcript_clamps_its_budget_and_keeps_the_newest_lines() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session = only_session(&daemon);
        let terminal_id = session.terminal_id.expect("terminal");

        for n in 0..40 {
            daemon.pump_terminal(terminal_id, format!("line {n}\r\n").as_bytes(), false);
        }

        let Response::SessionTranscript(transcript) = daemon
            .get_session_transcript(session.id, Some(u32::MAX), Some(40))
            .expect("transcript")
        else {
            panic!("expected SessionTranscript");
        };
        assert!(
            transcript.truncated,
            "a 40-byte budget cannot hold 40 lines"
        );
        assert!(transcript.text.len() <= 40);
        // The tail is what matters: the newest line has to survive the cut.
        assert!(transcript.text.contains("line 39"));
        assert!(!transcript.text.contains("line 0\n"));
        backend.set_exited(terminal_core::ExitStatus::default());
    }

    #[test]
    fn an_agent_conversation_is_found_by_its_pid_and_outlives_the_registry_entry() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let store = tmp.path().join("claude-store");
        daemon.lock().env.set_for_test(
            PathBuf::from("/bin/sh"),
            vec![
                ("HOME".to_owned(), tmp.path().to_string_lossy().into_owned()),
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                (
                    "CLAUDE_CONFIG_DIR".to_owned(),
                    store.to_string_lossy().into_owned(),
                ),
            ],
        );
        let session = dispatch_agent(&daemon, tmp.path(), false);
        let read = |id| {
            let Response::SessionConversation(conversation) = daemon
                .get_session_conversation(id, None, None)
                .expect("conversation")
            else {
                panic!("expected SessionConversation");
            };
            conversation
        };
        assert!(!read(session.id).available, "nothing is registered yet");

        let slug: String = tmp
            .path()
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let transcript = store.join("projects").join(slug).join("run-1.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"hello"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Hi."}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        let registry = store
            .join("sessions")
            .join(format!("{}.json", test_support::DEFAULT_FAKE_PID));
        std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
        std::fs::write(
            &registry,
            format!(
                r#"{{"pid":{},"sessionId":"run-1"}}"#,
                test_support::DEFAULT_FAKE_PID
            ),
        )
        .unwrap();

        let conversation = read(session.id);
        assert!(conversation.available);
        assert_eq!(
            conversation
                .turns
                .iter()
                .map(|turn| (turn.role, turn.text.as_str()))
                .collect::<Vec<_>>(),
            [
                (domain::TurnRole::User, "hello"),
                (domain::TurnRole::Agent, "Hi.")
            ]
        );

        // Claude removes its entry when the process exits.
        std::fs::remove_file(&registry).unwrap();
        assert_eq!(read(session.id).turns.len(), 2);
        backend.set_exited(terminal_core::ExitStatus::default());
    }

    #[test]
    fn a_shell_has_no_conversation_and_an_unknown_session_is_not_found() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session = only_session(&daemon);
        let Response::SessionConversation(conversation) = daemon
            .get_session_conversation(session.id, None, None)
            .expect("conversation")
        else {
            panic!("expected SessionConversation");
        };
        assert_eq!(
            conversation,
            domain::SessionConversation::unavailable(session.id)
        );
        assert_eq!(
            daemon
                .get_session_conversation(SessionId::new(), None, None)
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        backend.set_exited(terminal_core::ExitStatus::default());
    }

    #[test]
    fn a_branch_compare_diffs_the_working_tree_from_the_merge_base() {
        let (daemon, tmp, _backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create repo");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .is_ok_and(|status| status.success());
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\n").expect("write");
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "init"]);
        git(&["checkout", "-b", "feature"]);
        std::fs::write(repo.join("b.txt"), "new\n").expect("write");
        git(&["add", "b.txt"]);
        git(&["commit", "-m", "add b"]);
        // Work that landed on the base after the branch left it must not read
        // as a removal on the branch.
        git(&["checkout", "main"]);
        std::fs::write(repo.join("c.txt"), "later\n").expect("write");
        git(&["add", "c.txt"]);
        git(&["commit", "-m", "add c"]);
        git(&["checkout", "feature"]);
        std::fs::write(repo.join("a.txt"), "dirty\n").expect("write");
        std::fs::write(repo.join("d.txt"), "untracked\n").expect("write");
        let workspace = seeded_workspace(&daemon, &repo);

        let Response::BranchCompare(compare) = daemon
            .get_branch_compare(workspace, None, None)
            .expect("compare")
        else {
            panic!("expected BranchCompare");
        };
        assert_eq!(compare.base_ref.as_deref(), Some("main"));
        assert_eq!(compare.commit_count, 1);
        let mut paths: Vec<&str> = compare.diff.files.iter().map(|f| f.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["a.txt", "b.txt", "d.txt"]);

        assert!(daemon
            .get_branch_compare(workspace, Some("--output=x".into()), None)
            .is_err());
    }

    /// A push can fail after the commit. The next attempt has a clean tree and
    /// must still succeed so the push can run.
    #[test]
    fn a_pull_request_commit_retries_when_the_tree_is_already_clean() {
        let repo = tempfile::tempdir().expect("tmp");
        let repo = repo.path();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .status()
                .is_ok_and(|status| status.success());
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\n").expect("write");
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "init"]);

        let plan = domain::CommitPlan {
            branch: Some("feature".into()),
            message: "Add the change".into(),
        };
        let clean = commit_for_pull_request(repo, &plan);
        assert!(
            clean.is_err(),
            "a clean default branch has nothing to commit"
        );
        assert_eq!(
            git_service::current_branch(repo).ok().flatten().as_deref(),
            Some("main")
        );

        std::fs::write(repo.join("b.txt"), "two\n").expect("write");
        commit_for_pull_request(repo, &plan).expect("commit on a new branch");
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo)
            .output()
            .expect("rev-parse");
        let head = String::from_utf8(head.stdout).expect("utf8");
        commit_for_pull_request(repo, &plan).expect("retry after the commit landed");
        let again = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo)
            .output()
            .expect("rev-parse");
        assert_eq!(head, String::from_utf8(again.stdout).expect("utf8"));
        assert_eq!(
            git_service::current_branch(repo).ok().flatten().as_deref(),
            Some("feature")
        );
    }

    /// A session records the commit it started from, and its own commits then
    /// count as its changes — which is the point of the baseline, and what a
    /// plain working-tree read cannot see.
    #[test]
    fn a_session_records_its_baseline_and_its_own_commits_count() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        // A subdirectory, so the attention assets beside the worktrees root are
        // not untracked files in this repo.
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("create repo");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .is_ok_and(|status| status.success());
            assert!(ok, "git {args:?}");
        };
        git(&["init"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "one\n").expect("write");
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "init"]);

        let workspace = seeded_workspace(&daemon, &repo);
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create session");
        let session = only_session(&daemon);
        let base = session.base_commit.clone().expect("a baseline");

        // What this "session" did: one commit, and then one dirty file.
        std::fs::write(repo.join("a.txt"), "two\n").expect("write");
        git(&["commit", "-am", "change a"]);
        std::fs::write(repo.join("b.txt"), "new\n").expect("write");

        let Response::SessionChanges(changes) =
            daemon.get_session_changes(session.id).expect("changes")
        else {
            panic!("expected SessionChanges");
        };
        assert_eq!(changes.origin, domain::BaseOrigin::Recorded);
        assert_eq!(changes.summary.base.as_deref(), Some(&base[..7]));
        assert_eq!(changes.summary.commit_count, 1);
        assert_eq!(changes.sharing_sessions, 0);
        let mut paths: Vec<&str> = changes
            .summary
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        paths.sort_unstable();
        // `a.txt` is clean on disk; only the baseline makes it visible.
        assert_eq!(paths, ["a.txt", "b.txt"]);

        backend.set_exited(terminal_core::ExitStatus::default());
    }

    /// A baseline git cannot resolve any more — a rebase, an amend — falls back
    /// to `HEAD` and says which base it used. A silent fallback would show a
    /// much smaller diff as if it were the whole session.
    #[test]
    fn an_unreachable_baseline_falls_back_to_head_and_says_so() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (base, origin) = resolve_base(dir.path(), Some("0".repeat(40).as_str()));
        assert_eq!(base, None);
        assert_eq!(origin, domain::BaseOrigin::Unreachable);

        let (base, origin) = resolve_base(dir.path(), None);
        assert_eq!(base, None);
        assert_eq!(origin, domain::BaseOrigin::Missing);
    }

    #[test]
    fn a_poisoned_core_lock_is_recovered_instead_of_killing_the_daemon() {
        let (daemon, _tmp) = test_daemon();

        // Poison the lock the way a panicking handler would.
        let poisoner = Arc::clone(&daemon);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock();
            panic!("handler panic");
        })
        .join();
        assert!(daemon.inner.is_poisoned());

        // Every later request used to panic here too, for every client.
        let Response::Snapshot { sessions, .. } = daemon.snapshot(true) else {
            panic!("expected a snapshot");
        };
        assert!(sessions.is_empty());
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn graph_placement_rejects_an_unknown_parent() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);

        let inner = daemon.lock();
        let err = Daemon::graph_placement(&inner, Some(SessionId::new()), workspace)
            .expect_err("an unknown parent must be rejected");
        assert_eq!(err.code, ErrorCode::NotFound);
    }

    #[test]
    fn graph_placement_rejects_a_parent_in_another_project() {
        let (daemon, _tmp) = test_daemon();
        let project_a = add_project_row(&daemon, "a", None);
        let project_b = add_project_row(&daemon, "b", None);
        let ws_a = add_workspace_row(&daemon, project_a, false);
        let ws_b = add_workspace_row(&daemon, project_b, false);
        let parent = add_session_row(&daemon, ws_a, None, SessionState::Running);

        let inner = daemon.lock();
        let err = Daemon::graph_placement(&inner, Some(parent), ws_b)
            .expect_err("crossing projects must be rejected");
        assert_eq!(err.code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn graph_placement_allows_another_workspace_of_the_same_project() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let ws_main = add_workspace_row(&daemon, project, false);
        let ws_worktree = add_workspace_row(&daemon, project, true);
        let parent = add_session_row(&daemon, ws_main, None, SessionState::Running);

        let inner = daemon.lock();
        let (parent_id, root_id) = Daemon::graph_placement(&inner, Some(parent), ws_worktree)
            .expect("a child may live in another workspace of the same project");
        assert_eq!(parent_id, Some(parent));
        assert_eq!(root_id, Some(parent));
    }

    #[test]
    fn graph_placement_rejects_a_chain_deeper_than_the_limit() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);

        // A chain of exactly MAX_GRAPH_DEPTH sessions: root is depth 1.
        let mut chain = Vec::new();
        let mut parent = None;
        for _ in 0..MAX_GRAPH_DEPTH {
            let id = add_session_row(&daemon, workspace, parent, SessionState::Running);
            chain.push(id);
            parent = Some(id);
        }

        let inner = daemon.lock();
        // A child of the second-to-last node still fits (depth 8).
        assert!(Daemon::graph_placement(&inner, Some(chain[chain.len() - 2]), workspace).is_ok());
        // A child of the deepest node would be depth 9.
        let err = Daemon::graph_placement(&inner, Some(chain[chain.len() - 1]), workspace)
            .expect_err("depth > MAX_GRAPH_DEPTH must be rejected");
        assert_eq!(err.code, ErrorCode::InvalidRequest);
    }

    /// `NewManagedWorktree` is implemented in the daemon (create
    /// worktree + session in a single operation)" — the UI may or may not
    /// expose it, the daemon must honour it. It used to be rejected outright.
    #[test]
    fn a_child_session_can_be_given_a_brand_new_managed_worktree() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, _tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let main_ws = {
            let inner = daemon.lock();
            inner
                .workspaces
                .values()
                .find(|w| w.kind == WorkspaceKind::Main)
                .expect("the Main workspace")
                .id
        };
        daemon
            .create_session(
                main_ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("parent session");
        let parent = only_session(&daemon);

        daemon
            .create_child_session(
                parent.id,
                SessionKind::Shell,
                None,
                None,
                SessionRole::Executor,
                ChildWorkspacePolicy::NewManagedWorktree {
                    branch_hint: Some("feature/child".to_string()),
                    base: None,
                },
                None,
            )
            .expect("child session in a new managed worktree");

        let inner = daemon.lock();
        let child = inner
            .sessions
            .values()
            .find(|s| s.id != parent.id)
            .expect("the child session")
            .clone();
        assert_eq!(child.parent_session_id, Some(parent.id));
        assert_eq!(child.root_session_id, parent.id, "lineage kept (ADR-010)");
        assert_ne!(
            child.workspace_id, main_ws,
            "the child runs in the new worktree, not the parent's workspace"
        );

        let ws = &inner.workspaces[&child.workspace_id];
        assert_eq!(ws.kind, WorkspaceKind::GitWorktree);
        assert!(ws.managed_by_app, "created by Forge");
        assert_eq!(ws.branch.as_deref(), Some("feature/child"));
        assert!(ws.path.join(".git").exists(), "the worktree is on disk");
        assert_eq!(
            inner.workspaces[&main_ws].project_id, ws.project_id,
            "a child may change workspace but never project (ADR-010)"
        );
    }

    /// With no `branch_hint` the daemon still has to produce a valid, unique
    /// branch rather than fail.
    #[test]
    fn a_new_managed_worktree_child_without_a_branch_hint_gets_a_generated_one() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, _tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let main_ws = {
            let inner = daemon.lock();
            inner
                .workspaces
                .values()
                .find(|w| w.kind == WorkspaceKind::Main)
                .expect("the Main workspace")
                .id
        };
        daemon
            .create_session(
                main_ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("parent session");
        let parent = only_session(&daemon);

        for _ in 0..2 {
            daemon
                .create_child_session(
                    parent.id,
                    SessionKind::Shell,
                    None,
                    None,
                    SessionRole::Executor,
                    ChildWorkspacePolicy::NewManagedWorktree {
                        branch_hint: None,
                        base: None,
                    },
                    None,
                )
                .expect("child session with a generated branch");
        }

        let inner = daemon.lock();
        let worktrees: Vec<&Workspace> = inner
            .workspaces
            .values()
            .filter(|w| w.kind == WorkspaceKind::GitWorktree)
            .collect();
        assert_eq!(worktrees.len(), 2, "two distinct worktrees were created");
        assert_ne!(
            worktrees[0].branch, worktrees[1].branch,
            "generated branches must not collide"
        );
        for ws in worktrees {
            assert!(ws.path.join(".git").exists());
        }
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn closing_a_root_reparents_children_and_fixes_the_whole_subtree() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let root = add_session_row(&daemon, workspace, None, SessionState::Orphaned);
        let child_a = add_session_row(&daemon, workspace, Some(root), SessionState::Orphaned);
        let child_b = add_session_row(&daemon, workspace, Some(root), SessionState::Orphaned);
        let grandchild = add_session_row(&daemon, workspace, Some(child_a), SessionState::Orphaned);

        daemon.close_session(root).expect("close the root");

        let inner = daemon.lock();
        assert!(!inner.sessions.contains_key(&root));

        // Both children become roots (there is no grandparent).
        for child in [child_a, child_b] {
            let s = &inner.sessions[&child];
            assert_eq!(s.parent_session_id, None, "child re-parented to no one");
            assert_eq!(s.root_session_id, child, "child becomes its own root");
        }

        // Regression: the grandchild used to keep the *deleted* root's id, both
        // in memory and in SQLite (a dangling reference).
        let g = &inner.sessions[&grandchild];
        assert_eq!(g.parent_session_id, Some(child_a));
        assert_eq!(g.root_session_id, child_a);
        let persisted = inner
            .db
            .sessions()
            .get(grandchild)
            .expect("query")
            .expect("the grandchild row");
        assert_eq!(persisted.root_session_id, child_a);
    }

    #[test]
    fn closing_a_middle_session_reparents_to_the_grandparent() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let root = add_session_row(&daemon, workspace, None, SessionState::Orphaned);
        let middle = add_session_row(&daemon, workspace, Some(root), SessionState::Orphaned);
        let child = add_session_row(&daemon, workspace, Some(middle), SessionState::Orphaned);
        let grandchild = add_session_row(&daemon, workspace, Some(child), SessionState::Orphaned);

        daemon.close_session(middle).expect("close the middle node");

        let inner = daemon.lock();
        assert_eq!(inner.sessions[&child].parent_session_id, Some(root));
        assert_eq!(inner.sessions[&child].root_session_id, root);
        assert_eq!(inner.sessions[&grandchild].root_session_id, root);
    }

    #[test]
    fn closing_an_active_session_is_rejected() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let session = add_session_row(&daemon, workspace, None, SessionState::Running);

        let err = daemon
            .close_session(session)
            .expect_err("Running sessions must be killed first");
        assert_eq!(err.code, ErrorCode::PreconditionFailed);
        assert!(daemon.lock().sessions.contains_key(&session));
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn invalid_state_transitions_are_rejected_and_change_nothing() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let failed = SessionState::Failed {
            reason: "binary missing".to_string(),
        };
        let session = add_session_row(&daemon, workspace, None, failed.clone());

        let mut inner = daemon.lock();
        // The real race: the PTY loop reports EOF for a session whose spawn
        // already failed. It must stay `Failed`, not become `Exited`.
        assert!(Daemon::set_session_state(
            &mut inner,
            session,
            SessionState::Exited {
                code: Some(0),
                signal: None,
            },
            None,
        )
        .is_none());
        assert_eq!(inner.sessions[&session].state, failed);
        let persisted = inner
            .db
            .sessions()
            .get(session)
            .expect("query")
            .expect("the session row");
        // Persistence stores the discriminant, not the `Failed` reason.
        assert!(matches!(persisted.state, SessionState::Failed { .. }));

        // Running is not reachable from Failed either; only a restart is.
        assert!(
            Daemon::set_session_state(&mut inner, session, SessionState::Running, None).is_none()
        );
        let restarted =
            Daemon::set_session_state(&mut inner, session, SessionState::Starting, None)
                .expect("Failed → Starting is the RestartSession transition");
        assert_eq!(restarted.state, SessionState::Starting);
        assert!(restarted.ended_at.is_none());
    }

    #[test]
    fn a_valid_transition_persists_state_and_ended_at() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let session = add_session_row(&daemon, workspace, None, SessionState::Starting);
        let terminal_id = TerminalId::new();

        let mut inner = daemon.lock();
        let running = Daemon::set_session_state(
            &mut inner,
            session,
            SessionState::Running,
            Some(terminal_id),
        )
        .expect("Starting → Running");
        assert_eq!(running.terminal_id, Some(terminal_id));
        assert!(running.ended_at.is_none());

        let exited = Daemon::set_session_state(
            &mut inner,
            session,
            SessionState::Exited {
                code: Some(3),
                signal: None,
            },
            None,
        )
        .expect("Running → Exited");
        assert!(exited.terminal_id.is_none());
        assert!(exited.ended_at.is_some(), "terminal states stamp ended_at");
        let persisted = inner
            .db
            .sessions()
            .get(session)
            .expect("query")
            .expect("the session row");
        assert_eq!(
            persisted.state,
            SessionState::Exited {
                code: Some(3),
                signal: None
            }
        );
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn keep_everything_is_rejected_while_a_session_is_active() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let _session = add_session_row(&daemon, workspace, None, SessionState::Running);

        let err = daemon
            .remove_project(project, RemoveProjectPolicy::KeepEverything)
            .expect_err("KeepEverything must refuse running sessions");
        assert_eq!(err.code, ErrorCode::PreconditionFailed);
        assert!(daemon.lock().projects.contains_key(&project));
    }

    #[test]
    fn keep_everything_removes_the_project_when_nothing_is_active() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, false);
        let session = add_session_row(&daemon, workspace, None, SessionState::Orphaned);

        daemon
            .remove_project(project, RemoveProjectPolicy::KeepEverything)
            .expect("no active session, nothing to refuse");

        let inner = daemon.lock();
        assert!(inner.projects.is_empty());
        assert!(inner.workspaces.is_empty());
        assert!(inner.sessions.is_empty());
        assert!(inner.db.sessions().get(session).expect("query").is_none());
    }

    #[test]
    fn removing_a_project_releases_only_its_session_and_status_caches() {
        let (daemon, _tmp) = test_daemon();
        let removed_project = add_project_row(&daemon, "removed", None);
        let kept_project = add_project_row(&daemon, "kept", None);
        let removed_workspace = add_workspace_row(&daemon, removed_project, false);
        let kept_workspace = add_workspace_row(&daemon, kept_project, false);
        let removed_session =
            add_session_row(&daemon, removed_workspace, None, SessionState::Orphaned);
        let kept_session = add_session_row(&daemon, kept_workspace, None, SessionState::Orphaned);
        {
            let mut inner = daemon.lock();
            for session in [removed_session, kept_session] {
                inner.idle_warned.insert(session);
                inner
                    .resumed_from
                    .insert(session, "provider-session".into());
                inner.read_only.insert(session);
            }
            for workspace in [removed_workspace, kept_workspace] {
                inner.status_checks.insert(workspace, Instant::now());
            }
        }

        daemon
            .remove_project(removed_project, RemoveProjectPolicy::KeepEverything)
            .unwrap();

        let inner = daemon.lock();
        assert_eq!(inner.idle_warned, HashSet::from([kept_session]));
        assert_eq!(inner.read_only, HashSet::from([kept_session]));
        assert_eq!(
            inner.resumed_from,
            HashMap::from([(kept_session, "provider-session".into())])
        );
        assert_eq!(inner.status_checks.len(), 1);
        assert!(inner.status_checks.contains_key(&kept_workspace));
        assert!(inner.sessions.contains_key(&kept_session));
        assert!(!inner.sessions.contains_key(&removed_session));
    }

    #[test]
    fn kill_sessions_policies_remove_the_project_with_live_sessions() {
        // The sessions have no terminal, so `kill_session` is a no-op and the
        // policy branch is exercised without spawning a PTY.
        for policy in [
            RemoveProjectPolicy::KillSessionsKeepWorktrees,
            RemoveProjectPolicy::KillSessionsRemoveManagedWorktrees,
        ] {
            let (daemon, _tmp) = test_daemon();
            let project = add_project_row(&daemon, "a", None);
            let workspace = add_workspace_row(&daemon, project, true);
            let _session = add_session_row(&daemon, workspace, None, SessionState::Running);

            daemon
                .remove_project(project, policy)
                .expect("kill policies do not refuse running sessions");

            let inner = daemon.lock();
            assert!(inner.projects.is_empty(), "{policy:?} removed the project");
            assert!(inner.sessions.is_empty());
        }
    }

    // ---------------------------------------------------------------
    // git status throttle (ADR-008)
    // ---------------------------------------------------------------

    #[test]
    fn git_status_runs_at_most_once_every_two_seconds_per_workspace() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let ws_a = add_workspace_row(&daemon, project, false);
        let ws_b = add_workspace_row(&daemon, project, false);
        let t0 = Instant::now();

        let mut inner = daemon.lock();
        assert!(Daemon::status_check_due(&mut inner, ws_a, t0), "first run");
        assert!(
            !Daemon::status_check_due(&mut inner, ws_a, t0 + Duration::from_millis(1_999)),
            "inside the window the cached status is served"
        );
        // The budget is per workspace, not global.
        assert!(Daemon::status_check_due(&mut inner, ws_b, t0));
        assert!(
            Daemon::status_check_due(&mut inner, ws_a, t0 + GIT_STATUS_THROTTLE),
            "the window has elapsed"
        );
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn a_project_group_contains_projects_and_appears_in_the_snapshot() {
        let (daemon, tmp) = test_daemon();
        let project_root = tmp.path().join("product-x-api");
        std::fs::create_dir_all(&project_root).expect("mkdir");

        daemon
            .create_project_group("  Product X  ")
            .expect("create project group");
        let group_id = daemon
            .lock()
            .project_groups
            .values()
            .next()
            .expect("created group")
            .id;
        daemon
            .add_project_to_group(&project_root, group_id)
            .expect("add grouped project");

        let Response::Snapshot {
            project_groups,
            projects,
            ..
        } = daemon.snapshot(true)
        else {
            panic!("expected snapshot");
        };
        assert_eq!(project_groups.len(), 1);
        assert_eq!(project_groups[0].name, "Product X");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project_group_id, Some(group_id));

        let inner = daemon.lock();
        assert_eq!(
            inner
                .db
                .projects()
                .get(projects[0].id)
                .expect("read project")
                .expect("persisted project")
                .project_group_id,
            Some(group_id)
        );
    }

    #[test]
    fn project_group_metadata_changes_never_require_the_project_folder() {
        let (daemon, _tmp) = test_daemon();
        daemon
            .create_project_group("Product X")
            .expect("create first group");
        daemon
            .create_project_group("Platform")
            .expect("create second group");
        let (product_x, platform) = {
            let inner = daemon.lock();
            let id = |name: &str| {
                inner
                    .project_groups
                    .values()
                    .find(|group| group.name == name)
                    .expect("group")
                    .id
            };
            (id("Product X"), id("Platform"))
        };
        let project = add_project_row(&daemon, "missing-project", None);
        let missing_path = daemon.lock().projects[&project].root_path.clone();
        assert!(!missing_path.exists());
        let workspace = add_workspace_row(&daemon, project, false);
        let session = add_session_row(&daemon, workspace, None, SessionState::Orphaned);

        daemon
            .move_project(project, Some(product_x))
            .expect("metadata move works without a directory");
        daemon
            .rename_project_group(product_x, "Product X Local")
            .expect("metadata rename works without a directory");
        daemon
            .move_project(project, Some(platform))
            .expect("move between groups");
        daemon
            .remove_project_group(platform)
            .expect("delete only the organizational group");

        let inner = daemon.lock();
        assert!(!missing_path.exists(), "no directory was created or moved");
        assert_eq!(inner.projects[&project].project_group_id, None);
        assert!(inner.workspaces.contains_key(&workspace));
        assert!(inner.sessions.contains_key(&session));
        assert_eq!(inner.project_groups[&product_x].name, "Product X Local");
        assert!(!inner.project_groups.contains_key(&platform));
        assert_eq!(
            inner
                .db
                .projects()
                .get(project)
                .expect("read project")
                .expect("project remains")
                .project_group_id,
            None
        );
    }

    /// The icon is metadata like the name: it survives in the row, reaches
    /// every client as an update, and an empty box asks for the initials back.
    #[test]
    fn a_project_icon_is_stored_and_cleared() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "iconed", None);

        daemon
            .set_project_icon(project, Some(" 🦀 "))
            .expect("set an icon");
        assert_eq!(
            daemon.lock().projects[&project].icon.as_deref(),
            Some("🦀"),
            "the stored icon is trimmed, not the raw keystrokes"
        );
        assert_eq!(
            daemon
                .lock()
                .db
                .projects()
                .get(project)
                .expect("read project")
                .expect("project row")
                .icon
                .as_deref(),
            Some("🦀"),
            "an icon that only lives in memory is lost on restart"
        );

        daemon
            .set_project_icon(project, Some("   "))
            .expect("an emptied box clears the icon");
        assert_eq!(daemon.lock().projects[&project].icon, None);

        daemon
            .set_project_icon(project, Some("🦀"))
            .expect("set it again");
        daemon.set_project_icon(project, None).expect("clear it");
        assert_eq!(daemon.lock().projects[&project].icon, None);
    }

    /// The daemon does not trust the client: a label is not a mark, and
    /// refusing is not the same as clearing.
    #[test]
    fn a_project_icon_that_is_not_a_mark_is_refused() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "iconed", None);
        daemon.set_project_icon(project, Some("🦀")).expect("set");

        let error = daemon
            .set_project_icon(project, Some("HP Backend"))
            .expect_err("a name is not an icon");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(
            daemon.lock().projects[&project].icon.as_deref(),
            Some("🦀"),
            "a refused pick must not clear the icon that was there"
        );
    }

    #[test]
    fn a_project_icon_image_must_be_an_image_in_its_checkout() {
        let (daemon, tmp) = test_daemon();
        let root = tmp.path().join("site");
        std::fs::create_dir_all(root.join("public")).expect("mkdir");
        std::fs::write(root.join("public/favicon.svg"), "<svg/>").expect("favicon");
        std::fs::write(tmp.path().join("outside.png"), "png").expect("outside");
        let project = add_project_row(&daemon, "site", Some(root));
        daemon.set_project_icon(project, Some("🦀")).expect("glyph");

        daemon
            .set_project_icon_image(project, Some(" public/favicon.svg "))
            .expect("the favicon");
        let stored = daemon
            .lock()
            .db
            .projects()
            .get(project)
            .expect("read project")
            .expect("project row");
        assert_eq!(stored.icon_image.as_deref(), Some("public/favicon.svg"));
        assert_eq!(stored.icon.as_deref(), Some("🦀"), "the glyph stays");

        for refused in ["public/missing.png", "../outside.png", ".env"] {
            let error = daemon
                .set_project_icon_image(project, Some(refused))
                .expect_err(refused);
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{refused}");
        }
        assert_eq!(
            daemon.lock().projects[&project].icon_image.as_deref(),
            Some("public/favicon.svg"),
            "a refused path keeps the picture that was there"
        );
        daemon.set_project_icon_image(project, None).expect("clear");
        assert_eq!(daemon.lock().projects[&project].icon_image, None);
    }

    #[test]
    fn setting_an_icon_on_an_unknown_project_is_rejected() {
        let (daemon, _tmp) = test_daemon();
        let error = daemon
            .set_project_icon(ProjectId::new(), Some("🦀"))
            .expect_err("unknown project must be rejected");
        assert_eq!(error.code, ErrorCode::NotFound);
    }

    #[test]
    fn adding_a_project_to_an_unknown_group_is_rejected() {
        let (daemon, tmp) = test_daemon();
        let project_root = tmp.path().join("orphan");
        std::fs::create_dir_all(&project_root).expect("mkdir");

        let error = daemon
            .add_project_to_group(&project_root, ProjectGroupId::new())
            .expect_err("unknown group must be rejected");
        assert_eq!(error.code, ErrorCode::NotFound);
        assert!(daemon.lock().projects.is_empty());
    }

    fn warning_containing(notices: &[DaemonEvent], needle: &str) -> bool {
        notices.iter().any(|e| {
            matches!(
                e,
                DaemonEvent::DaemonNotice {
                    level: NoticeLevel::Warning,
                    message,
                } if message.contains(needle)
            )
        })
    }

    #[test]
    fn a_nested_project_is_accepted_with_a_warning() {
        let (daemon, tmp) = test_daemon();
        let outer = tmp.path().join("outer");
        let nested = outer.join("nested");
        std::fs::create_dir_all(&nested).expect("mkdir");

        daemon.add_project(&outer).expect("outer project added");
        let _ = daemon.take_pending_notices();

        daemon
            .add_project(&nested)
            .expect("nesting is allowed, only warned about");
        let notices = daemon.take_pending_notices();
        assert!(warning_containing(&notices, "nested"), "{notices:?}");
        assert_eq!(daemon.lock().projects.len(), 2);
    }

    #[test]
    fn a_project_outside_the_home_is_accepted_with_a_warning() {
        let (daemon, tmp) = test_daemon();
        let root = tmp.path().join("outside");
        std::fs::create_dir_all(&root).expect("mkdir");
        let canonical = std::fs::canonicalize(&root).expect("canonicalize");
        // Only meaningful when the temp dir really sits outside $HOME.
        if home_dir().is_some_and(|home| canonical.starts_with(home)) {
            return;
        }

        daemon
            .add_project(&root)
            .expect("the path is accepted, not rejected");
        let notices = daemon.take_pending_notices();
        assert!(warning_containing(&notices, "outside"), "{notices:?}");
    }

    /// Step 4 removes a vanished worktree, so step 3 must not warn about it
    /// first: the user got a "keeping it in the model" toast per worktree they
    /// had already deleted, for rows that then disappeared anyway.
    #[test]
    fn startup_does_not_warn_about_a_vanished_worktree() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "gone", None);
        let id = WorkspaceId::new();
        {
            let mut inner = daemon.lock();
            let ws = Workspace {
                id,
                project_id: project,
                kind: WorkspaceKind::GitWorktree,
                path: PathBuf::from(format!("/nonexistent/forge/wt/{id}")),
                branch: Some("gone/by-hand".into()),
                display_name: None,
                managed_by_app: true,
                created_at: Timestamp::now(),
                status: WorkspaceStatus::default(),
            };
            inner
                .db
                .workspaces()
                .upsert(&ws)
                .expect("persist workspace");
            inner.workspaces.insert(id, ws);
        }

        daemon.validate_known_paths();

        let notices = daemon.take_pending_notices();
        assert_eq!(
            notices.len(),
            1,
            "only the project, never the worktree: {notices:?}"
        );
    }

    #[test]
    fn startup_warns_about_missing_paths_but_keeps_them() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "gone", None);
        let workspace = add_workspace_row(&daemon, project, false);

        daemon.validate_known_paths();

        let notices = daemon.take_pending_notices();
        assert!(warning_containing(&notices, "gone"), "{notices:?}");
        assert_eq!(notices.len(), 2, "one per missing project and workspace");
        // Startup reconciliation must preserve missing projects.
        let inner = daemon.lock();
        assert!(inner.projects.contains_key(&project));
        assert!(inner.workspaces.contains_key(&workspace));
    }

    #[test]
    fn notices_are_broadcast_once_a_client_is_connected() {
        let (daemon, _tmp) = test_daemon();
        let client_id = domain::ClientId::new();
        let rx = daemon.registry().register(client_id);

        daemon.notice(NoticeLevel::Warning, "live warning");

        assert!(
            daemon.take_pending_notices().is_empty(),
            "with a client attached the notice is not queued"
        );
        assert_eq!(rx.len(), 1);
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn rescan_picks_up_worktrees_added_and_removed_outside_the_app() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let _ = daemon.take_pending_notices();

        let (project, git_root) = {
            let inner = daemon.lock();
            let p = inner.projects.values().next().expect("the project");
            assert_eq!(inner.workspaces.len(), 1, "only Main so far");
            (p.id, p.git_root.clone().expect("a git project"))
        };

        // Someone adds a worktree from a plain terminal.
        let external = tmp.path().join("external");
        git_service::create(&git_root, &external, "feature/x", None).expect("git worktree add");

        daemon.rescan_worktrees();
        {
            let inner = daemon.lock();
            assert_eq!(inner.workspaces.len(), 2);
            let ws = inner
                .workspaces
                .values()
                .find(|w| w.kind == WorkspaceKind::GitWorktree)
                .expect("the rescanned worktree");
            assert!(!ws.managed_by_app, "found on disk, not created by Forge");
            assert_eq!(ws.branch.as_deref(), Some("feature/x"));
            assert_eq!(
                inner
                    .db
                    .workspaces()
                    .list_by_project(project)
                    .expect("query")
                    .len(),
                2,
                "the new workspace is persisted"
            );
        }

        // ...and removes it the same way.
        git_service::remove(&git_root, &external, git_service::Force::Yes)
            .expect("git worktree remove");

        daemon.rescan_worktrees();
        let inner = daemon.lock();
        assert_eq!(
            inner.workspaces.len(),
            1,
            "the vanished worktree is dropped"
        );
        assert_eq!(
            inner
                .db
                .workspaces()
                .list_by_project(project)
                .expect("query")
                .len(),
            1
        );
    }

    #[test]
    fn forget_an_adopted_worktree_and_the_next_rescan_does_not_readopt_it() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let (project, git_root) = {
            let inner = daemon.lock();
            let p = inner.projects.values().next().expect("the project");
            (p.id, p.git_root.clone().expect("a git project"))
        };

        let external = tmp.path().join("external");
        git_service::create(&git_root, &external, "feature/x", None).expect("git worktree add");
        daemon.rescan_worktrees();
        let workspace_id = {
            let inner = daemon.lock();
            inner
                .workspaces
                .values()
                .find(|w| w.kind == WorkspaceKind::GitWorktree)
                .expect("the adopted worktree")
                .id
        };

        // Unmanaged: forgetting drops the row and never touches the directory.
        daemon
            .remove_worktree(workspace_id, false)
            .expect("forget the worktree");
        assert!(external.exists(), "an unmanaged directory is never removed");

        // Re-adoption is exactly the bug: the rescan used to find it again.
        daemon.rescan_worktrees();
        let inner = daemon.lock();
        assert_eq!(
            inner.workspaces.len(),
            1,
            "the forgotten worktree stays gone"
        );
        assert_eq!(
            inner
                .db
                .workspaces()
                .list_by_project(project)
                .expect("query")
                .len(),
            1
        );
        let stored = inner.db.ignores().list_all().expect("query");
        assert_eq!(stored.len(), 1, "the tombstone is persisted: {stored:?}");
        assert_eq!(stored[0].scope, IgnoreScope::Exact);
        assert_eq!(stored[0].path, canonical_or_self(&external));
    }

    #[test]
    fn a_worktree_directory_deleted_by_hand_is_dropped_by_the_next_rescan() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let (project, git_root) = {
            let inner = daemon.lock();
            let p = inner.projects.values().next().expect("the project");
            (p.id, p.git_root.clone().expect("a git project"))
        };

        let external = tmp.path().join("external");
        git_service::create(&git_root, &external, "feature/x", None).expect("git worktree add");
        daemon.rescan_worktrees();
        assert_eq!(daemon.lock().workspaces.len(), 2);

        // `rm -rf`: git still lists the entry as `prunable`, which is why the
        // old "not listed && not on disk" rule never fired.
        std::fs::remove_dir_all(&external).expect("delete the worktree by hand");
        daemon.rescan_worktrees();

        let inner = daemon.lock();
        assert_eq!(
            inner.workspaces.len(),
            1,
            "the hand-deleted worktree is gone"
        );
        assert_eq!(
            inner
                .db
                .workspaces()
                .list_by_project(project)
                .expect("query")
                .len(),
            1
        );
        assert!(inner
            .worktree_ignores
            .get(&project)
            .is_none_or(Vec::is_empty));
    }

    #[test]
    fn a_managed_removal_leaves_a_tombstone_the_next_rescan_collects() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, _tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let project = {
            daemon
                .lock()
                .projects
                .values()
                .next()
                .expect("the project")
                .id
        };

        daemon
            .create_worktree(project, "feature/y", None, None)
            .expect("create a managed worktree");
        let workspace_id = {
            let inner = daemon.lock();
            inner
                .workspaces
                .values()
                .find(|w| w.project_id == project && w.managed_by_app)
                .expect("the managed worktree")
                .id
        };
        daemon
            .remove_worktree(workspace_id, true)
            .expect("remove the managed worktree");
        {
            let inner = daemon.lock();
            assert_eq!(
                inner.worktree_ignores.get(&project).map(Vec::len),
                Some(1),
                "row and tombstone fall together"
            );
        }

        // The directory and the git entry are really gone, so the tombstone has
        // done its job and must not block a future worktree at that path.
        daemon.rescan_worktrees();
        let inner = daemon.lock();
        assert!(
            inner
                .worktree_ignores
                .get(&project)
                .is_none_or(Vec::is_empty),
            "the rescan collected the tombstone"
        );
        assert!(inner.db.ignores().list_all().expect("query").is_empty());
    }

    #[test]
    fn creating_a_managed_worktree_clears_a_stale_tombstone_and_reuses_the_path() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, _tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let project = {
            daemon
                .lock()
                .projects
                .values()
                .next()
                .expect("the project")
                .id
        };

        let first = daemon
            .create_managed_worktree(project, "feature/z", None, None)
            .expect("create a managed worktree");
        daemon
            .remove_worktree(first.id, true)
            .expect("remove the managed worktree");
        {
            let inner = daemon.lock();
            assert_eq!(inner.worktree_ignores.get(&project).map(Vec::len), Some(1));
        }

        // No rescan happened in between: the tombstone is still there and the
        // new worktree lands on the same slug.
        let second = daemon
            .create_managed_worktree(project, "feature/z", None, None)
            .expect("recreate the worktree");
        assert_eq!(second.path, first.path);
        let inner = daemon.lock();
        assert!(
            inner
                .worktree_ignores
                .get(&project)
                .is_none_or(Vec::is_empty),
            "the created worktree is visible, not hidden by its own tombstone"
        );
        assert!(
            inner
                .workspaces
                .values()
                .any(|w| w.id == second.id && w.managed_by_app),
            "the recreated worktree is in the model"
        );
    }

    #[test]
    fn ignoring_a_folder_drops_the_rows_under_it_and_blocks_readoption() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let (project, git_root) = {
            let inner = daemon.lock();
            let p = inner.projects.values().next().expect("the project");
            (p.id, p.git_root.clone().expect("a git project"))
        };

        let folder = tmp.path().join("agent-wts");
        std::fs::create_dir_all(&folder).expect("mkdir");
        git_service::create(&git_root, &folder.join("one"), "agent/one", None)
            .expect("git worktree add");
        git_service::create(&git_root, &folder.join("two"), "agent/two", None)
            .expect("git worktree add");
        daemon.rescan_worktrees();
        assert_eq!(daemon.lock().workspaces.len(), 3, "Main plus two adopted");

        let rule = WorktreeIgnore {
            project_id: project,
            path: std::fs::canonicalize(&folder).expect("canonicalize"),
            scope: IgnoreScope::Subtree,
            created_at: Timestamp::now(),
        };
        daemon
            .set_worktree_ignores(project, vec![rule.clone()])
            .expect("set the rules");

        {
            let inner = daemon.lock();
            assert_eq!(
                inner.workspaces.len(),
                1,
                "the rows under the folder are dropped retroactively"
            );
            let stored = inner.worktree_ignores.get(&project).expect("the rule");
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].path, rule.path);
            assert_eq!(stored[0].scope, IgnoreScope::Subtree);
        }
        daemon.rescan_worktrees();
        assert_eq!(
            daemon.lock().workspaces.len(),
            1,
            "and they are not re-adopted"
        );
        match daemon.list_worktree_ignores(project).expect("list") {
            Response::WorktreeIgnores(rules) => assert_eq!(rules.len(), 1),
            other => panic!("expected WorktreeIgnores, got {other:?}"),
        }
    }

    #[test]
    fn a_worktree_ignore_rule_cannot_hide_the_project_root() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let (daemon, _tmp) = test_daemon();
        daemon.add_project(repo.path()).expect("add a git project");
        let (project, git_root) = {
            let inner = daemon.lock();
            let p = inner.projects.values().next().expect("the project");
            (p.id, p.git_root.clone().expect("a git project"))
        };

        let rule = WorktreeIgnore {
            project_id: project,
            path: git_root,
            scope: IgnoreScope::Subtree,
            created_at: Timestamp::now(),
        };
        let error = daemon
            .set_worktree_ignores(project, vec![rule])
            .expect_err("the project's own checkout cannot be ignored");
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
    }

    #[test]
    fn the_config_ignore_list_keeps_a_folder_out_of_a_new_project() {
        let Ok(repo) = test_support::temp_repo::init_repo() else {
            return; // Requires an installed git.
        };
        let mut config = Config::default();
        config.worktrees.ignore = vec!["agent-wts".to_owned()];
        let (daemon, _tmp, _backend) = test_daemon_with_config(FakePtyBackend::empty(), config);

        let folder = repo.path().join("agent-wts");
        std::fs::create_dir_all(&folder).expect("mkdir");
        git_service::create(repo.path(), &folder.join("one"), "cfg/one", None)
            .expect("git worktree add");

        daemon.add_project(repo.path()).expect("add a git project");
        let inner = daemon.lock();
        assert_eq!(
            inner.workspaces.len(),
            1,
            "the worktree under the configured folder is not adopted: {:?}",
            inner
                .workspaces
                .values()
                .map(|w| &w.path)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn factory_reset_clears_the_model_database_and_client_replica() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "reset", None);
        let workspace = add_workspace_row(&daemon, project, false);
        add_session_row(&daemon, workspace, None, SessionState::Orphaned);
        daemon
            .create_project_group("Reset group")
            .expect("create group");
        daemon
            .set_app_state("ui.theme_base", "light")
            .expect("set app state");
        let client = ClientId::new();
        let events = daemon.registry.register(client);

        assert_eq!(
            daemon
                .handle_request(Request::FactoryReset)
                .expect("factory reset"),
            Response::Ack
        );

        let Response::Snapshot {
            project_groups,
            projects,
            workspaces,
            sessions,
            agent_profiles,
            app_state,
            ..
        } = daemon.snapshot(true)
        else {
            panic!("expected snapshot");
        };
        assert!(project_groups.is_empty());
        assert!(projects.is_empty());
        assert!(workspaces.is_empty());
        assert!(sessions.is_empty());
        assert!(agent_profiles.is_empty());
        assert!(app_state.is_empty());
        assert!(matches!(
            events.try_recv(),
            Ok(DaemonMessage::Event(DaemonEvent::FactoryReset))
        ));

        let inner = daemon.lock();
        assert!(inner.db.projects().list().expect("projects").is_empty());
        assert!(inner.db.project_groups().list().expect("groups").is_empty());
        assert!(inner.db.app_state().list().expect("app state").is_empty());
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    #[test]
    fn unwatched_terminal_bell_is_delivered_without_a_delta_or_replay() {
        let (daemon, tmp, _backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .unwrap();
        let terminal_id = only_session(&daemon).terminal_id.unwrap();
        let client = ClientId::new();
        let rx = daemon.registry.register(client);
        daemon.pump_terminal_batch(terminal_id, b"\x07", false, false, true);
        assert!(matches!(
            rx.try_recv().unwrap(),
            DaemonMessage::Event(DaemonEvent::TerminalBell { terminal_id: id }) if id == terminal_id
        ));
        assert!(rx.try_recv().is_err());

        daemon.registry.subscribe(client, terminal_id);
        daemon.pump_terminal(terminal_id, b"watched", false);
        assert!(rx.try_iter().all(|message| !matches!(
            message,
            DaemonMessage::Event(DaemonEvent::TerminalBell { .. })
        )));
    }

    /// The wire sequence a client checks for gaps counts **emitted deltas**, not
    /// engine feeds. Bytes that arrive while nobody is attached still reach the
    /// grid, but they must not burn sequence numbers — the first watcher would
    /// then see its very first delta already past a hole and ask for a resync.
    #[test]
    fn emit_seq_counts_emitted_deltas_not_engine_feeds() {
        let (daemon, tmp, _backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create shell session");
        let terminal_id = only_session(&daemon)
            .terminal_id
            .expect("a running session has a terminal");

        let state = |d: &Daemon| {
            let inner = d.lock();
            let rt = inner.terminals.get(&terminal_id).expect("live terminal");
            (rt.emit_seq, rt.engine.seq())
        };

        // Nobody attached: the bytes land in the grid and nothing is emitted.
        for _ in 0..3 {
            assert!(
                !daemon.pump_terminal(terminal_id, b"unwatched\r\n", false),
                "no subscriber should be reported"
            );
        }
        let (emitted, fed) = state(&daemon);
        assert_eq!(emitted, 0, "an unwatched chunk emits nothing");
        assert_eq!(fed, 3, "but it is still fed to the authoritative engine");

        let client = ClientId::new();
        let rx = daemon.registry.register(client);
        daemon.registry.subscribe(client, terminal_id);

        for _ in 0..3 {
            assert!(daemon.pump_terminal(terminal_id, b"watched\r\n", false));
        }

        let seqs: Vec<u64> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|msg| match msg {
                DaemonMessage::Event(DaemonEvent::TerminalDelta { delta, .. }) => Some(delta.seq),
                _ => None,
            })
            .collect();
        assert_eq!(
            seqs,
            vec![1, 2, 3],
            "the first delta a client sees is seq 1, and they are consecutive"
        );

        let (emitted, fed) = state(&daemon);
        assert_eq!(emitted, 3);
        assert_eq!(
            fed, 6,
            "the engine seq counts every feed, the wire seq does not"
        );

        // DEC 2026 asks the terminal to hold a frame until ESU. The opening
        // mode change itself may publish, but the buffered body must neither
        // wake the client nor consume wire sequence numbers.
        daemon.pump_terminal(terminal_id, b"\x1b[?2026h", false);
        let opening = rx.try_recv().expect("the BSU mode change publishes");
        assert!(matches!(
            opening,
            DaemonMessage::Event(DaemonEvent::TerminalDelta { delta, .. }) if delta.seq == 4
        ));
        daemon.pump_terminal(terminal_id, b"one ", false);
        daemon.pump_terminal(terminal_id, b"frame", false);
        assert!(
            rx.try_recv().is_err(),
            "synchronized body chunks must stay invisible"
        );
        assert_eq!(state(&daemon), (4, 9));

        daemon.pump_terminal(terminal_id, b"\x1b[?2026l", false);
        let closing = rx.try_recv().expect("ESU publishes the complete frame");
        assert!(matches!(
            closing,
            DaemonMessage::Event(DaemonEvent::TerminalDelta { delta, .. }) if delta.seq == 5
        ));
        assert_eq!(state(&daemon), (5, 10));
    }

    /// An attach that lands between the subscriber check and the feed must not
    /// strand that paint: the bytes are in the grid, but nothing will ever wake
    /// the PTY thread to publish a delta for them.
    #[test]
    fn a_paint_racing_an_attach_is_published_not_stranded() {
        let (daemon, tmp, _backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let workspace = seeded_workspace(&daemon, tmp.path());
        daemon
            .create_session(
                workspace,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("create shell session");
        let terminal_id = only_session(&daemon)
            .terminal_id
            .expect("a running session has a terminal");
        let client = ClientId::new();
        let rx = daemon.registry.register(client);

        // Hold the core lock so the pump's subscriber check lands before the
        // subscription and its feed lands after it, which is the attach window.
        let guard = daemon.lock();
        let pump = {
            let daemon = Arc::clone(&daemon);
            std::thread::spawn(move || daemon.pump_terminal(terminal_id, b"first paint\r\n", false))
        };
        std::thread::sleep(Duration::from_millis(100));
        daemon.registry.subscribe(client, terminal_id);
        drop(guard);

        assert!(
            pump.join().expect("pump thread"),
            "a subscriber is watching"
        );
        let painted = std::iter::from_fn(|| rx.try_recv().ok()).any(|message| {
            matches!(
                message,
                DaemonMessage::Event(DaemonEvent::TerminalDelta { delta, .. })
                    if delta.changed_rows().any(|(_, row)| row_text(row).contains("first paint"))
            )
        });
        assert!(painted, "the first paint must reach the attaching client");
    }

    // ---------------------------------------------------------------
    // ---------------------------------------------------------------

    fn write_executable(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write fake editor");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        path
    }

    fn editor_daemon(
        tmp: &Path,
        backend: FakePtyBackend,
    ) -> (Arc<Daemon>, tempfile::TempDir, FakePtyBackend) {
        let editor = write_executable(tmp, "forge-editor");
        let mut config = Config::default();
        config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
        config.editor.executable = editor.to_string_lossy().into_owned();
        test_daemon_with_config(backend, config)
    }

    fn checkout_with_file(daemon: &Daemon, tmp: &Path, rel: &str, bytes: &[u8]) -> WorkspaceId {
        let root = tmp.join("repo");
        if let Some(parent) = Path::new(rel).parent() {
            std::fs::create_dir_all(root.join(parent)).unwrap();
        } else {
            std::fs::create_dir_all(&root).unwrap();
        }
        std::fs::write(root.join(rel), bytes).unwrap();
        seeded_workspace(daemon, &root)
    }

    fn env_with_path(dirs: &[&Path]) -> ResolvedEnvironment {
        let path = std::env::join_paths(dirs.iter().copied()).expect("PATH");
        ResolvedEnvironment {
            shell: PathBuf::from("/bin/sh"),
            vars: vec![("PATH".to_owned(), path.to_string_lossy().into_owned())],
            path_entries: dirs.iter().map(|d| (*d).to_path_buf()).collect(),
            resolved_at: Timestamp::now(),
            source: EnvSource::LoginShell,
        }
    }

    #[test]
    fn editor_program_falls_back_to_daemon_sibling() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin = tmp.path().join("MacOS");
        std::fs::create_dir_all(&bin).unwrap();
        let editor = write_executable(&bin, "forge-editor");
        let daemon_exe = bin.join("forge-daemon");
        std::fs::write(&daemon_exe, b"daemon").unwrap();

        // Empty PATH: a Finder-launched login shell never sees Contents/MacOS.
        let empty = env_with_path(&[]);
        let resolved = editor_program_from("", &empty, Some(&daemon_exe)).expect("sibling");
        assert_eq!(resolved, editor);

        let elsewhere = write_executable(tmp.path(), "other-editor");
        let hit = editor_program_from(elsewhere.to_str().expect("utf8"), &empty, Some(&daemon_exe))
            .expect("configured");
        assert_eq!(hit, elsewhere);

        assert!(
            editor_program_from("/no/such/editor", &empty, Some(&daemon_exe)).is_none(),
            "a configured miss must not fall through to the sibling"
        );
    }

    #[test]
    fn editor_program_resolution_prefers_the_override() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let backend = FakePtyBackend::empty();
        let (daemon, _worktrees, backend) = editor_daemon(tmp.path(), backend);
        let ws = checkout_with_file(&daemon, tmp.path(), "src/main.rs", b"fn main() {}\n");
        let response = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "src/main.rs".into(),
                line: Some(3),
                autosave: false,
                read_only: true,
            })
            .expect("create");
        assert!(matches!(response, Response::SessionCreated { .. }));
        let spec = backend.last_spawn().expect("spawned");
        assert_eq!(spec.program, tmp.path().join("forge-editor"));
        let socket = spec
            .env
            .iter()
            .find(|(k, _)| k == "FORGE_EDITOR_CONTROL")
            .map(|(_, v)| v.as_str())
            .expect("FORGE_EDITOR_CONTROL");
        assert_eq!(spec.args.first().map(String::as_str), Some("--control"));
        assert_eq!(spec.args.get(1).map(String::as_str), Some(socket));
        assert!(spec.args.iter().any(|a| a == "--read-only"));
        assert!(spec.args.iter().any(|a| a == "+3"));
        assert!(
            spec.env.iter().any(|(k, _)| k == "FORGE_EDITOR_CONTROL"),
            "the process must see the control socket in its environment"
        );
        assert!(spec.env.iter().any(|(k, _)| k == "FORGE_SESSION_ID"));
        assert!(spec.env.iter().any(|(k, _)| k == "FORGE_WORKSPACE"));
    }

    /// The DOM surface's editor takes the same buffer over the same socket and
    /// only stops painting: one editor, two sinks.
    #[test]
    fn the_dom_surface_is_the_default_and_spawns_a_headless_editor() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, backend) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "src/main.rs", b"fn main() {}\n");
        daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "src/main.rs".into(),
                line: None,
                autosave: false,
                read_only: false,
            })
            .expect("create");
        let spec = backend.last_spawn().expect("spawned");
        assert_eq!(spec.args.first().map(String::as_str), Some("--control"));
        assert!(spec.args.iter().any(|arg| arg == "--headless"));
        assert_eq!(daemon.editor_surface(), crate::config::EditorSurface::Dom);
    }

    #[test]
    fn the_cell_surface_spawns_no_headless_flag() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let editor = write_executable(tmp.path(), "forge-editor");
        let mut config = Config::default();
        config.sessions.term = terminfo::FALLBACK_TERM.to_owned();
        config.editor.executable = editor.to_string_lossy().into_owned();
        config.editor.surface = crate::config::EditorSurface::Cells;
        let (daemon, _worktrees, backend) =
            test_daemon_with_config(FakePtyBackend::empty(), config);
        let ws = checkout_with_file(&daemon, tmp.path(), "src/main.rs", b"fn main() {}\n");
        daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "src/main.rs".into(),
                line: None,
                autosave: false,
                read_only: false,
            })
            .expect("create");
        let spec = backend.last_spawn().expect("spawned");
        assert!(!spec.args.iter().any(|arg| arg == "--headless"));
        assert_eq!(daemon.editor_surface(), crate::config::EditorSurface::Cells);
    }

    #[test]
    fn editor_session_missing_binary_fails_the_spawn() {
        let (daemon, tmp, backend) = test_daemon_with_pty(FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "src/main.rs", b"fn main() {}\n");
        let error = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "src/main.rs".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect_err("no forge-editor on PATH");
        assert_eq!(error.code, ErrorCode::SpawnError);
        assert!(
            backend.last_spawn().is_none(),
            "must not spawn a shell instead"
        );
        assert!(
            daemon.lock().sessions.is_empty(),
            "a refused spawn leaves no session row"
        );
    }

    #[test]
    fn editor_session_create_answers_ids() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "src/lib.rs", b"pub fn x() {}\n");
        let Response::SessionCreated {
            session_id,
            terminal_id,
        } = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "src/lib.rs".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect("create")
        else {
            panic!("expected SessionCreated");
        };
        let session = daemon.lock().sessions.get(&session_id).cloned().unwrap();
        assert_eq!(session.kind, SessionKind::Editor);
        assert_eq!(session.terminal_id, Some(terminal_id));
        assert_eq!(session.state, SessionState::Starting);
        let editor = session
            .editor
            .expect("save target exists before the handshake");
        assert_eq!(editor.path, "src/lib.rs");
        assert!(editor.read_only);
    }

    #[test]
    fn editor_session_refuses_binary_and_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "src/ok.rs", b"ok\n");
        std::fs::create_dir_all(tmp.path().join("repo/lib")).unwrap();
        std::fs::write(tmp.path().join("repo/blob.bin"), b"ok\0nope").unwrap();

        let missing = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "nope.rs".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect_err("missing");
        assert_eq!(missing.code, ErrorCode::InvalidRequest);

        let directory = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "lib".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect_err("directory");
        assert_eq!(directory.code, ErrorCode::InvalidRequest);

        let binary = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "blob.bin".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect_err("binary");
        assert_eq!(binary.code, ErrorCode::InvalidRequest);

        assert!(daemon.lock().sessions.is_empty());
    }

    #[test]
    fn restarting_an_editor_session_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "a.rs", b"a\n");
        let Response::SessionCreated { session_id, .. } = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "a.rs".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect("create")
        else {
            panic!("expected SessionCreated");
        };
        daemon.mark_session_failed(session_id, "test".into());
        let error = daemon
            .handle_request(Request::RestartSession { session_id })
            .expect_err("restart");
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(
            error.message.contains("buffer"),
            "the refusal must say why: {}",
            error.message
        );
    }

    #[test]
    fn editor_supervisor_never_holds_the_core_lock() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "a.rs", b"a\n");
        daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "a.rs".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect("create");
        // The supervisor is blocked on accept. Creating a shell must not wait
        // on that socket.
        let started = Instant::now();
        daemon
            .create_session(
                ws,
                SessionKind::Shell,
                None,
                None,
                None,
                SessionRole::Generic,
                None,
                None,
                false,
            )
            .expect("shell");
        assert!(
            started.elapsed() < Duration::from_millis(750),
            "a blocking accept must not sit on the core lock"
        );
    }

    #[test]
    fn editor_conflict_is_published_and_reload_updates_the_save_revision() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "a.rs", b"hello\n");
        let Response::SessionCreated { session_id, .. } = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "a.rs".into(),
                line: None,
                autosave: false,
                read_only: false,
            })
            .expect("create")
        else {
            panic!("expected SessionCreated");
        };
        let client = ClientId::new();
        let rx = daemon.registry.register(client);
        let socket = crate::editor::control_socket_path(session_id).expect("socket path");
        let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        use editor_control::{read_frame, write_frame, DaemonMessage as ControlOut, EditorMessage};
        write_frame(
            &mut stream,
            &EditorMessage::Hello {
                version: editor_control::CONTROL_VERSION,
                session_id: session_id.to_string(),
                pid: 1,
            },
        )
        .unwrap();
        match read_frame::<ControlOut>(&mut stream).unwrap() {
            ControlOut::Welcome { .. } => {}
            other => panic!("expected Welcome, got {other:?}"),
        }
        let open = match read_frame::<ControlOut>(&mut stream).unwrap() {
            ControlOut::Open {
                request_id, text, ..
            } => {
                assert_eq!(text, "hello\n");
                request_id
            }
            other => panic!("expected Open, got {other:?}"),
        };
        write_frame(
            &mut stream,
            &EditorMessage::Opened {
                request_id: open,
                document_version: 1,
            },
        )
        .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let wire = editor_control::EditorStateWire {
            path: "a.rs".into(),
            line: 1,
            column: 1,
            dirty: true,
            read_only: false,
            document_version: 1,
            ..Default::default()
        };
        fn next_reply(stream: &mut std::os::unix::net::UnixStream) -> ControlOut {
            loop {
                let message = read_frame::<ControlOut>(stream).unwrap();
                if !matches!(message, ControlOut::GitMarks { .. }) {
                    return message;
                }
            }
        }
        let wait_state = |conflict: bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let message = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                if let DaemonMessage::Event(DaemonEvent::SessionUpdated(session)) = message {
                    if session.id == session_id
                        && session
                            .editor
                            .as_ref()
                            .is_some_and(|state| state.dirty && state.conflict == conflict)
                    {
                        return;
                    }
                }
            }
        };
        write_frame(
            &mut stream,
            &EditorMessage::State {
                request_id: None,
                state: wire,
            },
        )
        .unwrap();
        wait_state(false);
        let file = tmp.path().join("repo/a.rs");
        std::fs::write(&file, "external").unwrap();
        write_frame(
            &mut stream,
            &EditorMessage::SaveRequest {
                request_id: 1000,
                text: "draft".into(),
                document_version: 2,
            },
        )
        .unwrap();
        assert!(matches!(
            next_reply(&mut stream),
            ControlOut::SaveRefused {
                request_id: 1000,
                ..
            }
        ));
        wait_state(true);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "external");
        assert!(daemon.editor_conflict(session_id).is_ok());

        std::fs::write(&file, "third writer").unwrap();
        daemon.reload_editor_buffer(session_id).unwrap();
        let request_id = match next_reply(&mut stream) {
            ControlOut::Reload {
                request_id,
                text,
                revision,
            } => {
                assert_eq!(text, "third writer");
                assert_eq!(revision, Some(fs_service::revision_of(text.as_bytes())));
                request_id
            }
            other => panic!("expected Reload, got {other:?}"),
        };
        assert!(
            daemon.editor_conflict(session_id).is_ok(),
            "keep conflict until Applied"
        );
        write_frame(
            &mut stream,
            &EditorMessage::Applied {
                request_id,
                document_version: 1,
            },
        )
        .unwrap();
        wait_state(false);
        assert!(daemon.editor_conflict(session_id).is_err());
        write_frame(
            &mut stream,
            &EditorMessage::SaveRequest {
                request_id: 1001,
                text: "edited after reload".into(),
                document_version: 2,
            },
        )
        .unwrap();
        assert!(matches!(
            next_reply(&mut stream),
            ControlOut::Saved {
                request_id: 1001,
                ..
            }
        ));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "edited after reload"
        );
    }

    #[test]
    fn editor_disk_sync_follows_watches_checkout_changes_and_confirmed_deletes() {
        use editor_control::{read_frame, write_frame, DaemonMessage as ControlOut, EditorMessage};

        let tmp = tempfile::tempdir().unwrap();
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let repo = test_support::init_repo().unwrap();
        repo.commit_file("a.rs", "original").unwrap();
        repo.create_branch("other").unwrap();
        repo.commit_file("a.rs", "different branch").unwrap();
        let checkout = |branch: &str| {
            let output = std::process::Command::new("git")
                .current_dir(repo.path())
                .args(["checkout", branch])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        checkout("main");
        let ws = seeded_workspace(&daemon, repo.path());
        daemon.apply_workspace_status(ws, &git_service::status(repo.path()).unwrap());
        let Response::SessionCreated { session_id, .. } = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "a.rs".into(),
                line: None,
                autosave: true,
                read_only: false,
            })
            .unwrap()
        else {
            panic!("expected editor")
        };
        let socket = crate::editor::control_socket_path(session_id).unwrap();
        let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write_frame(
            &mut stream,
            &EditorMessage::Hello {
                version: editor_control::CONTROL_VERSION,
                session_id: session_id.to_string(),
                pid: 1,
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame::<ControlOut>(&mut stream).unwrap(),
            ControlOut::Welcome { .. }
        ));
        let ControlOut::Open { request_id, .. } = read_frame::<ControlOut>(&mut stream).unwrap()
        else {
            panic!("expected open")
        };
        write_frame(
            &mut stream,
            &EditorMessage::Opened {
                request_id,
                document_version: 0,
            },
        )
        .unwrap();
        fn next(stream: &mut std::os::unix::net::UnixStream) -> ControlOut {
            loop {
                match read_frame::<ControlOut>(stream).unwrap() {
                    ControlOut::GitMarks { .. } => {}
                    ControlOut::GetState { request_id } => {
                        write_frame(
                            stream,
                            &EditorMessage::State {
                                request_id: Some(request_id),
                                state: editor_control::EditorStateWire {
                                    path: "a.rs".into(),
                                    ..Default::default()
                                },
                            },
                        )
                        .unwrap();
                    }
                    message => return message,
                }
            }
        }
        let client = ClientId::new();
        let _events = daemon.registry.register(client);
        let root = repo.path();
        let watch = crate::file_watch::Subscription::start(&daemon, client, ws, root, &["".into()])
            .unwrap();
        std::fs::write(root.join("a.rs"), "external write").unwrap();
        let ControlOut::DiskChanged {
            request_id,
            text,
            revision,
            ..
        } = next(&mut stream)
        else {
            panic!("expected watched update")
        };
        assert_eq!(text.as_deref(), Some("external write"));
        assert_eq!(revision, Some(fs_service::revision_of(b"external write")));
        write_frame(
            &mut stream,
            &EditorMessage::Applied {
                request_id,
                document_version: 1,
            },
        )
        .unwrap();
        write_frame(
            &mut stream,
            &EditorMessage::SaveRequest {
                request_id: 1000,
                text: "saved after reload".into(),
                document_version: 2,
            },
        )
        .unwrap();
        assert!(matches!(
            next(&mut stream),
            ControlOut::Saved {
                request_id: 1000,
                ..
            }
        ));
        drop(watch);

        repo.commit_file("a.rs", "saved after reload").unwrap();
        checkout("other");
        let status = git_service::status(root).unwrap();
        assert_eq!(status.branch.as_deref(), Some("other"));
        daemon.apply_workspace_status(ws, &status);
        let ControlOut::DiskChanged {
            request_id, text, ..
        } = next(&mut stream)
        else {
            panic!("expected checkout update")
        };
        assert_eq!(text.as_deref(), Some("different branch"));
        write_frame(
            &mut stream,
            &EditorMessage::DiskConflict {
                request_id,
                text: "unsaved draft".into(),
            },
        )
        .unwrap();
        // A reply after the conflict acts as a barrier on the supervisor's reader.
        write_frame(
            &mut stream,
            &EditorMessage::SaveRequest {
                request_id: 1001,
                text: "unsaved draft".into(),
                document_version: 3,
            },
        )
        .unwrap();
        assert!(matches!(
            next(&mut stream),
            ControlOut::Saved {
                request_id: 1001,
                ..
            }
        ));
        assert_eq!(
            std::fs::read_to_string(root.join("a.rs")).unwrap(),
            "unsaved draft"
        );

        daemon.delete_path(ws, "a.rs").unwrap();
        let ControlOut::DiskChanged {
            request_id,
            text,
            revision,
            ..
        } = next(&mut stream)
        else {
            panic!("expected deletion")
        };
        assert!(text.is_none());
        assert!(revision.is_none());
        write_frame(
            &mut stream,
            &EditorMessage::DiskConflict {
                request_id,
                text: "retained draft".into(),
            },
        )
        .unwrap();
        write_frame(
            &mut stream,
            &EditorMessage::SaveRequest {
                request_id: 1002,
                text: "retained draft".into(),
                document_version: 4,
            },
        )
        .unwrap();
        assert!(matches!(
            next(&mut stream),
            ControlOut::Saved {
                request_id: 1002,
                ..
            }
        ));
        assert_eq!(
            std::fs::read_to_string(root.join("a.rs")).unwrap(),
            "retained draft"
        );
        daemon.delete_path(ws, "a.rs").unwrap();
        let ControlOut::DiskChanged { request_id, .. } = next(&mut stream) else {
            panic!("expected deletion")
        };
        write_frame(
            &mut stream,
            &EditorMessage::DiskConflict {
                request_id,
                text: "discarded draft".into(),
            },
        )
        .unwrap();
        daemon.reload_editor_buffer(session_id).unwrap();
        let ControlOut::DiscardDeleted { request_id, path } = next(&mut stream) else {
            panic!("expected discard")
        };
        assert_eq!(path, "a.rs");
        write_frame(
            &mut stream,
            &EditorMessage::Applied {
                request_id,
                document_version: 4,
            },
        )
        .unwrap();
        assert!(!root.join("a.rs").exists());
    }

    #[test]
    fn editor_state_broadcasts_are_coalesced() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "a.rs", b"hello\n");
        let Response::SessionCreated { session_id, .. } = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "a.rs".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect("create")
        else {
            panic!("expected SessionCreated");
        };
        let client = ClientId::new();
        let rx = daemon.registry.register(client);
        let socket = crate::editor::control_socket_path(session_id).expect("socket path");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stream = loop {
            if let Ok(stream) = std::os::unix::net::UnixStream::connect(&socket) {
                break stream;
            }
            assert!(Instant::now() < deadline, "supervisor never accepted");
            std::thread::sleep(Duration::from_millis(10));
        };
        use editor_control::{read_frame, write_frame, DaemonMessage as ControlOut, EditorMessage};
        write_frame(
            &mut stream,
            &EditorMessage::Hello {
                version: editor_control::CONTROL_VERSION,
                session_id: session_id.to_string(),
                pid: 1,
            },
        )
        .unwrap();
        match read_frame::<ControlOut>(&mut stream).unwrap() {
            ControlOut::Welcome { .. } => {}
            other => panic!("expected Welcome, got {other:?}"),
        }
        let open = match read_frame::<ControlOut>(&mut stream).unwrap() {
            ControlOut::Open {
                request_id, text, ..
            } => {
                assert_eq!(text, "hello\n");
                request_id
            }
            other => panic!("expected Open, got {other:?}"),
        };
        write_frame(
            &mut stream,
            &EditorMessage::Opened {
                request_id: open,
                document_version: 1,
            },
        )
        .unwrap();
        let wire = editor_control::EditorStateWire {
            path: "a.rs".into(),
            line: 1,
            column: 1,
            dirty: false,
            read_only: true,
            document_version: 1,
            ..Default::default()
        };
        for line in 1..=20 {
            let mut state = wire.clone();
            state.line = line;
            write_frame(
                &mut stream,
                &EditorMessage::State {
                    request_id: None,
                    state,
                },
            )
            .unwrap();
        }
        std::thread::sleep(Duration::from_millis(400));
        let mut editor_updates = 0;
        while let Ok(msg) = rx.try_recv() {
            if let DaemonMessage::Event(DaemonEvent::SessionUpdated(session)) = msg {
                if session.editor.is_some() {
                    editor_updates += 1;
                }
            }
        }
        assert!(
            (1..=4).contains(&editor_updates),
            "a burst of caret moves must coalesce, got {editor_updates}"
        );
        let last = daemon
            .lock()
            .sessions
            .get(&session_id)
            .and_then(|s| s.editor.clone())
            .expect("state stored");
        assert_eq!(last.line, 20, "the last state always lands");
        assert!(last.path == "a.rs" && last.document_version == 1);
    }

    #[test]
    fn an_editor_session_adds_no_per_delta_core_work() {
        // The delta path is pump_terminal_batch. Editor state is written by
        // the supervisor thread via record_editor_state, never from a PTY
        // batch: a keystroke that only moves the caret must not clone
        // EditorState on that rung.
        let src = include_str!("core.rs");
        let start = src
            .find("pub(crate) fn pump_terminal_batch(")
            .expect("the pump lives in core.rs");
        let rest = &src[start + 1..];
        let end = ["\n    fn ", "\n    pub fn ", "\n    pub(crate) fn "]
            .iter()
            .filter_map(|marker| rest.find(marker))
            .min()
            .unwrap_or(rest.len());
        let pump = &rest[..end];
        assert!(
            pump.contains("route_terminal_delta"),
            "sliced the wrong span: {pump:.80}"
        );
        assert!(!pump.contains("record_editor_state"));
        assert!(!pump.contains("EditorState"));
        assert!(!pump.contains("SessionKind::Editor"));
    }

    #[test]
    fn a_full_control_queue_answers_busy_on_the_daemon() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (daemon, _worktrees, _) = editor_daemon(tmp.path(), FakePtyBackend::empty());
        let ws = checkout_with_file(&daemon, tmp.path(), "a.rs", b"a\n");
        let Response::SessionCreated { session_id, .. } = daemon
            .handle_request(Request::CreateEditorSession {
                workspace_id: ws,
                path: "a.rs".into(),
                line: None,
                autosave: false,
                read_only: true,
            })
            .expect("create")
        else {
            panic!("expected SessionCreated");
        };
        // Fill the 8-slot queue; the writer thread is not yet connected so
        // nothing drains it.
        for n in 0..crate::editor::COMMAND_QUEUE {
            daemon
                .send_editor_command(
                    session_id,
                    crate::editor::Outgoing::GetState {
                        request_id: n as u64,
                    },
                )
                .expect("enqueue");
        }
        let busy = daemon
            .send_editor_command(
                session_id,
                crate::editor::Outgoing::GetState { request_id: 99 },
            )
            .expect_err("full");
        assert_eq!(busy.code, ErrorCode::PreconditionFailed);
        assert!(busy.message.contains("busy"), "{}", busy.message);
    }

    #[test]
    fn closing_run_sessions_leaves_the_ledger_writable() {
        use domain::orchestration::{
            Attempt, AttemptPhase, Run, RunStatus, Task, TaskStatus, WorkMode,
        };
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "a", None);
        let workspace = add_workspace_row(&daemon, project, true);
        let ended = SessionState::Exited {
            code: Some(0),
            signal: None,
        };
        let controller = add_session_row(&daemon, workspace, None, ended);
        let worker = add_session_row(&daemon, workspace, None, SessionState::Running);
        let now = Timestamp::now();
        let run = Run {
            id: domain::RunId::new(),
            project_id: project,
            objective: "ship".into(),
            brief: String::new(),
            brief_version: 0,
            controller_session_id: Some(controller),
            integration_workspace_id: Some(workspace),
            base: None,
            parent_attempt_id: None,
            status: RunStatus::Active,
            revision: 1,
            created_at: now,
            updated_at: now,
            closed_at: None,
        };
        let task = Task {
            id: domain::TaskId::new(),
            run_id: run.id,
            title: "t".into(),
            spec: String::new(),
            acceptance: String::new(),
            after: vec![],
            mode: WorkMode::Write,
            allow_subruns: false,
            status: TaskStatus::Active,
            attempts_used: 1,
            revision: 1,
            created_at: now,
            updated_at: now,
            feedback: None,
        };
        let attempt = Attempt {
            id: domain::AttemptId::new(),
            task_id: task.id,
            n: 1,
            session_id: Some(worker),
            workspace_id: Some(workspace),
            branch: None,
            base_commit: None,
            provider_id: AgentProviderId::new("claude"),
            profile_id: None,
            read_only: false,
            phase: AttemptPhase::Running,
            outcome: None,
            lost_reason: None,
            report: None,
            integrated_commit: None,
            created_at: now,
            settled_at: None,
        };
        {
            let mut inner = daemon.lock();
            inner.db.orchestration().insert_run(&run).unwrap();
            inner.db.orchestration().insert_task(&task).unwrap();
            inner.db.orchestration().insert_attempt(&attempt).unwrap();
            inner.ledger.runs.insert(run.id, run.clone());
            inner.ledger.tasks.insert(task.id, task.clone());
            inner.ledger.attempts.insert(attempt.id, attempt.clone());
        }

        daemon
            .close_session(controller)
            .expect("an ended session closes");
        // No terminal, so the kill is a no-op and only the row goes.
        daemon
            .kill_and_close_session(worker)
            .expect("a running session is killed and closed");

        let inner = daemon.lock();
        let run = inner.ledger.runs[&run.id].clone();
        let attempt = inner.ledger.attempts[&attempt.id].clone();
        let task = inner.ledger.tasks[&task.id].clone();
        assert_eq!(run.controller_session_id, None);
        assert_eq!(attempt.session_id, None);
        // The PTY's exit can no longer find the session, so the loss is recorded here.
        assert_eq!(attempt.phase, AttemptPhase::Lost);
        assert_ne!(task.status, TaskStatus::Active);
        inner
            .db
            .orchestration()
            .update_run(&run)
            .expect("run is writable");
        inner
            .db
            .orchestration()
            .update_attempt(&attempt)
            .expect("attempt is writable");
    }

    fn review_run(workspace_id: WorkspaceId, status: domain::ReviewStatus) -> domain::ReviewRun {
        domain::ReviewRun {
            id: domain::ReviewId::new(),
            workspace_id,
            target: domain::ReviewTarget::Workspace {
                workspace_id,
                base: None,
            },
            head_oid: "abc".into(),
            base_oid: None,
            tier: domain::Tier::Quick,
            preset: "standard".into(),
            provider: "claude".into(),
            status,
            stage: Some(domain::ReviewStage::Validate),
            summary: String::new(),
            score: Some(5.0),
            verdict: Some(domain::Verdict::Ok),
            error: None,
            session_id: None,
            coverage: domain::Coverage::default(),
            created_at: Timestamp::now(),
            finished_at: None,
            branch: None,
            tree_oid: None,
            diagrams: Vec::new(),
            auto_approvable: false,
            reviewers: 1,
            schema_version: domain::SchemaVersion::V1,
            sandbox_run_id: None,
        }
    }

    #[test]
    fn a_second_fix_loop_leaves_the_running_loops_cancel_alone() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "p", None);
        let workspace_id = add_workspace_row(&daemon, project, false);
        let run = review_run(workspace_id, domain::ReviewStatus::Completed);
        daemon.review_store.insert_run(&run).expect("insert run");
        // A running loop that a `CancelFixLoop` has just marked.
        daemon.lock().fix_loops.insert(workspace_id, true);

        let refused = daemon
            .start_fix_loop(run.id, None, None, None)
            .expect_err("a loop is running");
        assert_eq!(refused.code, ErrorCode::Conflict);
        assert_eq!(daemon.lock().fix_loops.get(&workspace_id), Some(&true));
    }

    #[test]
    fn a_cancel_that_lands_during_validation_wins() {
        let (daemon, _tmp) = test_daemon();
        let project = add_project_row(&daemon, "p", None);
        let workspace_id = add_workspace_row(&daemon, project, false);
        let mut run = review_run(workspace_id, domain::ReviewStatus::Running);
        daemon.review_store.insert_run(&run).expect("insert run");
        daemon.lock().review_cancel.insert(run.id);
        let finding = domain::Finding {
            id: 1,
            fingerprint: "f".into(),
            path: "a.rs".into(),
            line: None,
            end_line: None,
            severity: domain::Severity::P1,
            category: "logic".into(),
            rule_id: None,
            confidence: 0.9,
            title: "t".into(),
            body: "b".into(),
            evidence: "e".into(),
            suggestion: None,
            lineage: domain::Lineage::New,
            reaction: None,
            decision: None,
            decision_reason: None,
            hypothesis: None,
            kb_ref: None,
            reachability: None,
        };

        daemon.settle_review(&mut run, Ok(vec![finding]), None);
        assert_eq!(run.status, domain::ReviewStatus::Cancelled);
        let (_, findings) = daemon
            .review_store
            .get(run.id)
            .expect("read")
            .expect("the run");
        assert!(findings.is_empty(), "{findings:?}");
    }
}
