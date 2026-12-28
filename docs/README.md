# Forge documentation

Forge (ForgeNode) is a native desktop app for running many terminals and
coding agents across Git repositories and worktrees. These pages describe
**what is implemented**. Working plans and historical notes live in a local
`plan/` directory (gitignored via `.git/info/exclude`); they are not part of
this published tree. [`AGENTS.md`](../AGENTS.md) is the invariant list that
must match the code.

| Page | Read it when you need… |
|------|------------------------|
| [architecture.md](./architecture.md) | the two-process model, the crate map and dependency direction, how slow work stays off the core lock |
| [decisions.md](./decisions.md) | ADR numbers cited in code (`ADR-002` … `ADR-013`, `ADR-020` … `ADR-025`) |
| [domain.md](./domain.md) | the glossary, entities, session state machine and graph rules, wire types |
| [session-context.md](./session-context.md) | cite/handoff/spawn across providers — Forge mediation, GUI, `forgectl` |
| [orchestration.md](./orchestration.md) | runs, tasks, attempts, the board, and the `forgectl` contract |
| [multi-repo.md](./multi-repo.md) | a read-only planner across independent repositories and Raycast dispatch |
| [protocol.md](./protocol.md) | every request/response/event, error codes, the `client` crate |
| [terminal.md](./terminal.md) | PTY → engine → delta pipeline, sequence/resync, backpressure, kill semantics, shell environment |
| [editor.md](./editor.md) | document engine, daemon control wire, cells/DOM surfaces and previews |
| [agents.md](./agents.md) | built-in providers, detection algorithm, launch spec |
| [spec-runs.md](./spec-runs.md) | spec runs: stages, the three gates, checks Forge runs, the validated report, draft-only runs |
| [review.md](./review.md) | Forge Review: a workspace's structured review, its pack, repository rules and presets, the codebase graph, parallel reviewers, sandbox checks and the review chat |
| [actions.md](./actions.md) | project actions: one-click tasks, single instance, ports, readiness, dependencies, `.forge/actions.toml` trust |
| [worktrees.md](./worktrees.md) | project discovery, managed worktree placement/slugs, create/remove safety rules |
| [persistence.md](./persistence.md) | SQLite schema, migration rules, startup reconciliation |
| [ui.md](./ui.md) | the Blood client: module ownership, the window layout, terminal rendering and the keyboard map |
| [theming.md](./theming.md) | palettes, theme roles, fonts |
| [performance.md](./performance.md) | the cost model — what runs per cell, per delta, per frame; the memory, CPU, process and lock rules and the defects behind them |
| [development.md](./development.md) | prerequisites, commands, running the daemon, testing notes |
| [commits.md](./commits.md) | commit subject/body and pull-request title/description |
| [config.example.toml](./config.example.toml) | every `config.toml` key with its default, and which keys a reload cannot change |

## Ten-second mental model

```
forge-blood (GUI) ──UDS + MessagePack──►  forge-daemon  ◄── forgectl
  Blood, macOS                              owns PTYs, the only VT engine,   runs, tasks,
  renders cells from a replica              sessions, git, SQLite            reports
```

- **Terminal-first:** an agent is a CLI (`claude`, `opencode`,
  `cursor-agent`) running in a PTY. Providers are descriptors, not
  integrations.
- **The daemon owns execution:** closing the GUI never kills a session; the
  daemon is a per-user singleton.
- **Worktree = isolated workspace:** the main checkout is just another
  workspace; worktrees Forge creates are `managed_by_app` and the only ones it
  will ever delete. Branches are never deleted.
- **Sessions form a graph** (parent/child, depth ≤ 8) that is logical, not the
  process tree. Cross-provider cite/spawn/send-context is Forge-mediated —
  [session-context.md](./session-context.md).
- **Single source of truth for the grid:** the daemon sends a snapshot on
  attach and damaged-row deltas afterwards; the GUI never emulates.

## Current status

Backend complete and tested (`scripts/dev check` is the gate). The GUI is the
Blood client (`apps/blood`), macOS only: it connects to or starts the daemon,
renders and drives a live PTY, launches the installed agent TUIs and reattaches
after disconnects. Text is edited in `forge-editor`, also Blood (`apps/editor`),
which the daemon runs as a session. Reference smoke tests cover real agents, `vim`, `htop`,
reconnect and the ≤33 ms byte-to-grid budget. There is no Linux GUI; the daemon
and `forgectl` still build there. `forge-daemon dump` is not
wired; `forge-daemon stats` is a live `GetStats` read. See
[`../AGENTS.md`](../AGENTS.md) for the invariants contributors must preserve.
