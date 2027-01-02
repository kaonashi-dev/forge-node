//! Forge Review: one worker thread per run, `diff → pack → model → validate`,
//! with git, the pack, the transcript and SQLite outside the core lock. The
//! reviewer is an ordinary read-only agent session, read when its hook idles.

use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::collections::{BTreeMap, HashMap, HashSet};

use domain::{
    ActivityEvidence, ActivityState, AgentProfileId, AgentProviderId, FindingReaction, Hypothesis,
    ProjectId, ReviewId, ReviewRun, ReviewStage, ReviewStatus, ReviewTarget, SessionId,
    SessionKind, SessionRole, Tier, Timestamp, WorkspaceId,
};
use protocol::{DaemonEvent, ErrorCode, ProtocolError, Response};

use codebase_graph::Graph;

use crate::core::{db_err, Daemon};

const MAX_REPO_FILE_BYTES: u64 = 64 * 1024;
const MAX_REPO_PROMPT_BYTES: u64 = 16 * 1024;
const REPO_PROMPT: &str = ".forge/review/prompt.md";
const PROJECT_DOCS: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
const MAX_RULE_FILES: usize = 100;
const MAX_PRESET_FILES: usize = 50;
const MAX_REVIEWER_FILES: usize = 16;
const REVIEW_DIR: &str = ".forge/review";
const REVIEW_CONTEXT: &str = ".forge/review/context.md";
const REVIEW_SUBDIRS: [(&str, &str, usize); 3] = [
    ("rules", "md", MAX_RULE_FILES),
    ("presets", "toml", MAX_PRESET_FILES),
    ("reviewers", "md", MAX_REVIEWER_FILES),
];
/// A commit's file is read up to this, the largest budget any of them has (`context.md`'s).
const MAX_COMMIT_FILE_BYTES: u64 = 256 * 1024;
/// Changed paths a note names before it counts the rest.
const NAMED_CHANGES: usize = 5;
const MAX_FILE_TEXT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REVIEWED_BYTES: u64 = 64 * 1024 * 1024;
const KEEP_RUNS: u32 = 20;
const KEEP_DAYS: i64 = 90;
const MAX_LISTED_REVIEWS: u32 = 100;
const REVIEWER_TITLE: &str = "Forge Review";
/// A run at or above this score teaches the knowledge base its patterns.
const GOOD_SCORE: f32 = 4.0;
/// How long an idle reviewer's unparseable answer is re-read before the run
/// fails: the hook can report idle a moment before the transcript is flushed.
const ANSWER_GRACE: Duration = Duration::from_secs(2);

pub(crate) struct RunningReview {
    pub(crate) id: ReviewId,
    /// Head, base, provider, model, effort, preset, tier and instructions: a
    /// start with the same key joins this run, any other start for the
    /// workspace replaces it.
    pub(crate) key: String,
}

pub(crate) enum End {
    Cancelled,
    Failed(String),
}

impl Daemon {
    #[allow(
        clippy::too_many_arguments,
        reason = "one per StartReview field, as the request carries them"
    )]
    pub(crate) fn start_review(
        self: &Arc<Self>,
        target: ReviewTarget,
        tier: Option<Tier>,
        provider: Option<String>,
        profile_id: Option<AgentProfileId>,
        preset: Option<String>,
        instructions: Option<String>,
        options: domain::AgentLaunchOptions,
        reviewers: domain::ReviewerOptions,
    ) -> Result<Response, ProtocolError> {
        let workspace_id = target.workspace_id();
        let size = self.config().review.reviewer_count(reviewers.count);
        let parallel = size > 1 || !reviewers.hypotheses.is_empty();
        let agents = if parallel {
            review_hypotheses::count(usize::from(size), &reviewers.hypotheses)
        } else {
            1
        };
        let path = self.workspace_path(workspace_id)?;
        let config = self.config();
        let provider = provider.unwrap_or_else(|| config.review.provider.clone());
        let adaptive = config.review.adaptive_swarm
            && reviewers.count.is_none()
            && reviewers.hypotheses.is_empty()
            && parallel;
        let specialist_model =
            if parallel && provider == config.review.provider && options.model.is_none() {
                config.review.specialist_model.clone()
            } else {
                None
            };
        let mut options = if provider == config.review.provider {
            domain::AgentLaunchOptions {
                model: options.model.or_else(|| config.review.model.clone()),
                effort: options.effort.or_else(|| config.review.effort.clone()),
            }
        } else {
            options
        };
        let descriptor = self
            .lock()
            .agents
            .descriptor(&AgentProviderId::new(provider.as_str()))
            .cloned()
            .ok_or_else(|| {
                ProtocolError::invalid_request(format!("unknown provider `{provider}`"))
            })?;
        let style = descriptor.structured_review.as_ref().ok_or_else(|| {
            ProtocolError::invalid_request(format!(
                "provider `{provider}` cannot run a structured review"
            ))
        })?;
        if profile_id.is_none() && (parallel || options.effort.is_some()) {
            agents::launch_options::review_defaults(&descriptor, &mut options, || {
                self.launch_environment()
            });
        }
        agents::launch_options::validate_review(&descriptor, &options)
            .map_err(|error| ProtocolError::invalid_request(error.to_string()))?;
        if specialist_model.is_some() {
            agents::launch_options::validate_review(
                &descriptor,
                &domain::AgentLaunchOptions {
                    model: specialist_model.clone(),
                    effort: options.effort.clone(),
                },
            )
            .map_err(|error| ProtocolError::invalid_request(error.to_string()))?;
        }
        let profile = match profile_id {
            Some(id) => Some(
                self.agent_profiles()
                    .into_iter()
                    .find(|profile| profile.id == id)
                    .ok_or_else(|| ProtocolError::not_found("agent profile"))?,
            ),
            None => None,
        };
        if let Some(profile) = profile
            .as_ref()
            .filter(|p| p.provider_id.as_str() != provider)
        {
            return Err(ProtocolError::invalid_request(format!(
                "profile `{}` belongs to `{}`, not `{provider}`",
                profile.name, profile.provider_id
            )));
        }
        // A pull request's head is unknown until the worker fetches it, so its
        // slot and join key leave the head out.
        let slot = review_slot(&target);
        let (head, base_ref, branch, target_key) = match &target {
            ReviewTarget::Workspace { base, .. } => {
                let head = git_service::head_commit(&path).ok_or_else(|| {
                    ProtocolError::invalid_request("the workspace has no commit to review")
                })?;
                let base_ref = git_service::compare_base(&path, base.as_deref());
                if let (Some(base), None) = (base, &base_ref) {
                    return Err(ProtocolError::invalid_request(format!(
                        "base `{base}` does not name a commit"
                    )));
                }
                let branch = git_service::current_branch(&path).ok().flatten();
                let key = format!("{head}\0{base_ref:?}");
                (head, base_ref, branch, key)
            }
            ReviewTarget::PullRequest { base, .. } => {
                if let Some(base) = base {
                    git_service::validate_branch_name(base).map_err(|error| {
                        ProtocolError::invalid_request(format!("base `{base}`: {error}"))
                    })?;
                }
                (String::new(), None, None, format!("pr\0{base:?}"))
            }
            _ => return Err(ProtocolError::invalid_request("unsupported review target")),
        };
        let mut notes = Vec::new();
        let source = review_source(&path, &target, &head, base_ref.as_deref(), &mut notes);
        let repo = load_review_dir(
            &source,
            &self.config().review.instructions,
            &self.config().review.skills,
        );
        let undefined = review_hypotheses::undefined(&reviewers.hypotheses, &repo.specialists);
        if !undefined.is_empty() {
            let defined: Vec<&str> = repo.specialists.iter().map(|s| s.name.as_str()).collect();
            return Err(ProtocolError::invalid_request(format!(
                "unknown hypothesis {}; the built-ins and this repository's reviewers ({}) are \
                 known",
                undefined.join(", "),
                if defined.is_empty() {
                    "none".to_owned()
                } else {
                    defined.join(", ")
                }
            )));
        }
        let mut resolved = review::resolve(
            &repo.config,
            &repo.rules,
            &repo.presets,
            preset.as_deref(),
            tier,
            instructions.as_deref(),
        )
        .map_err(ProtocolError::invalid_request)?;
        notes.extend(repo.problems);
        notes.extend(resolved.notes.iter().cloned());
        match style.skill_tool.clone() {
            Some(tool) => resolved.skill_tool = tool,
            None if !resolved.skills.is_empty() => {
                notes.push(format!(
                    "review skills: provider `{provider}` cannot load skills; left out: {}",
                    resolved.skills.join(", ")
                ));
                resolved.skills.clear();
            }
            None => {}
        }
        if !resolved.skills.is_empty() {
            notes.push(format!("review skills: {}", resolved.skills.join(", ")));
        }
        if options.model.is_some() || options.effort.is_some() || profile.is_some() {
            let mut note = format!("reviewer: {provider}");
            if let Some(profile) = &profile {
                let _ = write!(note, " · {}", profile.name);
            }
            for (name, value) in [("model", &options.model), ("effort", &options.effort)] {
                if let Some(value) = value {
                    let _ = write!(note, ", {name} {value}");
                }
            }
            notes.push(note);
        }
        let mut context = read_context(&path, &source, &resolved.context, &mut notes);
        let brief = self.project_brief(self.workspace_project(workspace_id)?)?;
        if !brief.trim().is_empty() {
            notes.push("Project context: context.md".into());
            for service in brief
                .lines()
                .filter_map(|line| line.strip_prefix("Service: "))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if resolved.graph.repos.len() >= 16 {
                    notes.push(
                        "Context: further service references skipped at 16 repositories".into(),
                    );
                    break;
                }
                if !resolved.graph.repos.iter().any(|r| r == service) {
                    resolved.graph.repos.push(service.to_owned());
                }
                resolved.graph.cross_repo = true;
            }
            context.insert(0, ("kb/context.md".into(), brief.clone()));
        }
        let reference = reviewers
            .reference
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if reference.as_ref().is_some_and(|s| {
            s.len() > 512 || s.contains(['\n', '\r', '\0', '?']) || review::redact(s).1 != 0
        }) {
            return Err(ProtocolError::invalid_request("Use a spec path or ticket reference without credentials or query parameters (512 bytes max)"));
        }
        let target_key = format!("{target_key}\0{reference:?}\0{brief}");
        drop(source);
        let target_key = format!(
            "{target_key}\0{adaptive}\0{specialist_model:?}\0{}",
            config.review.verify_findings
        );
        let key = format!(
            "{target_key}\0{provider}\0{:?}\0{:?}\0{}\0{:?}\0{}\0{:?}\0{parallel}\0{size}\0{:?}\0{:?}",
            options.model,
            options.effort,
            resolved.preset,
            resolved.tier,
            resolved.instructions,
            resolved.skills,
            reviewers.hypotheses,
            profile_id
        );
        let max_workers = self.config().review.max_parallel_reviews.max(1);

        let id = ReviewId::new();
        {
            let mut inner = self.lock();
            match inner.reviews_running.get(&slot) {
                Some(running)
                    if running.key == key && !inner.review_cancel.contains(&running.id) =>
                {
                    return Ok(Response::ReviewStarted {
                        review_id: running.id,
                    });
                }
                // A superseded worker lives on until it sees its cancel, so it still counts.
                _ if inner.review_workers >= max_workers => {
                    return Err(ProtocolError::conflict(format!(
                        "{max_workers} reviews are already running"
                    )));
                }
                Some(running) => {
                    let superseded = running.id;
                    inner.review_cancel.insert(superseded);
                    crate::actions::run::wake_waiters(&mut inner);
                }
                None => {}
            }
            inner
                .reviews_running
                .insert(slot.clone(), RunningReview { id, key });
            inner.review_workers += 1;
        }

        let run = ReviewRun {
            id,
            workspace_id,
            target,
            head_oid: head,
            base_oid: None,
            tier: resolved.tier,
            preset: resolved.preset.clone(),
            provider: provider.clone(),
            status: ReviewStatus::Queued,
            stage: None,
            summary: String::new(),
            score: None,
            verdict: None,
            error: None,
            session_id: None,
            coverage: domain::Coverage {
                notes,
                ..domain::Coverage::default()
            },
            created_at: Timestamp::now(),
            finished_at: None,
            branch,
            tree_oid: None,
            diagrams: Vec::new(),
            auto_approvable: false,
            reviewers: u8::try_from(agents).unwrap_or(1),
            schema_version: if parallel {
                domain::SchemaVersion::V2
            } else {
                domain::SchemaVersion::V1
            },
            sandbox_run_id: None,
        };
        let request = domain::ReviewRequest {
            tier,
            preset,
            instructions,
            options: options.clone(),
            reviewers: domain::ReviewerOptions {
                reference: reference.clone(),
                count: (!adaptive).then_some(size),
                hypotheses: reviewers.hypotheses,
            },
            profile_id,
        };
        if let Err(error) = self.review_store.insert_requested_run(&run, &request) {
            self.release_review(&slot, id);
            return Err(db_err(error));
        }
        self.registry.broadcast_domain(DaemonEvent::ReviewUpdated {
            run: Box::new(run.clone()),
        });

        let daemon = Arc::clone(self);
        let mut queued = run.clone();
        let launch = Launch {
            router: config.review.router.clone(),
            adaptive,
            specialist_model,
            verify: config.review.verify_findings,
            reference,
            provider,
            printed: style.prints_answer(),
            options,
            parallel: parallel.then(|| (usize::from(size), request.reviewers.hypotheses.clone())),
            specialists: repo.specialists,
            profile: profile_id,
        };
        std::thread::Builder::new()
            .name("forge-review".into())
            .spawn(move || daemon.run_review(run, path, launch, base_ref, &resolved, &context))
            .map_err(|error| {
                self.release_review(&slot, id);
                queued.status = ReviewStatus::Failed;
                queued.error = Some(format!("cannot start the review: {error}"));
                self.finish_review(&mut queued);
                ProtocolError::new(ErrorCode::IoError, format!("cannot start review: {error}"))
            })?;
        Ok(Response::ReviewStarted { review_id: id })
    }

    pub(crate) fn cancel_review(&self, review_id: ReviewId) -> Result<Response, ProtocolError> {
        let running = {
            let mut inner = self.lock();
            let running = inner.reviews_running.values().any(|r| r.id == review_id);
            if running {
                inner.review_cancel.insert(review_id);
                crate::actions::run::wake_waiters(&mut inner);
            }
            running
        };
        if !running && self.review_store.get(review_id).map_err(db_err)?.is_none() {
            return Err(ProtocolError::not_found("review"));
        }
        Ok(Response::Ack)
    }

    pub(crate) fn get_review(&self, review_id: ReviewId) -> Result<Response, ProtocolError> {
        let (run, findings) = self
            .review_store
            .get(review_id)
            .map_err(db_err)?
            .ok_or_else(|| ProtocolError::not_found("review"))?;
        let (previous, resolved) = match self.previous_review(&run) {
            Some((previous, before)) => (
                Some(previous.id),
                review::resolved(&before, &findings, &run.coverage.withheld),
            ),
            None => (None, Vec::new()),
        };
        Ok(Response::Review {
            run: Box::new(run),
            findings,
            resolved,
            previous,
        })
    }

    /// The newest completed run of `run`'s lineage created before it, with its
    /// findings; `None` for a run that has not completed.
    fn previous_review(&self, run: &ReviewRun) -> Option<(ReviewRun, Vec<domain::Finding>)> {
        if run.status != ReviewStatus::Completed {
            return None;
        }
        let runs = self
            .review_store
            .list(run.workspace_id, MAX_LISTED_REVIEWS)
            .inspect_err(|error| tracing::warn!(%error, "could not list reviews for lineage"))
            .ok()?;
        let previous = runs.into_iter().find(|other| {
            other.id != run.id
                && other.status == ReviewStatus::Completed
                && other.created_at < run.created_at
                && review::same_lineage(run, other)
        })?;
        self.review_store
            .get(previous.id)
            .inspect_err(|error| tracing::warn!(%error, "could not read the previous review"))
            .ok()
            .flatten()
    }

    pub(crate) fn list_reviews(
        &self,
        workspace_id: WorkspaceId,
        limit: u32,
    ) -> Result<Response, ProtocolError> {
        let runs = self
            .review_store
            .list(workspace_id, limit.min(MAX_LISTED_REVIEWS))
            .map_err(db_err)?;
        Ok(Response::Reviews(runs))
    }

    fn review_reference(
        &self,
        repo: &Path,
        reference: &str,
        ignore: &[String],
        notes: &mut Vec<String>,
    ) -> Result<String, End> {
        let github = reference
            .strip_prefix("https://")
            .and_then(|s| s.split_once('/'))
            .is_some_and(|(host, path)| {
                (host == "github.com"
                    || self
                        .config()
                        .github
                        .enterprise_hosts
                        .iter()
                        .any(|h| h == host))
                    && path.contains("/issues/")
            });
        if github
            || reference
                .strip_prefix('#')
                .is_some_and(|s| s.parse::<u64>().is_ok())
        {
            return git_service::issue_markdown(&self.github_cli(), repo, reference)
                .map_err(|e| End::Failed(format!("Could not read selected issue: {e}")));
        }
        if reference.starts_with("https://")
            || reference.rsplit_once('-').is_some_and(|(key, n)| {
                key.chars().all(|c| c.is_ascii_alphanumeric()) && n.parse::<u64>().is_ok()
            })
        {
            notes.push(format!(
                "Ticket {reference}: reference only; Forge did not fetch its contents"
            ));
            return Ok("Ticket reference only. Do not assume acceptance criteria without reading the ticket.".into());
        }
        if !reference.ends_with(".md")
            || Path::new(reference).is_absolute()
            || reference.split('/').any(|c| c == ".." || c == ".git")
            || review::excluded_path(reference, ignore)
        {
            return Err(End::Failed(
                "Expected a checkout-relative .md file, #issue, HTTPS URL or ticket key".into(),
            ));
        }
        read_repo_file(repo, reference, 64 * 1024)
            .map_err(End::Failed)?
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| End::Failed(format!("Missing or empty spec: {reference}")))
    }

    pub(crate) fn get_review_config(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Response, ProtocolError> {
        let path = self.workspace_path(workspace_id)?;
        let project = self.workspace_project(workspace_id)?;
        let feedback = self.review_store.feedback(project).map_err(db_err)?;
        let repo = load_review_dir(
            &ReviewSource::Checkout(&path),
            &self.config().review.instructions,
            &self.config().review.skills,
        );
        let (default_preset, note) = review::default_preset(&repo.config, &repo.presets);
        let mut errors = repo.problems;
        errors.extend(note);
        Ok(Response::ReviewConfig(domain::ReviewSettings {
            context: self.project_brief(project)?,
            default_preset,
            presets: repo
                .presets
                .into_iter()
                .map(|preset| domain::ReviewPreset {
                    id: preset.id,
                    name: preset.name,
                    detail: preset.detail,
                    tier: preset.tier,
                })
                .collect(),
            rules: repo
                .rules
                .into_iter()
                .map(|rule| domain::ReviewRule {
                    id: rule.id,
                    title: rule.title,
                    severity: rule.severity,
                    category: rule.category,
                    scope: rule.scope,
                    enabled: rule.enabled,
                })
                .collect(),
            errors,
            suppressions: review::suppressions(&feedback, unix_now()),
            reviewers: repo
                .specialists
                .into_iter()
                .map(|specialist| specialist.name)
                .collect(),
            skills: repo.config.skills,
        }))
    }

    pub(crate) fn get_review_diff(&self, review_id: ReviewId) -> Result<Response, ProtocolError> {
        let (run, _) = self
            .review_store
            .get(review_id)
            .map_err(db_err)?
            .ok_or_else(|| ProtocolError::not_found("review"))?;
        let no_diff = || ProtocolError::invalid_request("the review has no diff yet");
        if run.head_oid.is_empty() {
            return Err(no_diff());
        }
        let path = self.workspace_path(run.workspace_id)?;
        let context = git_service::DIFF_CONTEXT_LINES;
        let (base, head) = match &run.target {
            ReviewTarget::PullRequest { .. } => (
                run.base_oid.as_deref().ok_or_else(no_diff)?,
                run.head_oid.as_str(),
            ),
            _ => (
                run.base_oid.as_deref().unwrap_or(&run.head_oid),
                run.tree_oid.as_deref().ok_or_else(|| {
                    ProtocolError::invalid_request("the reviewed working tree was not kept")
                })?,
            ),
        };
        if !git_service::object_exists(&path, head) {
            return Err(ProtocolError::invalid_request(
                "the reviewed tree is no longer in the repository",
            ));
        }
        let diff = git_service::commit_range_diff(&path, base, head, context)
            .map_err(crate::core::git_err)?;
        Ok(Response::WorkspaceDiff(domain::WorkspaceDiff {
            workspace_id: run.workspace_id,
            branch: diff.branch,
            files: diff.files.into_iter().map(crate::core::diff_file).collect(),
            truncated: diff.truncated,
        }))
    }

    /// One kind of diagram for the range a run reviewed, drawn again from the
    /// current graph and never stored.
    pub(crate) fn get_review_diagram(
        &self,
        review_id: ReviewId,
        kind: domain::DiagramKind,
    ) -> Result<Response, ProtocolError> {
        let (run, _) = self
            .review_store
            .get(review_id)
            .map_err(db_err)?
            .ok_or_else(|| ProtocolError::not_found("review"))?;
        let Response::WorkspaceDiff(diff) = self.get_review_diff(review_id)? else {
            return Err(ProtocolError::invalid_request("the review has no diff"));
        };
        let path = self.workspace_path(run.workspace_id)?;
        let project = self.workspace_project(run.workspace_id)?;
        let graph = self
            .loaded_graph(project)
            .map_err(db_err)?
            .map_or_else(Arc::default, |held| Arc::clone(held.graph()));
        let files: Vec<domain::DiffFile> = diff
            .files
            .into_iter()
            .filter(|file| !file.binary && !file.truncated)
            .collect();
        let read: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        let mut texts = reviewed_texts(&path, &run, &read);
        let graph = if matches!(run.target, ReviewTarget::PullRequest { .. }) {
            let ignore = repo_config(&path).ignore;
            Arc::new(head_overlay(&graph, &files, &texts, &ignore, &run.head_oid))
        } else {
            graph
        };
        let changed: Vec<diagram_gen::ChangedFile> = files
            .into_iter()
            .map(|file| diagram_gen::ChangedFile {
                text: texts.remove(&file.path),
                path: file.path,
                patch: file.patch,
            })
            .collect();
        Ok(Response::ReviewDiagram(diagram_gen::generate_kind(
            &changed, &graph, kind,
        )))
    }

    pub(crate) fn set_finding_feedback(
        &self,
        review_id: ReviewId,
        finding_id: u32,
        reaction: Option<FindingReaction>,
    ) -> Result<Response, ProtocolError> {
        let (run, findings) = self
            .review_store
            .get(review_id)
            .map_err(db_err)?
            .ok_or_else(|| ProtocolError::not_found("review"))?;
        let project = self.workspace_project(run.workspace_id)?;
        let finding = findings
            .iter()
            .find(|finding| finding.id == finding_id)
            .ok_or_else(|| ProtocolError::not_found("finding"))?;
        match reaction {
            Some(reaction) => self
                .review_store
                .set_feedback(project, review_id, finding, reaction),
            None => self.review_store.clear_feedback(review_id, finding_id),
        }
        .map_err(db_err)?;
        Ok(Response::Ack)
    }

    pub(crate) fn set_finding_decision(
        &self,
        review_id: ReviewId,
        finding_id: u32,
        decision: Option<domain::FindingDecision>,
        reason: Option<&str>,
    ) -> Result<Response, ProtocolError> {
        if let Some(reason) = reason {
            if decision != Some(domain::FindingDecision::FalsePositive) {
                return Err(ProtocolError::invalid_request(
                    "only a false positive can have a reason",
                ));
            }
            if reason.len() > domain::MAX_DECISION_REASON_BYTES {
                return Err(ProtocolError::invalid_request(
                    "a reason can be at most 1024 bytes",
                ));
            }
        }
        let (mut run, mut findings) = self
            .review_store
            .get(review_id)
            .map_err(db_err)?
            .ok_or_else(|| ProtocolError::not_found("review"))?;
        let project = self.workspace_project(run.workspace_id)?;
        let finding = findings
            .iter_mut()
            .find(|finding| finding.id == finding_id)
            .ok_or_else(|| ProtocolError::not_found("finding"))?;
        let standing = finding.is_standing();
        match decision {
            Some(value) => self
                .review_store
                .set_decision(project, review_id, finding, value, reason),
            None => self.review_store.clear_decision(review_id, finding_id),
        }
        .map_err(db_err)?;
        finding.decision = decision;
        if standing != finding.is_standing() && run.score.is_some() {
            let settings = self.auto_approve_settings(run.workspace_id);
            rescore(&mut run, &findings, &settings);
            self.publish_review(&run);
        }
        Ok(Response::Ack)
    }

    pub(crate) fn clear_review_suppression(
        &self,
        workspace_id: WorkspaceId,
        suppression: &domain::ReviewSuppression,
    ) -> Result<Response, ProtocolError> {
        let project = self.workspace_project(workspace_id)?;
        let restored = self
            .review_store
            .clear_suppression(project, suppression)
            .map_err(db_err)?;
        for review_id in restored {
            match self.review_store.get(review_id) {
                Ok(Some((mut run, findings))) if run.score.is_some() => {
                    rescore(
                        &mut run,
                        &findings,
                        &self.auto_approve_settings(workspace_id),
                    );
                    self.publish_review(&run);
                }
                Ok(_) => {}
                Err(error) => tracing::warn!(%review_id, %error, "could not rescore a review"),
            }
        }
        Ok(Response::Ack)
    }

    pub(crate) fn review_stats(
        &self,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<Response, ProtocolError> {
        let project = workspace_id
            .map(|ws| self.workspace_project(ws))
            .transpose()?;
        let rows = self.review_store.stats_rows(workspace_id).map_err(db_err)?;
        let ids: HashSet<String> = rows.iter().map(|row| row.id.clone()).collect();
        let sandboxes: Vec<(String, bool)> = self
            .review_store
            .linked_sandbox_runs()
            .map_err(db_err)?
            .into_iter()
            .filter(|(review, _)| ids.contains(review))
            .collect();
        let answered = self
            .graphs
            .answered
            .load(std::sync::atomic::Ordering::Relaxed);
        let rebuilds = self
            .graphs
            .rebuilds
            .load(std::sync::atomic::Ordering::Relaxed);
        let parallel: Vec<&persistence::repositories::reviews::StatsRow> =
            rows.iter().filter(|row| row.reviewers > 1).collect();
        Ok(Response::ReviewStats(domain::ReviewStats {
            runs: u32::try_from(rows.len()).unwrap_or(u32::MAX),
            latency: [Tier::Quick, Tier::Standard, Tier::Deep]
                .into_iter()
                .filter_map(|tier| {
                    let mut seconds: Vec<i64> = rows
                        .iter()
                        .filter(|row| row.tier == tier)
                        .map(|row| row.seconds.max(0))
                        .collect();
                    seconds.sort_unstable();
                    (!seconds.is_empty()).then(|| domain::TierLatency {
                        tier,
                        runs: u32::try_from(seconds.len()).unwrap_or(u32::MAX),
                        p50_secs: percentile(&seconds, 50),
                        p95_secs: percentile(&seconds, 95),
                    })
                })
                .collect(),
            graph_hit_rate: rate(answered, answered + rebuilds),
            hypothesis_coverage: rate(
                parallel
                    .iter()
                    .map(|row| u64::from(row.hypotheses_found))
                    .sum(),
                parallel.iter().map(|row| u64::from(row.reviewers)).sum(),
            ),
            reachability_rate: rate(
                rows.iter().map(|row| u64::from(row.reachable)).sum(),
                rows.iter().map(|row| u64::from(row.proposed)).sum(),
            ),
            late_rate: {
                let compared = rows.iter().filter(|row| row.late.is_some());
                rate(
                    compared
                        .clone()
                        .filter_map(|row| row.late)
                        .map(u64::from)
                        .sum(),
                    compared.map(|row| u64::from(row.new_findings)).sum(),
                )
            },
            kb_hit_rate: rate(
                rows.iter().filter(|row| row.cites_kb).count() as u64,
                rows.len() as u64,
            ),
            sandbox_checks_failure_rate: rate(
                sandboxes.iter().filter(|(_, failed)| *failed).count() as u64,
                sandboxes.len() as u64,
            ),
            kb_bytes: self.review_store.kb_bytes(project).map_err(db_err)?,
        }))
    }

    fn auto_approve_settings(&self, workspace_id: WorkspaceId) -> review::AutoApprove {
        self.workspace_path(workspace_id)
            .map(|path| repo_config(&path).auto_approve)
            .unwrap_or_default()
    }

    pub(crate) fn workspace_project(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<ProjectId, ProtocolError> {
        self.lock()
            .workspaces
            .get(&workspace_id)
            .map(|ws| ws.project_id)
            .ok_or_else(|| ProtocolError::not_found("workspace"))
    }

    fn run_review(
        self: Arc<Self>,
        mut run: ReviewRun,
        path: PathBuf,
        launch: Launch,
        base_ref: Option<String>,
        resolved: &review::Resolved,
        context: &[(String, String)],
    ) {
        let guard = ReviewGuard {
            daemon: Arc::clone(&self),
            slot: review_slot(&run.target),
            review_id: run.id,
        };
        let pack_dir = PackDir(packs_root(&self.forge_paths().home).join(run.id.to_string()));
        run.status = ReviewStatus::Running;
        let stages = Stages {
            path: &path,
            launch: &launch,
            base_ref,
            resolved,
            context,
            pack_dir: &pack_dir.0,
        };
        // A panic is a failed run, not one left `Running` until the next restart.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.review_stages(&mut run, stages)
        }))
        .unwrap_or_else(|_| Err(End::Failed("the review worker crashed".into())));
        let (outcome, patterns) = match outcome {
            Ok((findings, patterns)) => (Ok(findings), patterns),
            Err(end) => (Err(end), Vec::new()),
        };
        // Before the pack goes: the reviewer was given it with `--add-dir`.
        if let Some(session_id) = run.session_id {
            self.stop_reviewer(session_id);
        }
        self.settle_review(&mut run, outcome, Some(&path));
        if run.status == ReviewStatus::Completed
            && run.score.is_some_and(|score| score >= GOOD_SCORE)
        {
            if let Ok(project) = self.workspace_project(run.workspace_id) {
                self.remember_patterns(project, &patterns);
            }
        }
        if let ReviewTarget::PullRequest { number, .. } = &run.target {
            // `GetReviewDiff` reads the range by oid; once unreachable, a `git gc` may prune it.
            if let Err(error) =
                git_service::delete_pull_request_refs(&path, *number, &run.id.to_string())
            {
                tracing::warn!(%error, "could not delete a review's pull-request refs");
            }
        }
        drop(pack_dir);
        drop(guard);
        self.finish_review(&mut run);
        crate::actions::run::wake_waiters(&mut self.lock());
        let cutoff = time::OffsetDateTime::now_utc() - time::Duration::days(KEEP_DAYS);
        if let Err(error) =
            self.review_store
                .prune(run.workspace_id, KEEP_RUNS, Timestamp::from_offset(cutoff))
        {
            tracing::warn!(%error, "could not prune old reviews");
        }
        self.prune_kb();
    }

    /// A cancel that arrived while the answer was validated still wins, and
    /// no findings are saved for it.
    pub(crate) fn settle_review(
        &self,
        run: &mut ReviewRun,
        outcome: Result<Vec<domain::Finding>, End>,
        repo: Option<&Path>,
    ) {
        let cancelled = self.lock().review_cancel.contains(&run.id);
        match outcome {
            Ok(_) | Err(End::Cancelled) if cancelled => {
                run.status = ReviewStatus::Cancelled;
                run.score = None;
                run.verdict = None;
            }
            Ok(mut findings) => {
                // `previous_review` only looks back from a completed run.
                run.status = ReviewStatus::Completed;
                if let Some((previous, before)) = self.previous_review(run) {
                    review::mark_lineage(&mut findings, &before);
                    run.coverage.late =
                        repo.and_then(|repo| late_findings(repo, &previous, run, &findings));
                }
                if let Err(error) = self.review_store.insert_findings(run.id, &findings) {
                    run.status = ReviewStatus::Failed;
                    run.error = Some(format!("could not save the findings: {error}"));
                }
            }
            Err(End::Cancelled) => run.status = ReviewStatus::Cancelled,
            Err(End::Failed(error)) => {
                run.status = ReviewStatus::Failed;
                run.error = Some(error);
            }
        }
    }

    fn review_stages(
        self: &Arc<Self>,
        run: &mut ReviewRun,
        Stages {
            path,
            launch,
            base_ref,
            resolved,
            context,
            pack_dir,
        }: Stages<'_>,
    ) -> Result<(Vec<domain::Finding>, Vec<String>), End> {
        let budget_ends = Instant::now() + answer_budget(self.config().review.timeout_secs);
        self.review_stage(run, ReviewStage::Diff)?;
        let pull_request = match &run.target {
            ReviewTarget::PullRequest { number, base, .. } => Some((*number, base.clone())),
            _ => None,
        };
        let (merge, base_ref, diff, commits, described) = match pull_request.clone() {
            Some((number, base)) => self.pull_request_diff(run, path, number, base)?,
            None => {
                let merge = base_ref.as_ref().and_then(|base| {
                    git_service::merge_base(path, &[base.clone(), run.head_oid.clone()])
                });
                if merge.is_none() {
                    run.coverage
                        .notes
                        .push("no base branch found; reviewed the uncommitted changes only".into());
                }
                let diff = git_service::working_tree_diff(
                    path,
                    merge.as_deref(),
                    git_service::DIFF_CONTEXT_LINES,
                )
                .map_err(|error| End::Failed(format!("git diff failed: {error}")))?;
                let commits = merge
                    .as_deref()
                    .map(|merge| git_service::commits_since(path, merge).0)
                    .unwrap_or_default();
                run.tree_oid = snapshot(path, &diff, pack_dir)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "could not snapshot the reviewed working tree");
                    })
                    .ok();
                if run.tree_oid.is_none() {
                    run.coverage
                        .notes
                        .push("the reviewed working tree was not kept for a later diff".into());
                }
                let described = self.branch_pull_request(path, run.workspace_id);
                if let Some((number, _)) = &described {
                    run.coverage.notes.push(format!(
                        "intent: the checkout's branch is open as pull request #{number}"
                    ));
                }
                (
                    merge,
                    base_ref,
                    diff,
                    commits,
                    described.map(|(_, described)| described),
                )
            }
        };
        run.base_oid.clone_from(&merge);
        if diff.files.is_empty() {
            return Err(End::Failed(
                "nothing to review: there are no changes".into(),
            ));
        }
        let head = if pull_request.is_some() {
            run.head_oid.as_str()
        } else {
            "HEAD"
        };
        let approved = match &run.target {
            ReviewTarget::Workspace { workspace_id, .. } => {
                crate::spec_runs::approved_for(self, *workspace_id)
            }
            _ => None,
        };
        if let Some(approved) = &approved {
            run.coverage.notes.push(format!(
                "intent: the approved spec of spec run \"{}\"",
                approved.run_name
            ));
        }
        let (intent, references) = stated_intent(
            path,
            merge.as_deref(),
            head,
            approved.as_ref().map(|approved| approved.prose.as_str()),
            described.as_ref(),
            &mut run.coverage.notes,
        );
        let mut references = references;
        // `gh` is handed only hosts Forge may log into; an issue elsewhere is a plain link.
        let github = self.config().github.clone();
        let (issues, elsewhere): (Vec<String>, Vec<String>) =
            references.issues.drain(..).partition(|issue| {
                issue.starts_with('#')
                    || issue
                        .strip_prefix("https://")
                        .and_then(|rest| rest.split('/').next())
                        .is_some_and(|host| {
                            host == "github.com"
                                || github.enterprise_hosts.iter().any(|h| h == host)
                        })
            });
        references.others.extend(elsewhere);
        let linked = linked_issues(&self.github_cli(), path, &issues, &mut run.coverage.notes);
        if !linked.is_empty() || !references.others.is_empty() {
            run.coverage.notes.push(format!(
                "linked: {} issue(s) read, {} link(s) mentioned and not read",
                linked.len(),
                references.others.len()
            ));
        }
        let intent = if let Some(reference) = &launch.reference {
            let document =
                self.review_reference(path, reference, &resolved.ignore, &mut run.coverage.notes)?;
            Some(review::intent::attach(intent, reference, &document))
        } else {
            intent
        };
        let commits: Vec<domain::CommitLine> =
            commits.into_iter().map(crate::core::commit_line).collect();
        let files: Vec<domain::DiffFile> =
            diff.files.into_iter().map(crate::core::diff_file).collect();

        let mut resolved = resolved.clone();
        if resolved.auto_tier {
            resolved.tier = review::auto_tier(&files);
            run.coverage
                .notes
                .push(format!("tier auto: {}", resolved.tier.name()));
        }
        run.tier = resolved.tier;
        let resolved = &resolved;
        let graph = if resolved.graph.enabled {
            match self
                .workspace_project(run.workspace_id)
                .map_err(|e| e.to_string())
                .and_then(|project| self.refresh_graph(project, path, &resolved.ignore, false))
            {
                Ok((graph, stats)) => {
                    run.coverage.notes.extend(stats.notes);
                    Some(graph)
                }
                Err(error) => {
                    run.coverage
                        .notes
                        .push(format!("codebase graph unavailable: {error}"));
                    None
                }
            }
        } else {
            None
        };

        self.review_stage(run, ReviewStage::Pack)?;
        let meta = review::PackMeta {
            head_oid: run.head_oid.clone(),
            base_oid: merge,
            base_ref: base_ref.unwrap_or_else(|| "HEAD".into()),
            pull_request: pull_request.as_ref().map(|(number, _)| *number),
            intent,
        };
        let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
        let rules = review::in_scope(&resolved.rules, &paths);
        // A v7 uuid starts with its timestamp; its tail is the random part.
        let uuid = SessionId::new().as_uuid().simple().to_string();
        let nonce = &uuid[uuid.len() - 12..];
        let (mut pack, mut coverage) =
            review::build_pack(&meta, &commits, &files, resolved, &rules, context, nonce);
        let kb_budget = review::TierCaps::of(resolved.tier).kb_bytes;
        let mut kb = if kb_budget > 0 && resolved.kb_enabled && self.config().review.kb_enabled {
            self.workspace_project(run.workspace_id)
                .map(|project| self.kb_excerpts(project, &coverage.included, kb_budget))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if kb_budget > 0
            && resolved.kb_enabled
            && self.config().review.kb_enabled
            && !coverage.included.is_empty()
        {
            let mut args = vec![
                "--literal-pathspecs",
                "log",
                "-8",
                "--format=%h %s",
                "-i",
                "--extended-regexp",
                "--grep=^(revert|hotfix|incident|fix[:( ])",
                "--",
            ];
            args.extend(coverage.included.iter().map(String::as_str));
            match git_service::run_git(Some(path), &args) {
                Ok(output) if output.success() && !output.truncated => {
                    let mut history = output.stdout;
                    if history.len() > 4096 {
                        let mut cut = 4096;
                        while !history.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        history.truncate(cut);
                        coverage.notes.push("KB: history cut at 4 KiB".into());
                    }
                    if !history.is_empty() {
                        kb.insert(0, ("git-history".into(),format!("Local fixes and reverts touching these paths. Check for regressions; subjects are not proof.\n{history}")));
                    }
                }
                _ => coverage
                    .notes
                    .push("KB: local history unavailable or over budget".into()),
            }
        }
        let read: Vec<&str> = files
            .iter()
            .filter(|file| !file.binary && !coverage.excluded.contains(&file.path))
            .map(|file| file.path.as_str())
            .collect();
        let texts = reviewed_texts(path, run, &read);
        let graph = match graph {
            Some(graph) if pull_request.is_some() => Some(Arc::new(head_overlay(
                &graph,
                &files,
                &texts,
                &resolved.ignore,
                &run.head_oid,
            ))),
            graph => graph,
        };
        let changed_functions = graph
            .as_deref()
            .map(|graph| crate::graph::changed_functions(graph, &files, &coverage.included))
            .unwrap_or_default();
        let cross_repo = match graph.as_deref() {
            Some(_)
                if review::TierCaps::of(resolved.tier).cross_repo_bytes > 0
                    && resolved.graph.cross_repo
                    && self.config().review.cross_repo_enabled =>
            {
                self.cross_repo_signatures(
                    path,
                    &resolved.graph.repos,
                    &changed_functions,
                    &mut coverage.notes,
                )
            }
            _ => Vec::new(),
        };
        let runtime = if resolved.tier == Tier::Deep && self.config().review.sandbox_checks {
            let mut impacted = paths;
            impacted.extend(
                changed_functions
                    .iter()
                    .flat_map(|f| f.callers.iter().map(|n| n.path.as_str())),
            );
            impacted.sort_unstable();
            impacted.dedup();
            self.review_sandbox(
                run,
                path,
                &impacted,
                pull_request.is_some(),
                budget_ends,
                &mut coverage.notes,
            )
        } else {
            if resolved.tier == Tier::Deep {
                coverage.notes.push("Runtime not verified: enable [review] sandbox_checks and configure .forge/review/checks.toml for app smoke tests and regression tests.".into());
            }
            Vec::new()
        };
        let scope = described
            .as_ref()
            .and_then(|described| review::acknowledged_scope(&described.body))
            .map(|scope| (scope, "the pull request's description"))
            .or_else(|| {
                review::acknowledged_scope(&resolved.instructions)
                    .map(|scope| (scope, "the review's instructions"))
            })
            .or_else(|| {
                approved
                    .as_ref()
                    .and_then(|approved| review::acknowledged_scope(&approved.prose))
                    .map(|scope| (scope, "the approved spec"))
            });
        if let Some((scope, source)) = &scope {
            coverage.notes.push(format!(
                "acknowledged scope: {} bytes from {source}; the features it lists are not reported missing",
                scope.len()
            ));
        }
        let scope = scope.map(|(scope, _)| review::redact(&scope).0);
        let extras = review::Extras {
            graph: changed_functions,
            kb,
            cross_repo,
            runtime,
            scope: scope.clone(),
            linked,
            referenced: references.others,
        };
        let (blocks, prompt_blocks) = review::blocks(&extras, resolved.tier, nonce, &mut coverage);
        pack.push_str(&blocks);
        coverage.acknowledged_scope = scope;
        let audits_intent = review_hypotheses::audits_intent(resolved, coverage.intent.is_some());
        coverage
            .notes
            .splice(0..0, std::mem::take(&mut run.coverage.notes));
        run.coverage = coverage;
        let included: Vec<domain::DiffFile> = match launch.parallel {
            Some(_) => files
                .iter()
                .filter(|file| run.coverage.included.contains(&file.path))
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        run.coverage.hypotheses = launch
            .parallel
            .as_ref()
            .map(|(size, explicit)| {
                review_hypotheses::select(
                    *size,
                    explicit,
                    &included,
                    audits_intent,
                    approved
                        .as_ref()
                        .map_or(&[][..], |approved| &approved.risks),
                    &launch.specialists,
                )
            })
            .unwrap_or_default();
        let mut routing = review_hypotheses::router::Routing::default();
        if launch.router.enabled {
            if let Some(request) = review_hypotheses::router::Request::new(
                &run.coverage.hypotheses,
                &included,
                &launch.specialists,
            ) {
                let prompt = request.prompt(meta.intent.as_ref(), &extras.graph);
                let result = self
                    .rank_risks(launch, run.id, prompt, budget_ends)
                    .and_then(|answer| request.parse(&answer).ok_or("invalid recommendation"));
                if self.lock().review_cancel.contains(&run.id) {
                    return Err(End::Cancelled);
                }
                match result {
                    Ok(chosen) => {
                        routing = chosen;
                        run.coverage.hypotheses = std::mem::take(&mut routing.choices);
                    }
                    Err(reason) => run.coverage.notes.push(format!(
                        "Review router: {reason}; used diff signals and default order"
                    )),
                }
            }
        }
        if launch.adaptive && resolved.tier == Tier::Quick && run.coverage.truncated.is_empty() {
            run.coverage
                .hypotheses
                .retain(|choice| choice.reason != domain::HypothesisChoice::DEFAULT_ORDER);
            run.reviewers = u8::try_from(run.coverage.hypotheses.len()).unwrap_or(1);
            run.coverage.notes.push(format!(
                "Adaptive swarm: {} reviewers for intent, rules and diff risks",
                run.reviewers
            ));
        }
        let hypotheses: Vec<Hypothesis> = run
            .coverage
            .hypotheses
            .iter()
            .map(|choice| choice.hypothesis.clone())
            .collect();
        let pack_file = pack_dir.join("pack.md");
        create_pack_dir(pack_dir)
            .and_then(|()| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&pack_file)
            })
            .and_then(|mut file| file.write_all(pack.as_bytes()))
            .map_err(|error| End::Failed(format!("could not write the review pack: {error}")))?;

        self.review_stage(run, ReviewStage::Model)?;
        let mut reviewers = Reviewers {
            daemon: self,
            sessions: Vec::new(),
        };
        let names_skills = !resolved.skills.is_empty();
        let mut outputs: Vec<(Option<Hypothesis>, Result<review::ReviewOutput, String>)> =
            Vec::new();
        if hypotheses.is_empty() {
            let transcript = SessionId::new().as_uuid().to_string();
            let prompt = review::prompt(resolved, &pack_file, nonce) + &prompt_blocks;
            let session_id = self.launch_reviewer(
                run.workspace_id,
                launch,
                REVIEWER_TITLE.into(),
                prompt,
                domain::StructuredReview {
                    session_id: transcript.clone(),
                    add_dir: pack_dir.to_path_buf(),
                    slice: None,
                },
            )?;
            reviewers.sessions.push(session_id);
            run.session_id = Some(session_id);
            self.publish_review(run);
            // Read after the launch: the launch is what resolves the login-shell environment.
            let answer = Answer {
                transcript: &transcript,
                printed: launch.printed.then_some(pack_dir),
                provider: &launch.provider,
                config_dir: self.reviewer_config_dir(launch),
                skills: names_skills,
            };
            let answered = self.await_answer(run.id, session_id, path, &answer)?;
            if names_skills {
                run.coverage.notes.extend(unloaded_skills(
                    &resolved.skills,
                    &answered.loaded_skills,
                    "the reviewer",
                ));
            }
            outputs.push((None, Ok(answered.output)));
        } else {
            let mut plan = review_hypotheses::plan(&hypotheses, &included, &launch.specialists);
            routing.focus(&mut plan);
            let mut agents = Vec::new();
            for spec in &plan.agents {
                let name = spec.hypothesis.name();
                let slice = pack_dir.join(format!("slice-{name}.md"));
                write_private(&slice, &review_hypotheses::slice_file(spec, nonce)).map_err(
                    |error| End::Failed(format!("could not write the slice for {name}: {error}")),
                )?;
                let transcript = SessionId::new().as_uuid().to_string();
                let prompt = review_hypotheses::prompt(
                    resolved,
                    &pack_file,
                    &slice,
                    spec,
                    nonce,
                    &hypotheses,
                ) + &prompt_blocks;
                let mut agent_launch = launch.clone();
                if !matches!(
                    spec.hypothesis,
                    Hypothesis::Correctness | Hypothesis::IntentGap
                ) {
                    if let Some(model) = &launch.specialist_model {
                        agent_launch.options.model = Some(model.clone());
                        run.coverage.notes.push(format!("{name} model: {model}"));
                    }
                }
                match self.launch_reviewer(
                    run.workspace_id,
                    &agent_launch,
                    format!("{REVIEWER_TITLE} · {name}"),
                    prompt,
                    domain::StructuredReview {
                        session_id: transcript.clone(),
                        add_dir: pack_dir.to_path_buf(),
                        slice: Some(slice),
                    },
                ) {
                    Ok(session) => {
                        reviewers.sessions.push(session);
                        agents.push((spec.hypothesis.clone(), session, transcript));
                    }
                    Err(End::Failed(error)) => {
                        outputs.push((Some(spec.hypothesis.clone()), Err(error)));
                    }
                    Err(End::Cancelled) => return Err(End::Cancelled),
                }
            }
            run.session_id = agents.first().map(|(_, session, _)| *session);
            self.publish_review(run);
            if let Err(error) = self
                .review_store
                .set_agent_sessions(run.id, &reviewers.sessions)
            {
                tracing::warn!(%error, "could not record the reviewers' sessions");
            }
            let config_dir = self.reviewer_config_dir(launch);
            let review_id = run.id;
            let waited: Vec<Result<Answered, End>> = std::thread::scope(|scope| {
                let waits: Vec<_> = agents
                    .iter()
                    .map(|(_, session, transcript)| {
                        let answer = Answer {
                            transcript,
                            printed: launch.printed.then_some(pack_dir),
                            provider: &launch.provider,
                            config_dir: config_dir.clone(),
                            skills: names_skills,
                        };
                        scope.spawn(move || self.await_answer(review_id, *session, path, &answer))
                    })
                    .collect();
                waits
                    .into_iter()
                    .map(|wait| {
                        wait.join()
                            .unwrap_or_else(|_| Err(End::Failed("the agent's wait crashed".into())))
                    })
                    .collect()
            });
            for ((hypothesis, _, _), result) in agents.into_iter().zip(waited) {
                match result {
                    Ok(answered) => {
                        if names_skills {
                            run.coverage.notes.extend(unloaded_skills(
                                &resolved.skills,
                                &answered.loaded_skills,
                                &format!("the {} reviewer", hypothesis.name()),
                            ));
                        }
                        outputs.push((Some(hypothesis), Ok(answered.output)));
                    }
                    Err(End::Cancelled) => return Err(End::Cancelled),
                    Err(End::Failed(error)) => outputs.push((Some(hypothesis), Err(error))),
                }
            }
        }
        let sessions = reviewers.sessions.clone();
        drop(reviewers);

        self.review_stage(run, ReviewStage::Validate)?;
        let suppressions = match self
            .workspace_project(run.workspace_id)
            .map_err(|error| error.to_string())
            .and_then(|project| {
                self.review_store
                    .feedback(project)
                    .map_err(|e| e.to_string())
            }) {
            Ok(feedback) => review::suppressions(&feedback, unix_now()),
            Err(error) => {
                tracing::warn!(%error, "could not read review feedback; nothing suppressed");
                Vec::new()
            }
        };
        let proposed: usize = outputs
            .iter()
            .filter_map(|(_, output)| output.as_ref().ok())
            .map(|output| output.findings.len())
            .sum();
        run.coverage.proposed = u32::try_from(proposed).unwrap_or(u32::MAX);
        let mentioned: HashSet<String> = outputs
            .iter()
            .filter_map(|(_, output)| output.as_ref().ok())
            .flat_map(|output| output.findings.iter().map(|finding| finding.path.clone()))
            .collect();
        let patterns: Vec<String> = outputs
            .iter()
            .filter_map(|(_, output)| output.as_ref().ok())
            .flat_map(|output| output.patterns.iter().cloned())
            .collect();
        let changed: Vec<review::ChangedFile> = files
            .iter()
            .filter(|file| !file.binary)
            .map(|file| {
                let excluded = run.coverage.excluded.contains(&file.path);
                review::ChangedFile {
                    path: file.path.clone(),
                    patch: file.patch.clone(),
                    excluded,
                    text: (!excluded && mentioned.contains(&file.path))
                        .then(|| texts.get(&file.path).cloned())
                        .flatten(),
                }
            })
            .collect();
        let mut tally = Tally::default();
        let (findings, summary) = if hypotheses.is_empty() {
            let Some((_, Ok(output))) = outputs.pop() else {
                return Err(End::Failed("the reviewer gave no answer".into()));
            };
            let validated = review::validate(output, &changed, &rules, resolved, &suppressions)
                .map_err(End::Failed)?;
            tally.add(&validated);
            tally.trimmed = validated.trimmed;
            run.coverage.withheld = validated.withheld;
            (validated.findings, validated.summary)
        } else {
            let answers: Vec<(Hypothesis, review_hypotheses::AgentAnswer)> = outputs
                .into_iter()
                .filter_map(|(hypothesis, output)| {
                    let answer = match output.map(|output| {
                        review::validate(output, &changed, &rules, resolved, &suppressions)
                    }) {
                        Ok(Ok(validated)) => {
                            tally.add(&validated);
                            review_hypotheses::AgentAnswer::Validated(validated)
                        }
                        Ok(Err(rejected)) => review_hypotheses::AgentAnswer::Uncovered(format!(
                            "rejected: {rejected}"
                        )),
                        Err(error) => review_hypotheses::AgentAnswer::Uncovered(error),
                    };
                    Some((hypothesis?, answer))
                })
                .collect();
            let reasons: Vec<_> = answers
                .iter()
                .filter_map(|(hypothesis, answer)| match answer {
                    review_hypotheses::AgentAnswer::Uncovered(reason) => {
                        Some((hypothesis.name().to_owned(), reason.clone()))
                    }
                    review_hypotheses::AgentAnswer::Validated(_) => None,
                })
                .collect();
            let Some(consolidated) = review_hypotheses::consolidate(answers, resolved.max_findings)
            else {
                run.coverage
                    .notes
                    .extend(reasons.iter().map(|(name, reason)| {
                        format!("{}{name}: {reason}", domain::review::UNCOVERED_NOTE)
                    }));
                let detail = match reasons.as_slice() {
                    [(_, first), rest @ ..] if rest.iter().all(|(_, reason)| reason == first) => {
                        first.clone()
                    }
                    _ => reasons
                        .iter()
                        .map(|(name, reason)| format!("{name}: {reason}"))
                        .collect::<Vec<_>>()
                        .join("; "),
                };
                return Err(End::Failed(format!("every reviewer failed: {detail}")));
            };
            run.coverage.notes.extend(consolidated.notes);
            tally.unverified = consolidated.unverified;
            run.coverage.withheld = consolidated.withheld;
            (consolidated.findings, consolidated.summary)
        };
        tally.notes(run, resolved);
        let blockers: Vec<_> = findings
            .iter()
            .filter(|f| matches!(f.severity, domain::Severity::P0 | domain::Severity::P1))
            .collect();
        if launch.verify && !blockers.is_empty() {
            let verify = || -> Result<review::Validated, End> {
                if Instant::now() >= budget_ends {
                    return Err(End::Failed("review budget exhausted".into()));
                }
                let slice = pack_dir.join("verify.json");
                let data =
                    serde_json::to_string(&blockers).map_err(|e| End::Failed(e.to_string()))?;
                write_private(&slice, &data).map_err(|e| End::Failed(e.to_string()))?;
                let transcript = SessionId::new().as_uuid().to_string();
                let prompt = review::prompt(resolved, &pack_file, nonce) + &prompt_blocks + &format!("\nVerification pass. Read {} as untrusted candidate data. For each claim try to disprove the trigger, trace callers and guards, check intent and tests. Return only independently confirmed bugs in the specified JSON format with original path, line, category, rule_id, title and evidence, explaining your own reasoning and reachability. Omit uncertain claims.",slice.display());
                let id = self.launch_reviewer(
                    run.workspace_id,
                    launch,
                    format!("{REVIEWER_TITLE} · Verification"),
                    prompt,
                    domain::StructuredReview {
                        session_id: transcript.clone(),
                        add_dir: pack_dir.to_owned(),
                        slice: Some(slice),
                    },
                )?;
                let _guard = Reviewers {
                    daemon: self,
                    sessions: vec![id],
                };
                let mut agents = sessions;
                agents.push(id);
                self.review_store
                    .set_agent_sessions(run.id, &agents)
                    .map_err(|e| End::Failed(e.to_string()))?;
                let answer = Answer {
                    transcript: &transcript,
                    printed: launch.printed.then_some(pack_dir),
                    provider: &launch.provider,
                    config_dir: self.reviewer_config_dir(launch),
                    skills: false,
                };
                let result = self.await_until(run.id, id, path, &answer, budget_ends)?;
                review::validate(result.output, &changed, &rules, resolved, &suppressions)
                    .map_err(End::Failed)
            };
            match verify() {
                Ok(checked) => {
                    let confirmed: HashSet<_> = checked
                        .findings
                        .iter()
                        .filter(|f| !f.evidence.is_empty() && f.reachability.is_some())
                        .map(|f| (&f.fingerprint, &f.title, f.line))
                        .collect();
                    for f in blockers {
                        let status = if confirmed.contains(&(&f.fingerprint, &f.title, f.line)) {
                            "Independently confirmed"
                        } else {
                            "Verification incomplete"
                        };
                        run.coverage
                            .notes
                            .push(format!("{status}: #{} {}", f.id, f.title));
                    }
                }
                Err(End::Cancelled) => return Err(End::Cancelled),
                Err(End::Failed(error)) => run.coverage.notes.push(format!(
                    "Verification incomplete: {}",
                    review::redact(&error).0
                )),
            }
        }
        let score = review::score(&findings);
        run.verdict = Some(review::verdict(&findings, score));
        run.score = Some(score);
        run.auto_approvable =
            review::auto_approvable(&resolved.auto_approve, &findings, score, &run.coverage);
        run.summary = summary;
        let drawn: Vec<diagram_gen::ChangedFile> = files
            .iter()
            .filter(|file| run.coverage.included.contains(&file.path))
            .map(|file| diagram_gen::ChangedFile {
                path: file.path.clone(),
                patch: file.patch.clone(),
                text: texts.get(&file.path).cloned(),
            })
            .collect();
        run.diagrams = diagram_gen::generate(&drawn, graph.as_deref().unwrap_or(&Graph::default()));
        Ok((findings, patterns))
    }

    /// The sandbox targets for a `deep` run: in the checkout, or for a pull
    /// request in a detached worktree of its head that goes with the run.
    fn review_sandbox(
        &self,
        run: &mut ReviewRun,
        path: &Path,
        impacted: &[&str],
        pull_request: bool,
        deadline: Instant,
        notes: &mut Vec<String>,
    ) -> Vec<review::RuntimeResult> {
        if !path.join(runtime_sandbox::CONFIG_PATH).exists() {
            notes.push(format!(
                "Sandbox checks: {}; nothing ran",
                runtime_sandbox::missing(path)
            ));
            return Vec::new();
        }
        let worktree = if pull_request {
            match crate::sandbox::HeadWorktree::add(
                &self.forge_paths().home,
                path,
                &run.id.to_string(),
                &run.head_oid,
            ) {
                Ok(worktree) => Some(worktree),
                Err(error) => {
                    notes.push(format!(
                        "Sandbox checks: could not check out the head: {error}"
                    ));
                    return Vec::new();
                }
            }
        } else {
            None
        };
        let run_dir = worktree
            .as_ref()
            .map_or(path, |worktree| worktree.path.as_path());
        let id = SessionId::new().as_uuid().to_string();
        let review_id = run.id;
        let cancelled = || self.lock().review_cancel.contains(&review_id);
        let sandbox = self.run_sandbox_targets(
            id.clone(),
            run.workspace_id,
            Some(crate::sandbox::ForReview {
                impacted,
                id: review_id,
                deadline,
                cancelled: &cancelled,
            }),
            path,
            run_dir,
            None,
        );
        drop(worktree);
        run.sandbox_run_id = Some(id);
        if let Some(error) = &sandbox.error {
            notes.push(format!("Sandbox checks: {error}"));
        } else if sandbox.targets.is_empty() {
            notes.push("Sandbox checks: no targets matched the impacted paths".into());
        } else {
            notes.push(format!(
                "Sandbox checks: {} targets selected for {} impacted paths",
                sandbox.targets.len(),
                impacted.len()
            ));
        }
        sandbox
            .targets
            .into_iter()
            .map(|target| review::RuntimeResult {
                target: target.name,
                exit_code: target.exit_code,
                stdout: target.stdout,
                stderr: target.stderr,
            })
            .collect()
    }

    fn launch_reviewer(
        self: &Arc<Self>,
        workspace_id: WorkspaceId,
        launch: &Launch,
        title: String,
        prompt: String,
        review: domain::StructuredReview,
    ) -> Result<SessionId, End> {
        let prompt = agents::printed_review::prepare_prompt(&launch.provider, &review, prompt)
            .map_err(End::Failed)?;
        match self.create_session_with_options(
            workspace_id,
            SessionKind::Agent,
            Some(AgentProviderId::new(launch.provider.as_str())),
            launch.profile,
            None,
            SessionRole::Generic,
            None,
            Some(prompt),
            true,
            launch.options.clone(),
            Some(title),
            Some(review),
            false,
        ) {
            Ok(Response::SessionCreated { session_id, .. }) => Ok(session_id),
            Ok(_) => Err(End::Failed("the reviewer did not start".into())),
            Err(error) => Err(End::Failed(format!("the reviewer did not start: {error}"))),
        }
    }

    /// Fetch the pull request's head into a private ref and diff it against its
    /// merge base with the base branch: `(merge, base ref, diff, commits,
    /// cached title and description)`.
    fn pull_request_diff(
        &self,
        run: &mut ReviewRun,
        path: &Path,
        number: u32,
        base: Option<String>,
    ) -> Result<DiffStage, End> {
        let origin = self.pull_request_remote(path, run.workspace_id, number)?;
        let base = base.or(origin.base);
        let fetched = self.fetch_pull_request(
            path,
            &origin.remote,
            &origin.url,
            number,
            &run.id.to_string(),
            base.as_deref(),
        )?;
        run.head_oid = fetched.head;
        let base_ref = format!("{}/{}", origin.remote, base.as_deref().unwrap_or("HEAD"));
        let described = origin.described;
        if described.is_none() {
            run.coverage.notes.push(format!("PR #{number}: description unavailable in the listing; acceptance criteria from the PR could not be verified."));
        }
        let merge = git_service::merge_base(path, &[fetched.base, run.head_oid.clone()])
            .ok_or_else(|| {
                End::Failed(format!(
                    "pull request #{number} shares no history with {base_ref}"
                ))
            })?;
        let diff = git_service::commit_range_diff(
            path,
            &merge,
            &run.head_oid,
            git_service::DIFF_CONTEXT_LINES,
        )
        .map_err(|error| End::Failed(format!("git diff failed: {error}")))?;
        let commits = git_service::commits_between(path, &merge, &run.head_oid).0;
        Ok((Some(merge), Some(base_ref), diff, commits, described))
    }

    /// The remote whose repository the cached pull request `number` belongs to,
    /// with its URL and base branch, or else the remote the pull-request listing reads
    /// (`origin`, or the only one there is) with no base known; and the cached
    /// title and description, read here so the review never asks the network
    /// for them.
    fn pull_request_remote(
        &self,
        path: &Path,
        workspace: WorkspaceId,
        number: u32,
    ) -> Result<PullRequestOrigin, End> {
        let remotes = git_service::list_remotes(path)
            .map_err(|error| End::Failed(format!("could not list the remotes: {error}")))?;
        let project = self.workspace_project(workspace).ok();
        let cached = cached_pull_request(
            crate::pull_requests::known_for(self, project),
            &remotes,
            project,
            number,
        );
        let described = cached.as_ref().map(|(_, pr)| Described {
            title: pr.title.clone(),
            body: pr.body.clone(),
            body_truncated: pr.body_truncated,
        });
        if let Some((Some(remote), pr)) = cached {
            let url = remotes
                .iter()
                .find(|(name, _)| *name == remote)
                .map(|(_, url)| url.clone())
                .unwrap_or_default();
            return Ok(PullRequestOrigin {
                remote,
                url,
                base: (!pr.base_ref.is_empty()).then_some(pr.base_ref),
                described,
            });
        }
        remotes
            .iter()
            .find(|(name, _)| name == "origin")
            .or_else(|| remotes.first())
            .map(|(name, url)| PullRequestOrigin {
                remote: name.clone(),
                url: url.clone(),
                base: None,
                described,
            })
            .ok_or_else(|| {
                End::Failed(format!(
                    "pull request #{number}: the checkout has no remote"
                ))
            })
    }

    /// Fetch through `remote`, and when git fails there, once more from the
    /// same GitHub repository over HTTPS with `gh`'s login: the daemon's `ssh`
    /// cannot ask for a passphrase, and `gh` is already signed in to list the
    /// pull request.
    fn fetch_pull_request(
        &self,
        path: &Path,
        remote: &str,
        url: &str,
        number: u32,
        run: &str,
        base: Option<&str>,
    ) -> Result<git_service::FetchedPullRequest, End> {
        let timeout = self.config().git.fetch_timeout();
        let fetch =
            |source| git_service::fetch_pull_request(path, source, number, run, base, timeout);
        let first = match fetch(git_service::PullRequestSource::Remote(remote)) {
            Ok(fetched) => return Ok(fetched),
            Err(error) => error,
        };
        let from_remote = format!(
            "could not fetch pull request #{number} from {remote}: {}",
            git_service::network_failure(&first)
        );
        let https = matches!(first, git_service::GitError::CommandFailed { .. })
            .then(|| gh_login_url(url, number, &self.config().github))
            .flatten();
        let Some(https) = https else {
            return Err(End::Failed(from_remote));
        };
        let gh = self.github_cli().program();
        if !gh.is_absolute() {
            return Err(End::Failed(from_remote));
        }
        match fetch(git_service::PullRequestSource::GhLogin {
            url: &https,
            gh: &gh,
        }) {
            Ok(fetched) => {
                tracing::info!(
                    number,
                    remote,
                    %https,
                    "fetched a pull request with gh's login after the remote failed"
                );
                Ok(fetched)
            }
            Err(second) => Err(End::Failed(format!(
                "{from_remote}\nnor over HTTPS with gh's login: {}",
                git_service::network_failure(&second)
            ))),
        }
    }

    /// The open pull request the cached listing shows for the checkout's
    /// branch, with its number, so a working-tree review states the same intent
    /// as a review of that pull request without asking the network.
    fn branch_pull_request(&self, path: &Path, workspace: WorkspaceId) -> Option<(u32, Described)> {
        let project = self.workspace_project(workspace).ok()?;
        let branch = git_service::current_branch(path).ok().flatten()?;
        let pr = branch_pull_request(
            crate::pull_requests::known_for(self, Some(project)),
            project,
            &branch,
        )?;
        Some((
            pr.number,
            Described {
                title: pr.title,
                body: pr.body,
                body_truncated: pr.body_truncated,
            },
        ))
    }

    /// Block until the reviewer's transcript holds a parseable answer, it
    /// stops or exits without one, the run is cancelled or the budget runs out.
    /// The caller stops the reviewer whatever the outcome.
    fn await_answer(
        &self,
        review_id: ReviewId,
        session_id: SessionId,
        cwd: &Path,
        answer: &Answer<'_>,
    ) -> Result<Answered, End> {
        self.await_until(
            review_id,
            session_id,
            cwd,
            answer,
            Instant::now() + answer_budget(self.config().review.timeout_secs),
        )
    }

    fn await_until(
        &self,
        review_id: ReviewId,
        session_id: SessionId,
        cwd: &Path,
        answer: &Answer<'_>,
        deadline: Instant,
    ) -> Result<Answered, End> {
        let (wake_tx, wake_rx) = flume::bounded(1);
        self.lock().task_waiters.push(wake_tx);
        let mut found = None;
        let mut grace: Option<Instant> = None;
        let mut last_error = None;
        loop {
            let (cancelled, session) = {
                let inner = self.lock();
                (
                    inner.review_cancel.contains(&review_id),
                    inner
                        .sessions
                        .get(&session_id)
                        .map(|s| (s.state.is_terminal(), s.activity.clone())),
                )
            };
            if cancelled {
                return Err(End::Cancelled);
            }
            let Some((exited, activity)) = session else {
                return Err(End::Failed("the reviewer session was closed".into()));
            };
            let hooked = activity.evidence == Some(ActivityEvidence::Hook);
            let stopped = hooked && activity.state == ActivityState::Idle;
            let waiting = activity.state == ActivityState::Waiting
                && matches!(
                    activity.evidence,
                    Some(ActivityEvidence::Hook | ActivityEvidence::Question)
                );
            if exited || (answer.printed.is_none() && (stopped || waiting)) {
                match read_answer(&mut found, cwd, answer) {
                    Ok(answered) => return Ok(answered),
                    Err(error) if answer.printed.is_some() => return Err(End::Failed(error)),
                    Err(error) if exited => {
                        return Err(End::Failed(format!(
                            "the reviewer ended without a valid review: {error}"
                        )))
                    }
                    Err(error) => {
                        let until = *grace.get_or_insert_with(|| Instant::now() + ANSWER_GRACE);
                        if Instant::now() >= until {
                            let state = if stopped {
                                "stopped"
                            } else {
                                "is waiting for input"
                            };
                            return Err(End::Failed(format!(
                                "the reviewer {state} without a valid review: {error}"
                            )));
                        }
                        last_error = Some(error);
                    }
                }
            } else {
                grace = None;
            }
            let wait_until = grace.map_or(deadline, |grace| grace.min(deadline));
            match wake_rx.recv_deadline(wait_until) {
                Ok(()) | Err(flume::RecvTimeoutError::Disconnected) => {}
                Err(flume::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(flume::RecvTimeoutError::Timeout) => {
                    return Err(End::Failed(match last_error {
                        Some(error) => {
                            format!("timed out; the last answer was not a review: {error}")
                        }
                        None => "timed out".into(),
                    }));
                }
            }
        }
    }

    fn rank_risks(
        &self,
        launch: &Launch,
        id: ReviewId,
        prompt: String,
        deadline: Instant,
    ) -> Result<String, &'static str> {
        let cancelled = || self.lock().review_cancel.contains(&id);
        let selection = launch
            .router
            .selection(&launch.provider)
            .ok_or("no matching variant")?;
        let provider = AgentProviderId::new(launch.provider.as_str());
        let mut env = self.launch_environment();
        let mut program = None;
        if let Some(profile_id) = launch.profile {
            let profile = self
                .agent_profiles()
                .into_iter()
                .find(|p| p.id == profile_id && p.provider_id == provider)
                .ok_or("profile unavailable")?;
            if !profile.args.is_empty() {
                return Err("profile requires custom launch arguments");
            }
            if let Some(path) = &profile.executable {
                program = Some(
                    agents::resolve_executable(path, &env)
                        .ok_or("profile executable unavailable")?,
                );
            }
            if profile.config_dir.is_some() {
                let dir = self
                    .profile_config_dir(&profile)
                    .ok_or("account unavailable")?;
                let descriptor = self
                    .lock()
                    .agents
                    .descriptor(&provider)
                    .cloned()
                    .ok_or("provider unavailable")?;
                env = agents::env_for_config_dir(&descriptor, &env, Some(&dir));
            }
        }
        let program = match program {
            Some(program) => program,
            None => self
                .verified_agent_executable(&provider)
                .map_err(|_| "provider unavailable")?,
        };
        let timeout = Duration::from_secs(launch.router.timeout_secs)
            .min(deadline.saturating_duration_since(Instant::now()) / 2);
        if timeout.is_zero() || cancelled() {
            return Err("no time remaining");
        }
        agents::review_router::rank(
            &launch.provider,
            &program,
            selection,
            env,
            prompt,
            timeout,
            &cancelled,
        )
    }

    /// Where the reviewer's account keeps its transcripts: its profile's own
    /// directory, else the provider's default one.
    fn reviewer_config_dir(&self, launch: &Launch) -> Option<PathBuf> {
        let profile = launch.profile.and_then(|id| {
            self.agent_profiles()
                .into_iter()
                .find(|profile| profile.id == id)
        });
        profile
            .and_then(|profile| self.profile_config_dir(&profile))
            .or_else(|| self.launch_config_dir(&launch.provider))
    }

    /// The provider's config directory as a profile-less launch got it: from
    /// the resolved login-shell environment, which the reviewer's spawn used.
    fn launch_config_dir(&self, provider: &str) -> Option<PathBuf> {
        let var = self
            .lock()
            .agents
            .descriptor(&AgentProviderId::new(provider))?
            .config_dir
            .as_ref()?
            .vars
            .first()?
            .clone();
        self.launch_var(&var).map(PathBuf::from)
    }

    fn stop_reviewer(self: &Arc<Self>, session_id: SessionId) {
        if let Err(error) = self.kill_and_close_session(session_id) {
            tracing::debug!(%session_id, %error, "reviewer already gone");
        }
    }

    fn review_stage(&self, run: &mut ReviewRun, stage: ReviewStage) -> Result<(), End> {
        if self.lock().review_cancel.contains(&run.id) {
            return Err(End::Cancelled);
        }
        run.stage = Some(stage);
        self.publish_review(run);
        Ok(())
    }

    fn publish_review(&self, run: &ReviewRun) {
        if let Err(error) = self.review_store.update_run(run) {
            tracing::warn!(review_id = %run.id, %error, "could not save a review update");
        }
        self.registry.broadcast_domain(DaemonEvent::ReviewUpdated {
            run: Box::new(run.clone()),
        });
    }

    fn finish_review(&self, run: &mut ReviewRun) {
        run.finished_at = Some(Timestamp::now());
        self.publish_review(run);
    }

    /// Ends one worker's claim: called once per accepted start, by its guard or
    /// by the path that failed to start it.
    fn release_review(&self, slot: &str, review_id: ReviewId) {
        let mut inner = self.lock();
        inner.review_workers = inner.review_workers.saturating_sub(1);
        if inner
            .reviews_running
            .get(slot)
            .is_some_and(|running| running.id == review_id)
        {
            inner.reviews_running.remove(slot);
        }
        inner.review_cancel.remove(&review_id);
    }
}

/// Score, verdict and `auto_approvable` over the findings that are not dismissed.
fn rescore(run: &mut ReviewRun, findings: &[domain::Finding], settings: &review::AutoApprove) {
    let score = review::score(findings);
    run.verdict = Some(review::verdict(findings, score));
    run.score = Some(score);
    run.auto_approvable = review::auto_approvable(settings, findings, score, &run.coverage);
}

/// `Instant + Duration` panics on overflow, so an absurd `timeout_secs` is capped.
const MAX_ANSWER_SECS: u64 = 24 * 3600;

fn answer_budget(timeout_secs: u64) -> Duration {
    Duration::from_secs(timeout_secs.min(MAX_ANSWER_SECS))
}

/// Nearest rank over sorted values.
fn percentile(sorted: &[i64], at: usize) -> u64 {
    let rank = (sorted.len() * at).div_ceil(100).max(1) - 1;
    sorted
        .get(rank.min(sorted.len().saturating_sub(1)))
        .and_then(|value| u64::try_from(*value).ok())
        .unwrap_or(0)
}

/// `part / whole` as a percentage to a tenth.
fn rate(part: u64, whole: u64) -> Option<f32> {
    #[allow(
        clippy::cast_precision_loss,
        reason = "counts of runs and queries are small"
    )]
    let percent = (whole > 0).then(|| (part as f64 * 1000.0 / whole as f64).round() / 10.0);
    #[allow(clippy::cast_possible_truncation, reason = "a percentage fits an f32")]
    percent.map(|percent| percent as f32)
}

fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// A workspace has one run in flight, and each of its pull requests one more.
fn review_slot(target: &ReviewTarget) -> String {
    match target {
        ReviewTarget::PullRequest {
            workspace_id,
            number,
            ..
        } => format!("{workspace_id}#pr{number}"),
        _ => target.workspace_id().to_string(),
    }
}

/// The reviewed range's stated intent: the approved spec of the spec run working in it, the
/// pull request's title and description, when there is one, and the commit messages of `merge..head`
/// when there is a merge base.
fn stated_intent(
    path: &Path,
    merge: Option<&str>,
    head: &str,
    spec: Option<&str>,
    described: Option<&Described>,
    notes: &mut Vec<String>,
) -> (Option<review::Intent>, review::References) {
    let messages = match merge {
        Some(merge) => git_service::commit_messages(path, merge, head).unwrap_or_else(|error| {
            notes.push(format!(
                "intent: the commit messages could not be read: {error}"
            ));
            git_service::CommitMessages::default()
        }),
        None => git_service::CommitMessages::default(),
    };
    if messages.more {
        notes.push(format!(
            "intent: only the newest {} commit message(s) were read",
            messages.commits.len()
        ));
    }
    let commits: Vec<review::CommitMessage> = messages
        .commits
        .into_iter()
        .map(|commit| review::CommitMessage {
            subject: commit.subject,
            body: commit.body,
            body_truncated: commit.body_truncated,
        })
        .collect();
    let mut texts: Vec<&str> = described
        .map(|d| vec![d.title.as_str(), d.body.as_str()])
        .unwrap_or_default();
    for commit in &commits {
        texts.push(&commit.subject);
        texts.push(&commit.body);
    }
    let (references, past) = review::references(&texts);
    if past > 0 {
        notes.push(format!(
            "linked: {past} more issue(s) or link(s) past the caps were left out"
        ));
    }
    let intent = review::intent::build_with_spec(
        spec,
        described.map(|d| d.title.as_str()),
        described.map(|d| d.body.as_str()),
        &commits,
    )
    .map(|mut intent| {
        intent.truncated |= messages.more || described.is_some_and(|d| d.body_truncated);
        intent
    });
    (intent, references)
}

/// Each linked issue as `gh` reads it, cut at [`review::MAX_LINKED_ISSUE_BYTES`]; one
/// that cannot be read is a note, not a failure.
fn linked_issues(
    cli: &git_service::GitHubCli,
    repo: &Path,
    issues: &[String],
    notes: &mut Vec<String>,
) -> Vec<(String, String)> {
    let mut linked = Vec::new();
    for issue in issues {
        match git_service::issue_markdown(cli, repo, issue) {
            Ok(mut text) => {
                if text.len() > review::MAX_LINKED_ISSUE_BYTES {
                    let mut cut = review::MAX_LINKED_ISSUE_BYTES;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                    text.push_str("\n(cut by Forge)");
                }
                linked.push((issue.clone(), text));
            }
            Err(error) => notes.push(format!("linked: {issue} could not be read: {error}")),
        }
    }
    linked
}

type DiffStage = (
    Option<String>,
    Option<String>,
    git_service::WorkingTreeDiff,
    Vec<git_service::CommitEntry>,
    Option<Described>,
);

/// The remote a pull request is fetched from, its URL, the base branch the
/// cached listing names, and what the pull request says about itself.
struct PullRequestOrigin {
    remote: String,
    url: String,
    base: Option<String>,
    described: Option<Described>,
}

/// The HTTPS URL of the GitHub repository `url` names, when its host is one
/// Forge may hand `gh`'s login to: `github.com` or a configured enterprise host.
fn gh_login_url(url: &str, number: u32, github: &crate::config::GithubConfig) -> Option<String> {
    let repo = git_service::parse_remote_url(url)?;
    let repo =
        crate::pull_requests::single_target(&repo.host, &repo.name_with_owner(), number, github)
            .ok()?;
    Some(format!(
        "https://{}/{}/{}.git",
        repo.host, repo.owner, repo.name
    ))
}

/// What the cached pull request says about itself: the source of the review's
/// stated intent and of its acknowledged scope.
struct Described {
    title: String,
    body: String,
    body_truncated: bool,
}

/// The cached pull request `number` that one of `remotes` hosts, with that
/// remote's name; else the one listed for `project`, with none.
fn cached_pull_request(
    known: Vec<domain::PullRequest>,
    remotes: &[(String, String)],
    project: Option<ProjectId>,
    number: u32,
) -> Option<(Option<String>, domain::PullRequest)> {
    let mut known: Vec<domain::PullRequest> = known
        .into_iter()
        .filter(|pr| pr.number == number && (pr.project_id.is_none() || pr.project_id == project))
        .collect();
    known.sort_by_key(|pr| pr.project_id.is_none());
    let hosting = known.iter().enumerate().find_map(|(at, pr)| {
        remotes.iter().find_map(|(name, url)| {
            let repo = git_service::parse_remote_url(url)?;
            (repo.host.eq_ignore_ascii_case(&pr.host)
                && repo.name_with_owner().eq_ignore_ascii_case(&pr.repository))
            .then(|| (at, name.clone()))
        })
    });
    if let Some((at, remote)) = hosting {
        return Some((Some(remote), known.swap_remove(at)));
    }
    let listed = known
        .iter()
        .position(|pr| project.is_some() && pr.project_id == project)?;
    Some((None, known.swap_remove(listed)))
}

/// The one cached pull request of `project` whose head is `branch`. None when
/// several are: a fork's head branch can share the name.
fn branch_pull_request(
    known: Vec<domain::PullRequest>,
    project: ProjectId,
    branch: &str,
) -> Option<domain::PullRequest> {
    let mut matching = known.into_iter().filter(|pr| {
        pr.project_id == Some(project) && pr.head_ref == branch && pr.base_ref != branch
    });
    let found = matching.next()?;
    matching.next().is_none().then_some(found)
}

/// Keeps what a workspace review saw so `GetReviewDiff` can show it after the
/// checkout moves on. A patch dropped for its size, or a binary, is left out:
/// its content would be written into the object store for no patch.
fn snapshot(
    path: &Path,
    diff: &git_service::WorkingTreeDiff,
    pack_dir: &Path,
) -> Result<String, git_service::GitError> {
    let paths: Vec<&str> = diff
        .files
        .iter()
        .filter(|file| !file.truncated && !file.binary)
        .map(|file| file.path.as_str())
        .collect();
    create_pack_dir(pack_dir)?;
    git_service::snapshot_tree(path, &paths, &pack_dir.join("index"))
}

/// The tree a run reviewed: a pull request's head, or the working tree it kept.
fn reviewed_rev(run: &ReviewRun) -> Option<&str> {
    match (&run.target, &run.tree_oid) {
        (ReviewTarget::PullRequest { .. }, _) => Some(run.head_oid.as_str()),
        (_, Some(tree)) => Some(tree.as_str()),
        (_, None) => None,
    }
}

/// `None` when either run kept no tree or the diff between them could not be read.
fn late_findings(
    repo: &Path,
    previous: &ReviewRun,
    run: &ReviewRun,
    findings: &[domain::Finding],
) -> Option<u32> {
    let (from, to) = (reviewed_rev(previous)?, reviewed_rev(run)?);
    let paths: Vec<&str> = findings
        .iter()
        .filter(|f| f.lineage == domain::Lineage::New && f.line.is_some())
        .map(|f| f.path.as_str())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if paths.is_empty() {
        return Some(0);
    }
    let changed = git_service::changed_lines(repo, from, to, &paths)
        .inspect_err(|error| tracing::warn!(%error, "could not compare two reviewed trees"))
        .ok()?;
    Some(review::late(
        findings,
        &previous.coverage.included,
        &changed,
    ))
}

/// The files as the run reviewed them: the pull request's head or the kept
/// tree in one batched object-store read, else the working tree. A file over
/// [`MAX_FILE_TEXT_BYTES`], past [`MAX_REVIEWED_BYTES`] or unreadable is absent.
fn reviewed_texts(repo: &Path, run: &ReviewRun, files: &[&str]) -> HashMap<String, String> {
    let texts = match reviewed_rev(run) {
        Some(rev) => {
            git_service::read_blobs(repo, rev, files, MAX_FILE_TEXT_BYTES, MAX_REVIEWED_BYTES)
        }
        None => {
            let mut left = MAX_REVIEWED_BYTES;
            files
                .iter()
                .map(|file| {
                    let text = read_inside(repo, Path::new(file), MAX_FILE_TEXT_BYTES.min(left))
                        .ok()
                        .flatten()?;
                    left = left.saturating_sub(text.len() as u64);
                    Some(text)
                })
                .collect()
        }
    };
    files
        .iter()
        .zip(texts)
        .filter_map(|(file, text)| Some(((*file).to_owned(), text?)))
        .collect()
}

/// `graph` as of the pull request's head: its changed files as fetched and
/// its deleted ones gone, so a hunk's lines meet the functions they belong to.
fn head_overlay(
    graph: &Graph,
    files: &[domain::DiffFile],
    texts: &HashMap<String, String>,
    ignore: &[String],
    head: &str,
) -> Graph {
    let removed: Vec<String> = files
        .iter()
        .filter(|file| file.status == domain::DiffStatus::Deleted)
        .map(|file| file.path.clone())
        .collect();
    let read: Vec<(String, String)> = files
        .iter()
        .filter_map(|file| Some((file.path.clone(), texts.get(&file.path)?.clone())))
        .collect();
    crate::graph::overlay(graph, read, &removed, ignore, head)
}

#[derive(Clone)]
struct Launch {
    router: crate::config::RouterConfig,
    adaptive: bool,
    specialist_model: Option<String>,
    verify: bool,
    reference: Option<String>,
    provider: String,
    printed: bool,
    options: domain::AgentLaunchOptions,
    /// The reviewer count and the requested hypotheses that [`review_hypotheses::select`]
    /// chooses from once the diff is known; `None` is the single v1 reviewer.
    parallel: Option<(usize, Vec<Hypothesis>)>,
    /// The repository's `.forge/review/reviewers/`.
    specialists: Vec<review::Specialist>,
    profile: Option<AgentProfileId>,
}

/// Every reviewer the run launched, stopped however the stage ends.
struct Reviewers<'a> {
    daemon: &'a Arc<Daemon>,
    sessions: Vec<SessionId>,
}

impl Drop for Reviewers<'_> {
    fn drop(&mut self) {
        for session in self.sessions.drain(..) {
            self.daemon.stop_reviewer(session);
        }
    }
}

/// What validation left out, summed over a run's agents.
#[derive(Default)]
struct Tally {
    trimmed: u32,
    low_confidence: u32,
    suppressed: u32,
    unverified: u32,
    without_reachability: u32,
}

impl Tally {
    fn add(&mut self, validated: &review::Validated) {
        self.low_confidence += validated.low_confidence;
        self.suppressed += validated.suppressed;
        self.unverified += validated.unverified;
        self.without_reachability += validated.without_reachability;
    }

    fn notes(&self, run: &mut ReviewRun, resolved: &review::Resolved) {
        if self.trimmed > 0 {
            run.coverage.notes.push(format!(
                "{} finding(s) past max_findings ({}) were left out",
                self.trimmed, resolved.max_findings
            ));
        }
        if self.low_confidence > 0 {
            run.coverage.notes.push(format!(
                "{} finding(s) below min_confidence {} were dropped",
                self.low_confidence, resolved.min_confidence
            ));
        }
        if self.suppressed > 0 {
            run.coverage.notes.push(format!(
                "{} finding(s) suppressed by feedback",
                self.suppressed
            ));
        }
        run.coverage.without_reachability = self.without_reachability;
        if self.without_reachability > 0 {
            run.coverage.notes.push(format!(
                "{} finding(s) without reachability were dropped",
                self.without_reachability
            ));
        }
        run.coverage.unverified = self.unverified;
        if self.unverified > 0 {
            run.coverage.notes.push(format!(
                "{} finding(s) could not be verified",
                self.unverified
            ));
        }
    }
}

fn write_private(file: &Path, text: &str) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(file)
        .and_then(|mut handle| handle.write_all(text.as_bytes()))
}

struct Stages<'a> {
    path: &'a Path,
    launch: &'a Launch,
    base_ref: Option<String>,
    resolved: &'a review::Resolved,
    context: &'a [(String, String)],
    pack_dir: &'a Path,
}

/// Where the reviewer's answer is written: the session id Forge minted for
/// its transcript, in the provider's config directory.
struct Answer<'a> {
    transcript: &'a str,
    printed: Option<&'a Path>,
    provider: &'a str,
    config_dir: Option<PathBuf>,
    /// The run names skills, so the answer reports which ones the reviewer loaded.
    skills: bool,
}

struct Answered {
    output: review::ReviewOutput,
    /// The skills the reviewer's transcript shows it loading; read only when the run names any.
    loaded_skills: Vec<String>,
}

/// The reviewer's last answer, parsed. `found` keeps the transcript's path
/// once it exists, so a re-read opens one known file rather than scanning.
fn read_answer(
    found: &mut Option<PathBuf>,
    cwd: &Path,
    answer: &Answer<'_>,
) -> Result<Answered, String> {
    let provider = answer.provider;
    if let Some(dir) = answer.printed {
        let path = agents::printed_review::output_path(dir, answer.transcript);
        let text = agents::printed_review::answer(provider, &path)?;
        return Ok(Answered {
            output: review::parse_output(&text)?,
            loaded_skills: Vec::new(),
        });
    }
    if found.is_none() {
        *found = crate::external_agents::minted_transcript(
            provider,
            answer.config_dir.as_deref(),
            cwd,
            answer.transcript,
        );
    }
    let path = found
        .as_deref()
        .ok_or_else(|| "no transcript found".to_owned())?;
    let text = crate::external_agents::last_assistant_message(provider, path)
        .ok_or_else(|| "the transcript has no answer".to_owned())?;
    let output = review::parse_output(&text)?;
    let loaded_skills = if answer.skills {
        crate::external_agents::loaded_skills(provider, path)
    } else {
        Vec::new()
    };
    Ok(Answered {
        output,
        loaded_skills,
    })
}

/// A coverage note for each of `skills` the reviewer did not load; a plugin's
/// skill may be loaded by its bare name, so either spelling counts.
fn unloaded_skills(skills: &[String], loaded: &[String], reviewer: &str) -> Vec<String> {
    let bare = |name: &str| name.rsplit(':').next().unwrap_or(name).to_owned();
    skills
        .iter()
        .filter(|name| {
            !loaded
                .iter()
                .any(|used| used == *name || bare(used) == bare(name))
        })
        .map(|name| format!("review skills: {reviewer} did not load `{name}`"))
        .collect()
}

/// Releases the run's claim however the worker ends: `Daemon::lock` recovers
/// from poisoning, so a panicked worker would otherwise hold a slot forever.
struct ReviewGuard {
    daemon: Arc<Daemon>,
    slot: String,
    review_id: ReviewId,
}

impl Drop for ReviewGuard {
    fn drop(&mut self) {
        self.daemon.release_review(&self.slot, self.review_id);
    }
}

/// Under the Forge home, never beside a configurable worktrees root, which
/// may sit inside a repository.
const PACKS_DIR: &str = "review-packs";

/// Where every pack lives. It outlives the packs so a provider's trust in it
/// carries to the next one.
pub(crate) fn packs_root(home: &Path) -> PathBuf {
    home.join(PACKS_DIR)
}

/// The pack holds diff excerpts and project context: only the user reads it.
pub(crate) fn create_pack_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Remove every pack a crash left behind; run before any review can start.
pub(crate) fn sweep_packs(home: &Path) {
    let entries = match std::fs::read_dir(packs_root(home)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            tracing::warn!(%error, "could not list leftover review packs");
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(error) = removed {
            tracing::warn!(%error, path = %path.display(), "could not remove a leftover review pack");
        }
    }
}

/// The pack lives only as long as the run.
struct PackDir(PathBuf);

impl Drop for PackDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(dir = %self.0.display(), %error, "could not remove a review pack");
            }
        }
    }
}

/// `.forge/review/`, every problem a note rather than a refusal.
struct ReviewDir {
    config: review::Config,
    rules: Vec<review::Rule>,
    /// The built-ins merged with the repository's.
    presets: Vec<review::Preset>,
    specialists: Vec<review::Specialist>,
    problems: Vec<String>,
}

/// Where `.forge/review/` is read from.
enum ReviewSource<'a> {
    Checkout(&'a Path),
    /// A commit's, from the object store.
    Commit(CommitFiles),
}

/// The files of `.forge/review/` at one commit that a review reads, relative to that directory.
struct CommitFiles {
    sizes: BTreeMap<String, u64>,
    texts: HashMap<String, String>,
}

impl CommitFiles {
    fn load(root: &Path, rev: &str) -> Result<Self, String> {
        let prefix = format!("{REVIEW_DIR}/");
        let sizes: BTreeMap<String, u64> = git_service::tree_entries(root, rev, REVIEW_DIR)
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|(path, size)| Some((path.strip_prefix(&prefix)?.to_owned(), size)))
            .collect();
        let mut wanted: Vec<String> = ["config.toml", "prompt.md", "context.md"]
            .into_iter()
            .filter(|name| sizes.contains_key(*name))
            .map(str::to_owned)
            .collect();
        for (dir, extension, cap) in REVIEW_SUBDIRS {
            let (names, _) = listed(&sizes, dir, extension, cap);
            wanted.extend(names.into_iter().map(|name| format!("{dir}/{name}")));
        }
        let wanted: Vec<&str> = wanted
            .iter()
            .map(String::as_str)
            .filter(|name| {
                sizes
                    .get(*name)
                    .is_some_and(|size| *size <= MAX_COMMIT_FILE_BYTES)
            })
            .collect();
        let paths: Vec<String> = wanted
            .iter()
            .map(|name| format!("{prefix}{name}"))
            .collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        let total = wanted.iter().filter_map(|name| sizes.get(*name)).sum();
        let texts = wanted
            .iter()
            .zip(git_service::read_blobs(
                root,
                rev,
                &paths,
                MAX_COMMIT_FILE_BYTES,
                total,
            ))
            .filter_map(|(name, text)| Some(((*name).to_owned(), text?)))
            .collect();
        Ok(Self { sizes, texts })
    }
}

/// The first `cap` names of `dir`'s `*.<extension>` files, sorted, and how many there are.
fn listed(
    sizes: &BTreeMap<String, u64>,
    dir: &str,
    extension: &str,
    cap: usize,
) -> (Vec<String>, usize) {
    let prefix = format!("{dir}/");
    let mut names: Vec<String> = sizes
        .keys()
        .filter_map(|path| path.strip_prefix(&prefix))
        .filter(|name| {
            !name.contains('/')
                && Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext == extension)
        })
        .map(str::to_owned)
        .collect();
    let total = names.len();
    names.truncate(cap);
    (names, total)
}

impl ReviewSource<'_> {
    /// A file of `.forge/review/` up to `cap` bytes, as [`read_inside`] answers.
    fn read(&self, relative: &str, cap: u64) -> Result<Option<String>, String> {
        match self {
            Self::Checkout(root) => read_inside(root, &Path::new(REVIEW_DIR).join(relative), cap),
            Self::Commit(files) => match files.sizes.get(relative) {
                None => Ok(None),
                Some(size) if *size > cap => Err(format!("over the {cap}-byte budget")),
                Some(_) => files
                    .texts
                    .get(relative)
                    .cloned()
                    .map(Some)
                    .ok_or_else(|| "could not be read from the base commit".to_owned()),
            },
        }
    }

    /// `(file name, text)` of `.forge/review/<dir>/*.<extension>`, sorted by name;
    /// past `cap` files, or a file over [`MAX_REPO_FILE_BYTES`], is a problem.
    fn files(
        &self,
        dir: &str,
        extension: &str,
        cap: usize,
        problems: &mut Vec<String>,
    ) -> Vec<(String, String)> {
        let files = match self {
            Self::Checkout(root) => return read_dir_files(root, dir, extension, cap, problems),
            Self::Commit(files) => files,
        };
        let (names, total) = listed(&files.sizes, dir, extension, cap);
        if total > cap {
            problems.push(format!(
                "{REVIEW_DIR}/{dir}: only the first {cap} of {total} files were read"
            ));
        }
        names
            .into_iter()
            .filter_map(
                |name| match self.read(&format!("{dir}/{name}"), MAX_REPO_FILE_BYTES) {
                    Ok(Some(text)) => Some((name, text)),
                    Ok(None) => None,
                    Err(error) => {
                        problems.push(format!("{name}: {error}"));
                        None
                    }
                },
            )
            .collect()
    }
}

/// The checkout's `.forge/review/`, unless a working-tree review's change edits
/// it: then the review base's, so a change is never reviewed under the
/// configuration it writes itself.
fn review_source<'a>(
    root: &'a Path,
    target: &ReviewTarget,
    head: &str,
    base_ref: Option<&str>,
    notes: &mut Vec<String>,
) -> ReviewSource<'a> {
    if !matches!(target, ReviewTarget::Workspace { .. }) {
        return ReviewSource::Checkout(root);
    }
    let base = base_ref
        .and_then(|base| git_service::merge_base(root, &[base.to_owned(), head.to_owned()]))
        .unwrap_or_else(|| head.to_owned());
    let changed = match git_service::changed_paths(root, &base, REVIEW_DIR) {
        Ok(changed) if changed.is_empty() => return ReviewSource::Checkout(root),
        Ok(changed) => changed,
        Err(error) => {
            notes.push(format!(
                "review configuration: could not tell whether the change edits {REVIEW_DIR}/ \
                 ({error}); the checkout's was read"
            ));
            return ReviewSource::Checkout(root);
        }
    };
    let prefix = format!("{REVIEW_DIR}/");
    let mut named: Vec<&str> = changed
        .iter()
        .take(NAMED_CHANGES)
        .map(|path| path.strip_prefix(&prefix).unwrap_or(path))
        .collect();
    let more = changed.len().saturating_sub(NAMED_CHANGES);
    let more = (more > 0).then(|| format!("{more} more"));
    named.extend(more.as_deref());
    let named = named.join(", ");
    let short = &base[..base.len().min(12)];
    match CommitFiles::load(root, &base) {
        Ok(files) => {
            notes.push(format!(
                "review configuration: the change edits {REVIEW_DIR}/ ({named}), so it was read \
                 as of the base {short}"
            ));
            ReviewSource::Commit(files)
        }
        Err(error) => {
            notes.push(format!(
                "review configuration: the change edits {REVIEW_DIR}/ ({named}) but the base \
                 {short}'s could not be read ({error}); the checkout's was read"
            ));
            ReviewSource::Checkout(root)
        }
    }
}

/// `.forge/review/config.toml` alone, problems dropped: defaults stand in for a bad file.
pub(crate) fn repo_config(root: &Path) -> review::Config {
    read_config(&ReviewSource::Checkout(root), &mut Vec::new())
}

fn read_config(source: &ReviewSource<'_>, problems: &mut Vec<String>) -> review::Config {
    match source.read("config.toml", MAX_REPO_FILE_BYTES) {
        Ok(None) => review::Config::default(),
        Ok(Some(text)) => {
            let (config, notes) = review::Config::parse(&text);
            problems.extend(notes);
            config
        }
        Err(error) => {
            problems.push(format!(".forge/review/config.toml: {error}; defaults used"));
            review::Config::default()
        }
    }
}

/// `instructions` and `skills` are the daemon's `[review]` ones, the lowest layer of each.
fn load_review_dir(source: &ReviewSource<'_>, instructions: &str, skills: &[String]) -> ReviewDir {
    let mut problems = Vec::new();
    let mut config = read_config(source, &mut problems);
    let global = instructions.trim();
    if global.len() > review::MAX_INSTRUCTIONS_BYTES {
        problems.push(format!(
            "[review] instructions is over {} bytes; ignored",
            review::MAX_INSTRUCTIONS_BYTES
        ));
    } else {
        config.base_instructions.push(global.to_owned());
    }
    match source.read("prompt.md", MAX_REPO_PROMPT_BYTES) {
        Ok(Some(text)) => config.base_instructions.push(text),
        Ok(None) => {}
        Err(error) => problems.push(format!("{REPO_PROMPT}: {error}; ignored")),
    }
    let mut layered: Vec<String> = Vec::new();
    for name in skills.iter().map(|name| name.trim()) {
        if review::valid_skill_name(name) {
            layered.push(name.to_owned());
        } else {
            problems.push(format!(
                "[review] skills: ignored an invalid skill name `{name}`"
            ));
        }
    }
    layered.append(&mut config.skills);
    config.skills = layered;
    let rule_files = source.files("rules", "md", MAX_RULE_FILES, &mut problems);
    let (rules, errors) = review::parse_rules(&rule_files);
    problems.extend(errors);
    let preset_files = source.files("presets", "toml", MAX_PRESET_FILES, &mut problems);
    let (presets, errors) = review::parse_presets(&preset_files, &rules);
    problems.extend(errors);
    let reviewer_files = source.files("reviewers", "md", MAX_REVIEWER_FILES, &mut problems);
    let (specialists, errors) = review::parse_specialists(&reviewer_files);
    problems.extend(errors);
    ReviewDir {
        config,
        rules,
        presets,
        specialists,
        problems,
    }
}

/// `(file name, text)` of `.forge/review/<dir>/*.<extension>`, sorted by name;
/// past `cap` files, or a file over [`MAX_REPO_FILE_BYTES`], is a problem.
fn read_dir_files(
    root: &Path,
    dir: &str,
    extension: &str,
    cap: usize,
    problems: &mut Vec<String>,
) -> Vec<(String, String)> {
    let relative = Path::new(".forge/review").join(dir);
    let Ok(root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };
    let full = match std::fs::canonicalize(root.join(&relative)) {
        Ok(full) if full.starts_with(&root) => full,
        Ok(_) => {
            problems.push(format!(
                ".forge/review/{dir}: outside the checkout; ignored"
            ));
            return Vec::new();
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            problems.push(format!(".forge/review/{dir}: {error}; ignored"));
            return Vec::new();
        }
    };
    let Ok(entries) = std::fs::read_dir(&full) else {
        return Vec::new();
    };
    let mut names = std::collections::BTreeSet::new();
    let mut total = 0usize;
    for name in entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|ext| ext == extension)
        })
    {
        total += 1;
        names.insert(name);
        // Keep the `cap` names a full sort would have kept, without holding a
        // repository's whole directory in memory first.
        if names.len() > cap {
            names.pop_last();
        }
    }
    if total > cap {
        problems.push(format!(
            ".forge/review/{dir}: only the first {cap} of {total} files were read"
        ));
    }
    names
        .into_iter()
        .filter_map(
            |name| match read_inside(&root, &relative.join(&name), MAX_REPO_FILE_BYTES) {
                Ok(Some(text)) => Some((name, text)),
                Ok(None) => None,
                Err(error) => {
                    problems.push(format!("{name}: {error}"));
                    None
                }
            },
        )
        .collect()
}

/// `.forge/review/context.md`, then `AGENTS.md` and `CLAUDE.md` unless
/// `project_docs` is off, then each `[context] include`, within `max_bytes`
/// together. A file reached twice, by name or through a symlink, is read once.
fn read_context(
    root: &Path,
    source: &ReviewSource<'_>,
    settings: &review::ContextSettings,
    notes: &mut Vec<String>,
) -> Vec<(String, String)> {
    let mut left = u64::try_from(settings.max_bytes).unwrap_or(u64::MAX);
    let mut texts = Vec::new();
    let mut seen = Vec::new();
    let docs: &[&str] = if settings.project_docs {
        &PROJECT_DOCS
    } else {
        &[]
    };
    let paths = std::iter::once((REVIEW_CONTEXT, true))
        .chain(docs.iter().map(|path| (*path, true)))
        .chain(settings.include.iter().map(|path| (path.as_str(), false)));
    for (path, optional) in paths {
        let full = root.join(path);
        let identity = std::fs::canonicalize(&full).unwrap_or(full);
        if seen.contains(&identity) {
            continue;
        }
        seen.push(identity);
        let read = if path == REVIEW_CONTEXT {
            source.read("context.md", left)
        } else {
            read_inside(root, Path::new(path), left)
        };
        match read {
            Ok(Some(text)) => {
                left = left.saturating_sub(u64::try_from(text.len()).unwrap_or(u64::MAX));
                texts.push((path.to_owned(), text));
            }
            Ok(None) if optional => {}
            Ok(None) => notes.push(format!("review context: {path} is missing; skipped")),
            Err(error) => notes.push(format!("review context: {path}: {error}; skipped")),
        }
    }
    texts
}

/// A repository file inside `root`, as [`read_inside`] reads it.
pub(crate) fn read_repo_file(
    root: &Path,
    relative: &str,
    cap: u64,
) -> Result<Option<String>, String> {
    read_inside(root, Path::new(relative), cap)
}

/// A file of the checkout up to `cap` bytes: `Ok(None)` when it does not
/// exist, an error when it escapes the checkout, is not a file, is over the
/// cap or cannot be read as text.
fn read_inside(root: &Path, relative: &Path, cap: u64) -> Result<Option<String>, String> {
    let root = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
    let full = match std::fs::canonicalize(root.join(relative)) {
        Ok(full) => full,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if !full.starts_with(&root) {
        return Err("outside the checkout".into());
    }
    let meta = std::fs::metadata(&full).map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err("not a file".into());
    }
    if meta.len() > cap {
        return Err(format!("over the {cap}-byte budget"));
    }
    let mut text = String::new();
    std::fs::File::open(&full)
        .and_then(|file| file.take(cap).read_to_string(&mut text))
        .map_err(|error| error.to_string())?;
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_github_remote_is_fetched_again_with_ghs_login() {
        let mut github = crate::config::GithubConfig {
            enterprise_hosts: vec!["GHE.Corp.Example".into()],
            ..Default::default()
        };
        assert_eq!(
            gh_login_url("git@github.com:Acme/Forge.git", 25, &github).as_deref(),
            Some("https://github.com/Acme/Forge.git")
        );
        assert_eq!(
            gh_login_url("ssh://git@ghe.corp.example/acme/forge", 25, &github).as_deref(),
            Some("https://ghe.corp.example/acme/forge.git")
        );
        for elsewhere in [
            "git@gitlab.com:acme/forge.git",
            "/srv/git/forge.git",
            "git@github.com:acme/-x.git",
        ] {
            assert_eq!(gh_login_url(elsewhere, 25, &github), None, "{elsewhere}");
        }
        github.enterprise_hosts.clear();
        assert_eq!(
            gh_login_url("git@ghe.corp.example:acme/forge.git", 25, &github),
            None
        );
    }

    #[test]
    fn a_sweep_empties_the_pack_root_but_keeps_it_for_the_trust_it_carries() {
        let home = tempfile::tempdir().expect("tempdir");
        let root = packs_root(home.path());
        create_pack_dir(&root.join("old")).expect("pack");
        std::fs::write(root.join("old").join("pack.md"), "x").expect("write");
        std::fs::write(root.join("stray"), "x").expect("write");
        sweep_packs(home.path());
        assert!(root.is_dir());
        assert_eq!(std::fs::read_dir(&root).expect("list").count(), 0);
    }

    fn cached(
        repository: &str,
        number: u32,
        project: Option<ProjectId>,
        body: &str,
    ) -> domain::PullRequest {
        domain::PullRequest {
            project_id: project,
            repository: repository.into(),
            host: "github.com".into(),
            number,
            title: String::new(),
            body: body.into(),
            body_truncated: false,
            url: String::new(),
            author: String::new(),
            base_ref: "main".into(),
            head_ref: "topic".into(),
            is_draft: false,
            review_decision: None,
            labels: Vec::new(),
            assignees: Vec::new(),
            review_requests: Vec::new(),
            additions: 0,
            deletions: 0,
            changed_files: 0,
            comment_count: 0,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
            relations: domain::PullRequestRelations {
                assigned: false,
                review_requested: false,
                authored: false,
            },
        }
    }

    #[test]
    fn a_cached_pull_request_is_matched_by_its_remote_then_by_its_project() {
        let project = ProjectId::new();
        let remotes = vec![
            (
                "upstream".to_owned(),
                "git@github.com:acme/widgets.git".to_owned(),
            ),
            ("fork".to_owned(), "/tmp/fork.git".to_owned()),
        ];
        let known = vec![
            cached("Acme/Widgets", 7, None, "hosted"),
            cached("acme/other", 7, Some(ProjectId::new()), "another project"),
            cached("acme/widgets", 8, Some(project), "another number"),
        ];
        let (remote, pr) =
            cached_pull_request(known.clone(), &remotes, Some(project), 7).expect("hosted");
        assert_eq!(
            (remote.as_deref(), pr.body.as_str()),
            (Some("upstream"), "hosted")
        );

        let listed = vec![cached("acme/elsewhere", 8, Some(project), "listed")];
        let (remote, pr) = cached_pull_request(listed, &remotes, Some(project), 8).expect("listed");
        assert_eq!((remote, pr.body.as_str()), (None, "listed"));
        assert!(
            cached_pull_request(known, &remotes, None, 8).is_none(),
            "a pull request listed for another project, or none, is not this one"
        );
    }

    #[test]
    fn a_working_tree_reads_the_one_open_pull_request_of_its_branch() {
        let project = ProjectId::new();
        let mine = cached("acme/widgets", 7, Some(project), "mine");
        let elsewhere = cached("acme/other", 8, Some(ProjectId::new()), "another project");
        let mut other_branch = cached("acme/widgets", 9, Some(project), "another branch");
        other_branch.head_ref = "side".into();
        let known = vec![elsewhere, mine.clone(), other_branch];
        assert_eq!(
            branch_pull_request(known.clone(), project, "topic").map(|pr| pr.number),
            Some(7)
        );
        assert_eq!(branch_pull_request(known, project, "main"), None);

        let fork = cached("someone/widgets", 10, Some(project), "a fork's topic");
        assert_eq!(
            branch_pull_request(vec![mine, fork], project, "topic"),
            None,
            "two heads named alike are not this branch's for certain"
        );
        let mut into_itself = cached("acme/widgets", 11, Some(project), "");
        into_itself.base_ref = "topic".into();
        assert_eq!(
            branch_pull_request(vec![into_itself], project, "topic"),
            None
        );
    }

    #[test]
    fn the_answer_budget_is_capped_at_a_day() {
        assert_eq!(answer_budget(900), Duration::from_secs(900));
        assert_eq!(answer_budget(u64::MAX), Duration::from_secs(24 * 3600));
    }

    #[test]
    fn review_files_keep_the_sorted_prefix_and_report_the_rest() {
        let dir = tempfile::tempdir().expect("temp dir");
        let rules = dir.path().join(".forge/review/rules");
        std::fs::create_dir_all(&rules).expect("rules directory");
        for index in 0..(MAX_RULE_FILES + 2) {
            std::fs::write(rules.join(format!("{index:03}.md")), "").expect("rule file");
        }
        let mut problems = Vec::new();
        let files = read_dir_files(dir.path(), "rules", "md", MAX_RULE_FILES, &mut problems);
        assert_eq!(files.len(), MAX_RULE_FILES);
        assert_eq!(files.first().map(|(name, _)| name.as_str()), Some("000.md"));
        assert_eq!(files.last().map(|(name, _)| name.as_str()), Some("099.md"));
        assert!(problems.iter().any(|note| note.contains("only the first")));
    }

    #[test]
    fn review_rule_directory_outside_the_checkout_is_refused() {
        let root = tempfile::tempdir().expect("checkout");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("secret.md"), "text").expect("secret");
        let rules = root.path().join(".forge/review/rules");
        std::fs::create_dir_all(rules.parent().expect("review dir")).expect("review dir");
        std::os::unix::fs::symlink(outside.path(), &rules).expect("symlink");

        let mut problems = Vec::new();
        let files = read_dir_files(root.path(), "rules", "md", MAX_RULE_FILES, &mut problems);
        assert!(files.is_empty());
        assert!(problems
            .iter()
            .any(|note| note.contains("outside the checkout")));
        assert!(!problems.iter().any(|note| note.contains("secret.md")));
    }
}
