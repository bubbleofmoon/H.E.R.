//! A completed gate is input to a decision, never permission to activate by itself.

use super::*;
use crate::evolution_ledger::LedgerStatus;
use crate::evolution_store::{self, ManualDecisions};
use crate::persona::{self, Authority};
use crate::regression_gate::GateOutcome;
use rusqlite::Transaction;

fn limit(
    tx: &Transaction<'_>,
    id: &str,
    per_week: usize,
    at: i64,
) -> Result<Option<&'static str>, Failure> {
    if is_persona_auto_paused_tx(tx, id)? {
        Ok(Some("auto-paused"))
    } else if weekly_auto_applied_count_tx(tx, id, at - WEEK_MS)? >= per_week {
        Ok(Some("weeklyLimit"))
    } else {
        Ok(None)
    }
}

pub(super) fn settle(
    context: &RuntimeContext,
    original: &Value,
    base: &Value,
    gate: GateOutcome,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    let id = original["personaId"].as_str().ok_or_else(manual::retry)?;
    let conversation = original["conversation"]
        .as_str()
        .ok_or_else(manual::retry)?;
    let previous = original["baseVersion"].as_u64().ok_or_else(manual::retry)?;
    if original["status"] != "verifying"
        || original["mode"] != "auto"
        || gate.passed != gate.summary.passed
    {
        return Err(fail(
            409,
            "automatic decision requires a current evaluation",
        ));
    }
    let failure = (!gate.passed).then(|| {
        gate.summary
            .rejection_reason
            .as_deref()
            .unwrap_or("regression gate rejected candidate")
    });
    let mut item = original.clone();
    item["proposedText"] = json!(gate.final_proposed_text);
    item["patch"] = gate.final_patch;
    let mut summary = crate::regression_gate::gate_summary_json(&gate.summary);
    item["gateSummary"] = summary.clone();
    summary["stage"] = json!(if gate.passed {
        "auto"
    } else {
        "regression_gate"
    });
    summary["checker"] = original["checkerDecision"].clone();
    summary["evaluatedProposal"] = json!(evolution_store::decision_digest(original)?);
    let ledger = ledger_entry_from_suggestion(
        context,
        &item,
        if gate.passed {
            LedgerStatus::Accepted
        } else {
            LedgerStatus::Reverted
        },
        Some(previous),
        None,
        String::new(),
        Some(summary),
    );
    let mut store = ManualDecisions::open(context)?;
    let group_blocked = std::cell::Cell::new(false);
    let permission = || {
        let guard = authority()?;
        if conversation.starts_with("group:") {
            let (cfg, _) = persona::authority_config_now(&context.without_read_retries())?;
            group_blocked.set(crate::rules::no_group_rewrite_owner_or_persona_enabled(
                &cfg,
            ));
        }
        Ok(guard)
    };
    persona::with_library_writer(context, &permission, |writer| {
        manual::recover(&mut store, writer, None)?;
        if persona::effective_id_in_doc(&writer.doc, conversation).as_deref() != Some(id)
            || writer.doc["personas"][id]["selectionId"] != original["evaluationSelection"]
            || persona::active_version_record(&writer.doc, id).as_ref() != Some(base)
            || base["version"] != previous
            || persona::normalized_edit_mode(base) != "auto"
        {
            return Err(fail(
                409,
                "active Persona or assignment changed during evaluation",
            ));
        }
        let rules = persona::normalized_rules_or_default(base);
        if !rules["parts"]
            .as_array()
            .is_some_and(|parts| parts.contains(&item["part"]))
        {
            return Err(fail(
                409,
                "automatic edit is no longer allowed for this part",
            ));
        }
        let per_week = rules["perWeek"].as_u64().unwrap_or(3) as usize;
        let at = now();
        let drift = persona::baseline_version_for_drift(&writer.doc["personas"][id], at - MONTH_MS)
            .map(|v| text_drift_ratio(&v, &gate.final_candidate))
            .unwrap_or(0.0);
        let drift_blocked =
            gate.passed && rules["monthlyDriftPause"] != false && drift >= MONTHLY_DRIFT_CAP;
        let queued = store.commit(|tx| {
            manual::require_current(tx, original, &gate.summary)?;
            let reason = if group_blocked.get() {
                Some("group-rewrite-red-line")
            } else if drift_blocked {
                Some("monthlyDrift")
            } else {
                limit(tx, id, per_week, at)?
            };
            let Some(reason) = reason else {
                return Ok(false);
            };
            if matches!(reason, "monthlyDrift" | "weeklyLimit") {
                let detail = if reason == "monthlyDrift" {
                    format!(
                        "近 30 天人设文本漂移约 {}%，已达到 15% 暂停阈值",
                        (drift * 100.0).round()
                    )
                } else {
                    format!("本周自动修改已达上限（{per_week}）")
                };
                set_persona_auto_paused_tx(
                    tx,
                    id,
                    &json!({
                        "paused":true, "reason":reason, "detail":detail, "pausedAt":at,
                    }),
                )?;
            }
            item["status"] = json!("pending");
            item["queueReason"] = json!(reason);
            save_suggestion_tx(tx, &item)?;
            Ok(true)
        })?;
        if queued {
            return Ok(item);
        }
        let fingerprint = ledger.edit_fingerprint.clone();
        manual::publish_decision(
            writer,
            &mut store,
            original,
            item,
            ledger,
            |tx| {
                manual::require_current(tx, original, &gate.summary)?;
                if evolution_store::recently_rejected_in_tx(tx, id, &fingerprint)? {
                    return Err(fail(409, "the same edit was rejected during evaluation"));
                }
                if let Some(reason) = limit(tx, id, per_week, at)? {
                    return Err(fail(409, reason));
                }
                Ok(())
            },
            |doc, item, ledger| {
                let version =
                    persona::append_candidate(doc, id, previous, &item["patch"], "auto", failure)?;
                item["resolvedAt"] = json!(at);
                item["appliedVersion"] = json!(version);
                item["previousActiveVersion"] = json!(previous);
                ledger.created_at_ms = Some(at);
                let token = if let Some(reason) = failure {
                    let token = crate::turn_ledger::mint_id("failed-");
                    item["status"] = json!("reverted");
                    item["resolvedBy"] = json!("faithfulness");
                    item["failureId"] = json!(token);
                    item["faithfulnessReport"] = item["gateSummary"].clone();
                    ledger.version_after = Some(previous);
                    ledger.observed_outcome = format!(
                        "regression gate refused inactive v{version}, kept v{previous}: {reason}"
                    );
                    let evidence = ledger.gate_summary.as_mut().ok_or_else(manual::retry)?;
                    evidence["candidateVersion"] = json!(version);
                    evidence["revertedTo"] = json!(previous);
                    token
                } else {
                    let token = crate::turn_ledger::mint_id("activation-");
                    persona::record_activation(
                        &mut doc["personas"][id],
                        &token,
                        version,
                        previous,
                    )?;
                    item["status"] = json!("applied");
                    item["resolvedBy"] = json!("regression_gate");
                    item["applicationId"] = json!(token);
                    item["applicationOrigin"] = json!(if gate.summary.narrowed {
                        "narrowed"
                    } else {
                        "auto"
                    });
                    ledger.version_after = Some(version);
                    ledger.observed_outcome = if gate.summary.narrowed {
                        format!("auto-accepted after [iff] narrowing and activated as v{version}")
                    } else {
                        format!("auto-accepted by regression gate and activated as v{version}")
                    };
                    token
                };
                evolution_store::bind_decision(item, ledger)?;
                Ok(token)
            },
        )
    })
}

/// Only an unchanged verifying row proves that no publication was reserved.
/// A concurrent evaluator must still match that exact row before activation.
pub(super) fn hand_to_review(
    context: &RuntimeContext,
    original: &Value,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    drop(authority()?);
    let id = original["id"].as_str().ok_or_else(manual::retry)?;
    let mut store = manual::open_after_check(context, authority)?;
    {
        let _permission = authority()?;
        store.commit(|tx| {
            let mut row = load_suggestion_tx(tx, id)?.ok_or_else(manual::retry)?;
            if row != *original || row["status"] != "verifying" {
                return Err(fail(409, "suggestion evaluation changed"));
            }
            row["status"] = json!("pending");
            row["queueReason"] = json!("interrupted-evaluation");
            save_suggestion_tx(tx, &row)?;
            Ok(row)
        })
    }
}

pub(super) fn recovery_id(item: &Value) -> Result<Option<String>, Failure> {
    let evaluating = item["status"] == "verifying" && item.get("publication").is_none();
    let interrupted =
        item["status"] == "publishing" && item["publication"]["prior_status"] == "verifying";
    (evaluating || interrupted)
        .then(|| evolution_store::decision_digest(item))
        .transpose()
}

/// The owner may reconcile the sole outstanding evaluation after restart or
/// tool revocation. The displayed receipt identifies one exact row. Recovery
/// never calls the evaluator or performs an activation.
pub(crate) fn recover_automatic(
    context: &RuntimeContext,
    body: &Value,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    let id = body["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "id is required"))?;
    let receipt = body["recoveryId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail(400, "recoveryId is required"))?;
    drop(authority()?);
    let current = find_persona_suggestion(context, id);
    drop(authority()?);
    let item = current?.ok_or_else(|| fail(404, "suggestion not found"))?;
    if item["id"] != id || recovery_id(&item)?.as_deref() != Some(receipt) {
        return Err(fail(409, "suggestion evaluation changed"));
    }
    let result = if item["status"] == "verifying" {
        hand_to_review(context, &item, authority)?
    } else {
        let mut store = ManualDecisions::open(context)?;
        persona::with_library_writer(context, authority, |writer| {
            manual::recover(&mut store, writer, Some(&item))?.ok_or_else(manual::retry)
        })?
    };
    Ok(json!({"ok":true, "id":id, "status":result["status"]}))
}

/// A retry belongs to the admitted call, independently of the sequential ID.
/// Settle a visible replacement without repeating evaluation.
pub(super) fn resume(
    context: &RuntimeContext,
    key: Option<&str>,
    authority: Authority<'_>,
) -> Result<Option<Value>, Failure> {
    let doc = load_persona_suggestions_doc(context)?;
    let rows = doc["suggestions"].as_array().ok_or_else(manual::retry)?;
    if rows.iter().any(|row| row["status"] == "publishing") {
        manual::recover_previous(context, authority)?;
    }
    let Some(key) = key else {
        return Ok(None);
    };
    let Some(row) = rows.iter().find(|row| row["applicationRequest"] == key) else {
        return Ok(None);
    };
    let id = row["id"].as_str().ok_or_else(manual::retry)?;
    let item = if row["status"] == "verifying" {
        hand_to_review(context, row, authority)?
    } else {
        find_persona_suggestion(context, id)?.ok_or_else(manual::retry)?
    };
    if item["applicationRequest"] != key
        || matches!(item["status"].as_str(), Some("verifying" | "publishing"))
    {
        return Err(manual::retry());
    }
    response(context, &item, authority).map(Some)
}

/// No notice or response offers Undo on an unverified or superseded application.
pub(super) fn response(
    context: &RuntimeContext,
    item: &Value,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    let id = item["id"].as_str().ok_or_else(manual::retry)?;
    if item["status"] != "applied" {
        drop(authority()?);
        if item["status"] == "reverted" && item["resolvedBy"] == "faithfulness" {
            return Ok(json!({
                "ok":false, "approved":false, "status":"reverted", "id":id,
                "revertedTo":item["previousActiveVersion"], "reason":"忠实度校验未通过，候选版本未启用"
            }));
        }
        let paused = matches!(
            item["queueReason"].as_str(),
            Some("monthlyDrift" | "weeklyLimit" | "auto-paused")
        );
        return Ok(json!({
            "ok":true, "queued":item["status"]=="pending", "status":item["status"], "id":id,
            "reason":item["queueReason"], "autoPaused":paused, "pauseReason":item["queueReason"],
        }));
    }
    let mut store = ManualDecisions::open(context)?;
    let eligible = persona::with_library_writer(context, authority, |writer| {
        store.commit(|tx| match super::undo::eligible(tx, &writer.doc, item) {
            Ok(_) => Ok(true),
            Err((409 | 404, _)) => Ok(false),
            Err(error) => Err(error),
        })
    })?;
    let mut result = json!({
        "ok": true, "approved": true, "status":"applied", "id":id,
        "version":item["appliedVersion"], "narrowed":item["gateSummary"]["narrowed"],
        "gateSummary":item["gateSummary"], "undoAvailable":eligible,
    });
    if eligible {
        let token = item["applicationId"].as_str().ok_or_else(manual::retry)?;
        result["undoCommand"] = json!(format!("/persona undo {id}:{token}"));
    }
    Ok(result)
}
