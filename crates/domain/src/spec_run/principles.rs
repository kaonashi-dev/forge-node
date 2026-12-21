//! Fixed prompt texts every spec-run stage shares, composed verbatim so one test can hold them equal.

pub const POWER_OF_THE_SIMPLE: &str = "\
## The power of the simple

It means three steps, in this order:
1. Understand the problem. State what is wrong or missing, where it lives (file:line)
   and why the code behaves that way today. Do not change code you cannot explain.
2. Choose the attack. Pick the approach that fixes the cause, not the symptom, with
   the fewest moving parts. Name one alternative you rejected and why.
3. Make only the changes that approach needs. Touch what the criteria require;
   anything else you notice goes under \"Noticed, not touched\" in your report.

A bigger change (a refactor, a new module, a rewrite) is allowed only when the
smaller one cannot meet the criteria. Then it is a decision: say why, what it costs,
and ask before doing it. Simple is not a hack around a design that has to change.
No abstraction, option, layer or file the spec does not need; comments only where
the code cannot say why.
";

/// The planner's and the coder's, never the drafter's: it shapes a change, not a spec.
pub const SMALLEST_COMPLETE_CHANGE: &str = "\
## The smallest complete change

Before writing new code, take the first of these that fully works, and say which one you took:
1. Nothing: the criterion is already met, or no criterion asks for that part. Name what you leave out.
2. What this codebase already has (a helper, a type, a component, a pattern), used the way the code \
around it uses it. Where the code does one job two ways, follow the current way: the one AGENTS.md, \
a doc, a deprecation or a name marks as current, else the one the newest files use; never the one \
with more copies.
3. The standard library or the platform, unless the project wraps it.
4. A dependency already installed. Adding one is a decision for the person, never a step.
5. Only then new code: the least that meets the criterion.

The change is small; its reach is not. It covers every caller, test, fixture, config key, doc and \
export it breaks. A bug is fixed once, at its cause in the shared code, after reading every caller. \
Code you move or merge keeps its validation and its error handling. Between two options of the same \
size, take the one that is right on the edge cases; a one-line trick a reader has to decode is not \
small. Never trade away validation where input crosses a trust boundary, error handling that \
prevents data loss, security, accessibility, or anything the spec asks for.
";

/// How the planner weighs what its research finds.
pub const EVIDENCE: &str = "Rank what you find: a test that asserts a behaviour states its intent, the \
code says what happens, and a doc counts only where the code or a test confirms it. Code that \
contradicts its test, or that nothing reaches, is a finding to record, never a thing to plan around.";

/// The planner's: a criterion is proven by a check only it can fail.
pub const OWN_CHECK: &str = "Each criterion's check fails when that criterion's own test is \
missing or wrong. A step that serves several criteria gives each one its own command under \
`checks`; one command, or a test filter, that several criteria share passes or fails for all of \
them at once and hides a test one of them lacks, and Forge warns about it. A filter that matches \
no test must exit non-zero.";

/// The coder's: what counts as a test that failed first.
pub const RED_FIRST: &str = "Red means an assertion fails against code that exists: a stub that \
exports the API counts, a missing module or a compile error does not. For a SHALL NOT, never or \
only-when clause the test configures the thing that must stay absent. A test that passed on its \
first run counts only after you break the code once and watch it fail; report the change and its \
output.";

/// The planner's review: the tests and the claims are proven, not read.
pub const PROVE_IT: &str = "\
- For each criterion with a SHALL NOT, never or only-when clause, name one plausible wrong \
implementation and check, on a copy outside the checkout, that a test fails for it. A wrong \
implementation no test catches is a patch.
- Probe every claim about behaviour in the spec's Assumptions and the coder's \"Not checked\" with \
a command; one the probe contradicts is a patch or a decision.
- Read each sentence the change adds to docs against a criterion or a probe; a promise neither \
backs is a patch.";

/// The drafter's: how what the change registers composes with the pipeline it joins.
pub const COMPOSITION: &str = "For anything the change registers into a shared pipeline (a hook, \
a middleware, a plugin, a handler, a listener), state with file:line what happens when it is \
registered twice, when an earlier stage answers or fails first, and when a later stage overwrites \
what it wrote. Each answer becomes a criterion, an assumption with its probe, or a question.";

pub const PRINCIPLES: &str = "\
## Rules for every claim and question

- Evidence before a claim: no claim without the command, its exit code and an excerpt of its output. What you could not run is *not verified*, never *met*.
- Stopping is not succeeding: idle, exit or a timeout means the agent stopped, not that the work succeeded. Only a structured report settles a step.
- Artifacts, not summaries: review the diff against the criteria. Never review the coder's summary of the diff.
- Lukewarm is not approval: \"looks reasonable\" or \"whatever you think\" is not approval. Ask again with the decision stated.
- Ask with a recommendation: each question carries its context, 2–4 options, your recommendation first and what goes wrong if we choose badly. A question with a sensible default becomes a recorded assumption instead.
";

pub const QUESTIONS: &str = "\
Ask with your question tool (AskUserQuestion for Claude) in batches of at most 4, highest impact \
first: scope, then security, then experience, then technical. Write each answer into the section \
of the spec it affects, replacing the text it contradicts.";

/// Follows "rate each category Clear, Partial or Missing in <where>: ".
pub const READINESS: &str = "\
scope, data, user flow, performance and security, integrations, edge cases, terminology, done \
signal. A spec with one Missing or left out is not ready: ask until none is.";

/// The hypothesis families Forge Review hunts, named as `crate::Hypothesis::name` spells them.
pub const RISKS: &str = "\
Reviews of the change hunt these defect families; name the ones this change could fall into \
and cover each with a criterion, or declare it out of scope with why: UntrustedRepoInput (a path, \
symlink or file the checkout controls), MemoryDiskDrift (state lost or wrong after a restart, a \
stale cache), LifecycleCancelRetry (a cancel or retry that leaves work or a flag behind), \
TransitionCleanup (what a reconnect, restart or replacement leaves pending), RaceCondition, \
MigrationGap, BrokenContract, MissingValidation, AuthBypass, MoneyFlow (amounts, currencies, \
ledgers, idempotent payments), PerformanceRegression, TransactionAtomicity, Idempotency, \
SensitiveDataExposure, BackwardCompatibility, BlockingIO, UnboundedGrowth, StateMachineViolation, \
TestQuality, DataIsolation, TimeAndDate, ObservabilityGap.";

pub const SPEC_BLOCK: &str = "\
```json
{\"schema\": \"forge.spec/v1\", \"kind\": \"bug | feature | change\",
 \"readiness\": {\"scope\": \"clear\", \"data\": \"clear\", \"user_flow\": \"partial\",
               \"performance_security\": \"clear\", \"integrations\": \"clear\",
               \"edge_cases\": \"partial\", \"terminology\": \"clear\", \"done_signal\": \"clear\"},
 \"reproduction\": {\"reachability\": \"automatic | sequence | adversarial\",
                  \"trigger\": \"what sets it off\", \"command\": \"what shows it\"},
 \"risks\": [{\"hypothesis\": \"RaceCondition\", \"criteria\": [\"AC-2\"]},
           {\"hypothesis\": \"MigrationGap\", \"out_of_scope\": \"no schema change\"}]}
```
`reproduction` is required for a bug and left out otherwise.";

pub const ARTIFACT_RULES: &str = "\
## Publishing as a Claude artifact

Only when the run asks for it. Publish with your own artifact tool (Forge has no claude.ai login) \
and pass its URL as artifact_url; without such a tool, say so and keep only the file. The file is \
the source of truth and the artifact a view of the same content:
- the conclusion first, in two or three sentences;
- a diagram only where the shape matters: for a spec the current and proposed flow side by side \
and a map of the files touched; for a report the changes per crate and file with lines added and \
removed, and the criteria table coloured by state;
- tables for criteria, decisions and checks; short sentences with file:line;
- nothing invented: no number, path or box that is not in the file or the diff;
- one URL: when the content changes, republish at the same URL.
";

pub const ADR_BLOCK: &str = "\
```json
{\"schema\": \"forge.doc/v1\", \"kind\": \"adr\", \"status\": \"proposed | accepted | superseded\",
 \"sets_rule\": true,
 \"readiness\": {\"context\": \"clear\", \"options\": \"clear\", \"decision\": \"clear\",
               \"consequences\": \"partial\", \"enforcement\": \"clear\", \"terminology\": \"clear\"},
 \"options\": [{\"name\": \"Keep what exists\", \"set_aside\": \"why it lost\"},
             {\"name\": \"The chosen option\"}],
 \"chosen\": \"The chosen option\",
 \"enforcement\": {\"command\": \"the check that fails when the decision is broken\"},
 \"supersedes\": []}
```
`enforcement` is `{\"not_enforced\": \"why no check can hold it\"}` when nothing can check it. \
`sets_rule` true needs `## Examples`.";

pub const TECH_DOC_BLOCK: &str = "\
```json
{\"schema\": \"forge.doc/v1\", \"kind\": \"tech_doc\",
 \"readiness\": {\"problem\": \"clear\", \"goals\": \"clear\", \"design\": \"clear\",
               \"contracts\": \"clear\", \"options\": \"clear\", \"risks\": \"partial\",
               \"terminology\": \"clear\"},
 \"options\": [{\"name\": \"Keep what exists\", \"set_aside\": \"why it lost\"},
             {\"name\": \"The chosen option\"}],
 \"chosen\": \"The chosen option\"}
```";
