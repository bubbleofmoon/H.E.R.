//! Closed-agent interaction gate and pending view. The live process owns pending harness
//! requests; the separately running console reads a filtered, selected-runtime snapshot.

use crate::runtime::{RuntimeArea, RuntimeContext};
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const SNAPSHOT: &str = "pending-interactions.json";
const OWNER: &str = "closed-agent-owner.json";

/// Serialize a receipt against console mode changes and session resets in another process.
pub fn lock(context: &RuntimeContext) -> Result<std::fs::File, String> {
    lock_until(context, Instant::now() + GATE_TIMEOUT)
}

const GATE_TIMEOUT: Duration = Duration::from_secs(5);
const LOCK_RETRY: Duration = Duration::from_millis(10);

fn lock_until(context: &RuntimeContext, deadline: Instant) -> Result<std::fs::File, String> {
    while Instant::now() < deadline {
        if let Some(file) = try_lock(context)? {
            return Ok(file);
        }
        std::thread::sleep(LOCK_RETRY.min(deadline.saturating_duration_since(Instant::now())));
    }
    Err("closed-agent interaction lock unavailable: deadline reached".into())
}

/// How long a live-process answer or registration waits for the interaction gate.
pub(crate) const GATE_WAIT: Duration = Duration::from_secs(45);

/// Access repair takes shared restore exclusion before interaction. A live
/// admission under a turn gate only tries interaction, before any store gate,
/// then releases it before awaiting. Repair never acquires a turn gate.
pub(crate) fn try_lock(context: &RuntimeContext) -> Result<Option<std::fs::File>, String> {
    match context.open_locked_file(RuntimeArea::Data, "locks/closed-agent.lock") {
        Ok(file) => Ok(Some(file)),
        Err(e) if e == "runtime file is already locked" => Ok(None),
        Err(e) => Err(format!("closed-agent interaction lock unavailable: {e}")),
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static ON_INTERACTION_CONTENTION: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Like `lock`, but waits without blocking the async executor.
pub(crate) async fn lock_wait(context: &RuntimeContext, wait: Duration) -> Result<std::fs::File, String> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(file) = try_lock(context)? {
            return Ok(file);
        }
        if Instant::now() >= deadline {
            return Err("closed-agent interaction lock unavailable: runtime file is already locked".into());
        }
        #[cfg(test)]
        if let Some(on_busy) = ON_INTERACTION_CONTENTION.take() {
            on_busy();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Console view of pending harness interactions and pending group reminder approvals.
pub fn pending_view(context: &RuntimeContext) -> Result<Value, String> {
    let mut list = Vec::new();

    let interactions = crate::harness::interactions::pending_view(context);
    let interactions_ok = interactions.is_ok();
    if let Ok(Some(item)) = interactions {
        list.push(item);
    }

    let mut reminders_ok = false;
    if let Ok((approvals, mode)) = crate::schedule::ScheduleStore::new(context).visible_approvals() {
        if approvals.is_empty() {
            reminders_ok = true;
        } else if let Ok(cfg) = context.load_config_in_mode(mode) {
            reminders_ok = true;
            for approval in approvals {
                let tool_name = match approval.kind {
                    crate::schedule::ApprovalKind::Create => "reminder_create",
                    crate::schedule::ApprovalKind::Change => "reminder_change",
                };
                let message = crate::schedule::format_pending_approval_summary(&cfg, &approval);
                list.push(json!({
                    "key": approval.conversation,
                    "kind": "approval",
                    "toolName": tool_name,
                    "target": approval.conversation,
                    "message": message,
                    "requestId": approval.id,
                }));
            }
        }
    }

    if !interactions_ok && !reminders_ok {
        return Err("pending work is unavailable".into());
    }

    Ok(json!({
        "ok": true,
        "pending": list,
        "sources": {
            "interactions": interactions_ok,
            "reminders": reminders_ok,
        },
    }))
}

pub struct Hub {
    pub(crate) mailbox: Arc<crate::harness::interactions::Mailbox>,
}

impl Hub {
    pub fn start(context: &RuntimeContext) -> Result<Arc<Self>, String> {
        let hub = Arc::new(Self {
            mailbox: crate::harness::interactions::Mailbox::start(context)?,
        });
        context.write_atomic(RuntimeArea::Data, SNAPSHOT, b"[]")?;
        context.write_atomic(RuntimeArea::Data, OWNER, b"{}")?;
        Ok(hub)
    }
}
