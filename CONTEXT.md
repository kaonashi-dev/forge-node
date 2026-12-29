# Context

Forge Node is a two-process desktop workbench. `forge-daemon` owns PTYs, the
only VT engine, sessions, Git, and SQLite. `forge-blood` (the Blood client in
`apps/blood`, macOS only) is a passive replica of a cell grid. Closing the window
kills nothing. Text is edited in `forge-editor` (Blood, `apps/editor`), a
process the daemon runs as an Editor session and drives over a private control
socket.

## Vocabulary

The glossary lives in [`docs/domain.md`](docs/domain.md): Project group,
Project, Workspace, Session, Terminal, Agent provider, session graph, context
envelope, managed worktree, run, task, attempt, board, controller.
Orchestration: [`docs/orchestration.md`](docs/orchestration.md).

## Map

| Need | Read |
|------|------|
| System map, crate graph, two processes | [`docs/architecture.md`](docs/architecture.md) |
| Invariants agents must preserve | [`AGENTS.md`](AGENTS.md) |
| ADR numbers cited in code (`ADR-002` …) | [`docs/decisions.md`](docs/decisions.md) |
| Cost rungs (per cell / delta / frame / request) | [`docs/performance.md`](docs/performance.md) |
| Workspace review (pack, rules, presets; v2: codebase graph, parallel reviewers, diagrams, knowledge base, cross-repo, sandbox checks, fix loop) | [`docs/review.md`](docs/review.md) |
| Spec runs (stages, gates G1–G3, checks, report) | [`docs/spec-runs.md`](docs/spec-runs.md) |
| Slow work: inline reads, ack-then-event workers, agent sessions | [`docs/architecture.md`](docs/architecture.md#slow-work-reads-workers-and-events) |
| Pull requests: listing, merge, reviews, Show me | [`docs/ui.md`](docs/ui.md), [`docs/worktrees.md`](docs/worktrees.md) |
| Project actions (`.forge/actions.toml`, readiness, ports) | [`docs/actions.md`](docs/actions.md) |
| Runtime configuration and `ReloadConfig` | [`docs/config.example.toml`](docs/config.example.toml) |
| Commands and "where to change X" | [`docs/development.md`](docs/development.md) |
| GUI layout, module ownership, tokens, keymap | [`docs/ui.md`](docs/ui.md) |
| Building and running the Blood client, its layout and known gaps | [`apps/blood/README.md`](apps/blood/README.md) |
| The editor: document model, surfaces, keys, control wire | [`docs/editor.md`](docs/editor.md) |
| Building and testing `forge-editor`, its layout and the conformance suite | [`apps/editor/README.md`](apps/editor/README.md) |
| Blood runtime, CLI and parity limits | [`apps/forge/README.md`](apps/forge/README.md) |
| Blood conventions and review checks | [`/forge-blood`](.agents/skills/forge-blood/SKILL.md) |
| Repeatable architecture/quality review | `/forge-clean-code` (`.agents/skills/forge-clean-code`) |
| Wire protocol | [`docs/protocol.md`](docs/protocol.md) |
| Providers | [`docs/agents.md`](docs/agents.md) |
| Doc index | [`docs/README.md`](docs/README.md) |

## Not sources of truth

- Local `plan/` working notes (gitignored). They can contradict the code.
