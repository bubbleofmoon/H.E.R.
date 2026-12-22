//! Persona library and persona wake-word console JSON routes (`/api/personas*`; UI served at `/persona` via `console_ui`).
//! Mounted behind the console front (Host, credential, JSON and Origin checks, audit); storage and validation live in `persona.rs`.

use crate::console_front::AdminCaller;
use serde_json::{json, Value};
use std::collections::HashMap;

const JSON_TYPE: &str = "application/json; charset=utf-8";

pub fn is_route(path: &str) -> bool {
    is_route_for("GET", path) || is_route_for("POST", path)
}

pub fn is_route_for(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/personas")
            | ("GET", "/api/personas/item")
            | ("POST", "/api/personas/create")
            | ("POST", "/api/personas/update")
            | ("POST", "/api/personas/duplicate")
            | ("POST", "/api/personas/delete")
            | ("POST", "/api/personas/approve")
            | ("POST", "/api/personas/assign")
            | ("GET", "/api/personas/suggestions")
            | ("POST", "/api/personas/suggestions/approve")
            | ("POST", "/api/personas/suggestions/reject")
            | ("POST", "/api/personas/suggestions/undo")
            | ("POST", "/api/personas/suggestions/recover")
            | ("POST", "/api/personas/auto-rules")
            | ("GET", "/api/personas/wake-words")
            | ("POST", "/api/personas/wake-words/undo")
    )
}

// Settings and browser session reads may contend. Finish them before
// acquiring the social gate, then validate the same snapshot at commitment.
fn decision_authority(
    context: &crate::runtime::RuntimeContext,
) -> Result<Option<crate::conversation_state::Gate>, (u16, String)> {
    use crate::conversation_state::{PolicyRead, SOCIAL_STATE_GATE_WAIT};
    let deadline = std::time::Instant::now() + SOCIAL_STATE_GATE_WAIT;
    loop {
        let (policy, _) = PolicyRead::begin(context, deadline, || {
            context.load_console_proof_config().map_err(|e| (503, e.to_owned()))
        })?;
        if let Some(gate) = policy.try_finish(&context.without_read_retries())? {
            return Ok(Some(gate));
        }
        if std::time::Instant::now() >= deadline {
            return Err((503, "console authority changed, retry the request".to_owned()));
        }
    }
}

pub fn route(
    caller: AdminCaller<'_>, method: &str, path: &str, query: &HashMap<String, String>, body: &str,
) -> (u16, &'static str, String) {
    let context = caller.context();
    let authority = || decision_authority(context);
    let object = || -> Result<Value, (u16, String)> {
        match serde_json::from_str::<Value>(body) {
            Ok(value) if value.is_object() => Ok(value),
            _ => Err((400, "body must be a JSON object".to_string())),
        }
    };
    let result = match (method, path) {
        ("GET", "/api/personas") => crate::persona::list(context),
        ("GET", "/api/personas/item") => crate::persona::item(context, query.get("id").map(String::as_str).unwrap_or("")),
        ("POST", "/api/personas/create") => object().and_then(|b| caller.with_authority(|a| crate::persona::create(context, &b, a))),
        ("POST", "/api/personas/update") => object().and_then(|b| caller.with_authority(|a| crate::persona::update(context, &b, a))),
        ("POST", "/api/personas/duplicate") => object().and_then(|b| caller.with_authority(|a| crate::persona::duplicate(context, &b, a))),
        ("POST", "/api/personas/delete") => object().and_then(|b| caller.with_authority(|a| crate::persona::delete(context, &b, a))),
        ("POST", "/api/personas/approve") => object().and_then(|b| caller.with_authority(|a| crate::persona::approve(context, &b, a))),
        ("POST", "/api/personas/assign") => object().and_then(|b| caller.with_authority(|a| crate::persona::assign(context, &b, a))),
        ("GET", "/api/personas/suggestions") => crate::persona_suggestions::list(
            context,
            query.get("personaId").map(String::as_str),
            query.get("status").map(String::as_str),
        ),
        ("POST", "/api/personas/suggestions/approve") => object().and_then(|b| {
            crate::persona_suggestions::approve(context, &b, &authority)
        }),
        ("POST", "/api/personas/suggestions/reject") => object().and_then(|b| {
            crate::persona_suggestions::reject(context, &b, &authority)
        }),
        ("POST", "/api/personas/suggestions/undo") => object().and_then(|b| {
            crate::persona_suggestions::undo_from_body(context, &b, &authority)
        }),
        ("POST", "/api/personas/suggestions/recover") => object().and_then(|b| {
            crate::persona_suggestions::recover_automatic(context, &b, &authority)
        }),
        ("POST", "/api/personas/auto-rules") => object().and_then(|b| {
            caller.with_authority(|a| crate::persona_suggestions::update_auto_rules(context, &b, a))
        }),
        ("GET", "/api/personas/wake-words") => crate::wake_words::view(context, query.get("conversation").map(String::as_str).unwrap_or("")),
        ("POST", "/api/personas/wake-words/undo") => object().and_then(|b| {
            caller.with_authority(|a| {
                crate::social_state::undo_wake_words_locked(context, &b, a)
                    .map_err(crate::social_state::SocialError::into_http)
            })
        }),
        _ => Err((404, "unknown persona route".to_string())),
    };
    match result {
        Ok(value) => (200, JSON_TYPE, value.to_string()),
        Err((status, message)) => failure(status, &message),
    }
}

fn failure(status: u16, message: &str) -> (u16, &'static str, String) {
    (status, JSON_TYPE, json!({"ok": false, "error": message}).to_string())
}
