//! The IPC server: bind the UDS, accept connections, run the handshake, and
//! pump requests/events. Built on tokio; blocking work (git, PTY
//! spawn) is offloaded with `spawn_blocking` so the accept loop never stalls.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use domain::ClientId;
use protocol::{
    decode_payload, encode_frame, ClientKind, ClientMessage, DaemonMessage, Hello, HelloAck,
    HelloReject, Request, MAX_FRAME_SIZE, PROTOCOL_VERSION,
};

use crate::core::Daemon;

/// Bind the socket with private permissions (ADR-004), replacing a stale socket.
pub fn bind(socket_path: &Path) -> std::io::Result<UnixListener> {
    if let Some(parent) = socket_path.parent() {
        crate::paths::ensure_private_dir(parent)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
    }
    // Unlink a stale socket (the flock singleton guarantees no live listener).
    if socket_path.exists() {
        let _ = std::fs::remove_file(socket_path);
    }
    let listener = UnixListener::bind(socket_path)?;
    // Socket 0600 (ADR-004).
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub async fn serve(daemon: Arc<Daemon>, listener: UnixListener, socket_path: PathBuf) {
    daemon.note_bound_socket(socket_path.clone());
    loop {
        if daemon.is_shutting_down() {
            break;
        }
        let accept = tokio::select! {
            r = listener.accept() => r,
            () = wait_for_shutdown(&daemon) => break,
        };
        match accept {
            Ok((stream, _addr)) => {
                let daemon = daemon.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(daemon, stream).await {
                        tracing::debug!(error = %e, "connection ended");
                    }
                });
            }
            Err(e) if accept_error_is_transient(&e) => {
                tracing::warn!(error = %e, "accept failed; retrying");
                tokio::time::sleep(ACCEPT_BACKOFF).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "accept failed");
                break;
            }
        }
    }
    let _ = std::fs::remove_file(&socket_path);
    tracing::info!("accept loop stopped");
}

const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);

/// Descriptor or memory exhaustion and an aborted connection pass on their own.
/// Leaving `serve` ends the daemon and kills every session, so only these
/// retry; a broken listener still stops it rather than leaving it deaf.
fn accept_error_is_transient(error: &std::io::Error) -> bool {
    use nix::errno::Errno;
    matches!(
        error.raw_os_error().map(Errno::from_raw),
        Some(
            Errno::EMFILE
                | Errno::ENFILE
                | Errno::ENOBUFS
                | Errno::ENOMEM
                | Errno::ECONNABORTED
                | Errno::EINTR
        )
    )
}

async fn wait_for_shutdown(daemon: &Arc<Daemon>) {
    daemon.shutdown_requested().await;
}

/// Read one length-prefixed frame payload (ADR-004) from `reader`.
async fn read_frame(reader: &mut (impl AsyncReadExt + Unpin)) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame exceeds MAX_FRAME_SIZE",
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

/// macOS gives a Unix socket an 8 KiB send buffer, so a whole-grid delta left
/// in about 25 writes, each a wakeup on both ends. The per-client queue stays
/// the bound; this only lets a frame go out in one write.
const SEND_BUFFER_BYTES: usize = 1024 * 1024;

/// Blocking handlers one connection may run at once. A `git status` can take
/// the ADR-008 budget, so unbounded handlers are unbounded blocked threads.
/// Terminal input and resizes skip this queue so they never wait behind reads.
const MAX_BLOCKING_HANDLERS: usize = 64;

/// Requests one connection may have accepted but unfinished before the reader
/// stops reading; bounds the decoded payloads held by waiting handlers.
const MAX_IN_FLIGHT: usize = 1024;

/// Handle a single client connection: handshake, then request/event pumping.
async fn handle_connection(daemon: Arc<Daemon>, stream: UnixStream) -> std::io::Result<()> {
    if let Err(error) = nix::sys::socket::setsockopt(
        &stream,
        nix::sys::socket::sockopt::SndBuf,
        &SEND_BUFFER_BYTES,
    ) {
        tracing::debug!(%error, "kept the default socket send buffer");
    }
    let (mut read_half, mut write_half) = stream.into_split();

    let Some(first) = read_frame(&mut read_half).await? else {
        return Ok(());
    };
    let hello: Hello = match decode_payload(&first) {
        Ok(ClientMessage::Hello(hello)) => hello,
        _ => {
            // Not a Hello: reject and close.
            let reject = DaemonMessage::HelloReject(HelloReject {
                daemon_protocol_version: PROTOCOL_VERSION,
                reason: "expected Hello".into(),
            });
            write_message(&mut write_half, &reject).await?;
            return Ok(());
        }
    };
    let Hello {
        protocol_version,
        client_kind,
        caller_session_id,
        ..
    } = hello;
    if protocol_version != PROTOCOL_VERSION {
        let reject = DaemonMessage::HelloReject(HelloReject {
            daemon_protocol_version: PROTOCOL_VERSION,
            reason: format!("protocol {protocol_version} != {PROTOCOL_VERSION}"),
        });
        write_message(&mut write_half, &reject).await?;
        return Ok(());
    }

    let client_id = ClientId::new();
    let ack = DaemonMessage::HelloAck(HelloAck {
        protocol_version: PROTOCOL_VERSION,
        daemon_version: daemon.version.clone(),
        instance_id: daemon.instance_id.clone(),
        started_at: daemon.started_at,
        editor_surface: match daemon.editor_surface() {
            crate::config::EditorSurface::Cells => protocol::EditorSurface::Cells,
            crate::config::EditorSurface::Dom => protocol::EditorSurface::Dom,
        },
    });
    // The ack goes through the per-client channel so a single writer owns the
    // socket, and is queued before the client is visible to broadcasts.
    let rx = daemon
        .registry()
        .register_greeted(client_id, client_kind, Some(ack));

    // ---- Writer task: drain the client channel to the socket ----
    let writer_daemon = Arc::clone(&daemon);
    let writer = tokio::spawn(async move {
        while let Ok(msg) = rx.recv_async().await {
            if write_message(&mut write_half, &msg).await.is_err() {
                break;
            }
            if rx.len() <= crate::registry::DELTA_LOW_WATER
                && writer_daemon.registry().needs_resync(client_id)
            {
                let daemon = Arc::clone(&writer_daemon);
                if tokio::task::spawn_blocking(move || daemon.recover_client(client_id))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    // ---- Read loop: decode requests, dispatch, reply ----
    let result = read_loop(
        &daemon,
        client_id,
        client_kind,
        caller_session_id,
        &mut read_half,
    )
    .await;

    // Dropping the channel ends the writer on disconnect.
    daemon.registry().unregister(client_id);
    writer.abort();
    result
}

///
/// Each request is handled in its own task rather than awaited inline. Requests
/// are correlated by `request_id`, so the protocol has always allowed a client
/// to have several in flight; awaiting each one in turn meant a single slow
/// handler — `git status` may take up to 30 s (ADR-008) — blocked every later
/// request on the same connection, keystrokes included.
async fn read_loop(
    daemon: &Arc<Daemon>,
    client_id: ClientId,
    client_kind: ClientKind,
    caller_session_id: Option<domain::SessionId>,
    read_half: &mut (impl AsyncReadExt + Unpin),
) -> std::io::Result<()> {
    let mut in_flight = tokio::task::JoinSet::new();
    let handler_slots = Arc::new(tokio::sync::Semaphore::new(MAX_BLOCKING_HANDLERS));
    let file_watch = Arc::new(Mutex::new(None));

    while let Some(payload) = read_frame(read_half).await? {
        // Reap finished handlers so the set does not grow across a long session.
        while in_flight.try_join_next().is_some() {}

        let msg: ClientMessage = match decode_payload(&payload) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "undecodable client frame; closing");
                break;
            }
        };
        let ClientMessage::Request { request_id, body } = msg else {
            // A second Hello or unknown message mid-stream: ignore.
            continue;
        };

        // Terminal subscription is per-client, so it is applied here where the
        // client id is known (the core builds the snapshot).
        let sub: Option<(bool, domain::TerminalId)> = match &body {
            Request::AttachTerminal { terminal_id, .. } => Some((true, *terminal_id)),
            Request::DetachTerminal { terminal_id } => Some((false, *terminal_id)),
            _ => None,
        };
        if let Request::WatchInbox { session_id, .. } = &body {
            daemon.registry().set_inbox_watch(client_id, *session_id);
        }

        // One span per request, carrying the `request_id` and the request
        // *variant* only. The payload never goes near the log — a
        // `WriteTerminalInput` body is the user's keystrokes and a
        // `CreateContextEnvelope` carries prompt text.
        let span = tracing::info_span!(
            "ipc.request",
            request_id,
            request = request_name(&body),
            client = %client_id,
        );

        if in_flight.len() >= MAX_IN_FLIGHT {
            let _ = in_flight.join_next().await;
        }

        let urgent = matches!(
            body,
            Request::WriteTerminalInput { .. } | Request::ResizeTerminal { .. }
        );
        let handler_daemon = daemon.clone();
        let file_watch = Arc::clone(&file_watch);
        let handler_slots = Arc::clone(&handler_slots);
        in_flight.spawn(async move {
            let daemon = handler_daemon;
            let dispatch = daemon.clone();
            let _slot = if urgent {
                None
            } else {
                handler_slots.acquire_owned().await.ok()
            };
            let response = tokio::task::spawn_blocking(move || {
                let _entered = span.entered();
                if let Request::WatchFiles {
                    workspace_id,
                    directories,
                } = body
                {
                    let mut watch = file_watch
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let next = if directories.is_empty() {
                        None
                    } else {
                        let root = dispatch.workspace_path(workspace_id)?;
                        Some(crate::file_watch::Subscription::start(
                            &dispatch,
                            client_id,
                            workspace_id,
                            &root,
                            &directories,
                        )?)
                    };
                    if let Some(next) = &next {
                        next.reconcile_editors(&dispatch, watch.as_ref());
                    }
                    *watch = next;
                    Ok(protocol::Response::Ack)
                } else if let Request::AttachTerminal { terminal_id, size } = body {
                    dispatch.attach_client(client_id, terminal_id, size)
                } else {
                    crate::cross_profile::handle(&dispatch, client_kind, caller_session_id, body)
                }
            })
            .await
            .unwrap_or_else(|_| {
                Err(protocol::ProtocolError::new(
                    protocol::ErrorCode::Internal,
                    "handler task panicked",
                ))
            });

            // An attach subscribed with its snapshot; a detach unsubscribes
            // only once it succeeded.
            let attached = match sub {
                Some((true, terminal_id)) if response.is_ok() => Some(terminal_id),
                Some((false, terminal_id)) if response.is_ok() => {
                    daemon.registry().unsubscribe(client_id, terminal_id);
                    None
                }
                _ => None,
            };

            // A dropped response is not recoverable for the client: it blocks on
            // its `request_id` with no timeout of its own. The outbound
            // queue is bounded and a busy terminal can fill it, so on a
            // failed send the connection is torn down and the client sees a clean
            // disconnect instead of hanging forever.
            let delivered = daemon.registry().send_to(
                client_id,
                DaemonMessage::Response {
                    request_id,
                    body: response,
                },
            );
            if !delivered {
                tracing::warn!(
                    %request_id,
                    "could not deliver a response; dropping the client connection"
                );
                daemon.registry().unregister(client_id);
            } else if let Some(terminal_id) = attached {
                // A delta withheld during the attach is owed as a resync, and a
                // quiet child may never emit another to trigger one.
                if daemon.registry().finish_attach(client_id, terminal_id) {
                    let recover = daemon.clone();
                    let _ = tokio::task::spawn_blocking(move || recover.recover_client(client_id))
                        .await;
                }
            }
        });

        if daemon.is_shutting_down() {
            break;
        }
    }

    // Let the handlers still running finish and answer before the caller
    // unregisters the client and aborts the writer.
    while in_flight.join_next().await.is_some() {}
    Ok(())
}

/// The variant name of a request, for the `ipc.request` span.
///
/// Returns a `&'static str` on purpose: it is impossible for a payload —
/// keystrokes, environment values, prompt text — to reach the log through this
fn request_name(request: &Request) -> &'static str {
    match request {
        Request::GetSnapshot => "GetSnapshot",
        Request::StopDaemon { .. } => "StopDaemon",
        Request::FactoryReset => "FactoryReset",
        Request::GetAppState { .. } => "GetAppState",
        Request::SetAppState { .. } => "SetAppState",
        Request::RefreshPullRequests { .. } => "RefreshPullRequests",
        Request::FetchPullRequest { .. } => "FetchPullRequest",
        Request::GetPullRequestMergeContext { .. } => "GetPullRequestMergeContext",
        Request::MergePullRequest { .. } => "MergePullRequest",
        Request::TrustReviewPacks { .. } => "TrustReviewPacks",
        Request::GetStats => "GetStats",
        Request::GetPaths => "GetPaths",
        Request::GetConfig => "GetConfig",
        Request::ReloadConfig => "ReloadConfig",
        Request::AddProject { .. } => "AddProject",
        Request::AddProjectToGroup { .. } => "AddProjectToGroup",
        Request::CreateProjectGroup { .. } => "CreateProjectGroup",
        Request::RenameProjectGroup { .. } => "RenameProjectGroup",
        Request::RemoveProjectGroup { .. } => "RemoveProjectGroup",
        Request::MoveProject { .. } => "MoveProject",
        Request::RemoveProject { .. } => "RemoveProject",
        Request::RefreshProject { .. } => "RefreshProject",
        Request::RenameProject { .. } => "RenameProject",
        Request::SetProjectIconImage { .. } => "SetProjectIconImage",
        Request::ListWorkspaces { .. } => "ListWorkspaces",
        Request::CreateWorktree { .. } => "CreateWorktree",
        Request::RemoveWorktree { .. } => "RemoveWorktree",
        Request::ListWorktreeIgnores { .. } => "ListWorktreeIgnores",
        Request::SetWorktreeIgnores { .. } => "SetWorktreeIgnores",
        Request::RefreshWorkspaceStatus { .. } => "RefreshWorkspaceStatus",
        Request::ListBranches { .. } => "ListBranches",
        Request::FetchRemote { .. } => "FetchRemote",
        Request::GetChangeContext { .. } => "GetChangeContext",
        Request::GetWorkspaceDiff { .. } => "GetWorkspaceDiff",
        Request::GetSessionChanges { .. } => "GetSessionChanges",
        Request::GetBranchCompare { .. } => "GetBranchCompare",
        Request::GetSessionConversation { .. } => "GetSessionConversation",
        Request::ListFiles { .. } => "ListFiles",
        Request::ListDirectory { .. } => "ListDirectory",
        Request::WatchFiles { .. } => "WatchFiles",
        Request::ReadFile { .. } => "ReadFile",
        Request::ReadImage { .. } => "ReadImage",
        Request::WriteFile { .. } => "WriteFile",
        Request::CreatePath { .. } => "CreatePath",
        Request::RenamePath { .. } => "RenamePath",
        Request::DeletePath { .. } => "DeletePath",
        Request::CopyPath { .. } => "CopyPath",
        Request::SearchFiles { .. } => "SearchFiles",
        Request::DraftCommitMessage { .. } => "DraftCommitMessage",
        Request::CreateCommit { .. } => "CreateCommit",
        Request::CreatePullRequest { .. } => "CreatePullRequest",
        Request::CommitAndOpenPullRequest { .. } => "CommitAndOpenPullRequest",
        Request::SubmitPullRequestDraft { .. } => "SubmitPullRequestDraft",
        Request::OpenPullRequestWithAgent { .. } => "OpenPullRequestWithAgent",
        Request::StartReview { .. } => "StartReview",
        Request::GetReviewConfig { .. } => "GetReviewConfig",
        Request::CancelReview { .. } => "CancelReview",
        Request::GetReview { .. } => "GetReview",
        Request::StartSpecRun { .. } => "StartSpecRun",
        Request::SaveSpecArtifact { .. } => "SaveSpecArtifact",
        Request::SubmitSpecReport { .. } => "SubmitSpecReport",
        Request::SpecRound { .. } => "SpecRound",
        Request::SpecGate { .. } => "SpecGate",
        Request::GetSpecRun { .. } => "GetSpecRun",
        Request::ListReviews { .. } => "ListReviews",
        Request::GetReviewDiff { .. } => "GetReviewDiff",
        Request::SetFindingFeedback { .. } => "SetFindingFeedback",
        Request::SetFindingDecision { .. } => "SetFindingDecision",
        Request::ClearReviewSuppression { .. } => "ClearReviewSuppression",
        Request::GetReviewDiagram { .. } => "GetReviewDiagram",
        Request::GetReviewStats { .. } => "GetReviewStats",
        Request::StartFixLoop { .. } => "StartFixLoop",
        Request::CancelFixLoop { .. } => "CancelFixLoop",
        Request::RunSandboxChecks { .. } => "RunSandboxChecks",
        Request::GetSandboxChecks { .. } => "GetSandboxChecks",
        Request::ApproveSandboxChecks { .. } => "ApproveSandboxChecks",
        Request::GetKb { .. } => "GetKb",
        Request::UpdateKbEntry { .. } => "UpdateKbEntry",
        Request::ClearKbEntry { .. } => "ClearKbEntry",
        Request::ExportKb { .. } => "ExportKb",
        Request::RebuildGraph { .. } => "RebuildGraph",
        Request::QueryGraph { .. } => "QueryGraph",
        Request::ExportGraph { .. } => "ExportGraph",
        Request::CreateShellSession { .. } => "CreateShellSession",
        Request::CreateAgentSession { .. } => "CreateAgentSession",
        Request::SendSessionPrompt { .. } => "SendSessionPrompt",
        Request::SendShellCommand { .. } => "SendShellCommand",
        Request::ListExternalSessions { .. } => "ListExternalSessions",
        Request::AdoptExternalSession { .. } => "AdoptExternalSession",
        Request::CreateChildSession { .. } => "CreateChildSession",
        Request::KillSession { .. } => "KillSession",
        Request::CloseSession { .. } => "CloseSession",
        Request::RestartSession { .. } => "RestartSession",
        Request::RenameSession { .. } => "RenameSession",
        Request::SetSessionRole { .. } => "SetSessionRole",
        Request::CreateContextEnvelope { .. } => "CreateContextEnvelope",
        Request::SendContext { .. } => "SendContext",
        Request::ListContextEnvelopes { .. } => "ListContextEnvelopes",
        Request::AttachTerminal { .. } => "AttachTerminal",
        Request::DetachTerminal { .. } => "DetachTerminal",
        Request::WriteTerminalInput { .. } => "WriteTerminalInput",
        Request::ResizeTerminal { .. } => "ResizeTerminal",
        Request::FetchScrollback { .. } => "FetchScrollback",
        Request::SendSignal { .. } => "SendSignal",
        Request::ListAgentProviders => "ListAgentProviders",
        Request::ListProviderUsage => "ListProviderUsage",
        Request::RefreshAgentDetection { .. } => "RefreshAgentDetection",
        Request::SetProviderExecutable { .. } => "SetProviderExecutable",
        Request::SaveAgentProfile { .. } => "SaveAgentProfile",
        Request::RemoveAgentProfile { .. } => "RemoveAgentProfile",
        Request::SuggestActions { .. } => "SuggestActions",
        Request::SetProjectActions { .. } => "SetProjectActions",
        Request::RunAction { .. } => "RunAction",
        // `Request` is `#[non_exhaustive]`: a variant this daemon does not know
        // still gets a span, without ever formatting its body.
        _ => "Unknown",
    }
}

/// Frame and write one daemon message.
async fn write_message(
    writer: &mut (impl AsyncWriteExt + Unpin),
    msg: &DaemonMessage,
) -> std::io::Result<()> {
    let frame = encode_frame(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    writer.write_all(&frame).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::errno::Errno;

    fn os_error(errno: Errno) -> std::io::Error {
        std::io::Error::from_raw_os_error(errno as i32)
    }

    #[test]
    fn exhaustion_retries_and_a_broken_listener_stops_the_daemon() {
        for errno in [
            Errno::EMFILE,
            Errno::ENFILE,
            Errno::ENOBUFS,
            Errno::ENOMEM,
            Errno::ECONNABORTED,
            Errno::EINTR,
        ] {
            assert!(accept_error_is_transient(&os_error(errno)), "{errno}");
        }
        for errno in [Errno::EBADF, Errno::EINVAL, Errno::ENOTSOCK] {
            assert!(!accept_error_is_transient(&os_error(errno)), "{errno}");
        }
    }
}
