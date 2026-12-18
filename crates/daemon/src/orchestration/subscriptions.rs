use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use domain::{ContextEnvelope, ContextId, ContextKind, SessionId, SessionKind, Timestamp};
use protocol::request::{SessionEvent, SessionSubscription};
use protocol::{DaemonEvent, ErrorCode, ProtocolError, Response};

use crate::cross_profile::{allows, Access, Account, Mode};
use crate::Daemon;

const MAX_SUBSCRIPTIONS: usize = 256;
const MAX_PER_OWNER: usize = 32;

#[derive(Clone, Debug)]
struct Watch {
    owner: SessionId,
    target: SessionSubscription,
    account: Option<Account>,
    pending: Option<SessionEvent>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Subscriptions {
    watches: VecDeque<Watch>,
    wake: Option<flume::Sender<()>>,
}

impl Subscriptions {
    pub(crate) fn notify(&mut self, id: SessionId, event: SessionEvent) {
        let mut changed = false;
        self.watches.retain_mut(|watch| {
            if watch.owner == id && event == SessionEvent::Exit {
                return false;
            }
            if watch.target.session_id == id && watch.pending != Some(SessionEvent::Exit) {
                if watch.target.events.contains(&event) {
                    watch.pending = Some(event);
                    changed = true;
                } else if event == SessionEvent::Exit {
                    return false;
                }
            }
            true
        });
        if changed {
            if let Some(wake) = &self.wake {
                let _ = wake.try_send(());
            }
        }
    }

    fn take(&mut self) -> Option<(SessionId, SessionId, Option<Account>, SessionEvent)> {
        let index = self.watches.iter().position(|w| w.pending.is_some())?;
        let mut watch = self.watches.remove(index)?;
        let event = watch.pending.take()?;
        let notice = (watch.owner, watch.target.session_id, watch.account, event);
        if event != SessionEvent::Exit {
            self.watches.push_back(watch);
        }
        Some(notice)
    }

    // An inbox reminder starts a turn; a cycle would generate idle turns forever.
    fn would_cycle(&self, owner: SessionId, target: SessionId) -> bool {
        let mut stack = vec![target];
        let mut visited = HashSet::new();
        while let Some(id) = stack.pop() {
            if id == owner {
                return true;
            }
            if visited.insert(id) {
                stack.extend(
                    self.watches
                        .iter()
                        .filter(|w| w.owner == id)
                        .map(|w| w.target.session_id),
                );
            }
        }
        false
    }
}

fn start_worker(daemon: &Arc<Daemon>) -> Result<(), ProtocolError> {
    if daemon.lock().ledger.subscriptions.wake.is_some() {
        return Ok(());
    }
    let (wake, events) = flume::bounded(1);
    let weak = Arc::downgrade(daemon);
    std::thread::Builder::new()
        .name("forge-subscriptions".into())
        .spawn(move || {
            while events.recv().is_ok() {
                let Some(daemon) = weak.upgrade() else { break };
                loop {
                    let notice = daemon.lock().ledger.subscriptions.take();
                    let Some((owner, target, account, event)) = notice else {
                        break;
                    };
                    deliver(&daemon, owner, target, account, event);
                }
            }
        })
        .map_err(|e| ProtocolError::new(ErrorCode::Internal, e.to_string()))?;
    daemon.lock().ledger.subscriptions.wake.get_or_insert(wake);
    Ok(())
}

pub(super) fn update(
    daemon: &Arc<Daemon>,
    owner: SessionId,
    target: Option<SessionId>,
    events: Option<Vec<SessionEvent>>,
) -> Result<Response, ProtocolError> {
    if events.is_some() {
        start_worker(daemon)?;
    }
    let mode = Mode::parse(&daemon.orchestration_config().cross_profile);
    let mut inner = daemon.lock();
    let caller = inner
        .sessions
        .get(&owner)
        .ok_or_else(|| ProtocolError::not_found("subscriber"))?;
    if !caller.state.is_active() {
        return Err(ProtocolError::precondition_failed(
            "subscriber must be live",
        ));
    }
    let account = Some(caller.agent_profile_id);
    if let Some(id) = target {
        if let Some(events) = events {
            if events.is_empty() || events.len() > 3 {
                return Err(ProtocolError::invalid_request(
                    "choose one to three session events",
                ));
            }
            let session = inner
                .sessions
                .get(&id)
                .ok_or_else(|| ProtocolError::not_found("session"))?;
            if !session.state.is_active() {
                return Err(ProtocolError::precondition_failed("target must be live"));
            }
            let target_account =
                (session.kind == SessionKind::Agent).then_some(session.agent_profile_id);
            if !allows(mode, account, target_account, Access::Read) {
                return Err(crate::cross_profile::refusal(mode, Access::Read));
            }
            let subs = &mut inner.ledger.subscriptions;
            if subs.would_cycle(owner, id) {
                return Err(ProtocolError::conflict(
                    "session subscription would create a notification cycle",
                ));
            }
            if let Some(watch) = subs
                .watches
                .iter_mut()
                .find(|w| w.owner == owner && w.target.session_id == id)
            {
                watch.pending = watch.pending.filter(|event| events.contains(event));
                watch.target.events = events;
            } else {
                if subs.watches.len() >= MAX_SUBSCRIPTIONS
                    || subs.watches.iter().filter(|w| w.owner == owner).count() >= MAX_PER_OWNER
                {
                    return Err(ProtocolError::conflict(
                        "session subscription limit reached",
                    ));
                }
                subs.watches.push_back(Watch {
                    owner,
                    target: SessionSubscription {
                        session_id: id,
                        events,
                    },
                    account: target_account,
                    pending: None,
                });
            }
        } else {
            inner
                .ledger
                .subscriptions
                .watches
                .retain(|w| w.owner != owner || w.target.session_id != id);
        }
    }
    let subscriptions = inner
        .ledger
        .subscriptions
        .watches
        .iter()
        .filter(|w| {
            w.owner == owner
                && w.pending != Some(SessionEvent::Exit)
                && allows(mode, account, w.account, Access::Read)
        })
        .map(|w| w.target.clone())
        .collect();
    Ok(Response::SessionSubscriptions { subscriptions })
}

fn deliver(
    daemon: &Daemon,
    owner: SessionId,
    target: SessionId,
    account: Option<Account>,
    event: SessionEvent,
) {
    let config = daemon.orchestration_config();
    if !config.enabled {
        return;
    }
    let mode = Mode::parse(&config.cross_profile);
    {
        let inner = daemon.lock();
        let Some(caller) = inner.sessions.get(&owner) else {
            return;
        };
        if !caller.state.is_active()
            || !allows(mode, Some(caller.agent_profile_id), account, Access::Read)
        {
            return;
        }
    }
    let body = serde_json::json!({"session_id": target, "event": event});
    let envelope = ContextEnvelope {
        id: ContextId::new(),
        source_session_id: None,
        target_session_id: Some(owner),
        summary: Some("Forge session subscription".into()),
        instructions: Some(body.to_string()),
        artifacts: vec![],
        git_context: None,
        created_at: Timestamp::now(),
        run_id: None,
        task_id: None,
        kind: Some(ContextKind::Pointer),
        in_reply_to: None,
        acked_at: None,
    };
    if let Err(error) = daemon.context_writer.insert(&envelope) {
        tracing::warn!(%owner, %target, %error, "could not store session notification");
        return;
    }
    let unread = daemon
        .context_writer
        .unread_count(owner)
        .unwrap_or_default() as u32;
    daemon
        .registry()
        .broadcast_domain(DaemonEvent::MailboxChanged {
            session_id: Some(owner),
            run_id: None,
            unread,
        });
    super::deliver::consider_pointer(daemon, owner);
}
