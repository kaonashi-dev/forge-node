# Development

## Prerequisites

- macOS for the whole tree. The daemon and `forgectl` also build on Linux
  (they use Unix sockets, PTYs and signals); the GUI is macOS only, and
  `forge-editor` is built and gated on macOS. Windows is not supported.
- Rust: the root workspace is pinned to 1.89.0 in `rust-toolchain.toml`.
- Blood for the GUI, editor and runtime preview: match `toolchain` in
  `apps/{blood,editor}/package.blood` and `apps/forge/workspace.blood`.
  Install it with the installer in [anomalyco/blood](https://github.com/anomalyco/blood)
  (`tools/install/install.sh --version <toolchain>`, which checks the archive's
  SHA-256) into `~/.blood/bin`; `scripts/dev` puts that directory on `PATH`.
- `git`, a C toolchain (bundled SQLite compiles from source), and Bun **1.4**.
  The gate runs the OpenCode attention plugin's strict `tsc` check and tests,
  the editor scenarios' fake `forge-editor` is a Bun script, and
  `apps/blood/scripts/generate.ts` and `apps/editor/scripts/generate.ts` write
  the Blood client's and the editor's generated tables.
- A linker-compatible macOS SDK: `scripts/macos-sdk` picks one this `ld` can
  parse (the highest `xcrun` SDK can name an architecture the installed linker
  does not know). `scripts/dev` exports it; bare `cargo` on macOS needs
  `SDKROOT="$(scripts/macos-sdk)"`.
- No database service. There is no JavaScript runtime other than Bun.

## Gate

```sh
scripts/dev check          # Rust, Bun plugin, all Blood roots and conformance suites
./init.sh                  # toolchain check, then the same gate
./init.sh --fast           # toolchain check only
```

`scripts/dev check --root-only` skips all Blood roots.
`scripts/dev blood check` is that client's gate alone: `bun scripts/generate.ts
--check` (the generated tables match `apps/blood/assets/*.json` and the
workspace version), then `blood check` and `blood test`. `scripts/dev editor
check` is the same for `apps/editor`, whose generated file carries the workspace
version and the `editor-control` constants, and `scripts/dev editor
conformance` builds the editor and runs `crates/editor-conformance` against it.
`scripts/dev forge check` and `scripts/dev forge conformance` cover the
[runtime preview](../apps/forge/README.md). CI runs the Blood gates on macOS.
`cargo deny check`
is a separate policy check, not part of the gate; `cargo-deny` is not installed
by the pinned toolchain.

Common focused commands:

```sh
cargo test -p daemon --test integration end_to_end_shell_session -- --exact
cargo test -p terminal-core --test golden plain_text -- --exact
cargo test -p client --lib ipc::tests::connect_request_and_event_round_trip -- --exact
scripts/dev blood check
scripts/dev editor check
scripts/dev editor conformance
```

Golden snapshots live in `crates/terminal-core/tests/snapshots/`; accepting a
new one needs `cargo-insta` installed separately.

## Running

```sh
scripts/dev daemon                 # isolated daemon in the foreground
FORGE_DEV_DIR=<dir> scripts/dev daemon info  # that runtime's paths (without it: a new scratch dir)
scripts/dev blood fixture          # Blood client on recorded fixture data, no daemon
scripts/dev blood run              # connect to FORGE_SOCKET or the daily socket
scripts/dev blood run --help       # every flag (--fixture/--headless-render/--act/--bench)
```

`scripts/dev daemon` isolates itself: a fresh `$FORGE_DEV_DIR` gets
`FORGE_SOCKET` and `FORGE_HOME`, so it never contends with the daily daemon or
wipes its tabs, and its worktrees stay under `$FORGE_DEV_DIR/worktrees`. A
second daemon against the **same** lock exits successfully, so exit code 0 does
not prove a new daemon started. To inspect the daily daemon, run
`forge-daemon info` without those variables.

`scripts/dev blood build [--release]` writes `apps/blood/target/forge-blood`
and copies the fonts and file-type icons beside it, where the client reads
them; `BLOOD_OUT` names another output path. When no daemon answers, the client
starts `$FORGE_DAEMON_BIN`, a `forge-daemon` beside it, one on `PATH` or the
installed app's, never this checkout's build; `--no-daemon` only connects.

### Editor

```sh
scripts/dev editor build [--target T]           # apps/editor/target/forge-editor, or $EDITOR_OUT
apps/editor/target/forge-editor +42 src/lib.rs  # standalone: no daemon, no GUI
```

The daemon spawns `forge-editor` for an Editor session: `[editor] executable`
when set, else the one on the login-shell `PATH`, else the one beside
`forge-daemon`. `scripts/dev daemon` builds it into `target/debug`, beside the
dev daemon. To run this checkout's editor under another daemon, name it; the
handshake refuses an editor whose `CONTROL_VERSION` is not the daemon's:

```toml
[editor]
executable = "/path/to/forge-node/apps/editor/target/forge-editor"
```

## Tests

- `crates/daemon/tests/integration.rs` starts its own daemon with an in-memory
  DB and a temporary socket. It needs writable `/tmp`, a real shell/PTY and
  real `git`; do not start a developer daemon for it.
- `git-service` integration tests return early when `git` is absent, so a green
  package test does not prove Git integration ran. Daemon E2E tests fail
  instead.
- Workspace tests are not fully hermetic: shell-environment coverage invokes
  the user's login shell, and daemon startup may run `--version` for installed
  agent CLIs.
- Ignored smoke tests exercise the real local agents (claude, opencode,
  cursor), `vim`/`htop` and latency. They are macOS reference checks.
- The Blood client's tests are `*_tests.blood` files beside the modules they
  test, run by `blood test`. A headless picture is
  `--headless-render out.png --frames N`, with `--act "<area> <words>"` to take
  steps first; `apps/blood/README.md` lists the options and `--bench` kinds.
- `forge-editor`'s unit tests are `*_tests.blood` beside its modules. What the
  daemon relies on — the PTY handshake, bracketed paste, the control socket,
  headless frames — is the black-box suite in `crates/editor-conformance`,
  which runs only with `--features binary` and `FORGE_EDITOR_BIN` set (as
  `scripts/dev editor conformance` does); `cargo test --workspace` compiles it
  and runs none of it. `crates/daemon/tests/scenario_editor.rs` covers the
  daemon's half against a Bun stand-in, `crates/daemon/tests/fake_editor.ts`.
- The daemon's own tests double as its conformance suite. With
  `--features conformance` and `FORGE_DAEMON_BIN` set (`scripts/dev daemon
  conformance [--bin PATH]`), `crates/daemon/tests` spawn that binary with
  `FORGE_SOCKET`, `FORGE_HOME`, `HOME` and a `config.toml` written from the
  test's `Config` instead of starting a daemon in process. A test that reaches
  into the daemon core prints `conformance-skip[internal]` and returns, and one
  that needs a daemon process of its own, such as a `git` on its `PATH`
  (`Harness::daemon_path`), prints `conformance-skip[in-process]` in process;
  `--no-syntax` (`FORGE_DAEMON_NO_SYNTAX=1`) makes the syntax tests expect a
  refusal (`conformance-refusal[syntax]`) or skip (`conformance-skip[syntax]`).
  `scripts/dev forge conformance` exercises definitions, the graph cache,
  review packs and cross-repository signatures without `--no-syntax`, then
  runs `cargo test -p forge-ctl --test mcp_input` against its `forgectl` through
  `FORGECTL_BIN`.
  The feature, not the variable, switches the mode, because the GUI exports
  `FORGE_DAEMON_BIN` into the sessions it starts.

## Bundles

- `scripts/blood-app [--open]` builds `dist/blood/Forge Node Blood.app` and
  `ForgeNodeBlood-<version>.zip`: this checkout's client, daemon, editor and
  forgectl, unsigned, with its own data directory (`~/.forge-node-blood`,
  `FORGE_BLOOD_HOME` overrides). It never shares the everyday daemon's database.
- `scripts/package-macos` builds the release `dist/macos/Forge Node.app`
  (`forge-blood` behind the `Forge` launcher, beside `forge-daemon`,
  `forge-editor` and `forgectl`; minimum macOS 15.0; `--zip`, `--updater`;
  `--universal` is refused because Blood builds arm64 only), signs and
  notarizes when `FORGE_CODESIGN_IDENTITY` / `FORGE_NOTARY_PROFILE` are set, and
  emits the minisign-signed updater tarball. There is no Linux package.
- `scripts/dist` adds cross-machine transfer (`build`, `ship`, `install`,
  `local`). It is a manual helper; release CI invokes `scripts/package-macos`
  directly.
- `scripts/release-manifest` writes `latest-rune.json`, the updater feed. The
  name is kept on purpose: installs of either client follow the one feed.
- Release secrets: `FORGE_UPDATER_KEY` is the updater's password-free minisign
  secret key; the release workflow checks it against the `UPDATER_PUBKEY` constant in
  `apps/blood/src` (the updater in `apps/blood`) before packaging, so the two
  change together.
  `FORGE_CODESIGN_IDENTITY` and `FORGE_NOTARY_PROFILE` are optional; without
  them the bundle is ad-hoc signed and not notarized. Locally, `package-macos`
  reads a password-free key from `FORGE_UPDATER_KEY` or `FORGE_UPDATER_KEY_PATH`
  (default `$XDG_CONFIG_HOME/forge-node/updater.key`).

## Where to change what

| Need | Where |
|------|-------|
| Domain types, IDs, session state machine | `crates/domain` → [domain.md](./domain.md) |
| Wire requests/events/framing | `crates/protocol` → [protocol.md](./protocol.md) |
| PTY/engine/delta pipeline | `crates/daemon/src/terminal.rs`, `crates/terminal-core` → [terminal.md](./terminal.md) |
| Client replica and command methods | `crates/client` |
| Agent providers, detection, launch | `crates/agents` → [agents.md](./agents.md) |
| Git operations and diffs | `crates/git-service` |
| Pull requests: listing, merge, review recipes | `crates/daemon/src/{pull_requests,pr_agent}.rs`, `crates/git-service/src/github.rs`, `crates/domain/src/pr_merge.rs`, `apps/blood/src/work/{pull_merge,merge_message,review_prompt}.blood` |
| `config.toml` keys, defaults and reload | `crates/daemon/src/config.rs` (`RESTART_KEYS`), [config.example.toml](./config.example.toml) |
| File reads/writes/search, definitions | `crates/fs-service` → [editor.md](./editor.md) |
| Editor: document model, keys, rendering, its side of the control wire | `apps/editor/src` → [editor.md](./editor.md), [`apps/editor/README.md`](../apps/editor/README.md) |
| Daemon–editor control wire (the daemon's side), editor conformance tests | `crates/editor-control`, `crates/editor-conformance`, `crates/daemon/src/{editor,editor_wire}.rs` |
| SQLite schema and migrations | `crates/persistence` → [persistence.md](./persistence.md) |
| GUI shell, views, keymap, theme | `apps/blood/src`, `apps/blood/assets` → [ui.md](./ui.md), [theming.md](./theming.md), [`apps/blood/README.md`](../apps/blood/README.md) |
| Release packaging and updater | `scripts/package-macos`, `scripts/blood-app`, `scripts/release-manifest`, the updater in `apps/blood` |
| Forge Review engine and worker | `crates/review`, `crates/review-hypotheses`, `crates/daemon/src/review.rs` → [review.md](./review.md) |
| Codebase graph, diagrams, knowledge base, sandbox checks | `crates/{codebase-graph,diagram-gen,knowledge-base,runtime-sandbox}`, `crates/daemon/src/{graph,kb,sandbox,fix_loop}.rs` → [review.md](./review.md) |
| Spec runs | `crates/domain/src/spec_run/`, `crates/daemon/src/spec_runs.rs`, `crates/forge-ctl/src/spec.rs` → [spec-runs.md](./spec-runs.md) |
| Cost rules | [performance.md](./performance.md) |

## macOS capture and diagnostics

`apps/blood/target/forge-blood --headless-render out.png --frames 1000000
--settle 1500` draws the window into a PNG instead of a window, after the
daemon's answers have had 1.5 s to arrive; `--act "<area> <words>"` (repeatable)
takes a step first, such as `--act "show git"`, and `--light`, `--width` and
`--height` set the look and size. Use an isolated `scripts/dev daemon` for live
checks; never the user's daily daemon or `/Applications`.
