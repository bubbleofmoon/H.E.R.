//! Global Reset commits the fence in conversations.db before replacing social
//! state. A retry may only finish the decision named by the existing marker.

use super::*;
use crate::conversation_state::{console_document_bytes, pending_clear_document, pending_reset};
use crate::inbound::{self, Journal, ResetCutoff};
use crate::turn_ledger::{self, GlobalResetSnapshot};

const CONFLICT: &str = "global reset evidence changed";
const UNAVAILABLE: &str = "global reset state unavailable";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GlobalResetOutcome {
    Installed { cleanup_pending: bool },
    RecoveredExisting { cleanup_pending: bool },
}

pub(crate) fn reset_all_v2(context: &RuntimeContext) -> Result<GlobalResetOutcome, SocialError> {
    let _lease = crate::restore::access_lease(context).map_err(SocialError::Unavailable)?;
    run(context, true)?.ok_or_else(|| SocialError::Unavailable(CONFLICT.into()))
}

fn writer(context: &RuntimeContext) -> Result<Option<std::fs::File>, String> {
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    let lease = crate::restore::writer_gate_shared(context)?;
    if crate::restore::recovery_pending(context) {
        return Err(crate::restore::RECOVERY_REASON.into());
    }
    Ok(lease)
}

pub(crate) fn recover_global_reset(context: &RuntimeContext) -> Result<(), String> {
    let _lease = writer(context)?;
    recover_global_reset_under_restore(context)
}

pub(crate) fn recover_global_reset_under_restore(context: &RuntimeContext) -> Result<(), String> {
    if pending_clear_document(context)
        .map_err(|_| UNAVAILABLE)?
        .get(PENDING_GLOBAL_RESET)
        .is_none()
    {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_RECOVERY_LOCK.take() {
        hook();
    }
    run(context, false).map(|_| ()).map_err(String::from)
}

fn snapshot(context: &RuntimeContext, _gate: &Gate) -> Result<Value, String> {
    let mut raw =
        pending_clear_document(&context.without_read_retries()).map_err(|_| UNAVAILABLE)?;
    // Use the same persistent view that console_document_bytes publishes.
    crate::conversation_state::strip_receipts(&mut raw);
    Ok(raw)
}

fn read(context: &RuntimeContext) -> Result<Value, String> {
    let gate = gate_acquire(context).map_err(|_| UNAVAILABLE)?;
    snapshot(context, &gate)
}

fn write(context: &RuntimeContext, gate: &Gate, next: &Value) -> Result<(), String> {
    context
        .write_social_once(gate, &console_document_bytes(next)?)
        .map_err(|_| UNAVAILABLE.into())
}

// Callers hold interaction throughout. Reads of other stores must finish
// before reacquiring social, and authority is only tried for publication.
fn publish(context: &RuntimeContext, expected: &Value, next: &Value) -> Result<(), String> {
    let gate = gate_acquire(context).map_err(|_| UNAVAILABLE)?;
    if snapshot(context, &gate)? != *expected {
        return Err(CONFLICT.into());
    }
    write(context, &gate, next)
}

fn validate_inventory(context: &RuntimeContext, doc: &SocialDocument) -> Result<(), String> {
    crate::harness::store::Store::live_sessions(context, doc.session_generations()?)?;
    Ok(())
}

fn prepare(context: &RuntimeContext, raw: &Value) -> Result<Value, String> {
    let doc = SocialDocument::from_value(raw.clone()).map_err(|_| UNAVAILABLE)?;
    validate_inventory(context, &doc)?;
    let floors = doc
        .conversations()
        .filter_map(|(key, conv)| {
            let floor = crate::harness::store::verbatim::projection_floor(&conv);
            (floor > 0).then(|| (key.to_owned(), floor))
        })
        .collect();
    let prior = turn_ledger::global_reset_snapshot(context)?;
    let prior_decision = match &prior.latest {
        Some((seq, epoch)) => json!({ "epoch":epoch, "seq":seq }),
        None => json!(false),
    };
    let (cutoff, journal_id, journal_file) = inbound::global_reset_boundary(context)
        .map_err(|_| "无法核对入站事件进度，尚未重置。请稍后重试。")?;
    let prior_root = raw["resetEpoch"].as_str().unwrap_or_default();
    let prefix = crate::conversation_state::bound_reset_prefix(
        prior_root,
        &prior,
        cutoff,
        &journal_id,
        journal_file.as_deref(),
    )?;
    let epoch = turn_ledger::mint_id(&prefix);
    let mut marked = raw.clone();
    marked[PENDING_GLOBAL_RESET] = json!({
        "resetEpoch": epoch,
        "resetAt": now_ms(),
        "boundaryV1": {
            "priorRoot": prior_root,
            "priorDecision": prior_decision,
            "priorGlobalSeq": prior.max_seq,
            "hadLedger": prior.had_ledger,
            "receiptCutoff": cutoff,
            "journalId": journal_id,
        }
    });
    if let Some(file) = journal_file {
        marked[PENDING_GLOBAL_RESET]["boundaryV1"]["journalFile"] = json!(file);
    }
    pending_reset(&marked)?;
    if let Err(error) = publish(context, raw, &marked) {
        if read(context)? == marked {
            publish(context, &marked, raw)?;
        }
        return Err(error);
    }
    // The caller verifies both success and failure against the same durable
    // snapshot. A returned SQLite error does not prove rollback.
    match turn_ledger::record_global_reset(context, &floors, &epoch, &prior) {
        Ok(_) => Ok(marked),
        Err(error) => {
            let current = turn_ledger::global_reset_snapshot(context)?;
            if prior.still_matches(&current) {
                publish(context, &marked, raw)?;
                return Err(error);
            }
            if current.latest.as_ref().is_some_and(|(_, id)| id == &epoch) {
                return Ok(marked);
            }
            Err(CONFLICT.into())
        }
    }
}

fn decision(
    raw: &Value,
    pending: &crate::conversation_state::PendingReset<'_>,
    current: &GlobalResetSnapshot,
) -> Result<Option<i64>, String> {
    let root = raw["resetEpoch"].as_str().unwrap_or_default();
    let installed = root == pending.epoch;
    if let Some((seq, epoch)) = &current.latest {
        if epoch == pending.epoch {
            if pending.boundary.as_ref().is_some_and(|prior| {
                *seq <= prior.ledger.max_seq || (!installed && root != prior.prior_root)
            }) {
                return Err(CONFLICT.into());
            }
            return Ok(Some(*seq));
        }
    }
    let rolled_back = match &pending.boundary {
        Some(prior) => root == prior.prior_root && prior.ledger.still_matches(current),
        None => match &current.latest {
            Some((_, epoch)) => epoch == root,
            None => root.is_empty() && current.max_seq == 0,
        },
    };
    if !installed && !pending.wiped && rolled_back {
        Ok(None)
    } else {
        Err(CONFLICT.into())
    }
}

fn replacement(cfg: &Value, mut doc: SocialDocument, epoch: &str) -> Value {
    let mut kept = serde_json::Map::new();
    for (key, conversation) in doc.conversations() {
        let previous = conversation.to_value();
        if [
            "stickerSendProtected",
            "stickerSendPending",
            "stickerCollectPending",
        ]
        .iter()
        .any(|f| {
            previous
                .get(*f)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        }) {
            let mut fresh = Conversation::new_with_config(cfg).to_value();
            preserve_reset_sticker_liabilities(&previous, &mut fresh);
            kept.insert(key.to_string(), fresh);
        }
    }
    doc.replace_all_with_reset(kept, epoch.to_owned());
    doc.into_value()
}

fn run(context: &RuntimeContext, requested: bool) -> Result<Option<GlobalResetOutcome>, SocialError> {
    use SocialError::{Storage, Unavailable};
    let interaction = crate::closed_agent::lock(context).map_err(Unavailable)?;
    let mut raw = read(context).map_err(Unavailable)?;
    // Another recovery pass may have finished while this one waited for interaction.
    // Leave any remaining history clear for the next step of the same pass.
    if !requested && raw.get(PENDING_GLOBAL_RESET).is_none() {
        return Ok(None);
    }
    if raw.get(PENDING_HISTORY_CLEAR).is_some()
        && (requested
            || pending_reset(&raw)
                .map_err(Unavailable)?
                .is_none_or(|m| !m.wiped))
    {
        return Err(Unavailable("history clear is still in progress".into()));
    }
    if requested && raw.get(PENDING_GLOBAL_RESET).is_none() {
        drain_pending_before_mutation(context, &interaction)?;
        raw = read(context).map_err(Unavailable)?;
        if raw.get(PENDING_HISTORY_CLEAR).is_some() {
            return Err(Unavailable("history clear is still in progress".into()));
        }
    }
    let cfg = context
        .load_config()
        .map_err(|_| Unavailable(UNAVAILABLE.into()))?;
    if raw.get(PENDING_GLOBAL_RESET).is_none() {
        raw = prepare(context, &raw).map_err(Unavailable)?;
    }
    let pending = pending_reset(&raw)
        .map_err(Unavailable)?
        .ok_or_else(|| Unavailable(CONFLICT.into()))?;
    let current = turn_ledger::global_reset_snapshot(context).map_err(Unavailable)?;
    let Some(seq) = decision(&raw, &pending, &current).map_err(Unavailable)? else {
        let mut prior = raw.clone();
        prior
            .as_object_mut()
            .ok_or_else(|| Storage(CONFLICT.into()))?
            .remove(PENDING_GLOBAL_RESET);
        publish(context, &raw, &prior).map_err(Storage)?;
        return if requested {
            Err(Unavailable("global reset rolled back".into()))
        } else {
            Ok(None)
        };
    };
    let epoch = pending.epoch;
    // Compare the verified decision with the root under interaction, before
    // publication. A prior replacement may have lost its wiped phase bit.
    let installed = raw["resetEpoch"].as_str() == Some(epoch);
    let cutoff = match &pending.boundary {
        Some(b) => match b.journal_id {
            Some("absent") => ResetCutoff::FirstUse(b.prior_root),
            Some(id) => ResetCutoff::Bound(b.receipt_cutoff, id, b.journal_file),
            None => ResetCutoff::Sequence(b.receipt_cutoff),
        },
        None => ResetCutoff::ReceivedAt(pending.at),
    };
    let mut marker = raw[PENDING_GLOBAL_RESET].clone();
    if !pending.wiped {
        let mut next = if installed {
            raw.clone()
        } else {
            let doc = SocialDocument::from_value(raw.clone()).map_err(SocialError::from_http)?;
            validate_inventory(context, &doc).map_err(Storage)?;
            replacement(&cfg, doc, epoch)
        };
        marker["wiped"] = json!(true);
        next[PENDING_GLOBAL_RESET] = marker.clone();
        publish(context, &raw, &next).map_err(Storage)?;
    }
    drop(interaction);

    let cleanup_pending = finish(context, &marker, epoch, seq, cutoff).map_err(Storage)?;
    Ok(Some(if installed {
        GlobalResetOutcome::RecoveredExisting { cleanup_pending }
    } else {
        GlobalResetOutcome::Installed { cleanup_pending }
    }))
}

#[cfg(test)]
thread_local! {
    pub(super) static LOSE_CLEANUP_ACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static BEFORE_RECOVERY_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static BEFORE_SETTLE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static BEFORE_HARNESS_SETTLE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// Return whether a live owner still needs to finish after all proofs pass.
fn finish(
    context: &RuntimeContext,
    marker: &Value,
    epoch: &str,
    seq: i64,
    cutoff: ResetCutoff<'_>,
) -> Result<bool, String> {
    #[cfg(test)]
    if let Some(hook) = BEFORE_SETTLE.take() {
        hook();
    }
    let interaction = crate::closed_agent::lock(context)?;
    let current = read(context)?;
    if current.get(PENDING_GLOBAL_RESET) != Some(marker) || current["resetEpoch"] != epoch {
        return Err(CONFLICT.into());
    }
    let verify = || {
        if turn_ledger::global_reset_snapshot(context)?
            .latest
            .is_some_and(|(n, id)| n == seq && id == epoch)
        {
            Ok(())
        } else {
            Err(CONFLICT.to_string())
        }
    };
    verify()?;
    cancel_ledger_turns_before(context, None, seq, "socialV2-reset").map_err(|_| UNAVAILABLE)?;
    Journal::open_for_global_reset(context, epoch, seq, cutoff)
        .and_then(|j| j.settle_for_global_reset(epoch, seq, cutoff, now_ms()))
        .map_err(|_| "仿真状态已重置，入站事件尚未处理完毕。请先刷新并核对会话。")?;
    drop(interaction);

    // A live turn owns its result until the handler has recorded any uncertain
    // effects. Probe every owner outside interaction and the store transactions.
    let turns = turn_ledger::global_reset_harness_turns(context, epoch, seq).map_err(|_| UNAVAILABLE)?;
    #[cfg(test)]
    if let Some(hook) = BEFORE_HARNESS_SETTLE.take() {
        hook();
    }
    let mut live = false;
    for turn in turns {
        if !crate::harness::resolve_global_reset(context, &turn).map_err(|_| UNAVAILABLE)? {
            live = true;
        }
    }

    // A second recovery may finish and a later reset may begin before cleanup.
    let _interaction = crate::closed_agent::lock(context)?;
    verify()?;
    inbound::verify_reset_receipt(context, epoch, seq, cutoff)?;
    let gate = gate_acquire(context).map_err(|_| UNAVAILABLE)?;
    let mut raw = snapshot(context, &gate)?;
    if raw.get(PENDING_GLOBAL_RESET) != Some(marker) || raw["resetEpoch"] != epoch {
        return Err(CONFLICT.into());
    }
    if live {
        // The reset and input settlement are durable. Keep the published marker
        // so maintenance can finish a late pause or a crashed owner's work.
        return Ok(true);
    }
    raw.as_object_mut()
        .ok_or(CONFLICT)?
        .remove(PENDING_GLOBAL_RESET);
    let result = write(context, &gate, &raw);
    #[cfg(test)]
    let result = if LOSE_CLEANUP_ACK.replace(false) && result.is_ok() {
        Err(UNAVAILABLE.into())
    } else {
        result
    };
    drop(gate);
    if let Err(error) = result {
        // A replacement can succeed before final path verification fails.
        // A missing marker alone is not proof that our cleanup committed.
        let installed = read(context)?;
        if installed.get(PENDING_GLOBAL_RESET).is_some() || installed["resetEpoch"] != epoch {
            return Err(error);
        }
        verify()?;
        inbound::verify_reset_receipt(context, epoch, seq, cutoff)?;
    }
    Ok(false)
}
