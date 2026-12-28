//! Rust protocol client for `forgectl`, the daemon's own CLI paths and the
//! black-box tests: blocking `std` Unix sockets and one reader thread, not tokio.
//! [`CellGrid`] is a passive replica (ADR-011) that applies snapshots and row deltas.
//! Wire types are re-exported so its callers do not depend on `protocol`.

mod clamp;
mod ipc;
pub mod paths;
mod store;

pub use clamp::{read_capped, CappedBytes};
pub use paths::{resolve_socket, socket_path, SocketPathError, SocketQuery, MAX_SOCKET_PATH_LEN};

pub use domain::{DirectoryListing, SymlinkTarget, CUSTOM_PRESET};
pub use ipc::{
    ActionLaunch, ActionSuggestions, Branches, Client, ClientError, DaemonInfo, ReviewReport,
    SendContextResult, StopSessions,
};
pub use protocol::{
    DaemonEvent, DaemonStats, EditorSurface, ErrorCode, ForgePaths, Layout, PromptDelivery,
    ProtocolCodecError, ProtocolError, ProviderInfo, RemoveProjectPolicy, Request, Response,
    SendContextSpawn, MAX_PROMPT_BYTES, PROTOCOL_VERSION,
};
pub use store::{CellGrid, DeltaOutcome, Store};
