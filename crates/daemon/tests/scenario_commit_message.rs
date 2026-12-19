//! Drafting a commit message with the `[commit_message]` agent CLI, then
//! committing it, through a real daemon and client and a fake `claude`.

mod common;

use protocol::{DaemonEvent, ErrorCode, Request, Response};

/// A fake `claude` that records its arguments and its stdin, then prints `result`
/// as Claude's one JSON result object.
fn install_claude(harness: &common::Harness, result: &str) {
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = --version ]; then echo '2.1.0 (Claude Code)'; exit 0; fi\n\
         printf '%s\\n' \"$@\" > {args}\n\
         /bin/cat > {prompt}\n\
         printf '%s' {result}\n",
        args = common::sh_quote(&harness.root().join("args").to_string_lossy()),
        prompt = common::sh_quote(&harness.root().join("prompt").to_string_lossy()),
        result = common::sh_quote(result),
    );
    common::write_executable(harness.bin(), "claude", &script);
}

fn drafted(
    events: &flume::Receiver<DaemonEvent>,
    workspace: domain::WorkspaceId,
) -> (Option<domain::CommitMessageDraft>, Option<String>) {
    let event = common::wait_for(events, common::DEADLINE, |event| {
        matches!(event, DaemonEvent::CommitMessageDrafted { workspace_id, .. } if *workspace_id == workspace)
    })
    .expect("CommitMessageDrafted");
    let DaemonEvent::CommitMessageDrafted { draft, error, .. } = event else {
        unreachable!("matched above");
    };
    (draft, error)
}

#[test]
fn the_agent_drafts_from_the_change_and_the_history_and_the_draft_commits() {
    let harness = common::Harness::new();
    install_claude(
        &harness,
        r#"{"type":"result","is_error":false,"result":"Add a greeting note\n\nThe readme pointed at it."}"#,
    );
    let repo = test_support::init_repo().expect("git repo");
    std::fs::write(repo.path().join("note.txt"), "hello\n").expect("write");

    let daemon = harness.boot();
    let client = daemon.connect("scenario-commit-message");
    let events = client.events();
    let workspace = common::add_main_workspace(&client, repo.path());

    assert!(matches!(
        client
            .request(Request::DraftCommitMessage {
                workspace_id: workspace,
            })
            .expect("DraftCommitMessage"),
        Response::Ack
    ));
    let (draft, error) = drafted(&events, workspace);
    assert_eq!(error, None);
    let draft = draft.expect("a draft");
    assert_eq!(draft.title, "Add a greeting note");
    assert_eq!(draft.body, "The readme pointed at it.");

    let args = std::fs::read_to_string(harness.root().join("args")).expect("args");
    let args: Vec<&str> = args.lines().collect();
    let after = |flag: &str| args.iter().position(|a| *a == flag).map(|at| args[at + 1]);
    assert_eq!(after("--model"), Some("claude-haiku-5-5"));
    assert_eq!(after("--effort"), Some("low"));
    let prompt = std::fs::read_to_string(harness.root().join("prompt")).expect("prompt");
    assert!(prompt.contains("- initial commit"), "the history: {prompt}");
    assert!(prompt.contains("?? note.txt"), "the change: {prompt}");

    client
        .request(Request::CreateCommit {
            workspace_id: workspace,
            message: draft.message(),
        })
        .expect("CreateCommit");
    let Response::ChangeContext(after) = client
        .request(Request::GetChangeContext {
            workspace_id: workspace,
        })
        .expect("GetChangeContext after commit")
    else {
        panic!("expected ChangeContext");
    };
    assert!(!after.dirty, "working tree clean after the commit");
}

#[test]
fn a_failed_run_is_an_error_and_never_a_draft() {
    let harness = common::Harness::new();
    install_claude(
        &harness,
        r#"{"type":"result","is_error":true,"result":"There's an issue with the selected model."}"#,
    );
    let repo = test_support::init_repo().expect("git repo");
    std::fs::write(repo.path().join("note.txt"), "hello\n").expect("write");

    let daemon = harness.boot();
    let client = daemon.connect("scenario-commit-message-error");
    let events = client.events();
    let workspace = common::add_main_workspace(&client, repo.path());

    client
        .request(Request::DraftCommitMessage {
            workspace_id: workspace,
        })
        .expect("DraftCommitMessage");
    let (draft, error) = drafted(&events, workspace);
    assert_eq!(draft, None);
    assert_eq!(
        error.as_deref(),
        Some("claude: There's an issue with the selected model.")
    );
}

#[test]
fn a_clean_tree_or_a_provider_that_cannot_draft_is_refused_up_front() {
    let harness = common::Harness::new();
    let repo = test_support::init_repo().expect("git repo");
    let daemon = harness.boot_with(|config| config.commit_message.provider = "cursor".into());
    let client = daemon.connect("scenario-commit-message-refused");
    let workspace = common::add_main_workspace(&client, repo.path());
    let draft = || {
        client.request(Request::DraftCommitMessage {
            workspace_id: workspace,
        })
    };

    let clean = draft();
    assert!(
        matches!(&clean, Err(client::ClientError::Protocol(error)) if error.code == ErrorCode::InvalidRequest && error.message.contains("clean")),
        "{clean:?}"
    );
    std::fs::write(repo.path().join("note.txt"), "hello\n").expect("write");
    let cursor = draft();
    assert!(
        matches!(&cursor, Err(client::ClientError::Protocol(error)) if error.code == ErrorCode::InvalidRequest && error.message.contains("cannot draft")),
        "{cursor:?}"
    );
}
