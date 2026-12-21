//! Forge Review: a structured review of one workspace's changes.
//!
//! A run and its findings are metadata the daemon persists; the diff, the pack
//! and the reviewer's transcript never are.

use serde::{Deserialize, Serialize};

use crate::ids::{ReviewId, SessionId, Timestamp, WorkspaceId};

/// The built-in preset with no wording of its own: a run of it must bring instructions.
pub const CUSTOM_PRESET: &str = "custom";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ReviewTarget {
    /// The working tree, uncommitted changes included, against the merge base
    /// with `base` (or the default branch when `None`).
    Workspace {
        workspace_id: WorkspaceId,
        base: Option<String>,
    },
    /// A pull request's head, fetched from `origin` into a private ref and
    /// reviewed against its merge base with `base`, the pull request's base
    /// branch (or the default branch when `None`). The checkout is not moved.
    PullRequest {
        workspace_id: WorkspaceId,
        number: u32,
        base: Option<String>,
    },
}

impl ReviewTarget {
    #[must_use]
    pub fn workspace_id(&self) -> WorkspaceId {
        match self {
            Self::Workspace { workspace_id, .. } | Self::PullRequest { workspace_id, .. } => {
                *workspace_id
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ReviewStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    /// The daemon stopped while the run was in flight.
    Interrupted,
}

impl ReviewStatus {
    #[must_use]
    pub fn is_finished(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ReviewStage {
    Diff,
    Pack,
    Model,
    Validate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Severity {
    P0,
    P1,
    P2,
    /// A code smell, a misused language feature or syntax that could be simpler:
    /// shown, never weighed in the score, the verdict or auto-approval.
    Nit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Block,
    Review,
    Ok,
}

/// Sets the pack's caps; every tier runs one pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    #[default]
    #[serde(alias = "base")]
    Quick,
    #[serde(alias = "plus")]
    Standard,
    #[serde(alias = "apex")]
    Deep,
}

impl Tier {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Standard => "standard",
            Self::Deep => "deep",
        }
    }

    /// Also accepts `base`, `plus` and `apex`, the names the tiers shipped with.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "quick" | "base" => Some(Self::Quick),
            "standard" | "plus" => Some(Self::Standard),
            "deep" | "apex" => Some(Self::Deep),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    pub included: Vec<String>,
    pub excluded: Vec<String>,
    /// Left out of the pack by the tier's caps.
    pub truncated: Vec<String>,
    pub redactions: u32,
    pub notes: Vec<String>,
    /// The ids of the project rules that entered the pack.
    #[serde(default)]
    pub rules: Vec<String>,
    /// Fingerprints the reviewer reported that validation left out, so a
    /// later run's read does not count them as resolved. At most 200.
    #[serde(default)]
    pub withheld: Vec<String>,
    /// Findings dropped because their path or evidence could not be checked
    /// against the diff.
    #[serde(default)]
    pub unverified: u32,
    /// Findings the reviewers proposed, before validation dropped any.
    #[serde(default)]
    pub proposed: u32,
    /// Dropped from a `forge.review/v2` answer for want of a `reachability`.
    #[serde(default)]
    pub without_reachability: u32,
    /// The parallel reviewers' hypotheses, in launch order, each with why it was chosen.
    #[serde(default)]
    pub hypotheses: Vec<HypothesisChoice>,
    /// What the pull request's description (or a workspace review's
    /// instructions) puts out of scope, as the reviewers were given it; at most 2 KiB.
    #[serde(default)]
    pub acknowledged_scope: Option<String>,
    /// Where the pack's statement of what the change is for came from;
    /// `None` when the change states nothing and the reviewers inferred it.
    #[serde(default)]
    pub intent: Option<IntentCoverage>,
    /// New findings on lines the previous run of the lineage reviewed unchanged;
    /// `None` without a previous run or when the two trees could not be compared.
    #[serde(default)]
    pub late: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentCoverage {
    /// Such as `pull request title`, `pull request description`, `3 commit message(s)`.
    pub sources: Vec<String>,
    pub bytes: u32,
    /// Something stated was left out: a budget, a cap on commits or a cut body.
    pub truncated: bool,
}

/// One reviewer's hypothesis and why the run hunts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HypothesisChoice {
    pub hypothesis: Hypothesis,
    /// [`HypothesisChoice::REQUESTED`], [`HypothesisChoice::STATED_INTENT`],
    /// [`HypothesisChoice::GENERALIST`], [`HypothesisChoice::REPOSITORY`] (a specialist
    /// the repository runs always), [`HypothesisChoice::DEFAULT_ORDER`], or the
    /// diff signals that chose it, such as `diff: cancel ×3, drop ×1`.
    pub reason: String,
}

impl HypothesisChoice {
    pub const REQUESTED: &'static str = "requested";
    pub const DEFAULT_ORDER: &'static str = "default order";
    pub const STATED_INTENT: &'static str = "stated intent";
    pub const GENERALIST: &'static str = "generalist";
    pub const REPOSITORY: &'static str = "repository";
    /// A risk family the approved spec covers with criteria.
    pub const SPEC_RISK: &'static str = "approved spec risk";
}

/// How a finding's defect is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ReachabilityKind {
    /// A normal operation reaches it.
    Automatic,
    /// A plausible sequence of events reaches it.
    Sequence,
    /// Input the repository or a caller controls reaches it.
    Adversarial,
}

impl ReachabilityKind {
    pub const ALL: [ReachabilityKind; 3] = [Self::Automatic, Self::Sequence, Self::Adversarial];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::Sequence => "sequence",
            Self::Adversarial => "adversarial",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.name().eq_ignore_ascii_case(name))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reachability {
    pub kind: ReachabilityKind,
    /// One sentence naming the operation, sequence or input.
    pub trigger: String,
}

/// A test file by its path alone: a `tests`/`test`/`__tests__` directory, or a
/// `_test.`, `.test.`, `.spec.` or `test_` file name. Inline test modules are not seen.
#[must_use]
pub fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.split('/').any(|part| {
        part == "tests"
            || part == "test"
            || part == "__tests__"
            || part == "tests.rs"
            || part.contains("_test.")
            || part.contains(".test.")
            || part.contains(".spec.")
            || part.starts_with("test_")
    })
}

/// One hypothesis a run explored and how many of its findings stand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Explored {
    pub hypothesis: Hypothesis,
    pub reason: String,
    pub findings: usize,
    /// Why its reviewer gave no answer (timed out, failed, rejected); `None` when it answered.
    pub uncovered: Option<String>,
}

/// Starts the coverage note of a hypothesis whose reviewer gave no answer: `<prefix><name>: <reason>`.
pub const UNCOVERED_NOTE: &str = "hypothesis_uncovered: ";

/// Every hypothesis of `coverage`, in order, with its findings that are not dismissed.
#[must_use]
pub fn explored(coverage: &Coverage, findings: &[Finding]) -> Vec<Explored> {
    coverage
        .hypotheses
        .iter()
        .map(|choice| Explored {
            hypothesis: choice.hypothesis.clone(),
            reason: choice.reason.clone(),
            uncovered: coverage.notes.iter().find_map(|note| {
                note.strip_prefix(UNCOVERED_NOTE)?
                    .strip_prefix(choice.hypothesis.name())?
                    .strip_prefix(": ")
                    .map(str::to_owned)
            }),
            findings: standing(findings)
                .filter(|finding| finding.hypothesis.as_ref() == Some(&choice.hypothesis))
                .count(),
        })
        .collect()
}

fn standing(findings: &[Finding]) -> impl Iterator<Item = &Finding> {
    findings.iter().filter(|finding| finding.is_standing())
}

const HEADLINE_TITLES: usize = 3;
const HEADLINE_TITLE_CHARS: usize = 80;

/// The P0 and P1 findings not dismissed, the most severe first.
#[must_use]
pub fn blocking(findings: &[Finding]) -> Vec<&Finding> {
    let mut blocking: Vec<&Finding> = standing(findings)
        .filter(|finding| finding.severity <= Severity::P1)
        .collect();
    blocking.sort_by_key(|finding| finding.severity);
    blocking
}

/// One line for the top of a completed run's report: its [`blocking`]
/// findings' titles, or that there are none.
#[must_use]
pub fn headline(findings: &[Finding]) -> String {
    let blocking = blocking(findings);
    if blocking.is_empty() {
        return "No blocking findings".to_owned();
    }
    let mut titles: Vec<String> = blocking
        .iter()
        .take(HEADLINE_TITLES)
        .map(|finding| {
            let title = finding.title.trim().replace(['\n', '\r'], " ");
            if title.chars().count() > HEADLINE_TITLE_CHARS {
                let cut: String = title.chars().take(HEADLINE_TITLE_CHARS - 1).collect();
                format!("{}…", cut.trim_end())
            } else {
                title
            }
        })
        .collect();
    if blocking.len() > HEADLINE_TITLES {
        titles.push(format!("+{} more", blocking.len() - HEADLINE_TITLES));
    }
    format!("Do not merge until: {}", titles.join("; "))
}

/// Compact on purpose: it is what `ReviewUpdated` carries, so it holds no findings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewRun {
    pub id: ReviewId,
    pub workspace_id: WorkspaceId,
    pub target: ReviewTarget,
    pub head_oid: String,
    pub base_oid: Option<String>,
    pub tier: Tier,
    /// The resolved preset id.
    pub preset: String,
    pub provider: String,
    pub status: ReviewStatus,
    pub stage: Option<ReviewStage>,
    pub summary: String,
    /// `0.0..=5.0` in steps of `0.5`.
    pub score: Option<f32>,
    pub verdict: Option<Verdict>,
    pub error: Option<String>,
    /// The reviewer agent session, once launched.
    pub session_id: Option<SessionId>,
    pub coverage: Coverage,
    pub created_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// The workspace's branch when the run started; `None` when detached.
    #[serde(default)]
    pub branch: Option<String>,
    /// A workspace review's working tree, written as a tree object when it was
    /// reviewed: what `GetReviewDiff` diffs against `base_oid`. `None` for a pull
    /// request, or when the snapshot could not be written.
    #[serde(default)]
    pub tree_oid: Option<String>,
    /// At most two, generated from the reviewed diff and the codebase graph.
    #[serde(default)]
    pub diagrams: Vec<Diagram>,
    /// `[review.auto_approve]` would let it through; never acted on by Forge.
    #[serde(default)]
    pub auto_approvable: bool,
    /// Reviewer agents launched; `1` is the single v1 reviewer.
    #[serde(default = "one_agent")]
    pub reviewers: u8,
    #[serde(default)]
    pub schema_version: SchemaVersion,
    #[serde(default)]
    pub sandbox_run_id: Option<String>,
}

fn one_agent() -> u8 {
    1
}

/// The answer format the run asked its reviewers for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchemaVersion {
    #[default]
    V1,
    V2,
}

const PROMPT_HEAD: &str = "Forge Review found these issues in your changes. Fix each one, or say \
                           why it is not a problem:\n\n";

/// Whole findings, in order, within `budget` bytes, and how many did not fit.
/// Empty when none fits or none is given; `empty_prompt_reason` tells which.
#[must_use]
pub fn findings_prompt(findings: &[&Finding], budget: usize) -> (String, usize) {
    let mut prompt = PROMPT_HEAD.to_string();
    let mut left_out = 0;
    for finding in findings {
        let mut block = format!(
            "- [{:?}] {}{} — {}\n  {}\n",
            finding.severity,
            finding.path,
            finding
                .line
                .map(|line| format!(":{line}"))
                .unwrap_or_default(),
            finding.title,
            finding.body.replace('\n', "\n  "),
        );
        if let Some(suggestion) = &finding.suggestion {
            block.push_str(&format!(
                "  Suggestion:\n  {}\n",
                suggestion.replace('\n', "\n  ")
            ));
        }
        block.push('\n');
        if prompt.len() + block.len() <= budget {
            prompt.push_str(&block);
        } else {
            left_out += 1;
        }
    }
    if left_out == findings.len() {
        return (String::new(), left_out);
    }
    (prompt, left_out)
}

/// How long completed runs of one tier took, wall clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierLatency {
    pub tier: Tier,
    pub runs: u32,
    pub p50_secs: u64,
    pub p95_secs: u64,
}

/// Forge Review's own numbers. Each rate is a percentage, `None` with nothing to measure.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewStats {
    pub runs: u32,
    pub latency: Vec<TierLatency>,
    /// Graph queries answered from a stored graph against rebuilds, since the daemon started.
    pub graph_hit_rate: Option<f32>,
    /// Hypotheses with at least one kept finding, over the reviewers of every multi-reviewer run.
    pub hypothesis_coverage: Option<f32>,
    /// Kept findings that say how they are reached, over every finding the reviewers proposed.
    #[serde(default)]
    pub reachability_rate: Option<f32>,
    /// New findings on code the previous run of their lineage already reviewed
    /// unchanged, over the new findings of runs that had one to compare with.
    #[serde(default)]
    pub late_rate: Option<f32>,
    /// Completed runs with a finding that cites the knowledge base.
    pub kb_hit_rate: Option<f32>,
    /// Sandbox-linked runs with a failed target.
    pub sandbox_checks_failure_rate: Option<f32>,
    pub kb_bytes: u64,
}

// Every rate is a finite quotient rounded to a tenth, never NaN, so equality is total.
impl Eq for ReviewStats {}

/// One target of a sandbox run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxTarget {
    pub name: String,
    /// `None` when it was killed by its timeout or a signal.
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    #[serde(default)]
    pub timed_out: bool,
    /// The last 8 KiB of each, redacted.
    pub stdout: String,
    pub stderr: String,
}

impl SandboxTarget {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// `.forge/review/checks.toml`'s targets run once, for a review or by hand.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRun {
    pub id: String,
    pub workspace_id: WorkspaceId,
    #[serde(default)]
    pub review_id: Option<ReviewId>,
    pub targets: Vec<SandboxTarget>,
    /// Why nothing ran: no file, a bad file, an unapproved file, an
    /// unsupported platform; or why the run stopped early.
    #[serde(default)]
    pub error: Option<String>,
    /// The SHA-256 of a `checks.toml` that did not run because the project
    /// has not approved it; `ApproveSandboxChecks` with this hash approves it.
    #[serde(default)]
    pub unapproved_hash: Option<String>,
    pub started_at: Timestamp,
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
}

impl SandboxRun {
    #[must_use]
    pub fn failed(&self) -> bool {
        self.error.is_some() || self.targets.iter().any(|target| !target.passed())
    }
}

/// One file of a project's review knowledge base.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KbFile {
    /// `architecture.md`, `patterns.json`, `learned-rules.md` or `false-positives.json`.
    pub file: String,
    pub content: String,
    /// `daemon`, `user`, or `derived` for the two read off feedback.
    pub source: String,
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
}

/// A run's reviewers: `count` agents (`None` takes `[review] reviewers`), or
/// one per listed hypothesis.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewerOptions {
    #[serde(default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub count: Option<u8>,
    #[serde(default)]
    pub hypotheses: Vec<Hypothesis>,
}

/// What a `StartReview` asked for, with the daemon's model, effort and
/// reviewer count filled in: enough to start the same review again.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRequest {
    #[serde(default)]
    pub tier: Option<Tier>,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub options: crate::AgentLaunchOptions,
    #[serde(default)]
    pub reviewers: ReviewerOptions,
    #[serde(default)]
    pub profile_id: Option<crate::AgentProfileId>,
}

/// What one reviewer hunts for; serialized as its name, so a name no build knows
/// reads back as [`Hypothesis::Repository`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
#[non_exhaustive]
pub enum Hypothesis {
    RaceCondition,
    AuthBypass,
    RetryNesting,
    BrokenContract,
    DefaultMismatch,
    ResourceLeak,
    ErrorSwallow,
    NPlusOneQuery,
    MissingValidation,
    DeadCode,
    InconsistentPattern,
    CrossLayerMismatch,
    MissingTest,
    MigrationGap,
    ConfigDrift,
    UntrustedRepoInput,
    MemoryDiskDrift,
    LifecycleCancelRetry,
    TransitionCleanup,
    /// Money handled as money: amounts, currencies, ledgers, payments.
    MoneyFlow,
    PerformanceRegression,
    TransactionAtomicity,
    Idempotency,
    SensitiveDataExposure,
    BackwardCompatibility,
    BlockingIO,
    UnboundedGrowth,
    StateMachineViolation,
    TestQuality,
    DataIsolation,
    TimeAndDate,
    ObservabilityGap,
    IntentGap,
    /// The swarm's generalist: any defect in an enabled category, and every rule.
    Correctness,
    /// A specialist a repository defines in `.forge/review/reviewers/`.
    Repository(String),
}

impl Hypothesis {
    pub const ALL: [Hypothesis; 34] = [
        Hypothesis::RaceCondition,
        Hypothesis::AuthBypass,
        Hypothesis::RetryNesting,
        Hypothesis::BrokenContract,
        Hypothesis::DefaultMismatch,
        Hypothesis::ResourceLeak,
        Hypothesis::ErrorSwallow,
        Hypothesis::NPlusOneQuery,
        Hypothesis::MissingValidation,
        Hypothesis::DeadCode,
        Hypothesis::InconsistentPattern,
        Hypothesis::CrossLayerMismatch,
        Hypothesis::MissingTest,
        Hypothesis::MigrationGap,
        Hypothesis::ConfigDrift,
        Hypothesis::UntrustedRepoInput,
        Hypothesis::MemoryDiskDrift,
        Hypothesis::LifecycleCancelRetry,
        Hypothesis::TransitionCleanup,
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
        Hypothesis::IntentGap,
        Hypothesis::Correctness,
    ];

    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::RaceCondition => "RaceCondition",
            Self::AuthBypass => "AuthBypass",
            Self::RetryNesting => "RetryNesting",
            Self::BrokenContract => "BrokenContract",
            Self::DefaultMismatch => "DefaultMismatch",
            Self::ResourceLeak => "ResourceLeak",
            Self::ErrorSwallow => "ErrorSwallow",
            Self::NPlusOneQuery => "NPlusOneQuery",
            Self::MissingValidation => "MissingValidation",
            Self::DeadCode => "DeadCode",
            Self::InconsistentPattern => "InconsistentPattern",
            Self::CrossLayerMismatch => "CrossLayerMismatch",
            Self::MissingTest => "MissingTest",
            Self::MigrationGap => "MigrationGap",
            Self::ConfigDrift => "ConfigDrift",
            Self::UntrustedRepoInput => "UntrustedRepoInput",
            Self::MemoryDiskDrift => "MemoryDiskDrift",
            Self::LifecycleCancelRetry => "LifecycleCancelRetry",
            Self::TransitionCleanup => "TransitionCleanup",
            Self::MoneyFlow => "MoneyFlow",
            Self::PerformanceRegression => "PerformanceRegression",
            Self::TransactionAtomicity => "TransactionAtomicity",
            Self::Idempotency => "Idempotency",
            Self::SensitiveDataExposure => "SensitiveDataExposure",
            Self::BackwardCompatibility => "BackwardCompatibility",
            Self::BlockingIO => "BlockingIO",
            Self::UnboundedGrowth => "UnboundedGrowth",
            Self::StateMachineViolation => "StateMachineViolation",
            Self::TestQuality => "TestQuality",
            Self::DataIsolation => "DataIsolation",
            Self::TimeAndDate => "TimeAndDate",
            Self::ObservabilityGap => "ObservabilityGap",
            Self::IntentGap => "IntentGap",
            Self::Correctness => "Correctness",
            Self::Repository(name) => name.as_str(),
        }
    }

    /// A built-in hypothesis by its name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.name() == name)
    }

    /// The built-in named `name`, else a repository specialist of that name.
    #[must_use]
    pub fn named(name: &str) -> Self {
        Self::from_name(name).unwrap_or_else(|| Self::Repository(name.to_owned()))
    }

    /// A repository specialist's name: an ASCII letter, then up to
    /// [`MAX_HYPOTHESIS_NAME`] letters and digits in all, and no built-in's name.
    #[must_use]
    pub fn valid_repository_name(name: &str) -> bool {
        name.len() <= MAX_HYPOTHESIS_NAME
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name.chars().all(|c| c.is_ascii_alphanumeric())
            && Self::from_name(name).is_none()
    }
}

pub const MAX_HYPOTHESIS_NAME: usize = 40;

impl From<String> for Hypothesis {
    fn from(name: String) -> Self {
        Self::from_name(&name).unwrap_or(Self::Repository(name))
    }
}

impl From<Hypothesis> for String {
    fn from(hypothesis: Hypothesis) -> Self {
        match hypothesis {
            Hypothesis::Repository(name) => name,
            builtin => builtin.name().to_owned(),
        }
    }
}

// `score` is a clamped multiple of 0.5, never NaN, so equality is total.
impl Eq for ReviewRun {}

/// Anchored on the new side of the diff.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// Position within its run.
    pub id: u32,
    /// Stable across line moves: path, category, rule and evidence only.
    pub fingerprint: String,
    pub path: String,
    /// 1-based; `None` is a finding about the file as a whole.
    pub line: Option<u32>,
    pub end_line: Option<u32>,
    pub severity: Severity,
    pub category: String,
    pub rule_id: Option<String>,
    /// `0.0..=1.0`.
    pub confidence: f32,
    pub title: String,
    pub body: String,
    /// Copied literally from the new code; what the anchor was checked against.
    pub evidence: String,
    pub suggestion: Option<String>,
    #[serde(default)]
    pub lineage: Lineage,
    /// Read from the feedback table, never stored with the finding.
    #[serde(default)]
    pub reaction: Option<FindingReaction>,
    #[serde(default)]
    pub decision: Option<FindingDecision>,
    #[serde(default)]
    pub decision_reason: Option<String>,
    /// The hypothesis of the reviewer that reported it; `None` for a single reviewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypothesis: Option<Hypothesis>,
    /// The knowledge-base section it cites: `architecture.md#<section>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kb_ref: Option<String>,
    /// Required of a `forge.review/v2` answer; a v1 reviewer may leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachability: Option<Reachability>,
}

// `confidence` is clamped to `0..=1`, never NaN, so equality is total.
impl Eq for Finding {}
impl Finding {
    #[must_use]
    pub fn is_standing(&self) -> bool {
        self.decision != Some(FindingDecision::FalsePositive)
    }

    /// Standing and not a nit: what a fixer is sent unless a person picks the finding.
    #[must_use]
    pub fn is_to_fix(&self) -> bool {
        self.is_standing() && self.severity != Severity::Nit
    }
}

/// Against the previous run of the same lineage; a run with none marks every finding `New`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lineage {
    #[default]
    New,
    Persisting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingReaction {
    Up,
    Down,
}

pub const MAX_DECISION_REASON_BYTES: usize = 1024;

#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingDecision {
    Fix,
    Accepted,
    FalsePositive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuppressionKind {
    Rule,
    Category,
    Fingerprint,
}

/// Derived from a project's dismissals; never stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSuppression {
    pub kind: SuppressionKind,
    /// The rule id, the category or the fingerprint.
    pub value: String,
    /// Set for a fingerprint: only a finding at the dismissed severity is suppressed.
    pub severity: Option<Severity>,
    pub reason: String,
}

/// `.forge/review/` of one workspace's working tree, answering `GetReviewConfig`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSettings {
    #[serde(default)]
    pub context: String,
    /// Resolved, so always one of `presets`.
    pub default_preset: String,
    /// The built-ins, then the repository's; one that replaces a built-in is listed once.
    pub presets: Vec<ReviewPreset>,
    pub rules: Vec<ReviewRule>,
    pub errors: Vec<String>,
    /// The workspace's project's, derived from its feedback.
    #[serde(default)]
    pub suppressions: Vec<ReviewSuppression>,
    /// `.forge/review/reviewers/`: the hypotheses this repository adds, by name.
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// The skills every review of this workspace names: the daemon's, then the repository's.
    #[serde(default)]
    pub skills: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewPreset {
    pub id: String,
    pub name: String,
    /// One line for the picker; empty when the preset file gives none.
    #[serde(default)]
    pub detail: String,
    pub tier: Option<Tier>,
}

/// A rule without its body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRule {
    pub id: String,
    pub title: String,
    /// The most severe level a finding under this rule may carry.
    pub severity: Severity,
    pub category: String,
    pub scope: Vec<String>,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[non_exhaustive]
pub enum NodeKind {
    File,
    Function,
    Class,
    Variable,
    /// A call nothing in the project defines, one node per name.
    ExternalCall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EdgeKind {
    Calls,
    Imports,
    Uses,
    Declares,
    Inherits,
    Defines,
}

/// One node of a project's codebase graph, as a query answers it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    pub kind: NodeKind,
    /// Empty for an external call.
    pub path: String,
    pub name: String,
    /// 1-based line of the declaration; `0` for a file or an external call.
    pub line: u32,
    #[serde(default)]
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "arg", rename_all = "snake_case")]
#[non_exhaustive]
pub enum GraphQuery {
    Callers(String),
    Callees(String),
    Similar(String),
    Path(String, String),
    Imports(String),
    ExternalCalls(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphStats {
    pub nodes: u32,
    pub edges: u32,
    /// Files parsed by this build; an incremental build parses only what changed.
    pub parsed: u32,
    /// Files listed but not parsed (over a budget, unreadable, no grammar is not one).
    pub skipped: Vec<String>,
    pub git_oid: String,
    /// What the build could not do besides the graph, such as writing `cache.bin`.
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum GraphFormat {
    Dot,
    Mermaid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DiagramKind {
    Sequence,
    Er,
    Class,
    Flow,
}

/// Forge's own diagram, drawn by the GUI and exportable to mermaid. A
/// sequence's nodes are its participants in order and its edges its messages
/// in order; an entity's label is its name, then one field per line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagram {
    pub kind: DiagramKind,
    pub title: String,
    pub nodes: Vec<DiagramNode>,
    pub edges: Vec<DiagramEdge>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagramNode {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagramEdge {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub label: String,
}

fn mermaid_text(text: &str) -> String {
    text.replace('"', "#quot;").replace(['\n', '\r'], " ")
}

fn mermaid_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

impl Diagram {
    #[must_use]
    pub fn to_mermaid(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::new();
        match self.kind {
            DiagramKind::Sequence => {
                out.push_str("sequenceDiagram\n");
                for node in &self.nodes {
                    let _ = writeln!(
                        out,
                        "    participant {} as {}",
                        mermaid_id(&node.id),
                        mermaid_text(&node.label)
                    );
                }
                for edge in &self.edges {
                    let _ = writeln!(
                        out,
                        "    {}->>{}: {}",
                        mermaid_id(&edge.from),
                        mermaid_id(&edge.to),
                        mermaid_text(&edge.label)
                    );
                }
            }
            DiagramKind::Er => {
                out.push_str("erDiagram\n");
                for node in &self.nodes {
                    let mut lines = node.label.lines();
                    let _ = lines.next();
                    let _ = writeln!(out, "    {} {{", mermaid_id(&node.id));
                    for field in lines {
                        let _ = writeln!(out, "        field {}", mermaid_id(field.trim()));
                    }
                    out.push_str("    }\n");
                }
                for edge in &self.edges {
                    let _ = writeln!(
                        out,
                        "    {} }}o--|| {} : \"{}\"",
                        mermaid_id(&edge.from),
                        mermaid_id(&edge.to),
                        mermaid_text(&edge.label)
                    );
                }
            }
            DiagramKind::Class => {
                out.push_str("classDiagram\n");
                for node in &self.nodes {
                    let _ = writeln!(
                        out,
                        "    class {}[\"{}\"]",
                        mermaid_id(&node.id),
                        mermaid_text(&node.label)
                    );
                }
                for edge in &self.edges {
                    let _ = writeln!(
                        out,
                        "    {} <|-- {}",
                        mermaid_id(&edge.to),
                        mermaid_id(&edge.from)
                    );
                }
            }
            DiagramKind::Flow => {
                out.push_str("flowchart TD\n");
                for node in &self.nodes {
                    let _ = writeln!(
                        out,
                        "    {}[\"{}\"]",
                        mermaid_id(&node.id),
                        mermaid_text(&node.label)
                    );
                }
                for edge in &self.edges {
                    if edge.label.is_empty() {
                        let _ = writeln!(
                            out,
                            "    {} --> {}",
                            mermaid_id(&edge.from),
                            mermaid_id(&edge.to)
                        );
                    } else {
                        let _ = writeln!(
                            out,
                            "    {} -->|{}| {}",
                            mermaid_id(&edge.from),
                            mermaid_text(&edge.label),
                            mermaid_id(&edge.to)
                        );
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tiers_shipped_names_still_read_and_the_new_ones_are_written() {
        for (old, tier) in [
            ("base", Tier::Quick),
            ("plus", Tier::Standard),
            ("apex", Tier::Deep),
        ] {
            assert_eq!(serde_json::from_value::<Tier>(old.into()).unwrap(), tier);
            assert_eq!(Tier::parse(old), Some(tier));
            assert_eq!(serde_json::to_value(tier).unwrap(), tier.name());
            assert_eq!(Tier::parse(tier.name()), Some(tier));
        }
    }

    #[test]
    fn a_run_and_its_findings_round_trip_through_json() {
        let workspace_id = WorkspaceId::new();
        let run = ReviewRun {
            id: ReviewId::new(),
            workspace_id,
            target: ReviewTarget::Workspace {
                workspace_id,
                base: Some("main".into()),
            },
            head_oid: "abc".into(),
            base_oid: None,
            tier: Tier::Standard,
            preset: "security".into(),
            provider: "claude".into(),
            status: ReviewStatus::Running,
            stage: Some(ReviewStage::Model),
            summary: String::new(),
            score: Some(3.5),
            verdict: Some(Verdict::Review),
            error: None,
            session_id: Some(SessionId::new()),
            coverage: Coverage {
                included: vec!["a.rs".into()],
                redactions: 2,
                ..Coverage::default()
            },
            created_at: Timestamp::now(),
            finished_at: None,
            branch: Some("main".into()),
            tree_oid: None,
            diagrams: Vec::new(),
            auto_approvable: false,
            reviewers: 1,
            schema_version: SchemaVersion::V1,
            sandbox_run_id: None,
        };
        let json = serde_json::to_value(&run).unwrap();
        assert_eq!(json["tier"], "standard");
        assert_eq!(json["target"]["kind"], "workspace");
        assert_eq!(json["verdict"], "Review");
        assert_eq!(serde_json::from_value::<ReviewRun>(json).unwrap(), run);

        let finding = Finding {
            id: 1,
            fingerprint: "0123456789abcdef".into(),
            path: "src/lib.rs".into(),
            line: Some(4),
            end_line: None,
            severity: Severity::P1,
            category: "bug".into(),
            rule_id: None,
            confidence: 0.75,
            title: "t".into(),
            body: "b".into(),
            evidence: "let x = 1;".into(),
            suggestion: Some("let x = 2;".into()),
            lineage: Lineage::Persisting,
            reaction: Some(FindingReaction::Up),
            decision: None,
            decision_reason: None,
            hypothesis: Some(Hypothesis::NPlusOneQuery),
            kb_ref: None,
            reachability: Some(Reachability {
                kind: ReachabilityKind::Adversarial,
                trigger: "a repository names the path".into(),
            }),
        };
        let json = serde_json::to_value(&finding).unwrap();
        assert_eq!(json["severity"], "P1");
        assert_eq!(json["reachability"]["kind"], "adversarial");
        assert_eq!(serde_json::from_value::<Finding>(json).unwrap(), finding);
    }

    fn titled(id: u32, severity: Severity, title: &str, hypothesis: Option<Hypothesis>) -> Finding {
        Finding {
            id,
            fingerprint: format!("f{id}"),
            path: "a.rs".into(),
            line: None,
            end_line: None,
            severity,
            category: "logic".into(),
            rule_id: None,
            confidence: 0.9,
            title: title.into(),
            body: String::new(),
            evidence: String::new(),
            suggestion: None,
            lineage: Lineage::New,
            reaction: None,
            decision: None,
            decision_reason: None,
            hypothesis,
            kb_ref: None,
            reachability: None,
        }
    }

    #[test]
    fn the_headline_names_the_standing_blockers_most_severe_first() {
        assert_eq!(headline(&[]), "No blocking findings");
        let minor = titled(1, Severity::P2, "A name is unclear", None);
        assert_eq!(
            headline(std::slice::from_ref(&minor)),
            "No blocking findings"
        );
        let mut dismissed = titled(2, Severity::P0, "Dismissed", None);
        dismissed.decision = Some(crate::FindingDecision::FalsePositive);
        let findings = [
            minor,
            dismissed,
            titled(3, Severity::P1, "The cap is not enforced on write", None),
            titled(4, Severity::P0, "The token leaks\ninto the log", None),
        ];
        assert_eq!(
            headline(&findings),
            "Do not merge until: The token leaks into the log; The cap is not enforced on write"
        );
        let many: Vec<Finding> = (0..5)
            .map(|id| titled(id, Severity::P1, &"x".repeat(100), None))
            .collect();
        let line = headline(&many);
        assert!(line.ends_with("; +2 more"), "{line}");
        assert_eq!(line.matches('…').count(), 3, "{line}");
    }

    #[test]
    fn explored_counts_each_hypothesis_standing_findings_and_old_coverage_reads() {
        let coverage = Coverage {
            hypotheses: vec![
                HypothesisChoice {
                    hypothesis: Hypothesis::RaceCondition,
                    reason: "diff: lock ×2".into(),
                },
                HypothesisChoice {
                    hypothesis: Hypothesis::AuthBypass,
                    reason: HypothesisChoice::DEFAULT_ORDER.into(),
                },
            ],
            ..Coverage::default()
        };
        let mut dismissed = titled(2, Severity::P1, "d", Some(Hypothesis::AuthBypass));
        dismissed.decision = Some(crate::FindingDecision::FalsePositive);
        let findings = [
            titled(1, Severity::P1, "r", Some(Hypothesis::RaceCondition)),
            dismissed,
        ];
        let found: Vec<(Hypothesis, usize)> = explored(&coverage, &findings)
            .into_iter()
            .map(|e| (e.hypothesis, e.findings))
            .collect();
        assert_eq!(
            found,
            [(Hypothesis::RaceCondition, 1), (Hypothesis::AuthBypass, 0)]
        );
        let timed_out = Coverage {
            notes: vec![format!("{UNCOVERED_NOTE}AuthBypass: timed out")],
            ..coverage.clone()
        };
        let why: Vec<Option<String>> = explored(&timed_out, &findings)
            .into_iter()
            .map(|e| e.uncovered)
            .collect();
        assert_eq!(why, [None, Some("timed out".to_owned())]);
        let old: Coverage = serde_json::from_value(serde_json::json!({
            "included": [], "excluded": [], "truncated": [], "redactions": 0, "notes": []
        }))
        .unwrap();
        assert!(old.hypotheses.is_empty() && old.acknowledged_scope.is_none());
        assert_eq!(
            ReachabilityKind::from_name("Sequence"),
            Some(ReachabilityKind::Sequence)
        );
    }

    fn diagram(kind: DiagramKind) -> Diagram {
        let node = |id: &str, label: &str| DiagramNode {
            id: id.into(),
            label: label.into(),
        };
        Diagram {
            kind,
            title: "t".into(),
            nodes: vec![node("a.rs", "a.rs"), node("b", "Users\nid\nemail")],
            edges: vec![DiagramEdge {
                from: "a.rs".into(),
                to: "b".into(),
                label: "total \"x\"".into(),
            }],
        }
    }

    #[test]
    fn each_diagram_kind_exports_to_its_mermaid_form() {
        let sequence = diagram(DiagramKind::Sequence).to_mermaid();
        assert_eq!(
            sequence,
            "sequenceDiagram\n    participant a_rs as a.rs\n    participant b as Users id email\n    a_rs->>b: total #quot;x#quot;\n"
        );
        let er = diagram(DiagramKind::Er).to_mermaid();
        assert!(
            er.starts_with("erDiagram\n")
                && er.contains("    b {\n        field id\n        field email\n    }\n"),
            "{er}"
        );
        assert!(diagram(DiagramKind::Class)
            .to_mermaid()
            .contains("    b <|-- a_rs\n"));
        let flow = diagram(DiagramKind::Flow).to_mermaid();
        assert!(
            flow.starts_with("flowchart TD\n    a_rs[\"a.rs\"]\n"),
            "{flow}"
        );
        assert!(flow.contains("a_rs -->|total #quot;x#quot;| b"));
        let json = serde_json::to_value(diagram(DiagramKind::Er)).unwrap();
        assert_eq!(json["kind"], "er");
    }
}
