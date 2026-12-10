# Persistence

SQLite stores **metadata only** (ADR-009): projects, workspaces, sessions and
their graph, context envelopes, provider overrides and opaque app state. It
never stores the terminal stream — scrollback lives in bounded daemon memory —
and never stores runtime-only identifiers such as `terminal_id`.

Crate: `crates/persistence`.

## Database

- Path: `~/.forge-node/app.db` (`$FORGE_HOME/app.db` when set). A legacy
  install keeps `~/Library/Application Support/Forge/app.db` on macOS or
  `$XDG_DATA_HOME/forge/app.db` on Linux until `forge-daemon migrate-home`; the
  daemon integration tests use `Db::open_in_memory()`.
- `migrate-home` copies the file with `persistence::vacuum_into` (SQLite's
  `VACUUM INTO` on a read-only source), rewrites stored path prefixes with
  `Db::replace_path_prefix`, and `info` counts legacy rows through
  `managed_worktree_paths`, which opens the file read-only and never migrates it.
- Per-connection pragmas, set in `Db::init` (shared by `open` and
  `open_in_memory`): `journal_mode = WAL`, `synchronous = NORMAL` (deliberate under WAL),
  `busy_timeout = 5000` and `foreign_keys = OFF`; migrations then run; only afterwards is
  `foreign_keys = ON` set. The deliberate FK-off window exists because
  `REFERENTIAL_ACTIONS`, `ORCHESTRATION` and `RUN_ENVELOPE_HISTORY` rebuild
  tables, which foreign keys would block.
- One `Db` handle, owned by the daemon core and used under its lock, plus
  three side connections to the same file opened by `Db` so their writes never
  wait on that lock: `context_writer()` (envelope inserts, the terminal-title
  `UPDATE` after a pump, unread counts), `spec_run_store()` and
  `review_store()`. All access is synchronous `rusqlite`.

## Migrations (`migrations.rs`)

Versioned by `rusqlite_migration` through SQLite's `PRAGMA user_version`; no
`schema_version` table is created by hand. Rules:

- **Append only.** Add a new `M::up(...)` to `migrations()`; never edit or
  reorder an existing one, or already-migrated databases will diverge.
- `migrations()` is the order of record, and a migration's version is its
  1-based position there; each constant carries a doc comment saying why it
  exists. The sections below cover the ones whose shape is not obvious from
  the SQL. Three that are easy to miss: `ORCHESTRATION` (runs, tasks,
  attempts, the board, idempotency receipts, and the run/task/kind/reply/ack
  columns on `context_envelopes`), `RUN_ENVELOPE_HISTORY` (run messages
  outlive the sessions that wrote and received them; plain handoffs keep their
  lifecycle through triggers), and `FOREIGN_KEY_INDEXES` (the child columns a
  parent delete searches, so the startup session purge does not scan `runs`
  and `attempts` once per row). `SPEC_RUNS` stores rows only; see
  [spec-runs.md](spec-runs.md).
  Session activity is not a column. A restart reconciles live attempts to lost
  and an active run to interrupted before the socket is bound. Factory reset
  (`Db::reset`) deletes the application rows in one transaction and keeps the
  migrated schema.
- `PROJECT_ICONS` adds a nullable `projects.icon`, and null is what every
  existing project keeps: no icon means the UI draws initials, which is what it
  drew before the column existed. The column carries no `CHECK` — what makes a
  string usable as a mark is a Unicode question (`domain::is_valid_icon`) that
  SQLite cannot ask.
- `WORKSPACE_DISPLAY_NAMES` adds a nullable `workspaces.display_name` for the
  human label independent of the git branch; null keeps every existing row
  leading with its branch.
- `PROJECT_GROUPS` (v3) adds `project_groups (id, name, created_at)` and a
  nullable `projects.project_group_id` (`ON DELETE SET NULL`), so an existing
  project stays in the General section.
- `SESSION_LAUNCH_COMMAND` (v7) adds `sessions.launch_command`, the foreground
  command a shell was running, snapshotted on graceful shutdown so a restart
  re-runs it; null is a fresh shell.
- `SESSION_BASE_COMMIT` (v9) adds `sessions.base_commit`, resolved once when
  the session is created.
- `PROJECT_ICON_IMAGES` (v19) adds a nullable `projects.icon_image`, a picture
  from the project's own checkout; null keeps the glyph or initials.

## Worktree ignore policy (v11 — `WORKTREE_IGNORES`)

`worktree_ignores` stores `project_id`, `path`, `scope` and `created_at`, keyed
by `(project_id, path)`. Deleting a project cascades to its rules. `Exact`
rules are collected once the worktree vanishes; `Subtree` rules remain user
policy. See [worktrees.md](./worktrees.md) for adoption and removal semantics.

## Schema (v1 — `INITIAL_SCHEMA`)

```sql
projects          (id PK, name, root_path UNIQUE, git_root, created_at, last_opened_at)
workspaces        (id PK, project_id → projects, kind, path UNIQUE, branch,
                   managed_by_app, created_at)
sessions          (id PK, workspace_id → workspaces, kind, role,
                   parent_session_id → sessions, root_session_id, agent_provider_id,
                   user_title, terminal_title, last_state, last_exit_code,
                   created_at, ended_at)
context_envelopes (id PK, source_session_id → sessions, target_session_id → sessions,
                   summary, instructions, artifacts_json, git_context_json, created_at)
provider_overrides(provider_id PK, executable_path)
app_state         (key PK, value)
```

## Schema (v2 — `REFERENTIAL_ACTIONS`)

Migration 2 rebuilds `workspaces`, `sessions` and `context_envelopes` with
explicit referential actions, so deleting a row can no longer leave a dangling
reference or silently orphan a graph edge:

| Foreign key | Action |
|-------------|--------|
| `workspaces.project_id → projects` | `ON DELETE RESTRICT` |
| `sessions.workspace_id → workspaces` | `ON DELETE RESTRICT` |
| `sessions.parent_session_id → sessions` | `ON DELETE SET NULL` |
| `context_envelopes.source_session_id → sessions` | `ON DELETE CASCADE` |
| `context_envelopes.target_session_id → sessions` | `ON DELETE SET NULL` |

It also adds the indexes `idx_workspaces_project`, `idx_sessions_workspace`,
`idx_sessions_parent`, `idx_sessions_root`, `idx_envelopes_source` and
`idx_envelopes_target`.

Column conventions:

- IDs are the UUID string form; timestamps are RFC-3339 `TEXT`.
- Domain enums are stored as explicit, stable text tags (`kind`, `role`,
  `last_state`) written by the repository, not by `serde` — renaming a Rust
  variant is a schema change. `SessionRole::Custom(name)` is stored as
  `custom:<name>`.
- `SessionState::Exited { code, signal }` keeps `code` in `last_exit_code`;
  `signal` has no column and reloads as `None`. `Failed { reason }` reloads
  with a placeholder reason. Both are acceptable because live sessions are
  reconciled to `Orphaned` on startup anyway (below).
- `sessions` has **no `terminal_id` column** by design, and no
  `last_activity_at` one either: both are runtime state describing a PTY that
  cannot outlive the daemon. A loaded session's `last_activity_at` is its
  `ended_at`, else its `created_at`.
- `artifacts_json` / `git_context_json` are JSON blobs of the domain types.

## Schema (v4 — `AGENT_PROFILES`)

```sql
agent_profiles    (id PK, provider_id, name, executable_path, config_dir,
                   args_json, created_at)
                  UNIQUE (provider_id, name COLLATE NOCASE)
sessions          + agent_profile_id
```

Launch profiles, the saved form of a shell wrapper like
`CLAUDE_CONFIG_DIR=~/.claude-personal claude --model opus`. Four deliberate
choices:

- `provider_id` is **not** a foreign key: providers are descriptors in
  `crates/agents`, not rows.
- `args_json` is a JSON list, not a child table. Nothing queries inside it and
  its order is meaningful, because arguments are positional.
- `config_dir` is stored **as typed**, relative paths included: what a relative
  path is relative to is the launching user's home, which is a runtime fact and
  not a stored one (`domain::AgentProfile::resolve_config_dir`).
- `sessions.agent_profile_id` is **not** a foreign key either, and nothing
  cascades: a session in the history must survive the deletion of the profile
  that launched it. The GUI falls back to the provider's name.

Unlike sessions, profiles are user configuration and always survive a restart.
Migration 10 (`PROFILE_CONFIG_DIR`) is where `env_json` became this column: a
profile could set any variable it liked, what every real one set was the
provider's config directory, and the backfill keeps that one value.

## Schema (v8 — `WORKTREE_SHARES`)

```sql
worktree_shares   (id PK, project_id FK→projects ON DELETE CASCADE, path,
                   strategy, enabled, position, created_at)
                  UNIQUE (project_id, path)
```

Which files a project shares between its workspaces. Three choices,
for reasons that mirror `AGENT_PROFILES`:

- `strategy` is JSON (`{"kind":"clone"}`, `{"kind":"run","command":"pnpm
  install","timeout_secs":600}`), not a tag column: nothing queries inside it,
  and a `Run` rule carries a command and a budget rather than a name.
- `ON DELETE CASCADE`, unlike the bare `REFERENCES` of v1 that migration 2
  exists to correct: a removed project must not leave rules behind.
- `position` is rewritten from the order of the set the client sends. The GUI
  edits a list; the table records that list, not a client's opinion of what
  index each row should hold.

A project with **no** rows behaves exactly as before this migration: the
global `[worktrees] copy` / `setup_script` from `config.toml` is synthesised
into rules and applied. One engine, two sources — and a project with rules
ignores the global list entirely, because merging them would make it
impossible to remove an inherited entry.

## Schema (v15 — `PROJECT_ACTIONS`)

```sql
project_actions   (id PK, project_id FK→projects ON DELETE CASCADE, label,
                   command, kind, spec, pinned, position, created_at)
                  UNIQUE (project_id, label COLLATE NOCASE)
```

A project's one-click commands ([actions.md](./actions.md)). `spec` is JSON
for the `worktree_shares.strategy` reason: the `cwd`, single-instance flag,
readiness probe, port, dependencies and source are shapes nothing queries
inside. `kind` is a tag column like every other enum here. Labels are unique
ignoring case because a chip and a palette entry name an action by label. A
run's session (`SessionKind::Task`) is an ordinary `sessions` row; which action
it runs is runtime-only.

## Schema (v16 — `REVIEWS`, v20–v23, v25–v33)

```sql
review_runs     (id PK, workspace_id FK→workspaces ON DELETE CASCADE, target,
                 head_oid, base_oid, tier, preset, provider, status, stage, summary,
                 score, verdict, error, session_id, coverage, created_at,
                 finished_at, branch, tree_oid)
review_findings (review_id → review_runs ON DELETE CASCADE, id, fingerprint,
                 path, line, end_line, severity, category, rule_id, confidence,
                 title, body, evidence, suggestion, lineage)
                PRIMARY KEY (review_id, id)
review_feedback (review_id, finding_id, project_id FK→projects ON DELETE CASCADE,
                 fingerprint, rule_id, category, severity, reaction, created_at,
                 counted)
                PRIMARY KEY (review_id, finding_id), INDEX (project_id, created_at)
```

A Forge Review run and its validated findings ([review.md](./review.md));
`REVIEW_PRESET` adds the resolved preset, and `REVIEW_PRESET_STANDARD` corrects
the id it defaulted pre-preset runs to. `target` and `coverage` are JSON like
`project_actions.spec` — nothing queries inside them. The diff, the pack and the
reviewer's transcript are never stored. A run outlives a daemon restart as
metadata; runs left `Queued`/`Running` are reconciled to `Interrupted`, because
the reviewer process they named cannot survive. With `sessions.persist_history`,
the reviewer's session row is kept `Orphaned`; startup seeds the read-only set
from these runs, so restarting it cannot turn a review into a writable session.
Pruning keeps a run while that session row exists, which is what keeps the
identification available.

`REVIEW_LINEAGE` (v20) adds the branch a run started on and each finding's
`new`/`persisting` mark; the previous run's `resolved` findings are computed
at read time, never copied. `REVIEW_FEEDBACK` (v21) holds 👍, 👎 and
dismissals. It has no foreign key to the review tables on purpose: a dismissal
outlives the run pruning drops, because suppressions are derived from these
rows (`review::suppressions`) and never stored. `Finding.reaction` is read from
it, not a findings column. `REVIEW_FEEDBACK_COUNTED` (v22) adds
`counted`: lifting a rule's or `style`'s suppression clears it on the dismissals
behind it, so they stop counting while each finding stays dismissed.
`REVIEW_TREE` (v23) adds `tree_oid`, the oid of the tree a workspace run's
working tree was written to; the diff itself is still never stored.

### Forge Review v2 (v25–v33)

```sql
codebase_graph_nodes (project_id FK→projects ON DELETE CASCADE, id BLOB, kind, path,
                      name, span_start, span_end, line, end_line, lang, signature,
                      git_oid, PRIMARY KEY (project_id, id),
                      INDEX (project_id, path), (project_id, git_oid), (project_id, name))
codebase_graph_edges (project_id FK→projects ON DELETE CASCADE, src, dst, kind, weight,
                      PRIMARY KEY (project_id, src, dst, kind), INDEX (project_id, dst))
codebase_graph_dirty (project_id FK→projects ON DELETE CASCADE, path,
                      PRIMARY KEY (project_id, path))
review_runs     + diagrams (JSON, '[]'), auto_approvable, swarm_size (1, read as `reviewers`),
                  schema_version ('v1'), sandbox_run_id, agent_sessions (JSON, '[]'),
                  request (JSON), proposed (0)
review_findings + hypothesis, kb_ref, reachability, reachability_trigger
kb_entries      (id PK, project_id FK→projects ON DELETE CASCADE, file, section,
                 content, source ('daemon' | 'user'), created_at, expires_at)
sandbox_runs    (id PK, review_run_id FK→review_runs ON DELETE CASCADE (nullable),
                 workspace_id, targets_run (JSON), targets_failed (JSON names),
                 stdout_excerpt, stderr_excerpt, exit_code, duration_ms,
                 started_at, finished_at, error, unapproved_hash)
sandbox_approvals (project_id PK FK→projects ON DELETE CASCADE, file_hash,
                   approved_at)
```

`CODEBASE_GRAPH` (v25) is one graph per project, shared by its worktrees and
keyed by its own node hashes, so the primary key carries the project; a line
range is stored beside the byte span because the pack cites `path:line`. The
whole graph carries the `git_oid` it was last brought to. Losing it costs a
rebuild. `REVIEW_V2` (v26) adds the v2 run and finding fields with defaults that
read an old row as a v1, single-reviewer run. `KB_ENTRIES` (v27) holds the
stored knowledge-base files, one row per pattern; `learned-rules.md` and
`false-positives.json` are never stored. `SANDBOX_RUNS` (v28) keeps a sandbox-checks run's
targets and output tails, never a full log; a manual run has no review. `REVIEW_AGENT_SESSIONS` (v29) adds
`review_runs.agent_sessions`, a JSON list of every reviewer's session id:
startup's read-only set and the prune's keep rule read it beside `session_id`.
`SANDBOX_APPROVALS` (v30) keeps the SHA-256 of the `checks.toml` a person
approved per project, and `sandbox_runs.unapproved_hash`, the hash of a file
that did not run because it was not that one.
`CODEBASE_GRAPH_DIRTY` (v31) keeps the paths a project's last graph build read
from a dirty working tree, replaced in the build's own transaction, so the next
build re-reads them even after a restart and a revert left them clean.
`REVIEW_REQUEST` (v32) keeps the `StartReview` a run came from, as JSON.
`REVIEW_REACHABILITY` (v33) adds a finding's `reachability` kind tag and its
`reachability_trigger`, both `NULL` for a finding without one, and
`review_runs.proposed`, the findings the reviewers proposed: it is also in
`coverage`, but `GetReviewStats` divides by it and nothing queries inside that
JSON.

## Repositories (`repositories/`)

One repository per table, obtained from the handle: `db.projects()`,
`db.project_groups()`, `db.workspaces()`, `db.sessions()`, `db.context()`,
`db.orchestration()`, `db.provider_overrides()`, `db.agent_profiles()`,
`db.shares()`, `db.ignores()`, `db.actions()`, `db.app_state()`, plus three
handles on their own connections: `db.context_writer()` for the writes made
outside the core lock (above), `db.spec_run_store()` for `spec_runs`, and
`db.review_store()` for the review, codebase-graph, knowledge-base and sandbox
tables. Each maps every domain field to
and from its columns; the daemon loads all rows into memory at startup and
writes through on every mutation (`upsert`/`delete`).

## Startup reconciliation

A PTY never survives the daemon, so every session row a new daemon finds is
already dead. `sessions.persist_history` picks what that means, before any
state is loaded:

```sql
-- persist_history = false (default), Db::purge_sessions
DELETE FROM sessions

-- persist_history = true, Db::reconcile_orphaned
UPDATE sessions SET last_state = 'Orphaned', ended_at = now
WHERE last_state IN ('Starting', 'Running')
```

The default drops the history: without it the tree grows a pile of dead
sessions nobody restarts, one per app run. Handoff envelopes (`run_id IS NULL`)
go with their source session and lose their target; run messages survive the
sessions that wrote or received them and are removed with their run. Projects,
workspaces, provider overrides and app state are untouched.

With the flag on, a session that was live comes back `Orphaned` and the user can
`RestartSession` it (fresh terminal, no scrollback) or close it. Reconciliation
is the only legitimate writer of `Orphaned`.

## What is *not* persisted

| Data | Where it lives instead |
|------|------------------------|
| Terminal grid, scrollback | daemon memory, bounded by `terminal.scrollback_lines` |
| `TerminalId`, process group, PTY handles | `TerminalRuntime` in the daemon core |
| Detection results | in-memory daemon cache (`Inner.detections`); recomputed at startup |
| Resolved login-shell environment | cached in the daemon for its lifetime |
| Client subscriptions, "behind" flags | `daemon/src/registry.rs` |
| Workspace status, editor metadata, session activity, pull-request state and merge context, diffs, rebase state, file/search views | computed on demand; `Default`/`None` on load (see [domain.md](./domain.md)) |
| Session transcript and agent conversation | read on request from the daemon's grid (`GetSessionTranscript`) or the provider's own transcript (`GetSessionConversation`) |
| GUI layout | opaque `app_state` key/values (the daemon never interprets them) |

## Tests

`crates/persistence/src/tests.rs`: migrations apply cleanly, each repository
round-trips every field, foreign keys are enforced, deleting a session cascades
to its context envelopes, `reconcile_orphaned` only touches live states,
`purge_sessions` clears the graph and its envelopes but keeps the workspace, and
one on-disk case proves the database survives a reopen. `db.rs` carries a
further test for the pragmas themselves. Do not hand-maintain a count here —
`cargo test -p persistence` is the source of truth.
