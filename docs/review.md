# Forge Review

A structured review of one workspace's changes, or of a GitHub pull request's
head. It is not the agent-recipe pull-request review
(the GUI's [`review_prompt.blood`](../apps/blood/src/work/review_prompt.blood)): it runs in the checkout the
user is working in, sends a bounded pack to a **read-only** agent session, and
validates the answer against the diff before anything is shown.

Three pieces own it, in that order:

- `crates/review` is the pure engine — pack, rules, presets, answer parsing,
  validation and scoring. It touches no disk, process or clock.
- `crates/daemon/src/review.rs` runs one worker thread per run:
  `diff → pack → model → validate`. Git, the pack, the transcript and SQLite all
  happen outside the core lock.
- `apps/blood/src/review/` is the GUI's Review view; `forgectl review` is the
  same requests from a shell.

## Before the first review

Inside a Forge session, `forgectl review start --wait` uses that checkout and
the configured reviewer without prompting. Add `--pr 123` to review a PR.
The CLI prints Markdown for a completed review and `review show`; `--json`
keeps the machine-readable report. The `review_start` (with `wait`) and
`review_show` tools return Markdown as text and the records as structured
content. Reviewer answers still carry anchors and evidence for validation.

In Projects, expand **Reviews** under a checkout. Use ⌘-click or **Select all**
and **Close** to hide finished reviews without deleting history. A confirmed
merge also hides its finished review. Refreshing a project checks its 50 most
recently updated merged PRs; absence from the open list proves nothing.

In the default parallel review, a changed persistence contract reserves a
remaining specialist slot for `MigrationGap` before model routing. Explicit
hypotheses and the configured reviewer budget take precedence. `DeadCode`
checks redundant paths and reports optional simplifications separately from bugs.

Choose **Set up context** (also under Customize). A separate interactive
agent session reads the project and asks about invariants, incidents and
services. This is a writable session instructed to ask before saving. Refresh
Review to inspect or edit the brief. `forgectl review kb edit context.md`
edits the project-wide SQLite brief directly (`--stdin` to replace it). It is
limited to 8 KiB, separate from `.forge/review/context.md`, and included as
data on every tier. Use one `Service: billing` line per registered project to
look up signatures with the graph and `cross_repo_enabled` on standard/deep
reviews (up to 16 names including repository configuration).

**Spec or ticket**, CLI `review start --reference` and MCP `review_start.reference`
select one intent source. Use a checkout-relative Markdown file (64 KiB max),
`#123` or a GitHub issue URL on an allowed host. Unreadable selections fail
the review. Other HTTPS URLs and ticket keys like `PAY-412` are marked unread.
The selection comes first within the intent budget and follows fix loops.

## A run

1. Resolve the base: the request's `base`, else the repository's default
   branch, diffed from the merge base with the current `HEAD`. Without one, the
   run reviews the uncommitted changes only and says so in its coverage notes.
2. Build the pack (below) for the resolved tier.
3. Launch the reviewer — an ordinary `SessionKind::Agent` with
   `read_only: true`, titled **Forge Review** (several reviewers launch one per
   hypothesis, below) — with the pack path, then wait
   for its hook to report `Idle` (or its session to exit). A reviewer that
   reports `Idle` or `Waiting` without a parseable answer fails the run after a
   2-second grace, so one stuck on a permission prompt does not hold a slot. A
   run whose reviewer never answers fails at `[review] timeout_secs` (at most
   24 h). However the run ends, its reviewer session is stopped and closed.
   The pack lives in `<forge home>/review-packs/<run>` and reaches the
   reviewer as `--add-dir`; a provider that asks to trust a directory it
   has not seen asks once for that root, and the root itself survives the
   startup sweep (only its contents go) so that answer keeps covering every
   later pack. Settings › Agents › Forge Review packs offers
   `TrustReviewPacks`, which opens the reviewer per account in that root so
   the person answers the provider's own question there; Forge never writes
   the provider's configuration.
4. Parse the last assistant message for the `forge.review/v1` JSON object, then
   validate it. The full diff, the pack and the reviewer's transcript are never
   stored; a finding keeps only its capped evidence and suggestion.

A workspace has one run in flight. A start with the same head, base, provider,
model, effort, tier, preset and instructions answers with that run's id unless
it was cancelled; any other start cancels it and begins anew. `[review]
max_parallel_reviews` (2) review workers may be alive daemon-wide, a superseded one included until it notices its
cancel: past that, a start that would not join a running run is `Conflict`, even
one that would supersede. A cancel that lands while the answer is validated
still wins, and no findings are saved for it. After every run the workspace is
pruned: anything older than 90 days, and anything past the newest 20. A run
whose reviewer session row still exists is kept, because that row is what makes
a restart read-only; a finished run closed its reviewer, so only a run the
daemon died under keeps one.

Validation is what makes a finding a finding:

- a category outside `logic`, `security`, `performance`, `style` and `docs`
  is rewritten to `logic` before anything else reads it;
- a `rule_id` is kept only when it names an in-scope rule whose `scope`
  matches the finding's own path, and then caps the finding's severity;
  otherwise it is cleared. A `style` finding without a rule is a `Nit`, and a
  finding in a disabled category without a rule is dropped;
- its path must be in the diff, without `..` and not absolute, and its
  `evidence` must occur in the file. The comparison runs over non-blank lines on
  both sides with whitespace collapsed, and reads the first 40 evidence lines.
  A finding that fails either check is dropped and counted as
  `Coverage::unverified`, with the note "N finding(s) could not be verified".
  A line anchor is snapped to the nearest occurrence within ±3 lines and kept
  only inside a new-side hunk; otherwise the finding becomes general;
- a finding on an excluded file (below) is kept as general with an empty
  evidence: the file never reached the pack, and its text may hold secrets;
- a finding of a `forge.review/v2` answer with no `reachability`, or one whose
  `trigger` is empty, is dropped and counted as `Coverage::without_reachability`,
  with the note "N finding(s) without reachability were dropped". A v1 answer
  may leave it out;
- `confidence` below the configured `min_confidence` is dropped. Overlapping
  findings dedupe, and so does a general finding with the fingerprint of one
  already kept; the more severe one stays. The project's feedback suppressions
  drop what they match (below), and only then `max_findings` trims the tail;
- title, body, evidence, suggestion and the summary are redacted like the
  pack before they are stored or fingerprinted;
- the answer is rejected when `(invalid anchors + unverified) × 2` exceeds
  `anchor attempts + unverified`, where an attempt is a verified finding that
  named a line. General findings neither help nor hurt: the model reviewed
  something other than this change.

The prompt asks each finding for a declarative, present-tense `title` (never
"might", "could" or "consider"), a `body` that is the mechanism in two to four
sentences (what the code does, the consequence, when), a `reachability` — `kind`
`automatic` (a normal operation reaches it), `sequence` (a plausible sequence of
events) or `adversarial` (input the repository or a caller controls), and a
one-sentence `trigger` — a `suggestion` that is the fix in the imperative, and
a `category`. `reachability` may also arrive as one string, `"automatic: …"`;
an unknown kind reads as none. `Coverage::proposed` counts what the reviewers
proposed before validation.

The summary may carry one mermaid diagram; a suggested fix is capped text, never
a patch Forge applies. The suggestion may be shaped like a diff; it is still only text. A run that outlives the daemon is metadata: with
`sessions.persist_history`, its reviewer session comes back `Orphaned` and
startup still knows it is read-only, from the run's `session_id`.

## Pull requests

`ReviewTarget::PullRequest { number, base }` reviews a pull request from the
project's existing checkout; nothing moves its `HEAD` or working tree, and no
scratch worktree is made. The worker fetches from the remote whose URL names the
pull request's repository (from the pull-request cache), else from the remote
the listing reads (`origin`, or the only one), in one `run_git_network` fetch:
`refs/pull/<n>/head` into `refs/forge/review/<n>/<run>/head` and `base` (the
cached pull request's base, else the remote's `HEAD`) into
`refs/forge/review/<n>/<run>/base`, with an empty `--refmap` so the remote's
own refspec updates no remote-tracking ref. When git fails there and the
remote's host is `github.com` or a configured enterprise host, the same fetch is
tried once more from `https://<host>/<owner>/<repo>.git` with `gh auth
git-credential` as the only credential helper: the daemon's `ssh` runs in batch
mode and cannot ask for a passphrase, and `gh` is already signed in. The empty
`credential.helper=` before it keeps a system helper such as `osxkeychain` from
storing `gh`'s token. A timeout is not retried. The failure names both attempts
in git's own words, without the refspecs. Each run has its own refs, and they
are deleted when it ends. It diffs their merge base to that head. The pack says the working directory is not the
head and that head files read with `git show <head>:<path>`; validation reads
them from the object store the same way, capped like a working-tree read. The
checkout's own `AGENTS.md` and `.forge/review/` are the instructions: the
user's, not the pull request's.

A pull-request run has its own in-flight slot, `<workspace>#pr<n>`, so it
neither joins nor supersedes the workspace's review; its join key leaves out
the head, which is unknown until the fetch. `base` is checked with
`check-ref-format --branch` before anything runs. A pull-request run is never
stale, and Send and Fix are off for it.

The pull request's description, as the pull-request cache holds it (matched by
the remote that hosts it, else listed for the project; the review never asks
the network for it), may declare an **acknowledged scope**: every section whose
heading names a non-goal, and every bullet that does with what is nested under
it (`non-goal`, `out of scope`, `deliberate non-goals`, `no hacemos`, `fuera de
alcance`, any case), at most 2 KiB cut on a line. Without one, or for a
workspace review, the review's instructions are read the same way. It enters
the pack as a redacted `<scope-N>` block on every tier, the prompt tells the
reviewers not to report the absence of a feature it lists, and the run keeps it in
`Coverage::acknowledged_scope` with a note naming its source. The pull request's
author writes it, so it never excuses a defect: a bug, a security issue or anything
P0 or P1 is reported whatever it says.

## Lineage

A completed run is compared with the newest completed run before it of the same
workspace and preset, and of the same branch (for a workspace run, the branch at
the run's start) or the same pull request. Each finding is stored `new` or
`persisting` by fingerprint; `GetReview` computes `resolved` — the previous
run's findings this one no longer reports — and names `previous`. A fingerprint
the reviewer reported but validation left out (suppressed, below the floor, past
`max_findings`) is kept in `Coverage::withheld`, so it is not counted as
resolved. A finding dropped as unverified is not withheld: repeated with
evidence the file no longer holds, a fixed finding shows as resolved. Nothing is
copied between runs.

## Feedback and suppression

`SetFindingFeedback` stores usefulness (👍 or 👎) in `review_feedback`.
`SetFindingDecision` stores **Fix**, **Accept risk** or **False positive** in
`review_decisions`. Both are keyed by run and finding and survive pruning the
run. Clearing one leaves the other alone. Old dismissals migrate to false
positives without a reason, preserving their timestamp and counted flag.
Only false positives leave the standing findings used for scoring, verdict,
auto-approval and fixes. Accepted risks and planned fixes still count.

Suppressions are never stored; `review::suppressions` derives them from the
project's newest 10 000 reactions and newest 10 000 false positives each time:

- a rule with 3 counted false positives in the last 30 days and no 👍 for it in that window;
- `style` with 5 counted false positives in 30 days and no 👍;
- any false positive's fingerprint, only at the recorded severity.

P0 and `security` findings are never suppressed. What was suppressed is a
coverage note. `GetReviewConfig` lists the active suppressions;
`ClearReviewSuppression` lifts one: a fingerprint's false positives are deleted, so
the finding comes back, and each run that held one is rescored and broadcast
as `ReviewUpdated`. Undoing a rule or `style` stops counting its false positives
but keeps the individual decisions.

## Send and Fix

**Fix** (one workspace finding) and **Send all** (every standing finding)
queue a `SendSessionPrompt` with `when: Queue` for the checkout's live,
foreground agent that was active last, never a reviewer. A prompt holds whole
findings within 8 KiB and says how many were left out. **Fix with a new agent**
launches a writable agent, chosen like *Resolve with AI*, with the same prompt.

## Inline findings

`GetReviewDiff` answers with exactly the range a run reviewed — merge base to
head for a pull request; for a workspace, its merge base to `tree_oid`, the
working tree written as a tree object through a throwaway index when it was
reviewed (a patch dropped for size, and a binary, are left out of it) — as a
local read that never touches the network. The tree is unreachable, so a
`git gc` past `gc.pruneExpire` can remove it; the read then says so. The Review mode's
**Diff** tab draws it with each standing, anchored finding under its new-side
line; the Changes view puts the same notes on the live working tree while the
workspace's latest run is a completed, fresh workspace review. Annotations are
rebuilt when the report or the shown files change, never per frame.

## The pack

The prompt points at a temporary `pack.md`, under `<forge home>/review-packs/<run>/`
(directories `0700`, the file `0600`, never beside a configurable worktrees
root). It is removed when the run ends, and the whole `review-packs` directory
at daemon startup. The answer is read from the reviewer's transcript. The pack
carries `<project_context-N>`, the in-scope `<rules-N>`, `<intent-N>`,
`<commits-N>` and redacted `<diff-N>` blocks, where `N` is a random nonce per
run, and the prompt names the same tags. Inside data, any opening or closing tag
of a block, in any case or spacing, has its `<` escaped, and a `path` attribute
escapes `&`, quotes, angle brackets and control characters. Commit subjects are
redacted and neutralised like the diff.

| Tier | Files | Diff bytes | `<graph>` | `<kb>` | `<cross-repo>` | `<runtime>` |
|------|-------|-----------|-----------|--------|----------------|-------------|
| `quick` | 40 | 512 KiB | 32 KiB | — | — | — |
| `standard` | 60 | 1 MiB | 64 KiB | 32 KiB | 16 KiB | — |
| `deep` | 100 | 2 MiB | 128 KiB | 32 KiB | 16 KiB | 32 KiB |

`auto`, the default tier, is chosen once the diff is known: over 1 MiB of patch
or 50 files is `deep`; over 256 KiB, or a changed path naming `auth`,
`security`, `crypto`, `secret`, `token`, `password`, `permission`, `perf`,
`bench` or `cache`, is `standard`; anything else is `quick`. A run's tier, then its
preset's, then `default_tier` win over `auto`, and the run stores the concrete
tier. `base`, `plus` and `apex`, the names the tiers had before, are still read
everywhere a tier is: a stored run, `default_tier`, a preset and `--tier`. `<scope-N>` (above) rides on every tier. Each other block after the diff needs its own switch as well as its tier, is
escaped and redacted like the diff, and loses whole sections past its budget
with a coverage note. With none of them, the pack and the prompt are v1's.

Lockfiles and snapshots, `.env*`, `*.pem`/`*.key`, `.npmrc`, `.pypirc`,
`.netrc`, `*.tfvars`, `*.p12`/`*.pfx`, generated and `dist/` paths, binaries and
files already over the diff budget are left out. File names and `[ignore]
paths` match in any case. What was left out is recorded in `Coverage`, not
silently dropped, and the tier note counts only the files its cap cut.
Token-shaped secrets (AWS, GitHub, Anthropic and OpenAI `sk-`, Slack, GitLab,
Google API and npm tokens, JWTs, PEM private keys, the password in
`scheme://user:pass@`, and quoted `secret`/`token`/`password` values) are
replaced with `«redacted»` before a line reaches the pack.

### Intent

`<intent-N>` is what the change says it is for, built by `review::intent::build_with_spec`.
Its sources are what a person stated or approved. A working-tree review of the checkout a spec
run's coder works in (`spec_runs::approved_for`: the newest run past its spec gate, not rejected)
reads that run's approved spec first: its Acceptance criteria, Boundaries, Unchanged behaviour and
Assumptions (`review::intent::spec_sections`), so an accepted trade-off is judged against the spec
rather than reported as a defect; its `## Out of scope` becomes the acknowledged scope when neither
the pull request nor the instructions give one, and the risk families it covers with criteria are
reviewed before what the diff's words suggest. The other sources are a pull request's title and
description from the pull-request cache, and the messages of the reviewed
range's non-merge commits, bodies included (`git_service::commit_messages`, the
newest `MAX_MESSAGE_COMMITS` with each body cut at `MAX_MESSAGE_BODY_BYTES`, and
older ones reported rather than read; a newest body past the output budget keeps
its commit, clipped). A pull-request review reads the reviewed pull request; a
working-tree review reads the one open pull request the cached listing shows for
the checkout's branch in the same project, if exactly one does, without asking
the network. Never an agent's transcript or the prompts it was sent, so the
review stays independent of the session it judges. An orchestration task's
description is not a source.

Issues and tickets the description or commits point at come in through
`<linked-N>` (every tier, 24 KiB). `review::references` finds `#123` and issue
URLs (closing keywords such as `Fixes` first, at most 5) and other links and
ticket keys such as `PAY-412`, a Jira, Linear or Claude artifact URL (at most
10; images and look-alikes such as `UTF-8` or `ADR-012` are skipped). The worker
reads each issue with `gh issue view` in the checkout, cut at 4 KiB, but only
for `#N` or a host Forge may log into (`github.com` and `[github]
enterprise_hosts`); any other issue URL joins the links. The links are listed
unread, and the prompt lets a reviewer read one with its own tools (an MCP
server, say) as data, never writing to it. An issue that cannot be read and the
references past the caps are coverage notes. Trailers
(`Co-authored-by:`, `Signed-off-by:` and the like, any case),
`fixup!`/`squash!`/`amend!` commits and repeated messages are dropped; every
source, subjects included, is bounded before it is cleaned. The block is
redacted and escaped like the diff and cut on a line at
`review::MAX_INTENT_BYTES`; `Coverage::intent` names its sources and whether
anything was cut. With nothing stated the block says only that no intent was
available, and the coverage notes say why: no base branch, commit messages that
could not be read, or a `no stated intent` note when every source was empty or
dropped.

The prompt validates before it hunts (`review::role_prompt`, step 3): the
reviewer lists the behaviours the intent claims, traces each through every layer
it crosses, and reports one that is missing, partial or different as a `logic`
finding, P1 unless minor. Later commit messages and the pull request's
description supersede earlier commits, so a withdrawn or replaced behaviour is
not a gap; an intent that names no concrete behaviour ("wip", "fix") is treated
as none. A gap is anchored on a changed line where the claimed behaviour enters
the change (the new field, flag, handler or call), with `evidence` from that
line and the untouched layer named in `body`, because validation drops a
finding off the diff; a claim with no changed line to anchor on goes in the
summary instead. Verification keeps a claimed behaviour even when its defect
predates the change: a fix that does not fix is a finding. Only then does the
reviewer hunt defects the change introduces in the code it touches, and its
summary opens by judging the implementation against the intent. With `logic`
disabled, the reviewer lists the claims without tracing or judging them, and
reports a gap only in an enabled category or against a rule.

In a parallel run, `IntentGap` takes the first reviewer when there is a stated
intent and `logic` is enabled (`review_hypotheses::audits_intent`); it audits
the claims, skips the hunt, and is the only reviewer whose summary judges the
intent. Every other reviewer reads the intent only to find the code paths that
carry it; a specialist reports a missing behaviour only when its own hypothesis
is why, and opens its summary with that hypothesis' result. Without an
`IntentGap` reviewer, the `Correctness` reviewer (below) validates the intent
the way a single reviewer does.

## Repository files (`.forge/review/`)

The files are read from the workspace root, each inside the checkout and each
within its own byte cap. A bad file is a coverage note, never a refusal: the
review still runs with the layers it could read.

A workspace review whose change edits `.forge/review/` (tracked, staged,
unstaged or a new untracked file, against the review's base:
`git_service::changed_paths`) reads these files from that base commit instead,
from the object store (`git_service::tree_entries` and `read_blobs`), with a
coverage note naming what changed. A change never configures its own review: an
agent cannot widen `[ignore] paths`, turn a category off or soften `prompt.md`
for the run that judges it. A base without the directory gives the defaults, and
a base that cannot be read falls back to the checkout with a note.
`GetReviewConfig` still answers from the working tree, which is what a person
edits; commit a configuration change for a review to use it. The checkout's
`.claude/skills/` and `CLAUDE.md` are the provider's to load, not Forge's, so a
change to them is not covered.

| Path | Cap | Purpose |
|------|-----|---------|
| `config.toml` | 64 KiB | the keys below |
| `prompt.md` | 16 KiB | added to every review's instructions |
| `context.md` | context budget | project background, like `prompt.md` but data rather than instructions |
| `rules/*.md` | 100 files | the project's rules |
| `presets/*.toml` | 50 files | presets that replace or extend the built-ins |
| `reviewers/*.md` | 16 files | the repository's own reviewers for a parallel run (below) |

`config.toml` (all keys optional):

```toml
language = "en"
default_preset = "standard"     # standard | deep | security | custom | a repository preset
default_tier = "auto"           # auto | quick | standard | deep
strictness = "normal"           # relajado | normal | estricto
max_findings = 40               # 1..=200
min_confidence = 0.5            # 0.0..=1.0
skills = ["acme:review-standards"] # loaded by name; see Skills below
[context]
project_docs = true             # AGENTS.md and CLAUDE.md, before `include`
include = ["docs/domain.md"]
max_bytes = 65536               # 1..=256 KiB, every context file together
[categories]
logic = true
security = true
performance = true
style = true                    # nits: smells, unidiomatic code, syntax that could be simpler
docs = false
[ignore]
paths = ["vendor/**", "*.generated.ts"]
[graph]
enabled = true                  # the codebase graph and its <graph> block
cross_repo = false              # needs [review] cross_repo_enabled too
repos = ["billing", "../shared"] # registered Forge projects: a name, or a path to a project's root
[kb]
enabled = true                  # the knowledge base in standard and deep packs
[review.auto_approve]
enabled = false
risk_ceiling = "low"            # low (nits only) | medium (P2) | high (P1) | critical (anything but P0)
min_score = 5
require_clean_diff = true       # no file left out by a tier cap
```

A rule is Markdown with frontmatter (the id must be kebab-case; `scope` is a
JSON list of globs):

```markdown
---
id: no-unbounded-read
title: Reads are clamped before allocating
severity: P1
category: security
scope: ["crates/**/*.rs"]
enabled: true
---
Any byte count that arrives from a file must be clamped before the allocation.
```

A preset is a partial override; a file whose id matches a built-in replaces it
in place, and an unknown rule id is ignored with a note:

```toml
name = "Review the change"
detail = "Correctness, missing tests, and anything that would block a merge."
tier = "quick"
rules = ["*"]                   # or the ids it applies
instructions = "Read the caller before judging the change."
skills = ["acme:payments-review"] # added to the config's
[categories]
style = false
```

The built-ins are `standard`, `deep` (the deep tier), `security` (security only) and
`custom`, which needs instructions from the run or from a repository preset
that redefines it.

### Instruction layers

`[review] instructions`, `prompt.md`, the preset's `instructions` and the run's
own reach every reviewer, in that order, under `## Additional instructions`
(`review::role_prompt`). The section opens by saying what they may change: what
to look for and how to judge it. They never lift step 2 (read-only) or change
the answer step 6 asks for, because a layer that asked for a Markdown report or
a test run would leave Forge with no review to validate. The steps themselves
are fixed in `crates/review`; what a team adds is always one of these layers, a
rule, a skill or a repository reviewer.

### Skills

A review can name agent skills, such as an organisation's review standards
shipped as a Claude Code plugin. `[review] skills` (the daemon's, for every
repository), `skills` in `config.toml` and a preset's `skills` add to each other
in that order, each name once, at most `review::MAX_SKILLS` (8); what the cap
leaves out is a note. A name is ASCII letters, digits, `-`, `_`, `.` and `:`
(`acme:review-standards`), checked by `review::valid_skill_name`.

Forge never reads a skill: the reviewer loads it by name. Step 1 of every
reviewer's prompt names them and the way the provider loads one, from its
descriptor's `StructuredReviewStyle::skill_tool` (`the Skill tool` for Claude
Code), and says that steps 2 and 6 win over a skill that asks for an edit, a
command or another answer. A provider that declares no `skill_tool` gets none,
with a note naming what was left out. The reviewer runs as the user's own
account in the checkout, so it finds the skills that account and project have
installed; one it does not have is not an error Forge can see in advance.
What it can see afterwards is the transcript: once a reviewer answers,
`agents::history::loaded_skills` reads its `Skill` tool calls, and each named
skill it did not load is a coverage note (`review skills: the Payments reviewer
did not load acme:review-standards`); a plugin's skill loaded by its bare name
counts. The run notes the skills it named (`review skills: …`), and
`GetReviewConfig` lists the configured ones.

### Repository reviewers

`.forge/review/reviewers/*.md` adds hypotheses to the parallel swarm, hunted like
the built-in ones (`review::Specialist`, parsed by `review::parse_specialists`):

```markdown
---
name: Payments
signals: ["refund", "charge"]
keywords: ["billing"]
always: false
enabled: true
---
Look for a charge that can be applied twice: a retried request, a replayed
webhook, an idempotency key checked after the write.
```

`name` is letters and digits, starting with a letter, and not a built-in
hypothesis' name. `signals` are identifier words of the diff that choose the
reviewer, scored like a built-in's; `keywords` are words of a path or patch
that put a file in its slice (none: every file). `always: true` gives it a
reviewer on every run, right after `Correctness`. The body (at most 4 096 bytes) is the reviewer's instruction, under `## Your
hypothesis: <name>` and followed by a line saying the repository defines it and
it never lifts step 2 or changes step 6. At most 32 `signals` and 32 `keywords`.
A finding's `hypothesis` is the reviewer's name: `domain::Hypothesis::Repository`
serializes as the name, and a stored name no build knows reads back as one.
`--hypothesis Payments` asks for it by name; a name no file defines is
`InvalidRequest` that lists the repository's reviewers.

## Forge Review v2

Everything below runs locally and posts nothing anywhere. The report is
structured (findings, diagrams, `auto_approvable`, sandbox results) so a
publisher can be added later; none exists.

### Codebase graph

`crates/codebase-graph` holds a project's graph: `File`, `Function`, `Class`,
`Variable` (module-level constants and statics) and `ExternalCall` (one node per
name nothing in the project defines), joined by `Defines` (file → top-level
item), `Declares` (class → member), `Uses` (function → a same-file variable it
names), `Calls`, `Imports` (file → file whose stem the import's last segment, or
the one before it, names) and `Inherits`. A call resolves in its own file, then
in the files that file imports, then to a project-wide unique name. The symbols
come from `syntax-index`'s tags queries (rust, typescript, tsx, javascript,
python, go); a call inside a Rust macro's arguments is a token tree to
tree-sitter and is not seen. One graph per project, shared by its worktrees,
stored in `codebase_graph_nodes` / `codebase_graph_edges` and mirrored in
`<checkout>/.forge/review/graph/cache.bin` (MessagePack, `0600`) beside a
`.gitignore` of `*`, so the checkout stays clean.

Before a review packs, the worker brings the graph up to date: a first build
lists `git ls-files --cached --others --exclude-standard` minus the pack's
exclusions and `[ignore] paths`, and parses at most 20 000 files and 64 MiB
(the rest is `skipped` in the stats, never silently dropped). Later builds
re-parse only `git diff --name-only <graph oid> HEAD`, `git status` and what was
dirty last time (kept in `codebase_graph_dirty`, so a restart does not forget
it), and an edge from an untouched file into a re-parsed one follows its target
by kind and name, as does an untouched file's external call once a re-parsed
file defines that name; only what changed is written back. Names, paths and signatures are redacted before
they are stored. One build per project at a time, and `.forge/review/graph/index.lock`
(`flock`) serializes daemons on one checkout. Every component of that directory
must be a real directory and `cache.bin` is renamed from a freshly created temp
file, so a symlink committed there is never written through; when it cannot be
written, the build still stands (SQLite is the graph) and says so in
`GraphStats.notes`. A query on a project with no graph answers
`GraphIndexing` and builds it on its own thread. Nothing of this holds the core lock.

A pull request's graph is the project's with the changed files indexed from the
fetched head in memory, read by `git_service::read_blobs`
(one `cat-file --batch-check`, then `--batch` per 4 MiB, never a process per
file), so its hunks meet the head's functions; neither the checkout nor the
stored graph changes. The same batched read serves validation and the diagrams.

`<graph-N>` lists, for each function a new-side hunk touches, up to 5 callers,
3 callers in test files (`domain::review::is_test_path`), 5 callees and 3
similar functions (functions whose sets of project-defined callees have a
Jaccard index of at least 0.5; an external call such as `clone` is shared by
too much to count), one `path:line kind name` line each, and `(5 of 37)` when a
cap hides the rest. Each is asked of that function's node, not of its name, so
one `new` does not list the callers of every other `new`. The prompt names it
and `forgectl review graph query`, which does ask by name.

### Parallel reviewers and `forge.review/v2`

With `[review] adaptive_swarm = true`, quick packs without truncation keep
the generalist, intent audit and risk-driven specialists but omit reviewers
that only fill unused slots. Explicit counts and named hypotheses win. An
optional `specialist_model` applies to narrow roles on the configured provider
when no explicit model is requested. Coverage names the overrides.

`verify_findings = true` spends the remaining review budget on a fresh
read-only session for validated P0/P1 findings. A matching fingerprint, title
and line with evidence and reachability is independently confirmed in coverage.
This is model corroboration, not runtime reproduction. Incomplete verification
or an uncovered hypothesis prevents auto-approval. Failed verification never
removes a blocker. Both switches default off.

`[review] reviewers` (3, clamped to 1..=8) agents review each run, each an
ordinary read-only `SessionKind::Agent` titled `Forge Review · <Hypothesis>`
with its own `--session-id`, all launched together and each given the full
`timeout_secs`. A run's `reviewers.count` or `reviewers.hypotheses` override it; a count of 1
with no hypotheses is the single v1 reviewer, prompt and answer unchanged.
Without `reviewers.hypotheses`, the worker builds a local ranking once the diff is
known (`review_hypotheses::select`): each hypothesis with signals scores one per
added line, of the first 2 000 of the files in the pack, that names one of its
signal words, and two per changed path that does. Signals are whole identifier
words, split on punctuation, `_` and a lower-to-upper case step, so `block`
never counts as `lock` and `pendingReads` counts as `pending` (`cancel`, `abort`,
`retry`, `Drop`, `flag`, `AtomicBool` point at `LifecycleCancelRetry`; `cache`,
`persist`, `restart`, `migration`, `incremental` at `MemoryDiskDrift`;
`reconnect`, `pending`, `generation`, `limit`, `cap` at `TransitionCleanup`;
`symlink`, `canonicalize`, `toml`, `gitattributes` at `UntrustedRepoInput`; `lock`,
`Mutex`, `thread`, `spawn` at `RaceCondition`; `auth`, `token`, `permission` at
`AuthBypass`; `migration`, `schema`, `alter` at `MigrationGap`; `amount`,
`balance`, `currency`, `ledger`, `payment`, `refund`, `idempotency` at `MoneyFlow`; a repository
reviewer's own `signals`). The first reviewers are `IntentGap` (only with a
stated intent and `logic` enabled), `Correctness` (always), then the repository
reviewers marked `always`, then the risk families the approved spec covers with criteria
(`approved spec risk`). Those scoring at least 2, with at least two distinct
signal words for a built-in (one word repeated, `create` ×30 in a CRUD change,
says what the code is about, not that the hypothesis applies; a repository
reviewer's own signals need only one), take the next ones, highest first, a tie going to a repository reviewer (in file order) and then to the
order below; the rest come from that order: `IntentGap`, `Correctness`,
`BrokenContract`, `CrossLayerMismatch`, `MissingTest`,
`ErrorSwallow`, `MissingValidation`, `LifecycleCancelRetry`, `TransitionCleanup`,
`MemoryDiskDrift`, then `ResourceLeak`, `DefaultMismatch`, `ConfigDrift`,
`InconsistentPattern`, `DeadCode`, `NPlusOneQuery`, and last the narrow classes
`RaceCondition`, `UntrustedRepoInput`, `MigrationGap`, `RetryNesting`,
`AuthBypass`, `MoneyFlow`, `PerformanceRegression`, `TransactionAtomicity`,
`Idempotency`, `SensitiveDataExposure`, `BackwardCompatibility`, `BlockingIO`,
`UnboundedGrowth`, `StateMachineViolation`, `TestQuality`, `DataIsolation`,
`TimeAndDate` and `ObservabilityGap`. `MoneyFlow` hunts
money handled as something else: floats, rounding, mixed currencies, splits that
do not sum, a debit and its credit outside one transaction, a payment a retry or
a duplicated webhook runs twice, refunds past the capture, payment states out of
order, stale exchange rates, period cut-offs in the wrong time zone, and card or
account numbers in logs. A repository reviewer is never
in that order: `always`, its signals, the router or a request bring it in. Requested hypotheses are taken
as given, so a run that names its hypotheses has no generalist unless it names
`Correctness`. The run records each choice and its reason (`requested`,
`stated intent`, `generalist`, `repository`, `approved spec risk`, `default order`, or `diff: cancel ×3, drop ×1`) in
`Coverage::hypotheses`, so the report can say what was explored and what found
nothing. The pack is written once; each agent also reads
`slice-<Hypothesis>.md` beside it, naming the files whose path or patch matches
its keywords (every file when none does) and its instruction.

#### Routing the open slots

`[review.router] enabled = true` adds one non-interactive CLI call only when
an automatic parallel run has included files and seats left after intent,
correctness, `always` and approved risks. It runs outside the checkout. The
router receives the candidates, redacted intent (PR title, description, commits
and spec when available), a changed-function sample and excerpts of both sides
of the diff (up to 64 included files sharing 20 KiB of patch text). It can
rank built-ins or repository specialists, even without signal matches. No
reviewer session is spent on routing. `router:` reasons appear in coverage.
Validated file IDs go first in the slice, keeping the keyword matches too.
Unfilled seats retain the local ranking. Unknown or duplicate specialists,
invalid IDs, bad responses, timeouts and unavailable models fall back to that
ranking with a coverage note. Adaptive trimming runs after routing.

See [config.example.toml](config.example.toml) for named Opus, DeepSeek and GPT
variants. Set `variant` to a table name or omit it to use a table named after
the review provider. Otherwise the default is Haiku on Claude and the recent
model on OpenCode, low effort, up to 10 seconds (at most half the remaining
review budget). An OpenCode `provider/model#variant` keeps its suffix; an empty
effort adds none. A variant never changes provider or account. A mismatched
variant, profile with custom arguments, existing OpenCode inline config or
unsupported provider uses local selection. Disable routing to compare the same
`forgectl review bench` corpus and reviewer count without the extra call.

`Correctness` is the swarm's generalist: the single reviewer's hunt over every
enabled category, so a defect no specialist is named for still has a reviewer,
and the owner of the rules. It reports what it finds even when a specialist's
hypothesis covers it. With it in the swarm, a specialist reports only what fits
its hypothesis; without it, a specialist also reports a rule it sees broken.

Each agent's answer is validated on its own, with the v1 rejection rule: a
rejected, silent or timed-out agent is a `hypothesis_uncovered` coverage note,
and an agent with nothing a `hypothesis discarded` note. The union is
deduplicated by fingerprint, and by overlap the way one answer is (same path and
category on overlapping lines), so the generalist and a specialist quoting
different lines of one defect leave one finding (the more severe wins, then the
one with a rule),
`max_findings` applies once, and each kept finding carries its `hypothesis`. A
run fails only when every agent failed. Cancel stops every agent.
`[review] max_parallel_reviews` (2) bounds the review workers alive daemon-wide, a
superseded one included. The run's `session_id` names the first agent and
`agent_sessions` every one, so after a restart each agent is still read-only.

`parse_output` accepts `forge.review/v1` and `forge.review/v2`. v2 adds
`findings[].hypothesis` (the agent's own is kept), `findings[].kb_ref`,
the required `findings[].reachability`,
`patterns` (at most 10, 200 bytes each) and `coverage_notes`; `pr_confidence`
and `diagrams` are accepted and ignored — the reviewers' prompts ask for neither. A run
records `reviewers` and `schema_version`.

### Diagrams

`crates/diagram-gen` draws at most two diagrams per run from the reviewed diff
and the graph, deterministically and without a model, preferring sequence, ER,
class, then flow: a **sequence** when a changed function calls, or is called
from, a function in another file (participants are files, messages the calls);
an **ER** for `.sql`, `.prisma` or migration paths (`CREATE TABLE` / `model`
blocks, columns as fields, `REFERENCES` and `<table>_id` as relations) or a
changed struct named `*Row|Record|Model|Entity|Table|Schema`; a **class**
diagram for a changed type with `Inherits` edges; a **flow** for a changed
function with more than three branch tokens (`if`, `elif`, `case`, a Rust
`=>`, `?`). A docs-only or whitespace-only diff draws nothing, a tests-only diff
at most one flow, and a file without a parser only a flow from its hunk.

The format is Forge's own (`domain::Diagram`):

```json
{"kind": "sequence", "title": "Calls across modules",
 "nodes": [{"id": "main.rs", "label": "main.rs"}, {"id": "lib.rs", "label": "lib.rs"}],
 "edges": [{"from": "main.rs", "to": "lib.rs", "label": "total"}]}
```

A sequence's nodes are its participants in order and its edges its messages in
order; an entity's label is its name, then one field per line.
`Diagram::to_mermaid` exports it. `GetReviewDiagram { review_id, kind }`
draws one kind again for exactly the range the run reviewed, from the current
graph, and stores nothing. A v1 summary's mermaid stays in the summary.

### Score and auto-approve

The score and verdict are v1's. `auto_approvable` is true only with
`[review.auto_approve] enabled`, a score at or above `min_score`, no P0, no P1
while a finding could not be verified, no file left out by a tier cap when
`require_clean_diff`, and the most severe finding within `risk_ceiling`.
Marking or clearing a false positive recomputes it. Forge never acts on it.

### Nits

`Nit` is the severity below P2: a code smell, a language feature used against
its idiom, or syntax that could be simpler with the same behaviour. The reviewer
looks for them only after its hunt for defects, only on changed lines, and only
while `style` is enabled and `strictness` is not `relajado`. A swarm's
hypothesis and IntentGap reviewers never report them. A nit never counts toward
the score, the verdict or `risk_ceiling`. **Fix with a new agent** and the fix
loop leave nits out; sending one finding to an agent still sends a nit. Turn
`style` off to stop them.

### Knowledge base

One per project, in SQLite (`kb_entries`). Besides the optional brief:
`architecture.md` (modules to depth two with file counts, languages and
module imports), regenerated by the daemon after each graph build that moved
`git_oid`; `patterns.json`, a completed run's `patterns` when its score is at
least 4, deduplicated and kept 90 days; and `learned-rules.md` and
`false-positives.json`, derived at read time from the project's suppressions,
its false positives and its 👎 rows, each finding once. A person may write `architecture.md` and `patterns.json` (a JSON
list of strings); the daemon never overwrites a person's `architecture.md`.
Caps: 256 KiB per file, 1 MiB per project; a learned pattern that would go over
either is not stored, as a person's write over them is refused. Everything is
redacted before it is stored. Daemon entries older than 90 days and expired
patterns go with each review's prune. `<kb-N>` (standard and deep, `[kb]
enabled` and `[review] kb_enabled`) carries the architecture sections of the
diff's modules and the learned rules; a finding cites one as
`kb_ref: "architecture.md#<section>"`. The block also prioritizes patterns
sharing path terms and up to eight local fix, incident and revert subjects
touching included paths (4 KiB). Historical subjects are clues, not proof.

### Cross-repo context

With `[graph] cross_repo` and `[review] cross_repo_enabled`, each `repos` entry
names a registered Forge project, by name or by a path that canonicalizes to its
root; anything else is a `cross-repo repo 'X' not found` note. Each listed
project's graph is built like the reviewed one's and rebuilt when this daemon
has not refreshed it in 24 hours (a failed rebuild uses the stored graph with a
note). `<cross-repo-N>` (standard and deep) lists `<project> path name signature`
for calls from the changed functions that resolve only there: signatures,
never bodies.

### Sandbox checks

`.forge/review/checks.toml`, read from the user's checkout (16 KiB), never from
a pull request:

```toml
timeout_secs = 600            # per target, at most 3600
[env]                         # fixed values, never inherited; a FORGE_* name is dropped
RUST_BACKTRACE = "1"
[[targets]]
name = "test"
command = "cargo test --workspace"
```

A repository can **offer** targets but never run one, the trust model of
[project actions](./actions.md). The file runs only while its SHA-256 is the one
a person approved for the project (`ApproveSandboxChecks`: **Approve
checks.toml** in the Sandbox checks section, or `forgectl review checks approve`, which
shows the file and asks first; never an agent session, see [Fix loop](#fix-loop)). An unapproved or changed file runs nothing: the
run's `error` says so and `unapproved_hash` carries the hash to approve, which
is refused with `PreconditionFailed` once the file changes again.

Each target runs as `/usr/bin/sandbox-exec -p <profile> /bin/sh -c <command>`
in its own process group, killed whole when its leader exits or times out. The
leader is signalled only before it is reaped, so its pid and group cannot have
been recycled; a descendant that left the group is waited out within a bound.
The profile allows everything else and denies the network (unless the daemon's
`[review] sandbox_network`), writes outside the run directory, the cache
(`<checkout>/.forge/review/sandbox/cache/`, beside a `.gitignore` of `*`; a
symlink on its way, or a path resolving outside the checkout, is refused),
`$TMPDIR` and `[review] sandbox_write_paths`, reading data under Forge's home and socket directory, except the
run and cache directories themselves (a managed worktree lives under Forge's
home), and connecting to Forge's socket even with the network on. The
environment is cleared, then holds the `[review] sandbox_env_whitelist` names
from the daemon's resolved environment, `[env]`, `TMPDIR` (the allowed temp
directory, whatever either says) and `FORGE_SANDBOX_CACHE`; a `FORGE_*` name from
either is dropped. The policy is the user's alone: a
repository's `[security]` section in `config.toml` is ignored with a note. The
last 8 KiB of stdout and stderr is kept, redacted. Elsewhere than macOS a run
says "Sandbox checks are unsupported on this platform". A checkout that still
has `.forge/review/sandbox.toml` and no `checks.toml` is told to rename it;
the old name is never read.

A `deep` run with `[review] sandbox_checks` runs targets matching changed
paths or graph callers of changed functions (e.g. `paths = ["crates/**/*.rs"]`
on a target), plus all targets without `paths`, before its agents
launch: a workspace run in the checkout, a pull request in a detached worktree
of its head under `<forge home>/review-sandbox/<run>`, removed with the run and
swept at startup. Each target's timeout is cut to what is left of the run's
`[review] timeout_secs`, counted from when the run started, and before each
target a cancel or a spent budget stops the stage with a note. `<runtime-N>`
gives each target's exit and a failing target's output; the `sandbox_runs` row
is linked to the run (`sandbox_run_id`). `RunSandboxChecks` runs the targets by hand,
one per workspace at a time, under the same approval and without the budget.

### Fix loop

`StartFixLoop { review_id, max_iterations, provider, profile_id }` (3 by default,
at most 10; the fixer is `[review] provider` unless named) sends a
workspace review's standing findings to a new writable agent with the same
8 KiB prompt "Fix with a new agent" builds, waits for it to idle or exit within
`timeout_secs`, closes it, runs the same review again (the first run's stored
`StartReview`: target, tier, preset, instructions, provider, model, effort and
reviewers or hypotheses) and repeats until a review finds nothing or
`max_iterations` reviews ran. It never commits or pushes. A fixer that stops on
a prompt (hook `Waiting`) ends the loop with "the fixer is waiting for an answer
in its terminal" and is left open for the person. Progress arrives as
`FixLoopUpdated`; `CancelFixLoop` stops it, and a cancel or timeout during a
re-review cancels that review too. A pull-request review is refused,
and a second loop on the workspace is `Conflict`. A person starts it: the GUI's
**Fix Loop** opens a confirmation first, `forgectl review fix-loop` asks on a
terminal or needs `--yes`, and no MCP tool or `review_start` flag starts one.
The daemon refuses `StartFixLoop` and `ApproveSandboxChecks` with
`PreconditionFailed` when the connection's declared caller (`forgectl` declares
`FORGE_SESSION_ID`) is a live agent session. That is the ledger's identity model
([spec-runs.md](./spec-runs.md)): it keeps an agent from doing either by
accident, not by force.

### Stats

`GetReviewStats` (`forgectl review stats`) gives P50/P95 wall-clock latency per
tier over completed runs, the graph hit rate (queries answered from a stored
graph against rebuilds, since the daemon started), hypothesis coverage (hypotheses
explored with a kept finding over the reviewers of multi-reviewer runs), the reachability
rate (kept findings with a `reachability` over every finding the reviewers proposed,
`Coverage::proposed`), the late rate (new findings on lines the previous run of
their lineage reviewed and nothing changed since, `Coverage::late`, over the new
findings of runs that had a previous run whose tree could be compared: what an
earlier run could have said and did not), the knowledge-base hit rate (runs with
a finding citing it), the sandbox checks failure rate over sandbox-linked runs, and the
knowledge base's size.

## Daemon configuration

`[review]` in `config.toml` chooses the reviewer and its budget:

| Key | Default | Effect |
|-----|---------|--------|
| `provider` | `claude` | structured reviewer: `claude`, `opencode` or `cursor` |
| `timeout_secs` | `900` | a run with no answer by then fails and its session is stopped; capped at 24 h |
| `model`, `effort` | unset | parallel reviews on the default account: Claude uses medium effort; OpenCode uses the last selected `provider/model` with `#medium` when available. Single reviewers use provider defaults. A run may override either. |
| `instructions` | empty | added before every repository's `prompt.md`; over 4 096 bytes is ignored with a note |
| `skills` | `[]` | skills every reviewer loads by name, before a repository's and a preset's ([Skills](#skills)) |
| `reviewers` | `3` | agents per review, clamped to 1..=8; `1` is the single v1 reviewer |
| `max_parallel_reviews` | `2` | review workers alive daemon-wide |
| `kb_enabled` | `true` | the knowledge base: refreshed, learned and packed |
| `cross_repo_enabled` | `false` | other projects' signatures, when the repository lists them |
| `sandbox_checks` | `false` | run `checks.toml`'s targets before a `deep` review |
| `sandbox_network` | `false` | sandbox checks may use the network |
| `sandbox_env_whitelist` | `["PATH", "HOME"]` | variables copied into a sandbox check's environment; `FORGE_*` is dropped |
| `sandbox_write_paths` | the tool caches (`~/.cargo`, `~/.rustup`, `~/.bun`, `~/.npm`, `~/Library/Caches`) | writable to a sandbox check besides the run, its cache and `$TMPDIR`; `~` is the home, a missing path is dropped |

The reviewer picker lists installed structured reviewers enabled in Settings → Agents
and their enabled profiles. All reviewers in a run share the selected account.
The GUI preselects the default agent account when it is offered. From a Forge
agent, `review start` and MCP `review_start` inherit the caller's profile when
the reviewer uses the same provider. Override it with `--profile Work` or
`{"provider":"claude","profile":"Personal"}`. A profile UUID or a unique
case-insensitive name selects its provider; qualify ambiguous names with
`--provider`. An unknown or mismatched account fails before launch.
The configured model and effort apply only to the configured provider.

Every structured review is `read_only` in Forge and its prompt forbids writes.
Claude Code uses `--session-id` and `--add-dir` for a named transcript and the pack.
OpenCode uses `run --standalone --agent plan`. Forge checks that the pack and any
specialist slice are readable before launch, then attaches them with `--file`.
The prompt refers to the inline attachments by name so the agent need not request
`external_directory` access to the private pack directory.
Cursor uses `--print --mode ask` with the pack directory.
The two one-shot CLIs return JSON to a private file per reviewer (8 MiB cap).
Forge accepts assistant text only after successful exit and validates it with
the same review schema. On failure it checks the capped output for known errors
such as an expired OpenCode API key, without storing provider response bodies.
Identical failures appear once in the summary and individually in coverage.
Review chat is an independent interactive launch.
Every key with its default:
[config.example.toml](./config.example.toml).

## Evaluations

`forgectl review bench crates/forge-ctl/bench/review-corpus.toml --repeat 3`
runs real agents (1–10 attempts per case). `report.json` separates errors
from recall and includes noisy controls, unstable cases and P95 wall time.
Null ratios mean no eligible samples. Cases reverse a fix including optional
`related` paths or supply an explicit forward `patch`. A hit requires an
actionable finding within three lines and all `concepts` in title/body (`|`
separates alternatives). This is a lexical proxy, not semantic adjudication.
`clean = true` expects no actionable findings.

## Clients

- `forgectl review start [--provider <id>] [--profile <name-or-uuid>] [--pr <n>] [--base <branch>] [--reviewers N]
  [--hypothesis H]… --wait`, `show [--diagram <kind> [--format forge|mermaid]]` (without
  a diagram, and `start --wait`, add a `report`: the `verdict` line, each
  hypothesis explored with its reason and `found` or `explored, no findings`, and
  the `acknowledged_scope`; each finding carries its `reachability`),
  `status`, `cancel` (the MCP `review_start` tool takes `pr`, `reviewers` and
  `hypotheses`); `rules check` prints the repository's presets, rules, reviewers and skills (exit 1
  on an invalid file); `bench [--reviewers N]` replays a corpus of
  reintroduced bugs. `graph rebuild [--full]`, `graph query --callers|--callees|
  --similar <fn>` (`--path <a> <b>`, `--imports <file>`, `--external-calls
  <file>`; with no daemon, from `cache.bin` when its oid is `HEAD`'s) and `graph
  show [--format dot|mermaid]` (MCP `review_graph_query`); `kb show [--file f]`,
  `kb edit <file>`, `kb export [--output path]` (MCP `review_kb_get`);
  `checks run [--target name]` (exit 1 when a target failed) and `checks
  results <id>` (MCP `review_checks_run`); `checks approve [--yes]` (no MCP
  tool: an agent must not approve the commands it is about to run); `fix-loop [--review id]
  [--max-iters N] [--yes]`; `stats`.
- A completed run opens on one verdict line, "Do not merge until: <the P0 and P1
  titles>" or "No blocking findings", from the standing findings
  (`domain::review::headline`), then the acknowledged scope under the summary,
  each finding's reachability (its kind and trigger) under its mechanism, and the
  hypotheses explored after the findings, with what each found.
- The two-row header starts with the verdict, score, headline, remaining P2
  and nit counts, head, agent, duration and **Run again**. **Partial coverage** opens
  Summary when caps left files out; unchecked findings have a separate count.
  Only eligible runs say **auto-approvable**. The second row holds the tabs:
  **Findings** (the list and one finding at a time), **Summary** (the prose, the hypotheses explored, the acknowledged
  scope, a collapsible knowledge-base section with the cited entries, the
  sandbox checks of a `deep` run with **Approve checks.toml** when the file did
  not run for want of approval, and coverage), **Diff**, **Diagrams** (each
  diagram drawn as SVG from theme colours) and **Graph** (each reviewed file's
  imports and external calls). A run without a verdict shows its facts each
  under its name instead. Send all, Fix with a new agent and **Fix Loop** sit
  beside the tabs for a workspace review only: a pull request's head is not
  this checkout.
- The GUI's **Review** mode starts a run from one sentence ("Review my changes
  for <preset> at <depth> depth with <agent>", each word a listbox; a preset with
  its own tier locks the depth), with the four-question form behind
  **Customize…**. With a verdict, use **Run again ▾** for the same choices
  and to customize that target. Runs without a verdict retain the sentence.
  Before a start it says what the daemon would decide: a running review of the
  target with **Cancel it**, the other running reviews with **Cancel** (the
  `max_parallel_reviews` bound), and that Custom needs its words. It shows stage
  and progress, lists findings beside one finding at a time (Open or False positive,
  plus **Only new** when a previous run exists; grouped by severity or file), marks lineage and lists what was resolved, takes
  feedback, lists suppressions with Undo, sends findings to an agent, and
  cancels. A pull request's detail view starts a **Forge Review** of it. A
  checkout's workspace review and each pull request's keep their own lane in
  the tab; one landing never replaces another, and a pull-request finding's
  location opens the reviewed diff, not the checkout's file.
- The project tree lists each lane's latest run under its checkout, with its
  verdict or stage; pressing it opens that lane. The checkouts' runs are read
  once per connection for it.
- **Focus** hides the list. `j`/`k`, arrows and **Skip** move without deciding;
  `o` opens the location. The snippet shows up to two lines either side in
  the reviewed hunk. **Expand diff** opens that range. Without a match, the
  stored evidence remains visible along with any read error.
- The action bar records **Fix** even if queuing fails. On a pull request,
  **Note for author** records Fix and copies the note without posting it.
  **Accept risk** keeps the finding open. **False positive…** accepts an
  optional reason up to 1024 bytes; `d` toggles it without a reason. The
  active decision's button is highlighted and reads **Undo …**; pressing it
  clears the decision. Accepted risks do not count as worth fixing.
- **Review chat** is **Ask an agent…**: an ordinary `CreateAgentSession` in a
  session of its own, with an initial prompt of the run's verdict, summary,
  standing findings and an optional first question within the launch budget,
  closed by `READ_ONLY_RULES`, so it is guarded by its prompt like a
  pull-request review (`chat_prompt` in `apps/blood/src/review/prompts.blood`).
  The conversation happens in that session's terminal; the Review view does not
  draw it or relay later questions.
- Wire requests and the `ReviewUpdated` event:
  [protocol.md](./protocol.md). The stored run/findings rows:
  [persistence.md](./persistence.md).
