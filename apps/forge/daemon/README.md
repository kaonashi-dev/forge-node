# forge-daemon (Blood)

The Blood port of `crates/daemon`. Same socket, wire, `config.toml`, database and locks; the
syntax features (go to definition, the code graph, review diagrams, `SearchKind::Definition`)
are refused for good (`syntax_refused` in `dispatch.blood`; an editor's `FindDefinition` gets an
empty `Definitions` whose note says so). Build with
`blood build daemon.main -o forge-daemon`; check it against the Rust suite with
`scripts/dev daemon conformance --bin <path> --no-syntax --test <file>`.

## Who owns what

| Thread | Owns | Never does |
|---|---|---|
| reactor (`main`) | `Core`: every map (projects, workspaces, sessions, terminals and their VT engines), the database's main connection, every client socket and its outbox, the timers | block: no subprocess, no PTY spawn or write, no filesystem walk |
| worker pool (`jobs.blood`, 8 threads) | nothing between jobs; each `Job` carries copies of what it needs | touch `Core` |
| PTY reader, one per terminal | its `PtyReader` | feed the engine: it sends raw batches |
| PTY writer, one per terminal | its `PtyWriter` | anything but write the bytes it is handed |
| title writer (`title_writer.blood`, only under `persist_history`) | the database's second connection | anything but `UPDATE` a session's terminal title |
| reaper (`reaper.blood`) | the pids `proc` disowned after `SIGKILL`'s grace | block on one of them: each is polled with `WNOHANG` |

There is no core lock: one thread owns the state, so "one critical section per PTY batch" is
one `Core.pump` call, and "never hold the core lock across anything that blocks" becomes "never
block the reactor". Blood's linear resources (`PtyChild`, `Fd`, `Db`, channels) stay with a single
owner instead of living in a `Shared<Mutex<…>>`.

The reactor waits in one `std.sys.Poll` (kqueue/epoll) on the listener, every client socket,
the signal watcher and a `Waker` that PTY readers and workers ring after sending. Its timeout is
the earliest timer (kill escalation) or terminal wake (frame floor, held synchronized frame); it
never sleeps.

## The terminal path

`reader_main` blocks in `poll` until the PTY has output, drains up to 64 KiB or 2 ms, and sends one
`PtyEvent.Data` on a channel of 64 batches; a full channel blocks the reader, which throttles the
child instead of growing memory. The reactor applies each batch with `Core.pump`: feed, then
`frame_plan` decides whether to emit (attached, damaged, `FRAME_NS` since the last delta) or
when to wake. `emit_seq` advances once per emitted delta. A delta is encoded once and the bytes
are queued per subscriber (`Core.route_delta`): at `DELTA_HIGH_WATER` queued messages a client is
marked behind and skipped, and once its queue drains to `DELTA_LOW_WATER` it gets one
`TerminalResync`. At EOF the reader stops, the reactor publishes the last batch, keeps the final
grid for behind clients and hands the child and both threads to a `Job.Reap`; the session turns
`Exited` when the reap answers.

## A request

`clients.blood` frames each socket (the declared length is checked against `MAX_FRAME_SIZE`
before the payload is kept) and calls `Core.handle`, which calls `Core.dispatch`. A handler
returns an `Answer`:

- `.Now(result)`: answered on the reactor. Only for work that cannot block: map reads and writes,
  SQLite on the main connection (WAL, `synchronous = NORMAL`), signals, a PTY resize.
- `.Later`: the handler queued a `Job` (or parked the request in `Core.env_waiters` until the
  login-shell environment exists). The connection's `in_flight` counts it; at `MAX_IN_FLIGHT` its
  socket stops being read. Whoever finishes calls `core.respond(reply, result, true)`.

## Adding a subsystem

1. A file `src/<subsystem>.blood` in `namespace daemon`, with `Core.<verb>` methods.
2. In `dispatch.blood`, replace the request's fall-through with an arm calling your method.
3. If it blocks: add a `Job` variant carrying owned inputs and a `Reply`, a `Done` variant carrying
   the outcome, an arm in `run_job` (worker side: only shareable services, `std.sys.Env` is the
   startup snapshot) and one in `Core.finish` (reactor side). Add the new variants to `drop_job` /
   `drop_done`. A plain local read can reuse `Done.Answered` the way `files_ops.blood` does.
4. State it owns goes on `Core`, with its removal on the path the close takes.
5. Broadcast with `core.broadcast(event)`; terminal chatter for CLI connections is filtered in
   `cli_skips`.
6. Tests beside it in `<subsystem>_tests.blood`, against real files, sockets and processes.

## Agent sessions

`Core.launch_agent(reply, AgentLaunch { .. })` (`agents.blood`) is the one way to start an agent:
it validates the provider, profile and launch options, builds the complete spawn spec on the
reactor and returns the minted session id; the row appears, and `reply` is answered
`SessionCreated`, when the spawn job comes back. It refuses until `agents_ready` (the
login-shell environment is captured and the first detection pass answered); a request handler
that arrives earlier parks itself with `defer_until_agents_ready`. `agents_intercept` runs before
`dispatch` matches: the `[orchestration] cross_profile` and person-only refusals, the snapshot's
agent fields, and the agent arms of `RestartSession` and `CreateChildSession`.

## Spec runs

`spec_runs.blood` owns the runs (`Core.spec`), their files under `<home>/spec-runs/<id>/` and the
row, written on a connection of its own per change. Gh, git and checkout reads run as `Job.Spec`;
a run's own bounded files are read on the reactor. The checks are `Task` sessions that
`settle_spec_runs` moves along each turn (`spec_checks.blood`). The coder is an ordinary ledger
attempt per round. The result gate can pass the report to the draft pull-request agent.

## Orchestration

`Core.ledger` owns the runs, tasks and attempts. `orchestration.blood` holds mutation receipts
across worktree, Git and launch jobs. `ledger_launch.blood` checks placement and budgets again
at spawn completion. Only reports settle attempts; losing a worker leaves its task for a
controller. `ledger_mail.blood` coalesces subscription notifications and schedules reminders
for hook-confirmed idle. Run `bun apps/forge/daemon/scripts/compare.ts` with the binaries in
`target/forge-tools` to compare isolated Rust and Blood daemons using one `forgectl`.

## Forge Review

`review_start.blood` admits or joins a run after the worker resolves its base and configuration.
`review_jobs.blood` moves the run between the reactor and workers for the diff, pack, sandbox,
answer reads, validation and cleanup. `review_wait.blood` launches reviewers and follows their
sessions on reactor events and deadlines. `review_fix.blood` uses the same path for re-reviews.
Spec reports wait for admission so the report links to the review as soon as it is acknowledged.

## Not in this build yet

Every `Request` without an arm answers `Internal: "<Variant> is not available in this build
yet"`. External-agent discovery sees no orphaned managed worktrees.
