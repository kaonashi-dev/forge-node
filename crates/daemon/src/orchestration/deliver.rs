//! One pointer line, and only while the session is idle and nobody is waiting
//! on its inbox. The body of a message never goes into the PTY.

use domain::orchestration::{pointer_decision, pointer_line, PointerDecision};
use domain::{ActivityEvidence, ActivityState, SessionId, SessionKind};
use terminal_core::TerminalEngine;

use super::Daemon;

pub fn consider_pointer(daemon: &Daemon, session_id: SessionId) {
    {
        let mut inner = daemon.lock();
        let Some(session) = inner.sessions.get(&session_id) else {
            return;
        };
        if session.kind != SessionKind::Agent || !session.state.is_active() {
            return;
        }
        let state = session.activity.state;
        let watched = daemon.registry().session_inbox_watched(session_id);
        // Arm under the same lock as the state read so an idle hook cannot miss it.
        let slot = inner.ledger.pointer.entry(session_id).or_default();
        match pointer_decision(state, watched, slot.typed_this_idle) {
            PointerDecision::Suppress => return,
            PointerDecision::Queue => {
                slot.queued = true;
                return;
            }
            PointerDecision::Type => slot.queued = true,
        }
    }
    deliver_pointer(daemon, session_id);
}

pub fn deliver_pointer(daemon: &Daemon, session_id: SessionId) {
    let prepared = {
        let inner = daemon.lock();
        inner
            .sessions
            .get(&session_id)
            .and_then(|session| session.terminal_id)
            .and_then(|id| {
                inner
                    .terminals
                    .get(&id)
                    .map(|rt| (id, std::sync::Arc::clone(&rt.writer)))
            })
    };
    let Some((terminal, writer)) = prepared else {
        return;
    };
    let Ok(unread) = daemon.context_writer.unread_count(session_id) else {
        return;
    };
    let mut writer = writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (modes, update) = {
        let mut inner = daemon.lock();
        let Some(session) = inner.sessions.get(&session_id) else {
            return;
        };
        if session.terminal_id != Some(terminal)
            || !session.state.is_active()
            || session.activity.state != ActivityState::Idle
            || session.activity.evidence != Some(ActivityEvidence::Hook)
        {
            return;
        }
        let Some(runtime) = inner.terminals.get(&terminal) else {
            return;
        };
        let modes = runtime.engine.modes();
        let Some(slot) = inner.ledger.pointer.get_mut(&session_id) else {
            return;
        };
        if !slot.queued || slot.typed_this_idle {
            return;
        }
        slot.queued = false;
        if unread == 0 || daemon.registry().session_inbox_watched(session_id) {
            return;
        }
        slot.typed_this_idle = true;
        let Some(session) = inner.sessions.get_mut(&session_id) else {
            return;
        };
        session.activity = domain::orchestration::apply_activity(
            &session.activity,
            domain::orchestration::ActivityTrigger::Input,
            domain::Timestamp::now(),
        );
        (modes, session.clone())
    };
    daemon
        .registry()
        .broadcast_domain(protocol::DaemonEvent::SessionUpdated(update));
    if let Err(error) =
        crate::prompts::write_agent_input(&mut *writer, &pointer_line(unread), &modes, true)
    {
        tracing::warn!(%session_id, %error, "could not submit inbox pointer");
    }
}
