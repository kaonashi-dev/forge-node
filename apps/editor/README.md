# forge-editor

Forge Node's terminal editor, written in
[Blood](https://github.com/anomalyco/blood). The daemon runs it as an Editor
session and drives it over a private control socket; on its own it edits a
file in any terminal with no daemon, no GUI and no network. The draft, its undo
and its syntax colours live in this process, which is why the daemon never
idle-stops one. [`docs/editor.md`](../../docs/editor.md) describes what it does;
this page is how it is built.

It is outside the Cargo workspace like the Blood client, pinned to the same
toolchain (`toolchain` in `package.blood`), and its gate runs after the client's
in `scripts/dev check` and in CI's Blood job. `scripts/package-macos` and
`scripts/blood-app` ship it beside `forge-daemon`.

## Run it

```bash
scripts/dev editor check                # generated file, type-check and unit tests
scripts/dev editor build [--target T]   # apps/editor/target/forge-editor, or $EDITOR_OUT
scripts/dev editor conformance          # build, then the black-box suite against that binary
apps/editor/target/forge-editor +42 path/to/file.rs
```

`forge-editor --help` prints the command line. It has three modes, all from
`src/main.blood`:

- **standalone** — a path, raw mode, reads and saves the disk itself;
- **cells** — `--control <socket>`: the buffer arrives over the socket, the
  screen is the daemon's PTY, and a save is a request the daemon performs;
- **headless** — `--control <socket> --headless`: no terminal at all; it
  publishes windows of lines (`ViewFrame`) on the socket for the GUI's `dom`
  surface to paint.

`scripts/dev daemon` builds it into `target/debug/forge-editor`, beside the dev
daemon, which is where that daemon finds it when `[editor] executable` is unset
and no `forge-editor` is on the login-shell `PATH`.

## The control wire

The daemon links `crates/editor-control`; this editor has its own codec for the
same bytes in `src/control`. The version and the caps both sides check come
from the crate: `scripts/generate.ts` writes them, with the workspace version,
into `src/version_data.blood`, and `scripts/dev editor check` fails when that
file is stale. A change to the wire edits both sides and regenerates; a
handshake with any other `CONTROL_VERSION` is refused.

## The conformance suite

`crates/editor-conformance` holds black-box tests that speak only the binary's
command line, its terminal and its control socket: `tests/pty.rs` drives a real
PTY standalone and integrated, `tests/headless.rs` runs `--headless` with no
terminal. They are behind the crate's `binary` feature and run against whatever
`$FORGE_EDITOR_BIN` names, so `cargo test --workspace` compiles them and runs
none; `scripts/dev editor conformance` builds the editor and runs them. They are
the proof of what the daemon relies on; the `*_tests.blood` files beside each
module test the parts.

## Layout

Everything under `src/` is one namespace, `editor`.

| Path | Owns |
|------|------|
| `main` | arguments, then the standalone, cells and headless loops |
| `core/` | the document: text, selections, transactions, history, search, the grammars and the syntax scanner, folds, indentation, completion. No I/O |
| `app/` | the editor itself: key table, pointer, viewport, find, requests, damage, ANSI rendering, `ViewFrame` building, the standalone disk adapter, the command line |
| `control/` | the control wire: framing, messages, view frames, MessagePack in and out |
| `host/` | the terminal (raw mode, input decoding), the control socket, the one wait on both |

`version_data` is generated; do not edit it.

## Search

- Regular-expression find runs on Blood's `regex` package: a match is
  leftmost-longest where an alternation could stop early (`a|ab` finds `ab`).
  A pattern over 1 KiB, or one whose program exceeds the package's compile
  budget, is refused before anything is allocated for it.
- A replace-all rewrites every match or, past 200 000 (`MAX_REPLACE_MATCHES`),
  refuses and rewrites none.
