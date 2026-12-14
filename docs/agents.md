# Agent providers

An **agent is a terminal session running a known CLI** (ADR-006). Forge does
not speak to agents over an API; it spawns their interactive TUI in a PTY and
renders it like any shell. Everything provider-specific lives in
`crates/agents` (principle P2) — no other crate branches on a provider id.

ADR-007 (declarative provider registry).

## Built-in providers (`builtins.rs`)

| id | Display name | Binary candidates (in order) | Probe | Marker | Config directory | Resume | Prompt | Read-only |
|----|--------------|------------------------------|-------|--------|------------------|--------|--------|-----------|
| `claude` | Claude Code | `claude` | `--version`, 3 s | — | `CLAUDE_CONFIG_DIR` | `--resume <id>` | positional | `--permission-mode plan` |
| `opencode` | OpenCode | `opencode`, `opencode2` | `--version`, 3 s | — | `OPENCODE_CONFIG_DIR` + `XDG_DATA_HOME` | `--session <id>` | `--prompt <text>` | unsupported in V2 |
| `cursor` | Cursor CLI | `agent`, `cursor-agent` | `--version`, 3 s | output or unambiguous basename must contain `cursor` | — | `--resume <id>` | positional | `--mode ask` |

All three are interactive TUIs and take no `default_args`. Each capability flag
restates whether the matching spelling is declared — `supports_resume` a
`ResumeStyle`, `supports_initial_prompt` a `PromptStyle`, `supports_review` a
`ReviewStyle` — so the GUI can read the flag and the launch builder the
spelling. OpenCode is the one that names its prompt: `opencode [project]`
reads its positional as a *directory*, so a prompt put there would launch it
in a folder named after the prompt.

## Read-only mode

`AgentDescriptor.review` is how a provider is launched so that it reads and
reasons but does not write — the third sibling of `ResumeStyle` and
`PromptStyle`, and declared for the same reason. It carries the flags and the
name the provider itself uses for the mode, which is what lets a menu say which
of two different postures the user is picking.

It serves read-only orchestration tasks, review chat and `forgectl session
spawn --read-only`. The GUI's pull-request review does not use it: that review
is kept a read by its prompt (`domain::pr_review::READ_ONLY_RULES`), so every
agent and profile can run it. `build_launch` appends those flags **after** a profile's own
arguments so they win — a profile must not turn a review into a session that
can edit the checkout — and refuses with
`AgentError::ReviewUnsupported` when a read-only launch is asked of a provider
that declares none. Refused, never downgraded: a review that can write is not a
weaker review, it is a different thing.

OpenCode V2's installed interactive command does not expose `--agent plan`.
Forge therefore refuses interactive read-only OpenCode launches. Structured
[Forge Review](./review.md) uses a separate capability: `opencode run` accepts
`--agent plan` and prints the answer for Forge to validate.

The daemon remembers which sessions were launched this way (`Inner::read_only`,
runtime-only like `resumed_from`) and re-applies the flags on a restart. That is
the opposite of what it does with the initial prompt, which is deliberately not
re-sent: a restarted review that came back able to write would be a different
session wearing the same name.

## Resume

`AgentDescriptor.resume` is how a provider re-enters one of its own earlier
sessions, as data rather than behavior: `ResumeStyle::Flag` names the flag
that precedes the id. `build_launch` puts those arguments after
`default_args` and *before* a profile's own, and refuses with
`AgentError::ResumeUnsupported` when a resume is asked of a provider that
declares none, rather than silently starting a fresh conversation.

Cursor's `--resume` takes an optional chat id; Forge always supplies the explicit
id discovered from its chat directory, before any profile flags.

The id is the provider's own — the one its transcript records — and every CLI
resolves it relative to its working directory, so a resumed session is launched
in the directory the original run happened in. It is also scoped to an
*account*: `ExternalAgentSession::profile_id` names the profile whose store the
transcript was read from, and the history panel launches with that profile,
because the default account has never heard of an id recorded under a profile's
config directory. See `docs/ui.md` for the history panel that sends them.

The `cursor` marker exists because `agent` is an ambiguous name — on many
machines it is another vendor's CLI. That generic candidate is `Rejected` when
its probe output lacks the marker, then detection falls through to `cursor-agent`.
The unambiguous `cursor-agent` basename is accepted even if its version output
is only a number.

## Two levels of adapter (ADR-007)

1. **Descriptor** (`AgentDescriptor`) — static data: candidates, probe,
   capabilities. This is what every MVP built-in is.
2. **`AgentAdapter` trait** — for providers that need behavior (initial
   prompts, session detection). The MVP ships **no** real adapter; the generic
   `DescriptorAdapter` wraps a descriptor with no special behavior. Resume did
   not need one: its spelling fits in the descriptor as data.

### Adding a provider

1. Add an entry to `builtins()` in `crates/agents/src/builtins.rs`, following
   the current `descriptor` helper and keeping picker order. Declare usage,
   config-directory, resume, prompt and read-only capabilities from the
   CLI's contract, using `None` for unsupported capabilities. Set
   `expect_substring` whenever a candidate name can belong to another program.
2. Nothing else changes: `AgentRegistry::new()` seeds itself from `builtins()`,
   the daemon exposes it through `ListAgentProviders`/`GetSnapshot`, and no
   other crate branches on provider id (P2).
3. Cover it in `crates/agents/src/detection.rs` tests with a fake executable on
   a temp PATH (`test_support::write_script`).

A provider that needs *behavior* (an initial prompt, a resume that is not just
"these tokens, then the id") implements `AgentAdapter` instead — but
`AgentRegistry` has no public registration API today, so wiring one in also
means extending the registry.

Custom user-defined *providers* from `config.toml` are post-MVP and not
implemented; the owned `String` fields in `AgentDescriptor` already allow
descriptors to travel over IPC when they arrive. Launch **profiles** (below)
are implemented and orthogonal: they key on `provider_id`, so a future custom
provider gains them for free.

## Launch profiles

A **profile** is a named way to start a known provider — its own binary, its
own account and its own arguments. It replaces the hand-written shell wrapper
people write to run two accounts:

```fish
function claude-personal
    set -lx CLAUDE_CONFIG_DIR "$HOME/.claude-personal"
    mkdir -p "$CLAUDE_CONFIG_DIR"
    command claude $argv
end
```

A profile is *not* a provider: it borrows the descriptor's icon, detection,
binary candidates and usage source, and overrides only how the process starts.
`domain::AgentProfile` carries `{ provider_id, name, executable, config_dir,
args }` — five fields, because a profile that could set anything was a second,
worse copy of the agent's own configuration file. The bare provider is the
implicit profile (`profile_id: None`).

**Provider-specific knowledge stays here** (P2): each descriptor declares how
it is pointed at a directory, as data.

```rust
ConfigDirSpec {
    vars: vec!["CLAUDE_CONFIG_DIR"],
    help: "A separate account: its own login, settings, history and plugins.",
}
```

`CLAUDE_CONFIG_DIR` is the documented account switch for Claude Code (settings,
session history and plugins move with it). OpenCode needs two variables for
the one directory, because it splits what Claude keeps together:
`OPENCODE_CONFIG_DIR` moves the directory `opencode.json` is read from — and
with it the agents, commands and plugins declared beside it —
while `XDG_DATA_HOME` is what moves `opencode/auth.json` and the session
storage. Setting only one would switch half an account, so a profile sets both.
Cursor CLI declares none: it documents no configuration switch, so its profiles
change the binary and the arguments only, and a directory saved for it is
refused rather than stored where nothing would read it.

**Where the directory actually is** is a runtime question, so it is resolved at
launch and not at save (`AgentProfile::resolve_config_dir`): an absolute path is
used as typed, `~/…` is expanded, and anything else is relative to the
launching user's `$HOME`. That last rule is the whole point — the daemon's own
working directory is `/` under launchd, where a `.claude-personal` created
relative to it fails on a read-only file system. `ensure_config_dir` then runs
the wrapper's `mkdir -p` with mode `0700` before the launch. Nothing matches on
a provider id to do either.

A profile's `executable` is resolved the same way a shell would resolve it
(`agents::resolve_executable`): an absolute path as given, a bare name looked up
on the resolved login-shell PATH. That is the second shape a personal profile
takes — no directory at all, because a `claude-personal` wrapper on `PATH`
already carries the account. A shell *alias* is not a program and cannot be
launched: what runs is the script or symlink it stands for.

**A profile is an account, and everything that reads a provider's own
directories reads all of them.** Moving the config directory moves the
transcripts with it, so both scans take the profile list and walk one store per
account, dropping duplicates by canonical path:

- `agents::history::discover` (the history panel) scans `<config dir>/projects`
  for Claude Code and `<config dir>/opencode` for OpenCode — the latter
  because the directory *is* `XDG_DATA_HOME` for the launch — alongside each
  provider's default store. Default stores honor `CLAUDE_CONFIG_DIR` and
  `XDG_DATA_HOME`. Cursor reads `~/.cursor/chats`. The cache fingerprint includes
  account identities, providers and directories, so changing a profile refreshes
  attribution immediately; identical session ids in distinct accounts stay distinct.
- `agents::collect_analytics` (the usage page) sums `<config dir>/projects` for
  Claude with the default account's. The page is what the machine spent, not
  what one login did, so the totals are the sum; saving or deleting a profile
  drops the cached scan.

### Where a meter comes from

`AgentDescriptor.usage_source` names the mechanism; `crates/agents/src/usage`
holds the provider-shaped half. Only Claude declares one:

| id | Source | How it is read |
|----|--------|----------------|
| `claude` | `ClaudeOauth` | `~/.claude/.credentials.json` (or the Keychain) → the Anthropic usage endpoint |

The allowance meter (`usage::collect`) reads one account at a time, and the
daemon sweeps all of them: the default login plus every profile that moved the
config directory, each probed against an environment whose `ConfigDirSpec`
variables point at that account (`agents::env_for_config_dir`, the same helper
the launch uses, so a reading and a launch cannot disagree about which login
they mean). Every reading carries the `profile_id` it came from, and Settings →
Stats & usage draws one subscription meter per account rather than one per
provider.

On macOS the Keychain holds a single Claude login — the default account's — so a
profile whose own directory has no `.credentials.json` reports **nothing**
rather than falling back to it. A meter under a profile's name showing the
default account's numbers is the failure this split exists to prevent; note
that a fresh `CLAUDE_CONFIG_DIR` also means the CLI itself starts logged out
until that account is signed in.

### Rules

- A profile belongs to one provider. Launching OpenCode with a Claude profile
  is `InvalidRequest`, not a silently ignored field.
- Names are unique per provider, case-insensitively (a unique index in SQLite,
  surfaced as `Conflict`): two profiles cannot render as the same menu entry.
- A config directory for a provider that declares no `ConfigDirSpec` is
  `InvalidRequest`: a directory nothing is ever told about would look saved and
  change nothing.
- `domain::RESERVED_PROFILE_VARS` (`TERM`, `TERMINFO`, `COLORTERM`,
  `FORGE_SESSION_ID`, `FORGE_WORKSPACE`, `FORGE_SOCKET`, `FORGE_RUN_ID`,
  `FORGE_TASK_ID`, `FORGE_ATTEMPT_ID`, `FORGE_REVIEW_ID`, `FORGECTL_JSON`) is
  the set of names Forge reserves in the child's environment. A profile can no
  longer name a variable at all; the constant is the contract every descriptor's
  `ConfigDirSpec` is tested against.
- Inside a Forge-launched PTY, `forge-daemon` is on `PATH` and
  `FORGE_SESSION_ID` is set. Agents cite or spawn other sessions through Forge,
  not peer-to-peer: `forge-daemon session list|read|spawn-child` and
  `forge-daemon context send|list`. Full model, GUI gestures and framed paste:
  [session-context.md](./session-context.md).
- A profile with its own `executable` is version-probed when it is **saved**,
  exactly like a `SetProviderExecutable` override, so the daemon still never
  launches a binary no probe accepted. At launch time only its presence and
  executable bit are re-checked.
- Deleting a profile never touches sessions it already started; `RestartSession`
  re-applies the profile, and refuses if it is gone rather than silently
  restarting under a different account.
- Arguments are stored as a list and passed one by one; the editor parses its
  text like a command line (whitespace separates — a newline is just more
  whitespace — quotes group, backslash escapes), so `--model opus` is two
  arguments. It writes them back one flag per line, quoting only an argument
  that really contains whitespace and giving that one a line of its own.
  `normalizeArgs` repairs the profiles the previous editor saved, where a whole
  line became one argument. No shell ever runs any of it: `$HOME`, `*` and `;`
  reach the agent as characters.

## Detection (`detection.rs`)

Runs in the daemon at startup (in the background, off the snapshot path) and on
`RefreshAgentDetection`, always against the **resolved login+interactive
shell environment** (see [terminal.md](./terminal.md#login-shell-environment-12-daemonsrcenvironmentrs)).

```
override set?  ──yes──►  probe that path  ──►  Installed | Rejected | ProbeTimeout
      │ no
      ▼
for candidate in binary_candidates:
    find executable on env.path_entries       (none? → next candidate)
    run `candidate --version` under timeout   (stdout+stderr drained on threads)
    ├─ marker present, basename unambiguous, or none required
    │                                  → Installed { executable, version }   (stop)
    ├─ marker missing from ambiguous candidate
    │                                  → Rejected { candidate, reason }      (next)
    └─ timeout                         → ProbeTimeout                        (stop)
no candidate left → the last Rejected, else NotFound
```

Notes:

- A user override (`SetProviderExecutable`) skips the PATH search but is still
  verified by the probe.
- When every candidate was rejected, the *last* rejection is reported rather
  than `NotFound` — the picker can then say why (`agent` was another vendor's
  CLI) instead of "not installed".
- A candidate that cannot even be spawned is also `Rejected` (reason: "failed
  to run version probe: …"); only a hang produces `ProbeTimeout`.
- `version` is the first non-empty line of stdout **and** stderr combined
  (some CLIs print their version on stderr).
- The probe child is killed and reaped on timeout; a hung `--version` can never
  block the daemon.
- `DetectionResult.checked_at` is stamped when detection finishes; results are
  cached by the daemon in `Inner.detections` (`core.rs`) — *not* in
  `AgentRegistry`, whose own detection map stays empty in production — and
  broadcast as `AgentDetectionChanged`.
- `RefreshAgentDetection { provider_id }` re-resolves the login+interactive
  shell environment before probing exactly one provider when `provider_id` is
  `Some` (leaving the other cached results untouched) or all of them when it
  is `None`. This picks up a new `PATH` after a CLI update, including native
  installs that live ahead of Homebrew in `.zshrc`; already-running agent
  processes still need to be restarted. `SetProviderExecutable` re-detects
  **all** providers after storing the override.

## Registry (`registry.rs`)

`AgentRegistry` holds the built-in descriptors (each in a `DescriptorAdapter`),
per-provider executable overrides, and the latest `DetectionResult`s. It is
synchronous by design; the daemon side is thin orchestration living directly in
`daemon/src/core.rs` (there is no separate `AgentService` module) and it decides
where detection runs — a background thread at startup, the caller's thread on
refresh.

Overrides survive a restart: `SetProviderExecutable` writes to both the
registry and the `provider_overrides` table, and `Daemon::start` replays that
table into the registry. Both detection paths additionally read the
override straight from SQLite, so the persisted value wins regardless of
registry state.

## Launch (`descriptor.rs`)

`build_launch(descriptor, req, env) -> SpawnSpec`:

- `program` — absolute path: the request's `executable_override`, else the
  first candidate found on `env.path_entries`. `AgentError::NotInstalled`
  otherwise (surfaced as `ErrorCode::ProviderNotInstalled`).
- `args` — `descriptor.default_args`, the resume arguments, `req.extra_args`
  (the profile's arguments), explicit model/effort options, read-only flags, then
  the initial prompt last. The read-only flags follow the profile's so they win,
  and the prompt follows every flag so a positional one is not read as part of
  a flag. A resume, review or prompt the provider does not declare is
  `AgentError::ResumeUnsupported`, `ReviewUnsupported` or `PromptUnsupported`.
- `env` — the complete resolved environment plus `TERM=xterm-256color` and
  `COLORTERM=truecolor`.

`build_launch_with_config_dir(descriptor, req, env, config_dir)` is the same
builder plus a profile's directory, written to every variable the descriptor's
`ConfigDirSpec` names, *after* the terminal hints. `build_launch` is that
function with no directory, so there is one code path.

`FORGE_SESSION_ID` and `FORGE_WORKSPACE` are deliberately **not** added here:
the crate has no `SessionId`. The daemon injects them when it spawns the PTY
(`core.rs`), keeping this builder pure.

### Model and effort

`AgentDescriptor.model` and `.effort` declare supported spellings and allowed
levels. `CreateAgentSession` accepts optional `model` and `effort`; validation
and argument construction stay in `crates/agents`. Unsupported capabilities
or levels are `InvalidRequest`, never silently ignored.

| Provider | Model | Effort |
|----------|-------|--------|
| Claude | `--model <id>` | `--effort low\|medium\|high\|xhigh\|max` |
| Cursor | `--model <id>` | `--model <id>[effort=<level>]`; requires an explicit model |
| OpenCode | unsupported | unsupported |

The exact allowed levels are the descriptor's `EffortSpec.allowed`, not a
promise that every model accepts every level. Model ids are 1–128 ASCII bytes
from letters, digits and `._:/-`, and cannot begin with `-`. Explicit options
override singleton model/effort flags in a profile. Read-only flags still
follow those options and win. The daemon retains options across a session
restart in memory, not across a daemon restart.

## Attention (needs-you)

A session row shows attention when an agent's terminal rang and nobody has
typed into it since (`terminal::host::asks`; a shell's bell is a completion
beep and never counts), or when a hook reported `waiting` activity
(`row_status` in `apps/ui/src/app.rs`). Above the tree, the rail's **Needs you**
block lists live agent sessions in `waiting`, longest-waiting first with how
long each has waited (`rail::needs_you`), and the spec runs waiting at a gate. Providers that do not emit BEL on a permission / question prompt get a Forge-owned adapter at launch
(`crates/agents/src/attention.rs`). Assets live under
`~/.forge-node/agent-plugins/` (or `$FORGE_HOME/agent-plugins/`; idempotent, content-hashed).

The bell is a *question*, not a notification: `client::Store` keeps it for
every terminal (`Store::wants_attention`) and spends it only when the user
types into that terminal (`Store::answer_attention`). Looking at the terminal
does not answer it, so the mark stays on screen too until the prompt is
answered. See [terminal.md](./terminal.md#the-pty-loop-daemonsrcterminalrs).

| Provider | Injection | Signal |
|----------|-----------|--------|
| `opencode` | `OPENCODE_CLI_CONFIG_CONTENT` → CLI-only V2 package `forge-opencode/` (entry `tui.ts`, which OpenCode's Bun loads as it is; OpenCode skips a plugin path that is a file). The source is `crates/agents/src/forge-attention.ts`: `bun install`, `bun run check` (strict `tsc`) and `bun test` in `crates/agents` | execution events → working/idle; permission/form events → waiting, with BEL fallback |
| `claude` | `--settings` → Forge JSON (does **not** rewrite `~/.claude`) | turn/question/permission hooks → `forge-activity.sh`, with BEL fallback |
| `cursor` | Merge `beforeShellExecution` / `beforeMCPExecution` into `~/.cursor/hooks.json` (FORGE-gated) | Best-effort — Cursor has no permission-prompt hook |

Cursor is the only best-effort row, and it fails in both directions: it has no
permission-prompt hook, so a shell call rings even in a mode that never asks,
and a mode that asks about something other than a shell or an MCP call does not
ring at all.

`forge-ring-bell.sh` is a no-op without `FORGE_SESSION_ID`, drains stdin, and
never fails the agent. Editing OpenCode's `attention` config or Claude's
`preferredNotifChannel` does nothing here — Forge does not go through those
channels. `OPENCODE_PURE=1` / `--pure` disables the OpenCode plugin.

`OPENCODE_CLI_CONFIG_CONTENT` is a launch detail, not a terminal-contract variable:
it is not in `RESERVED_PROFILE_VARS`, and it composes with a profile's
`OPENCODE_CONFIG_DIR`. Provider-shaped knowledge stays in `crates/agents`; the
daemon only supplies the asset directory (P2).

## Client-facing view

`ListAgentProviders` and the `providers` field of `GetSnapshot` return
`ProviderInfo { descriptor, detection }` for every provider, in picker order;
`GetSnapshot` also carries `agent_profiles`, and every change to that set is
broadcast whole as `AgentProfilesChanged` (like usage and detection).
The GUI shows installed providers as launchable and the others with their
`DetectionStatus` (`NotFound`, `Rejected { reason }`, `ProbeTimeout`) and an
"override executable" affordance.

## Idle agents (`crates/daemon/src/idle.rs`)

An agent left running is not free: it holds a PTY, an OS thread, a VT engine
with up to `terminal.scrollback_lines` rows behind it, and, for the providers
that poll, a live connection. A day of work leaves a tail of sessions that
finished their task hours ago.

Every live session carries a runtime-only `last_activity_at` (see
[domain.md](./domain.md)). A sweeper thread evaluates the `[sessions]` policy
against it every 30 seconds, and the decision itself is a pure function of
(session, now, whether a client is attached, whether it was already warned), so
it is unit-testable without a PTY.

| Key | Default | Effect |
|-----|---------|--------|
| `idle_warn_after_secs` | `1800` | Inactivity after which a session is reported **once per quiet spell**. The only rule on by default. |
| `idle_stop_after_secs` | `0` (off) | Inactivity after which a session is **stopped**. Raised to `idle_warn_after_secs` if set below it. |
| `idle_stop_attached` | `false` | Whether a stop may end a terminal a client has open. |
| `idle_include_shells` | `false` | Whether the rules apply to shells; a shell at a prompt is a resting state, not a leak. |
| `long_running_warn_after_secs` | `0` (off) | Age since creation after which a session is reported once, however busy. Never stops anything. |

Two properties are worth stating plainly:

- **Nothing is stopped unless the user asks.** Ending someone's process is never
  inferred from a timer, so `idle_stop_after_secs` ships at `0`.
- **A stop is an ordinary stop.** It goes through the normal kill path (SIGTERM
  to the process group, SIGKILL after `kill_grace_ms`), announces itself with a
  notice, and leaves the session `Exited` and restartable. No client
  special-cases an idle death, because there is nothing special about it.

## Discovered history

Agent CLIs keep their own transcripts, and a run started in a plain shell — or
before the project was added to Forge — is still a run the user remembers.
`crates/agents/src/history` reads them into `domain::ExternalAgentSession` values
that ride along on every `GetSnapshot`. The daemon re-exports this module as
`external_agents` and holds its cache behind a separate mutex.

Discovery is per **directory**, not per project: each project root, each of its
workspace rows, *and* any directory still on disk under the project's managed
worktree directories that no ignore rule covers is scanned. That attributes a
run to the worktree it actually happened in, keeps the runs of a checkout whose
row is gone, and leaves a worktree the user forgot forgotten. Listing those
directories is part of the TTL-gated rescan, never of a fresh snapshot.

| Provider | On disk | Read from it |
|----------|---------|--------------|
| Claude Code | `~/.claude/projects/<slug>/<sessionId>.jsonl`, `<slug>` = every non-alphanumeric in the directory collapsed to `-` (Claude's `sanitizePath`, per UTF-16 unit; past 200 characters Claude truncates and appends a path hash, so a long slug is found by its 200-character prefix, as Claude does); subagents in `<sessionId>/subagents/*.jsonl` | recorded `cwd`/`gitBranch`, min/max `timestamp`, latest `aiTitle`, turn count, the last assistant `text` block and its `message.model` |
| opencode ≥ 1.17 | `~/.local/share/opencode/opencode.db` (and any `opencode-<suffix>.db` beside it), read by `crates/agents/src/history/opencode_db.rs` | `session` rows whose `directory` is the scanned one: `id`, `title`, `time_created`/`time_updated`, turns from `message`, the newest non-synthetic `text` part of the last assistant message, and that message's `modelID`. `parent_id` marks a subagent run — counted against its parent, never listed — and `time_archived` hides one the user put away |
| opencode < 1.17 (legacy tree) | `~/.local/share/opencode/storage` (XDG on every platform): `project/<hash>.json` → `worktree`, sessions in `session/<hash>/`, conversation in `message/<sessionID>/` and `part/<messageID>/` | `id`, `title`, `directory`, `time.created`/`updated`, turn count, the last assistant message's text parts and its `modelID`. A session with a `parentID` is a subagent run, counted against its parent rather than listed |
| Cursor CLI | `~/.cursor/chats/<workspace-hash>/<chat-id>/meta.json` | Recorded `cwd`, title, `createdAtMs`/`updatedAtMs`, and `hasConversation`; the directory name is the resume id. Readable prompts come from newest-first `prompt_history.json`. Conversation blobs are encrypted, so the count covers readable prompts, there is no assistant preview, and transcript reads report `truncated: true` |

The Cursor reader enumerates each account once and matches recorded
directories to the known checkouts, including canonical path aliases. Candidate
enumeration stops at 20,000 directory entries and retains at most 4,096 recent
files per account, with 60 cards per checkout. JSON files are limited to 1 MiB
before parsing. Discovery limits are logged at debug level. Cursor deletion
removes the named session directory, including its metadata, so a removed card
cannot be rediscovered from surviving metadata.

Four rules keep it honest and cheap:

- **Best effort, never an error.** An unreadable file, a malformed line or a
  missing directory yields fewer results.
- **Bounded.** Only the 60 most recently modified transcripts per directory are
  read, and a Claude transcript is streamed record by record through one reused
  buffer (`agents::jsonl`) — a record over 1 MiB is skipped without being held,
  and the rest are parsed into typed fields only when the scan reads anything
  out of them, with the `timestamp` recovered from the raw line so first/last
  activity stays exact anyway.
- **Off the lock.** `Daemon::snapshot` releases the core lock before calling
  `discover`, so transcript IO never blocks daemon state.
- **Cached.** `external_agents::Cache` reuses a pass for 10 s, keyed on a
  fingerprint of the directories it covered. `GetSnapshot` is answered on every
  reconnect, so without it the GUI re-read every transcript on disk to learn
  what it learned seconds earlier. Adding a project or worktree changes the
  fingerprint and rescans at once; the TTL only covers re-asking the same
  question, and an agent session ending invalidates it outright.

The recorded directory is verified against the one being scanned: Claude's slug
is lossy (distinct paths can collide onto one folder) and one opencode project
spans a repository and its worktrees, so a transcript from elsewhere is dropped
rather than mis-attributed.

### opencode's two layouts

opencode moved session storage into SQLite in 1.17 and stopped writing the JSON
tree, so **both are read**. The database comes first and the tree second, and a
session id already listed from a database is skipped on the way through the
tree: an upgraded machine has the same run in both places, and the copy the tree
holds stopped being updated the day opencode was upgraded.

The database belongs to another program. It is opened read-only with
`PRAGMA query_only = ON` on top, and every failure — no file, an unfamiliar
schema, a locked database, a malformed JSON blob — resolves to "no sessions from
here", so the tree is still scanned and the panel degrades to what it can read.
Columns are probed with `PRAGMA table_info` before they are selected, which is
what lets one build read a schema older or newer than the one it was written
for. Because the column stores whatever path opencode was started with, the
directory is matched against both the path Forge holds and its canonical form —
`/tmp` against `/private/tmp` is otherwise the difference between a full history
and an empty panel.

For a session recorded in the database there is no per-session file left, so
`transcript_path` is the database itself: that is where the run is recorded, and
what "reveal the transcript" has to point at.

## Token analytics

`ProviderUsage` says how much allowance is left; `agents::collect_analytics`
says what was actually spent. It reads the same transcript stores discovery
walks, but for the one thing discovery ignores — the usage record on every
billed turn — and aggregates them into a `domain::UsageAnalytics` for the
settings screen's Stats & usage page. Each provider keeps its own daily series
and per-account split; every daily bucket carries tokens *and* estimated cost,
so the page can switch its chart between the two readings without rescanning.

| Provider | Read from it |
|----------|--------------|
| Claude Code | every `type: "assistant"` record's `message.usage`: `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`, the `output_tokens_details.thinking_tokens` subset, and the `cache_creation` 5m/1h split that prices a cache write. `message.model` names the model, `message.id` dedupes |

OpenCode and Cursor are absent for the same reason they declare no
`UsageSource`: OpenCode bills through whichever model provider it is configured
with, and Cursor records nothing locally to count.

The same four rules as discovery apply, with different constants:

- **Best effort.** A malformed line is skipped, never an error.
- **Bounded**, and it says so: the 500 most recently modified transcripts per
  provider are read, a store's walk stops at 20,000 directory entries, and a
  record over 8 MiB is skipped without being held; every transcript that loses
  something to one of those caps is counted into `UsageAnalytics::skipped`. A
  bounded scan that looks exhaustive is worse than one that admits its bound.
- **Off the lock**, behind `daemon::usage_stats::Cache` with a 60 s TTL keyed on
  the window, so re-rendering the page re-reads nothing and asking a *different*
  question is not answered with the previous one's numbers.
- **Cheap where it can be.** Only files modified inside the window are opened,
  and only lines containing `"usage"` are parsed; most of a transcript is user
  turns and tool traffic.

Two counting rules are worth stating because getting either wrong silently
doubles a number:

- A resumed Claude session copies earlier records into the new transcript, so
  turns are deduped on `message.id` across every file in the scan.
- Thinking tokens are output tokens. `TokenTotals::reasoning` is reported beside
  `output`, never added into `total()`.

Cost is an estimate from `usage/pricing.rs`: Anthropic list prices per model
family in micro-dollars, with the documented cache multipliers (a read at 0.1x
input, a five-minute write at 1.25x, a one-hour write at 2x). A model with no
published price in this build contributes **nothing** and increments
`unpriced_turns`, which is what lets the page say the cost is a floor rather
than quietly under-reporting. Inventing a rate for an unknown model would turn a
missing number into a wrong one.

## Tests

`crates/agents` unit-tests detection and launch with `agents::test_support`
(fake executables on a temp PATH: correct marker, wrong marker, hanging probe,
a profile directory that must not touch `TERM`, a bare executable name found on
PATH, and directory creation).
`crates/daemon/tests/scenario_profiles.rs` covers launch profiles end to end: a relative
directory lands under `$HOME` and an absolute one where it says, the child
process really receives it along with the profile's arguments, a wrapper named
like a shell alias is found on PATH, a restart repeats all of it, and every
invalid profile is refused at save time.
`crates/test-support::fake_agent` provides the same for daemon-level tests.
Note that real daemon startup runs `--version` on whichever agent CLIs are
installed on the machine, so workspace tests are not fully hermetic.

## Activity hooks

A provider hook calls `forgectl hook --state working|waiting|question|idle`. The command
exits 0 without output even when the daemon is unreachable. It gives the whole
IPC exchange one second, including connection and handshake, so a stalled daemon
leaves time for the script's BEL fallback. A timed-out report is never retried.
Activity reports do not write SQLite, except a spec run's `attention` when its
agent starts or stops waiting. Silence does not change activity. `forge-activity.sh` drains
stdin, exits 0 outside Forge, and uses the absolute sibling `forgectl` installed
by the daemon, falling back to `command -v` only when that executable is absent.
`waiting` and `question` also attempt BEL, but activity does not depend on `/dev/tty` being
writable. Input changes both `idle` and `waiting` to `working`, except a `question`: it is
`waiting` until a hook reports otherwise, because the person types the answers to a
multi-question dialog while it stays open.

Claude installs `UserPromptSubmit → working`, `PreToolUse(AskUserQuestion) → question`,
`PostToolUse(AskUserQuestion) → working`, `PermissionRequest` and matching
`Notification → waiting`, and `Stop → idle`.
There is no `SubagentStop` hook: a child's completion must not idle its parent.
There is no unrestricted `PostToolUse` hook. An explicit profile `--settings`
or `--settings=…` suppresses Forge's entire settings injection, including
activity; copy the generated hooks into that settings file if desired.

OpenCode's V2 terminal-local plugin uses typed execution/permission/form
events, reports a form as `question`, filters other session families, and never applies a child's completion
as the root's idle. It keeps one reporting
child and one coalesced pending state; timeout kills the process group and
unload removes subscriptions. An explicit `OPENCODE_CLI_CONFIG_CONTENT`
overlay suppresses injection. Cursor retains an attention-only adapter.

The GUI's activity markers prefer reported state over the output-age heuristic;
idle means a turn boundary, not successful work. The marker is recomputed on
`SessionUpdated`. BEL remains latched until the user types into the terminal,
while `waiting` clears when activity changes.
Forge injects `FORGE_SOCKET` plus any run, task, and attempt ids into the PTY
environment. It does not write `AGENTS.md` or `CLAUDE.md`.
See [orchestration.md](./orchestration.md).

### Real-Claude diagnostic

The ignored CLI scenario runs an authenticated Claude in a scratch Forge
project, logs hook stdin and TTY availability, answers a synthetic question,
and authorizes only `printf ... > probe.txt` in that scratch checkout. It uses
launch-local settings and never changes the daily daemon's profiles. It spends
one real agent turn; run it explicitly with a private diagnostics directory:

```sh
FORGE_ACTIVITY_DIAGNOSTICS=/absolute/private/scratch \
  cargo test -p forge-ctl --test orchestration \
  real_claude_reports_question_permission_and_idle_with_tty_diagnostics \
  -- --exact --ignored --nocapture
```

`hooklog` records the event, `tty` result and `/dev/tty` writable check;
hook stdin is piped, so `not a tty` does not imply `/dev/tty` is unavailable.
`<event>-<pid>.json` retains the bounded input. Question attention comes from
`PreToolUse(AskUserQuestion)` rather than relying on `Notification`. Keep the
payload files private: a hook can contain task text and local paths. On a timeout,
`last-screen.txt` and `last-transcript.txt` preserve bounded terminal evidence.
`trust-select.txt` and `trust-confirm.txt` show which scratch-folder trust choice
the driver saw before sending input.
