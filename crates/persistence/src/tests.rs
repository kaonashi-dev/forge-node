//! Integration-style tests for the persistence layer, run against fresh
//! in-memory databases. Each test opens its own [`Db`], so WAL,
//! `foreign_keys = ON` and the migrations all run per test.

use std::path::PathBuf;

use domain::{
    ActionKind, ActionPort, ActionReady, ActionSource, AgentActivity, AgentProfile, AgentProfileId,
    AgentProviderId, ContextArtifactKind, ContextArtifactRef, ContextEnvelope, ContextId,
    GitContextRef, IgnoreScope, Project, ProjectAction, ProjectActionId, ProjectGroup,
    ProjectGroupId, ProjectId, Session, SessionId, SessionKind, SessionRole, SessionState,
    SessionTitle, ShareRule, ShareRuleId, ShareStrategy, Timestamp, Workspace, WorkspaceId,
    WorkspaceKind, WorkspaceStatus, WorktreeIgnore,
};

use crate::Db;

// ---- builders --------------------------------------------------------------

fn mk_project(root: &str) -> Project {
    Project {
        id: ProjectId::new(),
        project_group_id: None,
        name: "demo".to_owned(),
        icon: None,
        icon_image: None,
        root_path: PathBuf::from(root),
        git_root: None,
        created_at: Timestamp::now(),
        last_opened_at: Timestamp::now(),
    }
}

fn mk_workspace(project_id: ProjectId, path: &str) -> Workspace {
    Workspace {
        id: WorkspaceId::new(),
        project_id,
        kind: WorkspaceKind::Main,
        path: PathBuf::from(path),
        branch: None,
        display_name: None,
        managed_by_app: false,
        created_at: Timestamp::now(),
        status: WorkspaceStatus::default(),
    }
}

/// A `Db` seeded with one project and one workspace; returns their ids so
/// session tests satisfy the foreign keys.
fn db_with_workspace() -> (Db, ProjectId, WorkspaceId) {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/forge-demo");
    db.projects().upsert(&project).unwrap();
    let workspace = mk_workspace(project.id, "/tmp/forge-demo");
    db.workspaces().upsert(&workspace).unwrap();
    (db, project.id, workspace.id)
}

fn mk_session(workspace_id: WorkspaceId, state: SessionState) -> Session {
    let id = SessionId::new();
    let created_at = Timestamp::now();
    Session {
        id,
        workspace_id,
        kind: SessionKind::Shell,
        role: SessionRole::Generic,
        parent_session_id: None,
        root_session_id: id,
        terminal_id: None,
        editor: None,
        agent_provider_id: None,
        agent_profile_id: None,
        title: SessionTitle::default(),
        state,
        created_at,
        launch_command: None,
        last_activity_at: created_at,
        ended_at: None,
        base_commit: None,
        activity: AgentActivity::unknown(),
        action: None,
        background: false,
    }
}

// ---- migrations ------------------------------------------------------------

#[test]
fn migrations_apply_and_user_version_advances() {
    let db = Db::open_in_memory().unwrap();
    let version: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    // Bump this with every appended migration: `user_version` is the
    // count of applied migrations, and the assertion is what catches a migration
    // that was silently reordered or dropped.
    assert_eq!(version, 34, "migrations applied => user_version == 34");

    for table in [
        "projects",
        "project_groups",
        "workspaces",
        "sessions",
        "context_envelopes",
        "provider_overrides",
        "app_state",
        "agent_profiles",
        "worktree_shares",
        "worktree_ignores",
        "project_actions",
        "runs",
        "tasks",
        "task_deps",
        "attempts",
        "run_state",
        "orchestration_receipts",
        "review_runs",
        "review_findings",
        "review_feedback",
        "review_decisions",
    ] {
        let count: i64 = db
            .conn()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap_or_else(|e| panic!("table {table} not queryable: {e}"));
        assert_eq!(count, 0);
    }
}

#[test]
fn review_runs_from_before_presets_get_the_standard_preset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forge-review-preset.db");
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        crate::migrations::migrations()
            .to_version(&mut conn, 17)
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO review_runs \
             (id, workspace_id, target, head_oid, tier, provider, status, summary, coverage, \
              created_at) \
             VALUES ('r1', 'w1', '{}', 'head', 'base', 'claude', 'Completed', '', '{}', \
              '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    let preset: String = db
        .conn()
        .query_row(
            "SELECT preset FROM review_runs WHERE id = 'r1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(preset, "standard");
}

#[test]
fn version_two_database_upgrades_existing_projects_into_general() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forge-v2.db");
    let project_id = ProjectId::new();
    let now = Timestamp::now().to_rfc3339();
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        let legacy = rusqlite_migration::Migrations::new(vec![
            rusqlite_migration::M::up(crate::migrations::INITIAL_SCHEMA),
            rusqlite_migration::M::up(crate::migrations::REFERENTIAL_ACTIONS),
        ]);
        legacy.to_latest(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO projects \
             (id, name, root_path, git_root, created_at, last_opened_at) \
             VALUES (?1, 'legacy', '/tmp/legacy', NULL, ?2, ?2)",
            rusqlite::params![project_id.to_string(), now],
        )
        .unwrap();
    }

    let db = Db::open(&path).unwrap();
    let project = db.projects().get(project_id).unwrap().unwrap();
    assert_eq!(project.name, "legacy");
    assert_eq!(project.project_group_id, None);
    assert!(db.project_groups().list().unwrap().is_empty());
    let version: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 34);
}

/// Migration 6 over a database that already has workspaces: the display_name
/// column is nullable and nothing is backfilled, so every existing checkout
/// keeps leading with its branch.
#[test]
fn version_five_database_upgrades_and_its_workspaces_have_no_display_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forge-v5.db");
    let project_id = ProjectId::new();
    let workspace_id = WorkspaceId::new();
    let now = Timestamp::now().to_rfc3339();
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        let legacy = rusqlite_migration::Migrations::new(vec![
            rusqlite_migration::M::up(crate::migrations::INITIAL_SCHEMA),
            rusqlite_migration::M::up(crate::migrations::REFERENTIAL_ACTIONS),
            rusqlite_migration::M::up(crate::migrations::PROJECT_GROUPS),
            rusqlite_migration::M::up(crate::migrations::AGENT_PROFILES),
            rusqlite_migration::M::up(crate::migrations::PROJECT_ICONS),
        ]);
        legacy.to_latest(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO projects \
             (id, name, root_path, git_root, created_at, last_opened_at) \
             VALUES (?1, 'legacy', '/tmp/legacy-names', NULL, ?2, ?2)",
            rusqlite::params![project_id.to_string(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workspaces \
             (id, project_id, kind, path, branch, managed_by_app, created_at) \
             VALUES (?1, ?2, 'Main', '/tmp/legacy-names', 'main', 0, ?3)",
            rusqlite::params![workspace_id.to_string(), project_id.to_string(), now],
        )
        .unwrap();
    }

    let db = Db::open(&path).unwrap();
    let workspace = db.workspaces().get(workspace_id).unwrap().unwrap();
    assert_eq!(workspace.branch.as_deref(), Some("main"));
    assert_eq!(workspace.display_name, None, "nothing is backfilled");

    let mut named = workspace.clone();
    named.display_name = Some("Portal redesign".to_owned());
    db.workspaces().upsert(&named).unwrap();
    assert_eq!(
        db.workspaces()
            .get(workspace_id)
            .unwrap()
            .unwrap()
            .display_name
            .as_deref(),
        Some("Portal redesign"),
        "the upgraded row takes a display name like any other"
    );
}

/// Migration 10 over profiles written when a profile carried a whole
/// environment: the config directory is the one value that survives, and the
/// variable it was spelled with no longer matters.
#[test]
fn version_nine_profiles_keep_their_config_directory() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forge-v9.db");
    let claude = AgentProfileId::new();
    let opencode = AgentProfileId::new();
    let plain = AgentProfileId::new();
    let now = Timestamp::now().to_rfc3339();
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        let legacy = rusqlite_migration::Migrations::new(vec![
            rusqlite_migration::M::up(crate::migrations::INITIAL_SCHEMA),
            rusqlite_migration::M::up(crate::migrations::REFERENTIAL_ACTIONS),
            rusqlite_migration::M::up(crate::migrations::PROJECT_GROUPS),
            rusqlite_migration::M::up(crate::migrations::AGENT_PROFILES),
            rusqlite_migration::M::up(crate::migrations::PROJECT_ICONS),
            rusqlite_migration::M::up(crate::migrations::WORKSPACE_DISPLAY_NAMES),
            rusqlite_migration::M::up(crate::migrations::SESSION_LAUNCH_COMMAND),
            rusqlite_migration::M::up(crate::migrations::WORKTREE_SHARES),
            rusqlite_migration::M::up(crate::migrations::SESSION_BASE_COMMIT),
        ]);
        legacy.to_latest(&mut conn).unwrap();
        let insert = |id: &AgentProfileId, provider: &str, name: &str, env: &str| {
            conn.execute(
                "INSERT INTO agent_profiles \
                 (id, provider_id, name, executable_path, args_json, env_json, created_at) \
                 VALUES (?1, ?2, ?3, NULL, '[\"--model\",\"opus\"]', ?4, ?5)",
                rusqlite::params![id.to_string(), provider, name, env, now],
            )
            .unwrap();
        };
        insert(
            &claude,
            "claude",
            "Personal",
            r#"[["HTTP_PROXY","http://localhost:8080"],["CLAUDE_CONFIG_DIR","/home/me/.claude-personal"]]"#,
        );
        insert(
            &opencode,
            "opencode",
            "Work",
            r#"[["OPENCODE_CONFIG_DIR",".opencode-work"]]"#,
        );
        insert(&plain, "claude", "Bare", "[]");
    }

    let db = Db::open(&path).unwrap();
    let by_id = |id: AgentProfileId| db.agent_profiles().get(id).unwrap().unwrap();

    // Whichever variable named it, it is now just the directory — and the rest
    // of the environment is gone, which is the point of the migration.
    assert_eq!(
        by_id(claude).config_dir,
        Some(std::path::PathBuf::from("/home/me/.claude-personal"))
    );
    assert_eq!(
        by_id(opencode).config_dir,
        Some(std::path::PathBuf::from(".opencode-work"))
    );
    assert_eq!(by_id(plain).config_dir, None);
    assert_eq!(by_id(plain).args, ["--model", "opus"]);
}

/// Migration 5 over a database that already has projects: the icon column is
/// nullable and nothing is backfilled, so every existing project keeps the
/// initials it was already being drawn with.
#[test]
fn version_four_database_upgrades_and_its_projects_have_no_icon() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forge-v4.db");
    let project_id = ProjectId::new();
    let now = Timestamp::now().to_rfc3339();
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        let legacy = rusqlite_migration::Migrations::new(vec![
            rusqlite_migration::M::up(crate::migrations::INITIAL_SCHEMA),
            rusqlite_migration::M::up(crate::migrations::REFERENTIAL_ACTIONS),
            rusqlite_migration::M::up(crate::migrations::PROJECT_GROUPS),
            rusqlite_migration::M::up(crate::migrations::AGENT_PROFILES),
        ]);
        legacy.to_latest(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO projects \
             (id, name, root_path, git_root, created_at, last_opened_at) \
             VALUES (?1, 'legacy', '/tmp/legacy-icons', NULL, ?2, ?2)",
            rusqlite::params![project_id.to_string(), now],
        )
        .unwrap();
    }

    let db = Db::open(&path).unwrap();
    let project = db.projects().get(project_id).unwrap().unwrap();
    assert_eq!(project.name, "legacy");
    assert_eq!(project.icon, None, "nothing is backfilled");

    let mut iconed = project.clone();
    iconed.icon = Some("🦀".to_owned());
    db.projects().upsert(&iconed).unwrap();
    assert_eq!(
        db.projects()
            .get(project_id)
            .unwrap()
            .unwrap()
            .icon
            .as_deref(),
        Some("🦀"),
        "the upgraded row takes an icon like any other"
    );
    assert_eq!(project.icon_image, None, "nor is an icon image");
    let mut pictured = iconed;
    pictured.icon_image = Some("public/favicon.svg".to_owned());
    db.projects().upsert(&pictured).unwrap();
    let stored = db.projects().get(project_id).unwrap().unwrap();
    assert_eq!(stored.icon_image.as_deref(), Some("public/favicon.svg"));
    assert_eq!(
        stored.icon.as_deref(),
        Some("🦀"),
        "the glyph stays the fallback"
    );
}

/// Migration 4 over a database that already has sessions: the new column is
/// nullable, so existing rows keep working and simply carry no profile.
#[test]
fn version_three_database_upgrades_and_keeps_its_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("forge-v3.db");
    let project_id = ProjectId::new();
    let workspace_id = WorkspaceId::new();
    let session_id = SessionId::new();
    let now = Timestamp::now().to_rfc3339();
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        let legacy = rusqlite_migration::Migrations::new(vec![
            rusqlite_migration::M::up(crate::migrations::INITIAL_SCHEMA),
            rusqlite_migration::M::up(crate::migrations::REFERENTIAL_ACTIONS),
            rusqlite_migration::M::up(crate::migrations::PROJECT_GROUPS),
        ]);
        legacy.to_latest(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO projects \
             (id, name, root_path, git_root, created_at, last_opened_at) \
             VALUES (?1, 'legacy', '/tmp/legacy-v3', NULL, ?2, ?2)",
            rusqlite::params![project_id.to_string(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workspaces \
             (id, project_id, kind, path, branch, managed_by_app, created_at) \
             VALUES (?1, ?2, 'Main', '/tmp/legacy-v3', NULL, 0, ?3)",
            rusqlite::params![workspace_id.to_string(), project_id.to_string(), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions \
             (id, workspace_id, kind, role, parent_session_id, root_session_id, \
              agent_provider_id, user_title, terminal_title, last_state, last_exit_code, \
              created_at, ended_at) \
             VALUES (?1, ?2, 'Agent', 'Generic', NULL, ?1, 'claude', NULL, NULL, \
                     'Orphaned', NULL, ?3, NULL)",
            rusqlite::params![session_id.to_string(), workspace_id.to_string(), now],
        )
        .unwrap();
    }

    let db = Db::open(&path).unwrap();
    let session = db.sessions().get(session_id).unwrap().unwrap();
    assert_eq!(session.agent_provider_id.unwrap().as_str(), "claude");
    assert_eq!(session.agent_profile_id, None);
    assert!(db.agent_profiles().list().unwrap().is_empty());
}

fn mk_profile(provider: &str, name: &str) -> AgentProfile {
    AgentProfile {
        id: AgentProfileId::new(),
        provider_id: AgentProviderId::new(provider),
        name: name.to_owned(),
        executable: None,
        // Stored as typed: what a relative directory is relative to is the
        // launching user's home, which is not a fact this row knows.
        config_dir: Some(std::path::PathBuf::from(".claude-personal")),
        args: vec!["--model".to_owned(), "opus".to_owned()],
        created_at: Timestamp::now(),
    }
}

#[test]
fn agent_profiles_round_trip_with_their_directory_and_args() {
    let db = Db::open_in_memory().unwrap();
    let profile = mk_profile("claude", "Work");
    db.agent_profiles().upsert(&profile).unwrap();

    let back = db.agent_profiles().get(profile.id).unwrap().unwrap();
    assert_eq!(back, profile);

    // Upsert replaces in place rather than inserting a second row.
    let renamed = AgentProfile {
        name: "Work 2".to_owned(),
        args: vec![],
        ..profile.clone()
    };
    db.agent_profiles().upsert(&renamed).unwrap();
    let all = db.agent_profiles().list().unwrap();
    assert_eq!(all, vec![renamed]);

    assert!(db.agent_profiles().delete(profile.id).unwrap());
    assert!(db.agent_profiles().list().unwrap().is_empty());
    assert!(!db.agent_profiles().delete(profile.id).unwrap());
}

#[test]
fn a_profile_name_is_unique_per_provider_ignoring_case() {
    let db = Db::open_in_memory().unwrap();
    db.agent_profiles()
        .upsert(&mk_profile("claude", "Work"))
        .unwrap();

    // Same provider, same name in another case: rejected.
    assert!(db
        .agent_profiles()
        .upsert(&mk_profile("claude", "work"))
        .is_err());

    // Another provider may reuse the name.
    db.agent_profiles()
        .upsert(&mk_profile("opencode", "Work"))
        .unwrap();
    assert_eq!(db.agent_profiles().list().unwrap().len(), 2);
}

#[test]
fn profiles_are_listed_by_provider_then_name() {
    let db = Db::open_in_memory().unwrap();
    for (provider, name) in [
        ("opencode", "Work"),
        ("claude", "work"),
        ("claude", "Personal"),
    ] {
        db.agent_profiles()
            .upsert(&mk_profile(provider, name))
            .unwrap();
    }
    let listed: Vec<(String, String)> = db
        .agent_profiles()
        .list()
        .unwrap()
        .into_iter()
        .map(|p| (p.provider_id.to_string(), p.name))
        .collect();
    assert_eq!(
        listed,
        [
            ("claude".to_owned(), "Personal".to_owned()),
            ("claude".to_owned(), "work".to_owned()),
            ("opencode".to_owned(), "Work".to_owned()),
        ]
    );
}

#[test]
fn a_terminal_title_write_updates_a_row_and_never_recreates_one() {
    let (db, _project_id, workspace_id) = db_with_workspace();
    let writer = db.context_writer().unwrap();
    let session = mk_session(workspace_id, SessionState::Running);
    db.sessions().upsert(&session).unwrap();

    writer.set_terminal_title(session.id, Some("vim")).unwrap();
    let back = db.sessions().get(session.id).unwrap().unwrap();
    assert_eq!(back.title.terminal.as_deref(), Some("vim"));

    db.sessions().delete(session.id).unwrap();
    writer.set_terminal_title(session.id, Some("late")).unwrap();
    assert!(db.sessions().get(session.id).unwrap().is_none());
}

#[test]
fn a_session_survives_the_deletion_of_its_profile() {
    let (db, _project_id, workspace_id) = db_with_workspace();
    let profile = mk_profile("claude", "Work");
    db.agent_profiles().upsert(&profile).unwrap();

    let mut session = mk_session(workspace_id, SessionState::Running);
    session.agent_provider_id = Some(AgentProviderId::new("claude"));
    session.agent_profile_id = Some(profile.id);
    db.sessions().upsert(&session).unwrap();

    assert!(db.agent_profiles().delete(profile.id).unwrap());

    // History keeps the pointer; the GUI falls back to the provider name.
    let back = db.sessions().get(session.id).unwrap().unwrap();
    assert_eq!(back.agent_profile_id, Some(profile.id));
}

#[test]
fn project_groups_roundtrip_and_projects_fall_back_to_general_on_delete() {
    let db = Db::open_in_memory().unwrap();
    let group = ProjectGroup {
        id: ProjectGroupId::new(),
        name: "Product X".to_string(),
        created_at: Timestamp::now(),
    };
    db.project_groups().upsert(&group).unwrap();
    assert_eq!(
        db.project_groups().get(group.id).unwrap(),
        Some(group.clone())
    );
    assert_eq!(db.project_groups().list().unwrap(), vec![group.clone()]);

    let mut project = mk_project("/tmp/grouped");
    project.project_group_id = Some(group.id);
    db.projects().upsert(&project).unwrap();
    assert_eq!(
        db.projects()
            .get(project.id)
            .unwrap()
            .unwrap()
            .project_group_id,
        Some(group.id)
    );

    assert!(db.project_groups().delete(group.id).unwrap());
    assert_eq!(
        db.projects()
            .get(project.id)
            .unwrap()
            .unwrap()
            .project_group_id,
        None
    );
}

#[test]
fn foreign_keys_are_enforced() {
    let db = Db::open_in_memory().unwrap();
    // A session referencing a workspace that does not exist must fail.
    let orphan = mk_session(WorkspaceId::new(), SessionState::Running);
    let err = db.sessions().upsert(&orphan);
    assert!(err.is_err(), "FK violation should surface as an error");
}

/// Migration 2: an envelope is owned by the session that produced it, so
/// deleting the session must delete the envelope rather than fail the delete.
/// Before the referential actions were added, `CloseSession` on any session that
/// had produced an envelope failed with a constraint error, permanently.
#[test]
fn deleting_a_session_cascades_to_its_context_envelopes() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/cascade");
    db.projects().upsert(&project).unwrap();
    let workspace = mk_workspace(project.id, "/tmp/cascade");
    db.workspaces().upsert(&workspace).unwrap();

    let source = mk_session(workspace.id, SessionState::Running);
    let target = mk_session(workspace.id, SessionState::Running);
    db.sessions().upsert(&source).unwrap();
    db.sessions().upsert(&target).unwrap();

    let envelope = ContextEnvelope {
        id: ContextId::new(),
        source_session_id: Some(source.id),
        target_session_id: Some(target.id),
        summary: Some("hand-off".to_string()),
        instructions: None,
        artifacts: vec![],
        git_context: None,
        created_at: Timestamp::now(),
        run_id: None,
        task_id: None,
        kind: None,
        in_reply_to: None,
        acked_at: None,
    };
    db.context().insert(&envelope).unwrap();

    // Deleting the *target* only clears the pointer (ON DELETE SET NULL).
    assert!(db.sessions().delete(target.id).unwrap());
    let kept = db.context().list_by_source(source.id).unwrap();
    assert_eq!(kept.len(), 1, "envelope survives a deleted recipient");
    assert_eq!(kept[0].target_session_id, None);

    // Deleting the *source* removes the envelope with it (ON DELETE CASCADE).
    assert!(db.sessions().delete(source.id).unwrap());
    assert!(db.context().list_by_source(source.id).unwrap().is_empty());
}

#[test]
fn run_messages_outlive_their_sessions_and_only_the_target_reads_them() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/run-mail");
    db.projects().upsert(&project).unwrap();
    let workspace = mk_workspace(project.id, "/tmp/run-mail");
    db.workspaces().upsert(&workspace).unwrap();
    let worker = mk_session(workspace.id, SessionState::Running);
    let controller = mk_session(workspace.id, SessionState::Running);
    db.sessions().upsert(&worker).unwrap();
    db.sessions().upsert(&controller).unwrap();

    let question = ContextEnvelope {
        id: ContextId::new(),
        source_session_id: Some(worker.id),
        target_session_id: Some(controller.id),
        summary: None,
        instructions: Some("which API?".to_owned()),
        artifacts: vec![],
        git_context: None,
        created_at: Timestamp::now(),
        run_id: Some(domain::RunId::new()),
        task_id: None,
        kind: Some(domain::ContextKind::Question),
        in_reply_to: None,
        acked_at: None,
    };
    db.context().insert(&question).unwrap();

    assert!(db.context().list_for_target(worker.id).unwrap().is_empty());
    assert_eq!(
        db.context().list_for_target(controller.id).unwrap().len(),
        1
    );

    // A nulled target would read as mail for the human controller.
    assert!(db.sessions().delete(worker.id).unwrap());
    assert!(db.sessions().delete(controller.id).unwrap());
    let kept = db.context().list_by_source(worker.id).unwrap();
    assert_eq!(kept.len(), 1, "the question survives both sessions");
    assert_eq!(kept[0].target_session_id, Some(controller.id));
}

// ---- projects --------------------------------------------------------------

#[test]
fn project_roundtrip_and_unique_root_path() {
    let db = Db::open_in_memory().unwrap();

    // git_root = None.
    let p1 = mk_project("/tmp/a");
    db.projects().upsert(&p1).unwrap();
    assert_eq!(db.projects().get(p1.id).unwrap().as_ref(), Some(&p1));

    // git_root = Some.
    let mut p2 = mk_project("/tmp/b");
    p2.git_root = Some(PathBuf::from("/tmp/b/.git-root"));
    db.projects().upsert(&p2).unwrap();
    assert_eq!(db.projects().get(p2.id).unwrap().as_ref(), Some(&p2));

    // list returns both.
    let all = db.projects().list().unwrap();
    assert_eq!(all.len(), 2);

    // Upsert updates in place (same id, new name).
    let mut p1b = p1.clone();
    p1b.name = "renamed".to_owned();
    db.projects().upsert(&p1b).unwrap();
    assert_eq!(db.projects().get(p1.id).unwrap().unwrap().name, "renamed");
    assert_eq!(db.projects().list().unwrap().len(), 2, "still two projects");

    // A *different* project with the same root_path violates UNIQUE(root_path).
    let clash = mk_project("/tmp/a");
    assert!(db.projects().upsert(&clash).is_err());

    // touch_last_opened and delete.
    let later = Timestamp::now();
    assert!(db.projects().touch_last_opened(p1.id, later).unwrap());
    assert_eq!(
        db.projects().get(p1.id).unwrap().unwrap().last_opened_at,
        later
    );
    assert!(db.projects().delete(p2.id).unwrap());
    assert_eq!(db.projects().list().unwrap().len(), 1);
}

// ---- workspaces ------------------------------------------------------------

#[test]
fn workspace_roundtrip_with_kind_and_managed_flag() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/proj");
    db.projects().upsert(&project).unwrap();

    let main = mk_workspace(project.id, "/tmp/proj");
    db.workspaces().upsert(&main).unwrap();

    let worktree = Workspace {
        id: WorkspaceId::new(),
        project_id: project.id,
        kind: WorkspaceKind::GitWorktree,
        path: PathBuf::from("/tmp/proj-wt/feature"),
        branch: Some("feature/auth".to_owned()),
        display_name: Some("Auth refresh".to_owned()),
        managed_by_app: true,
        created_at: Timestamp::now(),
        status: WorkspaceStatus::default(),
    };
    db.workspaces().upsert(&worktree).unwrap();

    assert_eq!(db.workspaces().get(main.id).unwrap().as_ref(), Some(&main));
    let loaded_wt = db.workspaces().get(worktree.id).unwrap().unwrap();
    assert_eq!(loaded_wt, worktree);
    assert_eq!(loaded_wt.kind, WorkspaceKind::GitWorktree);
    assert!(loaded_wt.managed_by_app);
    assert_eq!(loaded_wt.display_name.as_deref(), Some("Auth refresh"));

    let list = db.workspaces().list_by_project(project.id).unwrap();
    assert_eq!(list.len(), 2);

    assert!(db.workspaces().delete(worktree.id).unwrap());
    assert_eq!(
        db.workspaces().list_by_project(project.id).unwrap().len(),
        1
    );
}

// ---- sessions --------------------------------------------------------------

#[test]
fn session_roundtrip_custom_role_states_and_graph() {
    let (db, _project, workspace_id) = db_with_workspace();

    // Root session: Custom role, Exited with a code, both title fields set,
    // agent kind + provider, terminal_id set (must NOT survive persistence).
    let root_id = SessionId::new();
    let root = Session {
        id: root_id,
        workspace_id,
        kind: SessionKind::Agent,
        role: SessionRole::Custom("Auth Refactor".to_owned()),
        parent_session_id: None,
        root_session_id: root_id,
        terminal_id: Some(domain::TerminalId::new()),
        editor: None,
        agent_provider_id: Some("claude".into()),
        agent_profile_id: None,
        title: SessionTitle {
            user: Some("auth refactor".to_owned()),
            terminal: Some("~/code".to_owned()),
        },
        state: SessionState::Exited {
            code: Some(42),
            signal: Some(9),
        },
        created_at: Timestamp::now(),
        launch_command: None,
        // Runtime-only, like terminal_id: deliberately far from `ended_at` so
        // the assertion below cannot pass by coincidence.
        last_activity_at: Timestamp::from_offset(
            Timestamp::now().as_offset() + time::Duration::hours(3),
        ),
        ended_at: Some(Timestamp::now()),
        base_commit: None,
        activity: AgentActivity::unknown(),
        action: None,
        background: false,
    };
    db.sessions().upsert(&root).unwrap();

    let loaded = db.sessions().get(root_id).unwrap().unwrap();
    // Runtime terminal ids cannot survive a reload.
    assert_eq!(loaded.terminal_id, None);
    // last_activity_at is runtime-only too: a loaded row describes a session
    // whose PTY is gone, so it reads back as when the session ended.
    assert_eq!(loaded.last_activity_at, root.ended_at.unwrap());
    // Signal has no column: reconstructed as None.
    assert_eq!(
        loaded.state,
        SessionState::Exited {
            code: Some(42),
            signal: None
        }
    );
    // Everything else round-trips exactly.
    let expected = Session {
        terminal_id: None,
        last_activity_at: root.ended_at.unwrap(),
        state: SessionState::Exited {
            code: Some(42),
            signal: None,
        },
        ..root.clone()
    };
    assert_eq!(loaded, expected);
    assert_eq!(loaded.role, SessionRole::Custom("Auth Refactor".to_owned()));

    // Child session referencing the root (parent/root ids, Orphaned state).
    let child_id = SessionId::new();
    let child_created = Timestamp::now();
    let child = Session {
        id: child_id,
        workspace_id,
        kind: SessionKind::Shell,
        role: SessionRole::Planner,
        parent_session_id: Some(root_id),
        root_session_id: root_id,
        terminal_id: None,
        editor: None,
        agent_provider_id: None,
        agent_profile_id: None,
        title: SessionTitle::default(),
        state: SessionState::Orphaned,
        created_at: child_created,
        launch_command: Some("npm run dev".to_owned()),
        // A live row has no `ended_at`, so it loads back at `created_at`.
        last_activity_at: child_created,
        ended_at: None,
        // Round-tripped like any other column; the round-trip assert below is
        // what proves migration 9 landed.
        base_commit: Some("9f1c0de4c0ffee0000000000000000000000cafe".to_owned()),
        activity: AgentActivity::unknown(),
        action: None,
        background: false,
    };
    db.sessions().upsert(&child).unwrap();
    assert_eq!(db.sessions().get(child_id).unwrap().unwrap(), child);

    // Failed reason is not persisted: reconstructed generically.
    let failed = mk_session(
        workspace_id,
        SessionState::Failed {
            reason: "boom".into(),
        },
    );
    db.sessions().upsert(&failed).unwrap();
    let loaded_failed = db.sessions().get(failed.id).unwrap().unwrap();
    assert!(matches!(loaded_failed.state, SessionState::Failed { .. }));
    if let SessionState::Failed { reason } = loaded_failed.state {
        assert_ne!(reason, "boom", "reason is not persisted");
        assert!(!reason.is_empty());
    }

    // list / list_by_workspace.
    assert_eq!(db.sessions().list().unwrap().len(), 3);
    assert_eq!(
        db.sessions().list_by_workspace(workspace_id).unwrap().len(),
        3
    );
}

#[test]
fn session_update_state() {
    let (db, _project, workspace_id) = db_with_workspace();
    let session = mk_session(workspace_id, SessionState::Starting);
    db.sessions().upsert(&session).unwrap();

    let ended = Timestamp::now();
    let new_state = SessionState::Exited {
        code: Some(0),
        signal: None,
    };
    assert!(db
        .sessions()
        .update_state(session.id, &new_state, Some(ended))
        .unwrap());

    let loaded = db.sessions().get(session.id).unwrap().unwrap();
    assert_eq!(loaded.state, new_state);
    assert_eq!(loaded.ended_at, Some(ended));

    // Updating a missing session reports false.
    assert!(!db
        .sessions()
        .update_state(SessionId::new(), &new_state, None)
        .unwrap());
}

// ---- context envelopes -----------------------------------------------------

#[test]
fn context_envelope_roundtrip_with_artifacts_and_git() {
    let (db, _project, workspace_id) = db_with_workspace();
    let source = mk_session(workspace_id, SessionState::Running);
    let target = mk_session(workspace_id, SessionState::Running);
    db.sessions().upsert(&source).unwrap();
    db.sessions().upsert(&target).unwrap();

    let envelope = ContextEnvelope {
        id: ContextId::new(),
        source_session_id: Some(source.id),
        target_session_id: Some(target.id),
        summary: Some("did the thing".to_owned()),
        instructions: Some("now do the next thing".to_owned()),
        artifacts: vec![
            ContextArtifactRef {
                kind: ContextArtifactKind::Plan,
                value: "step 1, step 2".to_owned(),
            },
            ContextArtifactRef {
                kind: ContextArtifactKind::FileReference,
                value: "src/main.rs".to_owned(),
            },
        ],
        git_context: Some(GitContextRef {
            repo_path: PathBuf::from("/tmp/repo"),
            branch: Some("main".to_owned()),
            commit: Some("abc123".to_owned()),
        }),
        created_at: Timestamp::now(),
        run_id: None,
        task_id: None,
        kind: None,
        in_reply_to: None,
        acked_at: None,
    };
    db.context().insert(&envelope).unwrap();

    let loaded = db.context().list_by_source(source.id).unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0], envelope);

    // An envelope with no artifacts and no git context also round-trips.
    let bare = ContextEnvelope {
        id: ContextId::new(),
        source_session_id: Some(source.id),
        target_session_id: None,
        summary: None,
        instructions: None,
        artifacts: vec![],
        git_context: None,
        created_at: Timestamp::now(),
        run_id: None,
        task_id: None,
        kind: None,
        in_reply_to: None,
        acked_at: None,
    };
    db.context().insert(&bare).unwrap();
    let loaded = db.context().list_by_source(source.id).unwrap();
    assert_eq!(loaded.len(), 2);
    assert!(loaded
        .iter()
        .any(|e| e.id == bare.id && e.artifacts.is_empty()));
}

// ---- provider overrides & app_state ---------------------------------------

#[test]
fn provider_override_set_get_delete() {
    let db = Db::open_in_memory().unwrap();
    let id = domain::AgentProviderId::from("claude");

    assert_eq!(db.provider_overrides().get(&id).unwrap(), None);

    let path = PathBuf::from("/opt/homebrew/bin/claude");
    db.provider_overrides().set(&id, Some(&path)).unwrap();
    assert_eq!(
        db.provider_overrides().get(&id).unwrap(),
        Some(path.clone())
    );

    // Upsert to a new path.
    let path2 = PathBuf::from("/usr/local/bin/claude");
    db.provider_overrides().set(&id, Some(&path2)).unwrap();
    assert_eq!(db.provider_overrides().get(&id).unwrap(), Some(path2));

    assert_eq!(db.provider_overrides().list().unwrap().len(), 1);

    // None deletes.
    db.provider_overrides().set(&id, None).unwrap();
    assert_eq!(db.provider_overrides().get(&id).unwrap(), None);
    assert!(db.provider_overrides().list().unwrap().is_empty());
}

#[test]
fn app_state_set_get() {
    let db = Db::open_in_memory().unwrap();
    assert_eq!(db.app_state().get("sidebar_width").unwrap(), None);

    db.app_state().set("sidebar_width", "240").unwrap();
    assert_eq!(
        db.app_state().get("sidebar_width").unwrap(),
        Some("240".to_owned())
    );

    // Upsert.
    db.app_state().set("sidebar_width", "300").unwrap();
    assert_eq!(
        db.app_state().get("sidebar_width").unwrap(),
        Some("300".to_owned())
    );

    db.app_state().set("layout", "{\"dock\":true}").unwrap();
    assert_eq!(db.app_state().list().unwrap().len(), 2);

    assert!(db.app_state().delete("layout").unwrap());
    assert_eq!(db.app_state().list().unwrap().len(), 1);
}

// ---- reconciliation --------------------------------------------------------

#[test]
fn reconcile_orphaned_marks_only_live_sessions() {
    let (db, _project, workspace_id) = db_with_workspace();

    let running = mk_session(workspace_id, SessionState::Running);
    let starting = mk_session(workspace_id, SessionState::Starting);
    let exited = mk_session(
        workspace_id,
        SessionState::Exited {
            code: Some(0),
            signal: None,
        },
    );
    db.sessions().upsert(&running).unwrap();
    db.sessions().upsert(&starting).unwrap();
    db.sessions().upsert(&exited).unwrap();

    let updated = db.reconcile_orphaned().unwrap();
    assert_eq!(updated, 2, "Running + Starting are reconciled");

    let load = |id| db.sessions().get(id).unwrap().unwrap();
    assert_eq!(load(running.id).state, SessionState::Orphaned);
    assert_eq!(load(starting.id).state, SessionState::Orphaned);
    assert!(load(running.id).ended_at.is_some());
    assert!(load(starting.id).ended_at.is_some());

    // The already-terminal session is untouched.
    assert_eq!(
        load(exited.id).state,
        SessionState::Exited {
            code: Some(0),
            signal: None
        }
    );

    // A second run is a no-op (nothing left in a live state).
    assert_eq!(db.reconcile_orphaned().unwrap(), 0);
}

#[test]
fn sessions_schema_is_unchanged() {
    // `Editor` and `Task` are TEXT tags in an unconstrained column, so neither
    // needed a migration of `sessions`.
    let db = Db::open_in_memory().unwrap();
    let version: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 34, "every migration");

    let (db, _project, workspace_id) = db_with_workspace();
    let mut session = mk_session(workspace_id, SessionState::Running);
    session.kind = SessionKind::Editor;
    db.sessions().upsert(&session).unwrap();
    assert_eq!(db.purge_sessions().unwrap(), 1);
    assert!(db.sessions().get(session.id).unwrap().is_none());
}

#[test]
fn a_session_row_never_stores_editor_state() {
    let (db, _project, workspace_id) = db_with_workspace();
    let mut session = mk_session(workspace_id, SessionState::Running);
    session.kind = SessionKind::Editor;
    session.editor = Some(domain::EditorState {
        path: "src/main.rs".into(),
        line: 12,
        column: 4,
        dirty: true,
        read_only: false,
        document_version: 9,
        conflict: false,
        ..Default::default()
    });
    db.sessions().upsert(&session).unwrap();

    let loaded = db.sessions().get(session.id).unwrap().unwrap();
    assert_eq!(loaded.kind, SessionKind::Editor);
    // Runtime-only like `terminal_id`: a row on disk describes a buffer whose
    // process is gone, so it loads without state rather than with a stale one.
    assert_eq!(loaded.editor, None);
}

#[test]
fn purge_sessions_drops_the_whole_session_history_but_keeps_the_workspace() {
    let (db, project_id, workspace_id) = db_with_workspace();

    let parent = mk_session(workspace_id, SessionState::Running);
    db.sessions().upsert(&parent).unwrap();
    let mut child = mk_session(workspace_id, SessionState::Orphaned);
    child.parent_session_id = Some(parent.id);
    child.root_session_id = parent.id;
    db.sessions().upsert(&child).unwrap();
    db.context()
        .insert(&ContextEnvelope {
            id: ContextId::new(),
            source_session_id: Some(parent.id),
            target_session_id: Some(child.id),
            summary: None,
            instructions: None,
            artifacts: vec![],
            git_context: None,
            created_at: Timestamp::now(),
            run_id: None,
            task_id: None,
            kind: None,
            in_reply_to: None,
            acked_at: None,
        })
        .unwrap();

    // A graph edge and an envelope are exactly what a naive DELETE trips over:
    // the parent link is `SET NULL` and the envelope cascades with its source.
    assert_eq!(db.purge_sessions().unwrap(), 2);
    assert!(db.sessions().list().unwrap().is_empty());
    assert!(db.context().list_by_source(parent.id).unwrap().is_empty());

    // Only sessions go. The project and its workspace are what the next daemon
    // reopens the tree from.
    assert_eq!(db.projects().list().unwrap().len(), 1);
    assert_eq!(
        db.workspaces().list_by_project(project_id).unwrap().len(),
        1
    );

    // A second run on an empty table is a no-op.
    assert_eq!(db.purge_sessions().unwrap(), 0);
}

#[test]
fn reset_clears_every_application_table_and_keeps_the_schema() {
    let (mut db, _project_id, workspace_id) = db_with_workspace();
    let session = mk_session(workspace_id, SessionState::Running);
    db.sessions().upsert(&session).unwrap();
    db.context()
        .insert(&ContextEnvelope {
            id: ContextId::new(),
            source_session_id: Some(session.id),
            target_session_id: None,
            summary: None,
            instructions: None,
            artifacts: vec![],
            git_context: None,
            created_at: Timestamp::now(),
            run_id: None,
            task_id: None,
            kind: None,
            in_reply_to: None,
            acked_at: None,
        })
        .unwrap();
    db.project_groups()
        .upsert(&ProjectGroup {
            id: ProjectGroupId::new(),
            name: "Reset me".to_owned(),
            created_at: Timestamp::now(),
        })
        .unwrap();
    db.agent_profiles()
        .upsert(&mk_profile("claude", "Reset me"))
        .unwrap();
    let provider = AgentProviderId::new("claude");
    db.provider_overrides()
        .set(&provider, Some(&PathBuf::from("/tmp/claude")))
        .unwrap();
    db.app_state().set("ui.theme_base", "light").unwrap();

    db.reset().unwrap();

    for table in [
        "projects",
        "project_groups",
        "workspaces",
        "sessions",
        "context_envelopes",
        "provider_overrides",
        "app_state",
        "agent_profiles",
        "worktree_shares",
        "worktree_ignores",
        "project_actions",
        "runs",
        "tasks",
        "task_deps",
        "attempts",
        "run_state",
        "orchestration_receipts",
        "review_runs",
        "review_findings",
        "review_feedback",
        "review_decisions",
    ] {
        let count: i64 = db
            .conn()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table} should be empty after reset");
    }
    let version: i64 = db
        .conn()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 34, "reset retains the migrated schema");
}

// ---- on-disk open ----------------------------------------------------------

#[test]
fn open_on_disk_persists_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.db");

    let project = mk_project("/tmp/persist-me");
    {
        let db = Db::open(&path).unwrap();
        db.projects().upsert(&project).unwrap();
    }
    {
        let db = Db::open(&path).unwrap();
        assert_eq!(
            db.projects().get(project.id).unwrap().as_ref(),
            Some(&project)
        );
    }
}

/// Migration 2 gave every reference an explicit action. `RESTRICT` is what stops
/// a project or workspace from being deleted out from under live sessions, and
/// `SET NULL` is what keeps a child session alive when its parent is deleted —
/// the daemon reparents the subtree itself and must not find a dangling id.
#[test]
fn referential_actions_protect_the_tree_from_the_leaves_up() {
    let (db, project_id, workspace_id) = db_with_workspace();

    let parent = mk_session(workspace_id, SessionState::Running);
    db.sessions().upsert(&parent).unwrap();
    let mut child = mk_session(workspace_id, SessionState::Running);
    child.parent_session_id = Some(parent.id);
    child.root_session_id = parent.id;
    db.sessions().upsert(&child).unwrap();

    assert!(
        db.workspaces().delete(workspace_id).is_err(),
        "a workspace with sessions must not be deletable"
    );
    assert!(
        db.projects().delete(project_id).is_err(),
        "a project with workspaces must not be deletable"
    );

    // The parent goes; the child stays, with its pointer cleared rather than
    // dangling at a row that no longer exists.
    assert!(db.sessions().delete(parent.id).unwrap());
    let orphan = db.sessions().get(child.id).unwrap().unwrap();
    assert_eq!(orphan.parent_session_id, None);
    assert_eq!(
        orphan.root_session_id, parent.id,
        "root_session_id carries no foreign key, so it is left to the daemon to fix"
    );

    // Once the sessions are gone the tree unwinds from the leaves up.
    assert!(db.sessions().delete(child.id).unwrap());
    assert!(db.workspaces().delete(workspace_id).unwrap());
    assert!(db.projects().delete(project_id).unwrap());
    assert!(db.projects().get(project_id).unwrap().is_none());
}

fn mk_rule(project: ProjectId, path: &str, strategy: ShareStrategy) -> ShareRule {
    ShareRule {
        id: ShareRuleId::new(),
        project_id: project,
        path: path.to_owned(),
        strategy,
        enabled: true,
        position: 0,
        created_at: Timestamp::now(),
    }
}

#[test]
fn a_projects_share_rules_round_trip_in_the_order_they_were_given() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-shares");
    db.projects().upsert(&project).unwrap();

    let rules = vec![
        mk_rule(project.id, ".env", ShareStrategy::Link),
        mk_rule(
            project.id,
            "node_modules",
            ShareStrategy::Run {
                command: "pnpm install".to_owned(),
                timeout_secs: 600,
            },
        ),
    ];
    db.shares().replace_for_project(project.id, &rules).unwrap();

    let back = db.shares().list_for_project(project.id).unwrap();
    assert_eq!(back.len(), 2);
    assert_eq!(back[0].path, ".env");
    assert_eq!(back[0].strategy, ShareStrategy::Link);
    assert_eq!(back[1].path, "node_modules");
    // `position` is rewritten from the slice order, not taken from the client.
    assert_eq!(back[0].position, 0);
    assert_eq!(back[1].position, 1);
}

#[test]
fn replacing_a_set_drops_what_is_no_longer_in_it() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-shares-2");
    db.projects().upsert(&project).unwrap();

    let first = vec![
        mk_rule(project.id, ".env", ShareStrategy::Copy),
        mk_rule(project.id, "target", ShareStrategy::Clone),
    ];
    db.shares().replace_for_project(project.id, &first).unwrap();
    db.shares()
        .replace_for_project(project.id, &first[..1])
        .unwrap();

    let back = db.shares().list_for_project(project.id).unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].path, ".env");
}

#[test]
fn two_rules_cannot_claim_the_same_path_and_a_failed_set_keeps_the_old_one() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-shares-3");
    db.projects().upsert(&project).unwrap();

    let good = vec![mk_rule(project.id, ".env", ShareStrategy::Copy)];
    db.shares().replace_for_project(project.id, &good).unwrap();

    let duplicated = vec![
        mk_rule(project.id, ".env", ShareStrategy::Copy),
        mk_rule(project.id, ".env", ShareStrategy::Link),
    ];
    assert!(db
        .shares()
        .replace_for_project(project.id, &duplicated)
        .is_err());

    // Half a list is not a list: the previous set is still the one on disk.
    let back = db.shares().list_for_project(project.id).unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].strategy, ShareStrategy::Copy);
}

#[test]
fn removing_a_project_takes_its_rules_with_it() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-shares-4");
    db.projects().upsert(&project).unwrap();
    db.shares()
        .replace_for_project(
            project.id,
            &[mk_rule(project.id, ".env", ShareStrategy::Copy)],
        )
        .unwrap();

    db.projects().delete(project.id).unwrap();
    assert!(db.shares().list_all().unwrap().is_empty());
}

fn mk_ignore(project: ProjectId, path: &str, scope: IgnoreScope) -> WorktreeIgnore {
    WorktreeIgnore {
        project_id: project,
        path: PathBuf::from(path),
        scope,
        created_at: Timestamp::now(),
    }
}

#[test]
fn a_projects_ignore_rules_round_trip() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-ignores");
    db.projects().upsert(&project).unwrap();

    let rules = vec![
        mk_ignore(project.id, "/tmp/one", IgnoreScope::Exact),
        mk_ignore(project.id, "/tmp/tree", IgnoreScope::Subtree),
    ];
    db.ignores()
        .replace_for_project(project.id, &rules)
        .unwrap();

    let back = db.ignores().list_all().unwrap();
    assert_eq!(back.len(), 2);
    assert_eq!(back[0].path, PathBuf::from("/tmp/one"));
    assert_eq!(back[0].scope, IgnoreScope::Exact);
    assert_eq!(back[1].scope, IgnoreScope::Subtree);
}

#[test]
fn replacing_an_ignore_set_drops_what_is_no_longer_in_it() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-ignores-2");
    db.projects().upsert(&project).unwrap();

    let first = vec![
        mk_ignore(project.id, "/tmp/one", IgnoreScope::Exact),
        mk_ignore(project.id, "/tmp/tree", IgnoreScope::Subtree),
    ];
    db.ignores()
        .replace_for_project(project.id, &first)
        .unwrap();
    db.ignores()
        .replace_for_project(project.id, &first[..1])
        .unwrap();

    let back = db.ignores().list_all().unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].path, PathBuf::from("/tmp/one"));
}

#[test]
fn upserting_a_rule_keeps_the_created_at_of_the_row_it_replaces() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-ignores-3");
    db.projects().upsert(&project).unwrap();

    let first = mk_ignore(project.id, "/tmp/one", IgnoreScope::Exact);
    db.ignores().upsert(&first).unwrap();
    let mut second = mk_ignore(project.id, "/tmp/one", IgnoreScope::Subtree);
    second.created_at =
        Timestamp::from_offset(first.created_at.as_offset() + time::Duration::seconds(60));
    db.ignores().upsert(&second).unwrap();

    let back = db.ignores().list_all().unwrap();
    assert_eq!(back.len(), 1, "the path is the identity");
    assert_eq!(back[0].scope, IgnoreScope::Subtree);
    assert_eq!(back[0].created_at, first.created_at);
}

#[test]
fn deleting_a_rule_reports_whether_a_row_did_not_exist() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-ignores-4");
    db.projects().upsert(&project).unwrap();
    let rule = mk_ignore(project.id, "/tmp/one", IgnoreScope::Exact);
    db.ignores().upsert(&rule).unwrap();

    assert!(db.ignores().delete(project.id, &rule.path).unwrap());
    assert!(!db.ignores().delete(project.id, &rule.path).unwrap());
}

#[test]
fn removing_a_project_takes_its_ignore_rules_with_it() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-ignores-5");
    db.projects().upsert(&project).unwrap();
    db.ignores()
        .replace_for_project(
            project.id,
            &[mk_ignore(project.id, "/tmp/one", IgnoreScope::Exact)],
        )
        .unwrap();

    db.projects().delete(project.id).unwrap();
    assert!(db.ignores().list_all().unwrap().is_empty());
}

#[test]
fn an_unknown_ignore_scope_is_a_decode_error_not_a_panic() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-ignores-6");
    db.projects().upsert(&project).unwrap();
    db.conn()
        .execute(
            "INSERT INTO worktree_ignores (project_id, path, scope, created_at) \
             VALUES (?1, '/tmp/one', 'sideways', ?2)",
            rusqlite::params![project.id.to_string(), Timestamp::now().to_rfc3339()],
        )
        .unwrap();

    let error = db.ignores().list_all().unwrap_err();
    assert!(
        matches!(error, crate::DbError::Decode(_)),
        "expected a decode error, got {error:?}"
    );
}

fn mk_action(project: ProjectId, label: &str, kind: ActionKind) -> ProjectAction {
    ProjectAction {
        id: ProjectActionId::new(),
        project_id: project,
        label: label.to_owned(),
        command: format!("bun run {label}"),
        kind,
        cwd: None,
        single_instance: true,
        pinned: false,
        gate: false,
        ready: ActionReady::None,
        port: None,
        depends_on: Vec::new(),
        source: ActionSource::Manual,
        position: 7,
        created_at: Timestamp::now(),
    }
}

#[test]
fn a_projects_actions_round_trip_in_the_order_they_were_given() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-actions");
    db.projects().upsert(&project).unwrap();

    let docker = mk_action(project.id, "docker up", ActionKind::Custom);
    let mut dev = mk_action(project.id, "dev", ActionKind::Dev);
    dev.cwd = Some("web".into());
    dev.pinned = true;
    dev.ready = ActionReady::Port { timeout_secs: 60 };
    dev.port = Some(ActionPort {
        base: 5173,
        per_worktree: true,
    });
    dev.depends_on = vec![docker.id];
    dev.source = ActionSource::Repo {
        file_hash: "ab".repeat(32),
    };
    db.actions()
        .replace_for_project(project.id, &[dev.clone(), docker.clone()])
        .unwrap();

    let back = db.actions().list_for_project(project.id).unwrap();
    assert_eq!(back.len(), 2);
    assert_eq!(back[0], ProjectAction { position: 0, ..dev });
    assert_eq!(
        back[1],
        ProjectAction {
            position: 1,
            ..docker
        }
    );
}

#[test]
fn two_actions_cannot_share_a_label_in_any_case_and_a_failed_set_keeps_the_old_one() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-actions-2");
    db.projects().upsert(&project).unwrap();
    let good = vec![mk_action(project.id, "test", ActionKind::Test)];
    db.actions().replace_for_project(project.id, &good).unwrap();

    let clashing = vec![
        mk_action(project.id, "Dev", ActionKind::Dev),
        mk_action(project.id, "dev", ActionKind::Dev),
    ];
    assert!(db
        .actions()
        .replace_for_project(project.id, &clashing)
        .is_err());
    let back = db.actions().list_for_project(project.id).unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].label, "test");
}

#[test]
fn removing_a_project_removes_its_actions() {
    let db = Db::open_in_memory().unwrap();
    let project = mk_project("/tmp/p-actions-3");
    db.projects().upsert(&project).unwrap();
    db.actions()
        .replace_for_project(
            project.id,
            &[mk_action(project.id, "lint", ActionKind::Lint)],
        )
        .unwrap();

    db.projects().delete(project.id).unwrap();
    assert!(db.actions().list_all().unwrap().is_empty());
}

#[test]
fn a_task_session_round_trips_without_its_runtime_action() {
    let (db, _project, workspace_id) = db_with_workspace();
    let mut session = mk_session(workspace_id, SessionState::Running);
    session.kind = SessionKind::Task;
    session.launch_command = Some("bun run dev".into());
    session.action = Some(Box::new(domain::ActionRun {
        action_id: ProjectActionId::new(),
        label: "dev".into(),
        port: Some(5173),
        readiness: domain::ActionReadiness::Probing,
        started_at: Some(Timestamp::now()),
    }));
    db.sessions().upsert(&session).unwrap();

    let loaded = db.sessions().get(session.id).unwrap().unwrap();
    assert_eq!(loaded.kind, SessionKind::Task);
    assert_eq!(loaded.launch_command.as_deref(), Some("bun run dev"));
    assert_eq!(loaded.action, None);
}

// ---- reviews ---------------------------------------------------------------

fn mk_run(workspace_id: WorkspaceId, status: domain::ReviewStatus) -> domain::ReviewRun {
    domain::ReviewRun {
        id: domain::ReviewId::new(),
        workspace_id,
        target: domain::ReviewTarget::Workspace {
            workspace_id,
            base: Some("main".into()),
        },
        head_oid: "abc".into(),
        base_oid: Some("def".into()),
        tier: domain::Tier::Quick,
        preset: "security".into(),
        provider: "claude".into(),
        status,
        stage: Some(domain::ReviewStage::Diff),
        summary: String::new(),
        score: None,
        verdict: None,
        error: None,
        session_id: None,
        coverage: domain::Coverage {
            included: vec!["a.rs".into()],
            redactions: 1,
            rules: vec!["money".into()],
            ..domain::Coverage::default()
        },
        created_at: Timestamp::now(),
        finished_at: None,
        branch: Some("feature".into()),
        tree_oid: None,
        diagrams: Vec::new(),
        auto_approvable: false,
        reviewers: 1,
        schema_version: domain::SchemaVersion::V1,
        sandbox_run_id: None,
    }
}

fn mk_finding(id: u32) -> domain::Finding {
    domain::Finding {
        id,
        fingerprint: format!("{id:016x}"),
        path: "a.rs".into(),
        line: Some(3),
        end_line: None,
        severity: domain::Severity::P1,
        category: "logic".into(),
        rule_id: None,
        confidence: 0.5,
        title: "t".into(),
        body: "b".into(),
        evidence: "e".into(),
        suggestion: Some("s".into()),
        lineage: domain::Lineage::Persisting,
        reaction: None,
        decision: None,
        decision_reason: None,
        hypothesis: None,
        kb_ref: None,
        reachability: None,
    }
}

#[test]
fn a_review_run_and_its_findings_round_trip() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let mut run = mk_run(ws, domain::ReviewStatus::Queued);
    store.insert_run(&run).unwrap();

    run.status = domain::ReviewStatus::Completed;
    run.stage = Some(domain::ReviewStage::Validate);
    run.score = Some(3.5);
    run.verdict = Some(domain::Verdict::Review);
    run.summary = "sum".into();
    run.session_id = Some(SessionId::new());
    run.finished_at = Some(Timestamp::now());
    store.update_run(&run).unwrap();
    store
        .insert_findings(run.id, &[mk_finding(1), mk_finding(2)])
        .unwrap();

    let (back, findings) = store.get(run.id).unwrap().unwrap();
    assert_eq!(back, run);
    assert_eq!(findings, vec![mk_finding(1), mk_finding(2)]);
    assert!(store.get(domain::ReviewId::new()).unwrap().is_none());
}

#[test]
fn reviews_are_listed_newest_first_per_workspace() {
    let (db, project, ws) = db_with_workspace();
    let other = mk_workspace(project, "/tmp/forge-other");
    db.workspaces().upsert(&other).unwrap();
    let store = db.review_store().unwrap();
    let first = mk_run(ws, domain::ReviewStatus::Completed);
    let second = mk_run(ws, domain::ReviewStatus::Failed);
    store.insert_run(&first).unwrap();
    store.insert_run(&second).unwrap();
    store
        .insert_run(&mk_run(other.id, domain::ReviewStatus::Queued))
        .unwrap();

    let listed: Vec<_> = store
        .list(ws, 10)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(listed, vec![second.id, first.id]);
    assert_eq!(store.list(ws, 1).unwrap().len(), 1);
}

#[test]
fn reviewer_sessions_are_named_for_the_restart() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let session = domain::SessionId::new();
    let mut run = mk_run(ws, domain::ReviewStatus::Completed);
    run.session_id = Some(session);
    store.insert_run(&run).unwrap();

    assert!(store.reviewer_sessions().unwrap().contains(&session));
}

#[test]
fn every_reviewer_is_named_for_the_restart_and_keeps_its_run() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let agents = [
        domain::SessionId::new(),
        domain::SessionId::new(),
        domain::SessionId::new(),
    ];
    let mut run = mk_run(ws, domain::ReviewStatus::Interrupted);
    run.session_id = Some(agents[0]);
    run.created_at = Timestamp::parse_rfc3339("2020-01-01T00:00:00Z").unwrap();
    store.insert_run(&run).unwrap();
    store.set_agent_sessions(run.id, &agents).unwrap();

    let named = store.reviewer_sessions().unwrap();
    assert!(
        agents.iter().all(|agent| named.contains(agent)),
        "{named:?}"
    );

    let only_the_third = mk_session(ws, SessionState::Orphaned);
    let only_the_third = Session {
        id: agents[2],
        ..only_the_third
    };
    db.sessions().upsert(&only_the_third).unwrap();
    let cutoff = Timestamp::now();
    assert_eq!(
        store.prune(ws, 0, cutoff).unwrap(),
        0,
        "the third agent's row keeps the run"
    );
    db.conn().execute("DELETE FROM sessions", []).unwrap();
    assert_eq!(store.prune(ws, 0, cutoff).unwrap(), 1);
}

#[test]
fn unfinished_reviews_become_interrupted() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let queued = mk_run(ws, domain::ReviewStatus::Queued);
    let running = mk_run(ws, domain::ReviewStatus::Running);
    let done = mk_run(ws, domain::ReviewStatus::Completed);
    for run in [&queued, &running, &done] {
        store.insert_run(run).unwrap();
    }
    assert_eq!(store.interrupt_unfinished().unwrap(), 2);
    let status = |id| store.get(id).unwrap().unwrap().0;
    let interrupted = status(running.id);
    assert_eq!(interrupted.status, domain::ReviewStatus::Interrupted);
    assert!(interrupted.finished_at.is_some());
    assert_eq!(status(queued.id).status, domain::ReviewStatus::Interrupted);
    assert_eq!(status(done.id).status, domain::ReviewStatus::Completed);
}

#[test]
fn pruning_keeps_the_newest_runs_and_drops_old_ones_with_their_findings() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let mut runs = Vec::new();
    for _ in 0..4 {
        let run = mk_run(ws, domain::ReviewStatus::Completed);
        store.insert_run(&run).unwrap();
        store.insert_findings(run.id, &[mk_finding(1)]).unwrap();
        runs.push(run);
    }
    let ancient = Timestamp::from_unix_secs(0).unwrap();
    assert_eq!(store.prune(ws, 2, ancient).unwrap(), 2);
    let kept: Vec<_> = store
        .list(ws, 10)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(kept, vec![runs[3].id, runs[2].id]);
    let orphans: i64 = db
        .conn()
        .query_row("SELECT count(*) FROM review_findings", [], |r| r.get(0))
        .unwrap();
    assert_eq!(orphans, 2);

    let future = Timestamp::from_unix_secs(4_000_000_000).unwrap();
    assert_eq!(store.prune(ws, 20, future).unwrap(), 2);
    assert!(store.list(ws, 10).unwrap().is_empty());
}

#[test]
fn pruning_keeps_a_run_while_its_reviewer_session_exists() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let session = mk_session(
        ws,
        SessionState::Exited {
            code: Some(0),
            signal: None,
        },
    );
    db.sessions().upsert(&session).unwrap();
    let mut run = mk_run(ws, domain::ReviewStatus::Completed);
    run.session_id = Some(session.id);
    store.insert_run(&run).unwrap();

    let future = Timestamp::from_unix_secs(4_000_000_000).unwrap();
    assert_eq!(store.prune(ws, 0, future).unwrap(), 0);
    assert!(store.get(run.id).unwrap().is_some(), "the restart needs it");

    db.sessions().delete(session.id).unwrap();
    assert_eq!(store.prune(ws, 0, future).unwrap(), 1);
    assert!(store.get(run.id).unwrap().is_none());
}

#[test]
fn reset_clears_reviews() {
    let (mut db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let run = mk_run(ws, domain::ReviewStatus::Completed);
    store.insert_run(&run).unwrap();
    store.insert_findings(run.id, &[mk_finding(1)]).unwrap();
    db.reset().unwrap();
    assert!(store.get(run.id).unwrap().is_none());
}

#[test]
fn dismissals_migrate_to_false_positive_decisions() {
    use crate::repositories::{projects::ProjectRepo, reviews, workspaces::WorkspaceRepo};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    let mut conn = rusqlite::Connection::open(&path).unwrap();
    crate::migrations::migrations()
        .to_version(&mut conn, 33)
        .unwrap();
    let project = mk_project("/tmp/old");
    ProjectRepo::new(&conn).upsert(&project).unwrap();
    let ws = mk_workspace(project.id, "/tmp/old");
    WorkspaceRepo::new(&conn).upsert(&ws).unwrap();
    let run = mk_run(ws.id, domain::ReviewStatus::Completed);
    reviews::insert_run(&conn, &run).unwrap();
    reviews::insert_findings(&conn, run.id, &[mk_finding(1), mk_finding(2)]).unwrap();
    let created = "2026-01-01T00:00:00Z";
    for (id, reaction) in [(1, "dismiss"), (2, "up")] {
        conn.execute("INSERT INTO review_feedback (review_id, finding_id, project_id, fingerprint, category, severity, reaction, created_at, counted) VALUES (?1,?2,?3,'f','logic','P1',?4,?5,0)",rusqlite::params![run.id.to_string(),id,project.id.to_string(),reaction,created]).unwrap();
    }
    drop(conn);
    let db = Db::open(&path).unwrap();
    assert_eq!(
        db.conn()
            .query_row(
                "SELECT group_concat(reaction) FROM review_feedback",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
        "up"
    );
    assert_eq!(db.conn().query_row("SELECT count(*) FROM review_decisions WHERE decision='false_positive' AND reason IS NULL AND counted=0 AND created_at=?1",[created],|r| r.get::<_,u32>(0)).unwrap(),1);
    let (_, findings) = db.review_store().unwrap().get(run.id).unwrap().unwrap();
    assert_eq!(
        findings[0].decision,
        Some(domain::FindingDecision::FalsePositive)
    );
    assert_eq!(findings[0].reaction, None);
    assert_eq!(findings[1].reaction, Some(domain::FindingReaction::Up));
    assert_eq!(findings[1].decision, None);
}

#[test]
fn a_reaction_and_a_decision_coexist() {
    let (db, project, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let run = mk_run(ws, domain::ReviewStatus::Completed);
    let f = mk_finding(1);
    store.insert_run(&run).unwrap();
    store
        .insert_findings(run.id, std::slice::from_ref(&f))
        .unwrap();
    let read = || store.get(run.id).unwrap().unwrap().1.remove(0);
    let decision = domain::FindingDecision::FalsePositive;
    store
        .set_feedback(project, run.id, &f, domain::FindingReaction::Up)
        .unwrap();
    store
        .set_decision(project, run.id, &f, decision, Some("guarded"))
        .unwrap();
    assert_eq!(read().reaction, Some(domain::FindingReaction::Up));
    store.clear_feedback(run.id, 1).unwrap();
    assert_eq!(read().decision, Some(decision));
    assert_eq!(read().decision_reason.as_deref(), Some("guarded"));
    store
        .set_feedback(project, run.id, &f, domain::FindingReaction::Down)
        .unwrap();
    store.clear_decision(run.id, 1).unwrap();
    assert_eq!(read().reaction, Some(domain::FindingReaction::Down));
    assert_eq!(read().decision, None);
    assert_eq!(read().decision_reason, None);
}

#[test]
fn feedback_is_upserted_cleared_read_back_and_outlives_its_run() {
    let (db, project, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let run = mk_run(ws, domain::ReviewStatus::Completed);
    store.insert_run(&run).unwrap();
    let mut ruled = mk_finding(2);
    ruled.rule_id = Some("money".into());
    store
        .insert_findings(run.id, &[mk_finding(1), ruled.clone()])
        .unwrap();

    store
        .set_feedback(project, run.id, &mk_finding(1), domain::FindingReaction::Up)
        .unwrap();
    store
        .set_feedback(
            project,
            run.id,
            &mk_finding(1),
            domain::FindingReaction::Down,
        )
        .unwrap();
    store
        .set_feedback(project, run.id, &ruled, domain::FindingReaction::Down)
        .unwrap();
    let (_, findings) = store.get(run.id).unwrap().unwrap();
    let reactions: Vec<_> = findings.iter().map(|f| f.reaction).collect();
    assert_eq!(
        reactions,
        [
            Some(domain::FindingReaction::Down),
            Some(domain::FindingReaction::Down)
        ],
        "the second reaction replaces the first"
    );
    let feedback = store.feedback(project).unwrap();
    assert_eq!(feedback.len(), 2);
    let down = feedback
        .iter()
        .find(|f| {
            f.signal == review::Signal::Reaction(domain::FindingReaction::Down)
                && f.rule_id.is_some()
        })
        .unwrap();
    assert_eq!(down.rule_id.as_deref(), Some("money"));
    assert_eq!(down.fingerprint, ruled.fingerprint);
    assert_eq!(down.severity, domain::Severity::P1);
    assert!((Timestamp::now().as_offset().unix_timestamp() - down.created_at).abs() < 60);

    store.clear_feedback(run.id, 2).unwrap();
    assert_eq!(store.feedback(project).unwrap().len(), 1);

    let future = Timestamp::from_unix_secs(4_000_000_000).unwrap();
    assert_eq!(store.prune(ws, 0, future).unwrap(), 1);
    assert!(store.get(run.id).unwrap().is_none());
    assert_eq!(
        store.feedback(project).unwrap().len(),
        1,
        "suppressions outlive the pruned run"
    );
}

#[test]
fn lifting_a_rule_keeps_its_findings_dismissed_and_lifting_a_finding_deletes_it() {
    let (db, project, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let run = mk_run(ws, domain::ReviewStatus::Completed);
    store.insert_run(&run).unwrap();
    let mut findings = Vec::new();
    for id in 1..=4 {
        let mut finding = mk_finding(id);
        finding.rule_id = (id <= 3).then(|| "money".into());
        finding.category = if id == 4 {
            "style".into()
        } else {
            "logic".into()
        };
        findings.push(finding);
    }
    for finding in &findings {
        store
            .set_decision(
                project,
                run.id,
                finding,
                domain::FindingDecision::FalsePositive,
                None,
            )
            .unwrap();
    }
    let rule = |kind, value: &str, severity| domain::ReviewSuppression {
        kind,
        value: value.into(),
        severity,
        reason: String::new(),
    };
    assert_eq!(
        store
            .clear_suppression(project, &rule(domain::SuppressionKind::Rule, "money", None))
            .unwrap(),
        [],
        "every finding stays dismissed, so no run changes"
    );
    let after = store.feedback(project).unwrap();
    assert_eq!(after.len(), 4, "the dismissals stay");
    assert_eq!(after.iter().filter(|f| !f.counted).count(), 3);
    assert_eq!(
        store
            .clear_suppression(project, &rule(domain::SuppressionKind::Rule, "money", None))
            .unwrap(),
        []
    );
    assert_eq!(
        store
            .feedback(project)
            .unwrap()
            .iter()
            .filter(|f| !f.counted)
            .count(),
        3
    );
    assert_eq!(
        store
            .clear_suppression(
                project,
                &rule(
                    domain::SuppressionKind::Fingerprint,
                    &findings[3].fingerprint,
                    Some(domain::Severity::P1)
                )
            )
            .unwrap(),
        [run.id]
    );
    assert_eq!(store.feedback(project).unwrap().len(), 3);
    store
        .set_decision(
            project,
            run.id,
            &findings[0],
            domain::FindingDecision::FalsePositive,
            None,
        )
        .unwrap();
    let again = store.feedback(project).unwrap();
    assert_eq!(
        again.iter().filter(|f| f.counted).count(),
        1,
        "dismissing again counts again"
    );
}

#[test]
fn findings_whose_commit_fails_are_rolled_back() {
    let (db, _, _) = db_with_workspace();
    let conn = db.conn();
    // Deferred, the missing run is only noticed by COMMIT.
    conn.execute_batch("PRAGMA defer_foreign_keys = ON;")
        .unwrap();
    let orphan = domain::ReviewId::new();
    assert!(crate::repositories::reviews::insert_findings(conn, orphan, &[mk_finding(1)]).is_err());
    assert!(conn.is_autocommit(), "the transaction was rolled back");
}

#[test]
fn a_spec_run_round_trips_as_metadata() {
    use domain::spec_run::model::{
        AgentPick, Placement, SourceRef, SpecOptions, SpecRunView, SpecStage,
    };
    let (db, project, ws) = db_with_workspace();
    let store = db.spec_run_store().unwrap();
    let pick = AgentPick {
        provider: domain::AgentProviderId::new("claude"),
        profile: None,
        effort: Some("high".into()),
        model: None,
    };
    let mut run = SpecRunView {
        id: domain::SpecRunId::new(),
        project_id: project,
        workspace_id: ws,
        name: "cache".into(),
        stage: SpecStage::Drafting,
        draft: Some(domain::spec_run::model::DocKind::Adr),
        route: domain::spec_run::model::Route::Standard,
        source: SourceRef {
            kind: "inline".into(),
            reference: String::new(),
            sha256: Some("ab".into()),
        },
        planner: pick.clone(),
        coder: pick,
        options: SpecOptions {
            placement: Placement::Worktree {
                branch: "spec/cache".into(),
                base: None,
            },
            delivery: domain::spec_run::model::Delivery::NoCommit,
            rounds: 3,
            forge_review: true,
            session_per_stage: false,
            publish_spec: false,
            publish_report: false,
            checks_offline: false,
        },
        sessions: Vec::new(),
        coder_workspace_id: None,
        base_commit: None,
        dirty_at_launch: Vec::new(),
        ledger_run: None,
        tasks: Vec::new(),
        current_task: 0,
        round: 0,
        gate: None,
        checks: Vec::new(),
        deviations: Vec::new(),
        review_id: None,
        spec_sha256: None,
        plan_sha256: None,
        has_research: false,
        has_plan: false,
        has_report: false,
        spec_artifact_url: None,
        report_artifact_url: None,
        outcome: None,
        manual_checked: Vec::new(),
        attention: None,
        last_reason: None,
        spec_warnings: Vec::new(),
        spec_changes: None,
        suggested_risks: Vec::new(),
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
    };
    store.upsert(&run).unwrap();
    run.stage = SpecStage::SpecGate;
    store.upsert(&run).unwrap();
    assert_eq!(store.list().unwrap(), vec![run.clone()]);

    assert!(store.delete(run.id).unwrap());
    assert!(store.list().unwrap().is_empty());
}

fn graph_file(
    path: &str,
    source: &str,
    defs: &[&str],
    calls: &[&str],
) -> codebase_graph::FileInput {
    codebase_graph::FileInput {
        path: path.into(),
        lang: "rust".into(),
        source: source.into(),
        definitions: defs
            .iter()
            .map(|name| {
                let at = source.find(&format!("fn {name}")).unwrap();
                let end = at + source[at..].find('}').unwrap() + 1;
                codebase_graph::Definition {
                    kind: "function".into(),
                    name: (*name).into(),
                    span: (at, end),
                    signature: source[at..end].into(),
                }
            })
            .collect(),
        calls: calls
            .iter()
            .map(|name| {
                let at = source.find(&format!("{name}()")).unwrap();
                ((*name).into(), (at, at + name.len()))
            })
            .collect(),
        imports: Vec::new(),
        inherits: Vec::new(),
    }
}

fn graph_of(files: Vec<codebase_graph::FileInput>, oid: &str) -> codebase_graph::Graph {
    let mut update = codebase_graph::Update::new();
    for file in files {
        update.add(file);
    }
    let mut graph = codebase_graph::Graph::default();
    graph.apply(update, &[], oid);
    graph
}

#[test]
fn a_projects_graph_round_trips_and_is_queried_by_name() {
    let (db, project, _) = db_with_workspace();
    let store = db.review_store().unwrap();
    assert_eq!(store.load_graph(project).unwrap(), None);
    let graph = graph_of(
        vec![
            graph_file(
                "src/a.rs",
                "fn main() { open(); log(); }\n",
                &["main"],
                &["open", "log"],
            ),
            graph_file("src/b.rs", "fn open() {}\n", &["open"], &[]),
        ],
        "oid1",
    );
    store.replace_graph(project, &graph, &[]).unwrap();
    assert_eq!(store.load_graph(project).unwrap(), Some(graph));
    let named = store.graph_nodes_named(project, "open").unwrap();
    assert_eq!(named.len(), 1);
    assert_eq!(named[0].path, "src/b.rs");
}

#[test]
fn replacing_a_set_of_paths_matches_the_incremental_graph() {
    let (db, project, _) = db_with_workspace();
    let store = db.review_store().unwrap();
    let a = || {
        graph_file(
            "src/a.rs",
            "fn main() { open(); log(); }\n",
            &["main"],
            &["open", "log"],
        )
    };
    let mut graph = graph_of(
        vec![
            a(),
            graph_file("src/b.rs", "fn open() {}\n", &["open"], &[]),
        ],
        "oid1",
    );
    store.replace_graph(project, &graph, &[]).unwrap();

    let b = "\n\nfn open() {}\nfn log() {}\n";
    store_update(
        &store,
        project,
        &mut graph,
        vec![graph_file("src/b.rs", b, &["open", "log"], &[])],
    );
    assert_eq!(store.load_graph(project).unwrap(), Some(graph.clone()));

    store_update(
        &store,
        project,
        &mut graph,
        vec![graph_file("src/b.rs", "fn log() {}\n", &["log"], &[])],
    );
    assert!(graph
        .nodes
        .iter()
        .any(|n| n.kind == codebase_graph::NodeKind::ExternalCall));
    assert_eq!(store.load_graph(project).unwrap(), Some(graph));
}

/// Applies `files` to `graph` and stores only what changed, as an incremental build does.
fn store_update(
    store: &crate::ReviewStore,
    project: ProjectId,
    graph: &mut codebase_graph::Graph,
    files: Vec<codebase_graph::FileInput>,
) {
    let base = graph.clone();
    let changed: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
    let mut update = codebase_graph::Update::new();
    for file in files {
        update.add(file);
    }
    graph.apply(update, &[], "oid2");
    store
        .replace_graph_paths(
            project,
            "oid2",
            &changed,
            &graph.delta(&base, &changed),
            &[],
        )
        .unwrap();
}

#[test]
fn a_graphs_dirty_paths_are_replaced_with_it() {
    let (db, project, _) = db_with_workspace();
    let store = db.review_store().unwrap();
    let graph = graph_of(
        vec![graph_file("src/b.rs", "fn open() {}\n", &["open"], &[])],
        "oid1",
    );
    store
        .replace_graph(project, &graph, &["src/b.rs".into()])
        .unwrap();
    assert_eq!(store.graph_dirty_paths(project).unwrap(), ["src/b.rs"]);
    store
        .replace_graph_paths(
            project,
            "oid1",
            &["src/b.rs".into()],
            &codebase_graph::Delta::default(),
            &[],
        )
        .unwrap();
    assert!(store.graph_dirty_paths(project).unwrap().is_empty());
}

#[test]
fn a_graph_goes_with_its_project() {
    let db = Db::open_in_memory().unwrap();
    let row = mk_project("/tmp/forge-graph");
    db.projects().upsert(&row).unwrap();
    let project = row.id;
    let store = db.review_store().unwrap();
    let graph = graph_of(
        vec![graph_file("src/b.rs", "fn open() {}\n", &["open"], &[])],
        "oid1",
    );
    store.replace_graph(project, &graph, &[]).unwrap();
    db.projects().delete(project).unwrap();
    assert_eq!(store.load_graph(project).unwrap(), None);
}

#[test]
fn v2_run_and_finding_fields_round_trip_and_old_rows_read_as_v1() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let mut run = mk_run(ws, domain::ReviewStatus::Queued);
    store.insert_run(&run).unwrap();
    assert_eq!(
        store.get(run.id).unwrap().unwrap().0.schema_version,
        domain::SchemaVersion::V1
    );

    run.tier = domain::Tier::Deep;
    run.diagrams = vec![domain::Diagram {
        kind: domain::DiagramKind::Flow,
        title: "Branches in pick".into(),
        nodes: vec![domain::DiagramNode {
            id: "start".into(),
            label: "pick".into(),
        }],
        edges: Vec::new(),
    }];
    run.auto_approvable = true;
    run.reviewers = 3;
    run.schema_version = domain::SchemaVersion::V2;
    run.sandbox_run_id = Some("sandbox-1".into());
    store.update_run(&run).unwrap();
    let mut finding = mk_finding(1);
    finding.hypothesis = Some(domain::Hypothesis::ErrorSwallow);
    finding.kb_ref = Some("architecture.md#crates".into());
    store
        .insert_findings(run.id, &[finding.clone(), mk_finding(2)])
        .unwrap();

    let (back, findings) = store.get(run.id).unwrap().unwrap();
    assert_eq!(back, run);
    assert_eq!(findings, vec![finding, mk_finding(2)]);
}

#[test]
fn kb_entries_keep_a_persons_file_beside_the_daemons_and_expire() {
    let (db, project, _) = db_with_workspace();
    let store = db.review_store().unwrap();
    store
        .set_kb_entry(project, "architecture.md", "daemon v1", "daemon", 100)
        .unwrap();
    store
        .set_kb_entry(project, "architecture.md", "mine", "user", 110)
        .unwrap();
    store
        .set_kb_entry(project, "architecture.md", "daemon v2", "daemon", 120)
        .unwrap();
    let live = store.kb_entries(project, 130).unwrap();
    let architecture: Vec<(&str, &str)> = live
        .iter()
        .filter(|e| e.file == "architecture.md")
        .map(|e| (e.source.as_str(), e.content.as_str()))
        .collect();
    assert_eq!(architecture, [("user", "mine"), ("daemon", "daemon v2")]);

    let patterns = vec!["a".to_owned(), "b".to_owned()];
    assert_eq!(
        store.add_kb_patterns(project, &patterns, 130, 200).unwrap(),
        2
    );
    assert_eq!(
        store.add_kb_patterns(project, &patterns, 131, 200).unwrap(),
        0,
        "deduped"
    );
    assert_eq!(
        store
            .kb_entries(project, 199)
            .unwrap()
            .iter()
            .filter(|e| e.file == "patterns.json")
            .count(),
        2
    );
    assert_eq!(
        store
            .kb_entries(project, 200)
            .unwrap()
            .iter()
            .filter(|e| e.file == "patterns.json")
            .count(),
        0,
        "expired"
    );
    store
        .replace_kb_items(project, "patterns.json", &["c".to_owned()], "user", 140)
        .unwrap();
    assert_eq!(
        store.prune_kb(300, 115).unwrap(),
        0,
        "user rows and the fresh daemon row stay"
    );
    assert_eq!(
        store.prune_kb(300, 125).unwrap(),
        1,
        "the daemon's old row goes"
    );
    assert_eq!(store.clear_kb_entry(project, "architecture.md").unwrap(), 1);
    assert_eq!(store.kb_entries(project, 300).unwrap().len(), 1);
}

#[test]
fn learned_patterns_stop_at_the_file_cap_and_keep_what_is_stored() {
    let (db, project, _) = db_with_workspace();
    let store = db.review_store().unwrap();
    let learned: Vec<String> = (0..400)
        .map(|n| format!("{n:04}{}", "x".repeat(1020)))
        .collect();
    let added = store.add_kb_patterns(project, &learned, 100, 1000).unwrap();
    assert!(added > 200 && added < learned.len(), "{added}");
    assert_eq!(
        store
            .add_kb_patterns(project, &["late".to_owned()], 101, 1000)
            .unwrap(),
        1,
        "a short pattern still fits"
    );
    assert_eq!(
        store
            .add_kb_patterns(project, &learned[added..], 102, 1000)
            .unwrap(),
        0
    );
    let stored: Vec<String> = store
        .kb_entries(project, 103)
        .unwrap()
        .into_iter()
        .map(|entry| entry.content)
        .collect();
    assert_eq!(stored[..added], learned[..added], "the oldest are kept");
    assert!(knowledge_base::patterns_json(&stored).len() <= knowledge_base::MAX_FILE_BYTES);
}

#[test]
fn false_positives_are_the_projects_decisions_and_thumbs_down_once_each() {
    use domain::FindingDecision::{Accepted, FalsePositive};
    use domain::FindingReaction::{Down, Up};
    let (db, project, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let run = mk_run(ws, domain::ReviewStatus::Completed);
    store.insert_run(&run).unwrap();
    let findings: Vec<_> = (1..=5).map(mk_finding).collect();
    store.insert_findings(run.id, &findings).unwrap();
    store
        .set_feedback(project, run.id, &findings[0], Down)
        .unwrap();
    store
        .set_feedback(project, run.id, &findings[1], Up)
        .unwrap();
    store
        .set_decision(project, run.id, &findings[2], FalsePositive, None)
        .unwrap();
    store
        .set_decision(project, run.id, &findings[3], Accepted, None)
        .unwrap();
    store
        .set_feedback(project, run.id, &findings[4], Down)
        .unwrap();
    store
        .set_decision(project, run.id, &findings[4], FalsePositive, None)
        .unwrap();
    let mut rows = store.false_positives(project).unwrap();
    rows.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
    let mut expected: Vec<_> = [&findings[0], &findings[2], &findings[4]]
        .map(|f| (f.fingerprint.clone(), Some(f.path.clone())))
        .to_vec();
    expected.sort();
    assert_eq!(
        rows.into_iter()
            .map(|row| (row.fingerprint, row.path))
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn a_sandbox_run_round_trips_and_goes_with_its_review() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let review = mk_run(ws, domain::ReviewStatus::Completed);
    store.insert_run(&review).unwrap();
    let target = |name: &str, exit: Option<i32>| domain::SandboxTarget {
        name: name.into(),
        exit_code: exit,
        duration_ms: 5,
        timed_out: exit.is_none(),
        stdout: "out".into(),
        stderr: "err".into(),
    };
    let run = domain::SandboxRun {
        id: "s1".into(),
        workspace_id: ws,
        review_id: Some(review.id),
        targets: vec![target("lint", Some(0)), target("test", Some(1))],
        error: None,
        unapproved_hash: Some("abc".into()),
        started_at: Timestamp::now(),
        finished_at: Some(Timestamp::now()),
    };
    store.save_sandbox_run(&run).unwrap();
    assert_eq!(store.sandbox_run("s1").unwrap(), Some(run.clone()));
    assert_eq!(
        store.linked_sandbox_runs().unwrap(),
        [(review.id.to_string(), true)]
    );
    let manual = domain::SandboxRun {
        id: "s2".into(),
        review_id: None,
        ..run
    };
    store.save_sandbox_run(&manual).unwrap();
    db.conn().execute("DELETE FROM review_runs", []).unwrap();
    assert_eq!(
        store.sandbox_run("s1").unwrap(),
        None,
        "cascades with its review"
    );
    assert!(store.sandbox_run("s2").unwrap().is_some());
}

#[test]
fn a_sandbox_approval_is_one_hash_per_project_and_goes_with_it() {
    let (db, project, _) = db_with_workspace();
    let store = db.review_store().unwrap();
    assert_eq!(store.approved_sandbox(project).unwrap(), None);
    store.approve_sandbox(project, "aaa").unwrap();
    store.approve_sandbox(project, "bbb").unwrap();
    assert_eq!(
        store.approved_sandbox(project).unwrap().as_deref(),
        Some("bbb")
    );
    db.conn()
        .execute_batch("DELETE FROM workspaces; DELETE FROM projects;")
        .unwrap();
    assert_eq!(
        store.approved_sandbox(project).unwrap(),
        None,
        "cascades with its project"
    );
}

#[test]
fn a_run_stored_under_a_tiers_shipped_name_still_loads() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let mut run = mk_run(ws, domain::ReviewStatus::Completed);
    run.tier = domain::Tier::Deep;
    store.insert_run(&run).unwrap();
    let id = run.id.to_string();
    let stored: String = db
        .conn()
        .query_row("SELECT tier FROM review_runs WHERE id = ?1", [&id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(stored, "deep");
    for (old, tier) in [
        ("base", domain::Tier::Quick),
        ("plus", domain::Tier::Standard),
        ("apex", domain::Tier::Deep),
    ] {
        db.conn()
            .execute("UPDATE review_runs SET tier = ?1 WHERE id = ?2", [old, &id])
            .unwrap();
        assert_eq!(store.get(run.id).unwrap().unwrap().0.tier, tier);
    }
}

#[test]
fn a_findings_reachability_and_a_runs_proposed_count_reach_the_stats() {
    let (db, _, ws) = db_with_workspace();
    let store = db.review_store().unwrap();
    let mut run = mk_run(ws, domain::ReviewStatus::Queued);
    store.insert_run(&run).unwrap();
    run.status = domain::ReviewStatus::Completed;
    run.finished_at = Some(Timestamp::now());
    run.coverage.proposed = 4;
    run.coverage.without_reachability = 1;
    run.coverage.hypotheses = vec![domain::HypothesisChoice {
        hypothesis: domain::Hypothesis::TransitionCleanup,
        reason: "diff: pending ×2".into(),
    }];
    run.coverage.acknowledged_scope = Some("- No Windows support.".into());
    store.update_run(&run).unwrap();
    let mut reached = mk_finding(1);
    reached.reachability = Some(domain::Reachability {
        kind: domain::ReachabilityKind::Sequence,
        trigger: "a reconnect while a read is in flight".into(),
    });
    store
        .insert_findings(run.id, &[reached.clone(), mk_finding(2)])
        .unwrap();

    let (back, findings) = store.get(run.id).unwrap().unwrap();
    assert_eq!(back, run, "the new coverage fields ride in its JSON");
    assert_eq!(findings, vec![reached, mk_finding(2)]);
    let rows = store.stats_rows(Some(ws)).unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| (row.proposed, row.reachable))
            .collect::<Vec<_>>(),
        [(4, 1)]
    );
}
