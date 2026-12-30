//! `forgectl mcp` behaviour that needs no daemon, run against `$FORGECTL_BIN` when set so
//! `scripts/dev forge conformance` proves the Blood build with the same test.

#![allow(
    clippy::unwrap_used,
    reason = "a panicking helper is the test's assertion"
)]

use std::fs::File;
use std::path::PathBuf;
use std::process::Command;

fn forgectl() -> PathBuf {
    std::env::var_os("FORGECTL_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_forgectl")))
}

#[test]
fn mcp_exits_3_when_its_stdin_cannot_be_read() {
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    // Reading a directory fails with EISDIR, which an agent's closed or broken pipe cannot be
    // made to do on demand.
    let stdin = File::open(scratch.path()).unwrap();
    let output = Command::new(forgectl())
        .arg("mcp")
        .env("FORGE_SOCKET", scratch.path().join("absent.sock"))
        .stdin(stdin)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "stderr: {stderr}");
    assert!(stderr.contains("MCP input:"), "stderr: {stderr}");
    assert!(
        output.stdout.is_empty(),
        "nothing is answered: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
}
