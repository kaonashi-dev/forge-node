# Blood runtime preview

The client and editor ship from `apps/blood` and `apps/editor`. The runtime
and CLI here are candidates to replace `crates/daemon` and `crates/forge-ctl`.
The release ships the Rust binaries until it is switched to these.

```sh
scripts/dev forge check        # generators, blood check, blood test --all-reaching
scripts/dev forge build        # apps/forge/target/{forge-daemon,forgectl}
scripts/dev forge conformance  # build both; run the daemon suite and forgectl mcp_input
scripts/blood-app --blood-daemon  # isolated macOS bundle, ~/.forge-node-blood
```

Use a disposable checkout for manual tests. The preview bundle isolates Forge
state, not edits to open files. For a standalone daemon set both `FORGE_HOME`
and `FORGE_SOCKET` to scratch paths. `scripts/dev daemon` runs the Rust reference.

`workspace.blood` pins the toolchain and grants. `daemon/src` owns the reactor,
jobs and dispatch; `forgectl/src` owns CLI and MCP. `pkg/` contains the two
wire codecs (`proto`, `editor_wire`), terminal, persistence, subprocess, Git,
tree-sitter, language-server, file, provider and review libraries. Change
generated inputs at their source: `Cargo.toml`, `crates/protocol`,
`crates/languages/languages.toml` and `crates/syntax-index/queries`.

## What a passing gate means

The generator checks message and field names, protocol versions and selected
limits, not every field type. The daemon suite runs external scenarios against
the built binary. Internal-only tests can return early. Editor navigation,
graph persistence, review packs and cross-repository signatures run against
the same fixtures as Rust. The CLI and MCP have Blood tests but do not run through the
Rust daemon suite as clients. Run `blood lint` separately in each app; existing
warnings include silent catches and exports reached only by tests.

## Navigation

The editor reads, highlights, selects, edits and saves locally or through the
editor wire. Definition requests run on workers and ask a language server, a
SCIP index, the tree-sitter index, Universal Ctags and a bounded literal search
in that order, stopping at the first authoritative answer. Only a resolved or
parsed single place jumps without a list.

- Language servers are off until `[lsp] enabled = true`. One service thread
  (`pkg/lsp`) runs them: started by a lookup after a version probe, one per
  server and root, at most `max_servers`, stopped when idle, backed off after a
  crash. A place outside the checkout opens read-only under its `~/` path.
- The tree-sitter index (`pkg/syntax`, `[definitions] syntax`) links the
  runtime and grammars `Cargo.lock` pins. `pkg/syntax/scripts/generate.ts`
  copies their C sources from Cargo's registry into the gitignored
  `pkg/syntax/vendor/`, running `cargo fetch` when they are missing, and writes
  the queries from `crates/syntax-index/queries`. A binding in scope at the
  caret is answered from the source file alone.
- `[definitions] scip` reads a prebuilt index; `ctags` runs Universal Ctags.

`forgectl review graph query` indexes on first use. Run `forgectl review graph
rebuild` after edits. Each build replaces the project's rows in the
`codebase_graph` tables in the Rust daemon's format, so a restarted daemon of
either kind answers from them before it rebuilds. The daemon keeps up to three
checkout graphs in memory; rebuilds reuse unchanged symbols. Offline queries
read `.forge/review/graph/cache.bin` only when its commit matches HEAD.
Extraction is lexical (Blood, Rust, JS/TS, Python, Go), which keeps Blood
sources in the graph. The checkout budget is 2,048 files, 512 KiB per source
and 16 MiB overall. Review diagrams use the changed files at the reviewed
revision, not the currently open branch.

## Before switching releases

No runtime behavior is left without a Blood counterpart proved by the shared
daemon suite or by Blood tests; the release still ships the Rust binaries until
it is switched. The [client gaps](../blood/README.md#known-gaps) and [editor conformance
suite](../editor/README.md#the-conformance-suite) are independent of these runtime checks.
