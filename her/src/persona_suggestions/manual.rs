//! Serialize the final owner decision, never the offline evaluation.
//! A reservation survives a crash between the SQLite and library commits.
//! Only this writer replaces the receipt, after resolving any earlier claim.

use super::{
    fail, find_persona_suggestion, ledger_entry_from_suggestion, now, save_suggestion_tx, Failure,
};
use crate::evolution_ledger::{LedgerStatus, NewLedgerEntry};
use crate::evolution_store::{
    insert_outcome_with_id, publishing_suggestion_tx, rejection_ceiling, reserve_ledger_id_in_tx,
    ManualDecisions,
};
use crate::persona::{self, Authority, LibraryWriter};
use crate::runtime::RuntimeContext;
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize)]
struct Publication {
    token: String,
    previous: String,
    last_rejection: i64,
    ledger_id: String,
    approved: Value,
    ledger: NewLedgerEntry,
}

fn retry() -> Failure {
    fail(
        503,
        "暂时无法确认审批结果。请刷新建议列表，若仍显示待处理，请重试审批。",
    )
}

/// The list must allow retry without exposing an internal publication or ledger.
pub(super) fn display_pending(item: &mut Value) {
    if let Some(fields) = item.as_object_mut() {
        fields.remove("publication");
        if fields.get("status").is_some_and(|v| v == "publishing") {
            fields.insert("status".to_owned(), json!("pending"));
        }
    }
}

fn require_exact(tx: &Transaction<'_>, expected: &Value) -> Result<(), Failure> {
    let id = expected["id"].as_str().ok_or_else(retry)?;
    let expected_status = expected["status"].as_str().ok_or_else(retry)?;
    let persona_id = expected["personaId"].as_str().ok_or_else(retry)?;
    if crate::evolution_store::decision_row_tx(tx, id, persona_id, expected_status)?.as_ref()
        != Some(expected)
    {
        return Err(fail(409, "suggestion changed during approval"));
    }
    Ok(())
}

fn finalize(
    tx: &Transaction<'_>,
    item: &Value,
    ledger_id: Option<&str>,
    ledger: NewLedgerEntry,
    last_rejection: i64,
) -> Result<(), Failure> {
    save_suggestion_tx(tx, item)?;
    insert_outcome_with_id(tx, ledger_id, ledger, last_rejection)?;
    Ok(())
}

/// A library receipt is written in the same atomic replacement as its version.
/// Ordinary edits preserve it, even if that version has since been pruned.
fn recover(
    store: &mut ManualDecisions,
    writer: &LibraryWriter<'_>,
    expected: Option<&Value>,
) -> Result<Option<Value>, Failure> {
    if expected.is_none() && !store.has_publication()? {
        return Ok(None);
    }
    // A replacement may be visible despite an earlier directory sync failure.
    // Confirm durability under the writer gate, outside any database transaction.
    writer.sync_parent().map_err(|_| retry())?;
    store.commit(|tx| {
        if let Some(item) = expected {
            require_exact(tx, item)?;
        }
        recover_tx(tx, writer)
    })
}

fn recover_tx(tx: &Transaction<'_>, writer: &LibraryWriter<'_>) -> Result<Option<Value>, Failure> {
    let Some(mut row) = publishing_suggestion_tx(tx)? else {
        return Ok(None);
    };
    let payload = row
        .as_object_mut()
        .and_then(|o| o.remove("publication"))
        .ok_or_else(retry)?;
    let claim: Publication = serde_json::from_value(payload).map_err(|_| retry())?;
    if row["status"] != "publishing"
        || claim.token.is_empty()
        || claim.previous.is_empty()
        || claim.previous == claim.token
        || claim.ledger_id.is_empty()
        || claim.approved["id"] != row["id"]
        || claim.approved["personaId"] != row["personaId"]
        || claim.approved["status"] != "approved"
        || claim.ledger.suggestion_id.as_deref() != row["id"].as_str()
        || claim.ledger.target_id != row["personaId"]
        || claim.ledger.status != LedgerStatus::Accepted
        || claim.approved["previousActiveVersion"] != row["baseVersion"]
        || claim.approved["appliedVersion"].as_u64().is_none()
        || claim.approved["appliedVersion"].as_u64() != claim.ledger.version_after
        || claim.ledger.version_before != row["baseVersion"].as_u64()
    {
        return Err(retry());
    }
    let receipt = &writer.doc["lastManualApproval"];
    if receipt == &claim.token {
        finalize(
            tx,
            &claim.approved,
            Some(&claim.ledger_id),
            claim.ledger,
            claim.last_rejection,
        )?;
        Ok(Some(claim.approved))
    } else if receipt == &claim.previous {
        // Only an unpublished claim retains the exact prior receipt. Ordinary
        // persona edits and deletions preserve it even as the base changes.
        display_pending(&mut row);
        save_suggestion_tx(tx, &row)?;
        Ok(Some(row))
    } else {
        Err(retry())
    }
}

fn rebrief(context: &RuntimeContext, item: &Value) {
    if item["status"] == "approved" {
        if let Some(id) = item["personaId"].as_str() {
            persona::rebrief_persona_conversations(context, id);
        }
    }
}

/// The caller can distinguish completion of an interrupted approval from a
/// new decision. Never run the check or append another version in that case.
pub(super) fn read(
    context: &RuntimeContext,
    body: &Value,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    let id = body["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| fail(400, "id is required"))?;
    drop(authority()?);
    let item =
        find_persona_suggestion(context, id)?.ok_or_else(|| fail(404, "suggestion not found"))?;
    if item["id"] != id || (item["status"] != "publishing" && item.get("publication").is_some()) {
        return Err(retry());
    }
    match item["status"].as_str() {
        Some("pending") => Ok(item),
        Some("publishing") => {
            let mut store = ManualDecisions::open(context)?;
            let (recovered, superseded) =
                persona::with_library_writer(context, authority, |writer| {
                    let recovered = recover(&mut store, writer, Some(&item))?.ok_or_else(retry)?;
                    let id = recovered["personaId"].as_str().ok_or_else(retry)?;
                    let superseded = recovered["status"] == "approved"
                        && persona::active_version_record(&writer.doc, id).is_none_or(|record| {
                            record["version"].as_u64().is_none()
                                || record["version"] != recovered["appliedVersion"]
                        });
                    Ok((recovered, superseded))
                })?;
            rebrief(context, &recovered);
            if superseded {
                return Err(fail(
                    409,
                    "审批已生效，但该版本已不再启用。请刷新人设列表。",
                ));
            }
            Ok(recovered)
        }
        _ => Err(fail(409, "suggestion is not pending")),
    }
}

/// The cost budget counts previous accepted edits. Account for any
/// published round before scoring the next proposal, with no gates held
/// through evaluation. Settlement still checks for a concurrent publication.
pub(super) fn recover_previous(
    context: &RuntimeContext,
    authority: Authority<'_>,
) -> Result<(), Failure> {
    let mut store = ManualDecisions::open(context)?;
    if store.has_publication()? {
        let recovered = persona::with_library_writer(context, authority, |writer| {
            recover(&mut store, writer, None)
        })?;
        if let Some(item) = recovered {
            rebrief(context, &item);
        }
    }
    Ok(())
}

pub(super) fn response(item: Value) -> Value {
    json!({
        "ok": true,
        "id": item["id"],
        "personaId": item["personaId"],
        "activeVersion": item["appliedVersion"],
        "previousActiveVersion": item["previousActiveVersion"],
        "narrowed": item["gateSummary"]["narrowed"],
        "gateSummary": item["gateSummary"],
        "suggestion": item
    })
}

/// A competing accepted round can change the cost budget even if the owner
/// has since selected the same base version. Recheck inside the deciding write.
fn require_current(
    tx: &Transaction<'_>,
    original: &Value,
    gate: &crate::regression_gate::GateSummary,
) -> Result<(), Failure> {
    require_exact(tx, original)?;
    let target = original["personaId"].as_str().ok_or_else(retry)?;
    let rounds = crate::evolution_store::accepted_rounds(tx, target)?;
    let gain = gate.delta_gain.saturating_sub(gate.delta_hurt) as isize;
    if gate.cost_budget_tokens
        != crate::regression_gate::scoring::annealed_cost_budget(rounds, gain)
    {
        return Err(fail(409, "persona approval history changed concurrently"));
    }
    Ok(())
}

fn publish(
    writer: &mut LibraryWriter<'_>,
    store: &mut ManualDecisions,
    original: &Value,
    mut item: Value,
    mut ledger: NewLedgerEntry,
    gate: &crate::regression_gate::GateSummary,
) -> Result<Value, Failure> {
    let base = original["baseVersion"].as_u64().ok_or_else(retry)?;
    // Seed a positive receipt once, before the first reservation. Missing or
    // stripped metadata must never be mistaken for proof of non-publication.
    let previous = match writer.doc.get("lastManualApproval") {
        Some(Value::String(id)) if !id.is_empty() => {
            writer.sync_parent().map_err(|_| retry())?;
            id.clone()
        }
        None => {
            store.commit(|tx| require_current(tx, original, gate))?;
            let id = crate::turn_ledger::mint_id("approval-base-");
            writer.doc["lastManualApproval"] = json!(id);
            writer.publish().map_err(|_| retry())?;
            id
        }
        _ => return Err(retry()),
    };
    let (version, _) = persona::append_candidate(
        &mut writer.doc,
        &ledger.target_id,
        base,
        &item["patch"],
        "manual-suggestion",
        true,
    )?;
    item["appliedVersion"] = json!(version);
    item["previousActiveVersion"] = json!(base);
    ledger.version_after = Some(version);
    ledger.observed_outcome = format!("manually approved by owner as v{version}");
    let mut reserved = original.clone();
    reserved["status"] = json!("publishing");
    let claim = store.commit(|tx| {
        require_current(tx, original, gate)?;
        let claim = Publication {
            token: crate::turn_ledger::mint_id("approval-"),
            previous,
            last_rejection: rejection_ceiling(tx)?,
            ledger_id: reserve_ledger_id_in_tx(tx)?,
            approved: item,
            ledger,
        };
        reserved["publication"] = serde_json::to_value(&claim).map_err(|_| retry())?;
        save_suggestion_tx(tx, &reserved)?;
        Ok(claim)
    })?;

    // A failed write can still have replaced the file. Leave the claim intact
    // until a fresh authorized retry can inspect the actual library receipt.
    writer.doc["lastManualApproval"] = json!(claim.token);
    writer.publish().map_err(|_| retry())?;
    store
        .commit(|tx| {
            require_exact(tx, &reserved)?;
            finalize(
                tx,
                &claim.approved,
                Some(&claim.ledger_id),
                claim.ledger,
                claim.last_rejection,
            )
        })
        .map_err(|_| retry())?;
    Ok(claim.approved)
}

pub(super) fn settle(
    context: &RuntimeContext,
    original: &Value,
    base: &Value,
    gate: crate::regression_gate::GateOutcome,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    let mut item = original.clone();
    let mut summary = crate::regression_gate::gate_summary_json(&gate.summary);
    item["gateSummary"] = summary.clone();
    let reason = gate
        .summary
        .rejection_reason
        .as_deref()
        .unwrap_or("regression gate rejected manual approval");
    let (status, outcome) = if gate.passed {
        item["status"] = json!("approved");
        item["resolvedBy"] = json!("owner");
        item["proposedText"] = json!(gate.final_proposed_text);
        item["patch"] = gate.final_patch;
        (LedgerStatus::Accepted, String::new())
    } else {
        item["status"] = json!("rejected");
        item["resolvedBy"] = json!("regression_gate");
        item["rejectReason"] = json!(reason);
        (
            LedgerStatus::Rejected,
            format!("manual approval blocked by regression gate: {reason}"),
        )
    };
    summary["stage"] = json!("manual");
    summary["resolvedBy"] = item["resolvedBy"].clone();
    // Legacy proposals can require config and route reads. Do those before
    // reacquiring authority, never inside an evolution transaction.
    let mut ledger = ledger_entry_from_suggestion(
        context,
        &item,
        status,
        original["baseVersion"].as_u64(),
        None,
        outcome,
        Some(summary),
    );
    let mut store = ManualDecisions::open(context)?;
    let mut earlier = None;
    let result = persona::with_library_writer(context, authority, |writer| {
        if persona::active_version_record(&writer.doc, &ledger.target_id).as_ref() != Some(base) {
            return Err(fail(409, "persona active version changed concurrently"));
        }
        earlier = recover(&mut store, writer, None)?;
        let decided = now();
        item["resolvedAt"] = json!(decided);
        ledger.created_at_ms = Some(decided);
        if !gate.passed {
            store.commit(|tx| {
                require_current(tx, original, &gate.summary)?;
                finalize(tx, &item, None, ledger, i64::MAX)
            })?;
            return Err(fail(409, reason));
        }
        publish(writer, &mut store, original, item, ledger, &gate.summary)
    });
    if let Some(item) = earlier {
        rebrief(context, &item);
    }
    let item = result?;
    rebrief(context, &item);
    Ok(response(item))
}

pub(super) fn reject(
    context: &RuntimeContext,
    body: &Value,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    let original = read(context, body, authority)?;
    if original["status"] != "pending" {
        return Err(fail(409, "suggestion is not pending"));
    }
    let reason = body["reason"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut item = original.clone();
    item["status"] = json!("rejected");
    item["resolvedBy"] = json!("owner");
    if let Some(reason) = reason {
        item["rejectReason"] = json!(reason);
    }
    let mut ledger = ledger_entry_from_suggestion(
        context,
        &item,
        LedgerStatus::Rejected,
        item["baseVersion"].as_u64(),
        None,
        reason.unwrap_or("manually rejected by owner").to_owned(),
        Some(json!({"stage":"manual","resolvedBy":"owner"})),
    );
    let mut store = ManualDecisions::open(context)?;
    let _authority = authority()?;
    let decided = now();
    item["resolvedAt"] = json!(decided);
    ledger.created_at_ms = Some(decided);
    store.commit(|tx| {
        require_exact(tx, &original)?;
        finalize(tx, &item, None, ledger, i64::MAX)
    })?;
    Ok(json!({"ok":true, "id":item["id"], "suggestion":item}))
}
