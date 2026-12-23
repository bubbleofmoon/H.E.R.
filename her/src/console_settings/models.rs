//! #162: the model route list (`GET /api/settings/models`), which replaces the DSH model
//! catalog views for harness conversations: the selected runtime's harness chain in configured order, each route with
//! its settings, its health (`harness::route_health::report`) and its price now (`pricing::rates_at`), and per
//! conversation the selected route (asked first only when in the chain) and the order they walk (the rules of `harness::routes::selected`
//! on the stored values, `harness::routes::conversation_order`). It reads local settings, health and work receipts,
//! never DSH or a model. A conversation's route is the conversation setting `conversation.route`:
//! set, reset, undone and listed in history through the settings routes, which check admission under the configuration
//! gate.

use crate::runtime::RuntimeContext;
use crate::settings::{CONVERSATION_ROUTE, HARNESS_FIRST_ROUTE, HARNESS_ROUTES};
use serde_json::{json, Value};

/// The global settings API applies the same credential masking as the model route list. This changes only response
/// fields. The settings view marks a masked effective value so the editor can require a full replacement.
pub(super) fn redact_route_settings(context: &RuntimeContext, reply: &mut Value) {
    let material = crate::settings::route_redaction_material(context);
    let (creds_ref, hashes_ref): (Option<&[String]>, &[(usize, String)]) = match &material {
        Ok((keys, hashes)) => (Some(keys.as_slice()), hashes.as_slice()),
        Err(_) => (None, &[]),
    };
    if let Some(settings) = reply.get_mut("settings").and_then(Value::as_array_mut) {
        if let Some(entry) = settings.iter_mut().find(|entry| entry["key"] == HARNESS_ROUTES.key) {
            crate::settings::redact_route_array_with_hashes(&mut entry["stored"], creds_ref, hashes_ref);
            if crate::settings::redact_route_array_with_hashes(&mut entry["value"], creds_ref, hashes_ref) {
                entry["redacted"] = json!(true);
            }
        }
    }
    if let Some(entries) = reply.get_mut("entries").and_then(Value::as_array_mut) {
        for entry in entries.iter_mut().filter(|entry| entry["setting"] == HARNESS_ROUTES.key) {
            crate::settings::redact_route_array_with_hashes(&mut entry["old"], creds_ref, hashes_ref);
            crate::settings::redact_route_array_with_hashes(&mut entry["new"], creds_ref, hashes_ref);
        }
    }
    if reply["setting"] == HARNESS_ROUTES.key {
        for field in ["value", "stored"] {
            if let Some(value) = reply.get_mut(field) {
                crate::settings::redact_route_array_with_hashes(value, creds_ref, hashes_ref);
            }
        }
    }
}

/// `GET /api/settings/models`: `setting` (the conversation setting the page sets), `firstRoute` (the global
/// `harness.firstRoute`, `null` for none), `routes` in configured order (`id`, `model`, `protocol`, `search`,
/// `reasoningEffort`, `maxInputTokens`,
/// `maxOutputTokens`, `retry429`, `health` with `state` `ok`, `failed` or `unknown` and, when known, `since` and `class`,
/// `price` with its label, currency, symbol, unit, tier, whether it is an estimate and its four rates), `allFailed`, and
/// `conversations` (each admitted conversation or one with a stored value: `conversation`, `admitted`, `stored`,
/// `storedNone` (`true` when `null` is explicitly stored rather than unset), `route`, the selected route—asked first
/// only when `inChain`—or `null`, `inChain`, and `order`, the route ids its next turn walks). A chain that is not
/// configured or invalid gives `error` and no routes; `healthError` and `storeError` say why route health or stored
/// values cannot be read. Route ids and models are shown with credentials redacted.
/// A successful settings snapshot reports effective Chat and Mimic deadlines in `turnLimits`.
/// `workCoverage` reports retained work receipts and effective preparation sharing policy when available.
pub(super) fn list(context: &RuntimeContext) -> Result<Value, (u16, String)> {
    let models_snap = crate::settings::models_snapshot(context, super::conversation::admitted_conversations)?;
    let cfg = &models_snap.cfg;
    let shown = |text: &str| match models_snap.endpoint_snapshot.as_ref() {
        Some(snapshot) => crate::harness::routes::redact_credentials_and_hashes(
            text,
            &snapshot.all_secrets,
            &snapshot.known_secret_hashes,
        ),
        None => "[REDACTED]".to_string(),
    };
    let mut reply = json!({"ok": true, "setting": CONVERSATION_ROUTE.key});
    if models_snap.store_error.is_none() {
        let chat_source = if cfg.pointer("/socialV2/turnTimeoutSecs").and_then(Value::as_u64).is_some() {
            "file"
        } else {
            "default"
        };
        reply["turnLimits"] = json!({
            "chatSeconds": crate::pipeline::turn_timeout_secs(cfg),
            "chatSource": chat_source,
            "mimicHardCapMs": crate::wake::turn_budget(cfg).hard_cap_ms,
            "mimicCeilingMs": crate::wake::turn_ceiling_ms(cfg),
        });
    }
    let reliable = models_snap.store_error.is_none();
    let first = HARNESS_FIRST_ROUTE.read(cfg);
    let decision = crate::harness::decision::configured_route_id(cfg);
    let (chain, chain_state) = if reliable {
        match crate::harness::routes::chain(cfg) {
            Ok(chain) => (chain, "ready"),
            Err(error) => {
                reply["error"] = json!(error);
                let state = match HARNESS_ROUTES.found_in(cfg) {
                    None | Some(Value::Null) => "missing-model",
                    Some(_) => "invalid-list",
                };
                (Vec::new(), state)
            }
        }
    } else {
        (Vec::new(), "unavailable")
    };
    // The console must never try to disambiguate equal masked labels.
    let position = |id: &str| chain.iter().position(|known| known.id == id);
    let decision_index = decision.as_deref().and_then(position);
    let decision_state = if matches!(chain_state, "unavailable" | "invalid-list") {
        "unavailable"
    } else if decision.is_none() {
        "off"
    } else if decision_index.is_some() {
        "matched"
    } else {
        "missing"
    };
    let first_index = first.as_str().and_then(position).or_else(|| (!chain.is_empty()).then_some(0));
    let shown_decision_route = decision.as_deref().filter(|_| reliable).map(shown);
    reply["chainState"] = json!(chain_state);
    reply["decisionState"] = json!(decision_state);
    reply["decisionRouteIndex"] = json!(decision_index);
    reply["firstRouteIndex"] = json!(first_index);
    reply["firstRoute"] = json!(first.as_str().filter(|_| reliable).map(shown));
    reply["decisionRoute"] = json!(shown_decision_route);
    reply["decisionRouteInChain"] = json!(decision_index.is_some());
    reply["decisionRouteWarning"] = match shown_decision_route.as_deref() {
        Some(id) if decision_state == "missing" => json!(format!(
            "Decision route '{id}' is not in harness.routes; decision calls are inactive until restored or updated"
        )),
        _ => Value::Null,
    };
    let health = crate::harness::route_health::report(context, cfg);
    let table = crate::pricing::resolve(cfg.get("pricing"));
    let now = crate::parity_clock::now_ms();
    let routes: Vec<Value> = chain
        .iter()
        .enumerate()
        .map(|(index, route)| {
            // Both lists use the configured order. Masked IDs need not be unique.
            let seen = health.as_ref().and_then(|report| report["routes"].get(index));
            let rates = crate::pricing::rates_at(&route.model, now, &table);
            json!({
                "id": shown(&route.id),
                "model": shown(&route.model),
                "protocol": route.protocol,
                "search": route.search,
                "reasoningEffort": route.effort,
                "maxInputTokens": route.max_input_tokens,
                "maxOutputTokens": route.max_output_tokens,
                "idlePolicy": {
                    "cacheTtlMinutes": crate::harness::rotation::cache_life_minutes(cfg, &route.id),
                    "inputTokenCap": crate::harness::rotation::cap(cfg, &route.id),
                },
                "retry429": route.retry_429,
                "health": match seen {
                    Some(entry) => entry.as_object().map(|map| map.iter().filter(|(key, _)| *key != "id").map(|(key, value)| (key.clone(), value.clone())).collect::<serde_json::Map<_, _>>().into()).unwrap_or_else(|| json!({"state": "unknown"})),
                    None => json!({"state": "unknown"}),
                },
                "price": {
                    "label": shown(&rates.label), "currency": shown(&rates.currency), "symbol": shown(&rates.symbol), "unit": rates.unit,
                    "tier": rates.tier, "estimated": rates.estimated, "cacheHit": rates.cache_hit,
                    "cacheMiss": rates.cache_miss, "cacheWrite": rates.cache_write, "output": rates.output,
                },
            })
        })
        .collect();
    reply["routes"] = json!(routes);
    reply["allFailed"] = json!(health.as_ref().is_some_and(|report| report["allFailed"] == true));
    if !chain.is_empty() {
        if let Some(error) = health.as_ref().and_then(|report| report["error"].as_str()) {
            reply["healthError"] = json!(error);
        }
    }
    if let Some(error) = &models_snap.store_error {
        reply["storeError"] = json!(error);
    }
    match &models_snap.endpoint_snapshot {
        Some(snapshot) => {
            reply["effectiveModelEndpoint"] = json!(snapshot.effective_endpoint);
            reply["effectiveModelEndpointSource"] =
                json!(snapshot.effective_source.map(crate::settings::ModelEndpointSource::as_str));
        }
        None => {
            reply["effectiveModelEndpoint"] = Value::Null;
            reply["effectiveModelEndpointSource"] = Value::Null;
        }
    }
    let conversations: Vec<Value> = models_snap.conversations["conversations"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let entry = &row["settings"][CONVERSATION_ROUTE.key];
                    let route = entry["value"].as_str();
                    let order: Vec<String> = crate::harness::routes::conversation_order(&chain, route)
                        .iter()
                        .map(|spec| shown(&spec.id))
                        .collect();
                    json!({
                        "conversation": row["conversation"],
                        "admitted": row["admitted"],
                        "stored": entry["stored"].as_str().map(shown),
                        "storedNone": entry["storedNone"].as_bool().unwrap_or(false),
                        "route": route.map(shown),
                        "inChain": route.is_some_and(|id| chain.iter().any(|known| known.id == id)),
                        "order": order,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    reply["conversations"] = json!(conversations);
    reply["workCoverage"] =
        crate::digest::work_coverage(context, models_snap.store_error.is_none().then_some(cfg));
    Ok(reply)
}
