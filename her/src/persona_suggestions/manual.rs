//! Serialize the final owner decision, never the offline evaluation.
//! A reservation survives a crash between the SQLite and library commits.
//! Only this writer replaces the receipt, after resolving any earlier claim.

use super::{
    fail, find_persona_suggestion, ledger_entry_from_suggestion, now, save_suggestion_tx, Failure,
};
use crate::evolution_ledger::{LedgerStatus, NewLedgerEntry};
use crate::evolution_store::{
    insert_outcome_through, publishing_suggestion_tx, rejection_ceiling, ManualDecisions,
};
use crate::persona::{self, Authority, LibraryWriter};
use crate::runtime::RuntimeContext;
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, Deserialize)]
struct Publication {
    token: String,
    previous: Value,
    last_rejection: i64,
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
    ledger: NewLedgerEntry,
    last_rejection: i64,
) -> Result<(), Failure> {
    save_suggestion_tx(tx, item)?;
    insert_outcome_through(tx, ledger, last_rejection)?;
    Ok(())
}

/// A library receipt is written in the same atomic replacement as its version.
/// Ordinary edits preserve it, even if that version has since been pruned.
fn recover(tx: &Transaction<'_>, writer: &LibraryWriter<'_>) -> Result<Option<Value>, Failure> {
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
    // A missing file cannot prove that an interrupted write never happened.
    // A normal deletion of a persona retains the library and its receipt.
    if !writer.has_file {
        return Err(retry());
    }
    let receipt = &writer.doc["lastManualApproval"];
    if receipt == &claim.token {
        finalize(tx, &claim.approved, claim.ledger, claim.last_rejection)?;
        Ok(Some(claim.approved))
    } else if receipt == &claim.previous {
        // A missing first receipt is ambiguous if the candidate exists or
        // its original active version is no longer there.
        let entry = &writer.doc["personas"][&claim.ledger.target_id];
        if entry["activeVersion"] != row["baseVersion"]
            || entry["versions"].as_array().is_none_or(|versions| {
                versions.iter().any(|v| {
                    v["version"] == claim.approved["appliedVersion"]
                        && v["source"] == "manual-suggestion"
                })
            })
        {
            return Err(retry());
        }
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
                    let recovered = store.commit(|tx| {
                        require_exact(tx, &item)?;
                        recover(tx, writer)?.ok_or_else(retry)
                    })?;
                    let id = recovered["personaId"].as_str().ok_or_else(retry)?;
                    let superseded = recovered["status"] == "approved"
                        && writer.doc["personas"][id]["activeVersion"]
                            != recovered["appliedVersion"];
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
            store.commit(|tx| recover(tx, writer))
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

fn publish(
    writer: &mut LibraryWriter<'_>,
    store: &mut ManualDecisions,
    original: &Value,
    mut item: Value,
    mut ledger: NewLedgerEntry,
) -> Result<Value, Failure> {
    let base = original["baseVersion"].as_u64().ok_or_else(retry)?;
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
        require_exact(tx, original)?;
        let claim = Publication {
            token: crate::turn_ledger::mint_id("approval-"),
            previous: writer.doc["lastManualApproval"].clone(),
            last_rejection: rejection_ceiling(tx)?,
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
            finalize(tx, &claim.approved, claim.ledger, claim.last_rejection)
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
        let decided = now();
        item["resolvedAt"] = json!(decided);
        ledger.created_at_ms = Some(decided);
        if !gate.passed {
            store.commit(|tx| {
                require_exact(tx, original)?;
                finalize(tx, &item, ledger, i64::MAX)
            })?;
            return Err(fail(409, reason));
        }
        earlier = store.commit(|tx| recover(tx, writer))?;
        publish(writer, &mut store, original, item, ledger)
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
        finalize(tx, &item, ledger, i64::MAX)
    })?;
    Ok(json!({"ok":true, "id":item["id"], "suggestion":item}))
}
