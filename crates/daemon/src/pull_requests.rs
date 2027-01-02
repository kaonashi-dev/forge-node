//! Pull-request source resolution, caching, and GitHub result mapping.
//!
//! Remote state is never persisted. The daemon resolves local Git remotes on a
//! worker thread, then performs at most one `gh api graphql` call per eligible
//! host. The core mutex is not held during either kind of subprocess work.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use domain::{
    ProjectId, PullRequest, PullRequestFailure, PullRequestFailureKind, PullRequestLabel,
    PullRequestRelations, PullRequestSource, PullRequestSourceStatus, PullRequestState,
    PullRequestViewer, ReviewDecision, Timestamp,
};
use git_service::{GitError, GitHubPullRequest, GitHubRepo, PullRequestReviewDecision};

use crate::config::GithubConfig;

/// A remote listing is reused for one minute when it answers the same query.
const CACHE_TTL: Duration = Duration::from_secs(60);
const OTHER_PROJECTS: usize = 3;
/// Pull requests opened by URL that a listing refresh keeps; the oldest goes first.
const MAX_PINNED: usize = 8;
/// Forgotten pull requests a read that started earlier is filtered against. A
/// read lasts one `gh` timeout, and nobody merges this many inside one.
const MAX_FORGOTTEN: usize = 64;

/// `(host, owner/name, number)`, lowercased: GitHub matches both case-insensitively.
type PullRequestKey = (String, String, u32);

fn key_of(host: &str, repository: &str, number: u32) -> PullRequestKey {
    (
        host.to_ascii_lowercase(),
        repository.to_ascii_lowercase(),
        number,
    )
}

/// Per-pull-request work that coalesces against itself and nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum InFlight {
    Fetch,
    MergeContext,
    Merge,
}

/// A completed pull-request refresh, plus the pull requests read one at a time.
#[derive(Default)]
struct Listing {
    fetched_at: Option<Instant>,
    fingerprint: u64,
    state: PullRequestState,
}

#[derive(Default)]
pub struct Cache {
    current: Listing,
    recent: VecDeque<Listing>,
    pinned: VecDeque<PullRequest>,
    in_flight: HashSet<(InFlight, PullRequestKey)>,
    /// Bumped by every mutation a host read that started earlier cannot have seen.
    generation: u64,
    /// Each forgotten key with the generation its forgetting started.
    forgotten: VecDeque<(u64, PullRequestKey)>,
}

impl Cache {
    /// Return the cached state without resolving Git remotes or invoking `gh`.
    #[must_use]
    pub fn snapshot(&self) -> PullRequestState {
        let mut state = self.current.state.clone();
        state.pull_requests.extend(self.pinned.iter().cloned());
        dedupe_and_sort(&mut state.pull_requests);
        state
    }

    /// Return a fresh answer when it was produced for the same query.
    #[must_use]
    pub fn fresh(&mut self, fingerprint: u64) -> Option<PullRequestState> {
        self.fresh_at(fingerprint, Instant::now())
    }

    /// Taken before a host read and handed back with its answer to [`Self::update`] or [`Self::pin_read`].
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Replace the completed refresh associated with `fingerprint`, read from
    /// `generation`. A read that a mutation overtook is kept for display, minus
    /// what was forgotten since, but never answers a later ask as fresh.
    pub fn update(&mut self, fingerprint: u64, state: PullRequestState, generation: u64) {
        self.update_at(fingerprint, state, generation, Instant::now());
    }

    /// Force the next matching lookup to refresh while retaining the last
    /// snapshot until its replacement arrives.
    pub fn invalidate(&mut self) {
        self.current.fetched_at = None;
        self.recent.clear();
        self.generation += 1;
    }

    /// [`Self::pin`] a pull request read from `generation`, unless it was forgotten since.
    #[must_use]
    pub fn pin_read(&mut self, pull_request: PullRequest, generation: u64) -> bool {
        let key = key_of(
            &pull_request.host,
            &pull_request.repository,
            pull_request.number,
        );
        if self.forgotten_since(generation, &key) {
            return false;
        }
        self.pin(pull_request);
        true
    }

    /// Keep `pull_request` in every snapshot until [`MAX_PINNED`] newer ones push it out.
    pub fn pin(&mut self, pull_request: PullRequest) {
        let key = key_of(
            &pull_request.host,
            &pull_request.repository,
            pull_request.number,
        );
        self.pinned
            .retain(|pinned| key_of(&pinned.host, &pinned.repository, pinned.number) != key);
        self.pinned.push_back(pull_request);
        while self.pinned.len() > MAX_PINNED {
            self.pinned.pop_front();
        }
    }

    /// The project the cached listing was narrowed to.
    #[must_use]
    pub fn scope(&self) -> Option<ProjectId> {
        self.current.state.project_id
    }

    /// Drop a pull request that is no longer open from the listing and the pins.
    fn forget(&mut self, key: &PullRequestKey) {
        let other = |pr: &PullRequest| key_of(&pr.host, &pr.repository, pr.number) != *key;
        self.current.state.pull_requests.retain(other);
        self.recent.clear();
        self.pinned.retain(other);
        self.forgotten.push_back((self.generation, key.clone()));
        while self.forgotten.len() > MAX_FORGOTTEN {
            self.forgotten.pop_front();
        }
        self.generation += 1;
    }

    fn forgotten_since(&self, generation: u64, key: &PullRequestKey) -> bool {
        self.forgotten
            .iter()
            .any(|(at, forgotten)| *at >= generation && forgotten == key)
    }

    /// `false` when the same work on the same pull request is already in flight.
    fn begin(&mut self, kind: InFlight, key: PullRequestKey) -> bool {
        self.in_flight.insert((kind, key))
    }

    fn end(&mut self, kind: InFlight, key: PullRequestKey) {
        self.in_flight.remove(&(kind, key));
    }

    fn show(&mut self, listing: Listing) {
        let old = std::mem::replace(&mut self.current, listing);
        if old.state.project_id.is_some()
            && old.state.project_id != self.scope()
            && old.fetched_at.is_some()
        {
            self.recent.push_front(old);
            self.recent.truncate(OTHER_PROJECTS);
        }
    }

    fn fresh_at(&mut self, fingerprint: u64, now: Instant) -> Option<PullRequestState> {
        let fresh = |entry: &Listing| {
            entry.fingerprint == fingerprint
                && entry
                    .fetched_at
                    .is_some_and(|at| now.saturating_duration_since(at) < CACHE_TTL)
        };
        if !fresh(&self.current) {
            let index = self.recent.iter().position(fresh)?;
            let listing = self.recent.remove(index)?;
            self.show(listing);
        }
        Some(self.snapshot())
    }

    fn update_at(
        &mut self,
        fingerprint: u64,
        mut state: PullRequestState,
        generation: u64,
        now: Instant,
    ) {
        let overtaken = generation != self.generation;
        if overtaken {
            state.pull_requests.retain(|pr| {
                !self.forgotten_since(generation, &key_of(&pr.host, &pr.repository, pr.number))
            });
        }
        if let Some(i) = self
            .recent
            .iter()
            .position(|x| x.state.project_id == state.project_id)
        {
            if let Some(previous) = self.recent.remove(i) {
                self.show(previous);
            }
        }
        if state.error.is_some() && self.current.fingerprint == fingerprint && !overtaken {
            let old = &mut self.current.state;
            if state
                .sources
                .iter()
                .map(source_identity)
                .eq(old.sources.iter().map(source_identity))
            {
                state.pull_requests = std::mem::take(&mut old.pull_requests);
                state.viewers = std::mem::take(&mut old.viewers);
                state.refreshed_at = old.refreshed_at.or(state.refreshed_at);
            }
        }
        self.pinned.retain(|pr| {
            !state.sources.iter().any(|s| {
                s.host
                    .as_ref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&pr.host))
                    && s.repository
                        .as_ref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(&pr.repository))
                    && s.merged.contains(&pr.number)
            })
        });
        self.show(Listing {
            fingerprint,
            state,
            fetched_at: (!overtaken).then_some(now),
        });
    }
}

fn source_identity(source: &PullRequestSource) -> (ProjectId, Option<&str>, Option<&str>) {
    (
        source.project_id,
        source.host.as_deref(),
        source.repository.as_deref(),
    )
}

/// The project data copied while the daemon core lock is held.
pub(crate) type ProjectSource = (ProjectId, Option<PathBuf>);

/// One eligible GitHub repository and the Forge project that supplied it.
#[derive(Clone, Debug)]
struct EligibleRepository {
    project_id: ProjectId,
    repository: GitHubRepo,
}

/// Fully resolved local inputs to a host refresh.
pub(crate) struct Query {
    sources: Vec<PullRequestSource>,
    failures: Vec<PullRequestFailure>,
    repositories: Vec<EligibleRepository>,
}

/// Resolve every project's default remote using one local Git command each.
///
/// `github.com` is always eligible. A syntactically valid remote on another
/// host is eligible only when that host is explicitly configured as GHES; URL
/// syntax alone cannot distinguish GitHub Enterprise from GitLab or Bitbucket.
pub(crate) fn resolve(projects: Vec<ProjectSource>, config: &GithubConfig) -> Query {
    let enterprise_hosts: HashSet<String> = config
        .enterprise_hosts
        .iter()
        .filter_map(|host| normalize_configured_host(host))
        .collect();
    let mut projects = projects;
    projects.sort_unstable_by_key(|(project_id, _)| *project_id);

    let mut sources = Vec::with_capacity(projects.len());
    let mut failures = Vec::new();
    let mut repositories = Vec::new();
    for (project_id, git_root) in projects {
        let Some(git_root) = git_root else {
            sources.push(source(
                project_id,
                None,
                None,
                PullRequestSourceStatus::NoGitRepository,
            ));
            continue;
        };

        let remotes = match git_service::list_remotes(&git_root) {
            Ok(remotes) => remotes,
            Err(error) => {
                sources.push(source(
                    project_id,
                    None,
                    None,
                    PullRequestSourceStatus::Failed,
                ));
                failures.push(PullRequestFailure {
                    host: String::new(),
                    repository: None,
                    kind: PullRequestFailureKind::HostRefused,
                    message: format!("could not list project remotes: {error}"),
                });
                continue;
            }
        };
        let Some((_, remote_url)) = remotes
            .iter()
            .find(|(name, _)| name == "origin")
            .or_else(|| remotes.first())
        else {
            sources.push(source(
                project_id,
                None,
                None,
                PullRequestSourceStatus::NoRemote,
            ));
            continue;
        };
        let Some(mut repository) = git_service::parse_remote_url(remote_url) else {
            sources.push(source(
                project_id,
                None,
                None,
                PullRequestSourceStatus::InvalidRemote,
            ));
            continue;
        };

        repository.host.make_ascii_lowercase();
        let identity = repository.name_with_owner();
        let host = repository.host.clone();
        if host != "github.com" && !enterprise_hosts.contains(&host) {
            sources.push(source(
                project_id,
                Some(host),
                Some(identity),
                PullRequestSourceStatus::UnsupportedHost,
            ));
            continue;
        }

        sources.push(source(
            project_id,
            Some(host),
            Some(identity),
            PullRequestSourceStatus::Ready,
        ));
        repositories.push(EligibleRepository {
            project_id,
            repository,
        });
    }

    Query {
        sources,
        failures,
        repositories,
    }
}

fn normalize_configured_host(host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// GitHub's own alphabet for owners and repositories, which also keeps a
/// value from reading as a `gh` flag.
fn valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 100
        && !segment.starts_with('-')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The repository to ask, or why the request names none Forge may ask.
pub(crate) fn single_target(
    host: &str,
    repository: &str,
    number: u32,
    config: &GithubConfig,
) -> Result<GitHubRepo, String> {
    let host = normalize_configured_host(host).ok_or("the URL names no host")?;
    let enterprise = config
        .enterprise_hosts
        .iter()
        .filter_map(|configured| normalize_configured_host(configured))
        .any(|configured| configured == host);
    if host != "github.com" && !enterprise {
        return Err(format!(
            "{host} is not github.com or a host listed in [github] enterprise_hosts"
        ));
    }
    let Some((owner, name)) = repository.split_once('/') else {
        return Err("the repository must be owner/name".into());
    };
    if !valid_segment(owner) || !valid_segment(name) {
        return Err("the repository must be owner/name".into());
    }
    if number == 0 {
        return Err("a pull request number starts at 1".into());
    }
    Ok(GitHubRepo {
        host,
        owner: owner.to_owned(),
        name: name.to_owned(),
    })
}

/// Read one pull request off the core lock, pin it when it is open, and say so.
///
/// Acks when the read starts; a second request for the same pull request
/// while one is in flight coalesces into it.
pub(crate) fn fetch(
    daemon: &std::sync::Arc<crate::Daemon>,
    host: &str,
    repository: &str,
    number: u32,
) -> Result<protocol::Response, protocol::ProtocolError> {
    let target = single_target(host, repository, number, &daemon.config().github)
        .map_err(protocol::ProtocolError::invalid_request)?;
    let key = key_of(&target.host, &target.name_with_owner(), number);
    if !daemon
        .pull_request_cache()
        .begin(InFlight::Fetch, key.clone())
    {
        return Ok(protocol::Response::Ack);
    }
    let echo = (host.to_owned(), repository.to_owned());
    let guard = InFlightGuard {
        daemon: std::sync::Arc::clone(daemon),
        kind: InFlight::Fetch,
        key,
    };
    std::thread::Builder::new()
        .name("forge-pr-fetch".into())
        .spawn(move || {
            let worker = std::sync::Arc::clone(&guard.daemon);
            let error = fetch_and_pin(&worker, &target, number).err();
            if error.is_none() {
                let state = worker.pull_request_cache().snapshot();
                worker
                    .registry
                    .broadcast_domain(protocol::DaemonEvent::PullRequestsUpdated { state });
            }
            worker
                .registry
                .broadcast_domain(protocol::DaemonEvent::PullRequestFetched {
                    host: echo.0,
                    repository: echo.1,
                    number,
                    error,
                });
            drop(guard);
        })
        .map_err(|error| {
            protocol::ProtocolError::new(
                protocol::ErrorCode::IoError,
                format!("cannot start the pull-request read: {error}"),
            )
        })?;
    Ok(protocol::Response::Ack)
}

/// Releases a coalescing key even when the worker panics, or never starts.
struct InFlightGuard {
    daemon: std::sync::Arc<crate::Daemon>,
    kind: InFlight,
    key: PullRequestKey,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let key = std::mem::take(&mut self.key);
        self.daemon.pull_request_cache().end(self.kind, key);
    }
}

fn not_found(target: &GitHubRepo, number: u32, message: Option<String>) -> String {
    let detail = message
        .map(|message| format!(": {message}"))
        .unwrap_or_default();
    format!(
        "{}#{number} on {} was not found, or this GitHub account cannot see it{detail}",
        target.name_with_owner(),
        target.host
    )
}

/// `Err` naming the state of a pull request that is not open; `verb` is what only an open one can be.
fn require_open(
    lifecycle: git_service::PullRequestLifecycle,
    repository: &str,
    number: u32,
    verb: &str,
) -> Result<(), String> {
    let state = match lifecycle {
        git_service::PullRequestLifecycle::Open => return Ok(()),
        git_service::PullRequestLifecycle::Merged => "merged",
        git_service::PullRequestLifecycle::Closed => "closed",
        git_service::PullRequestLifecycle::Unknown => "not open",
    };
    Err(format!(
        "{repository}#{number} is {state}; only an open pull request can be {verb}"
    ))
}

fn fetch_and_pin(daemon: &crate::Daemon, target: &GitHubRepo, number: u32) -> Result<(), String> {
    let (projects, path_entries) = daemon.pull_request_inputs(None);
    let config = &daemon.config().github;
    let cli = config.cli(path_entries);
    let generation = daemon.pull_request_cache().generation();
    let single =
        git_service::fetch_pull_request_with_cli(&cli, target, number).map_err(|error| {
            let doing = format!("reading {}#{number}", target.name_with_owner());
            classify_host_error(&cli, &target.host, &error, &doing).1
        })?;
    let Some((row, lifecycle)) = single.found else {
        return Err(not_found(target, number, single.message));
    };
    require_open(lifecycle, &row.repository, number, "reviewed")?;
    let owners: HashMap<(String, String), ProjectId> = resolve(projects, config)
        .repositories
        .into_iter()
        .map(|eligible| {
            (
                (
                    eligible.repository.host.to_ascii_lowercase(),
                    eligible.repository.name_with_owner().to_ascii_lowercase(),
                ),
                eligible.project_id,
            )
        })
        .collect();
    let pull_request = map_pull_request(row, single.viewer.as_deref(), &owners)?;
    let repository = pull_request.repository.clone();
    if !daemon
        .pull_request_cache()
        .pin_read(pull_request, generation)
    {
        return Err(format!(
            "{repository}#{number} was merged while it was being read"
        ));
    }
    Ok(())
}

/// Read what a merge message is drafted from, off the core lock.
///
/// Acks when the read starts; a second request for the same pull request
/// while one is in flight coalesces into it.
pub(crate) fn read_merge_context(
    daemon: &std::sync::Arc<crate::Daemon>,
    host: &str,
    repository: &str,
    number: u32,
) -> Result<protocol::Response, protocol::ProtocolError> {
    let target = single_target(host, repository, number, &daemon.config().github)
        .map_err(protocol::ProtocolError::invalid_request)?;
    let key = key_of(&target.host, &target.name_with_owner(), number);
    if !daemon
        .pull_request_cache()
        .begin(InFlight::MergeContext, key.clone())
    {
        return Ok(protocol::Response::Ack);
    }
    let echo = (host.to_owned(), repository.to_owned());
    let guard = InFlightGuard {
        daemon: std::sync::Arc::clone(daemon),
        kind: InFlight::MergeContext,
        key,
    };
    std::thread::Builder::new()
        .name("forge-pr-merge-context".into())
        .spawn(move || {
            let worker = std::sync::Arc::clone(&guard.daemon);
            let (context, error) = match merge_context(&worker, &target, number) {
                Ok(context) => (Some(context), None),
                Err(error) => (None, Some(error)),
            };
            // Released first, so a retry the answer prompts is not coalesced into this read.
            drop(guard);
            worker
                .registry
                .broadcast_domain(protocol::DaemonEvent::PullRequestMergeContextRead {
                    host: echo.0,
                    repository: echo.1,
                    number,
                    context,
                    error,
                });
        })
        .map_err(|error| {
            protocol::ProtocolError::new(
                protocol::ErrorCode::IoError,
                format!("cannot start the merge-context read: {error}"),
            )
        })?;
    Ok(protocol::Response::Ack)
}

fn merge_context(
    daemon: &crate::Daemon,
    target: &GitHubRepo,
    number: u32,
) -> Result<domain::MergeContext, String> {
    let cli = daemon.config().github.cli(daemon.gh_path_entries());
    let read =
        git_service::fetch_merge_context_with_cli(&cli, target, number).map_err(|error| {
            let doing = format!("reading {}#{number}", target.name_with_owner());
            classify_host_error(&cli, &target.host, &error, &doing).1
        })?;
    let Some((context, lifecycle)) = read.found else {
        return Err(not_found(target, number, read.message));
    };
    require_open(lifecycle, &target.name_with_owner(), number, "merged")?;
    Ok(context)
}

/// A `MergePullRequest`'s fields.
pub(crate) struct MergeAsk {
    pub host: String,
    pub repository: String,
    pub number: u32,
    pub method: domain::MergeMethod,
    pub subject: String,
    pub body: String,
    pub head_oid: String,
    pub delete_branch: bool,
}

/// Why a merge request cannot be sent to the host as asked.
fn validate_merge(ask: &MergeAsk) -> Result<(), String> {
    let oid = &ask.head_oid;
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("head_oid must be a full commit id (40 or 64 hex characters)".into());
    }
    if ask.subject.len() > domain::pr_merge::MAX_MERGE_SUBJECT_BYTES {
        return Err(format!(
            "the subject is longer than {} bytes",
            domain::pr_merge::MAX_MERGE_SUBJECT_BYTES
        ));
    }
    if ask.body.len() > domain::pr_merge::MAX_MERGE_BODY_BYTES {
        return Err(format!(
            "the message body is longer than {} bytes",
            domain::pr_merge::MAX_MERGE_BODY_BYTES
        ));
    }
    if ask.subject.contains(['\0', '\n', '\r']) || ask.body.contains('\0') {
        return Err("the subject is one line, and neither part may hold a NUL byte".into());
    }
    if ask.method.takes_message() && ask.subject.trim().is_empty() {
        return Err("a merge commit needs a subject".into());
    }
    Ok(())
}

const MERGE_QUEUED: &str =
    "Added to the merge queue; GitHub merges it when its checks pass and applies the queue's own message.";
const AUTO_MERGE_ON: &str = "Auto-merge is on; it merges when required checks pass.";
const MERGE_UNCONFIRMED: &str =
    "GitHub accepted the merge but its state could not be read back; check the pull request";

/// What a `gh pr merge` that ran came to.
#[derive(Debug, PartialEq, Eq)]
enum MergeOutcome {
    Merged,
    /// Accepted without merging yet, or not confirmed; the sentence for the person.
    Pending(String),
    Refused(String),
    /// No answer in time: the merge may or may not have happened.
    Unknown(String),
}

/// Classify the read-back after `gh pr merge` exited 0, which a merge queue
/// or auto-merge also does. Only `MERGED` counts as merged.
fn accepted_merge(read: Result<git_service::SinglePullRequest, GitError>) -> MergeOutcome {
    let Ok(read) = read else {
        return MergeOutcome::Pending(MERGE_UNCONFIRMED.into());
    };
    match read.found {
        Some((_, git_service::PullRequestLifecycle::Merged)) => MergeOutcome::Merged,
        Some((_, git_service::PullRequestLifecycle::Open)) if read.auto_merge => {
            MergeOutcome::Pending(AUTO_MERGE_ON.into())
        }
        Some((_, git_service::PullRequestLifecycle::Open)) => {
            MergeOutcome::Pending(MERGE_QUEUED.into())
        }
        _ => MergeOutcome::Pending(MERGE_UNCONFIRMED.into()),
    }
}

/// Merge a pull request on its host, off the core lock.
///
/// Acks when the merge starts. A second merge of the same pull request while
/// one runs is refused with `Conflict` rather than coalesced: it may carry a
/// different method or message, and an `Ack` would promise it was sent.
/// After `gh` accepts it, the state is read back: only a merged pull request
/// leaves the listing, and a queued one is reported in `queued`.
pub(crate) fn merge(
    daemon: &std::sync::Arc<crate::Daemon>,
    ask: MergeAsk,
) -> Result<protocol::Response, protocol::ProtocolError> {
    let target = single_target(
        &ask.host,
        &ask.repository,
        ask.number,
        &daemon.config().github,
    )
    .map_err(protocol::ProtocolError::invalid_request)?;
    validate_merge(&ask).map_err(protocol::ProtocolError::invalid_request)?;
    let key = key_of(&target.host, &target.name_with_owner(), ask.number);
    if !daemon
        .pull_request_cache()
        .begin(InFlight::Merge, key.clone())
    {
        return Err(protocol::ProtocolError::conflict(
            "a merge of this pull request is already running",
        ));
    }
    let guard = InFlightGuard {
        daemon: std::sync::Arc::clone(daemon),
        kind: InFlight::Merge,
        key,
    };
    std::thread::Builder::new()
        .name("forge-pr-merge".into())
        .spawn(move || {
            let worker = std::sync::Arc::clone(&guard.daemon);
            let cli = worker.config().github.cli(worker.gh_path_entries());
            let sent = git_service::merge_pull_request_with_cli(
                &cli,
                &target,
                ask.number,
                ask.method,
                ask.subject.trim(),
                &ask.body,
                &ask.head_oid.to_ascii_lowercase(),
                ask.delete_branch,
            );
            let outcome = match sent {
                Ok(()) => accepted_merge(git_service::fetch_pull_request_with_cli(
                    &cli, &target, ask.number,
                )),
                Err(GitError::Timeout { timeout }) => MergeOutcome::Unknown(format!(
                    "GitHub did not answer within {} s; the merge may have happened — \
                     check the pull request before merging again",
                    timeout.as_secs()
                )),
                Err(error) => {
                    let doing = format!("merging {}#{}", target.name_with_owner(), ask.number);
                    MergeOutcome::Refused(classify_host_error(&cli, &target.host, &error, &doing).1)
                }
            };
            let merged = matches!(outcome, MergeOutcome::Merged);
            let without_it = if matches!(outcome, MergeOutcome::Refused(_)) {
                None
            } else {
                let mut cache = worker.pull_request_cache();
                cache.invalidate();
                merged.then(|| {
                    cache.forget(&guard.key);
                    cache.snapshot()
                })
            };
            if let Some(state) = without_it {
                worker
                    .registry
                    .broadcast_domain(protocol::DaemonEvent::PullRequestsUpdated { state });
            }
            let (error, queued) = match outcome {
                MergeOutcome::Merged => (None, None),
                MergeOutcome::Pending(queued) => (None, Some(queued)),
                MergeOutcome::Refused(error) | MergeOutcome::Unknown(error) => (Some(error), None),
            };
            // Released first, so a retry after a refusal is not itself refused as a duplicate.
            drop(guard);
            worker
                .registry
                .broadcast_domain(protocol::DaemonEvent::PullRequestMerged {
                    host: ask.host,
                    repository: ask.repository,
                    number: ask.number,
                    error,
                    queued,
                });
        })
        .map_err(|error| {
            protocol::ProtocolError::new(
                protocol::ErrorCode::IoError,
                format!("cannot start the merge: {error}"),
            )
        })?;
    Ok(protocol::Response::Ack)
}

/// One `RefreshPullRequests`: the project it narrows to, and whether it skips the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RefreshAsk {
    pub scope: Option<ProjectId>,
    pub force: bool,
}

/// What runs after the refresh in flight once `asked` arrives during it.
///
/// The latest ask wins: one the running refresh already answers empties the
/// queue rather than re-reading a scope the person has since left. A queued
/// force for the asked scope survives, since it may follow a mutation the
/// running read started before.
#[must_use]
pub(crate) fn next_refresh(
    running: RefreshAsk,
    queued: Option<RefreshAsk>,
    asked: RefreshAsk,
) -> Option<RefreshAsk> {
    let queued_force = queued.is_some_and(|queued| queued.scope == asked.scope && queued.force);
    if asked.scope == running.scope && (running.force || !asked.force) && !queued_force {
        return None;
    }
    let force = asked.force || queued_force;
    Some(RefreshAsk {
        scope: asked.scope,
        force,
    })
}

/// One listing pass for `ask`: the cached answer when it is fresh for the
/// same question, else a host read that replaces it.
pub(crate) fn read_listing(daemon: &crate::Daemon, ask: RefreshAsk) -> PullRequestState {
    let (mut projects, path_entries) = daemon.pull_request_inputs(ask.scope);
    let config = &daemon.config().github;
    projects.sort_unstable_by_key(|(id, _)| *id);
    let fingerprint = fingerprint(&projects, config, ask.scope);
    let (cached, generation) = {
        let mut cache = daemon.pull_request_cache();
        let cached = if ask.force {
            None
        } else {
            cache.fresh(fingerprint)
        };
        (cached, cache.generation())
    };
    cached.unwrap_or_else(|| {
        let state = refresh(resolve(projects, config), config, path_entries, ask.scope);
        let mut cache = daemon.pull_request_cache();
        cache.update(fingerprint, state, generation);
        cache.snapshot()
    })
}

/// The pull requests the daemon knows for `project`'s own lookups. When the
/// cached listing is narrowed to another project, `project`'s is read from the
/// host without replacing it: the cache holds what the person's view asked for.
pub(crate) fn known_for(daemon: &crate::Daemon, project: Option<ProjectId>) -> Vec<PullRequest> {
    let cache = daemon.pull_request_cache();
    if let Some(entry) = cache.recent.iter().find(|entry| {
        entry.state.project_id == project
            && entry.fetched_at.is_some_and(|at| at.elapsed() < CACHE_TTL)
    }) {
        let mut rows = entry.state.pull_requests.clone();
        rows.extend(cache.pinned.iter().cloned());
        dedupe_and_sort(&mut rows);
        return rows;
    }
    let snapshot = cache.snapshot();
    drop(cache);
    let Some(project) = project else {
        return snapshot.pull_requests;
    };
    if snapshot.project_id.is_none_or(|scope| scope == project) {
        return snapshot.pull_requests;
    }
    let (projects, path_entries) = daemon.pull_request_inputs(Some(project));
    let config = &daemon.config().github;
    let mut known = refresh(
        resolve(projects, config),
        config,
        path_entries,
        Some(project),
    )
    .pull_requests;
    known.extend(snapshot.pull_requests);
    dedupe_and_sort(&mut known);
    known
}

fn source(
    project_id: ProjectId,
    host: Option<String>,
    repository: Option<String>,
    status: PullRequestSourceStatus,
) -> PullRequestSource {
    PullRequestSource {
        project_id,
        host,
        repository,
        status,
        merged: Vec::new(),
    }
}

/// A remote URL edited outside Forge is picked up at expiry or on a forced refresh.
#[must_use]
fn fingerprint(projects: &[ProjectSource], config: &GithubConfig, scope: Option<ProjectId>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // A narrowed listing asks narrower searches, even of the same repositories.
    scope.hash(&mut hasher);

    projects.hash(&mut hasher);

    config.executable.hash(&mut hasher);
    config.timeout_secs.hash(&mut hasher);
    config.include_all_repos.hash(&mut hasher);
    let mut enterprise_hosts: Vec<String> = config
        .enterprise_hosts
        .iter()
        .filter_map(|host| normalize_configured_host(host))
        .collect();
    enterprise_hosts.sort_unstable();
    enterprise_hosts.dedup();
    enterprise_hosts.hash(&mut hasher);
    hasher.finish()
}

/// Query every eligible host and map transport rows into domain state.
///
/// `path_entries` is the resolved login-shell `PATH`: without it a GUI
/// launched from Finder cannot find a `gh` that every terminal on the machine
/// finds.
#[must_use]
pub(crate) fn refresh(
    query: Query,
    config: &GithubConfig,
    path_entries: Vec<PathBuf>,
    scope: Option<ProjectId>,
) -> PullRequestState {
    let Query {
        mut sources,
        mut failures,
        repositories,
    } = query;
    let mut by_host: BTreeMap<String, Vec<EligibleRepository>> = BTreeMap::new();
    for eligible in repositories {
        by_host
            .entry(eligible.repository.host.to_ascii_lowercase())
            .or_default()
            .push(eligible);
    }

    let cli = config.cli(path_entries);
    let queried_hosts = by_host.len();
    let mut successful_hosts = 0usize;
    let mut host_errors = Vec::new();
    let mut viewers = Vec::new();
    let mut pull_requests = Vec::new();

    for (host, eligible) in by_host {
        let repositories: Vec<GitHubRepo> = eligible
            .iter()
            .map(|source| source.repository.clone())
            .collect();
        match git_service::list_pull_requests_with_cli(
            &cli,
            &repositories,
            config.include_all_repos,
            scope.is_some(),
        ) {
            Ok(page) => {
                successful_hosts += 1;
                if let Some(login) = page.viewer.as_deref().filter(|login| !login.is_empty()) {
                    viewers.push(PullRequestViewer {
                        host: host.clone(),
                        login: login.to_string(),
                    });
                }
                apply_page(
                    &host,
                    page,
                    &eligible,
                    &mut sources,
                    &mut failures,
                    &mut pull_requests,
                );
            }
            Err(error) => {
                let (kind, message) =
                    classify_host_error(&cli, &host, &error, &format!("refreshing {host}"));
                mark_host_failed(&mut sources, &host);
                failures.push(PullRequestFailure {
                    host: host.clone(),
                    repository: None,
                    kind,
                    message: message.clone(),
                });
                host_errors.push((host, message));
            }
        }
    }

    dedupe_and_sort(&mut pull_requests);
    viewers.sort_unstable_by(|left, right| left.host.cmp(&right.host));
    let error = if queried_hosts > 0 && successful_hosts == 0 {
        Some(if host_errors.len() == 1 {
            host_errors.pop().expect("one host error").1
        } else {
            let details = host_errors
                .into_iter()
                .map(|(host, message)| format!("{host}: {message}"))
                .collect::<Vec<_>>()
                .join("; ");
            format!("all GitHub hosts failed: {details}")
        })
    } else {
        None
    };

    PullRequestState {
        pull_requests,
        viewers,
        sources,
        failures,
        error,
        refreshed_at: Some(Timestamp::now()),
        project_id: scope,
    }
}

fn apply_page(
    host: &str,
    page: git_service::PullRequestPage,
    eligible: &[EligibleRepository],
    sources: &mut [PullRequestSource],
    failures: &mut Vec<PullRequestFailure>,
    pull_requests: &mut Vec<PullRequest>,
) {
    let viewer = page.viewer.as_deref();
    for source in sources
        .iter_mut()
        .filter(|s| s.host.as_deref() == Some(host))
    {
        if let Some(repository) = &source.repository {
            if let Some(numbers) = page.merged.get(&repository.to_ascii_lowercase()) {
                source.merged.clone_from(numbers);
            }
        }
    }
    let projects: HashMap<(String, String), ProjectId> = eligible
        .iter()
        .map(|eligible| {
            (
                (
                    eligible.repository.host.to_ascii_lowercase(),
                    eligible.repository.name_with_owner().to_ascii_lowercase(),
                ),
                eligible.project_id,
            )
        })
        .collect();

    for (repository, message) in page.failures {
        let repository = (!repository.starts_with('@')).then_some(repository);
        if let Some(repository) = repository.as_deref() {
            mark_repository_failed(sources, host, repository);
        }
        push_failure_once(
            failures,
            PullRequestFailure {
                host: host.to_string(),
                repository: repository.clone(),
                kind: if repository.is_some() {
                    PullRequestFailureKind::RepositoryRefused
                } else {
                    PullRequestFailureKind::HostRefused
                },
                message,
            },
        );
    }

    for row in page.pull_requests {
        let repository = row.repository.clone();
        match map_pull_request(row, viewer, &projects) {
            Ok(pull_request) => pull_requests.push(pull_request),
            Err(message) => {
                mark_repository_failed(sources, host, &repository);
                push_failure_once(
                    failures,
                    PullRequestFailure {
                        host: host.to_string(),
                        repository: Some(repository),
                        kind: PullRequestFailureKind::RepositoryRefused,
                        message,
                    },
                );
            }
        }
    }
}

fn map_pull_request(
    row: GitHubPullRequest,
    viewer: Option<&str>,
    projects: &HashMap<(String, String), ProjectId>,
) -> Result<PullRequest, String> {
    let created_at = Timestamp::parse_rfc3339(&row.created_at)
        .map_err(|error| format!("invalid createdAt for #{}: {error}", row.number))?;
    let updated_at = Timestamp::parse_rfc3339(&row.updated_at)
        .map_err(|error| format!("invalid updatedAt for #{}: {error}", row.number))?;
    let project_id = projects
        .get(&(
            row.host.to_ascii_lowercase(),
            row.repository.to_ascii_lowercase(),
        ))
        .copied();
    let is_viewer =
        |candidate: &str| viewer.is_some_and(|viewer| candidate.eq_ignore_ascii_case(viewer));

    Ok(PullRequest {
        project_id,
        repository: row.repository,
        host: row.host,
        number: row.number,
        title: row.title,
        body: row.body,
        body_truncated: row.body_truncated,
        url: row.url,
        author: row.author.clone(),
        base_ref: row.base_ref,
        head_ref: row.head_ref,
        is_draft: row.is_draft,
        review_decision: row.review_decision.map(map_review_decision),
        labels: row
            .labels
            .into_iter()
            .map(|label| PullRequestLabel {
                name: label.name,
                color: label.color,
            })
            .collect(),
        relations: PullRequestRelations {
            assigned: row.assignees.iter().any(|login| is_viewer(login)),
            review_requested: row.viewer_review_requested
                || row.review_requests.iter().any(|login| is_viewer(login)),
            authored: is_viewer(&row.author),
        },
        assignees: row.assignees,
        review_requests: row.review_requests,
        additions: row.additions,
        deletions: row.deletions,
        changed_files: row.changed_files,
        comment_count: row.comment_count,
        created_at,
        updated_at,
    })
}

fn map_review_decision(decision: PullRequestReviewDecision) -> ReviewDecision {
    match decision {
        PullRequestReviewDecision::Approved => ReviewDecision::Approved,
        PullRequestReviewDecision::ChangesRequested => ReviewDecision::ChangesRequested,
        PullRequestReviewDecision::ReviewRequired => ReviewDecision::ReviewRequired,
        PullRequestReviewDecision::Unknown => ReviewDecision::Unknown,
    }
}

fn mark_host_failed(sources: &mut [PullRequestSource], host: &str) {
    for source in sources.iter_mut().filter(|source| {
        source
            .host
            .as_deref()
            .is_some_and(|source_host| source_host.eq_ignore_ascii_case(host))
    }) {
        source.status = PullRequestSourceStatus::Failed;
    }
}

fn mark_repository_failed(sources: &mut [PullRequestSource], host: &str, repository: &str) {
    for source in sources.iter_mut().filter(|source| {
        source
            .host
            .as_deref()
            .is_some_and(|source_host| source_host.eq_ignore_ascii_case(host))
            && source
                .repository
                .as_deref()
                .is_some_and(|identity| identity.eq_ignore_ascii_case(repository))
    }) {
        source.status = PullRequestSourceStatus::Failed;
    }
}

fn push_failure_once(failures: &mut Vec<PullRequestFailure>, failure: PullRequestFailure) {
    if !failures.contains(&failure) {
        failures.push(failure);
    }
}

/// `gh` exit status for "you are not authenticated".
const GH_AUTH_EXIT: i32 = 4;

/// Classify a host failure, and keep the CLI's own words as *detail*.
///
/// The kind is what the GUI renders; the string is diagnostic. Composing a
/// display sentence here is what put "install gh or set github.executable" on
/// a user's screen: the daemon knows which failure happened, only the panel
/// knows how to say it to a person (see `domain::PullRequestFailureKind`).
///
/// Not-signed-in is separated from every other refusal because it is the one
/// with a remedy the user can act on. `gh` exits 4 for it; older builds only
/// say so on stderr, so both are checked.
fn classify_host_error(
    cli: &git_service::GitHubCli,
    host: &str,
    error: &GitError,
    doing: &str,
) -> (PullRequestFailureKind, String) {
    match error {
        GitError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => (
            PullRequestFailureKind::CliMissing,
            // A bare name was searched, not opened: saying "not found at gh"
            // reads as a broken path, which is what the panel showed.
            if cli.executable.components().count() > 1 {
                format!("GitHub CLI was not found at {}", cli.executable.display())
            } else {
                format!(
                    "GitHub CLI ({}) was not found on PATH",
                    cli.executable.display()
                )
            },
        ),
        GitError::Io(error) => (
            PullRequestFailureKind::HostRefused,
            format!(
                "could not start GitHub CLI {} for {host}: {error}",
                cli.program().display()
            ),
        ),
        GitError::Timeout { timeout } => (
            PullRequestFailureKind::TimedOut,
            format!(
                "GitHub CLI timed out after {}s while {doing}",
                timeout.as_secs()
            ),
        ),
        GitError::CommandFailed { status, stderr, .. } => {
            let kind = if *status == GH_AUTH_EXIT || mentions_authentication(stderr) {
                PullRequestFailureKind::NotSignedIn
            } else {
                PullRequestFailureKind::HostRefused
            };
            let stderr = stderr.trim();
            let detail = if stderr.is_empty() {
                format!("GitHub CLI failed while {doing}")
            } else {
                format!("GitHub CLI failed while {doing}: {stderr}")
            };
            (kind, detail)
        }
        _ => (
            PullRequestFailureKind::HostRefused,
            format!("GitHub CLI failed while {doing}: {error}"),
        ),
    }
}

/// Whether `gh` said the problem is credentials rather than the request.
fn mentions_authentication(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    [
        "gh auth login",
        "not logged",
        "bad credentials",
        "authentication",
        "unauthorized",
        "http 401",
    ]
    .iter()
    .any(|needle| stderr.contains(needle))
}

fn dedupe_and_sort(pull_requests: &mut Vec<PullRequest>) {
    let mut seen = HashSet::new();
    pull_requests.retain(|pull_request| {
        seen.insert((
            pull_request.host.to_ascii_lowercase(),
            pull_request.repository.to_ascii_lowercase(),
            pull_request.number,
        ))
    });
    pull_requests.sort_unstable_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.host.cmp(&right.host))
            .then_with(|| left.repository.cmp(&right.repository))
            .then_with(|| left.number.cmp(&right.number))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_service::PullRequestLabel as GitHubLabel;

    #[test]
    fn a_missing_bare_cli_is_reported_against_path_not_against_a_path_that_never_was() {
        let cli = GithubConfig::default().cli(vec![PathBuf::from("/usr/bin")]);
        let not_found = GitError::Io(std::io::Error::from(std::io::ErrorKind::NotFound));
        let (kind, message) =
            classify_host_error(&cli, "github.com", &not_found, "refreshing github.com");
        assert_eq!(kind, PullRequestFailureKind::CliMissing);
        assert_eq!(message, "GitHub CLI (gh) was not found on PATH");
        assert!(
            !message.contains("not found at gh"),
            "a bare name was searched, not opened"
        );

        let configured = GithubConfig {
            executable: "/opt/homebrew/bin/gh".into(),
            ..GithubConfig::default()
        }
        .cli(Vec::new());
        let (kind, message) = classify_host_error(
            &configured,
            "github.com",
            &not_found,
            "refreshing github.com",
        );
        assert_eq!(kind, PullRequestFailureKind::CliMissing);
        assert_eq!(
            message, "GitHub CLI was not found at /opt/homebrew/bin/gh",
            "a configured path is quoted back, because that one really was opened"
        );
    }

    fn state(title: &str) -> PullRequestState {
        PullRequestState {
            error: Some(title.to_string()),
            ..PullRequestState::default()
        }
    }

    fn query(project_id: ProjectId, root: &str) -> [ProjectSource; 1] {
        [(project_id, Some(root.into()))]
    }

    #[test]
    fn switching_projects_reuses_recent_results_and_a_timeout_preserves_only_its_own_rows() {
        let a = ProjectId::new();
        let b = ProjectId::new();
        let mut cache = Cache::default();
        cache.update(
            1,
            PullRequestState {
                project_id: Some(a),
                ..listing(&[17])
            },
            0,
        );
        cache.update(
            2,
            PullRequestState {
                project_id: Some(b),
                ..listing(&[31])
            },
            0,
        );
        assert_eq!(numbers(&cache.fresh(1).unwrap()), [17]);
        assert_eq!(cache.scope(), Some(a));
        cache.update(
            2,
            PullRequestState {
                project_id: Some(b),
                ..state("timeout")
            },
            0,
        );
        assert_eq!(numbers(&cache.snapshot()), [31]);
        assert_eq!(cache.snapshot().error.as_deref(), Some("timeout"));
        cache.invalidate();
        assert!(cache.fresh(1).is_none());
    }

    #[test]
    fn cache_requires_matching_fingerprint_and_unexpired_ttl() {
        let now = Instant::now();
        let mut cache = Cache::default();
        cache.update_at(7, state("cached"), 0, now);

        assert_eq!(
            cache.fresh_at(7, now).unwrap().error.as_deref(),
            Some("cached")
        );
        assert!(cache.fresh_at(8, now).is_none());
        assert!(cache.fresh_at(7, now + CACHE_TTL).is_none());
    }

    #[test]
    fn invalidation_bypasses_reuse_but_keeps_the_snapshot() {
        let mut cache = Cache::default();
        cache.update(7, state("visible"), 0);
        cache.invalidate();

        assert!(cache.fresh(7).is_none());
        assert_eq!(cache.snapshot().error.as_deref(), Some("visible"));
    }

    #[test]
    fn fingerprint_changes_with_query_or_relevant_config() {
        let first = ProjectId::new();
        let second = ProjectId::new();
        let config = GithubConfig::default();
        let base = fingerprint(&query(first, "Acme/one"), &config, None);

        assert_ne!(base, fingerprint(&query(second, "Acme/one"), &config, None));
        assert_ne!(base, fingerprint(&query(first, "Acme/two"), &config, None));

        let mut configured = config;
        configured.include_all_repos = true;
        assert_ne!(
            base,
            fingerprint(&query(first, "Acme/one"), &configured, None)
        );
    }

    #[test]
    fn mapping_parses_timestamps_and_derives_all_viewer_relations() {
        let project_id = ProjectId::new();
        let projects = HashMap::from([(
            ("github.com".to_string(), "acme/repo".to_string()),
            project_id,
        )]);
        let row = GitHubPullRequest {
            host: "GitHub.com".into(),
            repository: "Acme/Repo".into(),
            number: 42,
            title: "Ready".into(),
            body: "body".into(),
            body_truncated: false,
            url: "https://github.com/Acme/Repo/pull/42".into(),
            author: "Viewer".into(),
            base_ref: "main".into(),
            head_ref: "feature".into(),
            is_draft: false,
            review_decision: Some(PullRequestReviewDecision::Approved),
            labels: vec![GitHubLabel {
                name: "ship".into(),
                color: "00ff00".into(),
            }],
            assignees: vec!["viewer".into()],
            review_requests: vec!["VIEWER".into()],
            viewer_review_requested: false,
            additions: 3,
            deletions: 1,
            changed_files: 2,
            comment_count: 4,
            created_at: "2026-08-24T10:00:00Z".into(),
            updated_at: "2026-08-25T10:00:00Z".into(),
        };

        let mapped = map_pull_request(row, Some("viewer"), &projects).expect("valid row");
        assert_eq!(mapped.project_id, Some(project_id));
        assert_eq!(mapped.review_decision, Some(ReviewDecision::Approved));
        assert_eq!(mapped.labels[0].name, "ship");
        assert!(mapped.relations.assigned);
        assert!(mapped.relations.review_requested);
        assert!(mapped.relations.authored);
        assert_eq!(mapped.updated_at.to_rfc3339(), "2026-08-25T10:00:00Z");
    }

    fn pinned(repository: &str, number: u32) -> PullRequest {
        let row = GitHubPullRequest {
            host: "github.com".into(),
            repository: repository.into(),
            number,
            title: format!("#{number}"),
            body: String::new(),
            body_truncated: false,
            url: format!("https://github.com/{repository}/pull/{number}"),
            author: "alice".into(),
            base_ref: "main".into(),
            head_ref: "topic".into(),
            is_draft: false,
            review_decision: None,
            labels: vec![],
            assignees: vec![],
            review_requests: vec![],
            viewer_review_requested: false,
            additions: 0,
            deletions: 0,
            changed_files: 0,
            comment_count: 0,
            created_at: "2026-08-24T10:00:00Z".into(),
            updated_at: format!("2026-08-24T10:{:02}:00Z", number % 60),
        };
        map_pull_request(row, None, &HashMap::new()).expect("valid row")
    }

    #[test]
    fn a_pinned_pull_request_survives_a_listing_refresh_up_to_the_bound() {
        let mut cache = Cache::default();
        cache.pin(pinned("acme/widgets", 1));
        cache.update(1, state("listed"), 0);
        let numbers = |cache: &Cache| -> Vec<u32> {
            cache
                .snapshot()
                .pull_requests
                .iter()
                .map(|pr| pr.number)
                .collect()
        };
        assert_eq!(numbers(&cache), [1]);
        assert_eq!(cache.fresh(1).expect("fresh").pull_requests.len(), 1);

        cache.update(
            2,
            PullRequestState {
                pull_requests: vec![pinned("Acme/Widgets", 1)],
                ..PullRequestState::default()
            },
            0,
        );
        assert_eq!(numbers(&cache), [1], "listed and pinned is one row");

        for number in 2..=(MAX_PINNED as u32 + 1) {
            cache.pin(pinned("acme/widgets", number));
        }
        cache.update(3, state("empty"), 0);
        let kept = numbers(&cache);
        assert_eq!(kept.len(), MAX_PINNED);
        assert!(!kept.contains(&1), "the oldest pin goes first");
    }

    #[test]
    fn fetches_coalesce_per_pull_request_case_insensitively() {
        let mut cache = Cache::default();
        let fetch = InFlight::Fetch;
        assert!(cache.begin(fetch, key_of("GitHub.com", "Acme/Widgets", 7)));
        assert!(!cache.begin(fetch, key_of("github.com", "acme/widgets", 7)));
        assert!(cache.begin(fetch, key_of("github.com", "acme/widgets", 8)));
        cache.end(fetch, key_of("github.com", "acme/widgets", 7));
        assert!(cache.begin(fetch, key_of("github.com", "acme/widgets", 7)));
    }

    #[test]
    fn a_merge_context_read_or_a_merge_never_waits_on_a_fetch_of_the_same_pull_request() {
        let mut cache = Cache::default();
        let key = key_of("github.com", "acme/widgets", 7);
        assert!(cache.begin(InFlight::Fetch, key.clone()));
        assert!(cache.begin(InFlight::MergeContext, key.clone()));
        assert!(cache.begin(InFlight::Merge, key.clone()));
        assert!(!cache.begin(InFlight::Merge, key));
    }

    #[test]
    fn a_merged_pull_request_leaves_the_listing_and_the_pins() {
        let mut cache = Cache::default();
        cache.pin(pinned("acme/widgets", 7));
        cache.update(
            1,
            PullRequestState {
                pull_requests: vec![pinned("Acme/Widgets", 7), pinned("acme/widgets", 8)],
                ..PullRequestState::default()
            },
            0,
        );
        cache.forget(&key_of("github.com", "acme/widgets", 7));
        let numbers: Vec<u32> = cache
            .snapshot()
            .pull_requests
            .iter()
            .map(|pr| pr.number)
            .collect();
        assert_eq!(numbers, [8]);
    }

    #[test]
    fn a_scoped_and_an_unscoped_listing_never_answer_for_each_other() {
        let project = ProjectId::new();
        let config = GithubConfig::default();
        let query = || query(project, "acme/one");
        let everything = fingerprint(&query(), &config, None);
        let narrowed = fingerprint(&query(), &config, Some(project));
        assert_ne!(everything, narrowed);
        assert_ne!(
            narrowed,
            fingerprint(&query(), &config, Some(ProjectId::new()))
        );
    }

    #[test]
    fn a_refresh_asked_during_another_runs_next_unless_the_running_one_answers_it() {
        let a = Some(ProjectId::new());
        let b = Some(ProjectId::new());
        let ask = |scope, force| RefreshAsk { scope, force };

        assert_eq!(next_refresh(ask(a, false), None, ask(a, false)), None);
        assert_eq!(next_refresh(ask(a, true), None, ask(a, true)), None);
        assert_eq!(
            next_refresh(ask(a, false), None, ask(a, true)),
            Some(ask(a, true)),
            "a forced re-read is not answered by a cached one"
        );
        assert_eq!(
            next_refresh(ask(a, false), None, ask(b, false)),
            Some(ask(b, false))
        );
        assert_eq!(
            next_refresh(ask(a, false), None, ask(None, false)),
            Some(ask(None, false))
        );
        assert_eq!(
            next_refresh(ask(a, false), Some(ask(b, true)), ask(b, false)),
            Some(ask(b, true)),
            "a queued force survives a plain ask for the same scope"
        );
        assert_eq!(
            next_refresh(ask(a, false), Some(ask(b, true)), ask(a, false)),
            None,
            "the latest ask wins, and the running refresh answers it"
        );
        assert_eq!(
            next_refresh(ask(a, true), Some(ask(a, true)), ask(a, false)),
            Some(ask(a, true)),
            "a re-read queued after a mutation outlives a read that started before it"
        );
    }

    fn numbers(state: &PullRequestState) -> Vec<u32> {
        state.pull_requests.iter().map(|pr| pr.number).collect()
    }

    fn listing(numbers: &[u32]) -> PullRequestState {
        PullRequestState {
            pull_requests: numbers
                .iter()
                .map(|&number| pinned("acme/widgets", number))
                .collect(),
            ..PullRequestState::default()
        }
    }

    #[test]
    fn a_listing_read_before_a_merge_does_not_bring_the_merged_pull_request_back() {
        let mut cache = Cache::default();
        cache.update(1, listing(&[7, 8]), cache.generation());
        let before_merge = cache.generation();
        cache.invalidate();
        cache.forget(&key_of("github.com", "acme/widgets", 7));

        cache.update(1, listing(&[7, 8]), before_merge);
        assert_eq!(numbers(&cache.snapshot()), [8]);
        assert!(
            cache.fresh(1).is_none(),
            "an overtaken read never answers the next ask"
        );

        cache.update(1, listing(&[7, 8]), cache.generation());
        assert_eq!(
            numbers(&cache.snapshot()),
            [8, 7],
            "a read that started after the merge is believed"
        );
        assert!(cache.fresh(1).is_some());
    }

    #[test]
    fn a_listing_read_before_an_invalidation_is_shown_but_not_fresh() {
        let mut cache = Cache::default();
        let before = cache.generation();
        cache.invalidate();
        cache.update(1, listing(&[7]), before);
        assert_eq!(numbers(&cache.snapshot()), [7]);
        assert!(cache.fresh(1).is_none());
    }

    #[test]
    fn a_fetch_read_before_a_merge_does_not_pin_the_merged_pull_request() {
        let mut cache = Cache::default();
        let before_merge = cache.generation();
        cache.forget(&key_of("github.com", "acme/widgets", 7));
        assert!(!cache.pin_read(pinned("Acme/Widgets", 7), before_merge));
        assert!(cache.pin_read(pinned("acme/widgets", 8), before_merge));
        assert!(cache.pin_read(pinned("acme/widgets", 7), cache.generation()));
        assert_eq!(numbers(&cache.snapshot()), [8, 7]);
    }

    fn read_back(
        state: &str,
        auto_merge: bool,
    ) -> Result<git_service::SinglePullRequest, GitError> {
        let lifecycle = match state {
            "MERGED" => git_service::PullRequestLifecycle::Merged,
            "OPEN" => git_service::PullRequestLifecycle::Open,
            _ => git_service::PullRequestLifecycle::Closed,
        };
        let row = GitHubPullRequest {
            host: "github.com".into(),
            repository: "acme/widgets".into(),
            number: 7,
            title: String::new(),
            body: String::new(),
            body_truncated: false,
            url: String::new(),
            author: String::new(),
            base_ref: String::new(),
            head_ref: String::new(),
            is_draft: false,
            review_decision: None,
            labels: vec![],
            assignees: vec![],
            review_requests: vec![],
            viewer_review_requested: false,
            additions: 0,
            deletions: 0,
            changed_files: 0,
            comment_count: 0,
            created_at: String::new(),
            updated_at: String::new(),
        };
        Ok(git_service::SinglePullRequest {
            viewer: None,
            found: Some((row, lifecycle)),
            message: None,
            auto_merge,
        })
    }

    #[test]
    fn only_a_merged_read_back_counts_as_merged() {
        assert_eq!(
            accepted_merge(read_back("MERGED", false)),
            MergeOutcome::Merged
        );
        assert_eq!(
            accepted_merge(read_back("OPEN", false)),
            MergeOutcome::Pending(MERGE_QUEUED.into())
        );
        assert_eq!(
            accepted_merge(read_back("OPEN", true)),
            MergeOutcome::Pending(AUTO_MERGE_ON.into())
        );
        assert_eq!(
            accepted_merge(read_back("CLOSED", false)),
            MergeOutcome::Pending(MERGE_UNCONFIRMED.into())
        );
        let timed_out = GitError::Timeout {
            timeout: Duration::from_secs(60),
        };
        assert_eq!(
            accepted_merge(Err(timed_out)),
            MergeOutcome::Pending(MERGE_UNCONFIRMED.into())
        );
        let unseen = git_service::SinglePullRequest {
            viewer: None,
            found: None,
            message: None,
            auto_merge: false,
        };
        assert_eq!(
            accepted_merge(Ok(unseen)),
            MergeOutcome::Pending(MERGE_UNCONFIRMED.into())
        );
    }

    fn merge_ask(method: domain::MergeMethod, subject: &str, body: &str, oid: &str) -> MergeAsk {
        MergeAsk {
            host: "github.com".into(),
            repository: "acme/widgets".into(),
            number: 7,
            method,
            subject: subject.into(),
            body: body.into(),
            head_oid: oid.into(),
            delete_branch: false,
        }
    }

    #[test]
    fn a_merge_is_refused_before_it_reaches_the_host_when_it_cannot_be_sent_as_asked() {
        use domain::pr_merge::{MAX_MERGE_BODY_BYTES, MAX_MERGE_SUBJECT_BYTES};
        use domain::MergeMethod::{Rebase, Squash};
        let sha1 = "a".repeat(40);
        let sha256 = "B".repeat(64);
        assert!(validate_merge(&merge_ask(Squash, "Ship (#7)", "- one", &sha1)).is_ok());
        assert!(validate_merge(&merge_ask(Squash, "Ship (#7)", "", &sha256)).is_ok());
        assert!(
            validate_merge(&merge_ask(Rebase, "", "", &sha1)).is_ok(),
            "a rebase takes no message"
        );

        for refused in [
            merge_ask(Squash, "Ship", "", "abc123"),
            merge_ask(Squash, "Ship", "", &"g".repeat(40)),
            merge_ask(Squash, "Ship", "", &format!("{sha1}0")),
            merge_ask(Squash, "  ", "", &sha1),
            merge_ask(Squash, "Ship\nmore", "", &sha1),
            merge_ask(Squash, "Ship\0", "", &sha1),
            merge_ask(Squash, "Ship", "body\0", &sha1),
            merge_ask(Squash, &"s".repeat(MAX_MERGE_SUBJECT_BYTES + 1), "", &sha1),
            merge_ask(Squash, "Ship", &"b".repeat(MAX_MERGE_BODY_BYTES + 1), &sha1),
        ] {
            assert!(
                validate_merge(&refused).is_err(),
                "{:?} / {} bytes / {}",
                refused.subject.get(..16),
                refused.body.len(),
                refused.head_oid
            );
        }
    }

    #[test]
    fn only_github_and_configured_enterprise_hosts_are_asked() {
        let config = GithubConfig {
            enterprise_hosts: vec!["GHE.Example.test".into()],
            ..GithubConfig::default()
        };
        let ok = single_target("GitHub.com", "acme/widgets", 7, &config).expect("github");
        assert_eq!(
            (ok.host.as_str(), ok.name_with_owner()),
            ("github.com", "acme/widgets".into())
        );
        assert!(single_target("ghe.example.test", "team/svc", 1, &config).is_ok());
        for (host, repository, number) in [
            ("gitlab.com", "acme/widgets", 7),
            ("github.com.evil.test", "acme/widgets", 7),
            ("github.com", "acme", 7),
            ("github.com", "acme/widgets/extra", 7),
            ("github.com", "-acme/widgets", 7),
            ("github.com", "acme/wid gets", 7),
            ("github.com", "acme/widgets", 0),
        ] {
            assert!(
                single_target(host, repository, number, &config).is_err(),
                "{host} {repository} {number}"
            );
        }
    }
}
