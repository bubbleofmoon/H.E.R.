//! Both owner entry points require the exact acceptance and uninterrupted activation.

use super::{fail, find_persona_suggestion, ledger_entry_from_suggestion, manual, now, Failure};
use crate::evolution_ledger::{LedgerStatus, NewLedgerEntry};
use crate::evolution_store::{self, ManualDecisions};
use crate::persona::{self, Authority};
use crate::runtime::RuntimeContext;
use rusqlite::Transaction;
use serde_json::{json, Value};

struct Application<'a> {
    id: &'a str,
    persona: &'a str,
    token: &'a str,
    applied: u64,
    previous: u64,
}

fn missing() -> Failure {
    fail(
        409,
        "suggestion application proof is missing or inconsistent",
    )
}

impl<'a> Application<'a> {
    fn read(item: &'a Value) -> Result<Self, Failure> {
        let origin = match item["status"].as_str() {
            Some("approved") => "manual",
            Some("applied") if item["gateSummary"]["narrowed"] == true => "narrowed",
            Some("applied") => "auto",
            _ => return Err(fail(409, "suggestion is not in an undoable state")),
        };
        if item["applicationOrigin"] != origin
            || item["previousActiveVersion"] != item["baseVersion"]
        {
            return Err(missing());
        }
        Ok(Self {
            id: item["id"].as_str().ok_or_else(missing)?,
            persona: item["personaId"].as_str().ok_or_else(missing)?,
            token: item["applicationId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(missing)?,
            applied: item["appliedVersion"].as_u64().ok_or_else(missing)?,
            previous: item["previousActiveVersion"].as_u64().ok_or_else(missing)?,
        })
    }

    fn require_decision(&self, tx: &Transaction<'_>, item: &Value) -> Result<(), Failure> {
        let status = item["status"].as_str().ok_or_else(missing)?;
        let current = evolution_store::decision_row_tx(tx, self.id, self.persona, status)?;
        if current.as_ref() != Some(item) {
            return Err(fail(409, "suggestion decision changed"));
        }
        if !evolution_store::has_decision(tx, item)? {
            return Err(fail(
                409,
                "suggestion acceptance is missing or inconsistent",
            ));
        }
        Ok(())
    }
}

pub(super) fn eligible(tx: &Transaction<'_>, doc: &Value, item: &Value) -> Result<String, Failure> {
    let app = Application::read(item)?;
    app.require_decision(tx, item)?;
    persona::undo_target(doc, app.persona, app.token, app.applied, app.previous)
}

/// GET never retires a reservation. A retry of a pending Undo has to identify
/// the original application even when its library replacement is already visible.
pub(super) fn describe(tx: &Transaction<'_>, doc: &Value, item: &mut Value) -> Result<(), Failure> {
    let publishing = item["status"] == "publishing";
    let recovery = super::automatic::recovery_id(item)?;
    manual::display_pending(item);
    if let Some(receipt) = recovery {
        item["recoveryId"] = json!(receipt);
    }
    let (state, reason) = match item["status"].as_str() {
        Some("applied" | "approved") if publishing => ("uncertain", None),
        Some("applied" | "approved") => match eligible(tx, doc, item) {
            Ok(_) => ("eligible", None),
            Err((404 | 409, reason)) => ("unavailable", Some(reason)),
            Err(error) => return Err(error),
        },
        Some("reverted") if item["resolvedBy"] == "undo" => {
            if evolution_store::has_decision(tx, item)? {
                ("settled", None)
            } else {
                ("unknown", Some("撤销记录与账本不一致".to_owned()))
            }
        }
        _ => return Ok(()),
    };
    let active = item["personaId"]
        .as_str()
        .and_then(|id| persona::active_version_record(doc, id));
    item["currentVersion"] = active.map_or(Value::Null, |v| v["version"].clone());
    item["undoState"] = json!(state);
    if let Some(reason) = reason {
        item["undoReason"] = json!(reason);
    }
    Ok(())
}

fn reversal(item: &Value, token: &str, at: i64, name: &str) -> Value {
    let mut updated = item.clone();
    updated["status"] = json!("reverted");
    updated["resolvedBy"] = json!("undo");
    updated["undoneAt"] = json!(at);
    updated["undoId"] = json!(token);
    updated["restoredVersion"] = item["previousActiveVersion"].clone();
    updated["restoredName"] = json!(name);
    updated
}

/// Recovery may run after a different owner choice or deletion. Validate the
/// reserved decision and ledger against the original acceptance, not today's active version.
pub(super) fn verify_claim(
    tx: &Transaction<'_>,
    original: &Value,
    outcome: &Value,
    ledger: &NewLedgerEntry,
    token: &str,
) -> Result<(), Failure> {
    let app = Application::read(original).map_err(|_| manual::retry())?;
    let summary = ledger.gate_summary.as_ref().ok_or_else(manual::retry)?;
    let at = ledger.created_at_ms.ok_or_else(manual::retry)?;
    let name = outcome["restoredName"].as_str().ok_or_else(manual::retry)?;
    if token == app.token
        || ledger.version_before != Some(app.applied)
        || ledger.version_after != Some(app.previous)
        || summary["applicationId"] != app.token
        || summary["revertedDecision"] != evolution_store::decision_digest(outcome)?
        || *outcome != reversal(original, token, at, name)
        || !evolution_store::has_decision(tx, original)?
    {
        return Err(manual::retry());
    }
    Ok(())
}

fn response(doc: &Value, item: Value) -> Value {
    let current = item["personaId"]
        .as_str()
        .and_then(|id| persona::active_version_record(doc, id));
    json!({
        "ok":true, "id":item["id"], "personaId":item["personaId"], "personaName":item["restoredName"],
        "restoredVersion":item["restoredVersion"], "activeVersion":current.map(|v| v["version"].clone()),
        "suggestion":item
    })
}

pub(super) fn apply(
    context: &RuntimeContext,
    id: &str,
    expected: &str,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    drop(authority()?);
    let id = id.trim();
    if id.is_empty() {
        return Err(fail(400, "id is required"));
    }
    let Some(mut item) = find_persona_suggestion(context, id)? else {
        drop(authority()?);
        return Err(fail(404, "suggestion not found"));
    };
    manual::display_pending(&mut item);
    // Resolve any legacy route reads outside the writer and transaction.
    let prepared = Application::read(&item).map(|app| {
        let ledger = ledger_entry_from_suggestion(
            context,
            &item,
            LedgerStatus::Reverted,
            Some(app.applied),
            Some(app.previous),
            format!("undone by owner; rolled back to v{}", app.previous),
            Some(json!({"stage":"undo", "resolvedBy":"owner", "applicationId":app.token})),
        );
        (app, ledger)
    });
    let mut store = ManualDecisions::open(context)?;
    persona::with_library_writer(context, authority, |writer| {
        if item["id"] != id || item["applicationId"] != expected {
            return Err(missing());
        }
        manual::recover(&mut store, writer, None)?;
        // A lost reply or concurrent retry can already have settled this application.
        let completed = store.commit(|tx| {
            let Some(persona) = item["personaId"].as_str() else {
                return Err(missing());
            };
            let Some(current) = evolution_store::decision_row_tx(tx, id, persona, "reverted")?
            else {
                return Ok(None);
            };
            if current["resolvedBy"] != "undo"
                || current["applicationId"] != item["applicationId"]
                || current["undoId"].as_str().is_none_or(str::is_empty)
                || !evolution_store::has_decision(tx, &current)?
            {
                return Err(missing());
            }
            Ok(Some(current))
        })?;
        if let Some(settled) = completed {
            return Ok(response(&writer.doc, settled));
        }
        let (app, mut ledger) = prepared?;
        let name = persona::undo_target(
            &writer.doc,
            app.persona,
            app.token,
            app.applied,
            app.previous,
        )?;
        let token = crate::turn_ledger::mint_id("undo-");
        let at = now();
        let updated = reversal(&item, &token, at, &name);
        ledger.created_at_ms = Some(at);
        evolution_store::bind_decision(&updated, &mut ledger)?;
        let settled = manual::publish_decision(
            writer,
            &mut store,
            &item,
            updated,
            ledger,
            |tx| app.require_decision(tx, &item),
            |doc, _, _| {
                persona::select_version(&mut doc["personas"][app.persona], app.previous);
                Ok(token)
            },
        )?;
        Ok(response(&writer.doc, settled))
    })
}
