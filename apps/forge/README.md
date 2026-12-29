# Blood runtime preview

The client and editor ship from `apps/blood` and `apps/editor`. The runtime
and CLI here are candidates to replace `crates/daemon` and `crates/forge-ctl`.
Keep the Rust binaries in the release until the gaps below are covered.

```sh
scripts/dev forge check        # generators, blood check, blood test --all-reaching
scripts/dev forge build        # apps/forge/target/{forge-daemon,forgectl}
scripts/dev forge conformance  # build both; run the daemon suite with --no-syntax
scripts/blood-app --blood-daemon  # isolated macOS bundle, ~/.forge-node-blood
```

Use a disposable checkout for manual tests. The preview bundle isolates Forge
state, not edits to open files. For a standalone daemon set both `FORGE_HOME`
and `FORGE_SOCKET` to scratch paths. `scripts/dev daemon` runs the Rust reference.

`workspace.blood` pins the toolchain and grants. `daemon/src` owns the reactor,
jobs and dispatch; `forgectl/src` owns CLI and MCP. `pkg/` contains the two
wire codecs (`proto`, `editor_wire`), terminal, persistence, subprocess, Git,
file, provider and review libraries. Change generated inputs at their source:
`Cargo.toml`, `crates/protocol` and `crates/languages/languages.toml`.

## What a passing gate means

The generator checks message and field names, protocol versions and selected
limits, not every field type. The daemon suite runs external scenarios against
the built binary. Internal-only tests can return early; syntax cases expect a
refusal or skip. The CLI and MCP have Blood tests but do not run through the
Rust daemon suite as clients. Run `blood lint` separately in each app; existing
warnings include silent catches and exports reached only by tests.

## Before switching releases

| Area | Missing behavior or verification |
|---|---|
| Syntax | Go to definition, the code graph and review diagrams are unavailable. Check `daemon/src/dispatch.blood` and `editor.blood`. |
| PTYs | `agents_prompts.blood` reports submission before the delayed Enter. Verify completion and input ordering on write failure; test restart during removal in `sessions.blood`. |
| Reset and history | `projects.blood` clears persisted state without rebuilding all provider and PR caches. `agents_gate.blood` omits orphan worktree directories from history. |
| Files | `files_ops.blood` rebuilds name listings; `file_watch.blood` needs coverage for attachment failure and queue saturation. |
| Review | Check caller profile inheritance in `review_start.blood`, cancellation across replacement fix loops in `review_jobs.blood`, and malformed answers in `pkg/review/src/output.blood`. |
| CLI | Test bounded draining under sustained events (`client.blood`), oversized or unreadable mutation inputs (`io.blood`) and transport failure exit status (`mcp.blood`). |

The [client gaps](../blood/README.md#known-gaps) and [editor conformance
suite](../editor/README.md#the-conformance-suite) are independent of these runtime checks.
