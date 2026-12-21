//! `config.toml` loading. The daemon is the only reader; the GUI shows and
//! reveals the file's path. `ReloadConfig` re-reads it while running except
//! `RESTART_KEYS`, and a missing file yields defaults.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub terminal: TerminalConfig,
    pub sessions: SessionsConfig,
    pub worktrees: WorktreesConfig,
    pub git: GitConfig,
    pub github: GithubConfig,
    pub commit_message: CommitMessageConfig,
    pub review: ReviewConfig,
    pub pull_requests: PullRequestsConfig,
    pub editor: EditorConfig,
    pub definitions: DefinitionsConfig,
    pub lsp: LspConfig,
    pub daemon: DaemonConfig,
    pub orchestration: OrchestrationConfig,
    pub spec_runs: SpecRunsConfig,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    pub scrollback_lines: u32,
    /// Reserved: accepted, not read yet.
    pub font_family: String,
    /// Reserved: accepted, not read yet.
    pub font_size: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionsConfig {
    pub kill_grace_ms: u64,
    /// Empty = use `$SHELL`.
    pub shell: String,
    /// Run shell sessions as login shells (`-l`), the way Ghostty and
    /// Terminal.app do on macOS.
    ///
    /// On by default, so an in-app shell sources the same files as one opened
    /// in the user's own terminal: the login profile (`.zprofile`, `.bash_profile`)
    /// on top of the interactive rc file. Turn it off for a shell that rejects
    /// `-l`, which exits immediately and leaves the session dead on arrival.
    pub login_shell: bool,
    /// The `TERM` advertised to shell sessions.
    ///
    /// Defaults to Ghostty's entry so an in-app shell identifies itself the way
    /// the user's terminal does. The daemon checks that the name has a terminfo
    /// entry and falls back to `xterm-256color` when it has none, so this can
    /// never leave a session with an unusable `TERM`. Note that the VT engine
    /// behind these sessions is our own, not the named terminal's.
    pub term: String,
    /// Empty = find the terminfo database for `term` automatically.
    ///
    /// Set this when the entry lives somewhere the search in
    /// [`crate::terminfo`] does not look; it is exported to sessions as
    /// `TERMINFO`.
    pub terminfo_dir: String,
    /// Keep the session history across daemon restarts.
    ///
    /// Off by default. A PTY never survives the daemon, so every session
    /// row a restart finds is already dead; keeping them turns the tree into a
    /// growing pile of `Orphaned` entries. With this off the daemon drops the
    /// session rows on startup and the app opens on a clean tree; with it on
    /// they are reconciled to `Orphaned` instead and `RestartSession` can bring
    /// one back.
    pub persist_history: bool,

    /// Inactivity (no terminal output *and* no input) after which a live agent
    /// session is reported once, in seconds. `0` disables it.
    ///
    /// Defaults to 30 minutes. An agent that finished its task an hour ago
    /// still holds a PTY, a thread and a full scrollback grid; saying so once
    /// costs nothing and is the only rule on by default. Nothing is ever
    /// stopped on this threshold — see [`idle_stop_after_secs`](Self::idle_stop_after_secs).
    pub idle_warn_after_secs: u64,

    /// Inactivity after which a live session is *stopped*, in seconds. `0`
    /// disables it, which is the default.
    ///
    /// Off unless the user asks for it: ending someone's process is never
    /// something to infer from a timer. When set it must be at least
    /// `idle_warn_after_secs`, or the warning could never fire; the daemon
    /// clamps it rather than silently swallowing the warning.
    /// The stop goes through the normal kill path (SIGTERM to the process
    /// group, SIGKILL after `kill_grace_ms`), so the session ends up `Exited`
    /// and stays restartable.
    pub idle_stop_after_secs: u64,

    /// Allow the idle stop to end a session a client is attached to. Off by
    /// default: a terminal the user is looking at is in use by definition.
    pub idle_stop_attached: bool,

    /// Apply the idle rules to shell sessions as well as agents. Off by
    /// default — a shell sitting at a prompt is the resting state of a
    /// terminal, not a leak.
    pub idle_include_shells: bool,

    /// Age (time since creation, however busy) after which a live session is
    /// reported once, in seconds. `0` disables it, which is the default.
    ///
    /// This is the "open for too long" rule, and unlike inactivity it never
    /// stops anything: a session can be a week old and working perfectly.
    pub long_running_warn_after_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreesConfig {
    /// Empty selects the platform's default managed-worktree root.
    pub root: String,

    /// Files to copy from the main checkout into every worktree Forge creates.
    ///
    /// A managed worktree lives under `worktrees.root`, not next to the
    /// repository, so it starts without the untracked files a project needs to
    /// actually run: `.env`, a local settings file, a certificate. An agent
    /// launched there fails on its first command and the failure looks like a
    /// bug in Forge rather than a missing file.
    ///
    /// Paths are relative to the repository root. A missing source is skipped
    /// silently — a list is a wish, not a requirement — and a path that tries
    /// to escape either tree is refused. Directories are **not** copied: this
    /// is for small secrets and settings, not for `node_modules`.
    pub copy: Vec<String>,

    /// A command run inside every worktree Forge creates, after `copy`.
    ///
    /// Empty = do nothing. Run through `sh -c` from the worktree root, with a
    /// timeout of [`WorktreesConfig::setup_timeout_secs`]. Its output is logged
    /// at `debug` and its failure is a `Skip` with a note in `SharesApplied` — it
    /// never aborts the worktree, which by then exists on disk and is usable.
    pub setup_script: String,

    /// How long [`WorktreesConfig::setup_script`] may run before it is killed.
    pub setup_timeout_secs: u64,

    /// Directories whose worktrees the rescan never adopts, for every project.
    ///
    /// A relative entry resolves against each project's `git_root`; an absolute
    /// one is used as it is. Subtree matching, so an entry covers every worktree
    /// under it. This is the machine-wide escape hatch; the GUI's per-project
    /// rules live in the database and apply without a restart.
    pub ignore: Vec<String>,
}

///
/// Both knobs default to `0`, which reads as "use the built-in behaviour":
/// the `git-service` network timeout, and no automatic fetching.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitConfig {
    /// Timeout for commands that talk to a remote, in seconds.
    ///
    /// Separate from the ADR-008 30 s budget, which is calibrated for local
    /// commands: for `rev-parse`, 30 s means something is broken; for the first
    /// `fetch` of a large monorepo it means the repository is large. `0`
    /// restores the `git-service` default of 120 s.
    pub fetch_timeout_secs: u64,

    /// Reserved: accepted, not read yet. Nothing fetches on a timer; the GUI
    /// fetches when the branch picker opens, which is when a fresh list is
    /// worth something.
    pub auto_fetch_secs: u64,
}

/// GitHub CLI behaviour for pull-request reads and creation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubConfig {
    /// `gh` executable or path. Empty searches the login-shell `PATH`
    /// for `gh`, then falls back to the daemon's own.
    pub executable: String,
    /// Wall-clock budget for one `gh` invocation. `0` uses `GH_TIMEOUT`.
    pub timeout_secs: u64,
    /// Include personal searches outside repositories registered in Forge.
    pub include_all_repos: bool,
    /// Refresh every N seconds. `0` disables background GitHub traffic.
    pub refresh_secs: u64,
    /// Hosts explicitly known to be GitHub Enterprise installations.
    pub enterprise_hosts: Vec<String>,
}

/// The integrated terminal editor, `forge-editor` under the daemon's PTY.
///
/// The buffer travels to the editor over its control socket and a save travels
/// back the same way, so the daemon writes it through `fs-service` with the
/// revision check; `read_only` refuses that path for the session that asked for
/// it, and is a choice rather than the only supported mode.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorConfig {
    /// `forge-editor` executable or path. Empty searches the login-shell
    /// `PATH`, then the binary next to this `forge-daemon` (package layout
    /// and `target/debug` share that). A Finder launch's login PATH does not
    /// include the app bundle directory.
    pub executable: String,
    /// A checker the editor may run on demand, as a command and its arguments.
    ///
    /// Empty and off by default, which is the honest default: the daemon would
    /// be spawning a build in the person's checkout, and what that costs and
    /// whether it is safe is a question only they can answer. Something like
    /// `["cargo", "check", "--message-format=short"]` or `["oxlint"]` — anything
    /// that prints `path:line:col: level: message`.
    #[serde(default)]
    pub diagnostics_command: Vec<String>,
    /// Which surface an integrated editor session presents.
    ///
    /// `dom` spawns `--headless` and the GUI mounts the window of lines it
    /// publishes; `cells` spawns the TUI under a PTY and the GUI paints it as a
    /// terminal. The Rune client wires the editor's chords, find panel and
    /// chrome only to `dom`, so `cells` is a fallback rather than a choice.
    #[serde(default)]
    pub surface: EditorSurface,
}

/// Which providers answer go to definition after any language server.
///
/// The grep heuristic always answers last; these only add precision in front
/// of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DefinitionsConfig {
    /// Wall-clock budget for one lookup, every provider together.
    pub timeout_ms: u64,
    /// The bundled tree-sitter index (Rust, TypeScript, JavaScript, Python, Go).
    pub syntax: bool,
    /// Universal Ctags, when installed. GPL, so it is never bundled; the
    /// probe refuses the BSD `ctags` macOS ships.
    pub ctags: bool,
    pub ctags_executable: String,
    /// Read a prebuilt SCIP index from the checkout root. Precise while the
    /// index is newer than the file asked about, and ignored once it is not.
    pub scip: bool,
    pub scip_indexes: Vec<String>,
}

impl Default for DefinitionsConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 3_000,
            syntax: true,
            ctags: false,
            ctags_executable: "ctags".to_owned(),
            scip: false,
            scip_indexes: vec!["index.scip".to_owned()],
        }
    }
}

impl DefinitionsConfig {
    #[must_use]
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.clamp(200, 30_000))
    }
}

/// Language servers for go to definition. Off by default: a server runs the
/// checkout's build scripts and can hold gigabytes, which is a choice only the
/// person can make.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LspConfig {
    pub enabled: bool,
    /// Servers alive at once; the least recently used idle one is stopped.
    pub max_servers: usize,
    /// Stop a server nobody has asked anything for this long. `0` never.
    pub idle_shutdown_secs: u64,
    /// How long a definition request may take before the next provider answers.
    pub definition_timeout_ms: u64,
    pub initialize_timeout_secs: u64,
    /// `[lsp.languages.<id>]`: `extensions`, `servers` (ids, best first).
    pub languages: std::collections::BTreeMap<String, languages::LanguageOverride>,
    /// `[lsp.servers.<id>]`: any built-in field, or a whole new server.
    pub servers: std::collections::BTreeMap<String, languages::ServerOverride>,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_servers: 4,
            idle_shutdown_secs: 600,
            definition_timeout_ms: 2_000,
            initialize_timeout_secs: 120,
            languages: std::collections::BTreeMap::new(),
            servers: std::collections::BTreeMap::new(),
        }
    }
}

impl LspConfig {
    #[must_use]
    pub fn definition_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.definition_timeout_ms.clamp(100, 30_000))
    }

    #[must_use]
    pub fn registry(&self) -> languages::Registry {
        languages::Registry::with_overrides(&languages::Overrides {
            languages: self.languages.clone(),
            servers: self.servers.clone(),
        })
    }
}

/// What an integrated editor session draws with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EditorSurface {
    /// The TUI under a PTY, painted as a cell grid by the GUI.
    Cells,
    /// A headless host publishing `ViewFrame`s into a DOM surface.
    #[default]
    Dom,
}

/// How the commit dialog drafts a message: one non-interactive run of an
/// installed agent CLI, at low effort. A provider must declare
/// `supports_commit_message`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommitMessageConfig {
    /// `claude` or `opencode`.
    pub provider: String,
    /// Empty: Claude Haiku, or the model OpenCode last switched to. An
    /// OpenCode model may name its variant (`provider/model#variant`).
    pub model: String,
    /// Wall-clock budget for one draft. `0` uses the built-in default.
    pub timeout_secs: u64,
}

impl Default for CommitMessageConfig {
    fn default() -> Self {
        Self {
            provider: "claude".to_owned(),
            model: String::new(),
            timeout_secs: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouterVariant {
    pub provider: String,
    pub model: String,
    pub effort: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouterConfig {
    pub enabled: bool,
    pub model: String,
    pub effort: String,
    pub timeout_secs: u64,
    pub variant: Option<String>,
    pub variants: std::collections::BTreeMap<String, RouterVariant>,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            model: agents::review_router::DEFAULT_MODEL.into(),
            effort: "low".into(),
            timeout_secs: 10,
            variant: None,
            variants: Default::default(),
        }
    }
}

impl RouterConfig {
    pub(crate) fn selection(&self, provider: &str) -> Option<(&str, &str)> {
        let variant = match self.variant.as_ref() {
            Some(name) => self.variants.get(name)?,
            None => match self.variants.get(provider) {
                Some(variant) => variant,
                None => return Some((&self.model, &self.effort)),
            },
        };
        (variant.provider == provider).then_some((&variant.model, &variant.effort))
    }
}

/// Forge Review's reviewer. `provider` must declare structured review; a run
/// that has not answered within `timeout_secs` fails and its session is stopped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    pub router: RouterConfig,
    pub provider: String,
    pub timeout_secs: u64,
    /// `None` passes no flag, so the provider's own default applies.
    pub model: Option<String>,
    /// `None` passes no flag, so the provider's own default applies.
    pub effort: Option<String>,
    /// Added to every repository's review, before `.forge/review/prompt.md`.
    pub instructions: String,
    /// Skills every reviewer loads by name, before a repository's and a preset's.
    pub skills: Vec<String>,
    /// Agents per review, each hunting one hypothesis; `1` is the single
    /// reviewer. Clamped to `1..=8`; a run may ask for another size.
    pub reviewers: u8,
    pub adaptive_swarm: bool,
    pub specialist_model: Option<String>,
    pub verify_findings: bool,
    /// Review workers alive daemon-wide, a superseded one included.
    pub max_parallel_reviews: usize,
    /// The project knowledge base in `standard` and `deep` packs.
    pub kb_enabled: bool,
    /// Other registered projects' signatures, when the repository lists them.
    pub cross_repo_enabled: bool,
    /// Run `.forge/review/checks.toml`'s targets before a `deep` review.
    pub sandbox_checks: bool,
    /// Sandbox checks may use the network. Only ever the user's choice, never a repository's.
    pub sandbox_network: bool,
    /// Variables copied from the daemon's environment into a sandbox check's; a
    /// `FORGE_*` name is dropped.
    pub sandbox_env_whitelist: Vec<String>,
    /// What a sandbox check may write besides its checkout, its cache and the temp
    /// directory; the same expansion as `[spec_runs] check_write_paths`.
    pub sandbox_write_paths: Vec<String>,
}

impl ReviewConfig {
    #[must_use]
    pub fn reviewer_count(&self, asked: Option<u8>) -> u8 {
        asked.unwrap_or(self.reviewers).clamp(1, 8)
    }
}

impl Default for ReviewConfig {
    fn default() -> Self {
        Self {
            router: RouterConfig::default(),
            provider: "claude".to_owned(),
            timeout_secs: 900,
            model: None,
            effort: None,
            instructions: String::new(),
            skills: Vec::new(),
            reviewers: 3,
            adaptive_swarm: false,
            specialist_model: None,
            verify_findings: false,
            max_parallel_reviews: 2,
            kb_enabled: true,
            cross_repo_enabled: false,
            sandbox_checks: false,
            sandbox_network: false,
            sandbox_env_whitelist: vec!["PATH".to_owned(), "HOME".to_owned()],
            sandbox_write_paths: tool_cache_paths(),
        }
    }
}

/// The background agent behind "Open PR": it drafts the pull request's text,
/// then the daemon commits, pushes and opens it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PullRequestsConfig {
    /// The agent's instructions before the fixed hand-over; empty uses
    /// [`domain::DEFAULT_SYSTEM_PROMPT`].
    pub system_prompt: String,
    /// `None` passes no flag, so the provider's own default applies.
    pub model: Option<String>,
    /// `None` passes no flag, so the provider's own default applies.
    pub effort: Option<String>,
    /// A draft not handed over by then fails and its session is stopped;
    /// `0` is ten minutes.
    pub timeout_secs: u64,
}

impl PullRequestsConfig {
    /// How long the agent gets, never zero.
    #[must_use]
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(if self.timeout_secs == 0 {
            600
        } else {
            self.timeout_secs
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub log_level: String,
}

fn tool_cache_paths() -> Vec<String> {
    [
        "~/.cargo",
        "~/.rustup",
        "~/.bun",
        "~/.npm",
        "~/Library/Caches",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// What a spec run's check may write besides its checkout, its run's `checks/` and the temp
/// directory, under the macOS sandbox. `~` is the user's home; a missing path is dropped.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpecRunsConfig {
    pub check_write_paths: Vec<String>,
}

impl Default for SpecRunsConfig {
    fn default() -> Self {
        Self {
            check_write_paths: tool_cache_paths(),
        }
    }
}

/// Rails for `forgectl`. `enabled` defaults on. The one-writer rule is not a key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OrchestrationConfig {
    pub enabled: bool,
    pub max_active_attempts_per_run: u32,
    pub max_tasks_per_run: u32,
    pub max_run_depth: u32,
    pub max_attempts_per_task: u32,
    pub stall_after_secs: u64,
    /// `none`, `merge`, or `pr`. Anything else is treated as `pr`.
    pub agent_may_integrate: String,
    /// Reserved: accepted, not read yet.
    pub keep_closed_runs_days: u32,
    /// Register `forgectl mcp` in each writable Claude or OpenCode launch, and
    /// word their prompts as MCP tools. Read-only launches never get it.
    pub mcp: bool,
    /// `off`, `read` or `full`: what a session may do to another account's
    /// sessions. Anything else is treated as `off`.
    pub cross_profile: String,
}

impl Default for OrchestrationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_active_attempts_per_run: domain::orchestration::DEFAULT_MAX_ACTIVE_ATTEMPTS,
            max_tasks_per_run: domain::orchestration::DEFAULT_MAX_TASKS,
            max_run_depth: domain::orchestration::DEFAULT_MAX_RUN_DEPTH,
            max_attempts_per_task: domain::orchestration::DEFAULT_MAX_ATTEMPTS,
            stall_after_secs: domain::orchestration::DEFAULT_STALL_AFTER_SECS,
            agent_may_integrate: "pr".to_owned(),
            keep_closed_runs_days: 30,
            mcp: true,
            cross_profile: "read".to_owned(),
        }
    }
}

impl OrchestrationConfig {
    #[must_use]
    pub fn limits(&self) -> domain::orchestration::OrchestrationLimits {
        let permission = match self.agent_may_integrate.trim() {
            "none" => domain::orchestration::IntegratePermission::None,
            "merge" => domain::orchestration::IntegratePermission::Merge,
            "pr" => domain::orchestration::IntegratePermission::Pr,
            _ => domain::orchestration::IntegratePermission::Unrecognized,
        };
        domain::orchestration::OrchestrationLimits {
            max_active_attempts_per_run: self.max_active_attempts_per_run,
            max_tasks_per_run: self.max_tasks_per_run,
            max_run_depth: self.max_run_depth,
            max_attempts_per_task: self.max_attempts_per_task,
            stall_after: std::time::Duration::from_secs(self.stall_after_secs),
            waiting_attention_after: std::time::Duration::from_secs(
                domain::orchestration::WAITING_ATTENTION_SECS,
            ),
            starting_attention_after: std::time::Duration::from_secs(
                domain::orchestration::STARTING_ATTENTION_SECS,
            ),
            agent_may_integrate: permission,
        }
    }
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            scrollback_lines: 10_000,
            font_family: "JetBrains Mono".to_owned(),
            font_size: 13.0,
        }
    }
}

impl Default for SessionsConfig {
    fn default() -> Self {
        Self {
            kill_grace_ms: 3000,
            shell: String::new(),
            login_shell: true,
            term: "xterm-ghostty".to_owned(),
            terminfo_dir: String::new(),
            persist_history: false,
            idle_warn_after_secs: 30 * 60,
            idle_stop_after_secs: 0,
            idle_stop_attached: false,
            idle_include_shells: false,
            long_running_warn_after_secs: 0,
        }
    }
}

impl Default for WorktreesConfig {
    fn default() -> Self {
        Self {
            root: String::new(),
            copy: Vec::new(),
            setup_script: String::new(),
            setup_timeout_secs: 120,
            ignore: Vec::new(),
        }
    }
}

impl GitConfig {
    /// The configured network timeout, or the `git-service` default.
    #[must_use]
    pub fn fetch_timeout(&self) -> std::time::Duration {
        if self.fetch_timeout_secs == 0 {
            git_service::GIT_NETWORK_TIMEOUT
        } else {
            std::time::Duration::from_secs(self.fetch_timeout_secs)
        }
    }
}

impl GithubConfig {
    /// Resolve the executable, timeout, and search path passed to `git-service`.
    ///
    /// `path_entries` is the login-shell `PATH`. A GUI launched from
    /// Finder does not inherit the user's shell `PATH`, so an unconfigured bare
    /// `gh` is unlaunchable there even though it works in every terminal on the
    /// same machine; handing the resolved directories to `git-service` is what
    /// makes the two agree.
    #[must_use]
    pub fn cli(&self, path_entries: Vec<std::path::PathBuf>) -> git_service::GitHubCli {
        git_service::GitHubCli {
            executable: if self.executable.trim().is_empty() {
                "gh".into()
            } else {
                self.executable.trim().into()
            },
            timeout: if self.timeout_secs == 0 {
                git_service::GH_TIMEOUT
            } else {
                std::time::Duration::from_secs(self.timeout_secs)
            },
            path_entries,
        }
    }
}

impl CommitMessageConfig {
    /// The per-draft budget, never zero: a zero would abort every run.
    #[must_use]
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(if self.timeout_secs == 0 {
            60
        } else {
            self.timeout_secs
        })
    }
}

impl Config {
    /// The configuration as TOML for a client to read, defaults filled in.
    /// Language-server option tables are free-form and may carry tokens, so
    /// they are replaced by a marker.
    ///
    /// # Errors
    /// The serializer's message, when a value has no TOML spelling.
    pub fn to_display_toml(&self) -> Result<String, String> {
        let mut shown = self.clone();
        for server in shown.lsp.servers.values_mut() {
            for value in [&mut server.initialization_options, &mut server.settings] {
                if value.is_some() {
                    *value = Some(serde_json::Value::String(REDACTED.to_owned()));
                }
            }
        }
        toml::to_string_pretty(&shown).map_err(|error| error.to_string())
    }
}

/// Stands in for a value [`Config::to_display_toml`] does not show.
pub const REDACTED: &str = "<hidden>";

impl WorktreesConfig {
    /// The setup-script timeout, never zero (a zero would kill it instantly).
    #[must_use]
    pub fn setup_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.setup_timeout_secs.max(1))
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            log_level: "info".to_owned(),
        }
    }
}

/// Errors loading config.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse config.toml: {0}")]
    Parse(#[from] toml::de::Error),
}

impl Config {
    /// Load `config.toml`, returning defaults if the file does not exist.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(ConfigError::Io(e)),
        }
    }

    /// Clamps to 100,000 lines.
    #[must_use]
    pub fn effective_scrollback(&self) -> u32 {
        self.terminal.scrollback_lines.min(100_000)
    }

    #[must_use]
    pub fn kill_grace(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.sessions.kill_grace_ms)
    }

    /// `None` requests terminfo discovery.
    #[must_use]
    pub fn terminfo_dir(&self) -> Option<&Path> {
        let dir = self.sessions.terminfo_dir.trim();
        (!dir.is_empty()).then(|| Path::new(dir))
    }

    /// The effective idle policy for live sessions.
    ///
    /// Each `0` becomes `None` ("off") so the TOML needs no sentinel. A
    /// `idle_stop_after_secs` below `idle_warn_after_secs` is raised to it: the
    /// two thresholds describe one escalation, and a stop that fires before its
    /// own warning would make the warning unreachable.
    #[must_use]
    pub fn idle_policy(&self) -> crate::idle::IdlePolicy {
        let s = &self.sessions;
        let warn_after = opt_secs(s.idle_warn_after_secs);
        let stop_after = opt_secs(s.idle_stop_after_secs).map(|stop| match warn_after {
            Some(warn) => stop.max(warn),
            None => stop,
        });
        crate::idle::IdlePolicy {
            warn_after,
            stop_after,
            long_running_after: opt_secs(s.long_running_warn_after_secs),
            stop_attached: s.idle_stop_attached,
            include_shells: s.idle_include_shells,
        }
    }
}

/// `0` means "off" for every duration in `[sessions]`.
fn opt_secs(secs: u64) -> Option<std::time::Duration> {
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

/// What the daemon reads once while it starts (a thread, a manager, the ledger's
/// limits, the startup purge, a resolved path), as dotted keys or whole sections.
/// `editor.surface` is told to a client once, in `HelloAck`, so it cannot change under a connection.
const RESTART_KEYS: [&str; 17] = [
    "daemon",
    "definitions",
    "editor.surface",
    "lsp",
    "github.refresh_secs",
    "sessions.shell",
    "sessions.term",
    "sessions.terminfo_dir",
    "sessions.persist_history",
    "worktrees.root",
    "orchestration.enabled",
    "orchestration.mcp",
    "orchestration.max_active_attempts_per_run",
    "orchestration.max_tasks_per_run",
    "orchestration.max_run_depth",
    "orchestration.max_attempts_per_task",
    "orchestration.stall_after_secs",
];

fn needs_restart(key: &str) -> bool {
    RESTART_KEYS.iter().any(|restart| {
        key == *restart
            || key
                .strip_prefix(restart)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// A configuration re-read while the daemon runs.
#[derive(Debug)]
pub struct Reload {
    /// `next` with every key in [`RESTART_KEYS`] kept at its running value.
    pub config: Config,
    /// Every dotted key whose value differs, sorted.
    pub changed: Vec<String>,
    /// The changed keys that take effect only after a restart.
    pub restart_required: Vec<String>,
}

/// Compare `next` with the running `current`.
///
/// # Errors
/// Only if a configuration fails to round-trip through JSON, which a valid one does not.
pub fn reload(current: &Config, next: Config) -> Result<Reload, String> {
    let running = serde_json::to_value(current).map_err(|error| error.to_string())?;
    let mut wanted = serde_json::to_value(next).map_err(|error| error.to_string())?;
    let mut before = std::collections::BTreeMap::new();
    let mut after = std::collections::BTreeMap::new();
    flatten("", &running, &mut before);
    flatten("", &wanted, &mut after);
    let mut changed: Vec<String> = before
        .keys()
        .chain(after.keys())
        .filter(|key| before.get(*key) != after.get(*key))
        .cloned()
        .collect();
    changed.sort();
    changed.dedup();
    let restart_required: Vec<String> = changed
        .iter()
        .filter(|key| needs_restart(key))
        .cloned()
        .collect();
    for key in RESTART_KEYS {
        let pointer = format!("/{}", key.replace('.', "/"));
        if let (Some(slot), Some(value)) = (wanted.pointer_mut(&pointer), running.pointer(&pointer))
        {
            *slot = value.clone();
        }
    }
    let config = serde_json::from_value(wanted).map_err(|error| error.to_string())?;
    Ok(Reload {
        config,
        changed,
        restart_required,
    })
}

/// Every leaf of `value` by its dotted key; a list is one leaf.
fn flatten(
    prefix: &str,
    value: &serde_json::Value,
    out: &mut std::collections::BTreeMap<String, serde_json::Value>,
) {
    match value.as_object() {
        Some(fields) => {
            for (name, field) in fields {
                let key = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                flatten(&key, field, out);
            }
        }
        None => {
            out.insert(prefix.to_owned(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn defaults_match_the_plan() {
        let c = Config::default();
        assert_eq!(c.terminal.scrollback_lines, 10_000);
        assert_eq!(c.terminal.font_family, "JetBrains Mono");
        assert_eq!(c.sessions.kill_grace_ms, 3000);
        assert!(c.sessions.shell.is_empty());
        assert!(
            c.sessions.login_shell,
            "shell sessions default to login shells, like the user's own terminal"
        );
        assert_eq!(c.sessions.term, "xterm-ghostty");
        assert!(c.sessions.terminfo_dir.is_empty());
        assert!(
            !c.sessions.persist_history,
            "a fresh start is the default: the daemon drops dead session rows"
        );
        assert_eq!(c.sessions.idle_warn_after_secs, 1800);
        assert_eq!(
            c.sessions.idle_stop_after_secs, 0,
            "stopping a session is opt-in, never a default"
        );
        assert!(!c.sessions.idle_stop_attached);
        assert!(!c.sessions.idle_include_shells);
        assert_eq!(c.sessions.long_running_warn_after_secs, 0);
        assert!(c.worktrees.root.is_empty());
        assert!(
            c.worktrees.copy.is_empty(),
            "copying files into a worktree is opt-in"
        );
        assert!(c.worktrees.setup_script.is_empty());
        assert_eq!(c.worktrees.setup_timeout_secs, 120);
        assert!(
            c.worktrees.ignore.is_empty(),
            "ignoring a folder is opt-in, never a default"
        );
        assert_eq!(
            c.git.fetch_timeout_secs, 0,
            "0 defers to the git-service network default"
        );
        assert_eq!(
            c.git.auto_fetch_secs, 0,
            "background network traffic is never a default"
        );
        assert!(c.github.executable.is_empty());
        assert_eq!(c.github.cli(Vec::new()).executable, Path::new("gh"));
        assert_eq!(c.github.timeout_secs, 0);
        assert_eq!(c.github.cli(Vec::new()).timeout, git_service::GH_TIMEOUT);
        assert!(!c.github.include_all_repos);
        assert_eq!(
            c.github.refresh_secs, 0,
            "background GitHub traffic is never a default"
        );
        assert!(c.github.enterprise_hosts.is_empty());
        assert_eq!(c.daemon.log_level, "info");
    }

    #[test]
    fn the_network_timeout_falls_back_to_the_git_service_default() {
        let mut c = Config::default();
        assert_eq!(c.git.fetch_timeout(), git_service::GIT_NETWORK_TIMEOUT);
        c.git.fetch_timeout_secs = 45;
        assert_eq!(c.git.fetch_timeout(), std::time::Duration::from_secs(45));
    }

    #[test]
    fn an_unknown_integration_permission_fails_closed() {
        let permissions = ["none", "merge", "pr", "no", ""];
        let parsed: Vec<_> = permissions
            .into_iter()
            .map(|value| {
                let mut c = Config::default();
                c.orchestration.agent_may_integrate = value.to_owned();
                c.orchestration.limits().agent_may_integrate
            })
            .collect();
        assert_eq!(
            parsed,
            [
                domain::orchestration::IntegratePermission::None,
                domain::orchestration::IntegratePermission::Merge,
                domain::orchestration::IntegratePermission::Pr,
                domain::orchestration::IntegratePermission::Unrecognized,
                domain::orchestration::IntegratePermission::Unrecognized,
            ]
        );
    }

    #[test]
    fn github_cli_resolves_configured_executable_and_timeout() {
        let mut c = Config::default();
        c.github.executable = " /opt/homebrew/bin/gh ".into();
        c.github.timeout_secs = 15;
        assert_eq!(
            c.github.cli(vec![PathBuf::from("/opt/homebrew/bin")]),
            git_service::GitHubCli {
                executable: "/opt/homebrew/bin/gh".into(),
                timeout: std::time::Duration::from_secs(15),
                path_entries: vec![PathBuf::from("/opt/homebrew/bin")],
            }
        );
    }

    #[test]
    fn a_zero_setup_timeout_never_kills_the_script_instantly() {
        // `0` reads as "off" everywhere else in this file; here it would mean
        // "SIGKILL immediately", which is a trap rather than a setting.
        let mut c = Config::default();
        c.worktrees.setup_timeout_secs = 0;
        assert!(c.worktrees.setup_timeout() >= std::time::Duration::from_secs(1));
    }

    /// The shipped example must parse into the struct it documents; a key
    /// renamed in code and not in the file would otherwise be silently ignored
    /// by `#[serde(default)]` and read as "this setting does nothing".
    #[test]
    fn the_example_config_parses_and_matches_what_it_claims() {
        let text = include_str!("../../../docs/config.example.toml");
        let parsed: Config = toml::from_str(text).expect("docs/config.example.toml must parse");
        // Every value in the example is meant to be a default, so parsing it
        // has to be indistinguishable from parsing nothing at all.
        assert_eq!(parsed, Config::default());
    }

    #[test]
    fn router_variants_never_switch_review_providers() {
        let mut config: Config = toml::from_str(
            r#"
            [review.router.variants.opencode]
            provider = "opencode"
            model = "openai/gpt-6.3-astra"
            effort = "low"
        "#,
        )
        .unwrap();
        let router = &mut config.review.router;
        assert!(router.enabled);
        assert_eq!(router.timeout_secs, 10);
        assert_eq!(
            router.selection("opencode"),
            Some(("openai/gpt-6.3-astra", "low"))
        );
        assert_eq!(
            router.selection("claude"),
            Some(("claude-haiku-5-5", "low"))
        );
        router.variant = Some("opencode".into());
        assert_eq!(router.selection("claude"), None);
        router.variant = Some("missing".into());
        assert_eq!(router.selection("opencode"), None);
    }

    #[test]
    fn reviewer_keys_parse_and_clamp() {
        let c = Config::default();
        assert_eq!((c.review.reviewers, c.review.max_parallel_reviews), (3, 2));
        assert!(c.review.kb_enabled && !c.review.cross_repo_enabled && !c.review.sandbox_checks);
        let c: Config = toml::from_str(
            "[review]\nreviewers = 12\nmax_parallel_reviews = 4\nsandbox_checks = true\n",
        )
        .unwrap();
        assert_eq!(c.review.reviewer_count(None), 8);
        assert_eq!(c.review.reviewer_count(Some(0)), 1);
        assert_eq!(c.review.reviewer_count(Some(5)), 5);
        assert_eq!(c.review.max_parallel_reviews, 4);
        assert!(c.review.sandbox_checks);
    }

    #[test]
    fn the_sandbox_policy_defaults_to_no_network_and_path_and_home() {
        let c = Config::default();
        assert!(!c.review.sandbox_network);
        assert_eq!(c.review.sandbox_env_whitelist, ["PATH", "HOME"]);
        let c: Config = toml::from_str(
            "[review]\nsandbox_network = true\nsandbox_env_whitelist = [\"LANG\"]\n",
        )
        .unwrap();
        assert!(c.review.sandbox_network);
        assert_eq!(c.review.sandbox_env_whitelist, ["LANG"]);
    }

    #[test]
    fn sandbox_and_spec_run_checks_may_write_the_tool_caches_unless_configured_otherwise() {
        let c = Config::default();
        assert_eq!(
            c.spec_runs.check_write_paths,
            [
                "~/.cargo",
                "~/.rustup",
                "~/.bun",
                "~/.npm",
                "~/Library/Caches"
            ]
        );
        assert_eq!(c.review.sandbox_write_paths, c.spec_runs.check_write_paths);
        let c: Config =
            toml::from_str("[spec_runs]\ncheck_write_paths = [\"/opt/cache\"]\n").unwrap();
        assert_eq!(c.spec_runs.check_write_paths, ["/opt/cache"]);
        let c: Config =
            toml::from_str("[review]\nsandbox_write_paths = [\"/opt/cache\"]\n").unwrap();
        assert_eq!(c.review.sandbox_write_paths, ["/opt/cache"]);
    }

    #[test]
    fn review_defaults_to_claude_with_a_fifteen_minute_budget() {
        let c: Config = toml::from_str("[review]\ntimeout_secs = 60\n").unwrap();
        assert_eq!(c.review.provider, "claude");
        assert_eq!(c.review.timeout_secs, 60);
        assert_eq!(Config::default().review.timeout_secs, 900);
    }

    #[test]
    fn partial_toml_fills_in_defaults() {
        let text = r#"
            [terminal]
            font_size = 15.0

            [daemon]
            log_level = "debug"
        "#;
        let c: Config = toml::from_str(text).unwrap();
        assert_eq!(c.terminal.font_size, 15.0);
        assert_eq!(c.terminal.scrollback_lines, 10_000); // default preserved
        assert_eq!(c.daemon.log_level, "debug");
    }

    #[test]
    fn missing_file_yields_defaults() {
        let c = Config::load(Path::new("/nonexistent/forge/config.toml")).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn the_default_policy_only_warns_about_idle_agents() {
        let p = Config::default().idle_policy();
        assert_eq!(p.warn_after, Some(std::time::Duration::from_secs(1800)));
        assert_eq!(p.stop_after, None);
        assert_eq!(p.long_running_after, None);
        assert!(!p.include_shells);
        assert!(p.is_enabled());
    }

    #[test]
    fn zero_disables_a_threshold() {
        let mut c = Config::default();
        c.sessions.idle_warn_after_secs = 0;
        let p = c.idle_policy();
        assert_eq!(p.warn_after, None);
        assert!(!p.is_enabled(), "every rule off means no sweeper at all");
    }

    #[test]
    fn a_stop_threshold_below_its_warning_is_raised_to_it() {
        let mut c = Config::default();
        c.sessions.idle_warn_after_secs = 1800;
        c.sessions.idle_stop_after_secs = 60;
        let p = c.idle_policy();
        assert_eq!(
            p.stop_after,
            Some(std::time::Duration::from_secs(1800)),
            "a stop that fires first would make the warning unreachable"
        );
    }

    #[test]
    fn a_stop_threshold_stands_alone_when_warnings_are_off() {
        let mut c = Config::default();
        c.sessions.idle_warn_after_secs = 0;
        c.sessions.idle_stop_after_secs = 60;
        assert_eq!(
            c.idle_policy().stop_after,
            Some(std::time::Duration::from_secs(60))
        );
    }

    #[test]
    fn scrollback_is_clamped() {
        let mut c = Config::default();
        c.terminal.scrollback_lines = 5_000_000;
        assert_eq!(c.effective_scrollback(), 100_000);
    }

    #[test]
    fn the_shown_config_hides_language_server_options_and_round_trips() {
        let mut config = Config::default();
        config.lsp.servers.insert(
            "secret-ls".into(),
            languages::ServerOverride {
                settings: Some(serde_json::json!({ "token": "abc" })),
                ..languages::ServerOverride::default()
            },
        );
        config.pull_requests.system_prompt = "Write it in Spanish.".into();
        let shown = config.to_display_toml().expect("serializes");
        assert!(!shown.contains("abc"));
        assert!(shown.contains(REDACTED));
        assert!(shown.contains("[pull_requests]"));
        assert!(shown.contains("Write it in Spanish."));
        let default = Config::default().to_display_toml().expect("serializes");
        assert_eq!(
            toml::from_str::<Config>(&default).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn a_reload_applies_what_is_read_per_use_and_names_what_waits_for_a_restart() {
        let running = Config::default();
        let next: Config = toml::from_str(
            "[orchestration]\ncross_profile = \"off\"\nmcp = false\n[review]\nreviewers = 5\n[lsp]\nenabled = true\n",
        )
        .unwrap();
        let reloaded = reload(&running, next).unwrap();
        assert_eq!(
            reloaded.changed,
            [
                "lsp.enabled",
                "orchestration.cross_profile",
                "orchestration.mcp",
                "review.reviewers"
            ]
        );
        assert_eq!(
            reloaded.restart_required,
            ["lsp.enabled", "orchestration.mcp"]
        );
        assert_eq!(reloaded.config.orchestration.cross_profile, "off");
        assert_eq!(reloaded.config.review.reviewers, 5);
        assert!(
            !reloaded.config.lsp.enabled && reloaded.config.orchestration.mcp,
            "a key read only at startup keeps its running value"
        );

        let same = reload(&running, Config::default()).unwrap();
        assert!(same.changed.is_empty() && same.restart_required.is_empty());
        assert_eq!(same.config, running);
    }

    #[test]
    fn a_reload_keeps_the_editor_surface_every_connection_was_told() {
        let running = Config::default();
        let mut next = Config::default();
        next.editor.surface = match running.editor.surface {
            EditorSurface::Dom => EditorSurface::Cells,
            _ => EditorSurface::Dom,
        };
        let reloaded = reload(&running, next).unwrap();
        assert_eq!(reloaded.restart_required, ["editor.surface"]);
        assert_eq!(reloaded.config.editor.surface, running.editor.surface);
    }

    #[test]
    fn a_reload_names_the_terminal_selection_resolved_once() {
        let running = Config::default();
        let mut next = Config::default();
        next.sessions.term = "xterm-256color".to_owned();
        next.sessions.terminfo_dir = "/opt/terminfo".to_owned();
        let reloaded = reload(&running, next).unwrap();
        assert_eq!(
            reloaded.restart_required,
            ["sessions.term", "sessions.terminfo_dir"]
        );
        assert_eq!(reloaded.config.sessions, running.sessions);
    }
}
