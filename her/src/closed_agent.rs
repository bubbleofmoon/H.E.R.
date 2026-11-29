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

pub(crate) fn try_lock(context: &RuntimeContext) -> Result<Option<std::fs::File>, String> {
    match context.open_locked_file(RuntimeArea::Data, "locks/closed-agent.lock") {
        Ok(file) => Ok(Some(file)),
        Err(e) if e == "runtime file is already locked" => Ok(None),
        Err(e) => Err(format!("closed-agent interaction lock unavailable: {e}")),
    }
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
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Console view of pending harness interactions for the selected runtime.
pub fn pending_view(context: &RuntimeContext) -> Result<Value, String> {
    let mut list = Vec::new();
    if let Ok(Some(item)) = crate::harness::interactions::pending_view(context) {
        list.push(item);
    }
    Ok(json!({"pending": list}))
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
