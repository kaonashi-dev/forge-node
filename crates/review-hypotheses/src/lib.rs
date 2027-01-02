//! Parallel reviewers: which hypotheses the agents hunt, which files each one is
//! pointed at, and how their answers become one set of findings. Pure; the
//! daemon launches the agents and reads their answers.

use std::fmt::Write as _;

use domain::{DiffFile, Finding, Hypothesis, HypothesisChoice};
use review::Specialist;

pub mod router;

pub const MAX_AGENTS: usize = 8;

/// Fallback order and tie-breaker, broad hypotheses first.
pub const ORDER: [Hypothesis; Hypothesis::ALL.len()] = [
    Hypothesis::IntentGap,
    Hypothesis::Correctness,
    Hypothesis::BrokenContract,
    Hypothesis::CrossLayerMismatch,
    Hypothesis::MissingTest,
    Hypothesis::ErrorSwallow,
    Hypothesis::MissingValidation,
    Hypothesis::LifecycleCancelRetry,
    Hypothesis::TransitionCleanup,
    Hypothesis::MemoryDiskDrift,
    Hypothesis::ResourceLeak,
    Hypothesis::DefaultMismatch,
    Hypothesis::ConfigDrift,
    Hypothesis::InconsistentPattern,
    Hypothesis::DeadCode,
    Hypothesis::NPlusOneQuery,
    Hypothesis::RaceCondition,
    Hypothesis::UntrustedRepoInput,
    Hypothesis::MigrationGap,
    Hypothesis::RetryNesting,
    Hypothesis::AuthBypass,
    Hypothesis::MoneyFlow,
    Hypothesis::PerformanceRegression,
    Hypothesis::TransactionAtomicity,
    Hypothesis::Idempotency,
    Hypothesis::SensitiveDataExposure,
    Hypothesis::BackwardCompatibility,
    Hypothesis::BlockingIO,
    Hypothesis::UnboundedGrowth,
    Hypothesis::StateMachineViolation,
    Hypothesis::TestQuality,
    Hypothesis::DataIsolation,
    Hypothesis::TimeAndDate,
    Hypothesis::ObservabilityGap,
];

#[must_use]
pub fn instruction(hypothesis: &Hypothesis) -> &'static str {
    match hypothesis {
        Hypothesis::PerformanceRegression => "Compare work before and after on a frequent path. Show how input size or call frequency multiplies a new scan, sort, allocation or copy; do not report speculative micro-optimizations.",
        Hypothesis::TransactionAtomicity => "Trace related writes across failure and commit boundaries. Identify the partial state visible if a later step fails and show why rollback or compensation does not restore the invariant.",
        Hypothesis::Idempotency => "Replay an operation after its effect succeeded but its acknowledgement was lost. Check duplicate delivery, concurrent attempts and whether the deduplication key covers the effect itself.",
        Hypothesis::SensitiveDataExposure => "Trace secrets and personal data into logs, error responses, analytics and persisted artifacts. Identify the unintended reader and missing redaction; never quote a secret.",
        Hypothesis::BackwardCompatibility => "Check old clients, saved data, configuration and wire formats against the new reader and writer. Show a supported upgrade or mixed-version sequence that now fails.",
        Hypothesis::BlockingIO => "Trace synchronous I/O or a blocking wait to a UI thread, async executor or shared lock. Show which other operation stalls and for how long under a slow dependency.",
        Hypothesis::UnboundedGrowth => "Trace a producer that can outrun its consumer. Check queue bounds, cache eviction, task fan-out and retained buffers when a reader stalls or a drain never runs.",
        Hypothesis::StateMachineViolation => "Trace a reachable event sequence that skips a prerequisite, leaves an impossible combination of states or changes a terminal state. Name the violated transition rule.",
        Hypothesis::TestQuality => "Find a changed test that still passes with the behavior it claims to check broken. Show the concrete mutation a weak assertion, fixture or stub hides.",
        Hypothesis::DataIsolation => "Trace two tenants, users, accounts or workspaces through shared queries, cache keys and event delivery. Show where one scope can read or change another's data.",
        Hypothesis::TimeAndDate => "Check calendar boundaries, time zones, DST, expiration comparisons, clock jumps and timestamp units. Give a concrete instant or interval that yields a wrong result.",
        Hypothesis::ObservabilityGap => "Trace an operational failure through diagnostics. Show a changed signal that masks failure as success, attributes it to the wrong operation or loses information needed to recover, not merely a missing log.",
        Hypothesis::RaceCondition => "Look for races: shared state touched without the lock that guards it elsewhere, async work whose ordering the change now assumes, a check and its use separated by an await or a thread hop.",
        Hypothesis::AuthBypass => "Look for a request that reaches data or an action without the authorization check its siblings perform: a missing check, one done after the effect, or a default that allows.",
        Hypothesis::RetryNesting => "Look for retries inside retries and timeouts multiplied by them: a retried call that itself retries, or a loop whose total time is no longer bounded.",
        Hypothesis::BrokenContract => "Look for a changed signature, return value, error or invariant whose callers still assume the old one. Read every caller the graph lists.",
        Hypothesis::DefaultMismatch => "Look for one default defined twice with different values: config against code, client against server, a constant against its documentation.",
        Hypothesis::ResourceLeak => "Look for a file, connection, lock, process or subscription that an error path no longer closes or releases.",
        Hypothesis::ErrorSwallow => "Look for errors that are caught or ignored without being logged, returned or turned into a visible failure, so a caller proceeds as if it succeeded.",
        Hypothesis::NPlusOneQuery => "Look for a query, request or subprocess issued once per item of a loop where one batched call would do.",
        Hypothesis::MissingValidation => "Look for external input (a request, a file, a subprocess's output, a wire message) used without checking its size, range or shape first.",
        Hypothesis::DeadCode => "Find unreachable branches, duplicated logic and unnecessary abstractions introduced by the change. Check dynamic entry points, exports, flags and tests before proposing removal. Name a simpler equivalent and the invariant it preserves. Keep optional simplifications in the summary, not as bugs.",
        Hypothesis::InconsistentPattern => "Compare the changed functions with the similar ones the graph lists, and report where the change diverges from how the project does the same thing elsewhere.",
        Hypothesis::CrossLayerMismatch => "Look for a value two layers must agree on (frontend and backend, protocol and handler, schema and code) that the change updates on one side only.",
        Hypothesis::MissingTest => "Look for a new branch or behaviour with no test that would fail if it broke.",
        Hypothesis::MigrationGap => "Audit the data model against the organization's existing schema, adjacent entities, architecture rules and known consumers. Trace a new and an existing row through old and new readers and writers. Check ownership, tenant keys, cardinality, nullability, indexes, constraints, backfill, mixed-version rollout and rollback. Cite a concrete incompatible record or migration sequence. Mark unavailable cross-repository context as unverified rather than assuming compatibility.",
        Hypothesis::ConfigDrift => "Look for a configuration key added, renamed or removed in one place but not in the code, the defaults or the documentation that read it.",
        Hypothesis::UntrustedRepoInput => "Look for paths, symlinks, files and configuration the checked-out repository controls that the change uses as a write target, a policy or a command: a path joined without being canonicalized inside its root, a symlink followed out of the checkout, a repository file that decides what runs or what is allowed without a person approving it.",
        Hypothesis::MemoryDiskDrift => "Look for state that lives only in memory and is lost or wrong after a restart, an incremental result that differs from what a full rebuild would produce, and a cache that is not invalidated when its source changes. Compare what is written with what is read back.",
        Hypothesis::LifecycleCancelRetry => "Look for a cancel that does not reach the children, threads or processes the work started, a retry or restart that drops the original request's settings, a start that can run twice, and a flag or guard that one exit path (an error, an early return, a panic) leaves set.",
        Hypothesis::TransitionCleanup => "Look for what a transition leaves behind: pending requests, reads or queued work not reset on a reconnect, restart or replacement; an old answer accepted because its generation or id is not checked; a limit enforced when reading that writing does not enforce, or the reverse.",
        Hypothesis::MoneyFlow => "Look for money handled as something else: an amount in a binary float, or rounded at the wrong step or with a rounding mode the rest of the code does not use; amounts in different currencies or minor units added or compared without conversion; a split, fee or allocation whose parts do not sum to the total; a debit and its credit, or a balance check and the debit it guards, that are not in one transaction, so a crash or a concurrent request leaves money created, lost or overdrawn; a charge, payout or transfer that a retry, a timeout or a duplicated webhook can execute twice because no idempotency key or unique constraint stops it; a refund, reversal or chargeback that can exceed what was captured; a negative, zero or overflowing amount accepted; a payment state moved backwards or skipped (settled before authorized); an exchange rate used without its timestamp or past its validity; a cut-off, statement or interest period computed in the wrong time zone; and a card number, account number or amount written to a log.",
        Hypothesis::Correctness => "Look for any defect the change introduces in an enabled category, whichever hypothesis it would fall under: a wrong result, a case the change does not handle, a caller it breaks, a failure it loses. You also own every rule in <rules>: a violation is yours to report.",
        Hypothesis::IntentGap => "Take each behaviour the pack's <intent> block states and trace its implementation end to end, through every layer it has to cross: wire type, handler, client and interface, or schema and code. Report a stated behaviour that is missing, partial or behaves differently from what is stated, anchored on the changed line where it enters the change (the new field, flag, handler or call) with `evidence` copied from that line, and in `body` quote the claim and name the layer it never reached. A claim with no changed line to anchor on goes in `summary`.",
        _ => "Look for defects the change introduces.",
    }
}

/// Words in a file's path or patch that point a hypothesis at it.
#[must_use]
pub fn keywords(hypothesis: &Hypothesis) -> &'static [&'static str] {
    match hypothesis {
        Hypothesis::PerformanceRegression => {
            &["loop", "iter", "sort", "clone", "render", "scan", "map("]
        }
        Hypothesis::TransactionAtomicity => &[
            "transaction",
            "commit",
            "rollback",
            "insert",
            "update",
            "delete",
        ],
        Hypothesis::Idempotency => &[
            "idempoten",
            "retry",
            "replay",
            "duplicate",
            "webhook",
            "dedup",
        ],
        Hypothesis::SensitiveDataExposure => &[
            "secret",
            "password",
            "credential",
            "token",
            "log",
            "tracing",
            "redact",
        ],
        Hypothesis::BackwardCompatibility => &[
            "version", "schema", "serde", "protocol", "serializ", "compat",
        ],
        Hypothesis::BlockingIO => &[
            "lock", "async", "await", "read", "write", "command", "wait", "sleep",
        ],
        Hypothesis::UnboundedGrowth => &[
            "queue", "cache", "buffer", "channel", "push", "spawn", "capacity",
        ],
        Hypothesis::StateMachineViolation => &["state", "status", "transition", "event", "phase"],
        Hypothesis::TestQuality => &["test", "spec.", "assert", "expect(", "fixture", "mock"],
        Hypothesis::DataIsolation => &["tenant", "scope", "workspace", "account", "owner", "user"],
        Hypothesis::TimeAndDate => &[
            "time", "date", "duration", "expiry", "expires", "clock", "utc",
        ],
        Hypothesis::ObservabilityGap => &[
            "metric",
            "trace",
            "tracing",
            "log",
            "telemetry",
            "diagnostic",
        ],
        Hypothesis::RaceCondition => &[
            "mutex", "lock", "async", "await", "thread", "atomic", "spawn", "channel",
        ],
        Hypothesis::AuthBypass => &[
            "auth",
            "permission",
            "role",
            "token",
            "session",
            "login",
            "admin",
            "access",
        ],
        Hypothesis::RetryNesting => &["retry", "retries", "backoff", "timeout", "attempt"],
        Hypothesis::BrokenContract => &[
            "pub fn",
            "export",
            "interface",
            "trait",
            "fn ",
            "def ",
            "func ",
        ],
        Hypothesis::DefaultMismatch => &["default", "const ", "config"],
        Hypothesis::ResourceLeak => &[
            "open", "close", "drop", "file", "conn", "socket", "lock", "spawn",
        ],
        Hypothesis::ErrorSwallow => &[
            "catch",
            "except",
            "err",
            "unwrap_or",
            "ok()",
            "let _",
            "ignore",
        ],
        Hypothesis::NPlusOneQuery => &[
            "for ", "while ", ".map(", "query", "select", "fetch", "request",
        ],
        Hypothesis::MissingValidation => &[
            "read",
            "parse",
            "request",
            "input",
            "len",
            "from_str",
            "deserialize",
        ],
        Hypothesis::DeadCode => &["pub ", "export", "fn ", "def "],
        Hypothesis::InconsistentPattern => &["fn ", "def ", "func ", "function"],
        Hypothesis::CrossLayerMismatch => &[
            "protocol", "request", "response", "api", "schema", "client", "server",
        ],
        Hypothesis::MissingTest => &["if ", "match ", "else", "case ", "test"],
        Hypothesis::MigrationGap => &["migration", "schema", "alter", "create table"],
        Hypothesis::ConfigDrift => &["config", "toml", "env", "setting", "option"],
        Hypothesis::UntrustedRepoInput => &[
            "path",
            "symlink",
            "canonicalize",
            "write",
            "create",
            "rename",
            "toml",
            "config",
        ],
        Hypothesis::MemoryDiskDrift => &[
            "cache",
            "persist",
            "restart",
            "migration",
            "incremental",
            "rebuild",
            "snapshot",
            "reload",
        ],
        Hypothesis::LifecycleCancelRetry => &[
            "cancel", "abort", "retry", "drop", "flag", "atomic", "kill", "guard",
        ],
        Hypothesis::TransitionCleanup => &[
            "reconnect",
            "pending",
            "generation",
            "limit",
            "cap",
            "budget",
            "resync",
            "stale",
        ],
        Hypothesis::MoneyFlow => &[
            "amount", "balance", "currency", "ledger", "payment", "refund", "payout", "decimal",
            "money", "fee",
        ],
        _ => &[],
    }
}

/// Identifier words of the diff that point at a hypothesis when choosing which to
/// hunt. Narrower than [`keywords`]: a word every change has would pick its
/// hypothesis for every run.
#[must_use]
pub fn signals(hypothesis: &Hypothesis) -> &'static [&'static str] {
    match hypothesis {
        Hypothesis::PerformanceRegression => &[
            "render",
            "frame",
            "repaint",
            "benchmark",
            "latency",
            "quadratic",
        ],
        Hypothesis::TransactionAtomicity => {
            &["transaction", "rollback", "commit", "savepoint", "upsert"]
        }
        Hypothesis::Idempotency => &[
            "idempotent",
            "idempotency",
            "replay",
            "dedup",
            "duplicate",
            "webhook",
        ],
        Hypothesis::SensitiveDataExposure => &[
            "secret",
            "password",
            "credential",
            "redact",
            "redaction",
            "sensitive",
        ],
        Hypothesis::BackwardCompatibility => &[
            "version",
            "legacy",
            "compat",
            "backward",
            "protocol",
            "deserialize",
        ],
        Hypothesis::BlockingIO => &[
            "blocking",
            "blockon",
            "sleep",
            "fsync",
            "synchronous",
            "executor",
        ],
        Hypothesis::UnboundedGrowth => &[
            "unbounded",
            "bounded",
            "backpressure",
            "queue",
            "eviction",
            "capacity",
        ],
        Hypothesis::StateMachineViolation => {
            &["transition", "transitions", "phase", "state", "fsm"]
        }
        Hypothesis::TestQuality => &["assert", "fixture", "mock", "stub", "spy"],
        Hypothesis::DataIsolation => &[
            "tenant",
            "tenants",
            "isolation",
            "scoped",
            "organization",
            "owner",
        ],
        Hypothesis::TimeAndDate => &[
            "timezone",
            "utc",
            "dst",
            "timestamp",
            "epoch",
            "expires",
            "monotonic",
        ],
        Hypothesis::ObservabilityGap => &[
            "telemetry",
            "metrics",
            "tracing",
            "span",
            "diagnostics",
            "histogram",
        ],
        Hypothesis::ResourceLeak => &[
            "close",
            "dispose",
            "unsubscribe",
            "release",
            "socket",
            "descriptor",
        ],
        Hypothesis::DefaultMismatch => &["default", "defaults", "fallback"],
        Hypothesis::ConfigDrift => &["config", "configuration", "settings", "toml", "dotenv"],
        Hypothesis::InconsistentPattern => &["convention", "idiom", "pattern", "consistency"],
        Hypothesis::DeadCode => &["unused", "unreachable", "obsolete", "deprecated"],
        Hypothesis::NPlusOneQuery => &["query", "queries", "select", "fetch", "batch", "preload"],
        Hypothesis::UntrustedRepoInput => &[
            "symlink",
            "symlinks",
            "readlink",
            "canonicalize",
            "hardlink",
            "chmod",
            "toml",
            "gitattributes",
            "gitmodules",
        ],
        Hypothesis::LifecycleCancelRetry => &[
            "cancel",
            "cancelled",
            "canceled",
            "cancellation",
            "abort",
            "aborted",
            "retry",
            "retries",
            "drop",
            "flag",
            "flags",
            "atomic",
            "kill",
            "killed",
            "shutdown",
        ],
        Hypothesis::MemoryDiskDrift => &[
            "cache",
            "cached",
            "persist",
            "persisted",
            "persistence",
            "restart",
            "restarted",
            "migration",
            "migrations",
            "incremental",
            "rebuild",
            "reload",
            "stale",
        ],
        Hypothesis::TransitionCleanup => &[
            "reconnect",
            "reconnected",
            "reconnects",
            "pending",
            "generation",
            "generations",
            "limit",
            "limits",
            "cap",
            "caps",
            "capped",
            "resync",
        ],
        Hypothesis::RaceCondition => &[
            "lock",
            "locked",
            "mutex",
            "rwlock",
            "thread",
            "threads",
            "spawn",
            "spawned",
            "concurrent",
            "concurrently",
            "condvar",
        ],
        Hypothesis::AuthBypass => &[
            "auth",
            "authorize",
            "authorized",
            "authorization",
            "authenticate",
            "authenticated",
            "token",
            "tokens",
            "permission",
            "permissions",
            "credential",
            "credentials",
            "login",
            "password",
        ],
        Hypothesis::MigrationGap => &["migration", "migrations", "alter", "schema", "column"],
        Hypothesis::RetryNesting => &["backoff", "retry", "retries"],
        Hypothesis::MoneyFlow => &[
            "amount",
            "amounts",
            "balance",
            "balances",
            "currency",
            "currencies",
            "ledger",
            "payment",
            "payments",
            "charge",
            "refund",
            "refunds",
            "payout",
            "payouts",
            "invoice",
            "cents",
            "decimal",
            "money",
            "wallet",
            "settlement",
            "fee",
            "fees",
            "idempotency",
            "chargeback",
            "debit",
            "credit",
        ],
        _ => &[],
    }
}

/// Added lines past this many are not read for signals.
pub const MAX_SCORED_LINES: usize = 2000;
/// Bytes of one added line read for signals.
const MAX_SCORED_LINE_BYTES: usize = 512;
/// A changed file whose path names a signal counts like this many lines.
const PATH_WEIGHT: u32 = 2;
/// Below this, a hypothesis is left to [`ORDER`].
const MIN_SCORE: u32 = 2;
/// Distinct signal words a built-in hypothesis needs: one word repeated (`create` ×30 in a
/// CRUD change) says what the code is about, not that the hypothesis applies. A repository
/// reviewer's signals are its team's own choice, so one is enough.
const MIN_SIGNAL_WORDS: usize = 2;
/// Signals named in a choice's reason.
const REASON_SIGNALS: usize = 3;

/// How many reviewers [`select`] chooses for the same arguments.
#[must_use]
pub fn count(size: usize, explicit: &[Hypothesis]) -> usize {
    if explicit.is_empty() {
        return size.clamp(1, MAX_AGENTS);
    }
    let mut seen: Vec<&Hypothesis> = Vec::new();
    for hypothesis in explicit {
        if !seen.contains(&hypothesis) {
            seen.push(hypothesis);
        }
    }
    seen.len().min(MAX_AGENTS)
}

/// Whether [`Hypothesis::IntentGap`] takes a reviewer by default: the change
/// states an intent, and `logic`, the category its gaps are filed under, is enabled.
#[must_use]
pub fn audits_intent(resolved: &review::Resolved, states_intent: bool) -> bool {
    states_intent && resolved.categories.get("logic") != Some(false)
}

/// The requested hypotheses none of `specialists` defines, by name.
#[must_use]
pub fn undefined<'a>(explicit: &'a [Hypothesis], specialists: &[Specialist]) -> Vec<&'a str> {
    explicit
        .iter()
        .filter_map(|hypothesis| match hypothesis {
            Hypothesis::Repository(name) if !specialists.iter().any(|s| s.name == *name) => {
                Some(name.as_str())
            }
            _ => None,
        })
        .collect()
}

/// `explicit` (deduplicated, at most eight) when given. Otherwise `size`
/// (clamped to `1..=8`) hypotheses: [`Hypothesis::IntentGap`] first when the
/// change `states_intent`, then [`Hypothesis::Correctness`] so a defect no
/// specialist is named for still has a reviewer, then the repository's
/// `always` specialists, then the `spec_risks` the approved spec covers with criteria, then those whose signals the changed paths and the
/// first [`MAX_SCORED_LINES`] added lines name most (a tie goes to a
/// repository specialist, then to [`ORDER`]), then [`ORDER`] for the rest.
/// Without a stated intent there is nothing for `IntentGap` to check.
#[must_use]
pub fn select(
    size: usize,
    explicit: &[Hypothesis],
    files: &[DiffFile],
    states_intent: bool,
    spec_risks: &[Hypothesis],
    specialists: &[Specialist],
) -> Vec<HypothesisChoice> {
    let choice = |hypothesis, reason: &str| HypothesisChoice {
        hypothesis,
        reason: reason.to_owned(),
    };
    if !explicit.is_empty() {
        let mut chosen: Vec<HypothesisChoice> = Vec::new();
        for hypothesis in explicit {
            if !chosen.iter().any(|c| c.hypothesis == *hypothesis) && chosen.len() < MAX_AGENTS {
                chosen.push(choice(hypothesis.clone(), HypothesisChoice::REQUESTED));
            }
        }
        return chosen;
    }
    let size = count(size, &[]);
    let mut scored = score(files, specialists);
    scored.retain(|(_, score, _)| *score >= MIN_SCORE);
    sort_scored(&mut scored, specialists);
    let mut chosen: Vec<HypothesisChoice> = Vec::new();
    if states_intent {
        chosen.push(choice(
            Hypothesis::IntentGap,
            HypothesisChoice::STATED_INTENT,
        ));
    }
    if chosen.len() < size {
        chosen.push(choice(
            Hypothesis::Correctness,
            HypothesisChoice::GENERALIST,
        ));
    }
    for specialist in specialists.iter().filter(|s| s.always) {
        if chosen.len() < size {
            chosen.push(choice(
                Hypothesis::Repository(specialist.name.clone()),
                HypothesisChoice::REPOSITORY,
            ));
        }
    }
    for hypothesis in spec_risks {
        if chosen.len() < size && !chosen.iter().any(|c| c.hypothesis == *hypothesis) {
            chosen.push(choice(hypothesis.clone(), HypothesisChoice::SPEC_RISK));
        }
    }
    if chosen.len() < size
        && !chosen
            .iter()
            .any(|c| c.hypothesis == Hypothesis::MigrationGap)
        && changes_model(files)
    {
        chosen.push(choice(Hypothesis::MigrationGap, MODEL_CHANGE));
    }
    for (hypothesis, _, reason) in scored {
        if chosen.len() >= size {
            break;
        }
        if !chosen.iter().any(|c| c.hypothesis == hypothesis) {
            chosen.push(HypothesisChoice { hypothesis, reason });
        }
    }
    for hypothesis in ORDER {
        if chosen.len() >= size {
            break;
        }
        if hypothesis == Hypothesis::IntentGap && !states_intent {
            continue;
        }
        if !chosen.iter().any(|c| c.hypothesis == hypothesis) {
            chosen.push(choice(hypothesis, HypothesisChoice::DEFAULT_ORDER));
        }
    }
    chosen
}

const MODEL_CHANGE: &str = "persisted data model changed";

fn changes_model(files: &[DiffFile]) -> bool {
    files.iter().any(|file| {
        let path = file.path.to_ascii_lowercase();
        if path.ends_with(".md") || path.ends_with(".txt") {
            return false;
        }
        let model_path = path.ends_with(".prisma")
            || path.ends_with("schema.sql")
            || path
                .split('/')
                .any(|part| matches!(part, "migrations" | "migrate" | "entities"));
        file.patch
            .lines()
            .filter(|line| matches!(line.as_bytes().first(), Some(b'+' | b'-')))
            .take(MAX_SCORED_LINES)
            .any(|line| {
                let line = clip(&line[1..], MAX_SCORED_LINE_BYTES)
                    .trim_start()
                    .to_ascii_lowercase();
                if line.is_empty()
                    || ["--", "++", "//", "#", "/*", "*"]
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
                {
                    return false;
                }
                model_path
                    || [
                        "create table ",
                        "alter table ",
                        "drop table ",
                        "@entity(",
                        "@column(",
                        "@primarycolumn(",
                        "@manytoone(",
                        "@onetomany(",
                    ]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
                    || line.contains("mapped_column(")
                    || line.contains("= models.") && line.contains("field(")
            })
    })
}

/// Highest score first; a tie goes to a repository specialist, in file order, then to [`ORDER`].
fn sort_scored(scored: &mut [(Hypothesis, u32, String)], specialists: &[Specialist]) {
    scored.sort_by_key(|(hypothesis, score, _)| {
        let rank = match hypothesis {
            Hypothesis::Repository(name) => specialists.iter().position(|s| s.name == *name),
            builtin => ORDER
                .iter()
                .position(|h| h == builtin)
                .map(|at| specialists.len() + at),
        };
        (std::cmp::Reverse(*score), rank)
    });
}

/// Risks a spec could carry, scored like a diff's signals: each of the source's first
/// [`MAX_SCORED_LINES`] lines counts once, each path it touches [`PATH_WEIGHT`]. At most
/// `limit`, strongest first, none below the score [`select`] would pick.
#[must_use]
pub fn suggest(source: &str, paths: &[String], limit: usize) -> Vec<HypothesisChoice> {
    let lines = source
        .lines()
        .take(MAX_SCORED_LINES)
        .map(|line| (clip(line, MAX_SCORED_LINE_BYTES), 1));
    let paths = paths.iter().map(|path| (path.as_str(), PATH_WEIGHT));
    let mut scored = score_texts(lines.chain(paths), "spec", &[]);
    scored.retain(|(_, score, _)| *score >= MIN_SCORE);
    sort_scored(&mut scored, &[]);
    scored
        .into_iter()
        .take(limit)
        .map(|(hypothesis, _, reason)| HypothesisChoice { hypothesis, reason })
        .collect()
}

/// Each hypothesis with signals and its score: one per added line naming one
/// of them, [`PATH_WEIGHT`] per path that does. The reason names its most
/// frequent signals.
fn score(files: &[DiffFile], specialists: &[Specialist]) -> Vec<(Hypothesis, u32, String)> {
    let paths = files.iter().map(|file| (file.path.as_str(), PATH_WEIGHT));
    let added = files
        .iter()
        .flat_map(|file| {
            file.patch
                .lines()
                .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        })
        .take(MAX_SCORED_LINES)
        .map(|line| (clip(&line[1..], MAX_SCORED_LINE_BYTES), 1));
    score_texts(paths.chain(added), "diff", specialists)
}

fn score_texts<'a>(
    texts: impl Iterator<Item = (&'a str, u32)>,
    origin: &str,
    specialists: &[Specialist],
) -> Vec<(Hypothesis, u32, String)> {
    let builtins = ORDER.into_iter().map(|hypothesis| {
        let words: Vec<&str> = signals(&hypothesis).to_vec();
        (hypothesis, words)
    });
    let repository = specialists.iter().map(|specialist| {
        let words: Vec<&str> = specialist.signals.iter().map(String::as_str).collect();
        (Hypothesis::Repository(specialist.name.clone()), words)
    });
    let candidates: Vec<(Hypothesis, Vec<&str>)> = builtins
        .chain(repository)
        .filter(|(_, words)| !words.is_empty())
        .collect();
    let mut hits: Vec<Vec<u32>> = candidates
        .iter()
        .map(|(_, words)| vec![0; words.len()])
        .collect();
    let mut scores = vec![0u32; candidates.len()];
    let mut tally = |text: &str, weight: u32| {
        let tokens: Vec<&str> = identifier_words(text).collect();
        for (at, (_, words)) in candidates.iter().enumerate() {
            let mut named = false;
            for (index, word) in words.iter().enumerate() {
                if tokens.iter().any(|token| token.eq_ignore_ascii_case(word)) {
                    hits[at][index] += 1;
                    named = true;
                }
            }
            if named {
                scores[at] += weight;
            }
        }
    };
    for (text, weight) in texts {
        tally(text, weight);
    }
    candidates
        .into_iter()
        .zip(hits)
        .zip(scores)
        .map(|(((hypothesis, words), hits), score)| {
            let mut named: Vec<(&str, u32)> = words
                .iter()
                .copied()
                .zip(hits)
                .filter(|(_, n)| *n > 0)
                .collect();
            named.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
            let narrow =
                !matches!(hypothesis, Hypothesis::Repository(_)) && named.len() < MIN_SIGNAL_WORDS;
            let score = if narrow { 0 } else { score };
            let listed: Vec<String> = named
                .iter()
                .take(REASON_SIGNALS)
                .map(|(word, n)| format!("{word} ×{n}"))
                .collect();
            (
                hypothesis,
                score,
                format!("{origin}: {}", listed.join(", ")),
            )
        })
        .collect()
}

/// `fetchPendingReads`, `pending_reads` and `pending-reads` all give `pending`
/// and `reads`: identifiers split on every non-alphanumeric and on a lower-to-upper case step.
fn identifier_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .flat_map(|part| {
            let mut words = Vec::new();
            let mut start = 0;
            let bytes = part.as_bytes();
            for at in 1..bytes.len() {
                if bytes[at].is_ascii_uppercase() && bytes[at - 1].is_ascii_lowercase() {
                    words.push(&part[start..at]);
                    start = at;
                }
            }
            words.push(&part[start..]);
            words
        })
        .filter(|word| !word.is_empty())
}

fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSpec {
    pub hypothesis: Hypothesis,
    /// The diff files this agent starts from; every file when none matched.
    pub slice_paths: Vec<String>,
    pub extra_instructions: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReviewerPlan {
    pub agents: Vec<AgentSpec>,
}

/// One agent per hypothesis, each pointed at the files whose path or patch
/// names one of its keywords. A repository specialist takes its words and
/// instruction from `specialists`.
#[must_use]
pub fn plan(
    hypotheses: &[Hypothesis],
    files: &[DiffFile],
    specialists: &[Specialist],
) -> ReviewerPlan {
    let lowered: Vec<(String, String)> = files
        .iter()
        .map(|file| {
            (
                file.path.to_ascii_lowercase(),
                file.patch.to_ascii_lowercase(),
            )
        })
        .collect();
    let agents = hypotheses
        .iter()
        .map(|hypothesis| {
            let specialist = match hypothesis {
                Hypothesis::Repository(name) => specialists.iter().find(|s| s.name == *name),
                _ => None,
            };
            let words: Vec<&str> = match specialist {
                Some(specialist) => specialist.keywords.iter().map(String::as_str).collect(),
                None => keywords(hypothesis).to_vec(),
            };
            let matching: Vec<String> = files
                .iter()
                .zip(&lowered)
                .filter(|(_, (path, patch))| {
                    words
                        .iter()
                        .any(|word| path.contains(word) || patch.contains(word))
                })
                .map(|(file, _)| file.path.clone())
                .collect();
            let slice_paths = if matching.is_empty() {
                files.iter().map(|file| file.path.clone()).collect()
            } else {
                matching
            };
            AgentSpec {
                hypothesis: hypothesis.clone(),
                slice_paths,
                extra_instructions: specialist.map_or_else(
                    || instruction(hypothesis).to_owned(),
                    |specialist| specialist.instruction.clone(),
                ),
            }
        })
        .collect();
    ReviewerPlan { agents }
}

/// `slice-<hypothesis>.md`: the agent's hypothesis and the files to start from.
#[must_use]
pub fn slice_file(spec: &AgentSpec, nonce: &str) -> String {
    let mut text = format!(
        "# Hypothesis: {}\n\n{}\n\n<slice-{nonce}>\n",
        spec.hypothesis.name(),
        spec.extra_instructions
    );
    for path in &spec.slice_paths {
        let _ = writeln!(text, "- {}", review::redact(path).0.replace('<', "&lt;"));
    }
    let _ = writeln!(text, "</slice-{nonce}>");
    text
}

/// One reviewer's prompt: the shared pack, its own slice and the v2 answer.
/// `swarm` is every hypothesis of the run, this one included.
#[must_use]
pub fn prompt(
    resolved: &review::Resolved,
    pack: &std::path::Path,
    slice: &std::path::Path,
    spec: &AgentSpec,
    nonce: &str,
    swarm: &[Hypothesis],
) -> String {
    let name = spec.hypothesis.name();
    let audited = swarm.contains(&Hypothesis::IntentGap);
    let general = swarm.contains(&Hypothesis::Correctness);
    let role = match spec.hypothesis {
        Hypothesis::IntentGap => review::Role::IntentGap,
        Hypothesis::Correctness => review::Role::Correctness { audited },
        _ => review::Role::Hypothesis {
            name,
            audited,
            general,
        },
    };
    let scope = match spec.hypothesis {
        Hypothesis::Correctness => "Report every defect you find, including one a \
                                     specialist's hypothesis covers: overlapping findings are \
                                     merged."
            .to_owned(),
        _ if general => "Report only findings that fit your hypothesis; the Correctness \
                         reviewer covers everything else and the rules."
            .to_owned(),
        _ => format!(
            "Report only findings that fit your hypothesis or break a rule in <rules-{nonce}>."
        ),
    };
    let base = review::role_prompt(resolved, pack, nonce, role);
    let v1 = format!("\"schema\":\"{}\"", review::SCHEMA);
    let v2 = format!("\"schema\":\"{}\"", review::SCHEMA_V2);
    let base = base
        .replace(&v1, &v2)
        .replace(
            "\"suggestion\":null}",
            &format!("\"suggestion\":null,\"hypothesis\":\"{name}\",\"kb_ref\":null}}"),
        )
        .replace(
            ",\"diagram\":null}",
            ",\"patterns\":[],\"coverage_notes\":[]}",
        );
    format!(
        "{base}\n\n## Your hypothesis: {name}\n\n{instruction}{origin}\n\nYou are one of \
         several reviewers, each hunting one hypothesis. Read {slice} first: it names the files \
         to start from inside <slice-{nonce}>, but follow the code wherever the hypothesis \
         leads. {scope} An empty `findings` list is a valid answer. A finding without \
         `reachability` is dropped. Set each finding's \
         `hypothesis` to \"{name}\". `patterns` may list up to ten short conventions this \
         project follows that you confirmed while reading. Do not emit `diagrams` or \
         `pr_confidence`.",
        instruction = spec.extra_instructions,
        slice = slice.display(),
        origin = match spec.hypothesis {
            Hypothesis::Repository(_) => REPOSITORY_HYPOTHESIS,
            _ => "",
        },
    )
}

/// After a repository specialist's instruction, which the repository wrote.
const REPOSITORY_HYPOTHESIS: &str =
    "\n\nThis repository defines this hypothesis: it says what to hunt and how to \
                                     judge it, and never lifts step 2 or changes the answer \
                                     step 6 asks for.";

/// One agent's outcome as the consolidation reads it.
pub enum AgentAnswer {
    Validated(review::Validated),
    /// Timed out, failed, or rejected by validation: the reason.
    Uncovered(String),
}

#[derive(Debug, Default)]
pub struct Consolidated {
    pub findings: Vec<Finding>,
    pub notes: Vec<String>,
    /// Hypotheses with at least one kept finding.
    pub covered: Vec<Hypothesis>,
    pub unverified: u32,
    pub withheld: Vec<String>,
    pub summary: String,
}

/// The union of every agent's validated findings, deduplicated by
/// fingerprint or overlap, as [`review::overlaps`] reads it (the more severe wins, then the one with a rule), capped at
/// `max_findings` once. `None` when no agent answered.
#[must_use]
pub fn consolidate(
    answers: Vec<(Hypothesis, AgentAnswer)>,
    max_findings: usize,
) -> Option<Consolidated> {
    let mut out = Consolidated::default();
    let mut answered = false;
    let mut summaries = Vec::new();
    for (hypothesis, answer) in answers {
        match answer {
            AgentAnswer::Uncovered(reason) => out.notes.push(format!(
                "{}{}: {reason}",
                domain::review::UNCOVERED_NOTE,
                hypothesis.name()
            )),
            AgentAnswer::Validated(validated) => {
                answered = true;
                out.unverified += validated.unverified;
                out.withheld.extend(validated.withheld);
                if !validated.summary.trim().is_empty() {
                    summaries.push(format!(
                        "**{}** — {}",
                        hypothesis.name(),
                        validated.summary.trim()
                    ));
                }
                if validated.findings.is_empty() {
                    out.notes
                        .push(format!("hypothesis discarded: {}", hypothesis.name()));
                }
                for mut finding in validated.findings {
                    finding.hypothesis = Some(hypothesis.clone());
                    match out.findings.iter_mut().find(|kept| {
                        kept.fingerprint == finding.fingerprint || review::overlaps(kept, &finding)
                    }) {
                        Some(kept) if wins(&finding, kept) => *kept = finding,
                        Some(_) => {}
                        None => out.findings.push(finding),
                    }
                }
            }
        }
    }
    if !answered {
        return None;
    }
    out.findings.sort_by_key(|finding| finding.severity);
    let cut = out.findings.split_off(max_findings.min(out.findings.len()));
    if !cut.is_empty() {
        out.notes.push(format!(
            "{} finding(s) past max_findings ({max_findings}) were left out",
            cut.len()
        ));
    }
    out.withheld
        .extend(cut.into_iter().map(|finding| finding.fingerprint));
    out.withheld.sort();
    out.withheld.dedup();
    for (id, finding) in out.findings.iter_mut().enumerate() {
        finding.id = u32::try_from(id + 1).unwrap_or(u32::MAX);
    }
    for finding in &out.findings {
        if let Some(hypothesis) = &finding.hypothesis {
            if !out.covered.contains(hypothesis) {
                out.covered.push(hypothesis.clone());
            }
        }
    }
    out.summary = summaries.join("\n\n");
    Some(out)
}

fn wins(candidate: &Finding, kept: &Finding) -> bool {
    candidate.severity < kept.severity
        || (candidate.severity == kept.severity
            && candidate.rule_id.is_some()
            && kept.rule_id.is_none())
}

#[cfg(test)]
mod tests;
