//! Settings console JSON routes (`GET /api/settings`, `GET /api/settings/history`,
//! `POST /api/settings/set`, `POST /api/settings/reset`, `POST /api/settings/undo`). Mounted behind the console front
//! (Host, credential, JSON and Origin checks, request audit); the registry, validation, the store and its history live
//! in `settings.rs` and `settings/`. The conversation scope's JSON routes (#218) are in
//! `console_settings/conversation.rs`; the model route list (#162, `GET /api/settings/models`) in
//! `console_settings/models.rs`. The V3 SPA renders these views at `/settings`, `/conversations`, and `/models`.

mod conversation;
mod models;

use crate::console_front::AdminCaller;
use crate::runtime::RuntimeContext;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const JSON_TYPE: &str = "application/json; charset=utf-8";

pub fn is_route(path: &str) -> bool {
    path == "/api/settings" || path.starts_with("/api/settings/")
}

/// Settings writes hold the configuration gate through the store commit and credential recheck.
pub fn route(
    caller: AdminCaller<'_>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &str,
) -> (u16, &'static str, String, Option<crate::config_tx::ConfigDiff>) {
    let context = caller.context();
    let result = match (method, path) {
        ("GET", "/api/settings") => crate::settings::view(context),
        ("GET", "/api/settings/conversations") => conversation::list(context),
        ("GET", "/api/settings/models") => models::list(context),
        ("GET", "/api/settings/history") => history(context, query),
        ("POST", "/api/settings/set") => set(caller, body),
        ("POST", "/api/settings/schedule") => schedule(caller, body),
        ("POST", "/api/settings/routes/preview") => route_change(caller, body, false),
        ("POST", "/api/settings/routes/apply") => route_change(caller, body, true),
        ("POST", "/api/settings/routes/reset-preview") => reset_preview(caller, body),
        ("POST", "/api/settings/routes/undo-preview") => undo_preview(caller, body),
        ("POST", "/api/settings/reset") => reset(caller, body),
        ("POST", "/api/settings/undo") => undo(caller, body),
        ("POST", "/api/settings/conversation/set") => conversation::set(caller, body),
        ("POST", "/api/settings/conversation/reset") => conversation::reset(caller, body),
        _ => Err((404, "unknown settings route".to_string())),
    };
    match result {
        Ok(mut value) => {
            if matches!(method, "POST")
                && matches!(
                    path,
                    "/api/settings/set" | "/api/settings/reset" | "/api/settings/undo"
                )
                && value["setting"] == crate::settings::HARNESS_ROUTES.key
            {
                models::redact_route_settings(context, &mut value);
            }
            (200, JSON_TYPE, value.to_string(), None)
        }
        Err((status, message)) => {
            let (status, ctype, body) = failure(status, &message);
            (status, ctype, body, None)
        }
    }
}

/// The members of a JSON object body, refused when it names any member but `allowed`.
fn body_fields(body: &str, allowed: &[&str]) -> Result<Map<String, Value>, (u16, String)> {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(body) else {
        return Err((400, "body must be a JSON object".to_string()));
    };
    if fields.keys().any(|name| !allowed.contains(&name.as_str())) {
        return Err((400, "unknown settings field".to_string()));
    }
    Ok(fields)
}

/// The `setting` member, a string.
fn setting_field(fields: &Map<String, Value>) -> Result<&str, (u16, String)> {
    fields.get("setting").and_then(Value::as_str).ok_or((400, "setting is required".to_string()))
}

fn applied_reply(setting: &str, applied: crate::settings::Applied) -> Value {
    let mut reply = json!({
        "ok": true,
        "setting": setting,
        "value": applied.value,
        "revision": applied.revision,
        "changed": applied.changed,
    });
    if crate::settings::find(setting).is_some_and(|setting| setting.secret) {
        reply["isSet"] = reply.as_object_mut().and_then(|fields| fields.remove("value")).unwrap_or(Value::Null);
    }
    reply
}

fn attach_removed_decision_route_warning(
    context: &RuntimeContext,
    removed_id: &str,
    reply: &mut Value,
) {
    #[cfg(test)]
    assert!(
        context
            .open_locked_file(crate::runtime::RuntimeArea::Data, "locks/social-v2.lock")
            .is_ok(),
        "locks/social-v2.lock must be released before removed-route warning redaction runs"
    );
    let shown_id = match crate::settings::route_redaction_material(context) {
        Ok((keys, hashes)) => {
            crate::harness::routes::redact_credentials_and_hashes(removed_id, &keys, &hashes)
        }
        Err(_) => "[REDACTED]".to_string(),
    };
    reply["warnings"] = json!([format!(
        "harness.decision.route references removed route '{shown_id}'; decision calls are inactive until restored or updated"
    )]);
}

/// #154: the request's `confirm` (`settings::confirm_field`) and the confirmation a change of `setting` needs
/// (`settings::check_confirmation`): 409 for a security setting without `"confirm": true`, before anything is written.
/// An unknown setting needs none here (the change itself answers 400 or 404).
fn confirmed(fields: &Map<String, Value>, setting: Option<&crate::settings::Setting>) -> Result<(), (u16, String)> {
    let confirm = crate::settings::confirm_field(&Value::Object(fields.clone()))?;
    crate::settings::check_confirmation(confirm, setting.as_slice())
}

/// The registry setting history entry `entry` changes, for the undo's confirmation. Every failure of the look is the
/// error (404: no such entry yet, 409: its setting is no longer in the registry, 503: a store that cannot be read right
/// now); `undo` decides what each lets through.
fn entry_setting(context: &RuntimeContext, entry: i64) -> Result<&'static crate::settings::Setting, (u16, String)> {
    let previewed = crate::settings::preview(context, &crate::settings::Change::Undo { entry })?;
    previewed.first().map(|(setting, _)| *setting).ok_or((503, "the settings entry cannot be read".to_string()))
}

// Test seam: runs on this thread right after the undo's first look at its entry, so a test can create the entry the
// look did not find.
#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_UNDO_LOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

/// `{"setting": <registry key>, "value": <value>}`, plus `"confirm": true` for a security setting.
/// A change of an access setting revokes like a whitelist write
/// (`config_tx::commit_access_setting_change`).
fn access_change(
    context: &RuntimeContext,
    authority: crate::persona::Authority<'_>,
    change: &crate::settings::Change<'_>,
    commit: impl FnOnce() -> Result<Value, (u16, String)>,
) -> Result<Value, (u16, String)> {
    crate::config_tx::commit_access_setting_change(context, authority, change, commit)
}

/// A revision is an opaque identifier from the checked settings view.
fn expected_revision(fields: &Map<String, Value>) -> Result<Option<&str>, (u16, String)> {
    revision_field(fields, "expectedRevision")
}

fn revision_field<'a>(fields: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, (u16, String)> {
    match fields.get(key) {
        None => Ok(None),
        Some(Value::String(value))
            if value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) =>
        {
            Ok(Some(value.as_str()))
        }
        Some(_) => Err((
            400,
            format!("{key} must be a settings edit revision"),
        )),
    }
}

fn set(caller: AdminCaller<'_>, body: &str) -> Result<Value, (u16, String)> {
    let context = caller.context();
    let fields = body_fields(
        body,
        &[
            "setting",
            "value",
            "confirm",
            "expectedEndpoint",
            "expectedRevision",
        ],
    )?;
    let setting = setting_field(&fields)?;
    let value = fields.get("value").ok_or((400, "value is required".to_string()))?;
    let expected_endpoint = match fields.get("expectedEndpoint") {
        None => None,
        Some(Value::String(exp)) if setting == crate::settings::HARNESS_API_KEY.key => {
            Some(exp.as_str())
        }
        Some(Value::String(_)) => {
            return Err((400, "expectedEndpoint is only valid for model endpoint credentials".to_string()));
        }
        Some(_) => {
            return Err((400, "expectedEndpoint must be a string".to_string()));
        }
    };
    let revision = expected_revision(&fields)?;
    let found = crate::settings::find(setting);
    confirmed(&fields, found)?;
    let removed_decision_route = std::cell::RefCell::new(None);
    let commit = || -> Result<Value, (u16, String)> {
        let mut applied = crate::settings::apply_checked(
            context,
            setting,
            value,
            "administrator",
            "console",
            crate::settings::WriteChecks {
                endpoint: expected_endpoint,
                revision,
            },
        )?;
        *removed_decision_route.borrow_mut() = applied.removed_decision_route.take();
        Ok(applied_reply(setting, applied))
    };
    let mut reply = if found.is_some_and(|found| found.access()) {
        let change = crate::settings::Change::Set { key: setting, value };
        caller.with_authority(|authority| access_change(context, authority, &change, commit))?
    } else {
        caller.with_authority(|authority| {
            crate::config_tx::commit_setting_write(context, authority, commit)
        })?
    };
    if let Some(removed_id) = removed_decision_route.into_inner() {
        attach_removed_decision_route_warning(context, &removed_id, &mut reply);
    }
    Ok(reply)
}

fn route_change(caller: AdminCaller<'_>, body: &str, apply: bool) -> Result<Value, (u16, String)> {
    let keys: &[&str] = if apply {
        &["settings", "expectedRevision", "confirm", "proposalRevision"]
    } else {
        &["settings", "expectedRevision"]
    };
    let fields = body_fields(body, keys)?;
    let settings = fields.get("settings").and_then(Value::as_object)
        .ok_or((400, "settings must be a JSON object".to_string()))?;
    let expected = expected_revision(&fields)?
        .ok_or((400, "expectedRevision is required".to_string()))?;
    let proof = if apply {
        if fields.get("confirm").and_then(Value::as_bool) != Some(true) {
            return Err((400, "confirm must be true for a route apply".to_string()));
        }
        Some(revision_field(&fields, "proposalRevision")?
            .ok_or((400, "proposalRevision is required".to_string()))?)
    } else {
        None
    };
    let context = caller.context();
    caller.with_authority(|authority| {
        crate::config_tx::commit_setting_write(context, authority, || match proof {
            Some(proof) => crate::settings::apply_route_changes(context, settings, expected, proof),
            None => crate::settings::preview_route_changes(context, settings, expected),
        })
    })
}

/// `{"settings": {"memory.digest.time": ..., "backup.time": ..., "memory.digest.checkMinute": ...}}`:
/// validates and commits multiple schedule timing settings in one store transaction so a 3-way collision
/// can be repaired atomically without intermediate 409 failures.
fn schedule(caller: AdminCaller<'_>, body: &str) -> Result<Value, (u16, String)> {
    let context = caller.context();
    let fields = body_fields(body, &["settings"])?;
    let settings = fields
        .get("settings")
        .and_then(Value::as_object)
        .filter(|map| !map.is_empty())
        .ok_or((400, "settings must be a non-empty JSON object".to_string()))?;
    let updates: Vec<(&str, &Value)> =
        settings.iter().map(|(key, value)| (key.as_str(), value)).collect();
    caller.with_authority(|authority| {
        crate::config_tx::commit_setting_write(context, authority, || {
            let applied =
                crate::settings::apply_schedule(context, &updates, "administrator", "console")?;
            let entries: Vec<Value> = applied
                .into_iter()
                .map(|(setting, item)| {
                    json!({
                        "setting": setting,
                        "value": item.value,
                        "revision": item.revision,
                        "changed": item.changed,
                    })
                })
                .collect();
            Ok(json!({ "ok": true, "applied": entries }))
        })
    })
}

fn reset_preview(caller: AdminCaller<'_>, body: &str) -> Result<Value, (u16, String)> {
    body_fields(body, &[])?;
    let context = caller.context();
    caller.with_authority(|authority| {
        crate::config_tx::commit_setting_write(context, authority, || {
            crate::settings::preview_route_reset(context)
        })
    })
}

/// `{"setting": <registry key>}`, plus `"confirm": true` for a security setting: stores the setting's default.
fn reset(caller: AdminCaller<'_>, body: &str) -> Result<Value, (u16, String)> {
    let context = caller.context();
    let fields = body_fields(body, &["setting", "confirm", "expectedRevision"])?;
    let setting = setting_field(&fields)?;
    let revision = expected_revision(&fields)?;
    if setting == crate::settings::HARNESS_ROUTES.key {
        if fields.get("confirm").and_then(Value::as_bool) != Some(true) {
            return Err((400, "confirm must be true for a route reset".to_string()));
        }
        if revision.is_none() {
            return Err((400, "expectedRevision is required for a route reset".to_string()));
        }
    }
    let found = crate::settings::find(setting);
    confirmed(&fields, found)?;
    let removed_decision_route = std::cell::RefCell::new(None);
    let commit = || -> Result<Value, (u16, String)> {
        let mut applied = if revision.is_some() {
            crate::settings::reset_checked(context, setting, "administrator", revision)
        } else {
            crate::settings::reset(context, setting, "administrator")
        }?;
        *removed_decision_route.borrow_mut() = applied.removed_decision_route.take();
        Ok(applied_reply(setting, applied))
    };
    let mut reply = if found.is_some_and(|found| found.access()) {
        let change = crate::settings::Change::Reset { key: setting };
        caller.with_authority(|authority| access_change(context, authority, &change, commit))?
    } else {
        caller.with_authority(|authority| {
            crate::config_tx::commit_setting_write(context, authority, commit)
        })?
    };
    if let Some(removed_id) = removed_decision_route.into_inner() {
        attach_removed_decision_route_warning(context, &removed_id, &mut reply);
    }
    Ok(reply)
}

fn history_id(fields: &Map<String, Value>) -> Result<i64, (u16, String)> {
    fields.get("entry")
        .and_then(Value::as_i64)
        .filter(|entry| *entry > 0)
        .ok_or((400, "entry must be a positive integer".to_string()))
}

fn undo_preview(caller: AdminCaller<'_>, body: &str) -> Result<Value, (u16, String)> {
    let entry = history_id(&body_fields(body, &["entry"])?)?;
    let context = caller.context();
    caller.with_authority(|authority| {
        crate::config_tx::commit_setting_write(context, authority, || {
            crate::settings::preview_route_undo(context, entry)
        })
    })
}

/// `{"entry": <history entry id>}`, plus `"confirm": true` when the entry's setting is a security setting; the reply
/// names the entry, setting and stored value. Access changes revoke like a whitelist write.
fn undo(caller: AdminCaller<'_>, body: &str) -> Result<Value, (u16, String)> {
    let context = caller.context();
    let fields = body_fields(body, &["entry", "confirm", "expectedRevision"])?;
    let entry = history_id(&fields)?;
    let expected = expected_revision(&fields)?;
    if expected.is_some() && fields.get("confirm").and_then(Value::as_bool) != Some(true) {
        return Err((400, "route undo requires confirmation".to_string()));
    }
    // Fail closed. An unknown entry (404) or a retired setting (409) is answered by the undo itself, under the store gate,
    // and since the entry may be created between this look and that answer, a look that did not name the entry's setting
    // never lets the plain path undo a security setting. When the look fails otherwise, an unconfirmed undo is refused
    // with that failure and a confirmed one takes the access path, which looks again under the configuration gate.
    let looked = entry_setting(context, entry);
    #[cfg(test)]
    if let Some(hook) = AFTER_UNDO_LOOK.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    let (target, access) = match looked {
        Ok(target) => (Some(target), target.access()),
        Err((404 | 409, _)) => (None, false),
        Err(error) => {
            if !crate::settings::confirm_field(&Value::Object(fields.clone()))? {
                return Err(error);
            }
            (None, true)
        }
    };
    confirmed(&fields, target)?;
    let commit = || -> Result<Value, (u16, String)> {
        let permit = |setting: &crate::settings::Setting| -> Result<(), (u16, String)> {
            if target.is_none() && !access && setting.confirmed() {
                return Err((409, format!("{} is a security setting: send the undo again", setting.key)));
            }
            Ok(())
        };
        let undone = crate::settings::undo(context, entry, "administrator", expected, &permit)?;
        let mut reply = json!({"ok": true, "entry": entry, "setting": undone.key, "stored": undone.stored});
        if let Some(conversation) = undone.conversation {
            reply["conversation"] = json!(conversation);
        }
        Ok(reply)
    };
    if access {
        return caller.with_authority(|authority| {
            access_change(context, authority, &crate::settings::Change::Undo { entry }, commit)
        });
    }
    caller.with_authority(|authority| {
        crate::config_tx::commit_setting_write(context, authority, commit)
    })
}

/// `?setting=<key>&conversation=<conversation key>&before=<entry id>`, all optional (#218: a conversation key is
/// canonicalized, anything else is 400); other query members are ignored.
fn history(context: &RuntimeContext, query: &HashMap<String, String>) -> Result<Value, (u16, String)> {
    let before = query
        .get("before")
        .map(|text| text.parse::<i64>().ok().filter(|id| *id > 0).ok_or((400, "before must be a positive integer".to_string())))
        .transpose()?;
    let conversation = query
        .get("conversation")
        .map(|text| {
            crate::settings::canonical_conversation(text).ok_or((400, crate::settings::CONVERSATION_ERROR.to_string()))
        })
        .transpose()?;
    crate::settings::history(context, query.get("setting").map(String::as_str), conversation.as_deref(), before)
}

fn failure(status: u16, message: &str) -> (u16, &'static str, String) {
    let mut body = json!({"ok": false, "error": message});
    if status == 409 && message == crate::settings::REVISION_CONFLICT {
        body["code"] = json!("settingsRevisionConflict");
    }
    (status, JSON_TYPE, body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeArea;

    #[test]
    fn route_removal_warning_runs_after_social_gate_release_for_set_and_reset() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-583-warn-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let cfg = json!({
            "consoleToken": "synthetic-583-warn-token",
            "harness": {
                "routes": [
                    { "id": "main", "model": "anthropic/claude-3-5-sonnet" },
                    { "id": "fast", "model": "openai/gpt-4o-mini" }
                ],
                "decision": { "route": "fast" }
            }
        });
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-key-583").unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), "{}").unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();

        let context = RuntimeContext::from_root(&root).unwrap();
        // Resetting harness.routes while harness.decision.route == "fast" must warn without nested store reads.
        let preview = crate::settings::preview_route_reset(&context).unwrap();
        let revision = preview["routeRevision"].as_str().unwrap();
        let (status, _, body, _) = route(
            AdminCaller::new(&context),
            "POST",
            "/api/settings/reset",
            &HashMap::new(),
            &json!({
                "setting": "harness.routes",
                "confirm": true,
                "expectedRevision": revision,
            })
            .to_string(),
        );
        assert_eq!(status, 200, "{body}");
        let reset_reply: Value = serde_json::from_str(&body).unwrap();
        let warnings = reset_reply["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].as_str().unwrap().contains("fast"));

        // Restore both routes -> no removal warning.
        let (status, _, body, _) = route(
            AdminCaller::new(&context),
            "POST",
            "/api/settings/set",
            &HashMap::new(),
            &json!({
                "setting": "harness.routes",
                "value": [
                    { "id": "main", "model": "anthropic/claude-3-5-sonnet" },
                    { "id": "fast", "model": "openai/gpt-4o-mini" }
                ]
            })
            .to_string(),
        );
        assert_eq!(status, 200, "{body}");
        let restored: Value = serde_json::from_str(&body).unwrap();
        assert!(restored.get("warnings").is_none());

        // Dropping "fast" via set must emit the warning and leave locks/social-v2.lock released.
        let (status, _, body, _) = route(
            AdminCaller::new(&context),
            "POST",
            "/api/settings/set",
            &HashMap::new(),
            &json!({
                "setting": "harness.routes",
                "value": [{ "id": "main", "model": "anthropic/claude-3-5-sonnet" }]
            })
            .to_string(),
        );
        assert_eq!(status, 200, "{body}");
        let set_reply: Value = serde_json::from_str(&body).unwrap();
        let warnings = set_reply["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].as_str().unwrap().contains("fast"));
        assert!(context
            .open_locked_file(RuntimeArea::Data, "locks/social-v2.lock")
            .is_ok());

        let _ = std::fs::remove_dir_all(root);
    }
}
