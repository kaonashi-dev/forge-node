//! Scenario, contract, and launch proofs for `forgectl`.
//!
//! Most tests boot a real daemon on a file database and a short socket under
//! `/tmp`, then drives the `forgectl` binary. The client library is used only
//! where the CLI has no command: adding a project, opening a shell, and
//! observing events the CLI does not print.

#![allow(
    clippy::unwrap_used,
    reason = "a panicking helper is the test's assertion"
)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use client::Client;
use daemon::core::Daemon;
use domain::{SessionRole, WorkspaceId};
use flume::RecvTimeoutError;
use protocol::{ClientKind, DaemonEvent, Request, Response};
use serde_json::{json, Value};

const DEADLINE: Duration = Duration::from_secs(45);

fn scratch_dir() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("FORGE_GOAL_SCRATCH") {
        let path = PathBuf::from(path);
        fs::create_dir_all(&path).ok()?;
        return Some(path);
    }
    None
}

fn append_log(name: &str, body: &str) {
    static CLEAR: Once = Once::new();
    static LOCK: Mutex<()> = Mutex::new(());
    let Some(dir) = scratch_dir() else {
        return;
    };
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    if name == "scenario.log" {
        CLEAR.call_once(|| {
            let _ = fs::remove_file(dir.join(name));
        });
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
        .expect("open scratch log");
    file.write_all(body.as_bytes()).expect("write scratch log");
}

fn write_log(name: &str, body: &str) {
    let Some(dir) = scratch_dir() else {
        return;
    };
    fs::write(dir.join(name), body).expect("write scratch log");
}

struct Notes {
    name: &'static str,
    body: String,
    overwrite: bool,
}

impl Notes {
    fn scenario() -> Self {
        Self {
            name: "scenario.log",
            body: String::new(),
            overwrite: false,
        }
    }

    fn file(name: &'static str) -> Self {
        Self {
            name,
            body: String::new(),
            overwrite: true,
        }
    }

    fn line(&mut self, line: impl AsRef<str>) {
        self.body.push_str(line.as_ref());
        self.body.push('\n');
    }
}

impl Drop for Notes {
    fn drop(&mut self) {
        if self.overwrite {
            write_log(self.name, &self.body);
        } else {
            append_log(self.name, &self.body);
        }
    }
}

fn sh_quote(s: &str) -> String {
    let mut out = String::from("'");
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn install_fake_agent(bin: &Path, capture: &Path, command: &str, provider: &str, version: &str) {
    write_executable(
        bin,
        command,
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --version ]; then\n\
             \x20 printf '%s\\n' '{version}'\n\
             \x20 exit 0\n\
             fi\n\
             if [ -z \"$FORGE_SESSION_ID\" ]; then\n\
             \x20 exit 0\n\
             fi\n\
             /bin/mkdir -p {cap}\n\
             name=${{FORGE_ATTEMPT_ID:-session-$FORGE_SESSION_ID}}\n\
             out={cap}/$name\n\
             {{\n\
             \x20 printf 'PROVIDER=%s\\n' '{provider}'\n\
             \x20 printf 'BIN=%s\\n' '{command}'\n\
             \x20 printf 'SOCKET=%s\\n' \"$FORGE_SOCKET\"\n\
             \x20 printf 'SESSION=%s\\n' \"$FORGE_SESSION_ID\"\n\
             \x20 printf 'RUN=%s\\n' \"$FORGE_RUN_ID\"\n\
             \x20 printf 'TASK=%s\\n' \"$FORGE_TASK_ID\"\n\
             \x20 printf 'ATTEMPT=%s\\n' \"$FORGE_ATTEMPT_ID\"\n\
             \x20 printf 'JSON=%s\\n' \"$FORGECTL_JSON\"\n\
             \x20 printf 'ARGS=%s\\n' \"$*\"\n\
             }} > \"$out.tmp\"\n\
             /bin/mv \"$out.tmp\" \"$out\"\n\
             printf 'ready %s\\n' \"$FORGE_ATTEMPT_ID\"\n\
             exec /bin/cat\n",
            version = version,
            provider = provider,
            command = command,
            cap = sh_quote(&capture.to_string_lossy()),
        ),
    );
}

fn write_executable(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, script).expect("write script");
    let mut perms = fs::metadata(&path).expect("stat").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("chmod");
    path
}

struct Harness {
    tmp: tempfile::TempDir,
    socket: PathBuf,
    db: PathBuf,
    worktrees: PathBuf,
    shell: PathBuf,
    capture: PathBuf,
}

struct Running {
    daemon: Arc<Daemon>,
    socket: PathBuf,
    _thread: std::thread::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.daemon.request_shutdown();
    }
}

impl Harness {
    fn new() -> Self {
        let tmp = tempfile::tempdir_in("/tmp").expect("tempdir");
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink("/usr/bin/env", bin.join("env")).unwrap();
        fs::create_dir_all(tmp.path().join("home")).unwrap();
        let capture = tmp.path().join("capture");
        fs::create_dir_all(&capture).unwrap();
        let shell = write_executable(
            tmp.path(),
            "forge-test-shell",
            &format!(
                "#!/bin/sh\nPATH={path}\nexport PATH\nHOME={home}\nexport HOME\nunset ENV\nunset BASH_ENV\nwhile [ \"$1\" = -l ] || [ \"$1\" = -i ]; do shift; done\nexec /bin/sh \"$@\"\n",
                path = sh_quote(&bin.to_string_lossy()),
                home = sh_quote(&tmp.path().join("home").to_string_lossy()),
            ),
        );
        for (command, provider, version) in [
            ("claude", "claude", "claude 0.0.0-test"),
            ("opencode", "opencode", "opencode 0.0.0-test"),
            ("agent", "cursor", "cursor 0.0.0-test"),
        ] {
            install_fake_agent(&bin, &capture, command, provider, version);
        }
        Self {
            socket: tmp.path().join("d.sock"),
            db: tmp.path().join("forge.db"),
            worktrees: tmp.path().join("worktrees"),
            shell,
            capture,
            tmp,
        }
    }

    fn boot(&self) -> Running {
        self.boot_with(|_| {})
    }

    fn boot_with(&self, configure: impl FnOnce(&mut daemon::config::Config)) -> Running {
        let db = persistence::Db::open(&self.db).expect("open db");
        let mut cfg = daemon::config::Config::default();
        cfg.sessions.shell = self.shell.to_string_lossy().into_owned();
        // The idle sweeper is off so a quiet fake agent is not a writer.
        cfg.sessions.idle_warn_after_secs = 0;
        cfg.sessions.long_running_warn_after_secs = 0;
        cfg.github.refresh_secs = 0;
        configure(&mut cfg);
        let forge = client::paths::resolve(&client::paths::PathInputs {
            home: Some(self.tmp.path().to_path_buf()),
            forge_home: Some(self.tmp.path().join("forge-home").into_os_string()),
            ..client::paths::PathInputs::default()
        })
        .expect("resolve test forge paths");
        let daemon = Daemon::start(
            db,
            cfg,
            daemon::core::DaemonPaths {
                forge,
                worktrees_root: self.worktrees.clone(),
            },
            "test-instance".into(),
            "0.0.0-test".into(),
        )
        .expect("start daemon");
        let socket = self.socket.clone();
        let d = daemon.clone();
        let sock = socket.clone();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = daemon::server::bind(&sock).expect("bind");
                daemon::server::serve(d, listener, sock).await;
            });
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(socket.exists(), "daemon socket was not bound");
        Running {
            daemon,
            socket,
            _thread: thread,
        }
    }

    fn crash(running: &Running) {
        running.daemon.request_shutdown();
        let deadline = Instant::now() + Duration::from_secs(10);
        while running.socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!running.socket.exists(), "socket should be unlinked");
    }
}

struct Ctl {
    bin: PathBuf,
    socket: PathBuf,
}

struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Ctl {
    fn new(socket: &Path) -> Self {
        Self {
            bin: PathBuf::from(env!("CARGO_BIN_EXE_forgectl")),
            socket: socket.to_path_buf(),
        }
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Ran {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("--json")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--timeout")
            .arg("60s")
            .args(args)
            .env("FORGE_SOCKET", &self.socket)
            .env_remove("FORGE_SESSION_ID")
            .env_remove("FORGE_WORKSPACE")
            .env_remove("FORGE_RUN_ID")
            .env_remove("FORGE_TASK_ID")
            .env_remove("FORGE_ATTEMPT_ID")
            .stdin(Stdio::null());
        for (key, value) in env {
            cmd.env(key, value);
        }
        finish(cmd.output().expect("spawn forgectl"))
    }
}

fn finish(output: Output) -> Ran {
    Ran {
        code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn parse_stdout(ran: &Ran) -> Value {
    serde_json::from_str(ran.stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "stdout is not json ({error}): {}\nstderr: {}",
            ran.stdout, ran.stderr
        )
    })
}

fn ok(ran: &Ran) -> Value {
    assert_eq!(
        ran.code, 0,
        "expected exit 0, got {}\nstdout {}\nstderr {}",
        ran.code, ran.stdout, ran.stderr
    );
    let value = parse_stdout(ran);
    assert_eq!(value["ok"], json!(true), "{}", ran.stdout);
    value["result"].clone()
}

fn err(ran: &Ran, code: i32) -> Value {
    assert_eq!(
        ran.code, code,
        "expected exit {code}, got {}\nstdout {}\nstderr {}",
        ran.code, ran.stdout, ran.stderr
    );
    let value = parse_stdout(ran);
    assert_eq!(value["ok"], json!(false), "{}", ran.stdout);
    let next = value["error"]["next"].as_array().expect("next");
    assert!(
        next.iter().all(|argv| argv
            .as_array()
            .is_some_and(|argv| argv.iter().all(|part| part.is_string()))),
        "next must be argv, got {}",
        ran.stdout
    );
    value
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git");
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        repo.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["-c", "init.defaultBranch=main", "init"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    fs::write(repo.join("file.txt"), "base\n").unwrap();
    git(&repo, &["add", "file.txt"]);
    git(&repo, &["commit", "-m", "init"]);
    repo
}

fn commit_file(repo: &Path, name: &str, body: &str, message: &str) {
    fs::write(repo.join(name), body).unwrap();
    git(repo, &["add", "--", name]);
    git(repo, &["commit", "-m", message]);
}

fn rev_parse(repo: &Path) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn connect(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(client) = Client::connect(socket, "orchestration-test") {
            return client;
        }
        if Instant::now() >= deadline {
            panic!("could not connect to the test daemon");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn add_project(client: &Client, repo: &Path) -> WorkspaceId {
    let response = client
        .request(Request::AddProject {
            path: repo.to_path_buf(),
        })
        .expect("AddProject");
    assert_eq!(response, Response::Ack);
    match client.request(Request::GetSnapshot).expect("snapshot") {
        Response::Snapshot { workspaces, .. } => {
            workspaces
                .into_iter()
                .find(|workspace| workspace.kind == domain::WorkspaceKind::Main)
                .expect("main workspace")
                .id
        }
        other => panic!("snapshot: {other:?}"),
    }
}

fn workspace_path(client: &Client, id: &str) -> PathBuf {
    let id: WorkspaceId = id.parse().expect("workspace id");
    match client.request(Request::GetSnapshot).expect("snapshot") {
        Response::Snapshot { workspaces, .. } => {
            workspaces
                .into_iter()
                .find(|workspace| workspace.id == id)
                .unwrap_or_else(|| panic!("no workspace {id}"))
                .path
        }
        other => panic!("snapshot: {other:?}"),
    }
}

fn poll<T>(what: &str, mut body: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(value) = body() {
            return value;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(|item| item.as_str())
        .unwrap_or_else(|| panic!("missing {key} in {value}"))
        .to_owned()
}

fn task_named<'a>(view: &'a Value, title: &str) -> &'a Value {
    view["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["title"] == title)
        .unwrap_or_else(|| panic!("no task {title} in {view}"))
}

fn latest_attempt<'a>(view: &'a Value, task_id: &str) -> &'a Value {
    view["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attempt| attempt["task_id"] == task_id)
        .max_by_key(|attempt| attempt["n"].as_u64().unwrap_or(0))
        .unwrap_or_else(|| panic!("no attempt for {task_id}"))
}

fn show(ctl: &Ctl) -> Value {
    ok(&ctl.run(&["run", "show"], &[]))
}

#[test]
fn session_dispatch_crosses_projects_without_graph_edges_and_waits_by_events() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    let controller_workspace = add_project(&client, &repo);
    let (controller, _) = client.create_shell_session(controller_workspace).unwrap();
    let other = harness.tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    let alias = harness.tmp.path().join("other-alias");
    std::os::unix::fs::symlink(&other, &alias).unwrap();
    client
        .request(Request::AddProject {
            path: other.clone(),
        })
        .unwrap();
    let profile = domain::AgentProfile {
        id: domain::AgentProfileId::new(),
        provider_id: domain::AgentProviderId::new("claude"),
        name: "Work".into(),
        executable: None,
        config_dir: None,
        args: vec![],
        created_at: domain::Timestamp::now(),
    };
    client
        .request(Request::SaveAgentProfile { profile })
        .unwrap();
    let ctl = Ctl::new(&running.socket);
    let caller = controller.to_string();
    let spawned = ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--project",
            &alias.to_string_lossy(),
            "--provider",
            "claude",
            "--profile",
            "wOrK",
            "--name",
            "worker",
            "--model",
            "opus",
            "--effort",
            "high",
            "--prompt",
            "do work",
        ],
        &[("FORGE_SESSION_ID", &caller)],
    ));
    assert_eq!(spawned["spawned_by"], caller);
    let id = field(&spawned, "session_id");
    let session = ok(&ctl.run(&["session", "show", "OTHER/WORKER"], &[]));
    assert_eq!(session["id"], id);
    assert!(session["parent_session_id"].is_null());
    assert_eq!(session["root_session_id"], id);
    ok(&ctl.run(&["session", "rename", &id, "  renamed  "], &[]));
    assert_eq!(
        ok(&ctl.run(&["session", "show", "other/renamed"], &[]))["title"]["user"],
        "renamed"
    );
    err(
        &ctl.run(
            &["session", "wait", &id, "--for", "idle", "--timeout", "0s"],
            &[],
        ),
        124,
    );
    let observer = Client::connect_as(&running.socket, "test", ClientKind::Cli).unwrap();
    let events = observer.events();
    let waiter_socket = running.socket.clone();
    let waiter_id = id.clone();
    let waiter = std::thread::spawn(move || {
        Ctl::new(&waiter_socket).run(
            &[
                "session",
                "wait",
                &waiter_id,
                "--for",
                "idle",
                "--timeout",
                "10s",
            ],
            &[],
        )
    });
    hook_state(&ctl, &id, "idle");
    assert_eq!(ok(&waiter.join().unwrap())["activity"]["state"], "idle");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if matches!(event, DaemonEvent::SessionUpdated(ref s) if s.id.to_string() == id && s.activity.state == domain::ActivityState::Idle)
        {
            break;
        }
    }
    let sent = ok(&ctl.run(
        &["session", "send", "renamed", "--text", "dispatch-proof"],
        &[],
    ));
    assert_eq!(sent["submitted"], true);
    hook_state(&ctl, &id, "working");
    assert_eq!(
        ok(&ctl.run(
            &["session", "send", &id, "--queue", "--text", "queued-proof"],
            &[]
        ))["queued"],
        true
    );
    err(
        &ctl.run(
            &["session", "send", &id, "--queue", "--text", "replacement"],
            &[],
        ),
        5,
    );
    hook_state(&ctl, &id, "idle");
    poll("prompt in transcript", || {
        let read = ok(&ctl.run(&["session", "read", &id], &[]));
        read["text"]
            .as_str()
            .filter(|text| text.contains("queued-proof"))
            .map(|_| ())
    });
    ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--project",
            &repo.to_string_lossy(),
            "--provider",
            "claude",
            "--name",
            "renamed",
            "--worktree",
            "dispatch-test",
            "--base",
            "main",
        ],
        &[],
    ));
    let ambiguity = err(&ctl.run(&["session", "show", "renamed"], &[]), 5);
    assert_eq!(ambiguity["error"]["code"], "ambiguous");
    assert_eq!(
        ambiguity["error"]["details"]["candidates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let mut server = Command::new(&ctl.bin)
        .arg("--socket")
        .arg(&running.socket)
        .arg("mcp")
        .env_remove("FORGE_SESSION_ID")
        .env_remove("FORGE_RUN_ID")
        .env_remove("FORGE_TASK_ID")
        .env_remove("FORGE_ATTEMPT_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(server.stdout.take().unwrap());
    let mut read_response = || {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    // One request at a time: tool calls run concurrently, so a pipelined
    // rename and read would no longer be ordered.
    let mut responses = Vec::new();
    for request in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_sessions","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rename_session","arguments":{"session":id,"title":"mcp worker"}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"read_session","arguments":{"session":id}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"send_prompt","arguments":{"session":id,"text":"mcp-proof","now":true,"no_submit":true}}}),
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"wait_session","arguments":{"session":id,"for":"working","timeout":1}}}),
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"spawn_session","arguments":{"project":other.to_string_lossy(),"provider":"claude","name":"mcp root","prompt":"mcp task","model":"opus","effort":"high"}}}),
    ] {
        writeln!(stdin, "{request}").unwrap();
        if request.get("id").is_some() {
            responses.push(read_response());
        }
    }
    // A long wait no longer holds the server: the listing behind it answers first.
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"wait_session","arguments":{"session":id,"for":"idle","timeout":3}}})).unwrap();
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"list_projects","arguments":{}}})).unwrap();
    let listed = read_response();
    assert_eq!(listed["id"], 10, "{listed}");
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    let waited = read_response();
    assert_eq!(waited["id"], 9, "{waited}");
    assert_eq!(waited["result"]["isError"], true, "{waited}");
    drop(stdin);
    let output = server.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(responses.len(), 8);
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 68);
    for name in [
        "subscribe_session",
        "list_subscriptions",
        "unsubscribe_session",
    ] {
        assert!(
            tools.iter().any(|tool| tool["name"] == name),
            "missing {name}"
        );
    }
    assert_eq!(responses[2]["result"]["structuredContent"]["ok"], true);
    for response in &responses[2..] {
        assert_eq!(response["result"]["isError"], false, "{response}");
    }
    assert_eq!(
        responses[5]["result"]["structuredContent"]["result"]["submitted"],
        false
    );
    assert_eq!(
        responses[5]["result"]["structuredContent"]["result"]["delivered"],
        true
    );
    let spawned = &responses[7]["result"]["structuredContent"]["result"];
    assert!(spawned["spawned_by"].is_null());
    let mcp_session = field(spawned, "session_id");
    let root = ok(&ctl.run(&["session", "show", &mcp_session], &[]));
    assert!(root["parent_session_id"].is_null());
    assert_eq!(root["root_session_id"], mcp_session);
    assert_eq!(
        ok(&ctl.run(&["session", "show", &id], &[]))["title"]["user"],
        "mcp worker"
    );
}

#[test]
#[ignore = "launches authenticated Claude, spends a turn, and answers only synthetic scratch prompts"]
fn real_claude_reports_question_permission_and_idle_with_tty_diagnostics() {
    let diagnostics = PathBuf::from(
        std::env::var("FORGE_ACTIVITY_DIAGNOSTICS")
            .expect("set a private scratch directory for diagnostics"),
    );
    fs::create_dir_all(&diagnostics).unwrap();
    fs::set_permissions(&diagnostics, fs::Permissions::from_mode(0o700)).unwrap();
    let mut harness = Harness::new();
    harness.shell = PathBuf::from("/bin/zsh");
    let repo = harness.tmp.path().join("activity-probe");
    fs::create_dir(&repo).unwrap();
    let ctl = sh_quote(env!("CARGO_BIN_EXE_forgectl"));
    let logdir = sh_quote(&diagnostics.to_string_lossy());
    let script = write_executable(&diagnostics, "hook.sh", &format!(
        "#!/bin/sh\n/usr/bin/head -c 65536 > {logdir}/\"$1-$$.json\"\ncat >/dev/null\nprintf '%s %s %s\\n' \"$1\" \"$(tty 2>&1)\" \"$([ -w /dev/tty ] && echo tty-ok)\" >> {logdir}/hooklog\n{ctl} hook --state \"$2\" --source claude >/dev/null 2>&1\nexit 0\n"
    ));
    let mut hooks = serde_json::Map::new();
    for (event, state) in [
        ("UserPromptSubmit", "working"),
        ("PreToolUse", "waiting"),
        ("PermissionRequest", "waiting"),
        ("Notification", "waiting"),
        ("Stop", "idle"),
    ] {
        let mut entry = json!({"hooks":[{"type":"command","command":format!("{} {event} {state}", sh_quote(&script.to_string_lossy())),"timeout":5}]});
        if event == "PreToolUse" {
            entry["matcher"] = json!("AskUserQuestion");
        }
        hooks.insert(event.into(), json!([entry]));
    }
    let settings = diagnostics.join("settings.json");
    fs::write(
        &settings,
        json!({"hooks":hooks,"permissions":{"ask":["Bash"]}}).to_string(),
    )
    .unwrap();
    let running = harness.boot();
    let client = connect(&running.socket);
    let events = client.events();
    let workspace = add_project(&client, &repo);
    let profile = domain::AgentProfile {
        id: domain::AgentProfileId::new(),
        provider_id: domain::AgentProviderId::new("claude"),
        name: "isolated activity diagnostics".into(),
        executable: None,
        config_dir: None,
        args: vec![
            "--settings".into(),
            settings.to_string_lossy().into_owned(),
            "--setting-sources".into(),
            "".into(),
            "--strict-mcp-config".into(),
            "--disable-slash-commands".into(),
            "--tools".into(),
            "AskUserQuestion,Bash".into(),
            "--permission-mode".into(),
            "manual".into(),
            "--model".into(),
            "sonnet".into(),
        ],
        created_at: domain::Timestamp::now(),
    };
    let profile_id = profile.id;
    client
        .request(Request::SaveAgentProfile { profile })
        .unwrap();
    let (session, terminal) = match client.request(Request::CreateAgentSession {
        workspace_id: workspace, provider_id: domain::AgentProviderId::new("claude"), profile_id: Some(profile_id), parent: None,
        role: domain::SessionRole::Generic, resume: None, read_only: false, model: None, effort: None,
        initial_prompt: Some("This is an isolated activity smoke test. First call AskUserQuestion with the question 'Activity smoke: choose Continue', with options Continue and Stop. After Continue, use Bash to run exactly: printf 'activity-smoke-ok\\n' > probe.txt . Then respond SMOKE_DONE and stop. Do not inspect files, use other tools, or do any other work.".into()),
        title: None,
    }).unwrap() {
        Response::SessionCreated { session_id, terminal_id } => (session_id, terminal_id),
        other => panic!("launch: {other:?}"),
    };
    let attach = || match client
        .request(Request::AttachTerminal {
            terminal_id: terminal,
            size: domain::PtySize {
                cols: 120,
                rows: 40,
                pixel_width: 0,
                pixel_height: 0,
            },
        })
        .unwrap()
    {
        Response::AttachAck { snapshot } => snapshot,
        other => panic!("attach: {other:?}"),
    };
    let snapshot = attach();
    let mut grid = client::CellGrid::from_snapshot(&snapshot);
    let mut trusted = false;
    let mut trust_selecting = false;
    let mut trust_confirmations = 0;
    let mut answered = false;
    let mut confirmed = false;
    let mut permission = false;
    let mut idle = false;
    let mut screen = String::new();
    let deadline = Instant::now() + Duration::from_secs(180);
    while !idle {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                fs::write(diagnostics.join("last-screen.txt"), &screen).unwrap();
                if let Ok(Response::SessionTranscript(transcript)) =
                    client.request(Request::GetSessionTranscript {
                        session_id: session,
                        max_lines: None,
                        max_bytes: Some(8_192),
                    })
                {
                    fs::write(diagnostics.join("last-transcript.txt"), transcript.text).unwrap();
                }
                panic!(
                    "Claude smoke: {error}; trusted={trusted}, selecting={trust_selecting}, trust_confirmations={trust_confirmations}, answered={answered}, confirmed={confirmed}, permission={permission}; inspect {}",
                    diagnostics.display()
                );
            });
        let mut painted = false;
        match event {
            DaemonEvent::TerminalDelta { terminal_id, delta } if terminal_id == terminal => {
                let outcome = grid.apply_delta(&delta);
                painted = outcome != client::DeltaOutcome::Stale;
                if outcome == client::DeltaOutcome::NeedsResync {
                    // The initial resize can race queued deltas, just as it can in the GUI.
                    grid = client::CellGrid::from_snapshot(&attach());
                }
            }
            DaemonEvent::TerminalResync {
                terminal_id,
                snapshot,
            } if terminal_id == terminal && snapshot.seq > grid.last_seq => {
                grid = client::CellGrid::from_snapshot(&snapshot);
                painted = true;
            }
            DaemonEvent::SessionUpdated(s) if s.id == session => {
                if s.state.is_terminal() {
                    fs::write(diagnostics.join("last-screen.txt"), &screen).unwrap();
                    panic!("Claude ended during the smoke: {:?}", s.state);
                }
                idle = s.activity.state == domain::ActivityState::Idle
                    && repo.join("probe.txt").exists();
            }
            _ => {}
        }
        if !painted {
            continue;
        }
        screen.clear();
        for row in &grid.visible {
            for cell in row.cells.iter() {
                screen.push_str(&cell.text);
            }
            screen.push('\n');
        }
        if screen.contains("Yes, I trust this folder") && screen.contains("No, exit") {
            let yes_selected = screen.lines().any(|line| {
                line.trim_start().starts_with('❯') && line.contains("Yes, I trust this folder")
            });
            let no_selected = screen
                .lines()
                .any(|line| line.trim_start().starts_with('❯') && line.contains("No, exit"));
            // Wait for the selection's repaint: batching Down+Enter can confirm the old choice.
            if yes_selected && !no_selected && trust_confirmations < 3 {
                fs::write(diagnostics.join("trust-confirm.txt"), &screen).unwrap();
                client
                    .request(Request::WriteTerminalInput {
                        terminal_id: terminal,
                        bytes: b"\r".to_vec(),
                    })
                    .unwrap();
                trusted = true;
                trust_selecting = false;
                trust_confirmations += 1;
            } else if !trust_selecting {
                fs::write(diagnostics.join("trust-select.txt"), &screen).unwrap();
                client
                    .request(Request::WriteTerminalInput {
                        terminal_id: terminal,
                        bytes: b"\x1b[B".to_vec(),
                    })
                    .unwrap();
                trust_selecting = true;
            }
        } else if !answered
            && screen.contains("Activity smoke")
            && screen.contains("Continue")
            && screen.contains("Stop")
            && screen.contains("Enter to select")
        {
            client
                .request(Request::WriteTerminalInput {
                    terminal_id: terminal,
                    bytes: b"\r".to_vec(),
                })
                .unwrap();
            answered = true;
        } else if answered && !confirmed && screen.contains("Submit") {
            client
                .request(Request::WriteTerminalInput {
                    terminal_id: terminal,
                    bytes: b"\r".to_vec(),
                })
                .unwrap();
            confirmed = true;
        } else if !permission
            && screen.contains("probe.txt")
            && screen.contains("Do you want to proceed")
        {
            client
                .request(Request::WriteTerminalInput {
                    terminal_id: terminal,
                    bytes: b"\r".to_vec(),
                })
                .unwrap();
            permission = true;
        }
    }
    let log = fs::read_to_string(diagnostics.join("hooklog")).unwrap();
    for event in [
        "UserPromptSubmit",
        "PreToolUse",
        "PermissionRequest",
        "Stop",
    ] {
        assert!(log.contains(event), "missing {event}: {log}");
    }
    assert_eq!(
        fs::read_to_string(repo.join("probe.txt")).unwrap(),
        "activity-smoke-ok\n"
    );
    println!(
        "Claude activity diagnostics: {}\n{log}",
        diagnostics.display()
    );
    client
        .request(Request::KillSession {
            session_id: session,
        })
        .unwrap();
}

fn transcript(ctl: &Ctl, session: &str) -> String {
    ok(&ctl.run(&["session", "read", session, "--max-bytes", "200000"], &[]))["text"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn wait_text(ctl: &Ctl, session: &str, needle: &str) -> String {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let text = transcript(ctl, session);
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for transcript {needle} in session {session}; last transcript: {text:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn assert_stays_out(ctl: &Ctl, session: &str, needle: &str) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1200) {
        let text = transcript(ctl, session);
        assert!(!text.contains(needle), "{needle} appeared in {text}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn capture_of(harness: &Harness, attempt: &str) -> String {
    poll("capture file", || {
        fs::read_to_string(harness.capture.join(attempt)).ok()
    })
}

fn db_stamp(db: &Path) -> String {
    fn one(path: &Path) -> String {
        match fs::metadata(path) {
            Ok(meta) => format!(
                "{} {} {:?}",
                path.display(),
                meta.len(),
                meta.modified().ok()
            ),
            Err(_) => format!("{} missing", path.display()),
        }
    }
    format!(
        "{}\n{}\n{}",
        one(db),
        one(&PathBuf::from(format!("{}-wal", db.display()))),
        one(&PathBuf::from(format!("{}-shm", db.display())))
    )
}

fn start_run(ctl: &Ctl, objective: &str) -> String {
    let started = ok(&ctl.run(
        &[
            "run",
            "start",
            "--controller",
            "none",
            "--objective",
            objective,
        ],
        &[],
    ));
    field(&started, "run_id")
}

fn add_task_in(ctl: &Ctl, run: &str, title: &str, spec: &str, read_only: bool) -> String {
    let mut args = vec![
        "task", "add", "--run", run, "--title", title, "--spec", spec,
    ];
    if read_only {
        args.push("--read-only");
    }
    field(&ok(&ctl.run(&args, &[])), "task_id")
}

fn add_task(ctl: &Ctl, title: &str, spec: &str, after: Option<&str>, read_only: bool) -> String {
    let mut args = vec!["task", "add", "--title", title, "--spec", spec];
    if read_only {
        args.push("--read-only");
    }
    if let Some(after) = after {
        args.push("--after");
        args.push(after);
    }
    field(&ok(&ctl.run(&args, &[])), "task_id")
}

fn start_task(ctl: &Ctl, task: &str) -> Value {
    ok(&ctl.run(&["task", "start", task, "--provider", "claude"], &[]))
}

fn hook_state(ctl: &Ctl, session: &str, state: &str) {
    let ran = ctl.run(
        &["hook", "--state", state],
        &[("FORGE_SESSION_ID", session)],
    );
    assert_eq!(
        ran.code, 0,
        "hook exits 0 with no stdout\nstderr {}",
        ran.stderr
    );
}

fn report_done(ctl: &Ctl, started: &Value, run_id: &str, summary: &str) -> Value {
    let env = [
        ("FORGE_SESSION_ID", field(started, "session_id")),
        ("FORGE_RUN_ID", run_id.to_owned()),
        ("FORGE_TASK_ID", field(started, "task_id")),
        ("FORGE_ATTEMPT_ID", field(started, "attempt_id")),
    ];
    let refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    ok(&ctl.run(&["report", "--done", "--summary", summary], &refs))
}

fn await_ready(ctl: &Ctl, harness: &Harness, started: &Value) -> String {
    let attempt = field(started, "attempt_id");
    let session = field(started, "session_id");
    wait_text(ctl, &session, &format!("ready {attempt}"));
    capture_of(harness, &attempt)
}

#[test]
fn scenario_ledger_report_wait_and_restart() {
    let mut notes = Notes::scenario();
    notes.line("== ledger ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let run_id = start_run(&ctl, "ship the ledger");

    let once = ok(&ctl.run(
        &[
            "--request-id",
            "req-task-once",
            "task",
            "add",
            "--title",
            "idempotent task",
            "--spec",
            "once",
        ],
        &[],
    ));
    let again = ok(&ctl.run(
        &[
            "--request-id",
            "req-task-once",
            "task",
            "add",
            "--title",
            "idempotent task",
            "--spec",
            "a second body that must not be stored",
        ],
        &[],
    ));
    assert_eq!(once["task_id"], again["task_id"]);
    let listed = ok(&ctl.run(&["task", "list"], &[]));
    let copies = listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|task| task["title"] == "idempotent task")
        .count();
    assert_eq!(copies, 1, "same request id must not create a second task");
    notes.line(format!(
        "request_id_once task={} copies={copies}",
        once["task_id"]
    ));
    mcp_request_id_dedupes_a_retry(&ctl, &run_id);

    let report_task = add_task(&ctl, "report me", "PROMPT_TOKEN_report", None, false);
    let started = start_task(&ctl, &report_task);
    let capture = await_ready(&ctl, &harness, &started);
    assert!(
        capture.contains(&field(&started, "attempt_id")),
        "launch env missing attempt: {capture}"
    );
    assert!(
        capture.contains("PROMPT_TOKEN_report"),
        "brief was not the launch argv: {capture}"
    );
    assert!(
        capture.contains("SOCKET=") && !capture.lines().any(|line| line == "SOCKET="),
        "FORGE_SOCKET was not injected: {capture}"
    );
    let text = transcript(&ctl, &field(&started, "session_id"));
    assert!(
        !text.contains("PROMPT_TOKEN_report"),
        "prompt was pasted into the terminal: {text}"
    );
    report_done(&ctl, &started, &run_id, "REPORT_TOKEN_done");
    let shown = ok(&ctl.run(&["task", "show", &report_task], &[]));
    assert_eq!(shown["status"], "review", "{shown}");
    assert_eq!(shown["report"]["outcome"], "done", "{shown}");
    notes.line("report_moves_task_to_review status=review outcome=done");

    let waited = Instant::now();
    let wake = ok(&ctl.run(
        &["run", "wait", "--for", "reported", "--timeout", "8s"],
        &[],
    ));
    let elapsed = waited.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "wait was not immediate: {elapsed:?} {wake}"
    );
    let triggered = wake["triggered"].as_array().expect("triggered");
    assert!(
        triggered.iter().any(|item| item["kind"] == "reported"),
        "triggering item missing: {wake}"
    );
    notes.line(format!(
        "wait_immediate_ms={} kind=reported",
        elapsed.as_millis()
    ));

    let foreign = add_task(&ctl, "foreign report", "foreign", None, false);
    let foreign_started = start_task(&ctl, &foreign);
    await_ready(&ctl, &harness, &foreign_started);
    let foreign_env = [
        (
            "FORGE_SESSION_ID",
            "00000000-0000-0000-0000-000000000099".to_owned(),
        ),
        ("FORGE_ATTEMPT_ID", field(&foreign_started, "attempt_id")),
    ];
    let foreign_refs: Vec<(&str, &str)> = foreign_env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let refused = err(
        &ctl.run(
            &["report", "--done", "--summary", "not my attempt"],
            &foreign_refs,
        ),
        5,
    );
    assert_eq!(refused["error"]["code"], "conflict");
    notes.line("foreign_report_exit=5 code=conflict");
    ok(&ctl.run(
        &["session", "kill", &field(&foreign_started, "session_id")],
        &[],
    ));

    let retry = ok(&ctl.run(
        &[
            "task",
            "reject",
            &report_task,
            "--feedback",
            "FEEDBACK_TOKEN_retry",
            "--retry",
            "--provider",
            "claude",
        ],
        &[],
    ));
    let retry_attempt = field(&retry, "attempt_id");
    let retry_capture = await_ready(&ctl, &harness, &retry);
    assert!(
        retry_capture.contains("FEEDBACK_TOKEN_retry"),
        "retry prompt missing feedback: {retry_capture}"
    );
    assert!(
        retry_capture.contains("REPORT_TOKEN_done"),
        "retry prompt missing previous report: {retry_capture}"
    );
    notes.line("reject_retry_prompt_includes_feedback_and_previous_report");
    let old_env = [
        ("FORGE_SESSION_ID", field(&started, "session_id")),
        ("FORGE_ATTEMPT_ID", field(&started, "attempt_id")),
    ];
    let old_refs: Vec<(&str, &str)> = old_env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let superseded = err(
        &ctl.run(&["report", "--done", "--summary", "too late"], &old_refs),
        5,
    );
    assert_eq!(superseded["error"]["code"], "conflict");
    notes.line("superseded_report_exit=5 code=conflict");

    let die = add_task(&ctl, "exit quietly", "die", None, false);
    let die_started = start_task(&ctl, &die);
    await_ready(&ctl, &harness, &die_started);
    ok(&ctl.run(
        &["session", "kill", &field(&die_started, "session_id")],
        &[],
    ));
    let lost = poll("exited without report", || {
        let view = show(&ctl);
        let attempt = latest_attempt(&view, &die);
        (attempt["phase"] == "lost"
            && attempt["lost_reason"] == "exited_without_report"
            && view["attention"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["kind"] == "exited_without_report"))
        .then_some(view)
    });
    notes.line(format!(
        "exit_without_report phase=lost reason=exited_without_report attention={}",
        lost["attention"]
    ));

    Harness::crash(&running);
    let restarted = harness.boot();
    let ctl = Ctl::new(&restarted.socket);
    let view = show(&ctl);
    assert_eq!(view["run"]["status"], "interrupted", "{view}");
    let attempt = latest_attempt(&view, &field(&retry, "task_id"));
    assert_eq!(attempt["id"], retry_attempt);
    assert_eq!(attempt["phase"], "lost", "{attempt}");
    assert_eq!(attempt["lost_reason"], "daemon_restarted", "{attempt}");
    let quiet = latest_attempt(&view, &die);
    assert_eq!(quiet["lost_reason"], "exited_without_report");
    notes.line("restart run=interrupted attempt=lost reason=daemon_restarted nothing_resumed");
}

#[test]
fn scenario_integrate_cleanup_and_pull_request() {
    let mut notes = Notes::scenario();
    notes.line("== integrate ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let origin = harness.tmp.path().join("origin.git");
    let output = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&origin)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "bare repo: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["push", "-u", "origin", "main"]);

    let gh_log = harness.tmp.path().join("gh.log");
    let gh = write_executable(
        harness.tmp.path(),
        "fake-gh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nprintf '%s\\n' 'https://github.com/acme/forge/pull/7'\nexit 0\n",
            sh_quote(&gh_log.to_string_lossy()),
        ),
    );
    let running = harness.boot_with(|cfg| {
        cfg.github.executable = gh.to_string_lossy().into_owned();
    });
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let run_id = start_run(&ctl, "ship the merge");
    let view = show(&ctl);
    let integration = workspace_path(
        &client,
        view["run"]["integration_workspace_id"].as_str().unwrap(),
    );
    let base = rev_parse(&integration);

    let alpha = add_task(&ctl, "alpha", "change alpha", None, false);
    let delta = add_task(&ctl, "delta", "change delta", None, false);
    let later = add_task(&ctl, "later", "PROMPT_TOKEN_later", Some(&alpha), false);
    let ready = ok(&ctl.run(&["task", "list", "--ready"], &[]));
    assert!(
        !ready["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == later),
        "dependent task was ready too early: {ready}"
    );
    assert_eq!(task_named(&show(&ctl), "later")["status"], "pending");
    notes.line("dependent_unready_until_accept status=pending");

    let alpha_started = start_task(&ctl, &alpha);
    let delta_started = start_task(&ctl, &delta);
    await_ready(&ctl, &harness, &alpha_started);
    await_ready(&ctl, &harness, &delta_started);
    let alpha_path = workspace_path(&client, &field(&alpha_started, "workspace_id"));
    let delta_path = workspace_path(&client, &field(&delta_started, "workspace_id"));
    commit_file(&alpha_path, "file.txt", "alpha\n", "alpha");
    commit_file(&delta_path, "file.txt", "delta\n", "delta");
    report_done(&ctl, &alpha_started, &run_id, "ALPHA_REPORT_TOKEN");
    report_done(&ctl, &delta_started, &run_id, "delta done");
    ok(&ctl.run(&["task", "accept", &alpha], &[]));
    assert_eq!(task_named(&show(&ctl), "later")["status"], "ready");
    notes.line("dependent_ready_after_accept status=ready");
    ok(&ctl.run(
        &[
            "state",
            "set",
            "plan",
            "{\"ship\":true}",
            "--if-version",
            "0",
        ],
        &[],
    ));
    let digest = ok(&ctl.run(
        &["context"],
        &[
            ("FORGE_RUN_ID", run_id.as_str()),
            ("FORGE_TASK_ID", later.as_str()),
        ],
    ));
    let digest_text = digest["digest"].as_str().unwrap_or("");
    assert!(
        digest_text.contains("ALPHA_REPORT_TOKEN"),
        "context digest missing the accepted summary: {digest_text}"
    );
    assert!(
        digest_text.contains("plan="),
        "context digest missing the board: {digest_text}"
    );
    notes.line("context_includes_accepted_summary_and_board");

    let merged = ok(&ctl.run(&["task", "integrate", &alpha], &[]));
    assert_eq!(merged["state"], "integrated", "{merged}");
    let head = rev_parse(&integration);
    assert_ne!(head, base, "merge did not move the integration head");
    ok(&ctl.run(&["task", "accept", &delta], &[]));
    let later_started = start_task(&ctl, &later);
    let later_capture = await_ready(&ctl, &harness, &later_started);
    assert_eq!(later_started["base_commit"].as_str(), Some(head.as_str()));
    assert!(
        later_capture.contains("ALPHA_REPORT_TOKEN"),
        "new attempt prompt missing the dependency summary: {later_capture}"
    );
    notes.line(format!(
        "new_attempt_branched_from_integration_head base={head}"
    ));

    let conflict = ok(&ctl.run(&["task", "integrate", &delta], &[]));
    assert_eq!(conflict["state"], "conflict", "{conflict}");
    assert!(!conflict["conflicts"].as_array().unwrap().is_empty());
    let aborted = ok(&ctl.run(&["task", "integrate", &delta, "--abort"], &[]));
    assert_eq!(aborted["state"], "aborted", "{aborted}");
    let merge_head = Command::new("git")
        .arg("-C")
        .arg(&integration)
        .args(["rev-parse", "-q", "--verify", "MERGE_HEAD"])
        .output()
        .unwrap();
    assert!(!merge_head.status.success(), "abort left MERGE_HEAD");
    let again = ok(&ctl.run(&["task", "integrate", &delta], &[]));
    assert_eq!(again["state"], "conflict", "{again}");
    fs::write(integration.join("file.txt"), "resolved\n").unwrap();
    git(&integration, &["add", "--", "file.txt"]);
    let continued = ok(&ctl.run(&["task", "integrate", &delta, "--continue"], &[]));
    assert_eq!(continued["state"], "integrated", "{continued}");
    notes.line("merge_conflict_abort_then_continue state=integrated");

    ok(&ctl.run(
        &["session", "kill", &field(&alpha_started, "session_id")],
        &[],
    ));
    ok(&ctl.run(
        &["session", "kill", &field(&delta_started, "session_id")],
        &[],
    ));
    poll("alpha session exited", || {
        let list = ok(&ctl.run(&["session", "list"], &[]));
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| {
                session["id"] == field(&alpha_started, "session_id")
                    && session["state"].as_str().unwrap_or("").contains("Exited")
            })
            .then_some(())
    });
    fs::write(delta_path.join("leftover.txt"), "keep me\n").unwrap();
    let cleaned = ok(&ctl.run(&["task", "cleanup", &delta], &[]));
    let residual = cleaned["residual"].as_array().cloned().unwrap_or_default();
    assert!(
        !residual.is_empty(),
        "dirty worktree was removed without a residual: {cleaned}"
    );
    assert!(
        delta_path.exists(),
        "dirty worktree should still be on disk"
    );
    let alpha_branch = field(&alpha_started, "branch");
    let delta_branch = field(&delta_started, "branch");
    let removed = ok(&ctl.run(&["task", "cleanup", &alpha], &[]));
    assert!(
        removed["residual"].as_array().unwrap().is_empty(),
        "clean worktree reported a residual: {removed}"
    );
    assert!(
        !alpha_path.exists(),
        "clean managed worktree should have been removed"
    );
    for branch in [&alpha_branch, &delta_branch] {
        let listed = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["branch", "--list", branch])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&listed.stdout);
        assert!(
            text.contains(branch.as_str()),
            "cleanup deleted branch {branch}: {text}"
        );
    }
    notes.line(format!("cleanup_residual={} branches_kept", residual.len()));

    let events = client.events();
    while events.try_recv().is_ok() {}
    let closed = ok(&ctl.run(
        &[
            "run",
            "close",
            "--pr",
            "--draft",
            "--title",
            "Ship the merge",
            "--base",
            "main",
        ],
        &[],
    ));
    assert_eq!(
        closed["pull_request"]["url"], "https://github.com/acme/forge/pull/7",
        "close hid the pull request: {closed}"
    );
    let opened = poll("pull request", || {
        match events.recv_timeout(Duration::from_millis(200)) {
            Ok(DaemonEvent::PullRequestOpened { url, error, .. }) => Some((url, error)),
            Ok(_) => None,
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some((None, Some("disconnected".into()))),
        }
    });
    assert_eq!(
        opened.0.as_deref(),
        Some("https://github.com/acme/forge/pull/7"),
        "pull request failed: {opened:?}"
    );
    let gh_text = fs::read_to_string(&gh_log).unwrap_or_default();
    let creates = gh_text
        .lines()
        .filter(|line| line.contains("pr create"))
        .count();
    assert_eq!(creates, 1, "gh log:\n{gh_text}");
    assert!(
        gh_text.contains("--draft"),
        "draft was not passed to gh:\n{gh_text}"
    );
    notes.line("one_pull_request url=https://github.com/acme/forge/pull/7 draft=true");
}

#[test]
fn inbox_pointer_crosses_config_dirs_and_providers() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let run_id = start_run(&ctl, "ship the messages");
    let spawn = |name: &str, provider: &str| {
        let profile = domain::AgentProfile {
            id: domain::AgentProfileId::new(),
            provider_id: domain::AgentProviderId::new(provider),
            name: name.into(),
            executable: Some(harness.tmp.path().join("bin").join(provider)),
            config_dir: Some(harness.tmp.path().join(name)),
            args: vec![],
            created_at: domain::Timestamp::now(),
        };
        client
            .request(Request::SaveAgentProfile { profile })
            .unwrap();
        let spawned = ok(&ctl.run(
            &[
                "session",
                "spawn",
                "--project",
                &repo.to_string_lossy(),
                "--provider",
                provider,
                "--profile",
                name,
            ],
            &[],
        ));
        field(&spawned, "session_id")
    };
    let sender = spawn("sender", "claude");
    for (recipient, expected) in [
        (spawn("work", "claude"), "change"),
        (spawn("other", "opencode"), "message"),
    ] {
        hook_state(&ctl, &recipient, "waiting");
        ok(&ctl.run(
            &[
                "send",
                "--to",
                &format!("session:{recipient}"),
                "CROSS_PROFILE_SECRET",
            ],
            &[("FORGE_SESSION_ID", &sender), ("FORGE_RUN_ID", &run_id)],
        ));
        hook_state(&ctl, &recipient, "idle");
        let text = wait_text(&ctl, &recipient, &domain::orchestration::pointer_line(1));
        assert!(!text.contains("CROSS_PROFILE_SECRET"));
        let inbox = ok(&ctl.run(
            &[
                "session",
                "wait",
                &sender,
                "--for",
                "message,change",
                "--timeout",
                "2s",
            ],
            &[("FORGE_SESSION_ID", &recipient)],
        ));
        assert_eq!(inbox["matched"], "message");
        assert_eq!(inbox["inbox_session_id"], recipient);
        assert_eq!(inbox["messages"][0]["source_session_id"], sender);
        assert_eq!(inbox["messages"][0]["instructions"], "CROSS_PROFILE_SECRET");
        ok(&ctl.run(&["inbox", "--ack-all"], &[("FORGE_SESSION_ID", &recipient)]));
        let socket = running.socket.clone();
        let peer = sender.clone();
        let me = recipient.clone();
        let waiter = std::thread::spawn(move || {
            Ctl::new(&socket).run(
                &[
                    "session",
                    "wait",
                    &peer,
                    "--for",
                    "message,change",
                    "--timeout",
                    "10s",
                ],
                &[("FORGE_SESSION_ID", &me)],
            )
        });
        poll("combined watch", || {
            running
                .daemon
                .registry()
                .session_inbox_watched(recipient.parse().unwrap())
                .then_some(())
        });
        if expected == "change" {
            hook_state(&ctl, &sender, "working");
        } else {
            ok(&ctl.run(
                &["send", "--to", &format!("session:{recipient}"), "new mail"],
                &[("FORGE_SESSION_ID", &sender), ("FORGE_RUN_ID", &run_id)],
            ));
        }
        let event = ok(&waiter.join().unwrap());
        assert_eq!(event["matched"], expected);
        if expected == "message" {
            assert_eq!(event["messages"][0]["instructions"], "new mail");
        }
    }
}

#[test]
fn subscriptions_outlive_cli_calls_and_deliver_filtered_events_without_a_run() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    let workspace = add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let (owner, _) = client.create_shell_session(workspace).unwrap();
    let owner = owner.to_string();
    let env = [("FORGE_SESSION_ID", owner.as_str())];
    client
        .request(Request::SetProviderExecutable {
            provider_id: domain::AgentProviderId::new("claude"),
            path: Some(harness.tmp.path().join("bin/claude")),
        })
        .unwrap();
    let spawned = ok(&ctl.run(&["session", "spawn", "--provider", "claude"], &env));
    let target = field(&spawned, "session_id");
    let subscribe =
        |events: &str| ok(&ctl.run(&["session", "subscribe", &target, "--for", events], &env));
    let list = || ok(&ctl.run(&["session", "subscriptions"], &env));
    let next = || {
        let inbox = ok(&ctl.run(&["inbox", "--wait", "--timeout", "5s", "--ack-all"], &env));
        let messages = inbox["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["kind"], "pointer");
        serde_json::from_str::<Value>(messages[0]["instructions"].as_str().unwrap()).unwrap()
    };
    subscribe("idle,exit");
    subscribe("waiting,exit");
    assert_eq!(
        list()["subscriptions"],
        json!([{"session_id":target,"events":["waiting","exit"]}])
    );
    err(
        &ctl.run(
            &["session", "subscribe", &owner],
            &[("FORGE_SESSION_ID", &target)],
        ),
        5,
    );
    hook_state(&ctl, &target, "idle");
    hook_state(&ctl, &target, "waiting");
    hook_state(&ctl, &target, "waiting");
    assert_eq!(next(), json!({"session_id":target,"event":"waiting"}));
    ok(&ctl.run(&["session", "unsubscribe", &target], &env));
    assert_eq!(list()["subscriptions"], json!([]));
    hook_state(&ctl, &target, "idle");
    hook_state(&ctl, &target, "waiting");
    subscribe("exit");
    ok(&ctl.run(&["session", "kill", &target], &env));
    assert_eq!(next(), json!({"session_id":target,"event":"exit"}));
    assert_eq!(list()["subscriptions"], json!([]));
}

#[test]
fn scenario_pointer_broadcast_and_cli_events() {
    let mut notes = Notes::scenario();
    notes.line("== pointer ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    let main = add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let run_id = start_run(&ctl, "ship the messages");
    // A failed login-shell capture must not route test prompts to an installed CLI.
    client
        .request(Request::SetProviderExecutable {
            provider_id: domain::AgentProviderId::new("claude"),
            path: Some(harness.tmp.path().join("bin/claude")),
        })
        .unwrap();
    let left = add_task(&ctl, "left reader", "left", None, true);
    let right = add_task(&ctl, "right reader", "right", None, true);
    let left_started = start_task(&ctl, &left);
    let right_started = start_task(&ctl, &right);
    await_ready(&ctl, &harness, &left_started);
    await_ready(&ctl, &harness, &right_started);
    let left_session = field(&left_started, "session_id");
    let right_session = field(&right_started, "session_id");
    let pointer = domain::orchestration::pointer_line(1);

    // The process is in `cat` (it printed `ready`) and activity is still
    // Starting, so a message must not be typed.
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{left_session}"),
            "STARTING_SECRET",
        ],
        &[],
    ));
    assert_stays_out(&ctl, &left_session, &pointer);
    assert_stays_out(&ctl, &left_session, "STARTING_SECRET");
    hook_state(&ctl, &left_session, "waiting");
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{left_session}"),
            "WAITING_SECRET",
        ],
        &[],
    ));
    assert_stays_out(&ctl, &left_session, &pointer);
    assert_stays_out(&ctl, &left_session, "WAITING_SECRET");
    notes.line("pointer_suppressed_while_starting_and_waiting");
    hook_state(&ctl, &left_session, "idle");
    let deferred = domain::orchestration::pointer_line(2);
    let text = wait_text(&ctl, &left_session, &deferred);
    assert!(!text.contains("STARTING_SECRET") && !text.contains("WAITING_SECRET"));
    hook_state(&ctl, &left_session, "waiting");
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{left_session}"),
            "ACK_SECRET",
        ],
        &[],
    ));
    ok(&ctl.run(
        &["inbox", "--ack-all"],
        &[("FORGE_SESSION_ID", &left_session)],
    ));
    hook_state(&ctl, &left_session, "idle");
    assert_stays_out(&ctl, &left_session, &pointer);
    assert_stays_out(&ctl, &left_session, "ACK_SECRET");

    let shell = match client
        .request(Request::CreateShellSession {
            workspace_id: main,
            parent: None,
            role: SessionRole::Generic,
            title: None,
        })
        .expect("shell")
    {
        Response::SessionCreated {
            session_id,
            terminal_id,
        } => (session_id, terminal_id),
        other => panic!("shell: {other:?}"),
    };
    poll("shell running", || {
        let list = ok(&ctl.run(&["session", "list"], &[]));
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|session| {
                session["id"] == shell.0.to_string()
                    && session["state"].as_str().unwrap_or("").contains("Running")
                    && session["activity"] == "unknown"
            })
            .then_some(())
    });
    client
        .request(Request::WriteTerminalInput {
            terminal_id: shell.1,
            bytes: b"printf 'SHELL_READY\\n'\n".to_vec(),
        })
        .expect("write shell");
    wait_text(&ctl, &shell.0.to_string(), "SHELL_READY");
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{}", shell.0),
            "UNKNOWN_SECRET",
        ],
        &[],
    ));
    assert_stays_out(&ctl, &shell.0.to_string(), &pointer);
    assert_stays_out(&ctl, &shell.0.to_string(), "UNKNOWN_SECRET");
    notes.line("pointer_suppressed_while_unknown");

    hook_state(&ctl, &right_session, "working");
    hook_state(&ctl, &right_session, "idle");
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{right_session}"),
            "IDLE_SECRET",
        ],
        &[],
    ));
    let idle_text = wait_text(&ctl, &right_session, &pointer);
    // The tty echoes the typed line and `cat` writes it again, so one delivery
    // shows up twice. A second delivery would be four.
    assert_eq!(idle_text.matches(&pointer).count(), 2, "{idle_text}");
    assert!(!idle_text.contains("IDLE_SECRET"), "{idle_text}");
    notes.line("pointer_typed_once_while_idle");

    // A session with an empty inbox, so `inbox --wait` stays blocked and the
    // watch is still registered when the message is stored.
    let watched = add_task(&ctl, "watched reader", "watched", None, true);
    let watched_started = start_task(&ctl, &watched);
    await_ready(&ctl, &harness, &watched_started);
    let watched_session = field(&watched_started, "session_id");
    hook_state(&ctl, &watched_session, "working");
    hook_state(&ctl, &watched_session, "idle");
    let mut waiting = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .args([
            "--json",
            "--socket",
            running.socket.to_str().unwrap(),
            "--timeout",
            "30s",
            "inbox",
            "--wait",
            "--timeout",
            "30s",
        ])
        .env("FORGE_SOCKET", &running.socket)
        .env("FORGE_SESSION_ID", &watched_session)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("inbox wait");
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        waiting.try_wait().unwrap().is_none(),
        "inbox wait exited before a message arrived"
    );
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{watched_session}"),
            "WATCH_SECRET",
        ],
        &[],
    ));
    assert_stays_out(&ctl, &watched_session, &pointer);
    assert_stays_out(&ctl, &watched_session, "WATCH_SECRET");
    let _ = waiting.kill();
    let _ = waiting.wait();
    notes.line("pointer_suppressed_while_inbox_wait");

    hook_state(&ctl, &watched_session, "working");
    hook_state(&ctl, &watched_session, "idle");
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{watched_session}"),
            "SECOND_IDLE_SECRET",
        ],
        &[],
    ));
    // The watched inbox already holds the suppressed message, so this delivery
    // says "2 new messages", not the one-message line.
    let twice = poll("second pointer", || {
        let text = transcript(&ctl, &watched_session);
        text.contains("read your inbox").then_some(text)
    });
    assert!(!twice.contains("SECOND_IDLE_SECRET"), "{twice}");
    notes.line("pointer_typed_again_after_inbox_wait_ended");

    let posted = ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("run:{run_id}"),
            "RUN_BROADCAST_TOKEN",
        ],
        &[],
    ));
    assert_eq!(
        posted["ids"].as_array().map(|ids| ids.len()),
        Some(3),
        "one run message should store one envelope per live attempt: {posted}"
    );
    for session in [&left_session, &right_session, &watched_session] {
        let inbox = ok(&ctl.run(&["inbox"], &[("FORGE_SESSION_ID", session.as_str())]));
        let hits = inbox["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["instructions"] == "RUN_BROADCAST_TOKEN")
            .count();
        assert_eq!(hits, 1, "session {session} inbox: {inbox}");
    }
    notes.line("run_message_one_envelope_per_live_attempt count=3");

    let gui = Client::connect(&running.socket, "gui-observer").unwrap();
    let cli = Client::connect_as(&running.socket, "cli-observer", ClientKind::Cli).unwrap();
    let gui_events = gui.events();
    let cli_events = cli.events();
    for _ in 0..20 {
        gui.request(Request::WriteTerminalInput {
            terminal_id: shell.1,
            bytes: b"printf 'burst\\n'\n".to_vec(),
        })
        .unwrap();
    }
    let start = Instant::now();
    let mut gui_saw = false;
    let mut cli_saw = false;
    while start.elapsed() < Duration::from_secs(4) {
        match gui_events.try_recv() {
            Ok(DaemonEvent::TerminalActivity { .. }) => gui_saw = true,
            Ok(_) => {}
            Err(_) => {}
        }
        match cli_events.try_recv() {
            Ok(DaemonEvent::TerminalActivity { .. }) => cli_saw = true,
            Ok(_) => {}
            Err(_) => {}
        }
        if gui_saw && start.elapsed() > Duration::from_millis(500) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(gui_saw, "a GUI client saw no terminal activity");
    assert!(!cli_saw, "a CLI connection observed terminal activity");
    notes.line("cli_connection_saw_no_terminal_activity");
}

#[tokio::test]
async fn hook_is_silent_and_bounded_when_the_daemon_stalls_during_hello() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let ctl = Ctl::new(&tmp.path().join("socket"));
    let listener = tokio::net::UnixListener::bind(&ctl.socket).unwrap();
    let hook = tokio::task::spawn_blocking(move || {
        ctl.run(
            &["hook", "--state", "waiting"],
            &[("FORGE_SESSION_ID", &domain::SessionId::new().to_string())],
        )
    });
    let (_peer, _) = tokio::time::timeout(DEADLINE, listener.accept())
        .await
        .unwrap()
        .unwrap();
    let ran = tokio::time::timeout(Duration::from_secs(3), hook)
        .await
        .expect("hook blocked on the ordinary five-second handshake")
        .unwrap();
    assert_eq!(ran.code, 0);
    assert!(ran.stdout.is_empty(), "{}", ran.stdout);
    assert!(ran.stderr.is_empty(), "{}", ran.stderr);
}

#[test]
fn scenario_hooks_do_not_write_sqlite() {
    let mut notes = Notes::scenario();
    notes.line("== hooks ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let _run = start_run(&ctl, "ship the hooks");
    let task = add_task(&ctl, "hook me", "hook", None, true);
    let started = start_task(&ctl, &task);
    await_ready(&ctl, &harness, &started);
    let session = field(&started, "session_id");
    // Let the spawn's own session upsert finish, then require a quiet stamp.
    std::thread::sleep(Duration::from_millis(300));
    let first = db_stamp(&harness.db);
    std::thread::sleep(Duration::from_millis(200));
    let stable = db_stamp(&harness.db);
    assert_eq!(
        first, stable,
        "database was still being written before the burst"
    );
    for _ in 0..40 {
        let ran = ctl.run(
            &["hook", "--state", "idle", "--source", "test"],
            &[("FORGE_SESSION_ID", session.as_str())],
        );
        assert_eq!(ran.code, 0, "hook must exit 0: {}", ran.stderr);
    }
    let after = db_stamp(&harness.db);
    assert_eq!(
        stable, after,
        "hook burst wrote SQLite\nbefore {stable}\nafter {after}"
    );
    notes.line("hook_burst_sqlite_writes=0 exit=0");
}

#[test]
fn contract_schema_usage_not_found_policy_cas_and_timeout() {
    let mut notes = Notes::file("contract.log");
    let bin = env!("CARGO_BIN_EXE_forgectl");
    let schema = finish(
        Command::new(bin)
            .args(["--json", "schema"])
            .output()
            .unwrap(),
    );
    notes.line(format!("schema exit={}", schema.code));
    notes.line(&schema.stdout);
    let schema_value = ok(&schema);
    let locked: Value = serde_json::from_str(include_str!("fixtures/schema.json")).unwrap();
    assert_eq!(schema_value, locked);

    let usage = finish(
        Command::new(bin)
            .args(["--json", "guide", "no-such-guide"])
            .output()
            .unwrap(),
    );
    notes.line(format!("usage exit={}", usage.code));
    notes.line(&usage.stdout);
    let usage_value = err(&usage, 2);
    assert_eq!(usage_value["error"]["code"], "usage");
    assert!(usage_value["error"]["next"][0]
        .as_array()
        .unwrap()
        .iter()
        .any(|part| part == "forgectl"));

    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot_with(|cfg| {
        cfg.orchestration.max_tasks_per_run = 1;
    });
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);

    let missing = ctl.run(
        &["task", "show", "00000000-0000-0000-0000-000000000001"],
        &[],
    );
    notes.line(format!("not_found exit={}", missing.code));
    notes.line(&missing.stdout);
    let missing_value = err(&missing, 4);
    assert_eq!(missing_value["error"]["code"], "not_found");

    let _run = start_run(&ctl, "contract run");
    ok(&ctl.run(&["task", "add", "--title", "only", "--spec", "one"], &[]));
    let policy = ctl.run(&["task", "add", "--title", "second", "--spec", "two"], &[]);
    notes.line(format!("policy exit={}", policy.code));
    notes.line(&policy.stdout);
    let policy_value = err(&policy, 6);
    assert_eq!(policy_value["error"]["code"], "policy");
    let reason = policy_value["error"]["details"]["reason"]
        .as_str()
        .unwrap_or("");
    assert!(
        reason.starts_with("policy:"),
        "policy details: {}",
        policy.stdout
    );

    ok(&ctl.run(
        &["state", "set", "plan", "{\"n\":1}", "--if-version", "0"],
        &[],
    ));
    let conflict = ctl.run(
        &["state", "set", "plan", "{\"n\":2}", "--if-version", "0"],
        &[],
    );
    notes.line(format!("conflict exit={}", conflict.code));
    notes.line(&conflict.stdout);
    let conflict_value = err(&conflict, 5);
    assert_eq!(conflict_value["error"]["code"], "conflict");
    assert_eq!(
        conflict_value["error"]["details"]["current_version"],
        json!(1),
        "{}",
        conflict.stdout
    );

    let waited = ctl.run(
        &["run", "wait", "--for", "reported", "--timeout", "200ms"],
        &[],
    );
    notes.line(format!("timeout exit={}", waited.code));
    notes.line(&waited.stdout);
    let waited_value = err(&waited, 124);
    assert_eq!(waited_value["error"]["code"], "timeout");
}

#[test]
fn launch_human_controller_twice() {
    let mut first = String::new();
    let mut second = String::new();
    let mut shapes = Vec::new();
    for (index, log) in [&mut first, &mut second].into_iter().enumerate() {
        let harness = Harness::new();
        let repo = init_repo(harness.tmp.path());
        let running = harness.boot();
        let client = connect(&running.socket);
        add_project(&client, &repo);
        let ctl = Ctl::new(&running.socket);
        let status = ctl.run(
            &["status"],
            &[
                ("FORGE_SESSION_ID", "11111111-1111-4111-8111-111111111111"),
                ("FORGE_RUN_ID", "22222222-2222-4222-8222-222222222222"),
                ("FORGE_TASK_ID", "33333333-3333-4333-8333-333333333333"),
                ("FORGE_ATTEMPT_ID", "44444444-4444-4444-8444-444444444444"),
            ],
        );
        log.push_str(&format!("status exit={}\n{}\n", status.code, status.stdout));
        let status_result = ok(&status);
        assert!(status_result["protocol_version"].as_u64().is_some());
        assert_eq!(
            status_result["caller"]["session_id"],
            "11111111-1111-4111-8111-111111111111"
        );
        assert!(status_result["limits"]["enabled"].as_bool().unwrap());

        let run = ok(&ctl.run(
            &[
                "run",
                "start",
                "--controller",
                "none",
                "--objective",
                "launch the loop",
            ],
            &[],
        ));
        log.push_str(&format!("run exit=0\n{run}\n"));
        let run_id = field(&run, "run_id");
        let task = add_task(&ctl, "launch task", "PROMPT_TOKEN_launch", None, false);
        log.push_str(&format!("task {task}\n"));
        let started = start_task(&ctl, &task);
        log.push_str(&format!("start {started}\n"));
        await_ready(&ctl, &harness, &started);
        let reported = report_done(&ctl, &started, &run_id, "launch done");
        log.push_str(&format!("report exit=0\n{reported}\n"));
        let shown = ok(&ctl.run(&["task", "show", &task], &[]));
        log.push_str(&format!("show exit=0\n{shown}\n"));
        assert_eq!(shown["status"], "review", "{shown}");
        assert_eq!(shown["report"]["outcome"], "done", "{shown}");
        shapes.push((json_shape(&status_result), json_shape(&shown)));
        write_log(
            if index == 0 {
                "launch-1.log"
            } else {
                "launch-2.log"
            },
            log,
        );
    }
    assert_eq!(shapes[0].0, shapes[1].0, "status shape diverged");
    assert_eq!(shapes[0].1, shapes[1].1, "show shape diverged");
}

#[test]
fn scenario_answer_resumes_blocked_and_close_keeps_residual() {
    let mut notes = Notes::scenario();
    notes.line("== answer ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let run_id = start_run(&ctl, "ship the answer");
    let task = add_task(&ctl, "ask me", "PROMPT_TOKEN_ask", None, false);
    let started = start_task(&ctl, &task);
    await_ready(&ctl, &harness, &started);
    let session = field(&started, "session_id");
    let attempt = field(&started, "attempt_id");
    let workspace = workspace_path(&client, &field(&started, "workspace_id"));
    commit_file(&workspace, "patch.txt", "PATCH_TOKEN\n", "patch");
    let review = ok(&ctl.run(&["task", "review", &task, "--patch"], &[]));
    let patch_text = review["patches"].to_string();
    assert!(
        patch_text.contains("PATCH_TOKEN"),
        "review --patch dropped the patch: {review}"
    );
    let bare = ok(&ctl.run(&["task", "review", &task], &[]));
    assert!(
        bare.get("patches").is_none()
            || bare["patches"]
                .as_array()
                .is_some_and(|patches| patches.is_empty()),
        "review without --patch attached a patch: {bare}"
    );
    notes.line("review_patch_includes_diff");

    let mut asking = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .args([
            "--json",
            "--socket",
            running.socket.to_str().unwrap(),
            "--timeout",
            "20s",
            "ask",
            "--wait",
            "--timeout",
            "12s",
            "NEED_ANSWER_TOKEN",
        ])
        .env("FORGE_SOCKET", &running.socket)
        .env("FORGE_SESSION_ID", &session)
        .env("FORGE_RUN_ID", &run_id)
        .env("FORGE_TASK_ID", &task)
        .env("FORGE_ATTEMPT_ID", &attempt)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ask --wait");
    let question = poll("question attention", || {
        let view = show(&ctl);
        view["attention"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| {
                item["kind"] == "question"
                    && item["task_id"] == task
                    && item["text"] == "NEED_ANSWER_TOKEN"
            })
            .cloned()
    });
    notes.line(format!("question_has_task_id {}", question["task_id"]));
    let waited = ok(&ctl.run(
        &[
            "run",
            "wait",
            "--for",
            "question",
            "--task",
            &task,
            "--timeout",
            "2s",
        ],
        &[],
    ));
    assert!(
        waited["triggered"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "question" && item["task_id"] == task),
        "run wait --task dropped the question: {waited}"
    );
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{session}"),
            "--kind",
            "answer",
            "ANSWER_TOKEN",
        ],
        &[],
    ));
    let finished = poll("ask --wait", || asking.try_wait().ok().flatten());
    assert!(finished.success(), "ask --wait exit {finished:?}");
    let mut stdout = String::new();
    asking
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(
        stdout.contains("ANSWER_TOKEN"),
        "ask --wait did not return the answer: {stdout}"
    );
    notes.line("ask_wait_unblocked_by_answer");

    let env = [
        ("FORGE_SESSION_ID", session.clone()),
        ("FORGE_RUN_ID", run_id.clone()),
        ("FORGE_TASK_ID", task.clone()),
        ("FORGE_ATTEMPT_ID", attempt.clone()),
    ];
    let refs: Vec<(&str, &str)> = env
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    ok(&ctl.run(
        &["report", "--blocked", "--summary", "need a decision"],
        &refs,
    ));
    let blocked = ok(&ctl.run(&["task", "show", &task], &[]));
    assert_eq!(blocked["status"], "blocked", "{blocked}");
    assert_eq!(blocked["attempt"]["phase"], "reported", "{blocked}");
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{session}"),
            "--kind",
            "answer",
            "CONTINUE_TOKEN",
        ],
        &[],
    ));
    let resumed = ok(&ctl.run(&["task", "show", &task], &[]));
    assert_eq!(resumed["status"], "active", "{resumed}");
    assert_eq!(resumed["attempt"]["phase"], "running", "{resumed}");
    ok(&ctl.run(&["report", "--done", "--summary", "continued"], &refs));
    notes.line("blocked_answer_returns_same_attempt_to_active");

    let digest = ok(&ctl.run(
        &["context"],
        &[
            ("FORGE_SESSION_ID", session.as_str()),
            ("FORGE_RUN_ID", run_id.as_str()),
            ("FORGE_TASK_ID", task.as_str()),
        ],
    ));
    let digest_text = digest["digest"].as_str().unwrap_or("");
    assert!(
        digest_text.contains("Unread messages: ") && !digest_text.contains("Unread messages: 0"),
        "context hid unread messages: {digest_text}"
    );
    notes.line("context_counts_unread");

    ok(&ctl.run(&["task", "accept", &task], &[]));
    ok(&ctl.run(&["task", "integrate", &task], &[]));
    fs::write(workspace.join("leftover.txt"), "keep\n").unwrap();
    let closed = ok(&ctl.run(&["run", "close", "--cleanup"], &[]));
    let residual = closed["residual"].as_array().cloned().unwrap_or_default();
    assert!(
        !residual.is_empty(),
        "close --cleanup claimed a dirty worktree was removed: {closed}"
    );
    assert!(workspace.exists(), "dirty worktree was removed");
    notes.line(format!("close_cleanup_residual={}", residual.len()));
}

#[test]
fn scenario_overlapping_starts_keep_one_writer() {
    let mut notes = Notes::scenario();
    notes.line("== one writer ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let _run = start_run(&ctl, "ship one writer");
    let first = add_task(&ctl, "writer one", "one", None, false);
    let second = add_task(&ctl, "writer two", "two", None, false);
    let socket = running.socket.clone();
    let left = first.clone();
    let right = second.clone();
    let socket_left = socket.clone();
    let started = std::thread::spawn(move || {
        Ctl::new(&socket_left).run(
            &[
                "task",
                "start",
                &left,
                "--provider",
                "claude",
                "--placement",
                "integration",
            ],
            &[],
        )
    });
    let other = Ctl::new(&socket).run(
        &[
            "task",
            "start",
            &right,
            "--provider",
            "claude",
            "--placement",
            "integration",
        ],
        &[],
    );
    let one = started.join().expect("start thread");
    let codes = [one.code, other.code];
    assert!(
        codes.contains(&0) && codes.contains(&6),
        "overlapping writers both passed or both failed: codes {codes:?}\n{} / {}\n{} / {}",
        one.stdout,
        other.stdout,
        one.stderr,
        other.stderr
    );
    let view = show(&ctl);
    let live = view["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attempt| attempt["phase"] == "running" || attempt["phase"] == "starting")
        .count();
    assert_eq!(live, 1, "two writing attempts were stored: {view}");
    notes.line("overlapping_starts_one_writer");
}

#[test]
fn scenario_overlapping_starts_of_one_task_store_one_attempt() {
    let mut notes = Notes::scenario();
    notes.line("== same task ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);

    for round in 0..4 {
        let run_id = start_run(&ctl, &format!("read only overlap {round}"));
        let task = add_task_in(&ctl, &run_id, &format!("read {round}"), "once", true);
        let (one, other) = overlap_start(
            &running.socket,
            &["task", "start", &task, "--provider", "claude"],
            &["task", "start", &task, "--provider", "claude"],
        );
        assert_one_stored(&ctl, &run_id, &task, &one, &other);
    }
    notes.line("same_task_read_only_one_attempt");

    for round in 0..4 {
        let run_id = start_run(&ctl, &format!("branch overlap {round}"));
        let task = add_task_in(&ctl, &run_id, &format!("write {round}"), "once", false);
        let left = format!("forge/left-{round}");
        let right = format!("forge/right-{round}");
        let (one, other) = overlap_start(
            &running.socket,
            &[
                "task",
                "start",
                &task,
                "--provider",
                "claude",
                "--branch",
                &left,
            ],
            &[
                "task",
                "start",
                &task,
                "--provider",
                "claude",
                "--branch",
                &right,
            ],
        );
        assert_one_stored(&ctl, &run_id, &task, &one, &other);
        let winner = if one.code == 0 { &one } else { &other };
        let branch = field(&ok(winner), "branch");
        let loser = if branch == left { &right } else { &left };
        let listed = worktree_list(&repo);
        assert!(
            listed.contains(&branch),
            "winning branch missing from worktree list: {listed}"
        );
        assert!(
            !listed.contains(loser),
            "refused start left worktree {loser}: {listed}"
        );
        let view = ok(&ctl.run(&["run", "show", &run_id], &[]));
        let stored = view["attempts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|attempt| attempt["task_id"] == task)
            .unwrap();
        assert_eq!(stored["branch"], json!(branch), "{view}");
    }
    notes.line("same_task_distinct_branches_one_worktree");
}

fn overlap_start(socket: &Path, left: &[&str], right: &[&str]) -> (Ran, Ran) {
    let socket_left = socket.to_path_buf();
    let left: Vec<String> = left.iter().map(|arg| (*arg).to_owned()).collect();
    let started = std::thread::spawn(move || {
        let args: Vec<&str> = left.iter().map(String::as_str).collect();
        Ctl::new(&socket_left).run(&args, &[])
    });
    let other = Ctl::new(socket).run(right, &[]);
    (started.join().expect("start thread"), other)
}

fn assert_one_stored(ctl: &Ctl, run_id: &str, task: &str, one: &Ran, other: &Ran) {
    let codes = [one.code, other.code];
    assert!(
        codes.contains(&0) && codes.contains(&5),
        "same-task overlap did not keep a single start: codes {codes:?}\n{} / {}\n{} / {}",
        one.stdout,
        other.stdout,
        one.stderr,
        other.stderr
    );
    let view = ok(&ctl.run(&["run", "show", run_id], &[]));
    let attempts: Vec<&Value> = view["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attempt| attempt["task_id"] == task)
        .collect();
    assert_eq!(attempts.len(), 1, "stored more than one attempt: {view}");
    assert_eq!(attempts[0]["n"], json!(1), "{view}");
}

fn worktree_list(repo: &Path) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .expect("git worktree list");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn scenario_configured_stall_is_attention() {
    let mut notes = Notes::scenario();
    notes.line("== stall ==");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot_with(|cfg| {
        cfg.orchestration.stall_after_secs = 1;
    });
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let _run = start_run(&ctl, "ship the stall");
    let task = add_task(&ctl, "idle worker", "idle", None, true);
    let started = start_task(&ctl, &task);
    await_ready(&ctl, &harness, &started);
    hook_state(&ctl, &field(&started, "session_id"), "idle");
    let view = poll("stalled attention", || {
        let view = show(&ctl);
        view["attention"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "stalled" && item["task_id"] == task)
            .then_some(view)
    });
    notes.line(format!("configured_stall_attention {}", view["attention"]));
}

#[test]
fn scenario_providers_hand_work_to_each_other() {
    let mut notes = Notes::file("providers.log");
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);

    let providers = poll("every provider detected", || {
        let providers = ok(&ctl.run(&["providers"], &[]));
        let ready = ["claude", "opencode", "cursor"].iter().all(|id| {
            providers.as_array().unwrap().iter().any(|row| {
                row["descriptor"]["id"] == *id
                    && row["detection"]["status"].get("Installed").is_some()
            })
        });
        ready.then_some(providers)
    });
    let versions: Vec<String> = providers
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| {
            let id = row["descriptor"]["id"].as_str()?;
            let version = row["detection"]["status"]["Installed"]["version"]
                .as_str()
                .unwrap_or("");
            Some(format!("{id}={version}"))
        })
        .collect();
    notes.line(format!("providers installed={}", versions.join(",")));

    let started = ok(&ctl.run(
        &[
            "run",
            "start",
            "--controller",
            "agent:claude",
            "--objective",
            "CROSS_PROVIDER_OBJECTIVE",
        ],
        &[],
    ));
    let run_id = field(&started, "run_id");
    let controller = field(&started, "controller_session_id");
    let controller_capture = capture_of(&harness, &format!("session-{controller}"));
    assert!(
        controller_capture.contains("PROVIDER=claude\n"),
        "controller did not launch claude: {controller_capture}"
    );
    assert!(
        controller_capture.contains("BIN=claude\n"),
        "{controller_capture}"
    );
    assert!(
        controller_capture.contains(&format!("RUN={run_id}\n")),
        "controller missing its run: {controller_capture}"
    );
    assert!(
        controller_capture.contains("TASK=\n") && controller_capture.contains("ATTEMPT=\n"),
        "controller was given a worker identity: {controller_capture}"
    );
    assert!(
        controller_capture.contains("JSON=1\n"),
        "agent was not forced onto JSON: {controller_capture}"
    );
    assert!(
        controller_capture.contains("You are the controller"),
        "controller prompt was not the launch argv: {controller_capture}"
    );
    assert!(
        !transcript(&ctl, &controller).contains("CROSS_PROVIDER_OBJECTIVE"),
        "controller prompt was pasted into the terminal"
    );
    notes.line(format!(
        "controller provider=claude session={controller} prompt=argv json=1"
    ));

    let task = add_task_in(&ctl, &run_id, "cursor writes", "PROMPT_TOKEN_cursor", false);
    let writer = ok(&ctl.run(
        &["task", "start", &task, "--provider", "cursor"],
        &[("FORGE_SESSION_ID", controller.as_str())],
    ));
    let writer_attempt = field(&writer, "attempt_id");
    let writer_session = field(&writer, "session_id");
    let writer_capture = await_ready(&ctl, &harness, &writer);
    assert!(
        writer_capture.contains("PROVIDER=cursor\n"),
        "{writer_capture}"
    );
    assert!(writer_capture.contains("BIN=agent\n"), "{writer_capture}");
    assert!(
        writer_capture.contains("PROMPT_TOKEN_cursor"),
        "cursor launch argv dropped the spec: {writer_capture}"
    );
    assert!(
        !writer_capture.contains("--prompt"),
        "cursor was given OpenCode's prompt flag: {writer_capture}"
    );
    assert!(
        writer_capture.contains(&format!("TASK={task}\n")),
        "{writer_capture}"
    );
    assert!(
        writer_capture.contains(&format!("ATTEMPT={writer_attempt}\n")),
        "{writer_capture}"
    );
    assert!(
        !transcript(&ctl, &writer_session).contains("PROMPT_TOKEN_cursor"),
        "worker prompt was pasted into the terminal"
    );
    let integration = show(&ctl)["run"]["integration_workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(
        field(&writer, "workspace_id"),
        integration,
        "write attempt shared the integration checkout"
    );
    notes.line(format!(
        "worker provider=cursor session={writer_session} attempt={writer_attempt} prompt=positional not-pasted worktree=own"
    ));

    let mut asking = Command::new(env!("CARGO_BIN_EXE_forgectl"))
        .args([
            "--json",
            "--socket",
            running.socket.to_str().unwrap(),
            "--timeout",
            "20s",
            "ask",
            "--wait",
            "--timeout",
            "12s",
            "WRITER_QUESTION",
        ])
        .env("FORGE_SOCKET", &running.socket)
        .env("FORGE_SESSION_ID", &writer_session)
        .env("FORGE_RUN_ID", &run_id)
        .env("FORGE_TASK_ID", &task)
        .env("FORGE_ATTEMPT_ID", &writer_attempt)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cursor ask");
    poll("cursor question", || {
        let view = show(&ctl);
        view["attention"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["kind"] == "question" && item["text"] == "WRITER_QUESTION")
            .then_some(())
    });
    ok(&ctl.run(
        &[
            "send",
            "--to",
            &format!("session:{writer_session}"),
            "--kind",
            "answer",
            "CLAUDE_ANSWER",
        ],
        &[("FORGE_SESSION_ID", controller.as_str())],
    ));
    let finished = poll("cursor ask returned", || asking.try_wait().ok().flatten());
    assert!(finished.success(), "ask --wait exit {finished:?}");
    let mut stdout = String::new();
    asking
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    assert!(stdout.contains("CLAUDE_ANSWER"), "{stdout}");
    notes.line("cursor asked; claude controller answered");

    report_done(&ctl, &writer, &run_id, "REPORT_FROM_CURSOR");
    let reviewed = ok(&ctl.run(&["task", "show", &task], &[]));
    assert_eq!(reviewed["status"], "review");
    assert_eq!(reviewed["attempt"]["provider_id"], "cursor");
    assert_eq!(reviewed["report"]["summary"], "REPORT_FROM_CURSOR");
    notes.line("cursor report settled the task status=review");

    let retried = ok(&ctl.run(
        &[
            "task",
            "reject",
            &task,
            "--feedback",
            "FEEDBACK_FOR_CLAUDE",
            "--retry",
            "--provider",
            "claude",
        ],
        &[("FORGE_SESSION_ID", controller.as_str())],
    ));
    let retry_attempt = field(&retried, "attempt_id");
    let retry_capture = await_ready(&ctl, &harness, &retried);
    assert!(
        retry_capture.contains("PROVIDER=claude\n"),
        "{retry_capture}"
    );
    assert!(retry_capture.contains("BIN=claude\n"), "{retry_capture}");
    assert!(
        retry_capture.contains("FEEDBACK_FOR_CLAUDE"),
        "retry launch dropped the controller feedback: {retry_capture}"
    );
    assert!(
        retry_capture.contains("REPORT_FROM_CURSOR"),
        "retry launch dropped the cursor report: {retry_capture}"
    );
    assert_ne!(
        field(&retried, "workspace_id"),
        field(&writer, "workspace_id")
    );
    notes.line(format!(
        "retry provider=claude attempt={retry_attempt} prompt includes cursor report and controller feedback"
    ));

    let reviewer = add_task_in(&ctl, &run_id, "opencode reads", "OPENCODE_TOKEN", true);
    let refused = err(
        &ctl.run(
            &["task", "start", &reviewer, "--provider", "opencode"],
            &[("FORGE_SESSION_ID", controller.as_str())],
        ),
        1,
    );
    assert_eq!(refused["error"]["code"], "invalid_request");
    let opencode_task = add_task_in(&ctl, &run_id, "opencode works", "OPENCODE_TOKEN", false);
    let opencode = ok(&ctl.run(
        &["task", "start", &opencode_task, "--provider", "opencode"],
        &[("FORGE_SESSION_ID", controller.as_str())],
    ));
    let opencode_capture = await_ready(&ctl, &harness, &opencode);
    assert!(
        opencode_capture.contains("PROVIDER=opencode\n"),
        "{opencode_capture}"
    );
    assert!(
        opencode_capture.contains("--prompt") && opencode_capture.contains("OPENCODE_TOKEN"),
        "opencode did not take the prompt as --prompt: {opencode_capture}"
    );
    assert!(!opencode_capture.contains("--agent"));
    notes.line("opencode read-only refused; ordinary launch uses --prompt");

    let cursor_task = add_task_in(&ctl, &run_id, "cursor reads", "CURSOR_TOKEN", true);
    let cursor = ok(&ctl.run(
        &["task", "start", &cursor_task, "--provider", "cursor"],
        &[("FORGE_SESSION_ID", controller.as_str())],
    ));
    let cursor_capture = await_ready(&ctl, &harness, &cursor);
    assert!(
        cursor_capture.contains("PROVIDER=cursor\n"),
        "{cursor_capture}"
    );
    assert!(cursor_capture.contains("BIN=agent\n"), "{cursor_capture}");
    assert!(
        cursor_capture.contains("--mode") && cursor_capture.contains("ask"),
        "read-only cursor was not put in ask mode: {cursor_capture}"
    );
    assert!(cursor_capture.contains("CURSOR_TOKEN"), "{cursor_capture}");
    assert_eq!(field(&cursor, "workspace_id"), integration);
    notes.line("reviewer provider=cursor bin=agent args=--mode ask placement=integration");
}

fn json_shape(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, child) in map {
                out.insert(key.clone(), json_shape(child));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(json_shape).collect()),
        Value::String(_) => json!("string"),
        Value::Number(_) => json!("number"),
        Value::Bool(_) => json!("bool"),
        Value::Null => Value::Null,
    }
}

#[test]
fn pr_draft_hands_the_text_to_every_client() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    let workspace_id = add_project(&client, &repo);
    let Response::SessionCreated { session_id, .. } = client
        .request(Request::CreateShellSession {
            workspace_id,
            parent: None,
            role: domain::SessionRole::Generic,
            title: None,
        })
        .expect("CreateShellSession")
    else {
        panic!("expected SessionCreated");
    };
    let ctl = Ctl::new(&running.socket);
    let body = harness.tmp.path().join("body.md");
    fs::write(&body, "## Why\n\nBecause.\n").unwrap();
    let args = [
        "pr",
        "draft",
        "--title",
        "Ship it",
        "--branch",
        "ship-it",
        "--commit",
        "Ship it",
        "--commit-body",
        "All of it.",
        "--body-file",
        body.to_str().unwrap(),
    ];

    let anonymous = err(&ctl.run(&args, &[]), 2);
    assert_eq!(anonymous["error"]["code"], "usage");

    let events = client.events();
    let session = session_id.to_string();
    ok(&ctl.run(&args, &[("FORGE_SESSION_ID", session.as_str())]));
    let deadline = Instant::now() + Duration::from_secs(10);
    let draft = loop {
        assert!(Instant::now() < deadline, "no PullRequestDraftReady");
        if let Ok(DaemonEvent::PullRequestDraftReady {
            workspace_id: from,
            draft,
            ..
        }) = events.recv_timeout(Duration::from_millis(200))
        {
            assert_eq!(from, workspace_id);
            break draft;
        }
    };
    assert_eq!(draft.title, "Ship it");
    assert_eq!(draft.body, "## Why\n\nBecause.");
    assert_eq!(draft.branch, "ship-it");
    assert_eq!(draft.commit_message, "Ship it\n\nAll of it.");
}

#[test]
fn shells_run_one_line_at_their_prompt_and_report_their_exit() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let project = repo.to_string_lossy().into_owned();
    let shell = ok(&ctl.run(
        &[
            "session",
            "shell",
            "--project",
            &project,
            "--name",
            "build",
            "--role",
            "tester",
        ],
        &[],
    ));
    assert_eq!(shell["kind"], "shell");
    let id = field(&shell, "session_id");
    assert_eq!(
        ok(&ctl.run(&["session", "show", "repo/build"], &[]))["id"],
        id
    );
    let listed = ok(&ctl.run(
        &[
            "session",
            "list",
            "--project",
            "REPO",
            "--kind",
            "shell",
            "--active",
        ],
        &[],
    ));
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert!(
        ok(&ctl.run(&["session", "list", "--kind", "agent"], &[]))["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let refused = err(
        &ctl.run(
            &["session", "wait", &id, "--for", "idle", "--timeout", "1s"],
            &[],
        ),
        5,
    );
    assert_eq!(refused["error"]["next"][0][5], "exit");
    err(
        &ctl.run(&["session", "exec", &id, "--text", "echo a\necho b"], &[]),
        1,
    );
    err(
        &ctl.run(
            &[
                "session",
                "wait",
                &id,
                "--for",
                "exit",
                "--timeout",
                "nonsense",
            ],
            &[],
        ),
        2,
    );

    // The shell may still be starting; a refusal only means it is not at its prompt yet.
    poll("shell prompt", || {
        let ran = ctl.run(
            &["session", "exec", &id, "--text", "echo exec-$((40 + 2))"],
            &[],
        );
        (ran.code == 0).then_some(())
    });
    wait_text(&ctl, &id, "exec-42");

    ok(&ctl.run(
        &[
            "session",
            "exec",
            &id,
            "--text",
            "/bin/sh -c 'echo job-$((5 * 5)); /bin/sleep 30'",
        ],
        &[],
    ));
    // The echo of the typed line holds the expression, never its value.
    wait_text(&ctl, &id, "job-25");
    let busy = err(
        &ctl.run(&["session", "exec", &id, "--text", "echo never-typed"], &[]),
        5,
    );
    assert!(
        busy["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("foreground job")),
        "{busy}"
    );
    ok(&ctl.run(
        &["session", "signal", &id, "--signal", "int", "--foreground"],
        &[],
    ));
    poll("prompt after interrupt", || {
        let ran = ctl.run(
            &["session", "exec", &id, "--text", "echo after-$((1 + 1))"],
            &[],
        );
        (ran.code == 0).then_some(())
    });
    let text = wait_text(&ctl, &id, "after-2");
    assert!(!text.contains("never-typed"), "{text}");

    ok(&ctl.run(&["session", "exec", &id, "--text", "exit 3"], &[]));
    let ended = ok(&ctl.run(
        &["session", "wait", &id, "--for", "exit", "--timeout", "30s"],
        &[],
    ));
    assert_eq!(ended["state"]["Exited"]["code"], 3, "{ended}");
    let listed = ok(&ctl.run(&["session", "list", "--kind", "shell"], &[]));
    assert_eq!(listed["sessions"][0]["exit_code"], 3);
    assert_eq!(listed["sessions"][0]["active"], false);
    err(
        &ctl.run(&["session", "exec", &id, "--text", "true"], &[]),
        5,
    );

    ok(&ctl.run(&["session", "restart", &id], &[]));
    poll("restarted shell", || {
        let ran = ctl.run(&["session", "exec", &id, "--text", "echo restarted"], &[]);
        (ran.code == 0).then_some(())
    });
    ok(&ctl.run(&["session", "kill", &id], &[]));
    ok(&ctl.run(
        &["session", "wait", &id, "--for", "exit", "--timeout", "30s"],
        &[],
    ));
    ok(&ctl.run(&["session", "close", &id], &[]));
    err(&ctl.run(&["session", "show", &id], &[]), 4);
}

#[test]
fn spawn_names_the_worktree_it_created_when_the_launch_is_refused() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let refused = err(
        &ctl.run(
            &[
                "session",
                "spawn",
                "--project",
                &repo.to_string_lossy(),
                "--provider",
                "claude",
                "--worktree",
                "orphan-check",
                "--parent",
                "00000000-0000-7000-8000-000000000000",
            ],
            &[],
        ),
        4,
    );
    // The parent is resolved before anything is created, so no worktree exists yet.
    assert!(refused["error"]["details"]["worktree_created"].is_null());
    let workspaces = ok(&ctl.run(&["workspace", "list", "--project", "repo"], &[]));
    assert_eq!(workspaces["workspaces"].as_array().unwrap().len(), 1);

    let other = harness.tmp.path().join("other");
    fs::create_dir(&other).unwrap();
    client
        .request(Request::AddProject {
            path: other.clone(),
        })
        .unwrap();
    let foreign = ok(&ctl.run(
        &[
            "session",
            "shell",
            "--project",
            "other",
            "--name",
            "foreign-parent",
        ],
        &[],
    ));
    // The daemon refuses a cross-project parent only after the worktree exists.
    let refused = err(
        &ctl.run(
            &[
                "session",
                "spawn",
                "--project",
                "repo",
                "--provider",
                "claude",
                "--worktree",
                "orphan-check",
                "--parent",
                &field(&foreign, "session_id"),
            ],
            &[],
        ),
        1,
    );
    assert_eq!(refused["error"]["code"], "invalid_request", "{refused}");
    let created = &refused["error"]["details"]["worktree_created"];
    assert_eq!(created["branch"], "orphan-check", "{refused}");
    let workspace = created["id"].as_str().unwrap().to_owned();
    assert_eq!(
        refused["error"]["next"][0],
        json!(["forgectl", "workspace", "remove", workspace])
    );
    ok(&ctl.run(&["workspace", "remove", &workspace, "--force"], &[]));
}

fn launch_args(harness: &Harness, session: &str) -> String {
    let path = harness.capture.join(format!("session-{session}"));
    poll("agent launch capture", || {
        fs::read_to_string(&path)
            .ok()
            // A multi-line prompt spans several lines; the fake agent renames the file into place.
            .and_then(|text| text.split_once("ARGS=").map(|(_, args)| args.to_owned()))
    })
}

/// The three hand-offs a planning session asks for in plain words.
#[test]
fn a_planning_session_hands_its_plan_to_other_agents() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let planner = ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--project",
            "repo",
            "--provider",
            "claude",
            "--name",
            "planner",
        ],
        &[],
    ));
    let planner_id = field(&planner, "session_id");
    let me = [("FORGE_SESSION_ID", planner_id.as_str())];
    let plan = harness.tmp.path().join("plan.md");
    fs::write(&plan, "Implement plan X: add the cache.").unwrap();

    // "Send this plan to Claude with effort medium to implement it, then validate it."
    let worker = ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--provider",
            "claude",
            "--effort",
            "medium",
            "--name",
            "implementer",
            "--prompt-file",
            &plan.to_string_lossy(),
        ],
        &me,
    ));
    assert_eq!(worker["project"]["name"], "repo");
    assert_eq!(worker["workspace"]["id"], planner["workspace"]["id"]);
    assert_eq!(worker["spawned_by"], planner_id);
    let worker_id = field(&worker, "session_id");
    let args = launch_args(&harness, &worker_id);
    assert!(args.contains("--effort medium"), "{args}");
    assert!(args.contains("Implement plan X"), "{args}");
    let waiter_socket = running.socket.clone();
    let waiter_id = worker_id.clone();
    let waiter = std::thread::spawn(move || {
        Ctl::new(&waiter_socket).run(
            &[
                "session",
                "wait",
                &waiter_id,
                "--for",
                "idle,waiting,exit",
                "--timeout",
                "20s",
            ],
            &[],
        )
    });
    // A question is a turn boundary too: the planner must not sit out the timeout.
    hook_state(&ctl, &worker_id, "waiting");
    assert_eq!(ok(&waiter.join().unwrap())["matched"], "waiting");
    hook_state(&ctl, &worker_id, "idle");
    let done = ok(&ctl.run(
        &["session", "wait", &worker_id, "--for", "idle,waiting,exit"],
        &[],
    ));
    assert_eq!(done["matched"], "idle");
    ok(&ctl.run(&["session", "changes", &worker_id], &[]));

    // "Create an OpenCode session and have it implement plan X."
    let opencode = ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--provider",
            "opencode",
            "--name",
            "oc",
            "--prompt-file",
            &plan.to_string_lossy(),
        ],
        &me,
    ));
    assert_eq!(opencode["provider"], "opencode");
    let args = launch_args(&harness, &field(&opencode, "session_id"));
    assert!(args.contains("--prompt Implement plan X"), "{args}");

    // "Create a new session of this agent and send it what we have discussed."
    let context = harness.tmp.path().join("context.md");
    let discussed = format!("We agreed on SQLite. {}", "Detail. ".repeat(1500));
    assert!(discussed.len() > 8 * 1024);
    fs::write(&context, &discussed).unwrap();
    let same = ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--name",
            "continuation",
            "--prompt",
            "Continue from here.",
            "--context-file",
            &context.to_string_lossy(),
        ],
        &me,
    ));
    assert_eq!(same["provider"], "claude");
    assert_eq!(same["project"]["name"], "repo");
    let args = launch_args(&harness, &field(&same, "session_id"));
    assert!(
        args.contains("Continue from here.\n\nContext handed over from Forge session \"planner\""),
        "{args}"
    );
    assert!(args.contains("We agreed on SQLite."), "{args}");

    fs::write(&context, "x".repeat(64 * 1024 + 1)).unwrap();
    err(
        &ctl.run(
            &[
                "session",
                "spawn",
                "--context-file",
                &context.to_string_lossy(),
            ],
            &me,
        ),
        2,
    );
    err(
        &ctl.run(&["session", "spawn", "--provider", "claude"], &[]),
        2,
    );
}

/// A spec arrives as a file, as text or as a Claude artifact link; a drafter starts the run and a
/// person passes its gates from the CLI.
#[test]
fn spec_runs_start_with_a_drafter_and_pass_gates_from_the_cli() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let spec = harness.tmp.path().join("cache spec.md");
    fs::write(&spec, "# Cache\nAdd a cache to the loader.").unwrap();

    let run = ok(&ctl.run(
        &[
            "spec",
            "run",
            &spec.to_string_lossy(),
            "--project",
            "repo",
            "--name",
            "cache",
        ],
        &[],
    ));
    assert_eq!(run["spec"]["kind"], "file");
    assert_eq!(run["coder"]["provider"], "claude");
    assert_eq!(run["coder"]["effort"], "medium");
    assert_eq!(run["placement"]["kind"], "worktree");
    assert!(run["placement"]["branch"]
        .as_str()
        .unwrap()
        .starts_with("spec/cache-"));
    let id = run["spec_run"].as_str().unwrap().to_owned();
    let drafter = run["drafter"].as_str().unwrap().to_owned();
    let shown = ok(&ctl.run(&["session", "show", &drafter], &[]));
    assert_eq!(shown["title"]["user"], "cache drafter");
    let args = launch_args(&harness, &drafter);
    assert!(args.contains("--effort high"), "{args}");
    assert!(
        args.contains(&format!("You are the drafter of spec run {id}")),
        "{args}"
    );
    let canonical = fs::canonicalize(&spec).unwrap();
    assert!(
        args.contains(&format!("a copy of {}", canonical.display())),
        "{args}"
    );

    let mixed = ok(&ctl.run(
        &[
            "spec",
            "run",
            "Add a cache to the loader.\nKeep the public API.",
            "--project",
            "repo",
            "--preset",
            "mix",
            "--coder",
            "opencode",
            "--worktree",
            "spec/cache",
            "--delivery",
            "draft-pr",
        ],
        &[],
    ));
    assert_eq!(mixed["spec"]["kind"], "inline");
    assert_eq!(mixed["coder"]["provider"], "opencode");
    assert_eq!(mixed["placement"]["branch"], "spec/cache");
    assert_eq!(mixed["delivery"], "draft_pr");

    // Cursor's effort rides on a model, so mix with an effort alone is refused before any launch.
    let before = ok(&ctl.run(&["session", "list"], &[]))["sessions"]
        .as_array()
        .unwrap()
        .len();
    let refused = err(
        &ctl.run(
            &[
                "spec",
                "run",
                &spec.to_string_lossy(),
                "--project",
                "repo",
                "--preset",
                "mix",
                "--coder-effort",
                "high",
            ],
            &[],
        ),
        1,
    );
    assert_eq!(refused["error"]["details"]["role"], "coder");
    err(
        &ctl.run(
            &["spec", "run", "missing/spec.md", "--project", "repo"],
            &[],
        ),
        4,
    );
    let after = ok(&ctl.run(&["session", "list"], &[]))["sessions"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(before, after);

    // The drafter hands its spec over; only a person passes the gate.
    let written = harness.tmp.path().join("resolved.md");
    fs::write(
        &written,
        "# Cache\n\n## Acceptance criteria\n- AC-1: WHEN loaded twice THE SYSTEM SHALL read once\n  - Automatic validation: `true` → exit 0\n\n\
```json\n{\"schema\": \"forge.spec/v1\", \"kind\": \"change\", \"readiness\": {\"scope\": \"clear\", \"data\": \"clear\", \
\"user_flow\": \"clear\", \"performance_security\": \"clear\", \"integrations\": \"clear\", \"edge_cases\": \"clear\", \
\"terminology\": \"clear\", \"done_signal\": \"clear\"}, \"risks\": [{\"hypothesis\": \"RaceCondition\"}]}\n```\n",
    )
    .unwrap();
    let as_drafter = [("FORGE_SESSION_ID", drafter.as_str())];
    let saved = ok(&ctl.run(
        &[
            "spec",
            "save",
            "--kind",
            "spec",
            "--file",
            &written.to_string_lossy(),
        ],
        &as_drafter,
    ));
    assert_eq!(
        saved["warnings"],
        json!(["risk RaceCondition is neither covered by a criterion nor declared out of scope"]),
        "{saved}"
    );
    let waiting = ok(&ctl.run(&["spec", "status", "--attention"], &[]));
    let listed = waiting["spec_runs"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|r| r["id"] == id.as_str() && r["stage"] == "spec_gate"),
        "{waiting}"
    );
    err(
        &ctl.run(&["spec", "gate", &id, "--approve"], &as_drafter),
        5,
    );
    err(&ctl.run(&["spec", "gate", &id, "--changes", " "], &[]), 1);
    let no_review = err(
        &ctl.run(
            &[
                "spec",
                "gate",
                &id,
                "--approve",
                "--next",
                "another-round",
                "--from-review",
            ],
            &[],
        ),
        5,
    );
    assert!(
        no_review["error"]["message"]
            .as_str()
            .unwrap()
            .contains("has no Forge Review"),
        "{no_review}"
    );
    ok(&ctl.run(&["spec", "gate", &id, "--approve"], &[]));
    let shown = ok(&ctl.run(&["spec", "show", &id], &[]));
    assert_eq!(shown["run"]["stage"], "planning");
    assert!(shown["spec"].as_str().unwrap().contains("AC-1"));

    let brief = ok(&ctl.run(
        &[
            "spec",
            "brief",
            "https://claude.ai/public/artifacts/abc",
            "--preset",
            "mix",
            "--coder",
            "opencode",
        ],
        &[("FORGE_SESSION_ID", drafter.as_str())],
    ));
    assert_eq!(brief["spec"]["kind"], "claude_artifact");
    let text = brief["brief"].as_str().unwrap();
    assert!(text.contains("read_artifact"), "{text}");
    assert!(text.contains("AskUserQuestion"), "{text}");
    assert!(
        text.contains("--provider opencode --role executor --parent self"),
        "{text}"
    );

    let account = |name: &str| {
        let profile = domain::AgentProfile {
            id: domain::AgentProfileId::new(),
            provider_id: domain::AgentProviderId::new("claude"),
            name: name.into(),
            executable: None,
            config_dir: None,
            args: vec![],
            created_at: domain::Timestamp::now(),
        };
        client
            .request(Request::SaveAgentProfile {
                profile: profile.clone(),
            })
            .unwrap();
        profile.id.to_string()
    };
    let (work, personal) = (account("Work"), account("Personal"));
    let accounts = ok(&ctl.run(
        &[
            "spec",
            "run",
            &spec.to_string_lossy(),
            "--project",
            "repo",
            "--coder-profile",
            "work",
            "--planner-profile",
            &personal,
        ],
        &[],
    ));
    assert_eq!(accounts["coder"]["profile"], work.as_str());
    let drafter = accounts["drafter"].as_str().unwrap().to_owned();
    let shown = ok(&ctl.run(&["session", "show", &drafter], &[]));
    assert_eq!(shown["agent_profile_id"], personal.as_str());
    err(
        &ctl.run(
            &[
                "spec",
                "run",
                &spec.to_string_lossy(),
                "--project",
                "repo",
                "--coder-profile",
                "nobody",
            ],
            &[],
        ),
        4,
    );
}

#[test]
fn a_child_reports_to_its_parent_and_watch_follows_it_until_it_ends() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot();
    let client = connect(&running.socket);
    add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let planner = field(
        &ok(&ctl.run(
            &[
                "session",
                "spawn",
                "--project",
                "repo",
                "--provider",
                "claude",
                "--name",
                "planner",
            ],
            &[],
        )),
        "session_id",
    );
    let coder = field(
        &ok(&ctl.run(
            &[
                "session",
                "spawn",
                "--provider",
                "claude",
                "--name",
                "coder",
                "--parent",
                "self",
            ],
            &[("FORGE_SESSION_ID", planner.as_str())],
        )),
        "session_id",
    );
    assert_eq!(
        ok(&ctl.run(
            &["session", "show", "self"],
            &[("FORGE_SESSION_ID", coder.as_str())]
        ))["id"],
        coder
    );
    err(
        &ctl.run(
            &["session", "show", "parent"],
            &[("FORGE_SESSION_ID", planner.as_str())],
        ),
        4,
    );

    let watch = Command::new(&ctl.bin)
        .args(["--json", "--socket"])
        .arg(&running.socket)
        .args(["session", "watch", &coder, "--timeout", "30s"])
        .env_remove("FORGE_SESSION_ID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The planner is busy, so the report waits in its one slot until it is idle.
    hook_state(&ctl, &planner, "working");
    let queued = ok(&ctl.run(
        &[
            "session",
            "send",
            "parent",
            "--queue",
            "--text",
            "coder-report-done",
        ],
        &[("FORGE_SESSION_ID", coder.as_str())],
    ));
    assert_eq!(queued["queued"], true);
    hook_state(&ctl, &planner, "idle");
    wait_text(&ctl, &planner, "coder-report-done");

    hook_state(&ctl, &coder, "working");
    hook_state(&ctl, &coder, "idle");
    ok(&ctl.run(&["session", "kill", &coder], &[]));
    let output = watch.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0]["event"], "snapshot");
    assert!(lines
        .iter()
        .any(|l| l["event"] == "updated" && l["activity"] == "idle"));
    assert_eq!(lines.last().unwrap()["ended"], true);
}

/// This harness' login shell sets no `CLAUDE_CONFIG_DIR`, so the process-wide
/// one set here is what reaches the reviewer's launch environment, and so the
/// daemon's transcript lookup. The review tests share the store; Forge's
/// per-run session ids keep the files apart.
/// The single v1 reviewer these review tests were written against.
fn single_reviewer(config: &mut daemon::config::Config) {
    config.review.reviewers = 1;
}

fn review_store() -> &'static Path {
    static STORE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    STORE.get_or_init(|| {
        let dir = tempfile::tempdir_in("/tmp").expect("store").keep();
        std::env::set_var("CLAUDE_CONFIG_DIR", &dir);
        dir
    })
}

/// Replace the harness' fake `claude` with a reviewer that writes `answer` as
/// its last assistant message, then exits (`block = false`) or waits.
fn install_reviewer(harness: &Harness, answer: &str, block: bool) {
    review_store();
    let record = json!({
        "type": "assistant",
        "message": {"role": "assistant", "content": [{"type": "text", "text": answer}]},
    });
    let answer_file = harness.tmp.path().join("answer.jsonl");
    fs::write(&answer_file, format!("{record}\n")).unwrap();
    write_executable(
        &harness.tmp.path().join("bin"),
        "claude",
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --version ]; then echo 'claude 0.0.0-test'; exit 0; fi\n\
             id=''\nprev=''\n\
             for a in \"$@\"; do [ \"$prev\" = --session-id ] && id=$a; prev=$a; done\n\
             printf '%s\\n' \"$*\" > {args}\n\
             slug=$(printf '%s' \"$FORGE_WORKSPACE\" | /usr/bin/tr -c 'A-Za-z0-9' '-')\n\
             dir=\"$CLAUDE_CONFIG_DIR/projects/$slug\"\n\
             /bin/mkdir -p \"$dir\"\n\
             /bin/cat {answer} > \"$dir/$id.jsonl\"\n\
             {tail}\n",
            answer = sh_quote(&answer_file.to_string_lossy()),
            args = sh_quote(&harness.tmp.path().join("args").to_string_lossy()),
            tail = if block { "exec /bin/cat" } else { "exit 0" },
        ),
    );
}

fn review_answer(path: &str, line: u32, evidence: &str) -> String {
    json!({
        "schema": "forge.review/v1",
        "summary": "Reviewed.",
        "findings": [{
            "path": path, "line": line, "end_line": null, "side": "new",
            "severity": "P1", "category": "logic", "rule_id": null,
            "confidence": 0.9, "title": "Wrong operator", "body": "It adds.",
            "evidence": evidence, "suggestion": null,
        }],
    })
    .to_string()
}

#[test]
fn review_start_waits_then_show_and_status_read_it_back() {
    let harness = Harness::new();
    review_store();
    install_reviewer(&harness, &review_answer("file.txt", 1, "broken"), false);
    let repo = init_repo(harness.tmp.path());
    fs::write(repo.join("file.txt"), "broken\n").unwrap();
    let running = harness.boot_with(single_reviewer);
    let client = connect(&running.socket);
    let workspace_id = add_project(&client, &repo);
    let ctl = Ctl::new(&running.socket);
    let workspace = workspace_id.to_string();

    let anonymous = err(&ctl.run(&["review", "start"], &[]), 2);
    assert_eq!(anonymous["error"]["code"], "usage");

    let done = ok(&ctl.run(
        &["review", "start", "--workspace", &workspace, "--wait"],
        &[],
    ));
    assert_eq!(done["run"]["status"], "Completed", "{done}");
    assert_eq!(done["run"]["verdict"], "Review");
    assert_eq!(done["findings"][0]["line"], 1);
    let id = done["run"]["id"].as_str().unwrap().to_owned();

    let shown = ok(&ctl.run(&["review", "show", &id], &[]));
    assert_eq!(shown["run"]["id"], id.as_str());
    assert_eq!(shown["findings"].as_array().unwrap().len(), 1);

    let repo_path = repo.to_string_lossy().into_owned();
    let status = ok(&ctl.run(
        &["review", "status"],
        &[("FORGE_WORKSPACE", repo_path.as_str())],
    ));
    assert_eq!(status["reviews"][0]["id"], id.as_str());
}

#[test]
fn review_cancel_stops_a_running_review() {
    let harness = Harness::new();
    review_store();
    install_reviewer(&harness, "", true);
    let repo = init_repo(harness.tmp.path());
    fs::write(repo.join("file.txt"), "changed\n").unwrap();
    let running = harness.boot_with(single_reviewer);
    let client = connect(&running.socket);
    let workspace = add_project(&client, &repo).to_string();
    let ctl = Ctl::new(&running.socket);

    let started = ok(&ctl.run(&["review", "start", "--workspace", &workspace], &[]));
    let id = started["review_id"].as_str().unwrap().to_owned();
    ok(&ctl.run(&["review", "cancel", &id], &[]));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let shown = ok(&ctl.run(&["review", "show", &id], &[]));
        if shown["run"]["status"] == "Cancelled" {
            break;
        }
        assert!(Instant::now() < deadline, "never cancelled: {shown}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let missing = err(
        &ctl.run(
            &["review", "cancel", &domain::ReviewId::new().to_string()],
            &[],
        ),
        4,
    );
    assert_eq!(missing["error"]["code"], "not_found");
}

#[test]
fn review_bench_reports_a_hit_for_a_reintroduced_bug() {
    let harness = Harness::new();
    review_store();
    install_reviewer(&harness, &review_answer("calc.rs", 2, "a - b"), false);
    let repo = init_repo(harness.tmp.path());
    fs::write(
        repo.join("calc.rs"),
        "fn sub(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
    )
    .unwrap();
    git(&repo, &["add", "calc.rs"]);
    git(&repo, &["commit", "-qm", "add sub"]);
    fs::write(
        repo.join("calc.rs"),
        "fn sub(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
    )
    .unwrap();
    git(&repo, &["commit", "-qam", "Fix sub"]);
    let fix = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let fix = String::from_utf8_lossy(&fix.stdout).trim().to_owned();
    let corpus = harness.tmp.path().join("corpus.toml");
    fs::write(
        &corpus,
        format!(
            "repo = {repo:?}\n\n[[case]]\nid = \"sub\"\ncommit = \"{fix}\"\npath = \"calc.rs\"\nline = 2\nnote = \"subtraction\"\n",
            repo = repo.to_string_lossy()
        ),
    )
    .unwrap();
    let running = harness.boot_with(single_reviewer);
    let ctl = Ctl::new(&running.socket);
    let out = harness.tmp.path().join("bench-out");

    let result = ok(&ctl.run(
        &[
            "review",
            "bench",
            &corpus.to_string_lossy(),
            "--out",
            &out.to_string_lossy(),
        ],
        &[],
    ));
    assert_eq!(result["hits"], 1, "{result}");
    assert_eq!(result["total"], 1);
    let report: Value =
        serde_json::from_str(&fs::read_to_string(out.join("report.json")).unwrap()).unwrap();
    assert_eq!(report["cases"][0]["hit"], true, "{report}");
    assert!(fs::read_to_string(out.join("report.md"))
        .unwrap()
        .contains("1/1"));
    let worktrees = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["worktree", "list"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&worktrees.stdout).lines().count(),
        1
    );
}

#[test]
fn review_bench_refuses_a_corpus_over_its_cap_without_reading_it() {
    let harness = Harness::new();
    let corpus = harness.tmp.path().join("corpus.toml");
    fs::File::create(&corpus)
        .unwrap()
        .set_len(64 << 20)
        .unwrap();
    let running = harness.boot_with(single_reviewer);
    let ctl = Ctl::new(&running.socket);

    let refused = err(
        &ctl.run(&["review", "bench", &corpus.to_string_lossy()], &[]),
        2,
    );
    assert_eq!(refused["error"]["code"], "usage", "{refused}");
}

/// Every committed bench case still prepares: its commit exists and its fix
/// reverse-applies. Run by hand before a real bench run.
#[test]
#[ignore = "walks this repository's history"]
fn review_corpus_cases_prepare() {
    #[derive(serde::Deserialize)]
    struct Corpus {
        case: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        id: String,
        commit: String,
        path: String,
        line: u32,
    }
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("bench/review-corpus.toml");
    let parsed: Corpus = toml::from_str(&fs::read_to_string(&corpus).unwrap()).unwrap();
    assert_eq!(parsed.case.len(), 7);
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let scratch = tempfile::tempdir().unwrap();
    for case in &parsed.case {
        let worktree = scratch.path().join(&case.id);
        let wt = worktree.to_string_lossy().into_owned();
        git(&repo, &["worktree", "add", "--detach", &wt, &case.commit]);
        let fix = Command::new("git")
            .arg("-C")
            .arg(&worktree)
            .args([
                "diff",
                &format!("{}^", case.commit),
                &case.commit,
                "--",
                &case.path,
            ])
            .output()
            .unwrap();
        assert!(!fix.stdout.is_empty(), "{}: empty fix", case.id);
        let patch = scratch.path().join(format!("{}.patch", case.id));
        fs::write(&patch, &fix.stdout).unwrap();
        git(&worktree, &["apply", "-R", &patch.to_string_lossy()]);
        let text = fs::read_to_string(worktree.join(&case.path)).unwrap();
        assert!(
            text.lines().count() >= case.line as usize,
            "{}: line {} past the end",
            case.id,
            case.line
        );
        git(&repo, &["worktree", "remove", "--force", &wt]);
    }
}

#[test]
fn review_rules_check_reports_broken_rules_by_file() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let rules = repo.join(".forge/review/rules");
    fs::create_dir_all(&rules).unwrap();
    fs::write(
        rules.join("money.md"),
        "---\nid: money\ntitle: Charges are idempotent\nseverity: P1\ncategory: logic\nscope: [\"src/**\"]\n---\nUse a key.\n",
    )
    .unwrap();
    let running = harness.boot_with(single_reviewer);
    let client = connect(&running.socket);
    let workspace = add_project(&client, &repo).to_string();
    let ctl = Ctl::new(&running.socket);

    let valid = ok(&ctl.run(
        &["review", "rules", "check", "--workspace", &workspace],
        &[],
    ));
    assert_eq!(valid["rules"][0]["id"], "money", "{valid}");
    assert_eq!(valid["errors"].as_array().unwrap().len(), 0);
    assert!(valid["presets"].as_array().unwrap().len() >= 4);

    fs::write(rules.join("broken.md"), "no frontmatter\n").unwrap();
    let broken = err(
        &ctl.run(
            &["review", "rules", "check", "--workspace", &workspace],
            &[],
        ),
        1,
    );
    assert_eq!(broken["error"]["code"], "review_rules_invalid", "{broken}");
    assert!(
        broken["error"]["message"]
            .as_str()
            .unwrap()
            .contains("broken.md"),
        "{broken}"
    );
}

#[test]
fn review_inherits_the_callers_account_and_honors_an_explicit_override() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    fs::write(repo.join("file.txt"), "broken\n").unwrap();
    let running = harness.boot_with(single_reviewer);
    let client = connect(&running.socket);
    let workspace = add_project(&client, &repo).to_string();
    let ctl = Ctl::new(&running.socket);
    for name in ["Work", "Personal"] {
        client
            .request(Request::SaveAgentProfile {
                profile: domain::AgentProfile {
                    id: domain::AgentProfileId::new(),
                    provider_id: domain::AgentProviderId::new("claude"),
                    name: name.into(),
                    executable: Some(harness.tmp.path().join("bin/claude")),
                    config_dir: Some(harness.tmp.path().join(name)),
                    args: vec![],
                    created_at: domain::Timestamp::now(),
                },
            })
            .unwrap();
    }
    let caller = ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--project",
            &repo.to_string_lossy(),
            "--provider",
            "claude",
            "--profile",
            "Work",
        ],
        &[],
    ));
    let id = field(&caller, "session_id");
    wait_text(&ctl, &id, "ready");
    install_reviewer(&harness, &review_answer("file.txt", 1, "broken"), false);
    let review = |args: &[&str]| {
        let mut cmd = vec!["review", "start", "--workspace", &workspace, "--wait"];
        cmd.extend_from_slice(args);
        ctl.run(&cmd, &[("FORGE_SESSION_ID", &id)])
    };
    let projects = |name: &str| harness.tmp.path().join(name).join("projects").is_dir();
    assert_eq!(ok(&review(&[]))["run"]["status"], "Completed");
    assert!(projects("Work") && !projects("Personal"));
    err(
        &review(&["--provider", "opencode", "--profile", "Personal"]),
        4,
    );
    assert_eq!(
        ok(&review(&["--profile", "personal"]))["run"]["status"],
        "Completed"
    );
    assert!(projects("Personal"));
    let account = harness.tmp.path().join("opencode-work");
    let record = json!({"type":"text", "part":{"text":review_answer("file.txt", 1, "broken")}});
    let executable = write_executable(
        &harness.tmp.path().join("bin"),
        "opencode",
        &format!(
            r#"#!/bin/sh
if [ "$1" = --version ]; then echo 'opencode v2.0.20'; exit 0; fi
[ "$OPENCODE_CONFIG_DIR" = "$XDG_DATA_HOME" ] || exit 3
printf '%s\n' "$OPENCODE_CONFIG_DIR" > "$OPENCODE_CONFIG_DIR/used"
printf '%s\n' '{}'
"#,
            record
        ),
    );
    let profile_id = domain::AgentProfileId::new();
    client
        .request(Request::SaveAgentProfile {
            profile: domain::AgentProfile {
                id: profile_id,
                provider_id: domain::AgentProviderId::new("opencode"),
                name: "Work".into(),
                executable: Some(executable),
                config_dir: Some(account.clone()),
                args: vec![],
                created_at: domain::Timestamp::now(),
            },
        })
        .unwrap();
    err(&review(&["--profile", "Work"]), 2);
    let other = ok(&review(&["--profile", &profile_id.to_string()]));
    assert_eq!(other["run"]["provider"], "opencode");
    assert_eq!(other["run"]["status"], "Completed");
    assert!(account.join("used").is_file());
}

#[test]
fn review_start_takes_a_preset_and_launch_options() {
    let harness = Harness::new();
    review_store();
    install_reviewer(&harness, &review_answer("file.txt", 1, "broken"), false);
    let repo = init_repo(harness.tmp.path());
    fs::write(repo.join("file.txt"), "broken\n").unwrap();
    let running = harness.boot_with(single_reviewer);
    let client = connect(&running.socket);
    let workspace = add_project(&client, &repo).to_string();
    let ctl = Ctl::new(&running.socket);

    let done = ok(&ctl.run(
        &[
            "review",
            "start",
            "--workspace",
            &workspace,
            "--preset",
            "security",
            "--instructions",
            "Mira la entrada.",
            "--model",
            "opus",
            "--effort",
            "high",
            "--wait",
        ],
        &[],
    ));
    assert_eq!(done["run"]["status"], "Completed", "{done}");
    assert_eq!(done["run"]["preset"], "security");
    let args = fs::read_to_string(harness.tmp.path().join("args")).unwrap();
    assert!(args.contains("--model opus"), "{args}");
    assert!(args.contains("--effort high"), "{args}");
}

fn mcp_request_id_dedupes_a_retry(ctl: &Ctl, run_id: &str) {
    let mut server = Command::new(&ctl.bin)
        .arg("--socket")
        .arg(&ctl.socket)
        .arg("mcp")
        .env_remove("FORGE_SESSION_ID")
        .env_remove("FORGE_TASK_ID")
        .env_remove("FORGE_ATTEMPT_ID")
        .env("FORGE_RUN_ID", run_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(server.stdout.take().unwrap());
    let mut call = |request: Value| {
        writeln!(stdin, "{request}").unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let listed = call(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(
        names.contains(&"task_add") && !names.contains(&"report"),
        "{names:?}"
    );
    let add = |id: u64, spec: &str| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"task_add",
            "arguments":{"title":"mcp idempotent","spec":spec,"request_id":"mcp-retry-1"}}})
    };
    let once = call(add(2, "once"));
    let again = call(add(3, "a retry body that must not be stored"));
    assert_eq!(once["result"]["isError"], false, "{once}");
    assert_eq!(
        once["result"]["structuredContent"]["result"]["task_id"],
        again["result"]["structuredContent"]["result"]["task_id"],
        "{again}"
    );
    drop(stdin);
    assert!(server.wait().unwrap().success());
    let listed = ok(&ctl.run(&["task", "list", "--run", run_id], &[]));
    let copies = listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|task| task["title"] == "mcp idempotent")
        .count();
    assert_eq!(
        copies, 1,
        "an MCP retry with the same request_id created a second task"
    );
}

#[test]
fn external_runs_of_another_account_are_listed_read_adopted_and_policed() {
    let harness = Harness::new();
    let repo = init_repo(harness.tmp.path());
    let running = harness.boot_with(|cfg| cfg.orchestration.cross_profile = "read".into());
    let client = connect(&running.socket);
    let workspace = add_project(&client, &repo);
    let root = workspace_path(&client, &workspace.to_string());
    let config_dir = harness.tmp.path().join("claude-work");
    client
        .request(Request::SaveAgentProfile {
            profile: domain::AgentProfile {
                id: domain::AgentProfileId::new(),
                provider_id: domain::AgentProviderId::new("claude"),
                name: "Work".into(),
                executable: None,
                config_dir: Some(config_dir.clone()),
                args: vec![],
                created_at: domain::Timestamp::now(),
            },
        })
        .unwrap();
    let run = "4f1c2d3e-0000-4000-8000-00000000c0de";
    let slug: String = root
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let transcripts = config_dir.join("projects").join(slug);
    fs::create_dir_all(&transcripts).unwrap();
    let cwd = root.to_string_lossy();
    fs::write(
        transcripts.join(format!("{run}.jsonl")),
        format!(
            "{}\n{}\n",
            json!({ "type": "user", "cwd": cwd, "sessionId": run,
                "message": { "content": "hello from work" }, "timestamp": "2026-01-01T00:00:00Z" }),
            json!({ "type": "assistant", "cwd": cwd, "sessionId": run,
                "message": { "model": "claude-test", "content": [{ "type": "text", "text": "done at work" }] },
                "timestamp": "2026-01-01T00:00:05Z" }),
        ),
    )
    .unwrap();
    // This test process stands in for the Claude process that still owns the run.
    let registry = config_dir.join("sessions");
    fs::create_dir_all(&registry).unwrap();
    let entry = registry.join(format!("{}.json", std::process::id()));
    fs::write(
        &entry,
        json!({ "pid": std::process::id(), "sessionId": run }).to_string(),
    )
    .unwrap();

    let ctl = Ctl::new(&running.socket);
    let listed = ok(&ctl.run(&["session", "external", "list", "--profile", "work"], &[]));
    let runs = listed["external_sessions"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{listed}");
    assert_eq!(runs[0]["session_id"], run);
    assert_eq!(runs[0]["profile"]["name"], "Work");
    assert_eq!(runs[0]["live"], true);
    assert!(ok(&ctl.run(
        &["session", "external", "list", "--profile", "default"],
        &[]
    ))["external_sessions"]
        .as_array()
        .unwrap()
        .is_empty());
    let read = ok(&ctl.run(&["session", "external", "read", &run[..8]], &[]));
    assert!(
        read["text"].as_str().unwrap().contains("hello from work"),
        "{read}"
    );

    let live = err(&ctl.run(&["session", "adopt", run], &[]), 5);
    assert_eq!(live["error"]["details"]["reason"], "live", "{live}");

    let caller = ok(&ctl.run(
        &[
            "session",
            "spawn",
            "--project",
            &repo.to_string_lossy(),
            "--provider",
            "claude",
            "--name",
            "personal",
        ],
        &[],
    ))["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let as_personal = [("FORGE_SESSION_ID", caller.as_str())];
    let refused = err(
        &ctl.run(&["session", "adopt", run, "--force"], &as_personal),
        6,
    );
    assert_eq!(refused["error"]["code"], "policy", "{refused}");
    ok(&ctl.run(&["session", "external", "read", run], &as_personal));

    fs::remove_file(&entry).unwrap();
    let adopted = ok(&ctl.run(&["session", "adopt", run, "--name", "resumed"], &[]));
    let adopted_id = adopted["session_id"].as_str().unwrap().to_owned();
    assert_eq!(adopted["adopted"]["profile"]["name"], "Work");
    let launched = capture_of(&harness, &format!("session-{adopted_id}"));
    assert!(launched.contains(&format!("--resume {run}")), "{launched}");
    let work = ok(&ctl.run(&["session", "list", "--profile", "work"], &[]));
    let sessions = work["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{work}");
    assert_eq!(sessions[0]["id"], adopted_id.as_str());
    assert_eq!(sessions[0]["profile"]["name"], "Work");

    let send = err(
        &ctl.run(
            &["session", "send", &adopted_id, "--text", "hi", "--queue"],
            &as_personal,
        ),
        6,
    );
    assert_eq!(send["error"]["code"], "policy", "{send}");
    let listed_by_personal = ok(&ctl.run(&["session", "list"], &as_personal));
    assert!(listed_by_personal["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["id"] == adopted_id.as_str()));
}
