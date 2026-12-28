# Spec runs

A spec run takes an idea, an issue or a spec to a reviewed change with a
report per acceptance criterion. It is a daemon object with stages and gates;
the agents are ordinary sessions, and the coder is an attempt in the
orchestration ledger ([orchestration.md](./orchestration.md)).

Source: `crates/domain/src/spec_run/` (prompts, model, pure validation),
`crates/daemon/src/spec_runs.rs` (effects), `crates/forge-ctl/src/spec.rs`
(CLI), and in the GUI `apps/blood/src/spec/launch_form.blood` (the dialog that
starts a run), `spec/page.blood` (a run and its gates, as a centre page) and
`spec/gate.blood` (a gate's decision).

## Stages and gates

| Stage | Who | Ends with |
|---|---|---|
| `drafting` | the drafter, its own Claude session | `spec save --kind spec` (or `--kind exit`) |
| `spec_gate` (G1) | a person | approve, changes (reason), reject (reason) |
| `planning` | the planner | `spec save --kind research`, then `--kind plan` |
| `plan_gate` (G2) | a person | approve with the coder's autonomy, changes, reject |
| `executing` | the coder, a ledger attempt Forge starts | its one `report` |
| `verifying` | Forge | the plan's checks as `Task` sessions |
| `reviewing` | the planner | `spec round` (findings or accept) or `spec report` |
| `result_gate` (G3) | a person | finish, draft PR, another round, discard worktree |

A gate passes only through `SpecGate` (the GUI or `forgectl spec gate`); a
caller that is one of the run's own sessions, or any live agent session, is
refused, and a change request or a rejection without a reason is refused. The reason reaches the agent
verbatim. A rejection also ends a run outside a gate (a lost coder, a
restart), so no run is stuck at a stage nobody can leave. The caller is the
session `forgectl` declares from `FORGE_SESSION_ID`, the ledger's identity model:
it keeps an agent from passing its own gate by accident, not by force. Forge refuses an agent launch by the drafter or the planner before G2:
the coder is started by Forge, as a ledger attempt, when the plan is approved.

When one of the run's agents waits on a person (a question or a permission), the run's
`attention` says which one until the agent moves on; a reason the run raised itself is never
replaced or cleared that way. A gate needs a person without it (`SpecRunView::needs_attention`).

An issue is read with `gh issue view` on a worker thread: `StartSpecRun`
answers at once and the drafter starts when the issue has been read.

The drafter is a writable launch (so it has the forge MCP tools) whose prompt
forbids editing code; a read-only launch would have neither MCP nor shell
access to `spec_save`.

Routes: **short** (at most three criteria) keeps its `forge.spec_plan/v1`
block in the spec and folds G1 and G2 into one gate; **standard** is the table
above; **full** splits the plan into ledger tasks run in order, each with its
own rounds, and the gate runs after the last task.

## What Forge checks

- A spec needs at least one `AC-n`, each with an automatic or manual
  validation, and no repeated id. A spec being saved also needs its
  `forge.spec/v1` block (`domain::spec_run::draft`): `kind` (`bug`, `feature`
  or `change`), all eight readiness categories rated `clear`, `partial` or
  `missing` with none `missing`, and for a bug a `reproduction` naming its
  reachability (`automatic`, `sequence` or `adversarial`). A criterion that
  hedges or lacks SHALL, a reproduction without trigger or command, and a risk
  that names an unknown hypothesis or criterion or is neither covered nor out of
  scope are warnings: the save answers them in `SpecArtifactSaved` and keeps
  them in `spec_warnings`, with the criteria added, removed or changed since the
  previous save in `spec_changes`, for G1. An approved spec is re-read with the
  criteria checks alone, so a run approved before the block existed still reads.
- Saving a spec also checks it against the run's checkout, off every lock: each
  `path:line` under "Code context" (at most 64; a line past a file's first
  8 MiB is reported unread) must name a file inside the checkout, after
  symlinks, with that many lines, and
  each automatic validation's program must be an executable: a path in the
  checkout, an absolute path, or a name on the launch environment's `PATH`
  (shell builtins are skipped). A miss is a warning, like the ones above.
- Forge scores `source.md` and the code context's paths with the review
  hypotheses' signals (`review_hypotheses::suggest`, at most four) and keeps
  them in `suggested_risks`; the drafter's prompt names them at launch. G1 shows
  the kind, the readiness, the declared and suggested risks, the warnings and
  the criteria diff beside the spec. The spec and the plan are pinned by their SHA-256 when
  saved; one edited on disk afterwards stops the run instead of changing what
  Forge checks.
- A plan's `forge.spec_plan/v1` block names, per step, the criteria it serves
  and a check, and under `checks` a criterion's own check in place of the step's;
  every criterion needs a step. One command that proves several criteria
  (`schema::shared_checks`) is a warning the planner gets when it saves and G2
  shows beside the commands (`SpecRunDetail::shared_checks`): those criteria pass
  or fail together, so a test one of them lacks goes unnoticed. The gate is the project action
  marked `gate`, otherwise the plan's proposal; with neither the plan is
  refused. G2 can save an approved proposal as the gate action.
- After each coder report Forge runs the current task's checks (and the gate
  after the last task) in the coder's checkout as `Task` sessions under
  `/bin/sh`, each with a timeout (10 min by default, `timeout_secs` per check),
  its own process group killed on timeout, and only the last 16 KiB of output
  kept in `checks/<AC>-t<task>-r<round>-<n>.log` (`n` numbers the round's
  checks, since two steps may serve one criterion). Exit 127 is
  `not_verified`, not a failure. Each check runs under the sandbox below.
- A round is a new attempt of the same task in the same checkout, with the
  planner's findings; G2 caps rounds at the ledger's attempts per task. A G2
  approval that fails after creating the worktree keeps it on the run, and the
  next approval with a worktree placement starts in it.
- A report's `forge.spec_run/v1` block is refused for a `met` without
  evidence or with any check of this round for it that did not pass, before
  the last task's review on the full route, for a path outside the
  reviewed diff (base commit to now, minus what was already modified when the
  coder started in the person's checkout), an id the approved spec lacks, or a
  criterion left out. The overall state is derived from the criteria. A commit
  that contradicts the delivery chosen at G2 is appended as a deviation.
- A rejection, accepted in any open stage, cancels the coder's ledger tasks
  (killing a live attempt's session) and any running check; a check thread or
  a gate that finishes afterwards leaves the run rejected.
- `artifact_url` is optional and only `https` on `claude.ai` or `claude.site`.
- With delivery `draft_pr`, nothing opens before G3; G3's draft PR goes through
  the background PR agent with the report as the base of the body, and Forge
  appends the report's criteria table when the agent left it out.
- The Forge Review that follows the report runs one reviewer, whatever
  `[review] reviewers` says, and is given the approved spec's "Out of scope"
  as its instructions, so it reads it as acknowledged scope and does not report
  what the spec leaves out as missing.

## The checks' sandbox

On macOS the check's `Task` session runs `/usr/bin/sandbox-exec -f
checks/<stem>.sb /bin/sh checks/<stem>.sh`; the profile is the one sandbox
checks use (`runtime_sandbox::profile`), written next to the script and removed
with it. A check:

- cannot read or write Forge's home or the socket's directory, and cannot
  connect to the socket even with the network on, so it cannot run
  `forgectl spec gate` and pass its own run's gate;
- writes only to the coder's checkout, the run's `checks/` directory, the temp
  directory and `[spec_runs] check_write_paths` (default `~/.cargo`,
  `~/.rustup`, `~/.bun`, `~/.npm`, `~/Library/Caches`; `~` is the user's home, a
  missing path is dropped, and a listed path inside Forge's home stays denied);
- keeps the network, because the person approved these commands at G2. G2's
  "Run checks without network" (`checks_offline`, `forgectl spec gate
  --checks-offline`) turns it off.

Off macOS, or without `/usr/bin/sandbox-exec`, a check runs unsandboxed: its log
says `not sandboxed: <reason>`, its record carries the reason in
`not_sandboxed`, and the planner's review prompt shows it beside the result.

## What the agents are told to use

The drafter, while it investigates, asks the same graph who calls what the change
would touch and reads the knowledge base, both named for its `ToolSurface`; it
weighs the review hypothesis families as risks, each covered by a criterion or
out of scope, and writes "Out of scope" under the heading Forge Review
recognizes as acknowledged scope.

The planner and the coder (and the planner again when it reviews) also get "The smallest
complete change" (`principles::SMALLEST_COMPLETE_CHANGE`); the drafter does not, because a spec
scopes the need and does not choose an implementation. Before new code they take the first rung
that fully works: nothing, what the codebase already has (the current way when it does one job two
ways), the standard library, an installed dependency (adding one is the person's decision), and only
then new code. The change stays small and its reach complete: every caller, test, fixture, config
key, doc and export it breaks. Validation at a trust boundary, error handling that prevents data
loss, security and accessibility are never traded away. Each plan step also names the public
contracts it adds, changes or removes; the first step runs the happy path end to end and a new
dependency or migration is its own step. Research ranks its evidence (`principles::EVIDENCE`): a
test that asserts a behaviour states its intent, and a doc counts only where code or a test
confirms it. The coder's report adds "Not checked": what it did not verify and any limit of what
it built. Each role is told how its own claims are proven (`principles`): the drafter states how
what the change registers composes with its pipeline (registered twice, an earlier stage answering
first, a later one overwriting it) and backs each assumption about behaviour with a probe; the
planner gives each criterion a check only it can fail (`OWN_CHECK`); the coder's red is an
assertion failing against code that exists, never a missing module (`RED_FIRST`); and the review
tries one wrong implementation per negative clause, probes the assumptions and the coder's "Not
checked", and holds new docs to what a criterion or probe backs (`PROVE_IT`). These rules adapt ideas from ponytail (MIT, github.com/dietrichgebert/ponytail) and
Codely's agent-harness (github.com/CodelyTV/agent-harness); they are Forge's own wording and do not
depend on either being installed.

The planner is told how Forge runs a check (`/bin/sh` from the checkout's
root, unattended, sandboxed, timed out, exit 127 not verified) so it writes
checks that can pass there. Each coder round's prompt lists the exact commands
Forge will run after its report (`planned_checks`), and each review prompt
names the check logs by absolute path and carries the shared principles, since
with `session_per_stage` it opens a fresh planner session.

The planner's research step asks the codebase graph who calls each function a
criterion touches and what it calls (MCP `review_graph_query`, CLI `forgectl
--json review graph query --callers <function>`), and records every caller with
file:line. Before it classifies findings, the review step reads the project's
learned rules and false positives (`review_kb_get`, `forgectl --json review kb
show`) and does not raise what they mark as a false positive.

## Forge Review into another round

When the run's Forge Review has completed with findings that are not
dismissed, G3 offers "Send Forge Review's findings to another round": it fills
the round's text with each finding's severity, file:line, title, body and
suggestion (`domain::spec_run::stages::review_round_text`) and picks Another
round. The text stays within the 4 KiB reason cap; findings that do not fit
are left out whole and the text says how many. `forgectl spec gate <run>
--approve --next another-round --from-review` composes the same text from
`GetReview`. The daemon sees an ordinary `AnotherRound`.

## Draft-only runs

Draft Spec (the palette, `forgectl spec draft --doc spec|adr|tech-doc`, MCP
`draft_spec` with `doc`) starts a run whose `draft` names a document: a spec,
an ADR or a technical doc. It is the first half of a spec run and nothing
after it: the drafter writes the document, G1's changes loop revises it, and
approving it moves the run straight to `done`. No planner, coder, worktree or
check starts, and Forge writes nothing into the repository; the document stays
in the run's directory as `spec.md`, pinned by its SHA-256 like any spec, and
as a Claude artifact when the run asks for one. Only the drafter iterates: an
edit on disk stops the run, as it does for a spec.

- A draft-only **spec** is checked as above, except that a short-route spec
  owes no plan block, since no plan follows. "Run this spec" in the finished
  run opens Run Spec with it filled in.
- An **ADR** or a **technical doc** carries a `forge.doc/v1` block
  (`domain::spec_run::doc`, which is the list of record for sections and
  readiness categories). Forge refuses one without its required sections,
  without the block or with a block of another kind, with a readiness
  category left out, unknown or `missing`, with fewer than two options (what
  exists counts as one) or a `chosen` that is not among them. An ADR also
  needs a `status` and an `enforcement`: the command that fails when the
  decision is broken, or `not_enforced` with why no check can hold it. A
  decision with `sets_rule` needs `## Examples`. Warnings: an option set aside
  without why or not discussed under "Options considered", a decision that
  hedges, a doc over 24 KiB, a `path:line` under "Code context" or an
  enforcement program the checkout does not have. G1 shows the kind and
  status, the chosen option, the readiness and the sections the last save
  added, removed or rewrote.
- Its drafter (`compose_doc_drafter_prompt`) gets "The smallest complete
  change", which the spec drafter does not, because an ADR or a design doc
  chooses an implementation: the decision names its rung. It labels each claim
  measured, inferred or guess, compares the options side by side, asks the
  main decision alone before batching the rest, and may end early with
  `needs_details`, `not_actionable`, `too_big` or, for an ADR,
  `not_a_decision`.
- An approved draft is never a change's intent: `approved_for` skips draft-only
  runs, so a Forge Review of the checkout does not judge its diff against a
  spec nobody built.

## Storage and budgets

`spec_runs` (migration 24) keeps one row of metadata per run; `source.md`,
`spec.md`, `research.md`, `plan.md`, `report.md`, the prompts Forge handed over
and the check logs live in `$FORGE_HOME/spec-runs/<id>/`, never in the
repository. Caps: 56 KiB per spec, 60 KiB per plan, 64 KiB per report, 16 KiB
per check log, 4 KiB per gate reason. Runs live behind their own `Mutex` on
`Daemon`; no git, file or session work happens under the core lock, and the
row is written on its own SQLite connection. The GUI reads a run's files with
`GetSpecRun` (ADR-012).
