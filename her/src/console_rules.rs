//! Rule set console JSON routes (`GET /api/rules`, `POST /api/rules/toggle`).
//! Mounted behind the console front (`AdminCaller`: Host, credential, JSON and Origin checks).

use crate::console_front::AdminCaller;
use crate::runtime::RuntimeContext;
use serde_json::{json, Map, Value};

const JSON_TYPE: &str = "application/json; charset=utf-8";

#[cfg(test)]
std::thread_local! {
    pub(crate) static BEFORE_RULE_HISTORY: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static BEFORE_RULE_WRITE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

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

fn rule_view(entry: &crate::rules::RuleEntry, cfg: &Value, enabled: bool, last_audit: Option<&Value>) -> Value {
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
    let (cfg, history) = crate::settings::rule_snapshot(context).map_err(|error| (503, error))?;
    let available = history.is_some();
    let history = history.unwrap_or_default();
    let rules: Vec<Value> = crate::rules::CATALOG
        .iter()
        .map(|entry| rule_view(entry, &cfg, crate::rules::enabled(entry, &cfg), history.latest.get(entry.setting.key)))
        .collect();
    Ok(json!({
        "ok": true,
        "rules": rules,
        "recentAudit": history.recent,
        "historyAvailable": available,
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
    #[cfg(test)]
    BEFORE_RULE_WRITE.with(|slot| {
        if let Some(run) = slot.take() {
            run();
        }
    });
    let mut reply = caller.with_authority(|authority| {
        crate::config_tx::commit_setting_write(context, authority, || {
            // A concurrent Settings save may have changed the guard before we took the gate.
            // Read once without queuing behind another writer or querying after commit.
            let deadline = std::time::Instant::now() + crate::settings::WAL_SWITCH_WAIT;
            let cfg = context.load_config_document_now(deadline, None)
                .map_err(|_| (503, "rule configuration is unavailable".to_string()))?;
            let applied = crate::settings::apply(
                context,
                entry.setting.key,
                &json!(enabled),
                "administrator",
                "console",
            )?;
            Ok(json!({
                "ok": true,
                "id": entry.id,
                "enabled": applied.value,
                "changed": applied.changed,
                "revision": applied.revision,
                "historyAvailable": false,
                "rule": rule_view(entry, &cfg, enabled, None),
            }))
        })
    })?;
    // The switch already committed. An unavailable receipt must never turn this into a failed write.
    if let Some(revision) = reply["revision"].as_i64() {
        match crate::settings::rule_receipt(context, entry.setting.key, revision) {
            Ok(audit) => {
                reply["rule"]["lastAudit"] = audit;
                reply["historyAvailable"] = json!(true);
            }
            Err(error) => eprintln!("[rules] 变更记录暂不可用：{error}"),
        }
    }
    Ok(reply)
}
