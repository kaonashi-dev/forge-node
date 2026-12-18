//! Append-only migrations; `rusqlite_migration` tracks applied count in `user_version`.

use rusqlite_migration::{Migrations, M};

/// WAL and foreign keys are connection pragmas, configured in [`crate::db::Db::open`].
pub const INITIAL_SCHEMA: &str = "\
CREATE TABLE projects (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    root_path      TEXT NOT NULL UNIQUE,
    git_root       TEXT,
    created_at     TEXT NOT NULL,
    last_opened_at TEXT NOT NULL
);

CREATE TABLE workspaces (
    id             TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL REFERENCES projects(id),
    kind           TEXT NOT NULL,
    path           TEXT NOT NULL UNIQUE,
    branch         TEXT,
    managed_by_app INTEGER NOT NULL,
    created_at     TEXT NOT NULL
);

CREATE TABLE sessions (
    id                TEXT PRIMARY KEY,
    workspace_id      TEXT NOT NULL REFERENCES workspaces(id),
    kind              TEXT NOT NULL,
    role              TEXT NOT NULL,
    parent_session_id TEXT REFERENCES sessions(id),
    root_session_id   TEXT NOT NULL,
    agent_provider_id TEXT,
    user_title        TEXT,
    terminal_title    TEXT,
    last_state        TEXT NOT NULL,
    last_exit_code    INTEGER,
    created_at        TEXT NOT NULL,
    ended_at          TEXT
);

CREATE TABLE context_envelopes (
    id                TEXT PRIMARY KEY,
    source_session_id TEXT NOT NULL REFERENCES sessions(id),
    target_session_id TEXT REFERENCES sessions(id),
    summary           TEXT,
    instructions      TEXT,
    artifacts_json    TEXT NOT NULL,
    git_context_json  TEXT,
    created_at        TEXT NOT NULL
);

CREATE TABLE provider_overrides (
    provider_id     TEXT PRIMARY KEY,
    executable_path TEXT NOT NULL
);

CREATE TABLE app_state (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

/// Migration 2: give every foreign key an explicit referential action, and index
/// the referencing columns.
///
/// [`INITIAL_SCHEMA`] declared bare `REFERENCES` clauses, which default to `NO
/// ACTION`. That made a session undeletable once it had produced a context
/// envelope: `CloseSession` failed with a constraint error, and `RemoveProject`
/// silently left orphaned rows behind, so a "removed" project came back on the
/// next start. The actions below encode what the domain already means:
///
/// - `context_envelopes.source_session_id` → `CASCADE`: an envelope is owned by
///   the session that produced it and dies with it.
/// - `context_envelopes.target_session_id` → `SET NULL`: the envelope survives a
///   deleted recipient, it simply no longer points anywhere.
/// - `sessions.parent_session_id` → `SET NULL`: a belt-and-braces backstop; the
///   daemon re-parents children to the grandparent before deleting (ADR-010).
/// - `sessions.workspace_id` and `workspaces.project_id` → `RESTRICT`: deletion
///   order is the daemon's job, and a violation here is a bug worth surfacing
///   rather than a silent cascade through the user's whole session history.
///
/// SQLite cannot alter a foreign key in place, so each affected table is rebuilt
/// (create → copy → drop → rename). [`crate::db::Db::open`] runs migrations with
/// `foreign_keys = OFF` for exactly this reason.
pub const REFERENTIAL_ACTIONS: &str = "\
CREATE TABLE sessions_new (
    id                TEXT PRIMARY KEY,
    workspace_id      TEXT NOT NULL REFERENCES workspaces(id) ON DELETE RESTRICT,
    kind              TEXT NOT NULL,
    role              TEXT NOT NULL,
    parent_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    root_session_id   TEXT NOT NULL,
    agent_provider_id TEXT,
    user_title        TEXT,
    terminal_title    TEXT,
    last_state        TEXT NOT NULL,
    last_exit_code    INTEGER,
    created_at        TEXT NOT NULL,
    ended_at          TEXT
);
INSERT INTO sessions_new SELECT * FROM sessions;
DROP TABLE sessions;
ALTER TABLE sessions_new RENAME TO sessions;

CREATE TABLE context_envelopes_new (
    id                TEXT PRIMARY KEY,
    source_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    target_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    summary           TEXT,
    instructions      TEXT,
    artifacts_json    TEXT NOT NULL,
    git_context_json  TEXT,
    created_at        TEXT NOT NULL
);
INSERT INTO context_envelopes_new SELECT * FROM context_envelopes;
DROP TABLE context_envelopes;
ALTER TABLE context_envelopes_new RENAME TO context_envelopes;

CREATE TABLE workspaces_new (
    id             TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    kind           TEXT NOT NULL,
    path           TEXT NOT NULL UNIQUE,
    branch         TEXT,
    managed_by_app INTEGER NOT NULL,
    created_at     TEXT NOT NULL
);
INSERT INTO workspaces_new SELECT * FROM workspaces;
DROP TABLE workspaces;
ALTER TABLE workspaces_new RENAME TO workspaces;

CREATE INDEX idx_workspaces_project    ON workspaces (project_id);
CREATE INDEX idx_sessions_workspace    ON sessions (workspace_id);
CREATE INDEX idx_sessions_parent       ON sessions (parent_session_id);
CREATE INDEX idx_sessions_root         ON sessions (root_session_id);
CREATE INDEX idx_envelopes_source      ON context_envelopes (source_session_id);
CREATE INDEX idx_envelopes_target      ON context_envelopes (target_session_id);
";

/// Migration 3: named organizational groups. Existing projects remain in the
/// General section because the new foreign key is nullable.
pub const PROJECT_GROUPS: &str = "\
CREATE TABLE project_groups (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at TEXT NOT NULL
);

ALTER TABLE projects ADD COLUMN project_group_id TEXT
    REFERENCES project_groups(id) ON DELETE SET NULL;

CREATE INDEX idx_projects_group ON projects (project_group_id);
";

///
/// A profile is a saved way to start a known provider — its own command,
/// arguments and environment — so `claude` can be launched as "Personal" or
/// "Work" without a hand-written shell wrapper.
///
/// - `provider_id` is **not** a foreign key: providers are descriptors in the
///   `agents` crate, not rows.
/// - `args_json` and `env_json` hold a JSON array and a JSON array of
///   `[name, value]` pairs. They are lists, not a normalized child table:
///   nothing ever queries *inside* them, and order matters for both.
/// - The name is unique per provider, case-insensitively, so two profiles
///   cannot render as the same entry in a launch menu.
/// - `sessions.agent_profile_id` is likewise not a foreign key: a session in
///   the history must survive the deletion of the profile that launched it,
///   and the UI falls back to the provider's own name.
pub const AGENT_PROFILES: &str = "\
CREATE TABLE agent_profiles (
    id              TEXT PRIMARY KEY,
    provider_id     TEXT NOT NULL,
    name            TEXT NOT NULL,
    executable_path TEXT,
    args_json       TEXT NOT NULL,
    env_json        TEXT NOT NULL,
    created_at      TEXT NOT NULL
);

CREATE INDEX idx_agent_profiles_provider ON agent_profiles (provider_id);
CREATE UNIQUE INDEX idx_agent_profiles_name
    ON agent_profiles (provider_id, name COLLATE NOCASE);

ALTER TABLE sessions ADD COLUMN agent_profile_id TEXT;
";

///
/// A nullable column, and null is the state every existing project keeps: no
/// icon means the UI draws the project's initials, which is what it drew
/// before this column existed. There is no default to backfill.
///
/// The column is plain `TEXT` with no `CHECK`: what makes a string usable as a
/// mark is a Unicode question (`domain::is_valid_icon`) that SQLite cannot ask,
/// and a constraint that only half-checks would give the schema an opinion it
/// cannot enforce.
pub const PROJECT_ICONS: &str = "\
ALTER TABLE projects ADD COLUMN icon TEXT;
";

///
/// Independent of the git branch: several worktrees of one project often share
/// opaque branch names (`hind`, `langostino`), and the rail needs a word the
/// user chose for the work itself. Null keeps every existing row leading with
/// its branch, which is what the UI did before this column existed.
pub const WORKSPACE_DISPLAY_NAMES: &str = "\
ALTER TABLE workspaces ADD COLUMN display_name TEXT;
";

/// Migration 7: the foreground command a shell session was running.
///
/// Snapshot on graceful shutdown so a restart re-runs it (tmux-resurrect
/// semantics: the program comes back, not its live state). Null is a fresh
/// shell, which is what every restart did before this column existed.
pub const SESSION_LAUNCH_COMMAND: &str = "\
ALTER TABLE sessions ADD COLUMN launch_command TEXT;
";

///
/// A managed worktree starts without the untracked files a project needs to
/// run. The global `[worktrees] copy` list could only say the same thing for
/// every project at once; these rows are the project's own answer, and the
/// global list stays as the default for a project that has none.
///
/// `strategy` is JSON rather than a tag column for the reason
/// `agent_profiles.args_json` is: nothing queries inside it, and a `Run` rule
/// carries a command and a timeout, not a name. `ON DELETE CASCADE` because
/// migration 2 exists to stop new tables from repeating the bare-`REFERENCES`
/// mistake — a removed project must not leave rules behind.
pub const WORKTREE_SHARES: &str = "\
CREATE TABLE worktree_shares (
    id         TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    path       TEXT NOT NULL,
    strategy   TEXT NOT NULL,
    enabled    INTEGER NOT NULL,
    position   INTEGER NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_worktree_shares_project ON worktree_shares (project_id);
CREATE UNIQUE INDEX idx_worktree_shares_path ON worktree_shares (project_id, path);
";

/// The commit a session started from, so what it changed can be read back.
///
/// Nullable: a session in a folder workspace has no git base, a repository
/// with no commits yet has no `HEAD` to record, and every row written before
/// this migration has neither. `Db::purge_sessions` still drops the rows on
/// startup unless `sessions.persist_history` is set, so this column earns its
/// keep across a session's life rather than across a daemon restart.
pub const SESSION_BASE_COMMIT: &str = "\
ALTER TABLE sessions ADD COLUMN base_commit TEXT;
";

/// Profiles select accounts by directory rather than arbitrary environment variables.
///
/// A profile could set any variable it liked; what every real one actually set
/// was the provider's config directory, and the rest was a second, worse copy
/// of the agent's own configuration file. The column replaces `env_json`, and
/// the backfill keeps the one value that survives the change.
///
/// The variable names are listed here rather than read from the descriptors:
/// a migration is a statement about the rows as they were when it ran, so it
/// must not shift under a later edit to the `agents` crate. Whichever of them a
/// profile set is now simply "the directory" — for OpenCode, which used two,
/// the first one wins and the second is dropped rather than guessed at.
pub const PROFILE_CONFIG_DIR: &str = "\
ALTER TABLE agent_profiles ADD COLUMN config_dir TEXT;

UPDATE agent_profiles SET config_dir = (
    SELECT json_extract(pair.value, '$[1]')
      FROM json_each(agent_profiles.env_json) AS pair
     WHERE json_extract(pair.value, '$[0]') IN
           ('CLAUDE_CONFIG_DIR', 'CODEX_HOME', 'OPENCODE_CONFIG_DIR', 'XDG_DATA_HOME')
     LIMIT 1
);

ALTER TABLE agent_profiles DROP COLUMN env_json;
";

///
/// A worktree made by another tool is adopted by the rescan, and one whose
/// directory vanished stays in `git worktree list` as `prunable`; in both cases
/// dropping the row only lasts until the next sweep. One row per
/// `(project_id, path)` records the decision. Unlike `worktree_shares` there is
/// no `id`: nothing references a rule, and a rule is replaced by path.
/// `ON DELETE CASCADE` for the migration-2 reason: a removed project must not
/// leave rules behind.
pub const WORKTREE_IGNORES: &str = "\
CREATE TABLE worktree_ignores (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    path       TEXT NOT NULL,
    scope      TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (project_id, path)
);

CREATE INDEX idx_worktree_ignores_project ON worktree_ignores (project_id);
";

/// Runs, tasks, attempts, the run board, and idempotency receipts.
///
/// `runs.parent_attempt_id` is added after `attempts` exists. Envelope columns
/// are nullable so a handoff written before this migration still loads.
/// `source_session_id` becomes nullable: a human controller has no session.
/// Activity is not a column.
pub const ORCHESTRATION: &str = "\
CREATE TABLE runs (
    id                        TEXT PRIMARY KEY,
    project_id                TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    objective                 TEXT NOT NULL,
    brief                     TEXT NOT NULL,
    brief_version             INTEGER NOT NULL,
    controller_session_id     TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    integration_workspace_id  TEXT REFERENCES workspaces(id) ON DELETE SET NULL,
    base                      TEXT,
    status                    TEXT NOT NULL,
    revision                  INTEGER NOT NULL,
    created_at                TEXT NOT NULL,
    updated_at                TEXT NOT NULL,
    closed_at                 TEXT
);

CREATE TABLE tasks (
    id            TEXT PRIMARY KEY,
    run_id        TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    title         TEXT NOT NULL,
    spec          TEXT NOT NULL,
    acceptance    TEXT NOT NULL,
    mode          TEXT NOT NULL,
    allow_subruns INTEGER NOT NULL,
    status        TEXT NOT NULL,
    attempts_used INTEGER NOT NULL,
    revision      INTEGER NOT NULL,
    feedback      TEXT,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);

CREATE TABLE task_deps (
    task_id       TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    after_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    PRIMARY KEY (task_id, after_task_id)
);

CREATE TABLE attempts (
    id                 TEXT PRIMARY KEY,
    task_id            TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    n                  INTEGER NOT NULL,
    session_id         TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    workspace_id       TEXT REFERENCES workspaces(id) ON DELETE SET NULL,
    branch             TEXT,
    base_commit        TEXT,
    provider_id        TEXT NOT NULL,
    profile_id         TEXT,
    read_only          INTEGER NOT NULL,
    phase              TEXT NOT NULL,
    outcome            TEXT,
    lost_reason        TEXT,
    summary            TEXT,
    verification       TEXT,
    result_path        TEXT,
    reported_head      TEXT,
    dirty_at_report    INTEGER,
    files_changed_json TEXT,
    integrated_commit  TEXT,
    created_at         TEXT NOT NULL,
    settled_at         TEXT
);

CREATE TABLE run_state (
    run_id      TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    key         TEXT NOT NULL,
    value_json  TEXT NOT NULL,
    version     INTEGER NOT NULL,
    updated_by  TEXT,
    updated_at  TEXT NOT NULL,
    PRIMARY KEY (run_id, key)
);

CREATE TABLE orchestration_receipts (
    request_id      TEXT NOT NULL,
    caller          TEXT NOT NULL,
    response_msgpack BLOB NOT NULL,
    created_at      TEXT NOT NULL,
    PRIMARY KEY (request_id, caller)
);

ALTER TABLE runs ADD COLUMN parent_attempt_id TEXT
    REFERENCES attempts(id) ON DELETE SET NULL;

CREATE TABLE context_envelopes_new (
    id                TEXT PRIMARY KEY,
    source_session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE,
    target_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    summary           TEXT,
    instructions      TEXT,
    artifacts_json    TEXT NOT NULL,
    git_context_json  TEXT,
    created_at        TEXT NOT NULL,
    run_id            TEXT,
    task_id           TEXT,
    kind              TEXT,
    in_reply_to       TEXT,
    acked_at          TEXT
);
INSERT INTO context_envelopes_new (
    id, source_session_id, target_session_id, summary, instructions,
    artifacts_json, git_context_json, created_at
)
SELECT
    id, source_session_id, target_session_id, summary, instructions,
    artifacts_json, git_context_json, created_at
FROM context_envelopes;
DROP TABLE context_envelopes;
ALTER TABLE context_envelopes_new RENAME TO context_envelopes;

CREATE INDEX idx_envelopes_source ON context_envelopes (source_session_id);
CREATE INDEX idx_envelopes_target ON context_envelopes (target_session_id);
CREATE INDEX idx_envelopes_run    ON context_envelopes (run_id);
CREATE INDEX idx_tasks_run        ON tasks (run_id);
CREATE INDEX idx_attempts_task    ON attempts (task_id);
CREATE INDEX idx_attempts_session ON attempts (session_id);
CREATE INDEX idx_runs_project     ON runs (project_id);
";

/// Run messages outlive the sessions that wrote and received them.
///
/// A worker's question must survive its tab closing and the startup purge,
/// and a message to a closed worker must not turn into a message to the human
/// controller, which is what a nulled target means. So the session columns
/// lose their foreign keys and keep the id as history. Handoff envelopes
/// (`run_id IS NULL`) keep their old lifecycle through a trigger, and run
/// envelopes go with their run.
pub const RUN_ENVELOPE_HISTORY: &str = "\
CREATE TABLE context_envelopes_new (
    id                TEXT PRIMARY KEY,
    source_session_id TEXT,
    target_session_id TEXT,
    summary           TEXT,
    instructions      TEXT,
    artifacts_json    TEXT NOT NULL,
    git_context_json  TEXT,
    created_at        TEXT NOT NULL,
    run_id            TEXT,
    task_id           TEXT,
    kind              TEXT,
    in_reply_to       TEXT,
    acked_at          TEXT
);
INSERT INTO context_envelopes_new
SELECT id, source_session_id, target_session_id, summary, instructions,
       artifacts_json, git_context_json, created_at, run_id, task_id, kind,
       in_reply_to, acked_at
FROM context_envelopes;
DROP TABLE context_envelopes;
ALTER TABLE context_envelopes_new RENAME TO context_envelopes;

CREATE INDEX idx_envelopes_source ON context_envelopes (source_session_id);
CREATE INDEX idx_envelopes_target ON context_envelopes (target_session_id);
CREATE INDEX idx_envelopes_run    ON context_envelopes (run_id);

CREATE TRIGGER envelopes_follow_session AFTER DELETE ON sessions
BEGIN
    DELETE FROM context_envelopes
     WHERE run_id IS NULL AND source_session_id = OLD.id;
    UPDATE context_envelopes SET target_session_id = NULL
     WHERE run_id IS NULL AND target_session_id = OLD.id;
END;

CREATE TRIGGER envelopes_follow_run AFTER DELETE ON runs
BEGIN
    DELETE FROM context_envelopes WHERE run_id = OLD.id;
END;
";

/// Indexes the foreign-key columns that a parent delete has to search.
///
/// Without them every deleted session or workspace scans `runs` and `attempts`
/// for its `ON DELETE SET NULL`, and every deleted task scans `task_deps` for
/// its cascade — once per row, so the startup session purge was quadratic.
pub const FOREIGN_KEY_INDEXES: &str = "\
CREATE INDEX idx_runs_controller_session  ON runs (controller_session_id);
CREATE INDEX idx_runs_integration_workspace ON runs (integration_workspace_id);
CREATE INDEX idx_runs_parent_attempt      ON runs (parent_attempt_id);
CREATE INDEX idx_attempts_workspace       ON attempts (workspace_id);
CREATE INDEX idx_task_deps_after          ON task_deps (after_task_id);
";

/// One-click commands a project runs in its workspaces.
///
/// `spec` is JSON for the `worktree_shares.strategy` reason: the probe, port,
/// dependencies and source are shapes nothing queries inside. `kind` is a tag
/// column like every other domain enum here. Labels are unique per project
/// ignoring case, because a palette entry and a chip name an action by label.
pub const PROJECT_ACTIONS: &str = "\
CREATE TABLE project_actions (
    id         TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    label      TEXT NOT NULL,
    command    TEXT NOT NULL,
    kind       TEXT NOT NULL,
    spec       TEXT NOT NULL,
    pinned     INTEGER NOT NULL,
    position   INTEGER NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX idx_project_actions_project ON project_actions (project_id);
CREATE UNIQUE INDEX idx_project_actions_label ON project_actions (project_id, label COLLATE NOCASE);
";

/// Forge Review runs and their findings: metadata only, never the diff, the
/// pack or the reviewer's transcript. `target` and `coverage` are JSON.
pub const REVIEWS: &str = "\
CREATE TABLE review_runs (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    target       TEXT NOT NULL,
    head_oid     TEXT NOT NULL,
    base_oid     TEXT,
    tier         TEXT NOT NULL,
    provider     TEXT NOT NULL,
    status       TEXT NOT NULL,
    stage        TEXT,
    summary      TEXT NOT NULL,
    score        REAL,
    verdict      TEXT,
    error        TEXT,
    session_id   TEXT,
    coverage     TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    finished_at  TEXT
);

CREATE INDEX idx_review_runs_workspace ON review_runs (workspace_id, created_at);

CREATE TABLE review_findings (
    review_id   TEXT NOT NULL REFERENCES review_runs(id) ON DELETE CASCADE,
    id          INTEGER NOT NULL,
    fingerprint TEXT NOT NULL,
    path        TEXT NOT NULL,
    line        INTEGER,
    end_line    INTEGER,
    severity    TEXT NOT NULL,
    category    TEXT NOT NULL,
    rule_id     TEXT,
    confidence  REAL NOT NULL,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL,
    evidence    TEXT NOT NULL,
    suggestion  TEXT,
    PRIMARY KEY (review_id, id)
);
";

/// Adds the preset column; migration 18 repairs the default for pre-preset runs.
pub const REVIEW_PRESET: &str =
    "ALTER TABLE review_runs ADD COLUMN preset TEXT NOT NULL DEFAULT 'estandar';";

/// Migration 17 defaulted pre-preset runs to a misspelled id; the built-in is `standard`.
pub const REVIEW_PRESET_STANDARD: &str =
    "UPDATE review_runs SET preset = 'standard' WHERE preset = 'estandar';";

/// A project's picture from its own checkout (`domain::Project::icon_image`).
/// Null for every existing project, which keeps drawing its glyph or initials.
pub const PROJECT_ICON_IMAGES: &str = "ALTER TABLE projects ADD COLUMN icon_image TEXT;";

/// The branch a run started on and each finding's lineage. A finding's
/// `resolved` counterpart is computed at read time and never stored.
pub const REVIEW_LINEAGE: &str = "\
ALTER TABLE review_runs ADD COLUMN branch TEXT;
ALTER TABLE review_findings ADD COLUMN lineage TEXT NOT NULL DEFAULT 'new';
";

/// 👍, 👎 and dismissals of findings, the only input to suppression. No foreign
/// key to the review tables: a dismissal outlives the run that pruning drops.
pub const REVIEW_FEEDBACK: &str = "\
CREATE TABLE review_feedback (
    review_id   TEXT NOT NULL,
    finding_id  INTEGER NOT NULL,
    project_id  TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    rule_id     TEXT,
    category    TEXT NOT NULL,
    severity    TEXT NOT NULL,
    reaction    TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (review_id, finding_id)
);

CREATE INDEX idx_review_feedback_project ON review_feedback (project_id, created_at);
";

/// Whether a dismissal still counts toward its rule's and `style`'s thresholds.
/// Lifting either suppression clears it and leaves the finding itself dismissed.
pub const REVIEW_FEEDBACK_COUNTED: &str =
    "ALTER TABLE review_feedback ADD COLUMN counted INTEGER NOT NULL DEFAULT 1;";

/// The tree a workspace review's working tree was written to: an oid, never
/// the diff itself.
pub const REVIEW_TREE: &str = "ALTER TABLE review_runs ADD COLUMN tree_oid TEXT;";

/// One row per spec run: its stage and metadata as JSON. The spec, plan, logs and report
/// stay on disk under `<forge home>/spec-runs/<id>/`.
pub const SPEC_RUNS: &str = "
CREATE TABLE spec_runs (
    id         TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    stage      TEXT NOT NULL,
    meta       TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX idx_spec_runs_project ON spec_runs (project_id);
";

/// A project's codebase graph, shared by its worktrees: rebuilt from the
/// checkout whenever `HEAD` moves, so losing it costs one rebuild.
pub const CODEBASE_GRAPH: &str = "
CREATE TABLE codebase_graph_nodes (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    id         BLOB NOT NULL,
    kind       TEXT NOT NULL,
    path       TEXT NOT NULL,
    name       TEXT NOT NULL,
    span_start INTEGER NOT NULL,
    span_end   INTEGER NOT NULL,
    line       INTEGER NOT NULL,
    end_line   INTEGER NOT NULL,
    lang       TEXT NOT NULL,
    signature  TEXT,
    git_oid    TEXT NOT NULL,
    PRIMARY KEY (project_id, id)
);

CREATE INDEX idx_graph_nodes_path ON codebase_graph_nodes (project_id, path);
CREATE INDEX idx_graph_nodes_git_oid ON codebase_graph_nodes (project_id, git_oid);
CREATE INDEX idx_graph_nodes_name ON codebase_graph_nodes (project_id, name);

CREATE TABLE codebase_graph_edges (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    src        BLOB NOT NULL,
    dst        BLOB NOT NULL,
    kind       TEXT NOT NULL,
    weight     INTEGER NOT NULL,
    PRIMARY KEY (project_id, src, dst, kind)
);

CREATE INDEX idx_graph_edges_dst ON codebase_graph_edges (project_id, dst);
";

/// Forge Review v2 on the existing rows: what a run drew, how many agents it
/// ran and in which answer format, and the hypothesis of the reviewer behind a finding.
pub const REVIEW_V2: &str = "
ALTER TABLE review_runs ADD COLUMN diagrams TEXT NOT NULL DEFAULT '[]';
ALTER TABLE review_runs ADD COLUMN auto_approvable INTEGER NOT NULL DEFAULT 0;
ALTER TABLE review_runs ADD COLUMN swarm_size INTEGER NOT NULL DEFAULT 1;
ALTER TABLE review_runs ADD COLUMN schema_version TEXT NOT NULL DEFAULT 'v1';
ALTER TABLE review_runs ADD COLUMN sandbox_run_id TEXT;
ALTER TABLE review_findings ADD COLUMN hypothesis TEXT;
ALTER TABLE review_findings ADD COLUMN kb_ref TEXT;
";

/// A project's review knowledge base: the stored files, as written by the
/// daemon or a person. `patterns.json` is one row per pattern.
pub const KB_ENTRIES: &str = "
CREATE TABLE kb_entries (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    file       TEXT NOT NULL,
    section    TEXT,
    content    TEXT NOT NULL,
    source     TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER
);

CREATE INDEX idx_kb_entries_project_file ON kb_entries (project_id, file);
";

/// One sandbox-checks run: its targets as JSON, the failing ones' names, and the
/// first failure's output tails. Never a full log.
pub const SANDBOX_RUNS: &str = "
CREATE TABLE sandbox_runs (
    id             TEXT PRIMARY KEY,
    review_run_id  TEXT REFERENCES review_runs(id) ON DELETE CASCADE,
    workspace_id   TEXT NOT NULL,
    targets_run    TEXT NOT NULL,
    targets_failed TEXT NOT NULL,
    stdout_excerpt TEXT,
    stderr_excerpt TEXT,
    exit_code      INTEGER NOT NULL,
    duration_ms    INTEGER NOT NULL,
    started_at     TEXT NOT NULL,
    finished_at    TEXT,
    error          TEXT
);

CREATE INDEX idx_sandbox_runs_review ON sandbox_runs (review_run_id);
";

/// Every agent session a multi-reviewer run launched, as a JSON list of ids: each one
/// must come back read-only after a restart, not only `session_id`'s.
pub const REVIEW_AGENT_SESSIONS: &str =
    "ALTER TABLE review_runs ADD COLUMN agent_sessions TEXT NOT NULL DEFAULT '[]';";

/// The `checks.toml` hash a person approved for each project; a run whose
/// file hashes otherwise records that hash instead of running anything.
pub const SANDBOX_APPROVALS: &str = "
CREATE TABLE sandbox_approvals (
    project_id  TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    file_hash   TEXT NOT NULL,
    approved_at TEXT NOT NULL
);

ALTER TABLE sandbox_runs ADD COLUMN unapproved_hash TEXT;
";

/// The paths a project's last graph build read from a dirty working tree: the
/// next build re-reads them, even after a restart and a revert left them clean.
pub const CODEBASE_GRAPH_DIRTY: &str = "
CREATE TABLE codebase_graph_dirty (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    path       TEXT NOT NULL,
    PRIMARY KEY (project_id, path)
);
";

/// The `StartReview` a run came from, as JSON, so a fix loop can start the same
/// review again; `NULL` for a run stored before it.
pub const REVIEW_REQUEST: &str = "ALTER TABLE review_runs ADD COLUMN request TEXT;";

/// A finding's reachability (its kind and trigger, `NULL` for a finding without one),
/// and the findings a run's reviewers proposed, which `GetReviewStats` divides by. The
/// count is also in `coverage`; this column is what a query may read.
pub const REVIEW_REACHABILITY: &str = "\
ALTER TABLE review_findings ADD COLUMN reachability TEXT;
ALTER TABLE review_findings ADD COLUMN reachability_trigger TEXT;
ALTER TABLE review_runs ADD COLUMN proposed INTEGER NOT NULL DEFAULT 0;
";

pub const REVIEW_DECISIONS: &str = "\
CREATE TABLE review_decisions (
    review_id TEXT NOT NULL,
    finding_id INTEGER NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    fingerprint TEXT NOT NULL,
    rule_id TEXT,
    category TEXT NOT NULL,
    severity TEXT NOT NULL,
    decision TEXT NOT NULL,
    reason TEXT,
    counted INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    PRIMARY KEY (review_id, finding_id)
);
CREATE INDEX idx_review_decisions_project ON review_decisions (project_id, created_at);
INSERT INTO review_decisions
SELECT review_id, finding_id, project_id, fingerprint, rule_id, category, severity,
       'false_positive', NULL, counted, created_at FROM review_feedback WHERE reaction = 'dismiss';
DELETE FROM review_feedback WHERE reaction = 'dismiss';
";

/// The full, ordered migration set. Appended to over time; never reordered.
#[must_use]
pub fn migrations() -> Migrations<'static> {
    Migrations::new(vec![
        M::up(INITIAL_SCHEMA),
        M::up(REFERENTIAL_ACTIONS),
        M::up(PROJECT_GROUPS),
        M::up(AGENT_PROFILES),
        M::up(PROJECT_ICONS),
        M::up(WORKSPACE_DISPLAY_NAMES),
        M::up(SESSION_LAUNCH_COMMAND),
        M::up(WORKTREE_SHARES),
        M::up(SESSION_BASE_COMMIT),
        M::up(PROFILE_CONFIG_DIR),
        M::up(WORKTREE_IGNORES),
        M::up(ORCHESTRATION),
        M::up(RUN_ENVELOPE_HISTORY),
        M::up(FOREIGN_KEY_INDEXES),
        M::up(PROJECT_ACTIONS),
        M::up(REVIEWS),
        M::up(REVIEW_PRESET),
        M::up(REVIEW_PRESET_STANDARD),
        M::up(PROJECT_ICON_IMAGES),
        M::up(REVIEW_LINEAGE),
        M::up(REVIEW_FEEDBACK),
        M::up(REVIEW_FEEDBACK_COUNTED),
        M::up(REVIEW_TREE),
        M::up(SPEC_RUNS),
        M::up(CODEBASE_GRAPH),
        M::up(REVIEW_V2),
        M::up(KB_ENTRIES),
        M::up(SANDBOX_RUNS),
        M::up(REVIEW_AGENT_SESSIONS),
        M::up(SANDBOX_APPROVALS),
        M::up(CODEBASE_GRAPH_DIRTY),
        M::up(REVIEW_REQUEST),
        M::up(REVIEW_REACHABILITY),
        M::up(REVIEW_DECISIONS),
    ])
}
