//! Read-only console view over the turn ledger and committed harness events.
use super::{front::AdminCaller, json_result, Request};
use crate::harness::store::inspect_events;
use crate::runtime::RuntimeContext;
use crate::turn_ledger::{self, Turn};
use serde_json::{json, Value};

pub(super) const PAGE_PATH: &str = "/inspector";
const CONVERSATIONS: &str = "/api/inspector/conversations";
const TURN: &str = "/api/inspector/turn";
const DEFAULT_TURN_LIMIT: usize = 50;
const MAX_TURN_LIMIT: usize = 100;
const MAX_CONVERSATIONS: usize = 100;

pub(crate) fn is_route(path: &str) -> bool {
    matches!(path, PAGE_PATH | CONVERSATIONS | TURN)
}

pub(super) fn route(caller: AdminCaller<'_>, cfg: &Value, req: &Request) -> (u16, String, String) {
    let context = caller.context();
    if req.method != "GET" {
        return json_result(Err((405, "method not allowed".into())));
    }
    match req.path.as_str() {
        PAGE_PATH => (
            200,
            "text/html; charset=utf-8".into(),
            include_str!("inspector.html").into(),
        ),
        CONVERSATIONS => json_result(conversations(context, req)),
        TURN => json_result(timeline(context, cfg, req)),
        _ => json_result(Err((404, "inspector route not found".into()))),
    }
}

fn summary(turn: &Turn) -> Value {
    json!({
        "turnId": turn.id,
        "code": turn.code(),
        "conversation": turn.key,
        "engine": turn.backend,
        "state": turn.state.label(),
        "beganAt": turn.begun_at,
        "endedAt": turn.ended_at,
        "outcomeReason": turn.outcome_reason,
        "pauseReason": turn.pause_reason,
    })
}

fn conversations(context: &RuntimeContext, req: &Request) -> Result<Value, (u16, String)> {
    let limit = req
        .query
        .get("limit")
        .map_or(Ok(DEFAULT_TURN_LIMIT), |limit| {
            limit
                .parse::<u64>()
                .ok()
                .filter(|limit| *limit > 0)
                .map(|limit| limit.min(MAX_TURN_LIMIT as u64) as usize)
                .ok_or_else(|| (400, "limit must be a positive integer".to_string()))
        })?;
    let (keys, page, has_more) = turn_ledger::inspector_conversations_and_page(
        context,
        MAX_CONVERSATIONS,
        req.query.get("conversation").map(String::as_str),
        req.query.get("before").map(String::as_str),
        limit,
    )?;
    let rows: Vec<_> = page.iter().map(summary).collect();
    let next_before = if has_more {
        page.last().map(|t| t.id.clone())
    } else {
        None
    };
    Ok(json!({
        "ok": true,
        "conversation": req.query.get("conversation"),
        "before": req.query.get("before"),
        "conversations": keys,
        "turns": rows,
        "nextBefore": next_before,
    }))
}

fn timeline(context: &RuntimeContext, cfg: &Value, req: &Request) -> Result<Value, (u16, String)> {
    let id = req
        .query
        .get("turnId")
        .filter(|id| !id.is_empty())
        .ok_or((400, "turnId is required".to_string()))?;
    let after = req.query.get("after").map_or(Ok(0), |after| {
        after.parse::<i64>().ok().filter(|seq| *seq >= 0).ok_or((
            400,
            "after must be a nonnegative event sequence".to_string(),
        ))
    })?;

    // Read the ledger first so a terminal outcome cannot hide a harness event committed before it.
    let turn = turn_ledger::read_turn(context, id)
        .map_err(|_| (503, "turn ledger is unavailable".to_string()))?
        .filter(|turn| {
            req.query
                .get("conversation")
                .is_none_or(|expected| expected == &turn.key)
        })
        .ok_or((404, "turn not found".to_string()))?;
    let (events, more) = if turn.backend == "harness" {
        let price_table = crate::pricing::resolve(cfg.get("pricing"));
        inspect_events(context, &turn.id, &turn.key, after, &price_table)
            .map_err(|error| (503, error))?
    } else {
        (Vec::new(), false)
    };
    let next_after = events
        .last()
        .and_then(|event| event["seq"].as_i64())
        .unwrap_or(after);
    let ledger = (turn.backend == "dsh").then(|| {
        let view = turn.to_json();
        json!({"attempts": view["attempts"], "tools": view["tools"]})
    });
    Ok(json!({
        "ok": true,
        "conversation": turn.key,
        "after": after,
        "turn": summary(&turn),
        "ledger": ledger,
        "events": events,
        "nextAfter": next_after,
        "more": more,
        "live": turn.state.is_open(),
    }))
}

#[cfg(test)]
#[path = "inspector_tests.rs"]
mod tests;
