# Terminals, PTYs and the authoritative grid

How a session's process becomes cells on screen. Crates involved:
`terminal-core` (engine and PTY), `terminal-input` (pure input mapping),
`daemon` (`terminal.rs`, `registry.rs`, parts of `core.rs`), `client`
(`CellGrid` and input re-exports), `domain::terminal` (wire types), and the
GUI's own replica and key encoding in `apps/blood/src/terminal`.

ADRs: 005 (PTY owned by the daemon),
011 (daemon is the single source of truth for the grid).

## Layers

```
 process  ──►  PTY master  ──►  pty_loop thread  ──►  AlacrittyEngine  ──►  DeltaBuilder
 (shell/agent)  (portable-pty)   (64 KiB reads)       (the ONLY VT engine)    (damaged rows)
                                                                                   │
                                              client registry (bounded queues) ◄───┘
                                                        │
                               ┌────────────────────────┴───────────────┐
                        subscribers                                 non-subscribers
                  TerminalDelta / TerminalResync                 TerminalActivity (≤1/s)
                               │
              client::CellGrid / GUI Grid  ──►  terminal view (renders cells, never emulates)
```

`terminal-core` provides:

- `PtyBackend` / `PtyHandle` — spawn, `reader` (a `PtyReader` with a
  `poll(2)`-backed `read_timeout`), `writer`, `resize`, `child_pid`,
  `process_group`, `foreground_process_group` (`tcgetpgrp`), `try_wait`;
  implemented over `portable-pty`.
  There is deliberately **no** signal method: signals go to the process group
  through `nix` in the daemon (see *Kill semantics* below).
  `test-support::FakePtyBackend` is the deterministic test double.
- `TerminalEngine` trait + `AlacrittyEngine` (`alacritty_terminal` 0.26):
  `feed(bytes)`, damage tracking, `snapshot()`, title/bell, device replies
  that must be written back to the PTY (e.g. cursor-position reports).
- `DeltaBuilder` — turns damage into `TerminalDelta { rows, patches,
  scrollback_len, scrollback_generation, scrolled_lines, cursor, modes }`.
- `terminal-input` compiles the **pure** key/mouse/paste → byte mapping that
  honors `TermModes` (application cursor keys, bracketed paste, SGR mouse…).
  `client` re-exports it for Rust clients without pulling the engine or PTY
  dependencies. The GUI encodes keys itself, in xterm's form, in
  `apps/blood/src/terminal/keys.blood`.

### Cursor navigation in the desktop terminal

A plain left click without dragging moves the shell cursor along its current
logical line, including visible soft-wrapped continuations. Agent sessions also
allow this within their alternate-screen prompt when they have not enabled mouse
reporting. Dragging selects; double/triple clicks select a word/line. Shift-click
remains selection-only.
While dragging, holding the pointer at the top or bottom edge scrolls through
history and extends the selection, even while the pointer stays still. The
selection clears on a terminal/tab change; release or loss of focus stops the
drag. Copy includes selected cached rows outside the viewport, with a 5,000-line
and 8 MiB limit; unavailable history or oversized copies are refused whole.
Alt/Option + Left/Right is sent as an xterm modified cursor key
(`CSI 1;3D` / `CSI 1;3C`), not as `Esc b` / `Esc f`; Option with a character
that is not ASCII types that character. Programs using mouse reporting receive clicks directly;
non-agent alternate-screen programs retain their ordinary input.

File references and URLs in terminal output open with Cmd + click on macOS,
or Ctrl + click elsewhere. Their hover underline and pointer cursor appear only
while that modifier is held. Plain clicks and drags keep the terminal's cursor,
selection and mouse-reporting behavior.

The host translates a click into one bounded batch of horizontal arrow keys,
using the passive grid to count wide glyphs once. It never sends up/down to
reach another output line, since shells and agent TUIs may interpret those as
history or menu navigation. Agent prompts with hard line breaks can only be
navigated within the cursor's current logical line unless their program enables
mouse reporting.
Clicks in scrollback and clicks whose terminal or frame changed are ignored.
The shell still owns the editable buffer, its boundaries and its key bindings;
there is no prompt-boundary metadata or local editor overlay.

### Wire types (`crates/domain/src/terminal.rs`)

Both sides share the cell types so the client never links the engine (ADR-011):

- `TerminalSnapshot { seq, size, visible, scrollback_tail, scrollback_len,
  scrollback_generation, cursor, modes, title }` — sent by `AttachAck` and
  `TerminalResync`. `scrollback_tail` carries the last
  `DEFAULT_SCROLLBACK_TAIL = 200` lines. A changed generation invalidates
  cached history addresses, including when length is saturated.
- `TerminalDelta { seq, rows, patches, scrollback_len, scrollback_generation,
  scrolled_lines, cursor, modes }` — whole damaged rows and/or column patches.
- `Row { cells: Arc<Vec<Cell>>, wrapped }`, `Cell { text, fg, bg, flags }` —
  `text` holds a whole grapheme; the trailing half of a wide character is a
  `WIDE_SPACER` cell. MessagePack cells are a 4-tuple so field names are not
  repeated per cell.

Field-by-field notes are in
[domain.md](./domain.md#terminal-wire-types-terminalrs).

## Spawn

The daemon builds one `SpawnSpec` per session:

- `program`/`args` — `$SHELL` (or `sessions.shell` from config) for shells,
  run with `-l` unless `sessions.login_shell = false`, so the session sources
  the same login profile the user's own terminal does; a task, or a shell
  restored with its `launch_command`, adds `-c <command>`. The
  detected/overridden executable plus `default_args` for agents, and
  `forge-editor --control <socket> … -- <path>` for editor sessions.
- `cwd` — the workspace path.
- `env` — the **complete** environment: the resolved login-shell environment
  (see below) plus `TERM`, `COLORTERM=truecolor`, `FORGE_SESSION_ID=<uuid>`,
  `FORGE_WORKSPACE=<path>` and, when the daemon has a bound socket,
  `FORGE_SOCKET=<daemon socket>`, with the daemon binary's directory prepended to
  `PATH`; an orchestration-owned session also gets `FORGE_RUN_ID`,
  `FORGE_TASK_ID`, `FORGE_ATTEMPT_ID` and `FORGECTL_JSON=1`. The PTY launch
  clears the inherited environment before applying it, so these are the only
  variables the child sees. Agents
  always get `TERM=xterm-256color` (`agents/src/descriptor.rs`); shells, tasks
  and editors get `sessions.term` (default `xterm-ghostty`), resolved once per
  daemon by `daemon/src/terminfo.rs`, so a `ReloadConfig` names it as waiting for
  a restart.

### `TERM` for shell sessions (`daemon/src/terminfo.rs`)

`sessions.term` only reaches the child if its terminfo entry is findable — an
unknown `TERM` leaves ncurses programs with no capabilities at all. Terminals
that ship a non-standard entry usually keep it in their app bundle and export
`TERMINFO` themselves, which a daemon started from the GUI never inherits, so
the lookup searches `sessions.terminfo_dir`, the session's own `TERMINFO`,
`~/.terminfo`, its `TERMINFO_DIRS`, the system databases and the known
app bundles, in that order. An entry found outside what ncurses searches on its
own is exported as `TERMINFO` next to `TERM`; a name found nowhere falls back to
`xterm-256color` with a `DaemonNotice`.

This changes only what sessions *advertise*. The VT engine is still ours, and
`terminal-core`'s key encoding is written against `xterm-256color`, so a name
promising capabilities beyond that is the user's call, not a claim we verify.

Each spawn gets a fresh `TerminalId` and its own process group (`setsid`).

### Login-shell environment (`daemon/src/environment.rs`)

A GUI launched from Finder or a launcher does not inherit an interactive
shell's `PATH`, so the daemon runs once at startup:

```
<shell> -l -i -c 'printf __FORGE_ENV_BEGIN__; env -0; printf __FORGE_ENV_END__'
```

`-i` is what picks up `.zshrc` PATH prepends (native CLIs in `~/.local/bin`).
Login-only (`-l`) sources `.zprofile`, where Homebrew puts itself first, and
would keep detecting a stale cask next to a newer install.

with a 5 s timeout, parses the NUL-separated variables between the sentinels
(multi-line values stay unambiguous) and caches the result as
`ResolvedEnvironment { source: LoginShell }`. On failure it falls back to the
daemon's own environment with a widened `PATH` (`/usr/local/bin`,
`/opt/homebrew/bin`, `/usr/bin`, … plus `~/.local/bin`, `~/.cargo/bin`,
`~/.bun/bin`, `~/.npm-global/bin`), marks `source: ProcessFallback` and emits a
`DaemonNotice`. Agent detection and every spawn use this environment. The
startup capture runs off the core lock (`Daemon::ensure_env`);
`RefreshAgentDetection` captures again, and a failed refresh keeps the previous
login-shell result rather than replacing it with the fallback.

## The PTY loop (`daemon/src/terminal.rs`)

One dedicated OS thread per live PTY:

1. Wait in `poll` for input or the earliest deadline (the next frame, a
   synchronized-output timeout, or a project action's readiness timeout), then
   drain what is already available into one batch of at most 64 KiB
   (`READ_BUF`) or 2 ms (`READ_BATCH_BUDGET`).
2. `pump_terminal_batch` feeds the engine, optionally emits, routes activity,
   and advances the idle clock in one core-lock acquisition. Release the lock
   before writing device replies back to the PTY.
3. Emit to attached subscribers at most every `FRAME = 8 ms` (≤125 deltas/s).
   Reads continue independently of that floor, without a post-read sleep;
   unwatched terminals drain output without constructing deltas.
4. On EOF the loop pumps the final batch, `on_terminal_exited` keeps a last
   snapshot for clients that are behind or still attaching, drops the runtime,
   and `reap_child` collects the status (`waitpid`, bounded; a child still
   alive is reaped on a background thread). The session becomes
   `Exited { code, signal }`. This is the **only** exit path — `KillSession`
   just makes EOF happen.

Title changes (OSC 0/2) become `SessionUpdated` (the `terminal` title); BEL
becomes `TerminalBell`; an OSC 52 store becomes `ClipboardStore` (a clipboard
read is never answered). A bell is a *question*, so `client::Store` records
the mark for every terminal — attached or not — and only
`Store::answer_attention` spends it: an agent that asks while the user is
reading it is still waiting once they look elsewhere, and attaching alone would
have thrown that away. The GUI's **Needs you** list is built from
hook-reported `waiting` activity (`App.waiting` in
`apps/blood/src/shell/sidebar.blood`), which Forge-injected adapters report for
agents that do not; see [agents.md](./agents.md#attention-needs-you).

An OSC string may be terminated by BEL, and agent TUIs animate their terminal
title about once a second while they wait — so the engine must keep consuming that
byte as the OSC terminator rather than dispatching it
(`terminal-core/tests/engine.rs::title_and_bell`), or `needs-you` would latch on
permanently.

## Sequence numbers and resync

Every emitted delta/snapshot carries `seq`; `emit_seq` advances **once per
emitted delta**, not once per engine feed — otherwise clients would see false
gaps. The client rule (`CellGrid::apply_delta` → `DeltaOutcome`; in the GUI,
`Grid.read_delta` → `Applied`):

| Incoming `seq` | Action |
|----------------|--------|
| `≤ last` | discard (duplicate / stale) |
| `== last + 1` | apply rows, cursor, modes, scroll |
| `> last + 1` | gap → re-attach (`AttachTerminal`) and replace the grid |

On attach the daemon answers with a full `TerminalSnapshot` (visible grid +
last 200 scrollback lines + `scrollback_len`); older history is fetched on
demand with `FetchScrollback { from_line, count }` and merged into the
`CellGrid`'s cached extent.

## Backpressure (`daemon/src/registry.rs`)

Each client has a bounded outbound queue (`CLIENT_QUEUE_CAPACITY = 256`). When
a terminal delta finds `DELTA_HIGH_WATER` (64) messages already queued, or
cannot be enqueued at all:

- the client is marked *behind* for that terminal and further deltas for it
  are dropped (not queued);
- once the queue drains to `DELTA_LOW_WATER` (8), the client receives a single
  `TerminalResync` with a fresh snapshot instead of a replayed backlog.

The high-water mark sits well below the capacity because a whole-grid delta
holds ~400 KB of rows: a full queue of them pinned ~100 MB per lagging client,
and terminal output could leave no slot for a response.

The PTY loop never blocks on a slow client and daemon memory stays bounded.
Domain events are best-effort too: a momentarily full queue drops one, and the
client resyncs domain state on reconnect or its next `GetSnapshot`.

## Resize

`AttachTerminal { size }` only sets the PTY size when the attaching client is
the **first subscriber**; attaching to a terminal another client already
watches leaves the size alone, so opening a second window never reflows
someone else's `vim`. `ResizeTerminal` always applies — with several clients
attached, **last writer wins** (MVP). Engine and PTY are resized together under
the lock and the next delta reflects the new grid.

## Kill semantics

```
KillSession  ──►  signal the PROCESS GROUP, never a single pid
  shells:          SIGHUP   ┐
  everything else: SIGTERM  ┘──► after sessions.kill_grace_ms (default 3000),
                                  if the session still owns that group ──► SIGKILL
```

`SendSignal` delivers one signal to the same group with no escalation; with
`foreground: true` it targets the terminal's foreground process group instead
(`tcgetpgrp`), as a typed Ctrl-C would, because a job a shell started runs in
a group of its own.

Signaling the group means a shell's grandchildren (`npm run dev` started from
`claude`, for instance) never outlive the session. The session transitions to
`Exited` when the PTY reports EOF, so the state is always derived from reality.

## Scrollback

Scrollback lives only in daemon memory, bounded by
`terminal.scrollback_lines` (default 10 000, hard max 100 000). It is never
persisted (ADR-009). A daemon restart purges sessions by default; with
`sessions.persist_history = true`, live rows become `Orphaned` with no terminal
history, and `RestartSession` starts a fresh terminal.

## Invariants to preserve

- Exactly one VT engine exists, in the daemon. Never add `terminal-core` or a
  second emulator to `client`/`apps/blood`.
- `emit_seq` increments per emitted delta only.
- The core lock is taken once per processed PTY batch (`pump_terminal_batch`)
  and released before any blocking I/O — device replies, the persisted title
  and PTY input are written after it; lock order is `inner → registry`.
- `SpawnSpec.env` is complete; keep the daemon-injected `TERM`, `COLORTERM`,
  `FORGE_SESSION_ID`, `FORGE_WORKSPACE`, `FORGE_SOCKET` and the daemon-bin
  `PATH` entry when changing spawn construction.

## Tests

- `crates/terminal-core/tests/golden.rs` — insta snapshots of grid state after
  feeding VT sequences (`cargo insta review` to accept).
- `crates/terminal-core/tests/engine.rs`, `pty_smoke.rs` — engine behavior
  and a real PTY round trip.
- `crates/daemon/tests/integration.rs::end_to_end_shell_session` — real
  daemon, real client, real shell: attach → write → observe → kill → close.
