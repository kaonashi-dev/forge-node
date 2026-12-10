# Domain model

The `domain` crate is the contract every other crate builds on. It depends only
on `serde`, `serde_json`, `uuid`, `time`, `thiserror` and `compact_str`. It does validation
and the pure orchestration policy, and no I/O: no Git, no PTY. Everything in it is
`Serialize + Deserialize` so the same values travel over IPC, live in the
daemon's memory and map to SQLite columns.

Source: `crates/domain/src/`.

## Glossary

| Term | Meaning |
|------|---------|
| **Project group** | A named organizational container shown as a "Workspace" in the sidebar. It groups projects but has no path and never runs sessions. |
| **Project** | A directory the user added. May or may not be a Git repo. |
| **Workspace** | A directory where sessions actually run: the main checkout *or* a Git worktree. The main checkout is never a special case. |
| **Session** | A unit of work — a shell, agent CLI or editor — and a node of the session graph. Metadata survives daemon restarts only with `sessions.persist_history = true`; no live process survives. |
| **Terminal** | The live PTY + VT engine behind a session. Runtime-only; a `TerminalId` is regenerated on every spawn/restart and never persisted. |
| **Agent provider** | A coding-agent CLI (`claude`, `opencode`, `cursor`). Described declaratively by an `AgentDescriptor`. |
| **Session graph** | Logical parent/child relationships between sessions (a session can spawn sessions). Independent of the OS process tree. |
| **Context envelope** | An explicit, persisted hand-off of context, delivered to an existing session or used to seed a child. See [session-context.md](./session-context.md). |
| **Managed worktree** | A worktree Forge created itself (`managed_by_app = true`). Only these are ever removed from disk. |
| **Run** | One orchestration objective, controller, integration workspace, and board. See [orchestration.md](./orchestration.md). |
| **Task** | A unit of work inside a run, with dependency edges. |
| **Attempt** | One assignment of a task to a session. Only an explicit report settles it. |
| **Board** | The run-scoped versioned JSON map (`RunState`). |
| **Controller** | The session allowed to accept, reject, integrate, and cancel. A human caller has no session. |
| **Review run** | One Forge Review of a workspace's change or a pull request (`ReviewRun`, `Finding`, in `review.rs`). See [review.md](./review.md). |
| **Spec run** | A spec, its plan, its coder rounds and its report, gated by a person (`spec_run/`). See [spec-runs.md](./spec-runs.md). |

## Identifiers (`ids.rs`)

- `ProjectGroupId`, `ProjectId`, `WorkspaceId`, `SessionId`, `TerminalId`, `ClientId`,
  `ContextId`, `RunId`, `TaskId`, `AttemptId`, `ShareRuleId`, `ProjectActionId`, `ReviewId`,
  `SpecRunId` are newtypes over **UUID v7**. v7 is time-ordered, so sorting by
  id gives creation order for free (sidebar ordering, session lists).
- `AgentProfileId` is a UUID v7 too: a launch profile is a saved row
  the user can rename, so its identity cannot be its name.
- `AgentProviderId` is a plain string (`"claude"`, `"cursor"`, …) so
  descriptors and overrides can key on a stable, human-readable value.
- `Timestamp` wraps `time::OffsetDateTime` in UTC and serializes as RFC-3339;
  the same string is what SQLite stores.

## Entities

```
ProjectGroup 1 ──< Project 1 ──< Workspace 1 ──< Session
                       │                              │
                       │                              └── terminal_id (runtime only)
                       └── project_group_id is optional (General when absent)
```

### `ProjectGroup`

A `ProjectGroup` is organizational only. The UI calls it a Workspace because
that is the user-facing collection of related projects; the existing
`Workspace` domain entity keeps its execution-specific meaning as a checkout or
Git worktree. Deleting a group leaves its projects intact and moves them to
General through `ON DELETE SET NULL`.

### `Project`

| Field | Notes |
|-------|-------|
| `project_group_id` | Optional organizational parent; `None` appears under General. |
| `root_path` | Canonicalized absolute path; unique across projects. |
| `git_root` | `None` for non-Git directories — the project is still valid, worktree actions are simply disabled. |
| `name` | Defaults to the basename; user-editable via `RenameProject`. |
| `icon` | The glyph the user picked to stand for the project, set via `SetProjectIcon`. `None` — where every project starts — means the UI draws the project's initials. An opaque string, not an enum of known icons: the point is that the mark is the user's to choose. `domain::is_valid_icon` is the shared rule for what can be stored (one drawable mark, no whitespace, at most `MAX_ICON_CHARS`), and both the GUI and the daemon apply it. |
| `icon_image` | A path relative to `root_path` (the project's favicon or app icon), set via `SetProjectIconImage`. Drawn instead of `icon` while it reads and decodes; `icon` stays the fallback. `domain::is_icon_image_path` is the shared rule for what can be stored. |

### `Workspace`

| Field | Notes |
|-------|-------|
| `kind` | `Main` (main checkout or plain directory) or `GitWorktree`. `#[non_exhaustive]` — a remote kind is anticipated. |
| `path` | Unique across workspaces. |
| `branch` | `None` when detached/unborn or not Git. |
| `display_name` | Optional human label, independent of the branch. When set, the sidebar leads with it and keeps the branch as a secondary line. Cleared by `RenameWorkspace`. |
| `managed_by_app` | `true` only for worktrees Forge created. Gate for any on-disk removal. |
| `status` | `WorkspaceStatus { dirty, head, ahead, behind, measured_at }`. **Runtime-only**, like `Session::terminal_id`: never a column, and `Default` (unmeasured) on load. `measured_at: None` means "nobody has looked", which the sidebar draws as nothing rather than as "clean". `head` is the commit HEAD points at (`None` before the first commit or unmeasured): the "the checkout moved" signal — a `git pull` rewrites it while leaving `branch` unchanged, and the GUI re-reads the file tree and diff when it differs from last time. |

### `BranchRef`

What the branch picker lists. Reported by the daemon on every `ListBranches`,
never cached: a stale row is then a stale answer to an old question rather than
a wrong model.

| Field | Notes |
|-------|-------|
| `name` | Short name, with neither `refs/heads/` nor the remote prefix. `feature/auth` for both a local branch and `origin/feature/auth`. |
| `scope` | `Local`, or `Remote { remote }`. `#[non_exhaustive]`. |
| `upstream` | What a local branch tracks (`origin/main`). Always `None` for a remote ref — one *is* an upstream. |
| `committed_at` / `subject` | Tip commit date (the list's sort key, newest first) and subject line. |
| `checked_out_in` | The workspace already holding this branch, if any. Git refuses a second checkout, so the picker offers such a row disabled, naming the worktree, instead of letting the user hit a `Conflict`. |

`start_point()` gives the ref to branch from: the bare name for a local branch,
`origin/<name>` for a remote one — which is what makes git configure the
upstream by itself.

### `Session` (ADR-010)

| Field | Notes |
|-------|-------|
| `kind` | `Shell`, `Agent`, `Editor` or `Task`. Editors own unsaved buffers and are unconditionally exempt from idle stopping. A `Task` runs a project action's command and ends with it ([actions.md](./actions.md)). |
| `role` | `Generic` by default; `Orchestrator`, `Planner`, `Researcher`, `Executor`, `Reviewer`, `Tester`, `Custom(String)` are tags for the future orchestrator and carry no behavior today. |
| `parent_session_id` / `root_session_id` | The graph. Roots have `parent = None` and `root == id`. |
| `terminal_id` | `Some` only while a PTY exists. `None` in `Failed`/`Orphaned` and while a restart is pending. |
| `agent_provider_id` | `Some` for `Agent` sessions. |
| `agent_profile_id` | `Some` when the session was launched from a profile. Kept even after that profile is deleted: the row is history, and the GUI falls back to the provider's name. |
| `title` | `SessionTitle { user, terminal }`; see the title rule below. |
| `state` | The state machine below. |
| `last_activity_at` | Last PTY output or input. **Runtime-only**, like `terminal_id`: never a column, and reconstructed as `ended_at` (else `created_at`) on load. `idle_for(now)` reads it; `age(now)` reads `created_at`; see the idle policy below. |
| `editor` | Buffer metadata for an `Editor` session (`EditorState`: path, caret, dirty/read-only, viewport, find, `conflict` flag); `None` for every other kind. **Runtime-only**: never a column, `None` on load. |
| `launch_command` | Foreground command a shell session was running, so a restart re-runs it; `None` is a fresh shell. |
| `base_commit` | The commit the session started from, resolved once with `git rev-parse HEAD` at creation; `None` when there was no HEAD. Persisted (migration 9), unlike `terminal_id`. |
| `action` | The project action a `Task` runs: id, copied label, resolved port, readiness. **Runtime-only**, like `terminal_id`; cleared when the action is deleted. |
| `activity` | `AgentActivity { state, since, evidence }`: the last word from a provider hook or typed input. **Runtime-only**, like `last_activity_at`; `ActivityState` is `Unknown` / `Starting` / `Working` / `Waiting` / `Idle`. Silence does not change it. `evidence` (`Hook` / `Question` / `Input` / `Exit`) says why it last changed; a `Question` keeps the session `Waiting` while the person types the answer, and only the agent's own report closes it. |
| `background` | `true` for a session the daemon launched for its own errand (the pull-request drafter of `OpenPullRequestWithAgent`), which clients keep out of tabs and the session tree. **Runtime-only**, like `terminal_id`: `false` on load. |

#### State machine

```
            ┌──────────────────────────────────────────┐
            │                                          │
  Starting ──► Running ──► Exited { code, signal }      │
     │                 └─► Orphaned                     │  RestartSession
     └──► Failed { reason }                             │
                                                        │
  Exited | Failed | Orphaned ───────────────────────────┘
```

`SessionState::can_transition_to` is the single validator; the daemon calls it
before every mutation. Derived predicates:

- `is_active()` — `Starting | Running`. `CloseSession` is **rejected** in these
  states; the client must `KillSession` first.
- `is_terminal()` — `Exited | Failed | Orphaned`. Only these accept
  `RestartSession`.

There is no separate "exited" event: exit code/signal ride on
`SessionState::Exited`, and every change is delivered as one
`DaemonEvent::SessionUpdated`.

`Orphaned` is set by the daemon at startup for any session that was
`Starting`/`Running` when the previous daemon died — a PTY never survives the
daemon. It only appears when `sessions.persist_history` is on; the
default drops those rows instead of keeping them.

#### Idle and age

Two clocks describe a live session, and they answer different questions:

- `idle_for(now)` — since `last_activity_at`: **nobody is using it**. Any
  terminal output or input resets it.
- `age(now)` — since `created_at`: **open for too long**. It keeps growing while
  the session is busy.

The daemon bumps `last_activity_at` at most once a second per terminal and never
writes it to SQLite; `crates/daemon/src/idle.rs` turns the two clocks plus
`[sessions]` config into a warn/stop verdict. Inactivity can warn and (opt-in)
stop; age only ever warns.

#### Title rule

`SessionTitle::resolve(fallback)` returns, in order: the user title set via
`RenameSession`, else the latest OSC 0/2 title reported by the terminal, else
the caller's fallback (`"Shell"` or the provider display name).

#### Graph rules (enforced in the daemon, `core.rs`)

- A child must belong to the **same project** as its parent (another workspace
  of that project is fine).
- No cycles; depth is capped at `MAX_GRAPH_DEPTH = 8` (root is depth 1).
- Closing a session **re-parents its children to the grandparent** and
  recomputes their `root_session_id`; the graph is never torn down by closing a
  middle node.
- The graph is *logical*. Process-level cleanup is handled separately by
  signaling the whole process group (see [terminal.md](./terminal.md)).

### `ChildWorkspacePolicy`

Where a child created via `CreateChildSession` runs:

- `SameWorkspace` — the parent's workspace.
- `NewManagedWorktree { branch_hint, base }` — Forge creates a worktree first.
- `ExistingWorkspace(WorkspaceId)` — any workspace of the same project.

### `ContextEnvelope`

`source_session_id: Option<SessionId>` (`None` when a human with no session sent
it), optional `target_session_id`, `summary`, `instructions`,
`artifacts: Vec<ContextArtifactRef>` (kinds: `Text`, `Plan`, `Review`,
`FileReference`, `DiffReference`, `CommitReference`, `TerminalExcerpt`,
`StructuredJson`) and an optional `GitContextRef { repo_path, branch, commit }`.
A run-scoped envelope also carries `run_id`, `task_id`, `kind` (`Message` /
`Question` / `Answer` / `Feedback` / `Pointer`), `in_reply_to` and `acked_at`;
all absent on a plain handoff.

How envelopes are created, delivered, listed, and how agents call the same
surface from a PTY: [session-context.md](./session-context.md).

### `ExternalAgentSession` (`external.rs`)

A read-only agent run **the daemon never launched**, recovered from the CLI's
own transcript on disk. It is not a node of the session graph: no PTY, no
lifecycle, no row in the database. `GetSnapshot` serves discovery through a
10-second cache keyed on the scanned roots and profile directories. Results
can be stale until expiry or invalidation; see
[agents.md](./agents.md#discovered-history).

| Field | Meaning |
|-------|---------|
| `session_id` | the provider's own id, stable across snapshots so the GUI can key cards on it |
| `project_id` / `workspace_id` | where the run happened. `workspace_id` is `Some` when the recorded directory is one Forge tracks — that is what lets the history panel scope to a single worktree |
| `provider` | slug (`claude`, `opencode`); drives the glyph and label |
| `title` | the provider's generated title, else the first user prompt, else the id |
| `branch` | the Git branch recorded in the transcript, when it records one |
| `preview` / `model` | the agent's last readable message, folded to one paragraph, and the model that wrote it |
| `message_count` / `subagent_count` | conversation turns (tool traffic excluded) and subagent runs spawned |
| `transcript_path` | the file, for the GUI to open when the run cannot be resumed |
| `started_at` / `last_activity` | first and last recorded activity, falling back to the file's mtime |
| `profile_id` | the account whose config directory the transcript was read from; `None` is the provider's default account, and a resume must launch with it |
| `store` | `File` or `SharedDatabase` (opencode ≥ 1.17): whether `transcript_path` belongs to this run alone, which is what makes deleting one run safe |

`ExternalSessionEntry { session, live }` is what `ListExternalSessions` answers:
the same run plus whether a process still owns it, `None` when Forge cannot
tell (the provider keeps no registry of its processes, or the account's was too
large to read whole).

### `SessionConversation` (`session.rs`)

A Forge agent session's conversation as chat turns, read off the provider's own
transcript by `GetSessionConversation`. **Runtime-only** like `WorkspaceDiff`:
no column, no migration, no `Store` field, never broadcast. Only the transcript
*path* is remembered, in `daemon::conversation`, so a run whose process has
exited stays readable. `available: false` means Forge cannot read this
provider's conversation, or none is written yet, which is not the same as an
empty conversation.

| Field | Meaning |
|-------|---------|
| `turns` | oldest first; a `User` turn is a typed prompt, an `Agent` turn every assistant record until the next one, with one `tools` line per tool call |
| `truncated` | older turns, part of the newest turn, a turn's older tool lines, or unreadable records were left out |

### `PullRequest` (`pull_request.rs`)

An open pull request read from a forge host. Like `ExternalAgentSession` it is
**cached remote data, never authoritative**: no table, no migration, no row that
can outlive the truth. The daemon rebuilds the whole set on `RefreshPullRequests`
and serves the last one — unchanged — from `GetSnapshot`, so a snapshot never
waits on the network.

| Field | Meaning |
|-------|---------|
| `project_id` | the Forge project whose remote produced it, or `None` for a personal search hit in a repository Forge does not track |
| `repository` / `host` | `owner/name` and the forge hostname; together with `number` they are the row's identity |
| `title` / `body` / `body_truncated` | the description is capped at `git_service::MAX_PR_BODY` (4000 bytes, cut on a UTF-8 boundary) — the panel shows it as context, and the browser has the rest |
| `url` | where the ↗ action goes |
| `author` / `base_ref` / `head_ref` / `is_draft` | the header line of a card |
| `review_decision` | `Approved` / `ChangesRequested` / `ReviewRequired`, `None` when the host reports none |
| `labels` / `assignees` / `review_requests` | as the host lists them; logins are raw, never compared in the GUI |
| `additions` / `deletions` / `changed_files` / `comment_count` | the size hints on a card |
| `relations` | `PullRequestRelations { assigned, review_requested, authored }`, derived **in the daemon** from the same response's `viewer.login`. The GUI filters on `is_mine()` and never compares account names itself — the same rule that keeps provider knowledge inside `crates/agents`. |

`PullRequestState` is what actually travels: the pull requests plus `viewers`
(one login per queried host, so the panel can say *which* account answered),
`sources` (why a project contributed nothing — `NoGitRepository`, `NoRemote`,
`UnsupportedHost`, `InvalidRemote`, `Failed`), `failures` (per-repository errors
that did not sink the rest), `error` (set only when every host failed) and
`project_id` (the project a scoped `RefreshPullRequests` was narrowed to, `None`
for every project).
A host is eligible when it is `github.com` or is listed in
`[github] enterprise_hosts`: remote-URL syntax alone cannot tell GitHub
Enterprise from GitLab, so it is never guessed.

### `ReviewRecipe` (`pr_review.rs`)

What to ask an agent for when reviewing someone else's pull request.
The sibling of the pull-request prompt (`pr_task.rs`), and deliberately not the
same thing: that prompt is about your own work on the way to *opening* a pull
request, a recipe is about one that already exists.

Built-in recipes live in code like the agent descriptors do, and travel with
the launch: no table, no migration, no daemon state. `compose_review_prompt`
joins the recipe, the `gh` commands that reach the pull request, a small
identity block, and whatever the user added.

| Field | Meaning |
|-------|---------|
| `id` | stable key, for remembering the last choice — `builtin_recipes()` is the list of record |
| `name` / `detail` | what the menu entry says, and one line on what picking it does |
| `body` | the wording sent before the context; empty for `custom`, which is the user's own text and nothing else |
| `explainer` | the answer is one HTML page at `explainer_path` (`$TMPDIR/forge-show-me/`), outside every checkout, published as a Claude artifact when the agent has a tool for it and opened locally otherwise; the closing rules then name that file as their one exception |

The prompt is the guard: the launch is an ordinary writable session, so any
agent and profile can run it. `READ_ONLY_RULES` closes every prompt, after
anything the user added, and overrides it — no edits, commits or pushes, and
nothing posted to GitHub; findings stay in the session.

The "Show me" recipe, adapted from HumanLayer's `show-me` skill, is the one
explainer: it draws the change (file tree, call flow, types, diagrams) instead
of judging it, and the pull-request view opens the dialog with it preselected.

### `MergeContext` (`pr_merge.rs`)

What a merge message is drafted from, read from the host by
`GetPullRequestMergeContext` when the merge dialog opens. Runtime-only like
`PullRequest`: it travels in `PullRequestMergeContextRead` and is stored nowhere.

| Field | Meaning |
|-------|---------|
| `title` / `body` / `author` | the pull request's own; `author` is the login whose commits earn no co-author trailer |
| `head_oid` | the head the message was drafted against; `MergePullRequest` sends it back and the host refuses the merge if the head moved |
| `commits` / `commits_total` | the commits read (`MergeCommit { headline, body, authors }`), and how many the pull request has, which is more when the read was capped |

`compose_merge_message` drafts `Title (#N)`, the bullets under the body's
"Summary" heading (else its commits' headlines, merge and fixup commits left
out) and the `Co-authored-by` trailers `CoAuthors` keeps. The GUI drafts it and
the person edits it; the daemon only validates what `MergePullRequest` sends.
`MergeMethod` is `Squash` (the default), `Merge` or `Rebase`, and a rebase
carries no message.

### `WorkspaceDiff` (`diff.rs`)

One checkout's uncommitted changes, a unified patch per file. Runtime-only for
the same reason as `PullRequest` and `Workspace::status`: it describes a working
tree at one instant, and a stored copy would describe one that no longer exists.
It is computed on demand by `GetWorkspaceDiff` and never broadcast — a diff is a
view one client asked for, not shared state.

| Field | Meaning |
|-------|---------|
| `workspace_id` / `branch` | which checkout, and the branch it is on when not detached |
| `files` | changed paths in git's own order |
| `truncated` | files, or one file's patch, were left out of the answer |

### `RebaseState` (`rebase.rs`)

What one checkout's stopped rebase, merge, cherry-pick or revert looks like right
now. **Runtime-only** like `WorkspaceDiff`: no column, no migration, no `Store`
field — which paths are still unmerged is a question only the index can answer,
and an answer out of a database would describe a resolution the user finished ten
minutes ago. Fields: `operation: Option<SequencerOp>` (`Rebase` / `Merge` /
`CherryPick` / `Revert`), `head`, `branch`, `onto`, `step` / `total`,
`conflicts: Vec<ConflictFile>` (`path` plus git's porcelain `XY`, empty once every
path is staged) and `truncated`. Answers `GetRebaseState`, `ContinueRebase` and
`MarkConflictResolved`.

### `FileTree` / `FileContents` / `ImageContents` / `SearchResults` (`file.rs`)

Workspace filesystem views for the in-app editor (ADR-012). Runtime-only like
`WorkspaceDiff`: computed on demand by `ListFiles` / `ListDirectory` / `ReadFile` /
`ReadImage` / `SearchFiles`, never stored, never broadcast. `DirectoryListing` is
the immediate-children answer (`path`, `entries`, `truncated`) and follows the
same rule. `ImageContents.data` is base64
because image bytes travel as text in the shared wire type, where a byte array
would cost roughly three times the bytes in JSON. `FileContents.revision` is the optimistic-
concurrency token `WriteFile` must present back. `SearchResults.query` echoes
what was asked: the daemon answers with the correlated
`Response::SearchResults`, but the GUI's workbench re-broadcasts it as
`workbench:search` with no request id, so `query` is the only thing that tells a
second lookup from the first one's answer.

`SearchKind::Content` is a fixed-string find (`git grep -F`): typed project
search, not a regex. `SearchKind::Definition` is not a content search with a
crafted pattern. The
service greps for the bare word (`git grep -w -F`, so a symbol from a click can
never become a regex) and keeps the lines whose *shape* declares it — a
declaring keyword before the name, a binding keyword, or a bare signature that
opens a block. It is a heuristic, and the GUI presents several answers rather
than choosing one.

Each `DiffFile` carries `path`, `status` (`Added` / `Modified` / `Deleted` /
`Conflicted`, the last one unmerged; `Added`/`Deleted` are decided by the
*worktree* column of `git status` so a staged-then-deleted path reads as gone),
`additions` / `deletions`, `binary`, and the `patch` itself.
A patch that breaks a budget is dropped **whole** and flagged `truncated`: half a
patch is not a patch, and a viewer that rendered one would show a lie.

## Agent runtime types (`agent.rs`)

| Type | Role |
|------|------|
| `AgentDescriptor` | Declarative provider definition: `binary_candidates` (in preference order), `default_args`, `version_probe`, `capabilities`, `config_dir`, `usage_source`, and how it spells `resume`, `prompt`, `review`, `structured_review`, `model` and `effort`. Owned `String`s so it can travel over IPC and support custom agents later. |
| `AgentProfile` | A named way to start a provider: `provider_id`, `name`, optional `executable`, optional `config_dir`, `args`. `resolve_config_dir` is what makes a relative directory absolute — against the launching user's `$HOME`, never the daemon's working directory. |
| `ConfigDirSpec` | How a provider is pointed at a profile's directory, as data: the variables it is written to (two for OpenCode, which splits configuration from credentials) and one line of help. `None` on a descriptor means the provider has no such switch. |
| `VersionProbe` | `args` (`--version`), optional `expect_substring` to reject look-alike binaries, `timeout_ms`. |
| `AgentCapabilities` | `interactive_tui`, `supports_initial_prompt` — informational. `supports_resume` restates whether the descriptor carries a `ResumeStyle`; `supports_review` whether it carries a `ReviewStyle`. |
| `ResumeStyle` | How a provider re-enters an earlier session of its own: `Flag { flag }` (`claude --resume <id>`). `None` on the descriptor means its history is read-only. |
| `PromptStyle` / `ReviewStyle` | How an initial prompt is passed (`Positional` or `Flag { flag }`), and the flags plus the provider's own name for its read-only mode. |
| `StructuredReviewStyle` | What a Forge Review reviewer launch needs: the session-id and add-dir flags, and `skill_tool`, how the agent loads a skill by name (`None` for a provider without skills, whose reviews leave them out). |
| `FlagSpec` / `EffortSpec` | How a model and an effort level are passed; `EffortSpec.allowed` lists the levels. |
| `DetectionResult` / `DetectionStatus` | `Installed { executable, version }`, `NotFound`, `Rejected { candidate, reason }`, `ProbeTimeout`. |
| `ResolvedEnvironment` | The login-shell environment resolved once by the daemon (`EnvSource::LoginShell` or `ProcessFallback`). |
| `LaunchAgentRequest` | `provider_id`, `cwd`, `extra_args`, `executable_override`, `resume_session_id`, `initial_prompt`, `read_only`, `options` (`AgentLaunchOptions { model, effort }`), `structured_review`. |
| `SpawnSpec` | Fully resolved `program`, `args`, `cwd`, and a **complete** `env` (not an overlay — the PTY launch clears the inherited environment first). |
| `PtySize` | `cols`, `rows` plus pixel dimensions; default 80×24. |

See [agents.md](./agents.md) for how these are used.

## Usage types (`agent.rs`, `usage.rs`)

Two readings, deliberately kept apart. Merging them would produce a number that
answers neither question.

| Type | Role |
|------|------|
| `UsageSource` / `UsageProbe` | Where a provider's *allowance* reading comes from: a CLI printing one documented JSON document (`Cli`), or its existing local OAuth credentials (`ClaudeOauth`). |
| `ProviderUsage` / `UsageWindow` | The provider's own word on how much of a rolling window is gone: a whole `used_percent` (no float in a wire type), a human `window` label, an optional `resets_at`, and `collected_at` so a stale reading can be shown as stale. Empty `windows` means "reported nothing", rendered as no meter — never as 0%. A reading belongs to one *account*: `profile_id` names the launch profile whose login it describes, `None` being the provider's default one. |
| `UsageAnalytics` | *Our* count, from the transcripts the CLIs write to disk: `providers`, activity-only `daily` buckets carrying tokens and estimated cost, the `window_days` scanned, `scanned`/`skipped` so a bounded scan never looks exhaustive, and `collected_at`. |
| `ProviderAnalytics` | One provider's totals: `tokens`, `sessions`, `turns`, `cost_micros`, `unpriced_turns` (a non-zero count means the cost is a floor), `top_model`, `worked_secs`, the first/last activity seen, `daily`, and `accounts: Vec<AccountAnalytics>` splitting the same totals by config directory (`profile_id`, `tokens`, `sessions`, `turns`, `cost_micros`, `unpriced_turns`, `worked_secs`, `daily`). Profiles that share a directory share an account. |
| `TokenTotals` | `input`, `output`, `cache_write`, `cache_read`, `reasoning`. `reasoning` is a subset of `output` and is *not* in `total()`; the other four are disjoint. |
| `DailyUsage` | One UTC day's `tokens` and estimated `cost_micros`, keyed `YYYY-MM-DD`. Unpriced turns contribute no cost, matching the provider total. A day with no activity is absent rather than zero — the series is a list of facts and the view fills the gaps. |

Money is counted in micro-dollars (`MICROS_PER_USD`), never in `f64`: the
protocol stays `Eq`. Which models have a published price is a provider-specific
fact and lives in `agents`, like every other one.

## Terminal wire types (`terminal.rs`)

These are the data the daemon's engine produces and the GUI renders. They live
in `domain` rather than `terminal-core` so the GUI and `client` never depend on
the emulator.

| Type | Notes |
|------|-------|
| `Cell` | `text` (full grapheme cluster, `CompactString`), `fg`, `bg`, `flags`. Wide chars: the first cell has `WIDE_CHAR`, the continuation has `WIDE_SPACER` and empty text. |
| `CellFlags` | `u16` bitset: `BOLD`, `ITALIC`, `UNDERLINE`, `INVERSE`, `DIM`, `STRIKEOUT`, `HIDDEN`, `WIDE_CHAR`, `WIDE_SPACER`. Serialized as the raw integer. |
| `Color` | `Default`, `Indexed(u8)` (named 0–15 fold into this) or RGB. |
| `Row` | `cells` + `wrapped` (soft wrap into the next row). |
| `Cursor` | `line`, `col`, `shape` (`CursorShape`), `visible`. |
| `TermModes` | `alt_screen`, `bracketed_paste`, `app_cursor_keys`, `app_keypad`, `mouse_mode` (`MouseMode`), `mouse_sgr`, `focus_events` — everything input mapping and rendering need. |
| `CellPatch` | `line`, `first` (zero-based column), `row`: a damaged span and the row's wrap flag. |
| `TerminalSnapshot` | `seq`, `size`, `visible` rows, `scrollback_tail` (last `DEFAULT_SCROLLBACK_TAIL = 200` lines), `scrollback_len`, `scrollback_generation`, `cursor`, `modes`, `title`. Sent on attach and resync. |
| `TerminalDelta` | `seq`, `rows: Vec<(u16, Row)>` (damaged whole rows), `patches`, `scrolled_lines`, `scrollback_len`, `scrollback_generation`, `cursor`, `modes`. A generation change invalidates cached history even when its length stays the same. |
| `ScrollbackRows` | `from_line`, `rows`, `generation`, and an optional authoritative `snapshot` for history-read reconciliation. Answers `FetchScrollback`. |

The sequence/resync protocol built on `seq` is described in
[terminal.md](./terminal.md).

## Conventions

- Enums that may grow (`WorkspaceKind`, `SessionKind`, `SessionState`,
  `SessionRole`, `DetectionStatus`, `Color`, `Damage`, …) are
  `#[non_exhaustive]`; cross-crate `match`es need a wildcard arm.
- IDs implement `Display`/`FromStr` for the UUID string form, which is also the
  SQLite representation.
- Nothing in `domain` branches on a provider id; provider-specific facts live in
  `crates/agents` (principle P2).
