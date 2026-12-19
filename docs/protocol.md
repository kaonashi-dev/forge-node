# IPC protocol

How `forge` (GUI) and any other client talk to `forge-daemon`. The protocol is
defined in `crates/protocol` and is transport-agnostic; the transport itself is
a Unix domain socket (ADR-004). The GUI-side implementation is
`crates/client` (`Client` + `Store`).

`PROTOCOL_VERSION = 53` (`protocol::PROTOCOL_VERSION` is the source). Protocol 53
replaces Juva: `DraftWithJuva` and `JuvaDraftReady` become `DraftCommitMessage` and
`CommitMessageDrafted { draft, error }`, `Response::JuvaDraft` and `JuvaKind` are gone,
and `AgentCapabilities` gains `supports_commit_message`. Protocol 52
adds `SubscribeSession`, `UnsubscribeSession` and `ListSessionSubscriptions` →
`SessionSubscriptions`. These follow live sessions across client disconnects;
notifications use `MailboxChanged` and `ReadInbox`. Protocol 51
separates finding decisions from usefulness reactions. Protocol 50 adds
`StartSpecRun.draft` and `SpecRunView.draft`: a run that drafts only a spec, an ADR or a
technical doc and ends at G1. Protocol 49 added `GetPullRequestMergeContext` /
`PullRequestMergeContextRead`, `MergePullRequest` / `PullRequestMerged`, `ReloadConfig` /
`ConfigReloaded`, `GetSessionConversation` / `SessionConversation` and `TrustReviewPacks`.

## Transport & framing

- **Socket:** `$TMPDIR/forge/daemon.sock` on macOS, `$XDG_RUNTIME_DIR/forge/`
  on Linux, mode `0600`. The full path must be under 100 bytes (`sun_path`
  limit); otherwise the daemon falls back to `/tmp/forge-$UID/` and says so —
  it never silently truncates.
- **Frame:** `u32` big-endian length + MessagePack payload (`rmp-serde`, named
  fields), in `crates/protocol/src/framing.rs`.
  `protocol::framing::MAX_FRAME_SIZE = 16 * 1024 * 1024`; a larger declared
  length is fatal (`ProtocolCodecError::FrameTooLarge` → close the connection),
  never a truncated read.
- `FrameDecoder` is the incremental decoder both sides use; `to_json_string`
  renders any message as JSON for debugging (`forge-daemon dump --json`, not
  yet wired). A drained decoder gives back a buffer over 1 MiB, so one large
  response does not stay resident for the life of the connection.
- Grid cells are the exception to named fields: a binary `Cell` is a 4-tuple
  `(text, fg, bg, flags)` and a binary `Color` is one integer (`0` default,
  `1..=256` indexed + 1, `0x01rrggbb` RGB). JSON keeps both named and tagged, so
  `forgectl` and the fixtures still read them as `{"Indexed": 2}`. A blank cell
  is 5 bytes rather than 20.
- The daemon raises each accepted socket's send buffer to 1 MiB; the macOS
  default of 8 KiB split a whole-grid delta into about 25 writes.

## GUI-local operation identity

The Rune client's worker commands are not additions to the daemon wire. They
reject when the worker is absent or its bounded queue is full. Accepted means
enqueued, not completed.

- Path mutations carry an operation id and finish on a `Project` reply.
  Structured daemon refusals are definitive; transport failures are uncertain.
  Listing failures never complete mutations.
- Directory and file reads carry a workspace, path, request id and generation.
  The request identity rejects previous workspace/connection reads;
  invalidation during a read owes a follow-up.
- `WatchFiles` carries a connection generation and a ticket echoed by
  `Watched`, so an old ACK cannot arm new interests.
- `FileChanged` invalidates the tree; the client re-reads only what it shows.

These identifiers belong to the UI interaction/connection lifecycle. Daemon
request/reply IDs still correlate the actual filesystem operation. Unknown
write outcomes are reconciled by reading affected paths, never by replaying a
mutation automatically.

## Terminal paste target

Every connection carries a generation, incremented for every successful client
connection even when the daemon instance and PTY identities survive. The
terminal reference paste carries `{ session_id, terminal_id, generation, text }`.
It rejects a disconnected/stale generation at enqueue; the worker also drops
queued references from an older generation before execution. It refuses a
changed attachment, mismatched session-to-terminal mapping or ended session,
then uses that terminal replica's modes with `encode_paste`. No Enter is appended.
Queue acceptance is not execution confirmation; execution refusals use the
existing runtime notice. Neither rejection nor reconnect replays a paste.

The Rune client constructs a shell-quoted absolute path from its known workspace
root, rejecting control characters. This host-local envelope adds no daemon
message: the encoded bytes travel through ordinary terminal input. Filesystem
drops use the correlated workbench `rename_path` operation above.

## Handshake

```
client → Hello { protocol_version, client_version, client_kind, caller_session_id }
daemon → HelloAck { protocol_version, daemon_version, instance_id, started_at, editor_surface }
       | HelloReject { daemon_protocol_version, reason }
```

The MVP requires `protocol_version` **equality**; N/N-1 compatibility is
deferred. `instance_id` comes from `daemon.lock` and lets a client notice a
daemon restart. `ClientKind` is `Gui` (the desktop GUI; the daemon's own session
CLI also uses it), `Cli` (`forgectl`, which is not sent terminal chatter), or
`Unknown`. `caller_session_id` (optional) names the Forge session the client
acts for, its `FORGE_SESSION_ID`; `[orchestration] cross_profile` and the
person-only requests are checked against it. It is self-declared: a rail for
agents, not authentication.

## Message model

```
ClientMessage::Request  { request_id: u64, body: Request }
DaemonMessage::Response { request_id: u64, body: Result<Response, ProtocolError> }
DaemonMessage::Event    (DaemonEvent)
```

- Requests are correlated by `request_id`; the client may pipeline.
- **Mutations normally answer `Ack`** and the resulting domain object arrives as a
  broadcast `DaemonEvent` to *every* client (including the caller). Clients
  therefore have one code path for "state changed", not two. Session creation
  also returns `Response::SessionCreated { session_id, terminal_id }`; use those
  IDs directly rather than reloading a snapshot to guess which session is new.
- Domain events are low-volume and broadcast. Terminal deltas go only to
  clients that attached to that terminal; others get a coalesced
  `TerminalActivity` (≤1/s per terminal) for unread badges.

## Requests

| Group | Request | Answer / side effect |
|-------|---------|----------------------|
| Global | `GetSnapshot` | `Response::Snapshot { project_groups, projects, workspaces, sessions, providers, agent_profiles, worktree_shares, worktree_ignores, project_actions, app_state, external_agents, pull_requests, runs, spec_runs, usage }` — the full initial state. `pull_requests` is served from the daemon's cache and is **never** a network read: a snapshot is the first thing a reconnecting GUI asks for, and it must not wait on GitHub. `runs` carries only active runs, with their tasks and current attempts; `spec_runs` carries every spec run, metadata only. |
| | `StopDaemon { kill_sessions }` | Refuses if sessions run and `kill_sessions = false`; else `DaemonShuttingDown` to all. |
| | `FactoryReset` | Stops every session, transactionally clears the Forge metadata database, force-removes worktrees created by Forge, and broadcasts `FactoryReset` so clients bootstrap again. Repository files, branches, commits, `config.toml` and logs are retained. |
| | `GetAppState { key }` / `SetAppState { key, value }` | Opaque key/value for GUI layout etc. `GetAppState` answers `Response::AppState { value }`. |
| | `RefreshPullRequests { force, project_id }` | `Ack` **as soon as the refresh starts**, then `PullRequestsUpdated` when it finishes. Resolves each project's default remote locally (only `project_id`'s when it is set; `InvalidRequest` for an unknown project), then makes at most one `gh api graphql` call per eligible host; that call always carries the `review-requested:@me` search, which is what counts a request to one of the viewer's teams. A scoped refresh narrows that search (and `[github] include_all_repos`'s assigned/authored ones) with a `repo:` qualifier, and its state carries `project_id`. One worker runs at a time: an ask the running one answers (same scope, and not a `force` over a cached read) coalesces into it; any other is remembered — the latest wins — and runs once the current one has broadcast. Without `force` a result younger than 60 s for the same question (scope included) is re-broadcast from the cache instead of re-queried. A read that a merge or `CreatePullRequest` overtook is still broadcast, minus the pull requests merged since it started, but never answers a later ask from the cache. The daemon's own refreshes (the periodic sweep, the re-read after `CreatePullRequest`) take the scope a client asked for last and never replace a client's ask that is waiting to run. |
| | `FetchPullRequest { host, repository, number }` | `Ack` **as soon as the read starts**, then `PullRequestsUpdated` (on success) and `PullRequestFetched`. One `gh api graphql` for that pull request, off the core lock, coalesced per pull request. `InvalidRequest` before any process runs for a host that is neither `github.com` nor in `[github] enterprise_hosts`, or a malformed `owner/name` or number. Only an open pull request is kept: it is pinned into the cache so the snapshot and every later refresh carry it, up to the 8 most recent; a merged, closed or missing one is reported in `PullRequestFetched.error`. |
| | `GetPullRequestMergeContext { host, repository, number }` | `Ack` **as soon as the read starts**, then `PullRequestMergeContextRead`. One `gh api graphql` for the title, body, head commit and the first commits with their authors, bodies cut on a UTF-8 boundary (`git_service::MAX_PR_BODY`, `MAX_COMMIT_BODY_BYTES`), off the core lock and coalesced per pull request. Validated like `FetchPullRequest`; a merged, closed or missing pull request is reported in the event's `error`. |
| | `MergePullRequest { host, repository, number, method, subject, body, head_oid, delete_branch }` | `Ack` **as soon as the merge starts**, then `PullRequestsUpdated` (once merged, without that pull request) and `PullRequestMerged`. Runs `gh pr merge --repo=… --squash\|--merge\|--rebase [--subject=… --body=…] --match-head-commit=<head_oid> [--delete-branch] -- <number>` with no working directory, so no local checkout is read or switched and only the host's branch is deleted. `gh` also exits 0 when a base that requires a merge queue only enqueues the pull request or enables auto-merge (ignoring the message and `--delete-branch`), so a successful `gh` is followed by one `FetchPullRequest`-style read: only `MERGED` drops the pull request; anything else is reported in `PullRequestMerged.queued` and the pull request stays listed. A person's action: `PreconditionFailed` for a live agent session. `InvalidRequest` before `gh` runs for the `FetchPullRequest` target rules, a `head_oid` that is not 40 or 64 hex characters, an empty or multi-line subject (when the method takes a message; `rebase` sends none), a subject or body past `domain::pr_merge::MAX_MERGE_SUBJECT_BYTES` / `MAX_MERGE_BODY_BYTES`, or a NUL byte. A second merge of the same pull request while one runs is `Conflict`, not coalesced: it may carry another method or message. |
| | `GetStats` | `Response::DaemonStats` — session counts, open terminals, connected clients, uptime. Local and **synchronous**, like `GetWorkspaceDiff`. `forge-daemon stats` is this request; `dump --json` is still unwired. |
| | `GetPaths` | `Response::Paths { paths, worktrees_root }` — the `ForgePaths` this daemon resolved at startup, and the worktrees root with `[worktrees] root` applied. Local and **synchronous**; the only disk read is whether the legacy data directory still holds a database. |
| | `GetConfig` | `Response::Config { path, toml, pull_request_prompt }` — the configuration in force as TOML with defaults filled in, language-server option tables shown as `<hidden>`, and the pull-request prompt in effect. Local and **synchronous**; Settings › Configuration shows it. |
| | `ReloadConfig` | `Response::ConfigReloaded { path, changed, restart_required }`: re-reads `config.toml` and swaps the whole configuration in, so the next read of any key sees the new value (`[orchestration] cross_profile`, `[review]`, `[github]` and the rest). A key the daemon reads only while it starts (`config::RESTART_KEYS` is the list) keeps its running value and is listed in `restart_required`; enabling the idle policy starts its sweeper. A file that does not parse is `InvalidRequest` and nothing changes. A person's action: `PreconditionFailed` from a live agent session, because an agent that could write the file and reload it could widen its own `cross_profile`. `forgectl config reload` and Settings › Configuration › Reload send it. |
| Projects | `AddProject { path }` | `Ack`; `ProjectAdded` (+ `WorkspaceCreated` for the main workspace). Git root detected via `rev-parse`. |
| | `AddProjectToGroup { path, project_group_id }` | Adds a new project directly to an organizational workspace. |
| | `CreateProjectGroup { name }` / `RenameProjectGroup { project_group_id, name }` | Creates or renames an organizational workspace; no filesystem or Git operation. |
| | `MoveProject { project_id, project_group_id }` | Changes only the project's organizational parent; `None` means General. |
| | `RemoveProjectGroup { project_group_id }` | Deletes only the grouping; its projects move to General and all directories/worktrees/sessions remain untouched. |
| | `RemoveProject { project_id, policy }` | See policies below. `ProjectRemoved`. |
| | `RefreshProject { project_id }` | Re-detects the git root, reconciles the worktrees on disk, and re-reads each workspace's branch and status; `ProjectUpdated`, plus `WorkspaceCreated`/`WorkspaceRemoved`/`WorkspaceUpdated` for what changed. |
| | `RenameProject { project_id, name }` | `ProjectUpdated`. |
| | `SetProjectIcon { project_id, icon }` | `ProjectUpdated`. `None` (or a blank string) clears it and the UI falls back to the project's initials; anything that is not a single drawable mark is refused with `InvalidRequest` rather than quietly cleared. |
| | `SetProjectIconImage { project_id, path }` | `ProjectUpdated`. `path` is relative to the project's root (its favicon or app icon: `.png`, `.jpg`, `.svg`, `.ico` or `.icns`); clients read it through `ReadImage` and draw it in place of `icon`, which stays the fallback. `None` or a blank string clears it. A path outside the checkout, of another type, missing or over `ReadImage`'s size cap is refused with `InvalidRequest`. |
| Workspaces | `ListWorkspaces { project_id }` | `Response::Workspaces`. |
| | `CreateWorktree { project_id, branch, base, name }` | `WorkspaceCreated`; see [worktrees.md](./worktrees.md). |
| | `RemoveWorktree { workspace_id, force }` | `WorkspaceRemoved`; pre-checks unless `force`. |
| | `RenameWorkspace { workspace_id, display_name }` | `WorkspaceUpdated`. `None` clears the human label so the rail falls back to the branch. |
| | `RefreshWorkspaceStatus { workspace_id }` | `WorkspaceUpdated` carrying branch + `WorkspaceStatus { dirty, head, ahead, behind }` — `head` is the commit oid, the signal the GUI re-reads the file tree and diff on. Throttled to one `git status` every 2 s per workspace (ADR-008). |
| Branches | `ListBranches { project_id }` | `Response::Branches { branches, remotes, default_branch }`. A **local**, synchronous ref read; the GUI runs it on the workbench worker because Git can block terminal input even without network access. Each `BranchRef` says which workspace already has it checked out. |
| | `FetchRemote { project_id, remote }` | `Ack` **as soon as the fetch starts**, then `RemoteRefsUpdated` when it finishes. One of the asynchronous requests (with `CreatePullRequest`, `CommitAndOpenPullRequest`, `RefreshPullRequests`, `GetPullRequestMergeContext` and `MergePullRequest`): a fetch can take minutes and the GUI's command channel also carries terminal input. A fetch already in flight for that project is coalesced, not queued. `remote: None` = `origin`, falling back to the first remote configured when `origin` is absent; `GitError` when there is none. |
| | `GetWorkspaceDiff { workspace_id, context_lines }` | `Response::WorkspaceDiff(WorkspaceDiff)` — the checkout's uncommitted changes, one unified patch per file. Local and **synchronous**, like `ListBranches`: `git diff` opens no socket, so there is nothing to ack early and report through an event. Not broadcast either: a diff is a view one client asked for, not shared state. `context_lines: None` takes the service default (12, wider than git's 3 — this feeds a window, not a pager). |
| | `ListFiles { workspace_id }` | `Response::FileTree(FileTree)` — tracked and untracked-but-not-ignored paths, plus opaque ignored directories (ADR-012). Language dependency directories (`node_modules`, `vendor`, …) are omitted. Local and **synchronous** like `GetWorkspaceDiff`. Paths are relative and stay inside the checkout. |
| | `ListDirectory { workspace_id, path }` | `Response::DirectoryListing { path, entries, truncated }` — immediate real disk children; `path: ""` reads root. Includes empty/hidden/ignored directories; `.git` and dependency directories are omitted. Optional `FileEntry.symlink` distinguishes internal file/directory links from external, broken and unavailable targets. Internal aliases retain their logical paths. Bounded to 2000 entries and 1 MiB per answer, with 4096-byte paths; partial results are explicit and read errors propagate. Local and **synchronous** like `ListFiles`. |
| | `ReadFile { workspace_id, path }` | `Response::FileContents(FileContents)` — text plus a `revision` the next write must present. A binary or oversize file is not an error: it answers with empty `text` and `binary`/`too_large` set, never a truncated read. |
| | `ReadImage { workspace_id, path }` | `Response::ImageContents(ImageContents)` — one image's bytes as base64 plus its media type, for the Markdown preview. `InvalidRequest` for a path without an image extension (checked before the path is touched) and for a file over `fs_service::MAX_IMAGE_BYTES` (8 MiB), which is refused rather than cut. |
| | `WriteFile { workspace_id, path, text, expected_revision }` | `Ack`. `PreconditionFailed` when the on-disk content no longer matches the revision (an agent wrote the same path); the GUI re-reads with `ReadFile`. |
| | `CreatePath { workspace_id, path, directory }` | `Ack` after creating an empty entry and missing parents; refuses occupied paths and escapes. |
| | `RenamePath { workspace_id, from, to }` | `Ack` after an exclusive move inside the checkout. Root, identical paths, occupied destinations and moves into descendants are refused. Confirmed moves retarget editors and broadcast `FileChanged` for both paths. |
| | `DeletePath { workspace_id, path }` | `Ack` after deletion; directories are recursive, final symlink entries are removed without following them. Root is refused. There is no trash or undo. |
| | `CopyPath { workspace_id, from, to }` | `Ack` after copying one file to a new path inside the checkout. Refuses a directory, a missing source, an occupied destination (including a dangling symlink), an escape, and a file over `fs_service::MAX_COPY_BYTES` (32 MiB) — the copy is synchronous, so the ceiling bounds how long the call can run. A symlink is copied as a symlink and is not followed. The source is left in place. Missing parents of `to` are created. |
| | `SearchFiles { workspace_id, query, kind, limit }` | `Response::SearchResults(SearchResults)` — fuzzy name match, fixed-string `git grep -F` content search, or `Definition`: a `git grep -w -F` for the bare word kept only where the line declares it. The answer echoes `query`, which is what tells a client whose lookup it is. |
| | `WatchFiles { workspace_id, directories }` | Replaces this **connection's** directory watches and answers `Ack`; an empty list releases them. Directories are workspace-relative and non-recursive, capped before they are watched (128 per connection, 4096 bytes per path) and must canonicalize inside the checkout — a path that escapes is refused, one that no longer resolves is skipped, since the listing the client watched from is always a moment older than the checkout. Native events are coalesced (~150 ms, at most 32 paths per batch) and reported as `FileChanged`; a lost event becomes one empty-path invalidation. The `Ack` is not itself news: the set is replaced in place with no gap, so a client reconciles after an *arm* (first watch, new checkout, reconnect, retry) and not after every reply. The subscription belongs to the connection and dies with it. |
| Sessions | `CreateShellSession { workspace_id, parent, role, title }` | `SessionCreated` (state `Starting`, then `SessionUpdated` → `Running`). `title` (optional, trimmed, blank is none) is the user title, set with the row. |
| | `CreateAgentSession { workspace_id, provider_id, profile_id, parent, role, resume, initial_prompt, read_only, model, effort, title }` | Same (`title` as for a shell); `ProviderNotInstalled` if detection failed. `profile_id` applies a launch profile: `NotFound` if gone, `InvalidRequest` if it belongs to another provider. Unsupported resume, prompt, read-only, model or effort is `InvalidRequest`. Optional model/effort default to `None`, validate in `agents`, and follow profile arguments before read-only flags. Model/effort and read-only mode are reapplied on a session restart; the one-shot initial prompt is not. |
| | `TrustReviewPacks { workspace_id, provider_id, profile_id }` | `SessionCreated`. Starts the provider's ordinary interactive session, with no prompt and no pack, in `<forge home>/review-packs` (created if missing) beside `workspace_id`, so the person answers the provider's own trust question for that root once per account; a restart runs in the workspace. `InvalidRequest` for a provider whose descriptor declares no `structured_review`. A person's action: `PreconditionFailed` for a live agent session, and gated as an agent launch by `cross_profile`. |
| | `SendSessionPrompt { caller_session_id, session_id, text, submit, when }` | Bounded 8 KiB sanitized paste into a live agent. `when`: `IfIdle` (default), `Queue` (one slot), or `Now`. CR requires hook-confirmed idle in every policy; unbracketed LF/TAB become spaces. A second queued prompt is `Conflict`. Returns `PromptDelivery { context_id, delivered, queued, submitted }`; the audited context records accepted text, not proof of delivery. Queue clears on terminal exit/restart/removal; uncertain writes never replay. |
| | `SendShellCommand { caller_session_id, session_id, command }` | One line (≤ 8 KiB, any control character refused) typed with paste framing plus CR into a live **shell**, only while the shell's own process group owns the terminal's foreground (`tcgetpgrp`); a running job is `PreconditionFailed`. Rechecked under the PTY writer lock; audited like `SendSessionPrompt`. Returns `PromptDelivery` with `delivered` and `submitted` true. |
| | `CreateEditorSession { workspace_id, path, line, read_only, autosave }` | Spawns `forge-editor` under the daemon's PTY (feature 19) and answers `SessionCreated` at spawn; the handshake and buffer open follow over the editor's own control socket, with `SessionUpdated` carrying `Session.editor` state. A save travels back the same way and the daemon writes it through `fs-service`, so `read_only` is a real choice and is enforced daemon-side. `NotFound`/`InvalidRequest` for a missing, escaping, directory, binary or too-large target (same codes `ReadFile` uses), `SpawnError` when `forge-editor` is not installed. Never restarts from a remembered path. |
| | `GetEditorConflict { session_id }` | The two sides of a refused editor save → `EditorConflict { path, disk, mine }`, a synchronous read like `GetWorkspaceDiff`. `NotFound` when that session has no standing conflict, which is the ordinary case. The documents travel only here — `Session.editor.conflict` is the flag that says it is worth asking. |
| | `ReloadEditorBuffer { session_id }` | Take disk: re-read the file and replace the editor's buffer, discarding the draft → `Ack`. Read fresh rather than reusing the conflict's copy, because a third writer may have landed since. |
| | `OverwriteEditorBuffer { session_id }` | Keep mine: ask the editor to send its draft again → `Ack`. The daemon learned the disk's revision when it refused, so that write is the one that lands. |
| | `SetEditorAutosave { session_id, autosave }` | Turn saving-on-a-pause on or off for a live editor session → `Ack`. The caller's own preference; the daemon carries it across and holds no opinion about it. |
| | `RevealInEditorSession { session_id, line, column }` | Moves the caret in a live editor session → `Ack`. What a second jump into an already-open file does, instead of opening a rival session. `NotFound` when no editor holds that id, `PreconditionFailed` when its command queue is saturated — the caller retries rather than the request id being dropped. |
| | `CreateChildSession { parent_session_id, kind, provider_id, profile_id, role, workspace_policy, initial_prompt }` | Child under a parent; workspace chosen by `ChildWorkspacePolicy`: `SameWorkspace`, `ExistingWorkspace`, or `NewManagedWorktree { branch_hint, base }`. The latter creates the workspace first and generates a branch when the hint is absent or blank. `initial_prompt` seeds an agent child. |
| | `KillSession { session_id }` | Signals the process group; `SessionUpdated` → `Exited` when the PTY closes. A live `Task` is then closed (`SessionRemoved`), and one still waiting on its dependencies is failed and closed at once; see `docs/actions.md`. |
| | `CloseSession { session_id }` | Removes the session. **Rejected while active** (`PreconditionFailed`). Children re-parent to the grandparent (`SessionUpdated` for each), then `SessionRemoved { session_id }` is broadcast. |
| | `RestartSession { session_id }` | Only from `Exited`/`Failed`/`Orphaned`; new `TerminalId`. A `Task` may also be live: it is stopped and relaunched in the same session once it exits, and a relaunch that then fails leaves it `Failed` with the reason. |
| | `RenameSession { session_id, title }` | `None` clears the user title. |
| | `SetSessionRole { session_id, role }` | `SessionUpdated`. |
| | `CreateContextEnvelope { envelope }` | Persists it. |
| | `SendContext { source_session_id, target_session_id?, spawn?, summary?, instructions?, include_transcript, max_transcript_bytes? }` | Exactly one of `target_session_id` or `spawn`. Persists an envelope; pastes a framed block into a live target's PTY, or answers `SessionCreated` when spawning a child that starts with that text as `initial_prompt`. How-to: [session-context.md](./session-context.md). |
| | `ListContextEnvelopes { session_id }` | `Response::ContextEnvelopes` — envelopes where the session is source or target. |
| | `GetSessionTranscript { session_id, max_lines?, max_bytes? }` | Plain text off the session's terminal (cite / handoff capture). |
| | `GetSessionConversation { session_id, max_turns?, max_bytes? }` | Synchronous `Response::SessionConversation`: an agent session's chat turns, parsed from its provider's own transcript off the core lock and found through the provider's registry entry for the session's pid. Defaults 60 turns / 64 KiB, capped at 200 / 256 KiB before the read; the newest turns are kept and `truncated` says what was left out. `available: false`, not an error, for a non-agent session or a provider with nothing Forge reads; `NotFound` for an unknown session. |
| Terminals | `AttachTerminal { terminal_id, size }` | `Response::AttachAck { snapshot }`; subscribes to deltas. `size` is adopted **only when this is the first subscriber** — attaching to a terminal someone else is already watching never resizes it under them. Use `ResizeTerminal` to change a shared terminal. |
| | `DetachTerminal { terminal_id }` | Unsubscribe. |
| | `WriteTerminalInput { terminal_id, bytes }` | Raw bytes to the PTY master. Key→bytes mapping is done client-side through the pure `terminal-input` crate, re-exported by `client`. |
| | `ResizeTerminal { terminal_id, size }` | Last writer wins. |
| | `FetchScrollback { terminal_id, from_line, count }` | `Response::ScrollbackRows`. `from_line` is absolute (0 = oldest). |
| | `SendSignal { session_id, signal, foreground }` | `SigInt`, `SigTerm`, `SigHup`, `SigKill` to the session's process group, or with `foreground` (default `false`) to the terminal's foreground process group, as a typed Ctrl-C would. |
| Agents | `ListAgentProviders` | `Response::Providers(Vec<ProviderInfo { descriptor, detection }>)`. |
| | `RefreshAgentDetection { provider_id }` | `Some(id)` re-probes exactly that provider (`NotFound` for an unknown id) without disturbing the other cached results; `None` re-detects all. `AgentDetectionChanged`. |
| | `SetProviderExecutable { provider_id, path }` | Override persisted; `None` clears. |
| | `SaveAgentProfile { profile }` | Create or replace a launch profile; the client supplies its id. `Conflict` for a duplicate name, `InvalidRequest` for a config directory the provider does not support, `ProviderNotInstalled` when its own executable fails the version probe. Profiles declare a config directory and arguments, not arbitrary environment variables. `AgentProfilesChanged`. |
| | `RemoveAgentProfile { profile_id }` | Deletes it; sessions it already started keep running. `AgentProfilesChanged`. |
| Forge Review | `StartReview { target, tier, provider, profile_id, preset, instructions, model, effort }` | `Response::ReviewStarted { review_id }`; `profile_id` runs every reviewer as that profile of `provider` (its account and arguments, and its transcripts are read from that account), `NotFound` when it is unknown and `InvalidRequest` when it belongs to another provider; progress and the outcome arrive as `ReviewUpdated`. One run is in flight per workspace: a `PullRequest` target has its own slot per pull request and leaves the head out of the join key, because the worker fetches `refs/pull/<n>/head` first. For a workspace, a start with the same head, base, provider, profile, model, effort, preset, tier and instructions answers with that run's id unless it was cancelled, and any other start cancels it and begins anew. `Conflict` while two other workspaces' reviews already run. `InvalidRequest` for a provider without structured review, a base that names no commit, a pull request's `base` that is not a branch name, an unknown preset, or instructions over 4 096 bytes. The reviewer is an ordinary read-only agent session; [review.md](./review.md). |
| | `GetReviewConfig { workspace_id }` | `Response::ReviewConfig(ReviewSettings)` — the workspace's `.forge/review/` presets, rules and `reviewers` (the names `reviewers/*.md` defines), the `skills` the daemon and the repository name, plus one note per file that could not be used. `suppressions` are the project's active ones, derived from its feedback. Local read of the working tree, synchronous like `GetWorkspaceDiff`. |
| | `CancelReview { review_id }` | `Ack`; ends the run and stops its reviewer session. |
| | `GetReview { review_id }` | `Response::Review { run, findings, resolved, previous }` — stored metadata and validated findings, each with its `lineage` and `reaction`; `previous` is the newest completed run of the same lineage before this one and `resolved` its findings this run no longer reports. A local read. |
| | `GetReviewDiff { review_id }` | `Response::WorkspaceDiff` — exactly the range the run reviewed: merge base to head for a pull request, merge base to the working tree it snapshotted (`tree_oid`) for a workspace. Local read, never the network. `NotFound` for an unknown review, `InvalidRequest` for a run with no diff yet, or whose snapshot was not kept or has been pruned. |
| | `SetFindingFeedback { review_id, finding_id, reaction }` | `Ack`. Sets 👍 (`up`), 👎 (`down`) or clears the reaction (`None`) independently of the decision. `NotFound` for an unknown review or finding. |
| | `SetFindingDecision { review_id, finding_id, decision, reason }` | `Ack`. Sets `fix`, `accepted`, `false_positive` or clears the decision (`None`). `InvalidRequest` for a reason over 1024 bytes or on anything except `false_positive`; `NotFound` for an unknown review or finding. Entering or leaving `false_positive` rescores a scored run and broadcasts `ReviewUpdated`. |
| | `ClearReviewSuppression { workspace_id, suppression }` | `Ack`; lifts one of `ReviewSettings::suppressions`: a fingerprint's false positives are deleted, a rule's or category's stop counting but remain false positives. |
| | `ListReviews { workspace_id, limit }` | `Response::Reviews`, newest first, without findings; `limit` is clamped to 100. |
| | `StartReview { …, reviewers }` | `reviewers: ReviewerOptions { count, hypotheses }` (default: `[review] reviewers` agents); a count of 1 with no hypotheses is the single v1 reviewer. A hypothesis travels as its name; one no built-in has is a repository reviewer, and `InvalidRequest` unless the workspace's `.forge/review/reviewers/` defines it. Without hypotheses, the worker chooses them from the diff once it has it and records each with its reason in `Coverage::hypotheses`. |
| | `GetReviewDiagram { review_id, kind }` | `Response::ReviewDiagram(Option<Diagram>)` — one kind drawn again for exactly the range the run reviewed, from the current graph (for a pull request, with its changed files indexed from the fetched head over it). Stores nothing. |
| | `RebuildGraph { workspace_id, full }` | `Response::GraphRebuilt(GraphStats)` — the project's graph brought up to date from this checkout (`full` re-parses every file). Synchronous, off the core lock. `GraphStats.notes` says what was not done besides the graph, such as writing `cache.bin`. |
| | `QueryGraph { workspace_id, query }` | `Response::GraphNodes(Vec<GraphNode>)` — callers, callees, similar, path, imports or external calls; `Response::GraphIndexing` at once when the project has none yet, after starting its first build on its own thread (one per project however many ask), and `GraphIndexed` follows. |
| | `ExportGraph { workspace_id, format }` | `Response::GraphExport(String)` — DOT or mermaid, at most 2 000 nodes with a line saying how many were left out; `GraphIndexing` like `QueryGraph`. |
| | `GetKb { workspace_id }` | `Response::Kb(Vec<KbFile>)` — the project's four knowledge-base files, the two derived from feedback included. |
| | `UpdateKbEntry { workspace_id, file, content }` | `Ack`; a person's `architecture.md` or `patterns.json` (a JSON list of strings), redacted. `InvalidRequest` for a derived file, bad JSON or a cap. |
| | `ClearKbEntry { workspace_id, file }` / `ExportKb { workspace_id }` | `Ack` / `Response::KbExport(String)`, one Markdown document. |
| | `RunSandboxChecks { workspace_id, target }` | `Response::SandboxChecksStarted { sandbox_run_id }`, then `SandboxChecksFinished`. `Conflict` while one runs for the workspace. |
| | `GetSandboxChecks { sandbox_run_id }` | `Response::SandboxChecks(SandboxRun)`. |
| | `ApproveSandboxChecks { workspace_id, file_hash }` | `Ack`; sandbox checks run the project's `checks.toml` while it hashes to `file_hash`. `PreconditionFailed` when the file no longer does, `NotFound` without one, `InvalidRequest` for a bad one. A person's request: no MCP tool sends it. |
| | `StartFixLoop { review_id, max_iterations, provider, profile_id }` | `Response::FixLoopStarted { workspace_id }`, then `FixLoopUpdated`. `InvalidRequest` for a pull-request review, `Conflict` while a loop runs for the workspace. A person's request: no MCP tool sends it. |
| | `CancelFixLoop { workspace_id }` | `Ack`; `NotFound` when no loop runs. |
| | `GetReviewStats { workspace_id }` | `Response::ReviewStats` — latency per tier and the graph, hypothesis-coverage, reachability, knowledge-base and sandbox-checks rates. |
| Spec runs | `StartSpecRun { workspace_id, name, source, planner, coder, options }` | `Response::SpecRunStarted`, then `SpecRunUpdated`; saves the source under the run's directory and launches the drafter. [spec-runs.md](./spec-runs.md). |
| | `SaveSpecArtifact { spec_run_id, caller_session_id, kind, content, artifact_url }` | `Response::SpecArtifactSaved { warnings }`; a run agent's spec, research, plan or early exit, validated before it is kept. `InvalidRequest` lists every reason; `spec_run_id: None` is the caller's run. |
| | `SubmitSpecReport { spec_run_id, caller_session_id, content, artifact_url }` | `Ack`; the planner's report, validated against the approved spec, the reviewed diff and the checks Forge ran this round. |
| | `SpecRound { spec_run_id, caller_session_id, findings }` | `Ack`; findings start another coder round (`PreconditionFailed` past the run's rounds), none accepts the current task. |
| | `SpecGate { spec_run_id, caller_session_id, gate, decision }` | `Ack`; a person passes, sends back or rejects a gate. `PreconditionFailed` for any live agent session, `Conflict` when the run is not at that gate. |
| | `GetSpecRun { spec_run_id }` | `Response::SpecRun`, with its spec, plan and report. Local read. |
| Project actions | `SuggestActions { workspace_id }` | `Response::ActionSuggestions` — what the workspace root's manifests suggest, plus what `.forge/actions.toml` offers for import (`repo_file`, with parse `error` and `drift`). Bounded, local, **synchronous**; writes and runs nothing. [actions.md](./actions.md). |
| | `SetProjectActions { project_id, actions }` | Replaces the project's whole action set. `InvalidRequest` for a duplicate label (ignoring case), a `cwd` outside the checkout, a probe without its port, a dependency outside the set, a cycle, or a chain deeper than 4. A live session of a dropped action is untagged (`SessionUpdated`). `ProjectActionsChanged`. |
| | `RunAction { workspace_id, action_id }` | `SessionCreated`, `ActionAlreadyRunning { session_id }` for a live single-instance action in that workspace, or `ActionQueued { session_id }` while its dependencies come up. The live check and the creation share one critical section. `NotFound` for an action not in the workspace's project. |
| Shared files | `DetectShareCandidates { project_id }` | `Response::ShareCandidates` — the project's ignored paths, classified, with the strategy Forge would propose. One `git status --ignored=matching` plus a bounded walk: local and **synchronous** like `ListBranches`, and `truncated` says the list is a floor rather than the whole tree. |
| | `SetProjectShares { project_id, rules }` | Replaces the project's whole rule set. The set, not a row: adding, reordering, enabling and re-pointing a strategy are one edit of one list. `InvalidRequest` for a path that is absolute, contains `..`, or names the git directory. `ProjectSharesChanged`. |
| | `RemoveShareRule { project_id, rule_id, cleanup }` | Drops one rule and says what happens to the files it already wrote: `Leave`, `RemoveInjected` or `Materialize`. Answers `Response::SharePlan` with what the cleanup did per workspace. Its own request because it is the only edit that can delete a file. `ProjectSharesChanged`. |
| | `PreviewShares { workspace_id }` | `Response::SharePlan` — what applying would do. Writes nothing. |
| | `GetShareStatus { workspace_id }` | `Response::ShareStatus` — per rule: `Applied`, `Missing`, `Severed` (a link a tool replaced with a real file), `Diverged`, `Skipped` or `Failed`. One `lstat` per rule, no subprocess. |
| | `ApplyShares { workspace_id, only }` | Acks when the work **starts**; the outcome arrives as `SharesApplied`. Coalesced per workspace, like `FetchRemote` — a `Run` rule is a subprocess and the GUI channel that carries this also carries every keystroke. `only: Some(ids)` is the user asking for those rules by name, which is the only case where something already on disk may be backed up and replaced. |
| | `AdoptIntoShareStore { project_id, path }` | Moves a real file into `<git common dir>/forge/shared` and leaves a symlink, backing the original up first. Explicit because it is the only operation that changes the primary checkout. |
| | `MaterializeFromShareStore { project_id, path, workspace_id }` | The inverse: writes the store file back as a real file. `workspace_id: None` does it for every workspace of the project. |
| Worktree ignores | `ListWorktreeIgnores { project_id }` | `Response::WorktreeIgnores(Vec<WorktreeIgnore>)` — the project's ignore rules, served from the daemon's cache. Local and synchronous; no scan, no broadcast. |
| | `SetWorktreeIgnores { project_id, rules }` | Replaces the project's whole ignore set. Paths are resolved and canonicalized by the daemon; `InvalidRequest` for more than 200 rules or for a path that would hide the project's own checkout, and the daemon fills in `created_at`. The project is rescanned before the `Ack`, so rows the new rules cover are already gone; `ProjectWorktreeIgnoresChanged`. |
| | `ListProviderUsage` | `Response::ProviderUsage(Vec<ProviderUsage>)` — each *account's* remaining allowance, read from its own endpoint or CLI: the default login of every provider that declares a source, plus one reading per launch profile that moved the config directory, each stamped with its `profile_id`. Re-read rather than served from the cache, and also broadcast as `ProviderUsageChanged` so every client sees the same reading. A provider that declares no source is simply absent. |
| | `GetUsageAnalytics { window_days }` | `Response::UsageAnalytics(Box<UsageAnalytics>)` — what the agents on this machine actually spent, counted off their own transcripts. Local and **synchronous**, like `GetWorkspaceDiff`, and a read in the same sense: nothing is broadcast and nothing is stored. The daemon caches the scan for 60 s per window, because it is line-by-line IO over every recent transcript. `window_days: None` takes the reader's default (30) and an over-large value is clamped, never refused. |

### Change workflows and headless editor

| Request | Answer / side effect |
|---------|----------------------|
| `GetChangeContext { workspace_id }` | Synchronous `Response::ChangeContext`: status and patch context for drafting. |
| `GetSessionChanges { session_id }` | Synchronous `Response::SessionChanges`: summary since the recorded baseline, without patches. |
| `GetBranchCompare { workspace_id, base, context_lines }` | Synchronous `Response::BranchCompare(Box<BranchCompare>)`: the working tree (uncommitted and untracked changes included, since opening the pull request commits them) against the ref a pull request would target, diffed from their merge base; `commits` lists only what is already committed. `base: None` resolves `origin`'s default branch, then a local `main` or `master`; an explicit base that names no commit is `InvalidRequest`. |
| `GetExternalTranscript { session_id, provider, profile_id, max_turns, max_bytes }` | Synchronous `Response::ExternalTranscript`; resolves a discovered run by identity rather than accepting an arbitrary path. |
| `DeleteExternalSession { session_id, provider, profile_id }` | `Ack` after deleting that run's transcript/artifacts; refuses stores that cannot safely remove one run. |
| `ListExternalSessions { project_id }` | Synchronous `Response::ExternalSessions(Vec<ExternalSessionEntry>)`: the discovered runs, each with `live` (whether a process still owns it, `None` when Forge cannot tell). Unlike the snapshot's `external_agents`, filtered by `[orchestration] cross_profile` for a caller connected as a session. |
| `AdoptExternalSession { session_id, provider, profile_id, title, force }` | `SessionCreated`: resumes a discovered run as an ordinary agent session, in the checkout and account it was recorded in. `InvalidRequest` for a provider that cannot resume; `PreconditionFailed` while a process still owns the run, unless `force`. `forgectl session adopt`; [orchestration.md](./orchestration.md). |
| `DraftCommitMessage { workspace_id }` | `Ack` on start, then `CommitMessageDrafted`; coalesced per workspace. A clean tree or a `[commit_message] provider` that cannot draft is refused up front. |
| `SubmitPullRequestDraft { session_id, draft }` | `Ack`; an agent session hands back the pull request it was asked to write (`pr_draft` / `forgectl pr draft`), each field capped at 64 KiB and the title/commit message non-blank. From the background agent of an `OpenPullRequestWithAgent` it goes to that run's worker; from any other session it is broadcast with the session's own workspace as `PullRequestDraftReady`. Stored nowhere. |
| `OpenPullRequestWithAgent { workspace_id, provider_id, profile_id, draft }` | `Ack` on start, then `PullRequestOpened { session_id }`. Launches a `background` agent with `[pull_requests] system_prompt` and the change; once it hands its draft over the session is closed and the daemon commits (on a new branch when on the default), pushes and opens the pull request. No draft within `[pull_requests] timeout_secs`, or an exit without one, is a `PullRequestOpened` error. Coalesced per workspace with `CreatePullRequest`; `InvalidRequest` on a clean default branch. |
| `GetRebaseState { workspace_id }` | Synchronous `Response::RebaseState` read from Git's current sequencer/index state. |
| `ContinueRebase { workspace_id }` | Synchronous `Response::RebaseState`, including a replay that stopped at its next conflict. |
| `AbortRebase { workspace_id }` | Local mutation, `Ack`; refreshes workspace status. Discards resolutions made during the stopped operation. |
| `MarkConflictResolved { workspace_id, paths }` | Stages literal checkout-relative paths, then answers `Response::RebaseState`. |
| `CreateCommit { workspace_id, message }` | Stages all changes and creates a local commit, then `Ack` and workspace status refresh. Does not push. |
| `CreatePullRequest { workspace_id, title, body, base }` | `Ack` on start, then `PullRequestOpened`; explicitly pushes before opening through `gh`, coalesced per workspace. |
| `CommitAndOpenPullRequest { workspace_id, commit, title, body, base }` | `Ack` on start, then `PullRequestOpened`; commits every uncommitted change once — on a new branch when the checkout is on its default — then pushes and opens through `gh`. Coalesced per workspace, like `CreatePullRequest`. |
| `SendEditorInput { session_id, events }` | `Ack` after queueing bounded structured input for the DOM editor; `PreconditionFailed` on a saturated editor queue. |
| `SetEditorView { session_id, first_line, line_count }` | `Ack` after queueing a bounded line-window request; rendered content arrives in `EditorFrame`. |
| `EditorFind { session_id, command }` | `Ack` after queueing a find-panel gesture (`Set`, `Next`, `Previous`, `Close`); the result arrives as `EditorState.find`. A `Set` pattern over 1 024 bytes is `InvalidRequest`. |

Removed relative to the v1 plan: `FocusSession` (pure GUI state) and generic
`Subscribe`/`Unsubscribe` (attach *is* the subscription).

### `RemoveProjectPolicy`

| Policy | Sessions | Worktrees | Branches |
|--------|----------|-----------|----------|
| `KeepEverything` | Rejected if any session is active | untouched | untouched |
| `KillSessionsKeepWorktrees` | killed | untouched | untouched |
| `KillSessionsRemoveManagedWorktrees` | killed | only `managed_by_app` worktrees removed from disk | **never deleted** |

## Events

| Event | Notes |
|-------|-------|
| `FactoryReset` | Discard the metadata replica and bootstrap again. |
| `ClipboardStore { terminal_id, text }` | A terminal's OSC 52 clipboard write; clipboard reads are not exposed to the child. |
| `EditorFrame { session_id, frame }` | A bounded line window for the passive DOM editor surface. |
| `EditorFocusRequested { session_id, workspace_id, path }` | A definition jump landed in this editor session (revealed in place or newly opened); the GUI attaches it and focuses its tab. |
| `ProviderUsageChanged { usage }` | Replaces all account allowance readings; never merge with the old set. |
| `CommitMessageDrafted { workspace_id, draft, error }` | Completion of `DraftCommitMessage`: the agent's subject and body, or why there is none. |
| `PullRequestDraftReady { workspace_id, session_id, draft }` | An agent handed back a pull-request draft through `SubmitPullRequestDraft`; editable text, stored nowhere. |
| `ProjectAdded` / `ProjectUpdated` / `ProjectRemoved { project_id }` | Full object on add/update. |
| `ProjectGroupCreated` / `ProjectGroupUpdated` / `ProjectGroupRemoved { project_group_id }` | Organizational metadata only. |
| `WorkspaceCreated` / `WorkspaceUpdated` / `WorkspaceRemoved { workspace_id }` | |
| `SessionCreated` / `SessionUpdated` | The only session update path — state, title, role, parent, `terminal_id` all ride on it. |
| `SessionRemoved { session_id }` | After `CloseSession`, and once per removed session during `RemoveProject`. |
| `TerminalDelta { terminal_id, delta }` | Subscribers only. |
| `TerminalResync { terminal_id, snapshot }` | Subscriber fell behind; replace the grid. |
| `TerminalActivity { terminal_id }` | Non-subscribers, coalesced ≤1/s. |
| `TerminalBell { terminal_id }` | Broadcast to **all** clients, not only subscribers. |
| `RemoteRefsUpdated { project_id, remote, updated, error }` | A background `FetchRemote` finished. Carries the outcome, not the refs: clients re-ask `ListBranches` when they care, which keeps one source of truth. `error` holds git's own words (`Permission denied (publickey)`) on failure. |
| `PullRequestOpened { workspace_id, url, error, session_id }` | A background `CreatePullRequest`, `CommitAndOpenPullRequest` or `OpenPullRequestWithAgent` finished; `session_id` names the drafting agent of the last. `url` on success, `error` with the CLI's own words otherwise. A success also invalidates the pull-request cache and starts a refresh, so the new PR appears without waiting out the TTL. |
| `PullRequestsUpdated { state }` | A background `RefreshPullRequests` finished. Carries the **whole** `PullRequestState` — like usage and detection, a merge of two refreshes would leave a client with a list that never existed. `state.sources` says why a project contributed nothing (no repo, no remote, unsupported host, unparseable remote, failed); `state.failures` holds per-repository errors that did not sink the rest; `state.error` is set only when every queried host failed. Also sent when `FetchPullRequest` pins a pull request and when `MergePullRequest` drops one. `state.project_id` names the project a scoped refresh was narrowed to. |
| `PullRequestFetched { host, repository, number, error }` | A `FetchPullRequest` ended; `host`, `repository` and `number` echo the request. On success the pull request is already in the state of the `PullRequestsUpdated` sent just before; `error` names why not otherwise (not found or not visible, merged, closed, `gh` missing or signed out). |
| `PullRequestMergeContextRead { host, repository, number, context, error }` | A `GetPullRequestMergeContext` ended; the first three echo the request. `context` is a `domain::MergeContext` (`commits_total` also counts the commits past those read), `error` names why not otherwise. |
| `PullRequestMerged { host, repository, number, error, queued }` | A `MergePullRequest` ended; the first three echo the request. Merged when both `error` and `queued` are `None`: the pull request has already left the state of the `PullRequestsUpdated` sent just before (pinned copy included). `error` holds `gh`'s own words for a refusal (failing checks, missing review, conflicts, a head that moved past `head_oid`), or says that GitHub did not answer in time and the merge may still have happened. `queued` (absent from older daemons, read as `None`) is a sentence for the person when GitHub accepted without merging: added to the merge queue, auto-merge enabled, or a state that could not be read back; the pull request stays listed and the listing cache is invalidated. |
| `FileChanged { workspace_id, path }` | Native watch notifications go to the watching connection; successful Forge renames also broadcast invalidations for both paths. An event is not proof of watch coverage. Carries no content; clients reconcile relevant reads without discarding dirty buffers. `path` is workspace-relative; an **empty** path asks the client to resync its visible surface. An undeliverable native notification becomes an owed resync, retried rather than disconnecting. |
| `AgentDetectionChanged { results }` | After startup detection or a refresh. |
| `AgentProfilesChanged { profiles }` | The whole set after any profile write — like usage and detection, a merge would strand a deleted profile. |
| `ReviewUpdated { run }` | A Forge Review changed status or stage. Compact: findings are read with `GetReview` once the run is `Completed`. Protocol 46 added `Coverage::{proposed, without_reachability, hypotheses, acknowledged_scope}`, `Finding::reachability` and `ReviewStats::reachability_rate`, each defaulted when absent. |
| `SandboxChecksFinished(SandboxRun)` | A `RunSandboxChecks` ended. |
| `GraphIndexed { project_id, error }` | The first build a `QueryGraph` or `ExportGraph` started ended; a client asks again only without `error`. |
| `FixLoopUpdated { workspace_id, iteration, findings, done, error }` | A fix loop ran another review, or stopped (`done`). |
| `SpecRunUpdated(SpecRunView)` | A spec run changed stage, round, sessions, checks or attention. |
| `ProjectActionsChanged { project_id, actions }` | One project's whole action set after `SetProjectActions`. |
| `ProjectSharesChanged { project_id, rules }` | One project's whole rule set after any write, for the same reason as the profiles event. |
| `ProjectWorktreeIgnoresChanged { project_id, rules }` | One project's whole ignore set after `SetWorktreeIgnores` — and when a rescan collects a tombstone, so the GUI's list matches the daemon's. |
| `SharesApplied { workspace_id, trigger, actions, error }` | A provisioning run finished — after `CreateWorktree`, after a worktree was adopted, or after `ApplyShares`. `actions` is one line per rule (`verb`, `bytes`, `fallback`, `note`); `error` is set only when the run could not be attempted at all, because a worktree with three of four shares is still a usable worktree. |
| `DaemonNotice { level, message }` | `Warning`/`Error`/`Info`, e.g. login-shell env fallback. |
| `DaemonShuttingDown { reason }` | |

## Attach, sequences and resync

```
GUI                                DAEMON
 ├── AttachTerminal(size) ────────►│ adopts size only if first subscriber
 │◄── AttachAck(snapshot seq=N) ───┤ full grid + scrollback tail
 │◄── TerminalDelta(seq=N+1) ──────┤ damaged rows only
 │◄── TerminalDelta(seq=N+2) ──────┤
 │                                 │ subscriber queue full ⇒ drop, then:
 │◄── TerminalResync(snapshot) ────┤ one fresh snapshot, never a backlog
```

`seq` is per terminal and monotonic. The client discards `seq ≤ last`, applies
`seq == last + 1`, and on a gap re-attaches instead of guessing. Deltas reach
only the clients that attached; everyone else sees `TerminalActivity`. The
mechanics (8 ms coalescing, the 256-deep queue, `emit_seq`) are in
[terminal.md](./terminal.md).

## Errors

`ProtocolError { code, message, details }` with `ErrorCode`:
`InvalidRequest`, `NotFound`, `Conflict`, `PreconditionFailed`, `GitError`,
`SpawnError`, `IoError`, `ProviderNotInstalled`, `ProtocolViolation`,
`Internal`, `Unknown`.

`PreconditionFailed` is the "you must do something first" code: close an active
session, remove a worktree with running sessions / dirty tree / merge in
progress, remove a project with `KeepEverything` while sessions run.

## Forward compatibility

- Every protocol enum is `#[non_exhaustive]`.
- The enums that appear as *fields* rather than as message discriminants
  (`ErrorCode`, `ClientKind`, `Signal`, `NoticeLevel`) each carry an `Unknown`
  variant with `#[serde(other)]`, so a newer daemon naming a value an older
  client has never heard of does not break its decoder. `EditorSurface`, which
  the handshake carries, is the exception: it has no `Unknown` arm, so a surface
  name this build does not know would fail the handshake decode — unreachable
  today only because versions must match.

## The `client` crate

`client::Client` is deliberately **synchronous** (`std` Unix sockets, one
reader thread, `flume` channels — no tokio, no GUI toolkit):

- `Client::connect(socket_path, client_version)` performs the handshake and
  exposes `daemon_info()`. The `Hello` is built internally from
  `PROTOCOL_VERSION` and `ClientKind::Gui`; `connect_as(..., kind)` picks
  another kind. `connect_with(socket_path, hello)` takes a caller-built
  `Hello`: `forgectl` sends `ClientKind::Cli` with `caller_session_id` from its
  `FORGE_SESSION_ID`. A CLI connection
  is not sent `TerminalActivity`, `TerminalBell`, `ClipboardStore`,
  `EditorFrame`, `EditorFocusRequested`, or `ProviderUsageChanged`. Orchestration requests
  (`OrchestrationStatus` … `ReportAgentActivity`) and their events (`RunUpdated`, `TaskUpdated`,
  `AttemptUpdated`, `MailboxChanged`, `RunStateChanged`, `RunRemoved`) are
  defined in `crates/protocol/src/{request,event}.rs`; their semantics, through
  the `forgectl` commands that send them, are in
  [orchestration.md](./orchestration.md).
- `request(body)` / `request_timeout(body, dur)` block until the matching
  response arrives. They must be bridged off the UI thread.
- `events()` returns a bounded receiver (64 events). The reader uses nonblocking
  delivery; overflow disconnects so the GUI reconnects for a fresh snapshot.
- On EOF every pending request wakes with `ClientError::Disconnected`.
- Typed wrappers cover the requests the GUI makes by hand, including
  `set_app_state(key, value)` / `get_app_state(key) -> Option<String>`
  (`SetAppState`/`GetAppState`) and
  `set_provider_executable(provider_id, Option<PathBuf>)`
  (`SetProviderExecutable`, `None` clears the override). Ack-only requests
  return `()`; a non-`Ack` answer is `ClientError::UnexpectedResponse`.

`client::Store` is the passive replica: `apply_snapshot`, `apply_event`,
`attach_terminal`, `detach_terminal`, `merge_scrollback`, `app_state_value(key)`
for a persisted GUI preference from the last snapshot, and a `CellGrid` per
attached terminal. `EventOutcome`/`DeltaOutcome` tell the GUI when it must
re-attach (sequence gap) — see [terminal.md](./terminal.md).
