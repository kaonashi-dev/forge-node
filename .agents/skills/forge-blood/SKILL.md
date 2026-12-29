---
name: forge-blood
description: >
  Write or review Forge Node's Blood client, editor, daemon, CLI and packages.
  Use for .blood changes, Blood diagnostics or manifests, Rust-to-Blood parity
  reviews, wire changes and packaging the macOS binaries.
---

# Blood in Forge Node

Read `AGENTS.md` and the relevant app's README. Match the toolchain in
`package.blood` or `workspace.blood`. For 0.0.23 use the upstream
[skill](https://github.com/anomalyco/blood/blob/v0.0.23/skills/blood/SKILL.md),
[style](https://github.com/anomalyco/blood/blob/v0.0.23/docs/style.md) and
[traps](https://github.com/anomalyco/blood/blob/v0.0.23/skills/blood/references/traps.md).
On a pin change consult that tag, not upstream main. Verify shipped spellings
with `~/.blood/bin/blood guide std` or `blood map --sig <file>` in the app;
upstream rules marked *target* describe future APIs.

## Write and review

- Use `priv` internally, `pub` deliberately, `UpperCamel` types and variants,
  `snake_case` functions and fields. Prefer an enum over adjacent mode flags
  and `Option` over sentinel values. Match closed variants explicitly.
- Parameters borrow by default. Use `mut` to modify and `move` to consume;
  check dot-call receiver ownership before cloning. Prefer views, small
  `@derive(Copy)` values (≤64 bytes) and reusable buffers on hot paths.
- Treat wire lengths, file offsets and cursor positions as untrusted. Check
  arithmetic and budgets before allocation. `v[i]` traps; use `get_view` or
  handle `get` failure. `str` offsets are bytes: check UTF-8 boundaries.
- Keep transforms pure. Declare `needs` at effect boundaries, `provide` at
  entry or tests, and grant only required capabilities and FFI symbols.
  Use `fails` and `?`; name expected failures in `catch`. Use `??` only if
  the fallback is valid. Never map a failed write to success or retry it blind.
- Use `defer`/`errdefer` for scoped cleanup. Trace resource ownership through
  launch failure, timeout, cancellation and normal completion, including
  child reaping, sockets and any in-flight flags. Read `docs/performance.md`
  before changing process, reactor, terminal or rendering paths.
- Default to no comments. Keep `///` for contracts missing from the signature
  and short `//` for a trap or constraint. Remove narration and migration
  history nearby. Keep safety, license, generation and tooling directives.

## Verify the path that ships

Trace input → dispatch → result/event → visible effect. Compare removals with
the previous implementation and its tests. Record missing, refused, skipped
and unverified behavior separately. A matching enum or a tested helper does
not establish that the binary invokes it.

| Owner | Checks from repository root |
|---|---|
| `apps/blood`: passive grid, queued requests, reply identity, no I/O in `update`/`draw` | `scripts/dev blood check`, `scripts/dev blood build --release` |
| `apps/editor`: pure `src/core`, control codec | `scripts/dev editor check`, `scripts/dev editor conformance` |
| `apps/forge`: daemon, forgectl and `pkg/*` | `scripts/dev forge check`, `scripts/dev forge conformance`; exercise CLI behavior separately |

Write sentence-named `*_tests.blood` cases with one assertion per fact.
Run `blood lint` in each affected root and compare diagnostics with the base;
investigate unwired exports and silent catches before style advice. Don't
suppress existing warnings to get a green run. Tests only cover reachable
code, so build changed entry points. Run `scripts/dev check` for integration.

For IPC compare `crates/protocol`, `apps/forge/pkg/proto` and the GUI's
`src/wire`; for editor messages compare `crates/editor-control`,
`apps/forge/pkg/editor_wire` and `apps/editor/src/control`. Regenerate via the
build scripts; never edit generated tables. Exercise both peers, not just a
codec round trip. Use scratch `FORGE_HOME` **and** `FORGE_SOCKET` for tests.
