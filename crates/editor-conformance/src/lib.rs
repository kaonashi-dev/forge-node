//! The editor under test is whatever `$FORGE_EDITOR_BIN` names: these tests
//! speak only its command line, its terminal and its control socket.

use std::path::PathBuf;

/// The `forge-editor` binary these tests run.
///
/// # Panics
///
/// When `FORGE_EDITOR_BIN` is unset: a run that cannot name its binary has
/// proved nothing, so it fails instead of passing empty.
#[must_use]
pub fn editor_binary() -> PathBuf {
    std::env::var_os("FORGE_EDITOR_BIN")
        .map(PathBuf::from)
        .expect(
            "FORGE_EDITOR_BIN names the forge-editor to test; run scripts/dev editor conformance",
        )
}
