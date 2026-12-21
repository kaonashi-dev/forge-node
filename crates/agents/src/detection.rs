//! Provider detection.
//!
//! For a descriptor we locate a candidate binary on the resolved PATH, run its
//! version probe under a hard timeout, and verify the output. The probe is
//! spawned with piped stdio and drained on dedicated threads; a
//! [`std::sync::mpsc`] channel with [`recv_timeout`](std::sync::mpsc::Receiver::recv_timeout)
//! bounds the wait so a hung probe can never block the caller.

use std::fs::File;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use domain::{
    AgentDescriptor, DetectionResult, DetectionStatus, ResolvedEnvironment, Timestamp, VersionProbe,
};

/// Per-stream byte cap for version probes.
const MAX_PROBE_OUTPUT: usize = 64 * 1024;

/// Probe candidates in priority order.
///
/// - `override_path`, when present, is used directly and skips the PATH search
///   (step 1); it is still verified by the version probe.
/// - Otherwise every candidate in [`AgentDescriptor::binary_candidates`] is
///   tried in order: a rejected candidate falls through to the next one, an
///   installed or timed-out candidate is terminal.
///
/// `checked_at` is stamped when detection finishes.
#[must_use]
pub fn detect(
    descriptor: &AgentDescriptor,
    env: &ResolvedEnvironment,
    override_path: Option<&Path>,
) -> DetectionResult {
    let status = detect_status(descriptor, env, override_path);
    DetectionResult {
        provider_id: descriptor.id.clone(),
        status,
        checked_at: Timestamp::now(),
    }
}

fn detect_status(
    descriptor: &AgentDescriptor,
    env: &ResolvedEnvironment,
    override_path: Option<&Path>,
) -> DetectionStatus {
    // Step 1: an explicit override skips the PATH search entirely.
    if let Some(over) = override_path {
        return probe_and_verify(descriptor, env, over, over.display().to_string());
    }

    // Steps 2-4: walk candidates in preference order.
    let mut last_rejected: Option<DetectionStatus> = None;
    for candidate in &descriptor.binary_candidates {
        let Some(program) = find_executable(candidate, &env.path_entries) else {
            continue;
        };
        match probe_and_verify(descriptor, env, &program, candidate.clone()) {
            rejected @ DetectionStatus::Rejected { .. } => {
                // Step 4: a rejected candidate falls through to the next one,
                // but we remember it in case none succeed.
                last_rejected = Some(rejected);
            }
            terminal => return terminal, // Installed or ProbeTimeout
        }
    }

    // Step 5: nothing usable. Report the last rejection if we have one (more
    // informative for the picker), otherwise NotFound.
    last_rejected.unwrap_or(DetectionStatus::NotFound)
}

/// Run the version probe for one program and turn its outcome into a status.
fn probe_and_verify(
    descriptor: &AgentDescriptor,
    env: &ResolvedEnvironment,
    program: &Path,
    candidate: String,
) -> DetectionStatus {
    match run_probe(program, &descriptor.version_probe, env) {
        ProbeOutcome::TimedOut => DetectionStatus::ProbeTimeout,
        ProbeOutcome::Failed(err) => DetectionStatus::Rejected {
            candidate,
            reason: format!("failed to run version probe: {err}"),
        },
        ProbeOutcome::Completed { stdout, stderr } => {
            let combined = combine_output(&stdout, &stderr);

            // Step 4: enforce the expected marker, case-insensitively.
            if let Some(expect) = descriptor.version_probe.expect_substring.as_deref() {
                let expect = expect.to_lowercase();
                let output_matches = combined.to_lowercase().contains(&expect);
                let unambiguous_name = program
                    .file_name()
                    .map(|name| name.to_string_lossy().to_lowercase().contains(&expect))
                    .unwrap_or(false);
                if !output_matches && !unambiguous_name {
                    return DetectionStatus::Rejected {
                        candidate,
                        reason: format!(
                            "version output did not contain the expected marker `{expect}`"
                        ),
                    };
                }
            }

            // Step 5: version = first non-empty line of the probe output.
            let version = combined
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned);
            DetectionStatus::Installed {
                executable: program.to_path_buf(),
                version,
            }
        }
    }
}

/// The result of running a version probe.
enum ProbeOutcome {
    Completed { stdout: Vec<u8>, stderr: Vec<u8> },
    TimedOut,
    Failed(std::io::Error),
}

/// Run a descriptor's version probe.
fn run_probe(program: &Path, probe: &VersionProbe, env: &ResolvedEnvironment) -> ProbeOutcome {
    run_args(program, &probe.args, u64::from(probe.timeout_ms), env)
}

/// Run `program` with `args` under the resolved login environment, capped by
/// `timeout_ms`, and return its captured stdout.
///
/// `None` covers every failure — spawn, timeout, non-zero exit — because the
/// only other caller, [`crate::usage`], treats them all the same way: no
/// reading rather than a wrong one.
pub fn run_to_completion(
    program: &Path,
    args: &[String],
    timeout_ms: u64,
    env: &ResolvedEnvironment,
) -> Option<Vec<u8>> {
    match run_args(program, args, timeout_ms, env) {
        ProbeOutcome::Completed { stdout, .. } => Some(stdout),
        ProbeOutcome::TimedOut | ProbeOutcome::Failed(_) => None,
    }
}

/// Spawn `program` with `args`, capturing stdout+stderr, and wait at most
/// `timeout_ms`. On timeout the child is killed and reaped.
fn run_args(
    program: &Path,
    args: &[String],
    timeout_ms: u64,
    env: &ResolvedEnvironment,
) -> ProbeOutcome {
    let run = BoundedRun {
        program,
        args,
        env,
        cwd: None,
        input: None,
        timeout: Duration::from_millis(timeout_ms),
        cap: MAX_PROBE_OUTPUT,
    };
    match run_bounded(run) {
        RunOutcome::Exited {
            status,
            stdout,
            stderr,
        } if status.success() => ProbeOutcome::Completed { stdout, stderr },
        RunOutcome::Exited { status, .. } => ProbeOutcome::Failed(std::io::Error::other(format!(
            "version probe exited with {status}"
        ))),
        RunOutcome::TimedOut => ProbeOutcome::TimedOut,
        RunOutcome::Failed(error) => ProbeOutcome::Failed(error),
    }
}

/// One run of a program under the resolved login environment.
pub(crate) struct BoundedRun<'a> {
    pub program: &'a Path,
    pub args: &'a [String],
    pub env: &'a ResolvedEnvironment,
    pub cwd: Option<&'a Path>,
    /// Written to stdin and then closed; `None` gives the child no stdin.
    pub input: Option<Vec<u8>>,
    pub timeout: Duration,
    /// Per-stream byte cap; what passes it is dropped, not buffered.
    pub cap: usize,
}

pub(crate) enum RunOutcome {
    Exited {
        status: std::process::ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    Failed(std::io::Error),
}

/// Run a program to completion or its deadline, then kill its whole group.
///
/// stdout and stderr are drained on separate threads so a program that fills
/// one pipe while we block on the other cannot deadlock, and stdin is written
/// on its own thread for the same reason. The child stays in this thread
/// throughout so it can be killed on timeout; a notifier thread reports
/// completion through an mpsc channel and `recv_timeout` bounds the wait.
pub(crate) fn run_bounded(run: BoundedRun<'_>) -> RunOutcome {
    run_cancellable(run, None)
}

pub(crate) fn run_cancellable(
    run: BoundedRun<'_>,
    cancelled: Option<&dyn Fn() -> bool>,
) -> RunOutcome {
    let mut cmd = command_for(run.program);
    cmd.args(run.args)
        .stdin(if run.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = run.cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    // The run uses the resolved login environment, not the daemon's own.
    cmd.env_clear();
    for (key, value) in &run.env.vars {
        cmd.env(key, value);
    }
    // Ensure a sane PATH even if the resolved environment lacks one, so the
    // program can still find any helpers it shells out to.
    if !run.env.vars.iter().any(|(k, _)| k == "PATH") {
        if let Ok(joined) = std::env::join_paths(run.env.path_entries.iter()) {
            cmd.env("PATH", joined);
        }
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return RunOutcome::Failed(err),
    };

    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), run.input) {
        // A child that exits without reading closes the pipe; the write then
        // fails and the thread ends, as it does when a timeout kills the group.
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let cap = run.cap;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_handle = thread::spawn(move || read_all(stdout, cap));
    let err_handle = thread::spawn(move || read_all(stderr, cap));

    // A notifier thread joins both readers and reports completion; both pipes
    // closing means the process has finished (or is finishing).
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let out = out_handle.join().unwrap_or_default();
        let err = err_handle.join().unwrap_or_default();
        let _ = tx.send((out, err));
    });

    let deadline = Instant::now() + run.timeout;
    let received = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = if let Some(cancelled) = cancelled {
            if cancelled() {
                break Err(RecvTimeoutError::Timeout);
            }
            remaining.min(Duration::from_millis(100))
        } else {
            remaining
        };
        match rx.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
            result => break result,
        }
    };
    match received {
        // Closed pipes do not prove an exit: a program can close both and
        // keep running, so the wait is bounded by the same deadline.
        Ok((stdout, stderr)) => match wait_until(&mut child, deadline) {
            Some(Ok(status)) => RunOutcome::Exited {
                status,
                stdout,
                stderr,
            },
            Some(Err(error)) => RunOutcome::Failed(error),
            None => {
                kill_grouped_child(child);
                RunOutcome::TimedOut
            }
        },
        Err(RecvTimeoutError::Timeout) => {
            // A hung program: killing the group closes the pipes so the reader
            // and notifier threads unwind on their own.
            kill_grouped_child(child);
            RunOutcome::TimedOut
        }
        Err(RecvTimeoutError::Disconnected) => {
            kill_grouped_child(child);
            RunOutcome::Failed(std::io::Error::other("reader thread disconnected"))
        }
    }
}

/// Build a command that runs `program`.
///
/// A script is handed to the interpreter named on its first line. macOS stalls
/// in dyld when the kernel opens a new script through that shebang; exec of the
/// interpreter's own path does not. A binary has no shebang and is exec'd as is.
pub(crate) fn command_for(program: &Path) -> Command {
    match shebang(program) {
        Some(shebang) => {
            let mut cmd = Command::new(shebang.interpreter);
            cmd.args(shebang.args);
            cmd.arg(program);
            cmd
        }
        None => Command::new(program),
    }
}

struct Shebang {
    interpreter: PathBuf,
    args: Vec<String>,
}

/// Interpreter and arguments from a leading `#!` line, if the file has one.
///
/// The line is capped before it is decoded: the candidate is whatever sits on
/// `PATH`, and only the interpreter is used.
fn shebang(program: &Path) -> Option<Shebang> {
    const MAX_SHEBANG: usize = 256;
    let mut file = File::open(program).ok()?;
    let mut buf = [0u8; MAX_SHEBANG];
    let n = file.read(&mut buf).ok()?;
    let buf = &buf[..n];
    let rest = buf.strip_prefix(b"#!")?;
    let line = rest.split(|&byte| byte == b'\n').next().unwrap_or(rest);
    let line = String::from_utf8(line.to_vec()).ok()?;
    let line = line.trim().trim_end_matches('\r');
    let mut parts = line.split_whitespace();
    let interpreter = PathBuf::from(parts.next()?);
    Some(Shebang {
        interpreter,
        args: parts.map(str::to_owned).collect(),
    })
}

/// Kill a probe's whole group, then the direct child as a fallback.
///
/// A wrapper script that does not `exec` leaves its own child holding the
/// pipes; killing only the wrapper would strand that descendant.
pub(crate) fn kill_grouped_child(mut child: Child) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        if let Ok(pid) = i32::try_from(child.id()) {
            // SAFETY: `kill` reads only its two integer arguments; the negative
            // pid is the child's process group, set by `process_group(0)`.
            let _ = unsafe { kill(-pid, 9) };
        }
    }
    let _ = child.kill();
    // SIGKILL lands at once for almost every process; one in uninterruptible
    // sleep dies only when that sleep ends, and is reaped on its own thread so
    // the prober does not wait with it.
    if wait_until(&mut child, Instant::now()).is_some() {
        return;
    }
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let theirs = std::sync::Arc::clone(&slot);
    let spawned = thread::Builder::new()
        .name("probe-reap".into())
        .spawn(move || reap(&theirs));
    if spawned.is_err() {
        // No thread to hand it to: an unreaped child is a zombie for the
        // daemon's lifetime, so this caller waits instead.
        reap(&slot);
    }
}

fn reap(slot: &std::sync::Mutex<Option<Child>>) {
    let child = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(mut child) = child {
        let _ = child.wait();
    }
}

/// The child's exit status once it has one, or `None` at `deadline`.
///
/// `try_wait` has nothing to block on, so this polls; the probe's own
/// deadline bounds it, with a short grace when the pipes closed at the wire.
fn wait_until(
    child: &mut Child,
    deadline: Instant,
) -> Option<std::io::Result<std::process::ExitStatus>> {
    const STEP: Duration = Duration::from_millis(5);
    const GRACE: Duration = Duration::from_millis(200);
    let deadline = deadline.max(Instant::now() + GRACE);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(Ok(status)),
            Err(error) => return Some(Err(error)),
            Ok(None) => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        thread::sleep(STEP.min(deadline - now));
    }
}

/// Read a captured pipe into a buffer, tolerating read errors.
///
/// Capped at `cap`: the program is whatever happens to sit on `PATH` under a
/// candidate name, and a misidentified binary that streams would otherwise grow
/// this buffer without bound inside the daemon. Past the cap the pipe is closed.
fn read_all(stream: Option<impl Read>, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(stream) = stream {
        let _ = stream.take(cap as u64).read_to_end(&mut buf);
    }
    buf
}

/// Decode and concatenate stdout then stderr (lossily), separated by a newline.
fn combine_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = String::from_utf8_lossy(stdout).into_owned();
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(stderr));
    }
    combined
}

/// Search `path_entries` in order for an executable file named `name` and
/// return the first hit as an absolute-when-the-entry-is path.
#[must_use]
pub fn find_executable(name: &str, path_entries: &[PathBuf]) -> Option<PathBuf> {
    path_entries.iter().find_map(|dir| {
        let candidate = dir.join(name);
        is_executable_file(&candidate).then_some(candidate)
    })
}

/// Whether `path` is a regular file with an executable bit set (any bit on
/// unix; existence-as-file elsewhere).
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins;
    use crate::test_support::{echo_script, env_with_path, write_script};
    use domain::DetectionStatus;

    #[test]
    fn foreign_agent_alone_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        // On this machine `agent` on PATH belongs to another CLI.
        write_script(dir.path(), "agent", &echo_script("other-cli 1.2"));
        let env = env_with_path(vec![dir.path().to_path_buf()]);

        let result = detect(&builtins::builtin("cursor").unwrap(), &env, None);
        match result.status {
            DetectionStatus::Rejected { candidate, .. } => assert_eq!(candidate, "agent"),
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[test]
    fn rejects_foreign_agent_then_detects_cursor_agent() {
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "agent", &echo_script("other-cli 1.2"));
        write_script(
            dir.path(),
            "cursor-agent",
            &echo_script("cursor agent 2026.1"),
        );
        let env = env_with_path(vec![dir.path().to_path_buf()]);

        let result = detect(&builtins::builtin("cursor").unwrap(), &env, None);
        match result.status {
            DetectionStatus::Installed {
                executable,
                version,
            } => {
                // Detection fell through the rejected `agent` to `cursor-agent`.
                assert_eq!(executable.file_name().unwrap(), "cursor-agent");
                assert_eq!(version.as_deref(), Some("cursor agent 2026.1"));
            }
            other => panic!("expected Installed via cursor-agent, got {other:?}"),
        }
    }

    #[test]
    fn a_probe_that_closes_its_pipes_and_lingers_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let program = write_script(
            dir.path(),
            "lingers",
            "#!/bin/sh\nexec >&- 2>&-\n/bin/sleep 30\n",
        );
        let env = env_with_path(vec![dir.path().to_path_buf()]);
        let started = Instant::now();
        let outcome = run_args(&program, &[], 300, &env);
        assert!(
            matches!(outcome, ProbeOutcome::TimedOut),
            "closed pipes are not an exit"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the wait is bounded by the probe's deadline"
        );
    }

    #[test]
    fn cursor_agent_name_is_enough_when_version_is_numeric() {
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "agent", &echo_script("other-cli 1.2"));
        write_script(
            dir.path(),
            "cursor-agent",
            &echo_script("2026.08.04-aaa8809"),
        );
        let env = env_with_path(vec![dir.path().to_path_buf()]);

        let result = detect(&builtins::builtin("cursor").unwrap(), &env, None);
        match result.status {
            DetectionStatus::Installed {
                executable,
                version,
            } => {
                assert_eq!(executable.file_name().unwrap(), "cursor-agent");
                assert_eq!(version.as_deref(), Some("2026.08.04-aaa8809"));
            }
            other => panic!("expected Installed via cursor-agent, got {other:?}"),
        }
    }

    #[test]
    fn falls_through_to_the_lower_priority_candidate() {
        // `opencode2` is the lower-priority candidate; it is only reached
        // when `opencode` is absent from PATH.
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "opencode2", &echo_script("opencode 2.0.0"));
        let env = env_with_path(vec![dir.path().to_path_buf()]);

        let result = detect(&builtins::builtin("opencode").unwrap(), &env, None);
        match result.status {
            DetectionStatus::Installed { executable, .. } => {
                assert_eq!(executable.file_name().unwrap(), "opencode2");
            }
            other => panic!("expected Installed via opencode2, got {other:?}"),
        }
    }

    #[test]
    fn first_candidate_wins_when_both_are_present() {
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "opencode", &echo_script("opencode 1.0.0"));
        write_script(dir.path(), "opencode2", &echo_script("opencode 2.0.0"));
        let env = env_with_path(vec![dir.path().to_path_buf()]);

        let result = detect(&builtins::builtin("opencode").unwrap(), &env, None);
        match result.status {
            DetectionStatus::Installed {
                executable,
                version,
            } => {
                assert_eq!(executable.file_name().unwrap(), "opencode");
                assert_eq!(version.as_deref(), Some("opencode 1.0.0"));
            }
            other => panic!("expected Installed via opencode, got {other:?}"),
        }
    }

    #[test]
    fn path_entries_are_searched_in_order() {
        // The candidate is looked up along `path_entries`, first
        // match wins — the same precedence a shell gives PATH.
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        write_script(first.path(), "claude", &echo_script("Claude Code 1.0"));
        write_script(second.path(), "claude", &echo_script("Claude Code 2.0"));
        let env = env_with_path(vec![
            first.path().to_path_buf(),
            second.path().to_path_buf(),
        ]);

        let result = detect(&builtins::builtin("claude").unwrap(), &env, None);
        match result.status {
            DetectionStatus::Installed { version, .. } => {
                assert_eq!(version.as_deref(), Some("Claude Code 1.0"));
            }
            other => panic!("expected Installed, got {other:?}"),
        }
    }

    #[test]
    fn a_non_executable_file_is_not_a_candidate() {
        // A plain file named like the CLI must not be mistaken for it; without
        // the executable-bit check the probe would fail with EACCES and the
        // provider would be reported Rejected rather than NotFound.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("claude"), "not a program").unwrap();
        let env = env_with_path(vec![dir.path().to_path_buf()]);

        let result = detect(&builtins::builtin("claude").unwrap(), &env, None);
        assert!(matches!(result.status, DetectionStatus::NotFound));
    }

    #[test]
    fn not_found_when_no_candidate_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_with_path(vec![dir.path().to_path_buf()]);
        let result = detect(&builtins::builtin("claude").unwrap(), &env, None);
        assert!(matches!(result.status, DetectionStatus::NotFound));
    }

    #[test]
    fn probe_that_hangs_times_out() {
        let dir = tempfile::tempdir().unwrap();
        write_script(dir.path(), "claude", "#!/bin/sh\nsleep 3\n");
        // System dirs are on PATH so the script's own `sleep` resolves; the
        // candidate is still found in the temp dir first.
        let env = env_with_path(vec![
            dir.path().to_path_buf(),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ]);

        let mut descriptor = builtins::builtin("claude").unwrap();
        descriptor.version_probe.timeout_ms = 200;

        let result = detect(&descriptor, &env, None);
        assert!(matches!(result.status, DetectionStatus::ProbeTimeout));
    }

    #[test]
    fn a_nonzero_version_probe_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        write_script(
            dir.path(),
            "claude",
            "#!/bin/sh\necho 'Claude Code 1.0'\nexit 7\n",
        );
        let env = env_with_path(vec![dir.path().to_path_buf()]);

        let result = detect(&builtins::builtin("claude").unwrap(), &env, None);
        assert!(matches!(result.status, DetectionStatus::Rejected { .. }));
    }

    #[test]
    fn override_is_probed_directly_without_path_search() {
        let dir = tempfile::tempdir().unwrap();
        let over = write_script(dir.path(), "my-cursor", &echo_script("cursor build 9"));
        // Empty PATH: only the override should be consulted.
        let env = env_with_path(vec![]);

        let result = detect(&builtins::builtin("cursor").unwrap(), &env, Some(&over));
        match result.status {
            DetectionStatus::Installed {
                executable,
                version,
            } => {
                assert_eq!(executable, over);
                assert_eq!(version.as_deref(), Some("cursor build 9"));
            }
            other => panic!("expected Installed via override, got {other:?}"),
        }
    }
}
