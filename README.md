<h1 align="center">Forge Node</h1>

<p align="center">
  <b>A native desktop workbench for terminals and AI coding agents.</b><br>
  Run Claude Code, OpenCode and Cursor across Git repositories and isolated
  worktrees — with sessions that outlive the window.
</p>

<p align="center">
  <a href="https://github.com/kaonashi-dev/forge-node/releases/latest"><img alt="Release" src="https://img.shields.io/github/v/release/kaonashi-dev/forge-node?color=2f81f7"></a>
  <img alt="Platform" src="https://img.shields.io/badge/platform-macOS%20arm64-lightgrey">
  <img alt="License" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue">
</p>

<p align="center">
  <b><a href="https://github.com/kaonashi-dev/forge-node/releases/latest/download/ForgeNode-macos-arm64.zip">Download for macOS (Apple Silicon)</a></b>
</p>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#screenshots">Screenshots</a> ·
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#development">Development</a> ·
  <a href="#documentation">Documentation</a>
</p>

> [!NOTE]
> **A personal, experimental project.** Built for the way I work and published
> in case it is useful to someone else — not a product. There is no support and
> no roadmap, the surface moves without deprecation periods, and a release can
> break what the last one did. Read it, fork it, take ideas from it; depend on
> it only with that in mind.

## Features

- **Your agents, their own CLIs.** Launch Claude Code, OpenCode and Cursor CLI
  in real terminals, using their existing authentication and configuration.
  Forge runs their interactive interfaces, not a replacement chat UI.
- **Isolated workspaces.** Give parallel tasks separate Git worktrees and
  branches. Per-project share rules can copy, clone or link files such as `.env`
  and dependencies, or run a setup command in a new worktree.
- **Long-lived terminals.** Close and reopen the window without stopping your
  shells or agents. Split the view to keep two terminals, or a terminal and a
  file, visible together.
- **Code beside the conversation.** Browse files, edit with the integrated
  `forge-editor`, search the workspace, jump to definitions, and preview
  Markdown, SVG and images.
- **Git and pull requests.** Inspect highlighted diffs, compare branches,
  resolve conflicts, draft commits, and open, review or merge GitHub pull
  requests. An agent reviewing someone else's pull request is held to reading
  by its prompt; **Show me** has one draw the change as a single HTML page.
- **Forge Review.** A structured review of a workspace or pull request: a
  per-project codebase graph, parallel reviewers, diagrams, a knowledge base
  and, on macOS, the repository's checks in a sandbox. Findings come with a
  verdict, and a chat beside them answers for the review.
- **Spec runs.** Turn an idea, an issue or a link into a spec, a plan and
  coder rounds behind three gates only a person passes. Forge runs each
  round's checks itself and accepts only what they prove. Draft Spec writes
  only a spec, an ADR or a technical doc, revised until the person approves it.
- **Profiles and usage.** Save launch arguments and separate accounts, choose
  a default agent, and view supported providers' allowance meters and token
  analytics.
- **Sessions that cooperate.** Hand off context, spawn child sessions across
  providers, and coordinate runs and tasks through `forgectl` or its MCP server.

## Screenshots

**Code view** — the workspace file tree, revealed at the open file, beside the
integrated `forge-editor`.

<img width="1680" height="1050" alt="Forge Node Files view with the daemon crate expanded and idle.rs open in the integrated editor" src="docs/screenshots/code-view.png" />

**Agent launcher** — start a terminal, a detected agent CLI, or a saved launch
profile from the New Session palette (<kbd>⇧⌘A</kbd>). Profiles such as
*Opus* and *Sonnet* are launch settings for a provider, not additional
providers.

<img width="1680" height="1050" alt="Claude Code answering in Forge Node with the New Session palette open, listing agents, launch profiles and a terminal" src="docs/screenshots/agent-launcher.png" />

**Agents in parallel** — Claude Code, Cursor CLI and OpenCode working in two
repositories at once, one of them in its own worktree. Each session sits under
the checkout it runs in.

<img width="1680" height="1050" alt="Forge Node session tree with Cursor CLI on techne, OpenCode in a feat/request-timeouts worktree and Claude Code on forge-node, showing OpenCode's finished plan" src="docs/screenshots/agents.png" />

**Agent settings** — choose your default agent, inspect detected CLI versions
and paths, show or hide providers, and manage launch profiles.

<img width="1680" height="1050" alt="Forge Node Agents settings showing the default agent choices, three detected providers and two launch profiles" src="docs/screenshots/agent-settings.png" />


## Install

Published builds target **macOS 15 or newer on Apple Silicon**.

- Have `git` available on `PATH`.
- Install and authenticate the agent CLIs you want to use; they are not bundled.
  Plain shell sessions work without an agent installed.
- For GitHub pull-request features, install the [GitHub CLI](https://cli.github.com/)
  and sign in with `gh auth login`.

Download [the latest macOS ZIP](https://github.com/kaonashi-dev/forge-node/releases/latest/download/ForgeNode-macos-arm64.zip),
then run these commands from the directory containing it:

```sh
unzip ForgeNode-macos-arm64.zip
xattr -dr com.apple.quarantine "Forge Node.app"
mv "Forge Node.app" /Applications/
open "/Applications/Forge Node.app"
```

> [!IMPORTANT]
> Published builds are ad-hoc signed rather than Developer ID–signed. macOS
> may report that the app is "damaged" until the `xattr` command clears its
> quarantine attribute. Only do this for a release you downloaded from this
> repository and trust.

### Updates and other platforms

The app checks `latest-rune.json` shortly after launch and every six hours. Use
**Check for Updates** in the app menu to check manually. The download is
verified with the release's minisign signature before it is installed.
Protocol-compatible updates relaunch the GUI while the daemon, sessions and
scrollback keep running. A protocol-changing release requires a manual install
and a deliberate daemon restart (**Settings → Daemon → Restart the daemon** or
`forge-daemon stop`); restarting the daemon ends its live processes.

The GUI is macOS only and builds for Apple Silicon only, so there are no Intel
macOS or Linux builds. The daemon and `forgectl` still build on Linux, but
there is no Linux GUI. Windows is not a target.

## Quick start

1. Open the command palette with **Cmd+K**, choose **Add Project…**, and select
   a repository. Existing worktrees are discovered alongside the main checkout.
   Plain directories can also be projects, without Git worktree actions.
2. In **Settings → Agents**, check detection and choose a default agent. Use
   **Refresh** after installing a CLI, or configure its executable if needed.
3. Select a workspace, then use the **+** menu to start a terminal or agent.
   **Cmd+Shift+A** launches your default agent, or opens the picker if you chose
   **Ask each time**.
4. For an independent task, create a worktree with **Cmd+Shift+N**. Configure
   **Settings → Shared files** if the project needs untracked files or setup
   commands in new worktrees.
5. Open **Files**, **History**, **Pull Requests**, **Git** or **Processes** in
   the sidebar to move between code, previous agent sessions, pull requests,
   changes and running processes.

### Useful macOS shortcuts

| Action | Shortcut |
| --- | --- |
| Command palette | **Cmd+K** |
| New terminal | **Cmd+T** |
| Default agent / agent picker | **Cmd+Shift+A** |
| New worktree | **Cmd+Shift+N** |
| Find a file | **Cmd+P** |
| Search workspace contents | **Cmd+Shift+F** |
| Split terminal or editor view | **Cmd+D** |
| Settings | **Cmd+,** |

Bindings are customizable in **Settings → Keyboard**. See [UI](docs/ui.md)
for the full layout and platform-specific behavior.

## Supported agents

| Agent | CLI candidates | Separate account directory | Usage in Forge |
| --- | --- | --- | --- |
| Claude Code | `claude` | `CLAUDE_CONFIG_DIR` | Allowance + token analytics |
| OpenCode | `opencode`, `opencode2` | `OPENCODE_CONFIG_DIR` + `XDG_DATA_HOME` | — |
| Cursor CLI | `agent`, `cursor-agent` | Not supported | — |

A **launch profile** saves a provider's executable, account directory and
arguments. Use profiles to run the same provider with different accounts or
models. Cursor profiles can change the executable and arguments, but not the
account directory. Profiles configure existing providers; custom provider
definitions in `config.toml` are not implemented.

Every candidate executable is version-probed before it is offered. Ambiguous
names such as `agent` are checked for the expected provider. Provider details,
resume support, read-only modes and usage sources: [Agent providers](docs/agents.md).

## Configuration and session lifetime

Use Settings for agent profiles, keyboard bindings, shared files and appearance.
Optional daemon settings live in `config.toml`; a missing file uses defaults.
**Settings → Configuration → Reload** (or `forgectl config reload`) applies an
edit to the running daemon and names the few keys that still wait for a
restart. See the annotated [configuration example](docs/config.example.toml)
for paths and options.

**Closing the window is not the same as stopping the daemon.** Live sessions
and bounded in-memory scrollback survive a GUI close or compatible update,
not a daemon restart or reboot. SQLite stores metadata, not terminal output.
By default, session rows are cleared on daemon startup;
`sessions.persist_history = true` retains them as orphaned, restartable history,
not as running processes. Projects and workspaces survive either way.

## How it works

```text
forge-blood (Blood) ───────── Unix socket / MessagePack ── forge-daemon
  window, controls, passive cell grid                       PTYs, VT engine,
                                                           sessions, Git, SQLite
forgectl ──────────────────────────────────► runs, tasks, context, reviews, specs
```

The daemon owns every session process and the only terminal emulator
(`alacritty_terminal`). The GUI renders snapshots and damaged-row deltas; it
does not run a second emulator or access workspace files directly. Git and
file operations go through daemon services. A text file is edited in
`forge-editor` (Blood, [`apps/editor`](apps/editor/README.md)), which the daemon
runs as a session and the GUI paints. `forgectl` is a client of the same
runtime, not a separate job runner.

See [Architecture](docs/architecture.md) for the crate graph and runtime boundaries.

## Development

### Prerequisites

- Rust **1.89.0** for the workspace, pinned in [`rust-toolchain.toml`](rust-toolchain.toml).
- [Blood](https://github.com/anomalyco/blood) for the GUI, `forge-editor` and the runtime preview,
  at the version pinned in [`apps/blood/package.blood`](apps/blood/package.blood)
  (`toolchain`; `apps/editor/package.blood` pins the same one). Its installer
  (`tools/install/install.sh` in that repository) verifies the archive's
  SHA-256 and installs into `~/.blood/bin`, where `scripts/dev` looks for it.
- `git`, `make`, and a C toolchain for bundled SQLite.
- [Bun](https://bun.sh/) **1.4** for the gate: the OpenCode attention plugin is
  TypeScript checked and tested with it, the editor scenarios' fake
  `forge-editor` is a Bun script, `apps/blood/scripts/generate.ts` writes the
  Blood client's theme, glyph, icon and version tables, and
  `apps/editor/scripts/generate.ts` writes the editor's version and control-wire
  constants.
- macOS: Xcode Command Line Tools (`xcode-select --install`). The GUI builds and
  runs only on macOS; on Linux, `scripts/dev check --root-only` covers the daemon
  and `forgectl`.

### Run from source

```sh
git clone https://github.com/kaonashi-dev/forge-node.git
cd forge-node
make build-rust
make run-live          # or: make run for recorded fixture data, no daemon
```

The workspace build is the daemon and `forgectl`. The Blood client and
`forge-editor` build with the Blood toolchain into `apps/blood/target` and
`apps/editor/target` (`make build` builds all three). By default the client
connects to the daily per-user daemon; when none is running it
starts `$FORGE_DAEMON_BIN`, a `forge-daemon` on `PATH` or the installed app's,
never this checkout's build. To isolate development, start `scripts/dev daemon`,
then apply the environment exports it prints in a second terminal before
running `make run-live` there.

### Checks and builds

| Command | Purpose |
| --- | --- |
| `scripts/dev check` | Rust workspace, Bun plugin, all Blood apps and both conformance suites |
| `scripts/dev forge check` / `scripts/dev forge conformance` | Check the Blood runtime and CLI, then build both and exercise the daemon |
| `make check` | Alias for `scripts/dev check` |
| `make check-fast` | The gate without Blood (`scripts/dev check --root-only`) |
| `make check-blood` | Blood client gate only: generated tables, `blood check`, `blood test` |
| `make check-editor` | `forge-editor` gate only: `scripts/dev editor check`, then `scripts/dev editor conformance` (the black-box suite against the built binary) |
| `cargo build --workspace` | Build all root workspace members |
| `make install-local` | macOS release build, install in Applications, and relaunch the GUI |
| `scripts/dev daemon` | Run an isolated development daemon |
| `forge-daemon info` | Print resolved runtime paths and effective configuration |
| `forge-daemon stop` | Stop the daemon that holds the lock by signal (SIGTERM, then SIGKILL after `--grace`, default 10 s); reaches one that speaks another protocol or stopped answering |

CI runs the same gates as one job per phase — `fmt` and the OpenCode plugin on
Ubuntu, workspace clippy, workspace tests, and the Blood client with the editor
on macOS — so they do not queue behind each other. `cargo deny
check` is a separate dependency policy check, not part of those gates.
`forge-daemon dump` remains
an unwired placeholder; `forge-daemon stats` reads a running daemon and does
not start one.

Development paths, SDK selection, exact test commands and singleton behavior:
[Development guide](docs/development.md). Read [AGENTS.md](AGENTS.md) before
contributing, and [Performance](docs/performance.md) before changing terminal,
rendering, locking or subprocess paths.

### Packaging

Packaging runs on macOS and is separate from the development gates and ordinary
PR CI. It needs Blood and Bun for the client and editor, and Rust for the daemon
and `forgectl`. Use `scripts/blood-app --blood-daemon` for the isolated
[all-Blood preview and its known limits](apps/forge/README.md).

```sh
scripts/package-macos --updater --zip   # dist/macos/Forge Node.app + release assets
scripts/blood-app --open                # dist/blood/Forge Node Blood.app, its own data in ~/.forge-node-blood
```

`--universal` is refused: the Blood client builds for arm64 only. Bundles
include the GUI (`forge-blood`, started by the `Forge` launcher),
`forge-daemon`, `forge-editor` and `forgectl` as sibling binaries. Local Developer ID signing and notarization are optional, configured
with `FORGE_CODESIGN_IDENTITY`, `FORGE_ENTITLEMENTS` and `FORGE_NOTARY_PROFILE`.
Updater artifacts also require a minisign key: set `FORGE_UPDATER_KEY_PATH`
or `FORGE_UPDATER_KEY`. Run the packager with `--help` for its requirements.

For a machine without a checkout, `scripts/dist` creates a self-contained
tarball with an embedded installer:

```sh
scripts/dist build                  # dist/release/forge-<ver>-macos-<arch>.tar.gz
scripts/dist ship user@host          # build, copy with scp, print install command
```

`make install-local` leaves the daemon running so active terminals survive;
a protocol-changing build still needs a deliberate daemon restart.

`cargo deny check licenses` must pass locally before anything is distributed
([ADR-002](docs/decisions.md)). Install `cargo-deny` separately; it is not
included in the pinned Rust toolchain.

### Releasing

Set the version in `[workspace.package]` in `Cargo.toml`. Push a matching
`v<version>` tag to trigger the
[release workflow](.github/workflows/release.yml), which validates the tag
against Cargo, runs the gate, builds the macOS bundle and signed updater
artifact, and publishes the release and `latest-rune.json`.

Never delete a tag with a published release: GitHub demotes that release to a
draft, and the updater can fall back to the previous version.

## Documentation

Start with the [documentation index](docs/README.md) or choose a topic:

| Topic | Guide |
| --- | --- |
| Vocabulary and project map | [CONTEXT.md](CONTEXT.md) |
| Architecture and crate layout | [Architecture](docs/architecture.md) |
| Agents, profiles and usage | [Agent providers](docs/agents.md) |
| Forge Review | [Review](docs/review.md) |
| Spec runs | [Spec runs](docs/spec-runs.md) |
| Project actions | [Actions](docs/actions.md) |
| Worktrees and provisioning | [Worktrees](docs/worktrees.md) |
| Editing and previews | [Editor](docs/editor.md) · [`apps/editor`](apps/editor/README.md) |
| Layout and keyboard behavior | [UI](docs/ui.md) |
| Session handoffs and child sessions | [Session context](docs/session-context.md) |
| Runs, tasks and the CLI | [Orchestration](docs/orchestration.md) |
| Wire protocol | [Protocol](docs/protocol.md) |
| Runtime configuration | [Configuration example](docs/config.example.toml) |
| Contributor setup and tests | [Development](docs/development.md) |
| Design decisions and invariants | [Decisions](docs/decisions.md) · [AGENTS.md](AGENTS.md) |

These guides describe implemented behavior. Working plans and historical
checkpoints stay in a local, unpublished `plan/` directory.

## License

MIT OR Apache-2.0.
