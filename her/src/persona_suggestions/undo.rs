//! Both owner entry points require the exact acceptance and uninterrupted activation.

use super::{fail, find_persona_suggestion, ledger_entry_from_suggestion, now, Failure};
use crate::evolution_ledger::LedgerStatus;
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
        if !evolution_store::has_acceptance(tx, item)? {
            return Err(fail(
                409,
                "suggestion acceptance is missing or inconsistent",
            ));
        }
        Ok(())
    }
}

pub(super) fn apply(
    context: &RuntimeContext,
    id: &str,
    authority: Authority<'_>,
) -> Result<Value, Failure> {
    drop(authority()?);
    let id = id.trim();
    if id.is_empty() {
        return Err(fail(400, "id is required"));
    }
    let item =
        find_persona_suggestion(context, id)?.ok_or_else(|| fail(404, "suggestion not found"))?;
    let decision = Application::read(&item)?;
    if decision.id != id {
        return Err(missing());
    }
    let mut ledger = ledger_entry_from_suggestion(
        context,
        &item,
        LedgerStatus::Reverted,
        Some(decision.applied),
        Some(decision.previous),
        format!("undone by owner; rolled back to v{}", decision.previous),
        Some(json!({"stage":"undo", "resolvedBy":"owner", "applicationId":decision.token})),
    );
    let mut store = ManualDecisions::open(context)?;
    persona::with_library_writer(context, authority, |writer| {
        let name = persona::undo_target(
            &writer.doc,
            decision.persona,
            decision.token,
            decision.applied,
            decision.previous,
        )?;
        store.commit(|tx| decision.require_decision(tx, &item))?;
        let mut updated = item.clone();
        let at = now();
        updated["status"] = json!("reverted");
        updated["resolvedBy"] = json!("undo");
        updated["undoneAt"] = json!(at);
        ledger.created_at_ms = Some(at);
        persona::select_version(
            &mut writer.doc["personas"][decision.persona],
            decision.previous,
        );
        writer.publish()?;
        store.commit(|tx| {
            decision.require_decision(tx, &item)?;
            evolution_store::save_suggestion_tx(tx, &updated)?;
            evolution_store::insert_ledger_entry_in_tx(tx, ledger)?;
            Ok(())
        })?;
        Ok(json!({
            "ok":true, "id":id, "personaId":decision.persona, "personaName":name,
            "activeVersion":decision.previous, "suggestion":updated
        }))
    })
}
