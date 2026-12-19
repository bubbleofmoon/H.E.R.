//! Content-free diagnostics from the selected runtime's committed receipts.
use super::extraction;
use crate::{harness::store::preparation, runtime::RuntimeContext, settings};
use serde_json::{json, Value};

/// Current global permission for preparation to initiate sharing. A scheduled
/// Digest and a particular conversation each have their own admission checks.
fn sharing(context: &RuntimeContext, cfg: &Value) -> Option<Value> {
    if let Some(reason) = extraction::preparation_block(cfg) {
        return Some(json!(reason));
    }
    if let Some(reason) = extraction::learning_block(cfg, false) {
        return Some(json!(reason));
    }
    if settings::DIGEST_DAILY_TOKEN_CAP.integer(cfg) == 0 {
        return Some(json!("digestBudget"));
    }
    let paused = crate::schedule::ScheduleStore::new(context)
        .paused_jobs()
        .ok()?;
    if paused
        .iter()
        .any(|job| matches!(job.as_str(), "memory-digest" | "memory-digest-check"))
    {
        return Some(json!("digestPaused"));
    }
    if crate::playbook::custom_digest_prompt(context)? {
        return Some(json!("customPrompt"));
    }
    Some(json!("eligible"))
}

pub(crate) fn work_coverage(context: &RuntimeContext, cfg: Option<&Value>) -> Value {
    let preparation = preparation::inspect(context);
    let counts = crate::memory::open_read_only_for_runtime(context)
        .ok()
        .and_then(|db| {
            db.busy_timeout(std::time::Duration::ZERO).ok()?;
            her_memory::digest_counts(&db, preparation.submissions.as_deref()).ok()
        });
    json!({
        "digest": counts.as_ref().map(|(digest, _)| digest),
        "joint": counts.as_ref().and_then(|(_, joint)| joint.as_ref()),
        "pendingPackets": preparation.pending,
        "lastPreparation": preparation.last,
        "sharing": cfg.and_then(|cfg| sharing(context, cfg)).unwrap_or_else(|| json!("unavailable")),
    })
}
