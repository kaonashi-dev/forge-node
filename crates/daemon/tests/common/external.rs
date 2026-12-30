//! The conformance mode: under the `conformance` feature a test's daemon is
//! `$FORGE_DAEMON_BIN` in its own process, configured only through what a real
//! launch reads (`FORGE_SOCKET`, `FORGE_HOME`, `HOME` and `$FORGE_HOME/config.toml`).

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;

pub const BIN_ENV: &str = "FORGE_DAEMON_BIN";
pub const NO_SYNTAX_ENV: &str = "FORGE_DAEMON_NO_SYNTAX";

/// A debug binary under a loaded `cargo test` can take seconds to exec.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer than the daemon's own session kill grace plus its accept-loop wind-down.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const LEFTOVER_TIMEOUT: Duration = Duration::from_secs(30);

/// The daemon binary under test, `None` when the tests run their own in process.
///
/// # Panics
///
/// Under the `conformance` feature with `FORGE_DAEMON_BIN` unset: a run that
/// cannot name its binary has proved nothing.
#[must_use]
pub fn binary() -> Option<PathBuf> {
    if !cfg!(feature = "conformance") {
        return None;
    }
    let bin = std::env::var_os(BIN_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .expect("FORGE_DAEMON_BIN names the daemon to test; run scripts/dev daemon conformance");
    Some(bin)
}

/// The daemon under test answers syntax features (definitions, the codebase
/// graph, review diagrams) with a refusal.
#[must_use]
pub fn no_syntax() -> bool {
    cfg!(feature = "conformance")
        && std::env::var_os(NO_SYNTAX_ENV).is_some_and(|value| value == "1")
}

/// The `forge-daemon` a test runs as a CLI: the one under test, else this build's.
#[must_use]
pub fn daemon_exe() -> PathBuf {
    binary().unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_forge-daemon")))
}

/// Directory under a harness root that [`ExternalDaemon::spawn`] puts first on the daemon's own
/// `PATH`, ahead of the test's. An in-process daemon shares the test process's `PATH`.
pub const DAEMON_PATH_DIR: &str = "daemon-path";

/// Skip a test that needs a daemon process of its own, such as one given its own `PATH`.
#[must_use]
pub fn skip_in_process(why: &str) -> bool {
    let skip = binary().is_none();
    if skip {
        eprintln!("conformance-skip[in-process] {}: {why}", test_name());
    }
    skip
}

/// Skip a test that reaches into the daemon core when the daemon is a binary.
#[must_use]
pub fn skip_against_binary(why: &str) -> bool {
    let skip = binary().is_some();
    if skip {
        eprintln!("conformance-skip[internal] {}: {why}", test_name());
    }
    skip
}

/// Skip a test whose syntax feature has no refusal it could assert instead.
#[must_use]
pub fn skip_without_syntax(why: &str) -> bool {
    let skip = no_syntax();
    if skip {
        eprintln!("conformance-skip[syntax] {}: {why}", test_name());
    }
    skip
}

/// Note that a test asserts the syntax refusal rather than the feature.
pub fn note_syntax_refusal() {
    eprintln!("conformance-refusal[syntax] {}", test_name());
}

fn test_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_owned()
}

pub struct Launch<'a> {
    pub socket: &'a Path,
    pub forge_home: &'a Path,
    /// `HOME` for the daemon; `None` inherits the test's.
    pub home: Option<&'a Path>,
    /// Written as `[worktrees] root` when the config leaves it empty.
    pub worktrees_root: &'a Path,
    pub config: &'a daemon::config::Config,
    /// Holds the private copy of the binary and its log.
    pub scratch: &'a Path,
}

pub struct ExternalDaemon {
    child: Mutex<Child>,
    pid: i32,
    log: PathBuf,
    abandoned: Mutex<Option<Vec<i32>>>,
}

impl ExternalDaemon {
    /// Start `bin` and wait until it accepts connections on the socket it bound.
    pub fn spawn(bin: &Path, launch: &Launch<'_>) -> ExternalDaemon {
        write_config(launch);
        let exe = private_link(bin, launch.scratch);
        let log = launch.scratch.join("forge-daemon.log");
        let out = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .expect("open the daemon log");
        let err = out.try_clone().expect("clone the daemon log handle");
        let before = socket_inode(launch.socket);

        let mut command = Command::new(&exe);
        command
            .arg("run")
            .env("FORGE_SOCKET", launch.socket)
            .env("FORGE_HOME", launch.forge_home)
            .env_remove("FORGE_DATA_DIR")
            .env_remove("FORGE_CONFIG_DIR")
            .env_remove(BIN_ENV)
            .env_remove(NO_SYNTAX_ENV)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err);
        if let Some(home) = launch.home {
            command.env("HOME", home);
        }
        let first = launch.scratch.join(DAEMON_PATH_DIR);
        if first.is_dir() {
            let mut path = std::ffi::OsString::from(&first);
            if let Some(rest) = std::env::var_os("PATH") {
                path.push(":");
                path.push(rest);
            }
            command.env("PATH", path);
        }
        let child = command
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {}: {e}", exe.display()));
        let pid = i32::try_from(child.id()).expect("pid fits in i32");
        let daemon = ExternalDaemon {
            child: Mutex::new(child),
            pid,
            log,
            abandoned: Mutex::new(None),
        };
        daemon.await_listening(launch.socket, before);
        daemon
    }

    // A socket that answers but predates this spawn belongs to another daemon,
    // and a second daemon on the same lock exits 0 without binding.
    fn await_listening(&self, socket: &Path, before: Option<(u64, u64)>) {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let fresh = socket_inode(socket).is_some_and(|inode| Some(inode) != before);
            if fresh && UnixStream::connect(socket).is_ok() {
                return;
            }
            if let Some(status) = self.try_status() {
                panic!(
                    "the daemon under test exited ({status}) before listening on {}:\n{}",
                    socket.display(),
                    self.log_text()
                );
            }
            if Instant::now() >= deadline {
                self.kill_group();
                panic!(
                    "the daemon under test was not listening on {} within {READY_TIMEOUT:?}:\n{}",
                    socket.display(),
                    self.log_text()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether the process has exited (and been reaped).
    #[must_use]
    pub fn exited(&self) -> bool {
        self.try_status().is_some()
    }

    /// Send SIGTERM, the signal a person's `forge-daemon stop` sends, and return.
    pub fn terminate(&self) {
        let _ = kill(Pid::from_raw(self.pid), Signal::SIGTERM);
    }

    /// `kill -9` the daemon alone: its PTY children lead their own sessions and
    /// are left running, as a real crash leaves them.
    pub fn crash(&self) {
        let children = child_pids(self.pid);
        let _ = kill(Pid::from_raw(self.pid), Signal::SIGKILL);
        let status = self
            .child
            .lock()
            .expect("daemon child lock")
            .wait()
            .expect("reap the crashed daemon");
        assert!(!status.success(), "SIGKILL must end the daemon: {status}");
        *self.abandoned.lock().expect("abandoned lock") = Some(children);
    }

    /// Whether [`ExternalDaemon::crash`] ran.
    #[must_use]
    pub fn crashed(&self) -> bool {
        self.abandoned.lock().expect("abandoned lock").is_some()
    }

    /// Kill what a crashed daemon left running and block until it is gone.
    pub fn kill_abandoned(&self) {
        let pids = self
            .abandoned
            .lock()
            .expect("abandoned lock")
            .clone()
            .unwrap_or_default();
        for &pid in &pids {
            if pid_alive(pid) {
                let _ = kill(Pid::from_raw(-pid), Signal::SIGKILL);
                let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
            }
        }
        assert!(
            poll(LEFTOVER_TIMEOUT, || pids.iter().all(|&pid| !pid_alive(pid))),
            "the processes the crashed daemon left behind should die: {pids:?}"
        );
    }

    fn try_status(&self) -> Option<std::process::ExitStatus> {
        self.child
            .lock()
            .expect("daemon child lock")
            .try_wait()
            .expect("poll the daemon process")
    }

    fn kill_group(&self) {
        let _ = kill(Pid::from_raw(-self.pid), Signal::SIGKILL);
        let _ = kill(Pid::from_raw(self.pid), Signal::SIGKILL);
        let _ = self.child.lock().expect("daemon child lock").wait();
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for ExternalDaemon {
    fn drop(&mut self) {
        if self.exited() {
            return;
        }
        self.terminate();
        if !poll(STOP_TIMEOUT, || self.exited()) {
            self.kill_group();
        }
    }
}

/// `$FORGE_HOME/config.toml` from `launch.config`, proved to read back equal.
fn write_config(launch: &Launch<'_>) {
    let mut config = launch.config.clone();
    if config.worktrees.root.trim().is_empty() {
        config.worktrees.root = launch.worktrees_root.to_string_lossy().into_owned();
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(launch.forge_home)
        .expect("create the forge home");
    let path = launch.forge_home.join("config.toml");
    let text = toml::to_string(&config).expect("serialize the test config");
    fs::write(&path, &text).expect("write config.toml");
    let read = daemon::config::Config::load(&path).expect("read config.toml back");
    assert_eq!(
        read, config,
        "the test config must survive TOML unchanged:\n{text}"
    );
}

/// The binary under a name of its own, so the daemon finds no `forgectl` or
/// `forge-editor` beside it, as an in-process daemon finds none beside the test.
fn private_link(bin: &Path, scratch: &Path) -> PathBuf {
    let dir = scratch.join("daemon-bin");
    fs::create_dir_all(&dir).expect("create the daemon binary directory");
    let link = dir.join(bin.file_name().expect("the binary has a file name"));
    if !link.exists() {
        fs::hard_link(bin, &link)
            .or_else(|_| fs::copy(bin, &link).map(drop))
            .unwrap_or_else(|e| panic!("place {} at {}: {e}", bin.display(), link.display()));
    }
    link
}

fn socket_inode(socket: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(socket)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

fn child_pids(parent: i32) -> Vec<i32> {
    let Ok(output) = Command::new("pgrep")
        .args(["-P", &parent.to_string()])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn pid_alive(pid: i32) -> bool {
    kill(Pid::from_raw(pid), None).is_ok()
}

fn poll(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
