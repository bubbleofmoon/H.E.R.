//! Rule set console JSON routes (`GET /api/rules`, `POST /api/rules/toggle`).
//! Mounted behind the console front (`AdminCaller`: Host, credential, JSON and Origin checks).

use crate::console_front::AdminCaller;
use crate::runtime::RuntimeContext;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const JSON_TYPE: &str = "application/json; charset=utf-8";

pub fn is_route(path: &str) -> bool {
    path == "/api/rules" || path == "/api/rules/toggle"
}

pub fn route(
    caller: AdminCaller<'_>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, &'static str, String, Option<crate::config_tx::ConfigDiff>) {
    let context = caller.context();
    let result = match (method, path) {
        ("GET", "/api/rules") => list(context),
        ("POST", "/api/rules/toggle") => toggle(caller, body),
        _ => Err((404, "unknown rules route".to_string())),
    };
    match result {
        Ok(value) => (200, JSON_TYPE, value.to_string(), None),
        Err((status, message)) => (
            status,
            JSON_TYPE,
            json!({"ok": false, "error": message}).to_string(),
            None,
        ),
    }
}

fn body_fields(body: &str, allowed: &[&str]) -> Result<Map<String, Value>, (u16, String)> {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(body) else {
        return Err((400, "body must be a JSON object".to_string()));
    };
    if fields.keys().any(|name| !allowed.contains(&name.as_str())) {
        return Err((400, "unknown rule field".to_string()));
    }
    Ok(fields)
}

fn rule_audit_map(context: &RuntimeContext) -> (HashMap<&'static str, Value>, Vec<Value>) {
    let Ok(history) = crate::settings::history(context, None, None, None) else {
        return (HashMap::new(), Vec::new());
    };
    let Some(entries) = history["entries"].as_array() else {
        return (HashMap::new(), Vec::new());
    };
    let mut latest: HashMap<&'static str, Value> = HashMap::new();
    let mut recent: Vec<Value> = Vec::new();
    for entry in entries {
        let Some(key) = entry["setting"].as_str() else {
            continue;
        };
        let Some(rule) = crate::rules::find(key) else {
            continue;
        };
        latest.entry(rule.id).or_insert_with(|| entry.clone());
        if recent.len() < 20 {
            recent.push(entry.clone());
        }
    }
    (latest, recent)
}

fn rule_view(entry: &crate::rules::RuleEntry, cfg: &Value, last_audit: Option<&Value>) -> Value {
    let enabled = crate::rules::enabled(entry, cfg);
    let (effective_enabled, dependency_note) = if entry.id == "rules.redLines.noLeaks" {
        let legacy_guard = crate::settings::OUTBOUND_GUARD.switch(cfg);
        let eff = enabled && legacy_guard;
        let note = (enabled && !legacy_guard).then_some(
            "全局配置 security.outboundGuard 当前为 false，出站防泄密拦截暂未生效；请先开启 security.outboundGuard。",
        );
        (eff, note)
    } else {
        (enabled, None)
    };
    json!({
        "id": entry.id,
        "category": entry.category.as_str(),
        "label": entry.label,
        "description": entry.description,
        "enabled": enabled,
        "effectiveEnabled": effective_enabled,
        "dependencyNote": dependency_note,
        "default": entry.setting.default_value(),
        "requiresConfirm": entry.requires_confirm,
        "lastAudit": last_audit.cloned().unwrap_or(Value::Null),
    })
}

fn list(context: &RuntimeContext) -> Result<Value, (u16, String)> {
    let cfg = context
        .load_config()
        .map_err(|e| (503, e.to_string()))?;
    let (latest, recent) = rule_audit_map(context);
    let rules: Vec<Value> = crate::rules::CATALOG
        .iter()
        .map(|entry| rule_view(entry, &cfg, latest.get(entry.id)))
        .collect();
    Ok(json!({
        "ok": true,
        "rules": rules,
        "recentAudit": recent,
    }))
}

fn toggle(caller: AdminCaller<'_>, body: &str) -> Result<Value, (u16, String)> {
    let context = caller.context();
    let fields = body_fields(body, &["id", "enabled", "confirm"])?;
    let id = fields
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or((400, "id is required".to_string()))?;
    let entry = crate::rules::find(id).ok_or((404, format!("unknown rule: {id}")))?;
    let enabled = fields
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or((400, "enabled must be true or false".to_string()))?;
    let confirm = crate::settings::confirm_field(&Value::Object(fields.clone()))?;
    crate::settings::check_confirmation(confirm, &[entry.setting])?;
    caller.with_authority(|authority| {
        crate::config_tx::commit_setting_write(context, authority, || {
            let applied = crate::settings::apply(
                context,
                entry.setting.key,
                &json!(enabled),
                "administrator",
                "console",
            )?;
            let cfg = context
                .load_config()
                .map_err(|e| (503, e.to_string()))?;
            let last_audit = crate::settings::history(context, Some(entry.id), None, None)
                .ok()
                .and_then(|h| h["entries"].as_array().and_then(|a| a.first().cloned()));
            let mut reply = json!({
                "ok": true,
                "id": entry.id,
                "enabled": enabled,
                "changed": applied.changed,
                "revision": applied.revision,
                "rule": rule_view(entry, &cfg, last_audit.as_ref()),
            });
            if let Some(error) = applied.mirror_error {
                reply["mirrorError"] = json!(error);
            }
            Ok(reply)
        })
    })
}
