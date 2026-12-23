use super::*;
use crate::settings::{HARNESS_DECISION_ROUTE, HARNESS_MODEL};

const MEMBERS: [&Setting; 3] = [&HARNESS_ROUTES, &HARNESS_MODEL, &HARNESS_DECISION_ROUTE];

pub(super) fn contains(key: &str) -> bool {
    MEMBERS.iter().any(|setting| setting.key == key)
}

fn active_value(document: &Value, conn: Option<&Connection>, setting: &Setting) -> Result<Option<Value>, (u16, String)> {
    if let Some(conn) = conn {
        if let Some((text, _)) = stored_row(conn, setting.key)? {
            let value = serde_json::from_str::<Value>(&text)
                .map_err(|_| (503, STORAGE_ERROR.to_string()))?;
            return Ok(Some(value));
        }
    }
    Ok(setting.found_in(document).cloned())
}

fn route_digest(effective: &Value, versions: &edit_revision::Snapshot) -> Result<String, (u16, String)> {
    let mut digest = Sha256::new();
    digest.update(b"harness.routes.reset.v1");
    let encoded = serde_json::to_vec(effective).map_err(|_| (503, STORAGE_ERROR.to_string()))?;
    digest.update((encoded.len() as u64).to_be_bytes());
    digest.update(encoded);
    for setting in MEMBERS {
        digest.update(setting.key.as_bytes());
        let revision = versions.revision(setting.key);
        digest.update((revision.len() as u64).to_be_bytes());
        digest.update(revision.as_bytes());
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn effective_group(document: &Value, conn: Option<&Connection>) -> Result<Value, (u16, String)> {
    let mut effective = json!({});
    for setting in MEMBERS {
        if let Some(value) = active_value(document, conn, setting)? {
            if !set_at(&mut effective, setting.pointer, value) {
                return Err((503, STORAGE_ERROR.to_string()));
            }
        }
    }
    Ok(effective)
}

pub(super) fn revision(document: &Value, versions: &edit_revision::Snapshot) -> Result<String, (u16, String)> {
    route_digest(&effective_group(document, None)?, versions)
}

fn snapshot(document: &Value, conn: Option<&Connection>) -> Result<(Value, String), (u16, String)> {
    let effective = effective_group(document, conn)?;
    let revisions = match conn {
        Some(conn) => edit_revision::snapshot(conn).map_err(|error| (503, error.into_message()))?,
        None => edit_revision::Snapshot::default(),
    };
    let route_revision = route_digest(&effective, &revisions)?;
    Ok((effective, route_revision))
}

pub(super) fn check(document: &Value, conn: &Connection, expected: &str) -> Result<(), (u16, String)> {
    if snapshot(document, Some(conn))?.1 == expected {
        Ok(())
    } else {
        Err((409, edit_revision::REVISION_CONFLICT.to_string()))
    }
}

struct Consequences {
    before_count: usize,
    after_count: usize,
    repair_invalid_list: bool,
    loses_last_model: bool,
    decision_effect: &'static str,
    decision_missing: bool,
}

fn consequences(before_doc: &Value, after_doc: &Value) -> Consequences {
    let before = crate::harness::routes::chain(before_doc);
    let after = crate::harness::routes::chain(after_doc);
    let before_count = before.as_ref().map_or(0, |chain| chain.len());
    let after_count = after.as_ref().map_or(0, |chain| chain.len());
    let before_route = before.as_ref().ok().and_then(|chain| {
        crate::harness::decision::configured_route_id(before_doc)
            .and_then(|id| chain.iter().find(|route| route.id == id))
    });
    let after_route = after.as_ref().ok().and_then(|chain| {
        crate::harness::decision::configured_route_id(after_doc)
            .and_then(|id| chain.iter().find(|route| route.id == id))
    });
    let decision_effect = match (before_route, after_route) {
        (Some(old), Some(new)) if old.model == new.model && old.protocol == new.protocol => "unchanged",
        (Some(_), Some(_)) => "changed-model",
        (Some(_), None) => "lost",
        (None, Some(_)) => "restored",
        (None, None) => "unchanged",
    };
    let decision_missing =
        crate::harness::decision::configured_route_id(after_doc).is_some() && after_route.is_none();
    Consequences {
        before_count,
        after_count,
        repair_invalid_list: before.is_err()
            && matches!(HARNESS_ROUTES.found_in(before_doc), Some(value) if !value.is_null()),
        loses_last_model: before_count > 0 && after_count == 0,
        decision_effect,
        decision_missing,
    }
}

fn proposed_document(effective: &Value, changes: &[(&'static Setting, Value)]) -> Result<Value, (u16, String)> {
    let mut document = effective.clone();
    for (setting, value) in changes {
        if !set_at(&mut document, setting.pointer, value.clone()) {
            return Err((503, STORAGE_ERROR.to_string()));
        }
    }
    Ok(document)
}

fn validate_routes(document: &Value) -> Result<(), (u16, String)> {
    if matches!(HARNESS_ROUTES.found_in(document), Some(value) if !value.is_null()) {
        crate::harness::routes::chain(document)
            .map_err(|_| (400, "harness.routes is not a valid route list".to_string()))?;
    }
    Ok(())
}

fn normalize_changes(settings: &serde_json::Map<String, Value>) -> Result<Vec<(&'static Setting, Value)>, (u16, String)> {
    if settings.is_empty() {
        return Err((400, "at least one route setting is required".to_string()));
    }
    if !settings.keys().all(|key| contains(key)) {
        return Err((400, "only route settings may be changed".to_string()));
    }
    let mut changes: Vec<(&'static Setting, Value)> = Vec::with_capacity(settings.len());
    for setting in MEMBERS {
        if let Some(raw) = settings.get(setting.key) {
            let value = setting
                .normalize(raw)
                .ok_or_else(|| (400, format!("invalid value for {}", setting.key)))?;
            changes.push((setting, value));
        }
    }
    Ok(changes)
}

fn proposal_revision(route_revision: &str, changes: &[(&'static Setting, Value)]) -> Result<String, (u16, String)> {
    let mut digest = Sha256::new();
    digest.update(b"harness.routes.proposal.v1");
    digest.update((route_revision.len() as u64).to_be_bytes());
    digest.update(route_revision.as_bytes());
    digest.update((changes.len() as u64).to_be_bytes());
    for (setting, value) in changes {
        digest.update((setting.key.len() as u64).to_be_bytes());
        digest.update(setting.key.as_bytes());
        let encoded = serde_json::to_vec(value).map_err(|_| (503, STORAGE_ERROR.to_string()))?;
        digest.update((encoded.len() as u64).to_be_bytes());
        digest.update(encoded);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn preview_value(document: &Value, conn: Option<&Connection>) -> Result<Value, (u16, String)> {
    let (effective, route_revision) = snapshot(document, conn)?;
    let mut after_doc = effective.clone();
    if !set_at(&mut after_doc, HARNESS_ROUTES.pointer, Value::Null) {
        return Err((503, STORAGE_ERROR.to_string()));
    }
    let c = consequences(&effective, &after_doc);
    Ok(json!({
        "ok": true,
        "setting": "harness.routes",
        "routeRevision": route_revision,
        "beforeCount": c.before_count,
        "afterCount": c.after_count,
        "repairInvalidList": c.repair_invalid_list,
        "losesLastModel": c.loses_last_model,
        "decisionEffect": c.decision_effect,
    }))
}

fn read_routes<T>(
    context: &RuntimeContext,
    inspect: impl Fn(&Value, Option<&Connection>) -> Result<T, (u16, String)>,
) -> Result<T, (u16, String)> {
    let raw_doc = raw_config(context)
        .map_err(|_| (503, "runtime config is unavailable".to_string()))?;
    read_store(context, |conn| match conn {
        None => {
            migration::require_live_store(context, &raw_doc, None).map_err(InspectError::Fatal)?;
            Ok(inspect(&raw_doc, None))
        }
        Some(conn) => read_snapshot_tx(conn, |tx| {
            migration::require_live_store(context, &raw_doc, Some(tx)).map_err(InspectError::Fatal)?;
            Ok(inspect(&raw_doc, Some(tx)))
        }),
    })
    .map_err(|message| (503, message))?
}

pub(crate) fn preview_route_reset(context: &RuntimeContext) -> Result<Value, (u16, String)> {
    read_routes(context, preview_value)
}

fn assess(
    context: &RuntimeContext,
    changes: &[(&'static Setting, Value)],
    expected: &str,
) -> Result<(String, Consequences), (u16, String)> {
    read_routes(context, |document, conn| {
        let (effective, route_revision) = snapshot(document, conn)?;
        if route_revision != expected {
            return Err((409, edit_revision::REVISION_CONFLICT.to_string()));
        }
        let after_doc = proposed_document(&effective, changes)?;
        validate_routes(&after_doc)?;
        Ok((proposal_revision(expected, changes)?, consequences(&effective, &after_doc)))
    })
}

pub(crate) fn preview_route_changes(
    context: &RuntimeContext,
    settings: &serde_json::Map<String, Value>,
    expected: &str,
) -> Result<Value, (u16, String)> {
    let (proposal_rev, c) = assess(context, &normalize_changes(settings)?, expected)?;
    Ok(json!({
        "ok": true,
        "routeRevision": expected,
        "proposalRevision": proposal_rev,
        "beforeCount": c.before_count,
        "afterCount": c.after_count,
        "repairInvalidList": c.repair_invalid_list,
        "losesLastModel": c.loses_last_model,
        "decisionEffect": c.decision_effect,
        "decisionMissing": c.decision_missing,
    }))
}

pub(crate) fn apply_route_changes(
    context: &RuntimeContext,
    settings: &serde_json::Map<String, Value>,
    expected: &str,
    proposal: &str,
) -> Result<Value, (u16, String)> {
    let changes = normalize_changes(settings)?;
    let (proposal_rev, _) = assess(context, &changes, expected)?;
    if proposal != proposal_rev {
        return Err((409, "route proposal is stale or invalid".to_string()));
    }
    let applied = store_batch(
        context,
        &changes,
        "administrator",
        "console",
        Some(EditGuard::RouteGroup(expected)),
    )?;
    let applied = applied
        .into_iter()
        .map(|(setting, item)| {
            json!({
                "setting": setting.key,
                "changed": item.changed,
                "revision": item.revision,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "ok": true,
        "proposalRevision": proposal_rev,
        "applied": applied,
    }))
}

fn undo_proof(
    document: &Value,
    conn: &Connection,
    entry: i64,
    setting: &Setting,
    restored: Option<&Value>,
) -> Result<(Value, String), (u16, String)> {
    let (effective, route_revision) = snapshot(document, Some(conn))?;
    let mut digest = Sha256::new();
    digest.update(b"harness.routes.undo.v1");
    digest.update(route_revision.as_bytes());
    digest.update(setting.key.as_bytes());
    digest.update(entry.to_be_bytes());
    if let Some(value) = restored {
        let encoded =
            serde_json::to_vec(value).map_err(|_| (503, STORAGE_ERROR.to_string()))?;
        digest.update([1u8]);
        digest.update((encoded.len() as u64).to_be_bytes());
        digest.update(encoded);
    } else {
        digest.update([0u8]);
    }
    Ok((effective, format!("{:x}", digest.finalize())))
}

pub(crate) fn preview_route_undo(
    context: &RuntimeContext,
    entry: i64,
) -> Result<Value, (u16, String)> {
    read_routes(context, |document, conn| {
        let conn = conn.ok_or((404, UNKNOWN_ENTRY_ERROR.to_string()))?;
        let (scope, key, source, old_text, new_text) = fetch_history_entry(conn, entry)?;
        let setting = MEMBERS
            .iter()
            .find(|setting| setting.key == key)
            .ok_or((409, NOT_UNDOABLE_ERROR.to_string()))?;
        if scope != "global" || source == "migration" {
            return Err((409, NOT_UNDOABLE_ERROR.to_string()));
        }
        let (_, restored) =
            checked_predecessor(conn, entry, setting, old_text.as_deref(), new_text.as_deref())?;
        let (before, route_revision) =
            undo_proof(document, conn, entry, setting, restored.as_ref())?;
        let mut after = before.clone();
        match restored.as_ref() {
            Some(value) => {
                if !set_at(&mut after, setting.pointer, value.clone()) {
                    return Err((503, STORAGE_ERROR.to_string()));
                }
            }
            None => remove_at(&mut after, setting.pointer),
        }
        validate_routes(&after)?;
        let c = consequences(&before, &after);
        Ok(json!({
            "ok": true,
            "setting": setting.key,
            "entry": entry,
            "routeRevision": route_revision,
            "beforeCount": c.before_count,
            "afterCount": c.after_count,
            "repairInvalidList": c.repair_invalid_list,
            "losesLastModel": c.loses_last_model,
            "decisionEffect": c.decision_effect,
            "decisionMissing": c.decision_missing,
        }))
    })
}

pub(super) fn check_undo(
    document: &Value,
    conn: &Connection,
    entry: i64,
    setting: &Setting,
    restored: Option<&Value>,
    expected: &str,
) -> Result<(), (u16, String)> {
    let (_, actual) = undo_proof(document, conn, entry, setting, restored)?;
    if actual != expected {
        return Err((409, ROUTE_CONFIRMATION_MISMATCH_ERROR.to_string()));
    }
    Ok(())
}
