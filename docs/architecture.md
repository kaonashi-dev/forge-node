# Architecture

Forge is a native desktop app for running many terminals and coding agents
across Git repos and worktrees. This document is the system map and reflects
what is implemented; see the per-topic pages in [README.md](./README.md) for
details (domain, protocol, terminal, agents, worktrees, persistence) and
[`AGENTS.md`](../AGENTS.md) for invariants. Cost model before touching the
delta path, the GUI's render path, the core lock, or anything that spawns a
process: [performance.md](./performance.md). ADR numbers: [decisions.md](./decisions.md).

## Principles

- **P1 Terminal-first.** `AgentSession = TerminalSession + AgentDescriptor`;
  a new CLI is supported with a descriptor. See [agents.md](./agents.md).
- **P2 Agent-agnostic.** No core logic does `if provider == claude`; every
  provider difference lives in `crates/agents`.
- **P3 The daemon owns execution.** GUI = presentation + interaction; daemon =
  processes, PTYs, sessions, Git, persistence. Closing the GUI kills nothing.
- **P4 The worktree is the isolated workspace.** The main checkout is a
  `Workspace` like any other, never a special case — including for the files a
  project shares between its checkouts, whose store lives in the repository's
  common git dir rather than in anybody's working copy. See
  [worktrees.md](./worktrees.md).
- **P5 Session graph from day one.** `parent_session_id` /
  `root_session_id` exist; the rail indents children under the parent.
  Cross-provider handoff, spawn-child and send-context are Forge-mediated — see
  [session-context.md](./session-context.md).
- **P6 Simplicity over speculative abstraction.** Git CLI, standard PTYs,
  descriptors, a Unix socket, one window.
- **P7 Native where it matters.** The GUI is the native Blood client
  (`apps/blood`, macOS); the daemon owns every PTY and the only VT engine.

## Two processes (ADR-003)

```
forge-blood   GUI (Blood, macOS)  — terminal and controls
forge-daemon  runtime (Blood)     — PTYs, sessions, git, persistence
```

The packaged daemon and `forgectl` are the Blood ports in `apps/forge`; the Rust
`crates/daemon` and `crates/forge-ctl` described below remain the reference their
black-box suite (`scripts/dev daemon conformance`) holds them to.
Closing the GUI never kills sessions; the daemon owns execution. They talk over
a Unix domain socket with length-prefixed MessagePack frames (ADR-004): `u32`
big-endian length + payload, 16 MiB max.

## Crates

```
domain           shared model: ids, project, workspace, session (+state machine),
                 agent descriptors/runtime types, context, and the terminal wire
                 types (Row/Cell/Cursor/Snapshot/Delta) shared by both sides
protocol         ClientMessage/DaemonMessage, framing, handshake, requests,
                 responses, events, errors — transport-agnostic
terminal-core    PtyBackend/PtyHandle (portable-pty), TerminalEngine trait,
                 AlacrittyEngine, DeltaBuilder, bracketed-paste encoding
editor-control   independent daemon–editor control framing and messages
editor-conformance
                 black-box tests of a built forge-editor (feature `binary`)
agents           provider registry, verified detection, three built-ins
                 (claude, opencode, cursor)
review           Forge Review's pure engine: pack, rules, presets, answer
                 parsing, validation and scoring — no disk, process or clock
codebase-graph   a project's code graph (files, functions, classes, calls,
                 imports, inheritance), its queries and cache.bin — pure
diagram-gen      a change's sequence/ER/class/flow diagrams from the diff and the
                 graph — pure, deterministic
review-hypotheses
                 hypotheses, slices and the consolidation of parallel reviewers — pure
knowledge-base   a project's review knowledge base rendered as four files — pure
runtime-sandbox  sandbox checks: checks.toml targets under macOS sandbox-exec, process
                 groups, bounded output
git-service      git CLI wrapper (LC_ALL=C, 30s local timeout), repo + worktree ops
fs-service       workspace list/read/write/search; paths stay inside the checkout;
                 the go-to-definition provider trait and the grep heuristic
languages        language and language-server registry (languages.toml + user
                 overrides); root markers; no I/O but `exists`
syntax-index     tree-sitter tags/locals definition provider (grep-then-parse)
external-index   opt-in ctags and SCIP definition providers
lsp-client       blocking std-thread LSP client: framing, lifecycle, definition
persistence      SQLite (WAL + FK), migrations, repositories, orphan reconciliation
client           sync UDS client + passive CellGrid replica (no tokio)
daemon           the runtime: core dispatcher, server, registry, terminal loop,
                 shell env, services  → binary forge-daemon
forge-ctl        MCP-first client for runs, tasks, context and session dispatch
                 → binary forgectl. Never depends on daemon.
test-support     FakePtyBackend, fake agents, temp git repos
```

The GUI, `forge-blood`, lives outside the Cargo workspace at `apps/blood`. It is
written in [Blood](https://github.com/anomalyco/blood) (toolchain pinned in
`apps/blood/package.blood`), links AppKit and runs only on macOS. It links none
of these crates: `apps/blood/src/wire` implements the protocol itself, so a
protocol change is a change to both sides, and its `PROTOCOL_VERSION`
(`wire/conn.blood`) follows `protocol::PROTOCOL_VERSION`.

The terminal editor, `forge-editor`, is Blood as well and also outside the
workspace, at `apps/editor` ([README](../apps/editor/README.md)). The daemon
spawns it for an Editor session and speaks to it over the `editor-control` wire;
`apps/editor/src/control` is the editor's own codec for that wire, and
`apps/editor/scripts/generate.ts` copies its version and caps from
`crates/editor-control` into `src/version_data.blood`. `editor-conformance`
runs the black-box suite against whatever binary `$FORGE_EDITOR_BIN` names.

Dependency direction is one-way and enforced by `Cargo.toml`:
`client → {protocol, domain}`,
`daemon → {agents, client, editor-control, fs-service, git-service, languages,
review, review-hypotheses, codebase-graph, diagram-gen, knowledge-base, runtime-sandbox,
syntax-index, external-index, lsp-client, persistence, protocol,
terminal-core, domain}`, `fs-service → {git-service, languages}`,
`codebase-graph → domain`, `diagram-gen → {codebase-graph, domain}`,
`review-hypotheses → {review, domain}`, `knowledge-base → domain` (and `serde_json`),
`runtime-sandbox` → none of ours (`nix`, `toml`),
`persistence → {codebase-graph, knowledge-base, review, domain}`,
`{syntax-index, external-index} → {fs-service, git-service, languages}`,
`editor-conformance → editor-control` (dev-dependency only) and
`test-support → {domain, terminal-core}`. `forgectl` is `forge-ctl → {client, protocol, domain, git-service,
codebase-graph, runtime-sandbox}` — git for its review bench, `codebase-graph`
to read `cache.bin` without a daemon, `runtime-sandbox` for the `checks.toml`
path and cap; its binary and library never depend on `daemon` (only its integration tests boot one).
Every other crate depends on `domain` alone or on nothing (`editor-control`,
`languages`, `lsp-client`), and there is no cycle. The GUI decodes the
`domain::terminal` wire types into its own replica; it does not emulate. ADR
numbers cited in code are indexed in [decisions.md](./decisions.md).

The Blood client is single-threaded. Its window loop waits on the daemon's
socket, which is non-blocking: requests queue until the kernel takes them, one
pump reads at most 2 MiB, and a frame's length is checked against 16 MiB before
any of it is buffered. A terminal frame is decoded straight into the passive
grid of the terminal it names, and only the lines whose revision moved are
drawn again, so a frame of output never rebuilds the sidebar. Every other frame
goes to `update`, which changes state, while `draw` reads it. Neither does I/O:
a daemon request is queued as a `Req`, and anything else outside the window —
the clipboard, file dialogs, opening a URL or a path, restarting the daemon — is
an `Errand` the loop performs and answers with a message.

On startup the client dials `$FORGE_SOCKET` or the per-user socket. When nobody
listens it starts `$FORGE_DAEMON_BIN`, a `forge-daemon` beside its own
executable, one on `PATH` or the installed app's — never a checkout's own build,
which could migrate the everyday database — unless `--no-daemon` says not to.
After every dial it asks for a fresh snapshot; a reply is matched to the request
that is still wanted, so a late answer never lands on another checkout, and a
lost connection turns pending changes into errors rather than sending them
again. The reads the daemon answers inline — `git diff`, a directory listing, a
file read, a search — are ordinary requests on the same socket, so the window
never waits on one.

The macOS menu bar, right click, dropped files and the system's appearance and
motion settings come from `apps/blood/native/forge_mac.m`; the rest is Blood's UI
package. Text files open in daemon editor sessions: `forge-editor` holds the document
and its draft, and the client (`apps/blood/src/files/editor`) paints the
session's frames and sends it input ([editor.md](./editor.md)). Previews read
with `ReadFile`. Saving is the editor's: a file an agent changed meanwhile
becomes a conflict the pane offers to settle (Keep mine / Take disk / Compare)
rather than being overwritten. External edits arrive through
connection-scoped directory watches (`WatchFiles`): `daemon::file_watch`
coalesces native events into `FileChanged`, the GUI re-reads only what it
shows, and every read and write still goes through `fs-service` (ADR-012).

The file tree reads real immediate children with `ListDirectory`, including the
root (`path: ""`), empty directories and dotfiles. A folder keeps its last
listing and its error beside it while another read is on the way, owes one more
read when something changed meanwhile, and is unknown — not empty — until its
first listing lands. Only the folders on screen are watched, at most 128, and
the watch set is sent again only when it changes. File names for the palette
come from `SearchFiles` over the daemon's cached `ListFiles` index, which never
decides which directories exist in the tree. Paths dropped from Finder onto a
terminal are pasted shell-quoted; nothing on that path touches the files.

### Client ownership

`apps/blood/src/` is one namespace, `forge`: the window loop and state
(`main`, `app`, `errands`), the daemon's data (`store`, `model`, `prefs`), the
wire (`wire/`), the shell (`shell/`), the shared visual layer (`look/`), and the
feature directories (`terminal/`, `projects/`, `sessions/`, `files/`, `git/`,
`work/`, `agents/`, `review/`, `spec/`, `settings/`, `dialogs/`). The full map is
[ui.md](./ui.md). The store is a read-only replica; a view never runs a
subprocess, reads a workspace file or opens a socket.

## Authoritative terminal (ADR-011)

Exactly one VT engine runs, in the daemon. On attach it sends a full
`TerminalSnapshot`; then it sends `TerminalDelta`s carrying only damaged rows.
The client keeps a passive `CellGrid` of cells and applies row diffs.

- **Sequence:** each terminal has a per-emit `seq`. The client discards
  `seq ≤ last`, applies `seq == last+1`, and re-attaches on a gap (`> last+1`).
- **Coalescing:** the PTY loop drains available bytes, then emits a delta at
  most every ~8 ms (≤125/s). Read waits on `poll` until input or the next emit /
  synchronized-output deadline; it does not sleep after a successful read.
  Unwatched sessions still consume the child's output at full speed and simply
  skip emit.
- **One lock per batch:** feeding, routing and the activity bump all happen in a
  single core-lock acquisition (`Daemon::pump_terminal_batch`), not three.
- **Backpressure:** each client's outbound queue is bounded (256). When it fills
  the client is marked "behind" for that terminal and, once drained, gets a
  single fresh resync instead of a backlog — the PTY loop never blocks and daemon
  memory stays bounded.

## Sessions & the graph (ADR-010)

A session is a domain node (`Shell`, `Agent`, `Editor`, or `Task` — a project
action's command, see [actions.md](./actions.md)) with a state machine
(`Starting → Running → Exited/Orphaned/Failed`, restart back to `Starting`) and a
`parent_session_id` / `root_session_id`. The graph is logical, not the process
tree: children are re-parented to the grandparent on close, depth is capped at 8,
and cycles / cross-project parents are rejected. Kill signals the whole process
group (SIGHUP for shells, SIGTERM for agents, SIGKILL after the grace period), so
grandchildren never orphan.

Editor sessions hold an unsaved buffer and are unconditionally exempt from idle
stopping; see [editor.md](./editor.md) for their control channel and surfaces.

Every live session also carries a runtime-only `last_activity_at` — the last
moment its PTY produced output or received input — bumped at most once a second
by the PTY thread and never persisted. A sweeper thread reads it every 30 s and
applies the `[sessions]` idle policy (`crates/daemon/src/idle.rs`): a quiet
session is reported once per quiet spell, and, only if the user sets
`idle_stop_after_secs`, ended through the normal kill path so it stays
restartable. A second clock — age since creation — answers "open too long" and
never stops anything. A session waiting on the person shows how long it has
waited in its header.

A worktree Forge creates lives away from the repository, so it arrives without
the untracked files the project needs to run. Which ones follow it is a
per-project set of rules (`crates/daemon/src/shares`), and the split is
the one `idle.rs` uses: `plan.rs` decides as a pure function of the rules and
what is on disk, `apply.rs` performs the copy / CoW clone / symlink / command,
and `core.rs` owns which workspace and when. Provisioning runs on a worker and
reports with `SharesApplied` — a setup command is a subprocess, and the GUI
channel that would have carried the request also carries every keystroke.

## Persistence (ADR-009)

SQLite stores metadata only — organizational project groups, projects,
execution workspaces, sessions and their graph, context envelopes, provider
overrides, the orchestration ledger, Forge Review runs with their findings,
feedback, codebase graph, knowledge base and sandbox runs, spec-run metadata,
opaque app state. Never the terminal
stream (scrollback lives in bounded daemon memory). `terminal_id` is runtime-only
and never persisted.

A PTY never survives the daemon, so every session row a restart finds is dead.
What happens to it is `sessions.persist_history`: by default the daemon drops
the session rows on startup and the app opens on a clean tree; with the flag on
they are kept and reconciled to `Orphaned`, restartable through
`RestartSession`. Project groups, projects and workspaces survive either way.
`scripts/dev daemon` runs isolated (`FORGE_SOCKET` and `FORGE_HOME` under a
fresh temp dir), so a dev daemon never contends with the daily one and its
worktrees land in `$FORGE_DEV_DIR/worktrees`; one writer owns one set of paths.

## Concurrency

The daemon runs tokio (multi-thread). Domain state sits behind one
`Mutex<Inner>`; spec runs and every slow-read cache (pull requests, external
agent transcripts, usage analytics, session conversations, the file index,
definitions, language servers) keep their own locks, so a `gh` call or a
transcript scan never serializes PTY work. Request handlers are synchronous and
run via `spawn_blocking` (git and PTY spawns block), so the lock is never held
across `.await`. Each PTY has a dedicated OS thread that feeds the engine and
routes deltas. Lock order is always `spec runs → inner → registry`.

The configuration is an `RwLock<Arc<Config>>` that `ReloadConfig` replaces
whole; a reader clones the `Arc` and never holds the lock. What the daemon
reads only while it starts (`RESTART_KEYS` in `crates/daemon/src/config.rs`)
keeps its running value, and the reload names it.

## Slow work: reads, workers and events

Three shapes keep a subprocess or a network call from holding a request
handler on the GUI's connection, which also carries every keystroke:

- **Local reads answer inline.** `GetWorkspaceDiff`, `GetSessionChanges`,
  `ListDirectory`, `ReadFile`, `SearchFiles`, `GetRebaseState`,
  `GetUsageAnalytics` and `GetSessionConversation` run `git` or read the disk
  outside the core lock and return the answer itself. Their results are
  runtime-only: no column, no `Store` field.
- **Network work acks, then reports.** `FetchRemote`, `RefreshPullRequests`,
  `CreatePullRequest`, `GetPullRequestMergeContext`, `MergePullRequest` and
  `DraftCommitMessage` (an agent CLI run) ack when the work starts and answer
  with an event. Each
  coalesces on a flag (`fetching`, `pr_refreshing`, `pr_opening`, …) that a
  `Drop` guard releases, so a panicked worker never latches it.
- **Long agent work is a session.** Opening a pull request, a Forge Review, a
  review's chat, a pull-request review or **Show me**, and every spec-run stage
  run as ordinary agent sessions with a prompt; Forge validates what they hand
  back rather than trusting a provider flag. A review of someone else's pull
  request is guarded by `READ_ONLY_RULES`
  (`apps/blood/src/work/review_prompt.blood`) at the end of its prompt.

Merging is a person's action: `MergePullRequest` is pinned to the head the
merge context read (`--match-head-commit`), refuses a concurrent merge of the
same pull request with `Conflict`, and drops the merged pull request from the
cache. The invariants behind each shape are in [`AGENTS.md`](../AGENTS.md).
