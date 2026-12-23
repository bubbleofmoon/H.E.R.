use super::*;
use crate::settings::{HARNESS_DECISION_ROUTE, HARNESS_MODEL};

fn active_value(
    document: &Value,
    conn: Option<&Connection>,
    setting: &Setting,
) -> Result<Option<Value>, (u16, String)> {
    if let Some(conn) = conn {
        if let Some((text, _)) = stored_row(conn, setting.key)? {
            let value = serde_json::from_str::<Value>(&text)
                .map_err(|_| (503, STORAGE_ERROR.to_string()))?;
            return Ok(Some(value));
        }
    }
    Ok(setting.found_in(document).cloned())
}

fn snapshot(document: &Value, conn: Option<&Connection>) -> Result<(Value, String), (u16, String)> {
    let mut effective = json!({});
    for setting in [&HARNESS_ROUTES, &HARNESS_MODEL, &HARNESS_DECISION_ROUTE] {
        if let Some(value) = active_value(document, conn, setting)? {
            if !set_at(&mut effective, setting.pointer, value) {
                return Err((503, STORAGE_ERROR.to_string()));
            }
        }
    }

    let revisions = match conn {
        Some(conn) => edit_revision::snapshot(conn).map_err(|error| (503, error.into_message()))?,
        None => edit_revision::Snapshot::default(),
    };

    let mut digest = Sha256::new();
    digest.update(b"harness.routes.reset.v1");
    let encoded = serde_json::to_vec(&effective).map_err(|_| (503, STORAGE_ERROR.to_string()))?;
    digest.update((encoded.len() as u64).to_be_bytes());
    digest.update(encoded);
    for setting in [&HARNESS_ROUTES, &HARNESS_MODEL, &HARNESS_DECISION_ROUTE] {
        digest.update(setting.key.as_bytes());
        let revision = revisions.revision(setting.key);
        digest.update((revision.len() as u64).to_be_bytes());
        digest.update(revision.as_bytes());
    }

    Ok((effective, format!("{:x}", digest.finalize())))
}

pub(super) fn check(
    document: &Value,
    conn: &Connection,
    expected: &str,
) -> Result<(), (u16, String)> {
    if snapshot(document, Some(conn))?.1 == expected {
        Ok(())
    } else {
        Err((409, edit_revision::REVISION_CONFLICT.to_string()))
    }
}

fn preview_value(document: &Value, conn: Option<&Connection>) -> Result<Value, (u16, String)> {
    let (effective, route_revision) = snapshot(document, conn)?;
    let before = crate::harness::routes::chain(&effective);
    let repair_invalid_list = before.is_err()
        && matches!(HARNESS_ROUTES.found_in(&effective), Some(value) if !value.is_null());

    let mut after_doc = effective;
    if !set_at(&mut after_doc, HARNESS_ROUTES.pointer, Value::Null) {
        return Err((503, STORAGE_ERROR.to_string()));
    }
    let after = crate::harness::routes::chain(&after_doc);

    let before_count = before.as_ref().map_or(0, |chain| chain.len());
    let after_count = after.as_ref().map_or(0, |chain| chain.len());
    let loses_last_model = before_count > 0 && after_count == 0;

    let decision_effect = match crate::harness::decision::configured_route_id(&after_doc) {
        None => "unchanged",
        Some(id) => {
            let old = before
                .as_ref()
                .ok()
                .and_then(|chain| chain.iter().find(|route| route.id == id));
            let new = after
                .as_ref()
                .ok()
                .and_then(|chain| chain.iter().find(|route| route.id == id));
            match (old, new) {
                (Some(old), Some(new))
                    if old.model == new.model && old.protocol == new.protocol =>
                {
                    "unchanged"
                }
                (Some(_), Some(_)) => "changed-model",
                (Some(_), None) => "lost",
                (None, Some(_)) => "restored",
                (None, None) => "unchanged",
            }
        }
    };

    Ok(json!({
        "ok": true,
        "setting": "harness.routes",
        "routeRevision": route_revision,
        "beforeCount": before_count,
        "afterCount": after_count,
        "repairInvalidList": repair_invalid_list,
        "losesLastModel": loses_last_model,
        "decisionEffect": decision_effect,
    }))
}

fn preview_error((_status, message): (u16, String)) -> InspectError {
    InspectError::Fatal(message)
}

pub(crate) fn preview_route_reset(context: &RuntimeContext) -> Result<Value, (u16, String)> {
    let raw_doc =
        raw_config(context).map_err(|_| (503, "runtime config is unavailable".to_string()))?;
    read_store(context, |conn| match conn {
        None => {
            migration::require_live_store(context, &raw_doc, None).map_err(InspectError::Fatal)?;
            preview_value(&raw_doc, None).map_err(preview_error)
        }
        Some(conn) => read_snapshot_tx(conn, |tx| {
            migration::require_live_store(context, &raw_doc, Some(tx))
                .map_err(InspectError::Fatal)?;
            preview_value(&raw_doc, Some(tx)).map_err(preview_error)
        }),
    })
    .map_err(|message| (503, message))
}
