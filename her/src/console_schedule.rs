//! Ticket 33: the Schedule JSON routes over `schedule.rs` and `tasks.rs` (the SPA page is served at `/schedule` via `console_ui`).
//!
//! Mounted behind `console_front`: Host, credential, agent-refusal and Origin checks and the audit record of every
//! administrator write happen before [`route`] is called. Every write rechecks the console credential under
//! the configuration gate (`AdminCaller::gate`). System jobs take `confirm: true` for every action they offer;
//! HER's timers offer cancel and run now only (no pause). Only registered task ids can be triggered; a manual
//! trigger needs a client request id (repeating it returns the first run, a running task answers 409); a trigger
//! answers `202 queued` and the page follows the run until its real result. Logs are served redacted (store
//! redaction plus long digit runs masked); chat-bearing tasks show only metadata.

use crate::console::{access, selected_config_for_handler, Request};
use crate::console_front::{self as front, AdminCaller};
use crate::lifecycle::{effective, DesiredRead, DesiredState, DesiredStore, Effective};
use crate::runtime::RuntimeContext;
use crate::schedule::{
    optional_time, Creator, ItemChange, NewItem, Repeat, RunResult, ScheduleStore, StoreError,
    SystemJob, TimerKind, PAUSABLE_JOBS,
};
use crate::social_state::canonical_key as canonical_v2_key;
use crate::task_runs::{LogStream, RunQuery, RunView};
use crate::tasks::{
    task_def, Disposition, Dispatcher, Scheduler, TaskId, Trigger, LEGACY_TASKS, REGISTRY,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

type Reply = Result<(u16, Value), (u16, String)>;

const JSON_TYPE: &str = "application/json; charset=utf-8";
const NOT_FOUND: &str = "未找到该日程项";
const UNSUPPORTED: &str = "该项目不支持此操作";

pub struct TasksApi {
    pub dispatcher: Arc<Dispatcher>,
    pub scheduler: Arc<Mutex<Scheduler>>,
    pub desired: DesiredStore,
}

enum ApiRef<'a> {
    Borrowed(&'a TasksApi),
    Owned(TasksApi),
}

impl std::ops::Deref for ApiRef<'_> {
    type Target = TasksApi;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(api) => api,
            Self::Owned(api) => api,
        }
    }
}

fn resolve_api<'a>(
    context: &RuntimeContext,
    cfg: &Value,
    api_override: Option<&'a TasksApi>,
) -> Result<ApiRef<'a>, (u16, String)> {
    match api_override {
        Some(api) => Ok(ApiRef::Borrowed(api)),
        None => crate::supervisor::task_api(context, cfg)
            .map(ApiRef::Owned)
            .map_err(|error| (503, error)),
    }
}

pub(crate) fn is_schedule_path(p: &str) -> bool {
    p == "/api/schedule" || p.starts_with("/api/schedule/")
}

pub(crate) fn route(caller: AdminCaller<'_>, cfg: &Value, req: &Request) -> (u16, String, String) {
    route_with_api(caller, cfg, req, None)
}

fn route_with_api(
    caller: AdminCaller<'_>,
    cfg: &Value,
    req: &Request,
    api_override: Option<&TasksApi>,
) -> (u16, String, String) {
    let context = caller.context();
    let method = req.method.as_str();
    let path = req.path.as_str();
    let outcome: Reply = if path == "/api/schedule" {
        match method {
            "GET" => list(context, cfg, api_override),
            "POST" => create(caller, req),
            _ => Err((405, "method not allowed".to_string())),
        }
    } else if path == "/api/schedule/history" {
        match method {
            "GET" => history(context, &req.query),
            _ => Err((405, "method not allowed".to_string())),
        }
    } else if path == "/api/schedule/tasks" {
        match method {
            "GET" => resolve_api(context, cfg, api_override).and_then(|api| list_tasks(&api)),
            _ => Err((405, "method not allowed".to_string())),
        }
    } else if path == "/api/schedule/lifecycle" {
        match method {
            "POST" => caller.gate().and_then(|authority| {
                // Verify the config gate first, then drop it before opening TaskStore or waiting on lifecycle.lock.
                drop(authority);
                let api = resolve_api(context, cfg, api_override)?;
                set_lifecycle(&api, &req.body)
            }),
            _ => Err((405, "method not allowed".to_string())),
        }
    } else if path == "/api/schedule/runs" {
        match method {
            "GET" => resolve_api(context, cfg, api_override)
                .and_then(|api| list_runs(&api, &req.query)),
            _ => Err((405, "method not allowed".to_string())),
        }
    } else if let Some(run) = path.strip_prefix("/api/schedule/runs/") {
        if method != "GET" {
            Err((405, "method not allowed".to_string()))
        } else {
            let (run_id, log) = match run.strip_suffix("/log") {
                Some(id) => (id, true),
                None => (run, false),
            };
            resolve_api(context, cfg, api_override).and_then(|api| {
                if log {
                    run_log(&api, run_id, &req.query)
                } else {
                    run_view(&api, run_id)
                }
            })
        }
    } else if let Some((target, action)) = path
        .strip_prefix("/api/schedule/")
        .and_then(|rest| rest.rsplit_once('/'))
    {
        match method {
            "POST" => act(caller, cfg, req, target, action, api_override),
            _ => Err((405, "method not allowed".to_string())),
        }
    } else {
        Err((404, "unknown schedule route".to_string()))
    };
    match outcome {
        Ok((status, value)) => (status, JSON_TYPE.to_string(), value.to_string()),
        Err((status, message)) => refusal(status, &message),
    }
}

fn refusal(status: u16, message: &str) -> (u16, String, String) {
    (status, JSON_TYPE.to_string(), json!({"ok": false, "error": message}).to_string())
}

fn store_error(error: StoreError) -> (u16, String) {
    (error.status(), error.message())
}

fn parse_object(body: &str) -> Result<serde_json::Map<String, Value>, (u16, String)> {
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(fields)) => Ok(fields),
        _ => Err((400, "请求正文需为 JSON 对象".to_string())),
    }
}

fn list(context: &RuntimeContext, cfg: &Value, api_override: Option<&TasksApi>) -> Reply {
    let api = resolve_api(context, cfg, api_override)?;
    let latest = api.dispatcher.store().latest_by_task().map_err(|error| (503, error))?;
    let jobs: Vec<SystemJob> = {
        let scheduler = api.scheduler.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        REGISTRY
            .iter()
            .map(|def| {
                let last = latest.get(def.id.as_str());
                SystemJob {
                    id: def.id.as_str(),
                    effect: def.effect,
                    repeat: scheduler.schedule(def.id).unwrap_or(def.schedule).describe(),
                    next_at: scheduler.next_run(def.id),
                    enabled_by_config: crate::supervisor::enabled(cfg, def),
                    running: last.is_some_and(|run| !run.state.is_terminal()),
                    last_result: last.map(|run| {
                        let state = serde_json::to_value(run.state).ok().and_then(|v| v.as_str().map(str::to_string));
                        let summary = match (state, &run.reason) {
                            (Some(state), Some(reason)) => format!("{state} {reason}"),
                            (Some(state), None) => state,
                            (None, _) => String::new(),
                        };
                        RunResult { at: run.ended_at.or(run.started_at).unwrap_or(run.queued_at), summary, late: false }
                    }),
                }
            })
            .collect()
    };
    let now = crate::parity_clock::now_ms();
    let store = ScheduleStore::new(context);
    let (entries, pending_approvals) = store.entries_and_approvals(&jobs, now).map_err(store_error)?;
    let zone = crate::local_time::configured_zone(cfg);
    let current = crate::local_time::at(now, &zone);
    Ok((200, json!({
        "ok": true, "now": now, "entries": entries, "pendingApprovals": pending_approvals,
        "timeZone": {"name": zone.iana_name(), "offsetSeconds": current.offset().seconds(),
                     "label": crate::local_time::label(&current)}
    })))
}

fn create(caller: front::AdminCaller<'_>, req: &Request) -> Reply {
    let context = caller.context();
    let fields = parse_object(&req.body)?;
    let conversation = fields
        .get("conversation")
        .and_then(Value::as_str)
        .and_then(canonical_v2_key)
        .ok_or((400, "会话标识无效".to_string()))?;
    let text = fields.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
    let _authority = caller.gate()?;
    let selection = crate::social_state::mode_stamp_now(context).map_err(|error| error.into_http())?;
    let cfg = crate::schedule::reminder_config(context, &selection).map_err(store_error)?;
    let at = optional_time(&fields, &cfg)
        .map_err(store_error)?
        .ok_or((400, "提醒时间无效".to_string()))?;
    let repeat = match fields.get("repeat") {
        None | Some(Value::Null) => Repeat::Once,
        Some(value) => serde_json::from_value::<Repeat>(value.clone()).map_err(|error| (400, format!("重复设置无效：{error}")))?,
    };
    let target_user_id = optional(&fields, "targetUserId", |v| match v {
        Value::Null => Some(None),
        Value::String(s) => Some(Some(s.clone())),
        Value::Number(n) => n.as_u64().map(|id| Some(id.to_string())),
        _ => None,
    }, "targetUserId 须为正整数账号")?.flatten();
    let target_name = optional(&fields, "targetName", |v| match v {
        Value::Null => Some(None),
        Value::String(s) => Some(Some(s.clone())),
        _ => None,
    }, "targetName 必须是文字")?.flatten();
    let new = NewItem { creator: Creator::Owner, conversation, text, at, repeat, target_user_id, target_name };
    let item = ScheduleStore::new(context)
        .create_in(&selection, &cfg, new, crate::parity_clock::now_ms())
        .map_err(store_error)?;
    Ok((200, json!({"ok": true, "item": item})))
}

fn history(context: &RuntimeContext, query: &HashMap<String, String>) -> Reply {
    let limit = query.get("limit").and_then(|value| value.parse::<usize>().ok()).unwrap_or(100).min(500);
    let records = ScheduleStore::new(context).history(limit).map_err(store_error)?;
    Ok((200, json!({"ok": true, "history": records})))
}

fn act(
    caller: front::AdminCaller<'_>,
    cfg: &Value,
    req: &Request,
    target: &str,
    action: &str,
    api_override: Option<&TasksApi>,
) -> Reply {
    let well_formed = !target.is_empty() && target.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-'));
    let Some((kind, rest)) = target.split_once(':').filter(|_| well_formed) else {
        return Err((404, NOT_FOUND.to_string()));
    };
    let fields = if req.body.trim().is_empty() { serde_json::Map::new() } else { parse_object(&req.body)? };
    match kind {
        "system" => system_action(caller, cfg, req, rest, action, &fields, api_override),
        "item" => item_action(caller, rest, action, &fields),
        "approval" => approval_action(caller, rest, action),
        "replyCheck" | "reachOut" | "sleep" => timer_action(caller, cfg, kind, rest, action, &fields),
        _ => Err((404, NOT_FOUND.to_string())),
    }
}

fn system_action(
    caller: front::AdminCaller<'_>,
    cfg: &Value,
    req: &Request,
    job: &str,
    action: &str,
    fields: &serde_json::Map<String, Value>,
    api_override: Option<&TasksApi>,
) -> Reply {
    let context = caller.context();
    let id = TaskId::parse(job).ok_or((404, NOT_FOUND.to_string()))?;
    // What the job offers is checked before confirmation: an action it never offers answers 409, confirmed or not.
    match action {
        "pause" | "resume" if !PAUSABLE_JOBS.contains(&id.as_str()) => {
            return Err((409, "看门狗和手动任务不能暂停".to_string()));
        }
        "pause" | "resume" | "run" => {}
        "edit" | "cancel" => return Err((409, "系统任务不能编辑或取消；可以暂停，或在对应设置中修改".to_string())),
        _ => return Err((409, UNSUPPORTED.to_string())),
    }
    if fields.get("confirm") != Some(&json!(true)) {
        return Err((400, "系统任务操作需要 confirm: true".to_string()));
    }
    if action == "run" {
        // Verify the config gate before dispatching; drop it so task dispatch does not hold social-v2.lock.
        drop(caller.gate()?);
        let api = resolve_api(context, cfg, api_override)?;
        return trigger(&api, id.as_str(), &req.body);
    }
    let _authority = caller.gate()?;
    ScheduleStore::new(context).set_system_paused(id.as_str(), action == "pause").map_err(store_error)?;
    Ok((200, json!({"ok": true, "id": format!("system:{}", id.as_str())})))
}

fn optional<T>(fields: &serde_json::Map<String, Value>, key: &str, parse: impl FnOnce(&Value) -> Option<T>, message: &str) -> Result<Option<T>, (u16, String)> {
    match fields.get(key) {
        None => Ok(None),
        Some(value) => parse(value).map(Some).ok_or((400, message.to_string())),
    }
}

fn item_action(caller: front::AdminCaller<'_>, id: &str, action: &str, fields: &serde_json::Map<String, Value>) -> Reply {
    let context = caller.context();
    if !matches!(action, "pause" | "resume" | "cancel" | "run" | "edit") {
        return Err((409, UNSUPPORTED.to_string()));
    }
    let _authority = caller.gate()?;
    let selection =
        crate::social_state::mode_stamp_now(context).map_err(|error| error.into_http())?;
    let store = ScheduleStore::new(context);
    let now = crate::parity_clock::now_ms();
    let item = if action == "edit" {
        let cfg = crate::schedule::reminder_config(context, &selection).map_err(store_error)?;
        let change = ItemChange {
            text: optional(fields, "text", |v| v.as_str().map(str::to_string), "提醒内容必须是文字")?,
            at: optional_time(fields, &cfg).map_err(store_error)?,
            repeat: optional(fields, "repeat", |v| serde_json::from_value::<Repeat>(v.clone()).ok(), "重复设置无效")?,
            target_user_id: optional(fields, "targetUserId", |v| match v {
                Value::Null => Some(None),
                Value::String(s) => Some(if s.trim().is_empty() { None } else { Some(s.clone()) }),
                Value::Number(n) => n.as_u64().map(|id| Some(id.to_string())),
                _ => None,
            }, "targetUserId 须为正整数账号")?,
            target_name: optional(fields, "targetName", |v| match v {
                Value::Null => Some(None),
                Value::String(s) => Some(if s.trim().is_empty() { None } else { Some(s.clone()) }),
                _ => None,
            }, "targetName 必须是文字")?,
        };
        store.update_item_for(&selection, id, change, now, None)
    } else {
        match action {
            "pause" | "resume" => store.set_item_paused_in(&selection, id, action == "pause"),
            "cancel" => store.cancel_for(&selection, id, now, None),
            "run" => store.run_now_in(&selection, id),
            _ => return Err((409, UNSUPPORTED.to_string())),
        }
    }
    .map_err(store_error)?;
    Ok((200, json!({"ok": true, "id": format!("item:{id}"), "item": item})))
}

fn approval_action(caller: front::AdminCaller<'_>, id: &str, action: &str) -> Reply {
    let context = caller.context();
    if !matches!(action, "approve" | "deny") {
        return Err((409, UNSUPPORTED.to_string()));
    }
    let _authority = caller.gate()?;
    let store = ScheduleStore::new(context);
    let now = crate::parity_clock::now_ms();
    let selection = crate::social_state::mode_stamp_now(context).map_err(|error| error.into_http())?;
    if action == "approve" {
        let cfg = crate::schedule::reminder_config(context, &selection).map_err(store_error)?;
        let (approval, item) = store
            .approve_group_approval(id, &selection, &cfg, now)
            .map_err(store_error)?;
        Ok((200, json!({
            "ok": true,
            "id": format!("approval:{id}"),
            "approval": approval,
            "item": item
        })))
    } else {
        let approval = store.deny_group_approval(id, &selection, now).map_err(store_error)?;
        Ok((200, json!({
            "ok": true,
            "id": format!("approval:{id}"),
            "approval": approval
        })))
    }
}

fn timer_action(
    caller: front::AdminCaller<'_>,
    cfg: &Value,
    kind: &str,
    key: &str,
    action: &str,
    fields: &serde_json::Map<String, Value>,
) -> Reply {
    let context = caller.context();
    let now = crate::parity_clock::now_ms();
    let id = format!("{kind}:{key}");
    match (kind, action) {
        ("replyCheck", "run") => wake(caller, cfg, key, "replyCheck"),
        ("reachOut", "run") => wake(caller, cfg, key, "proactiveCheck"),
        ("sleep", "run") => wake(caller, cfg, key, "timeout"),
        ("replyCheck", "cancel") | ("reachOut", "cancel") => {
            let timer = if kind == "replyCheck" { TimerKind::ReplyCheck } else { TimerKind::ReachOut };
            // The timer's time as the page showed it: only that timer is cancelled, never one armed since.
            let at = fields.get("at").and_then(Value::as_i64).ok_or((400, "取消需要页面上显示的计时器时间 at".to_string()))?;
            let _authority = caller.gate()?;
            ScheduleStore::new(context).request_timer_cancel(key, timer, at, now).map_err(store_error)?;
            Ok((200, json!({"ok": true, "id": id, "status": "cancelRequested"})))
        }
        ("sleep", "cancel") => set_sleep(caller, key, None),
        ("sleep", "edit") => set_sleep(caller, key, Some(fields)),
        ("sleep", "pause") | ("sleep", "resume") | ("replyCheck", "pause") | ("replyCheck", "resume") | ("reachOut", "pause") | ("reachOut", "resume") => {
            Err((409, "HER 的内部计时器不能暂停；可以取消或立即运行".to_string()))
        }
        _ => Err((409, UNSUPPORTED.to_string())),
    }
}

fn wake(caller: front::AdminCaller<'_>, cfg: &Value, key: &str, reason: &str) -> Reply {
    drop(caller.gate()?);
    let body = json!({"key": key, "reason": reason}).to_string();
    access::social_v2_wake(caller.context(), cfg, &body).map(|value| (200, value))
}

fn set_sleep(caller: front::AdminCaller<'_>, key: &str, fields: Option<&serde_json::Map<String, Value>>) -> Reply {
    let context = caller.context();
    drop(caller.gate()?);
    crate::conversation_state::ConversationState::for_runtime(context).update(key, |conv| {
        // Rechecked under the social-state gate: a rotation may have completed since the check above.
        let current = selected_config_for_handler(context)?;
        let until = fields.map(|fields| {
            let at = optional_time(fields, &current).map_err(store_error)?.ok_or((400, "提醒时间无效".to_string()))?;
            if at <= crate::parity_clock::now_ms() {
                return Err((400, "睡眠结束时间必须在现在之后".to_string()));
            }
            Ok(at)
        }).transpose()?;
        let mut conversation_wake = conv
            .wake_config()
            .cloned()
            .ok_or((404, "该会话没有唤醒配置".to_string()))?;
        if conversation_wake.is_infinite() || !conversation_wake.sleep_until_is_string() {
            return Err((409, "该会话没有有限潜水".to_string()));
        }
        match until {
            Some(at) => {
                conversation_wake.set_sleep_until(crate::sticker::iso_at(at));
                conversation_wake.clear_sleep_retired();
            }
            None => {
                conversation_wake.set_infinite(true);
                conversation_wake.set_sleep_until_null();
                conversation_wake.clear_sleep_retired();
            }
        }
        conv.set_wake_config(conversation_wake);
        Ok(())
    })?;
    Ok((200, json!({"ok": true, "id": format!("sleep:{key}")})))
}

fn set_lifecycle(api: &TasksApi, body: &str) -> Reply {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(body) else {
        return Err((400, "body must be a JSON object".to_string()));
    };
    if fields.get("confirm").and_then(Value::as_bool) != Some(true) {
        return Err((400, "explicit confirmation is required".to_string()));
    }
    let Some(state) = fields.get("state").and_then(Value::as_str).and_then(DesiredState::parse) else {
        return Err((400, "state must be running, stopped, or maintenance".to_string()));
    };
    let now = api.dispatcher.clock().now_ms();
    let until = match fields.get("minutes") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64().filter(|n| *n > 0 && *n <= 525_600) {
            Some(minutes) => Some(now + minutes as i64 * 60_000),
            None => return Err((400, "minutes must be between 1 and 525600".to_string())),
        },
    };
    if state != DesiredState::Maintenance && until.is_some() {
        return Err((400, "only maintenance can have an end time".to_string()));
    }
    let reason = fields.get("reason").and_then(Value::as_str).unwrap_or("");
    if state != DesiredState::Running {
        use crate::lifecycle::{
            verify_owner, ImagePolicy, LiveLifecycle, OwnerObservation, OwnerRole, ProbeMode,
        };
        let desired_path = api.desired.path();
        let data = desired_path
            .parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| (503, "lifecycle store path is invalid".to_string()))?;
        let managed = matches!(
            verify_owner(
                &mut LiveLifecycle,
                data,
                OwnerRole::Supervisor,
                &ImagePolicy::SameReleaseTwin,
                ProbeMode::Existing,
            ),
            OwnerObservation::Verified(_)
        );
        if !managed {
            return Ok((
                503,
                json!({"ok":false,"applied":false,"error":"supervisor is unavailable; lifecycle change was not applied; use the local lifecycle CLI"}),
            ));
        }
    }
    match api.desired.write(state, "console", reason, until, now) {
        Ok(record) if state != DesiredState::Running => {
            Ok((202, json!({"ok":true,"applied":false,"state":"pending","record":record})))
        }
        Ok(record) => Ok((200, json!({"ok":true,"record":record}))),
        Err(message) => Err((503, message)),
    }
}

fn desired_json(read: &DesiredRead, now: i64) -> Value {
    let record = match read {
        DesiredRead::Present(record) => serde_json::to_value(record).unwrap_or(Value::Null),
        _ => Value::Null,
    };
    match effective(read, now) {
        Effective::Act { state, wants } => json!({ "state": state.as_str(), "wants": wants, "record": record }),
        Effective::Unknown(reason) => json!({ "state": "unknown", "reason": reason }),
    }
}

fn list_tasks(api: &TasksApi) -> Reply {
    let now = api.dispatcher.clock().now_ms();
    let latest = api.dispatcher.store().latest_by_task().map_err(|e| (503, e))?;
    let scheduler = api.scheduler.lock().unwrap_or_else(|p| p.into_inner());
    let tasks: Vec<Value> = REGISTRY
        .iter()
        .map(|def| {
            let last = latest.get(def.id.as_str());
            json!({
                "id": def.id.as_str(),
                "title": def.title,
                "effect": def.effect,
                "schedule": scheduler.schedule(def.id).unwrap_or(def.schedule).describe(),
                "enabled": scheduler.enabled(def.id),
                "nextRunAt": scheduler.next_run(def.id),
                "replaces": def.replaces,
                "running": last.is_some_and(|r| !r.state.is_terminal()),
                "lastRun": last,
            })
        })
        .collect();
    drop(scheduler);
    let legacy: Vec<Value> = LEGACY_TASKS
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "disposition": match t.disposition { Disposition::Migrated => "migrated", Disposition::Retired => "retired" },
                "replacement": t.replacement,
                "note": t.note,
            })
        })
        .collect();
    Ok((200, json!({ "ok": true, "now": now, "desired": desired_json(&api.desired.read(), now), "tasks": tasks, "legacy": legacy })))
}

fn parse_u64(query: &HashMap<String, String>, key: &str) -> Result<Option<u64>, ()> {
    match query.get(key).map(String::as_str) {
        None | Some("") => Ok(None),
        Some(text) => text.parse().map(Some).map_err(|_| ()),
    }
}

fn list_runs(api: &TasksApi, query: &HashMap<String, String>) -> Reply {
    let task = match query.get("task").map(String::as_str) {
        None | Some("") => None,
        Some(id) => match TaskId::parse(id) {
            Some(id) => Some(id.as_str().to_string()),
            None => return Err((404, "unknown task".to_string())),
        },
    };
    let (Ok(before), Ok(limit)) = (parse_u64(query, "before"), parse_u64(query, "limit")) else {
        return Err((400, "before and limit must be non-negative integers".to_string()));
    };
    let page = api
        .dispatcher
        .store()
        .list(&RunQuery { task, before, limit: limit.map(|l| l as usize) })
        .map_err(|e| (503, e))?;
    Ok((200, json!({ "ok": true, "runs": page.runs, "nextBefore": page.next_before })))
}

fn find_run(api: &TasksApi, run_id: &str) -> Result<Option<RunView>, (u16, String)> {
    api.dispatcher.store().get(run_id).map_err(|e| (503, e))
}

fn run_view(api: &TasksApi, run_id: &str) -> Reply {
    match find_run(api, run_id)? {
        Some(run) => Ok((200, json!({ "ok": true, "run": run }))),
        None => Err((404, "unknown run".to_string())),
    }
}

/// Long digit runs (QQ numbers, ids) are masked in served log text.
fn mask_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        if digits.len() >= 6 {
            out.push_str("<num>");
        } else {
            out.push_str(digits);
        }
        digits.clear();
    };
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.push(c);
        }
    }
    flush(&mut digits, &mut out);
    out
}

fn run_log(api: &TasksApi, run_id: &str, query: &HashMap<String, String>) -> Reply {
    let run = find_run(api, run_id)?.ok_or_else(|| (404, "unknown run".to_string()))?;
    let (Ok(after), Ok(limit)) = (parse_u64(query, "after"), parse_u64(query, "limit")) else {
        return Err((400, "after and limit must be non-negative integers".to_string()));
    };
    let chat_output = TaskId::parse(&run.task_id).map(|id| task_def(id).chat_output).unwrap_or(true);
    let page = api
        .dispatcher
        .store()
        .read_log(run_id, after, limit.map(|l| l as usize))
        .map_err(|e| (503, e))?
        .ok_or_else(|| (404, "unknown run".to_string()))?;
    let lines: Vec<Value> = page
        .lines
        .iter()
        .filter(|line| !chat_output || line.s == LogStream::Meta)
        .map(|line| json!({ "n": line.n, "stream": line.s, "text": mask_numbers(&line.t) }))
        .collect();
    Ok((
        200,
        json!({
            "ok": true,
            "runId": run.run_id,
            "state": run.state,
            "lines": lines,
            "nextAfter": page.next_after,
            "stdoutHidden": chat_output,
        }),
    ))
}

fn trigger(api: &TasksApi, task: &str, body: &str) -> Reply {
    let Some(id) = TaskId::parse(task) else {
        return Err((404, "unknown task".to_string()));
    };
    if id == TaskId::ConsoleRestart {
        return Err((409, "restart must be submitted through /api/restart".to_string()));
    }
    if !task_def(id).runs_when_held {
        match effective(&api.desired.read(), api.dispatcher.clock().now_ms()) {
            Effective::Act { wants, .. } if wants.jobs => {}
            Effective::Act { .. } => return Err((409, "background jobs are held by the desired state".to_string())),
            Effective::Unknown(_) => return Err((409, "desired state is unknown".to_string())),
        }
    }
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(body) else {
        return Err((400, "body must be a JSON object".to_string()));
    };
    let Some(request_id) = fields.get("requestId").and_then(Value::as_str) else {
        return Err((400, "requestId is required".to_string()));
    };
    if !crate::task_runs::valid_request_id(request_id) {
        return Err((400, "requestId must be 8-64 letters, digits, '-' or '_'".to_string()));
    }
    match api.dispatcher.manual(id, request_id, "console") {
        Trigger::Started(run) => Ok((202, json!({ "ok": true, "runId": run.run_id, "state": run.state, "run": run }))),
        Trigger::Duplicate(run) => {
            Ok((200, json!({ "ok": true, "duplicate": true, "runId": run.run_id, "state": run.state, "run": run })))
        }
        Trigger::AlreadyRunning(run) => Ok((
            409,
            json!({ "ok": false, "error": "任务正在运行，未重复启动", "runId": run.map(|r| r.run_id) }),
        )),
        Trigger::Held(reason) | Trigger::Refused(reason) => Err((409, reason)),
        Trigger::Unavailable(reason) => Err((503, reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependency::ManualClock;
    use crate::lifecycle::DesiredState;
    use crate::task_runs::{credential_redactor, Finish, RunHandle, RunState, StoreLimits, TaskStore};
    use crate::tasks::{Clock, Executor, TaskDef};
    use std::sync::atomic::AtomicBool;
    use std::sync::Condvar;
    use std::time::{Duration, Instant};

    /// Holds every run until released, then logs a fixed output and finishes as told.
    struct Held {
        open: Mutex<bool>,
        cv: Condvar,
    }

    struct HeldExecutor(Arc<Held>);

    impl Executor for HeldExecutor {
        fn execute(&self, def: &TaskDef, run: &mut RunHandle, _: &AtomicBool) -> Finish {
            run.mark_running(Some(4321), 0).unwrap();
            let mut open = self.0.open.lock().unwrap();
            while !*open {
                open = self.0.cv.wait(open).unwrap();
            }
            run.log(LogStream::Out, "chat line from group 123456789: hello");
            run.log(LogStream::Err, "failed with token=abcdef123 for qq 987654321");
            if def.id == TaskId::Backup {
                Finish::Failed { exit_code: Some(2), reason: "exit code 2".into() }
            } else {
                Finish::Succeeded
            }
        }
    }

    struct Fixture {
        api: TasksApi,
        held: Arc<Held>,
        _root: crate::runtime::tests::FixtureRoot,
        context: RuntimeContext,
        cfg: Value,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = crate::runtime::tests::runtime_fixture(
                std::env::temp_dir().join(crate::turn_ledger::mint_id(&format!("her-console-schedule-{name}-"))),
                &serde_json::json!({"consoleToken": "synthetic-console-tasks-token"}),
                &serde_json::json!({"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
            );
            for sub in ["user/dsh", "tasks", "lifecycle"] {
                std::fs::create_dir_all(root.0.join(sub)).unwrap();
            }
            let context = RuntimeContext::from_root(&root.0).unwrap();
            let cfg = context.load_config().unwrap();
            let clock = Arc::new(ManualClock::new(1_793_289_600_000));
            let store = Arc::new(TaskStore::open(root.0.join("tasks"), StoreLimits::default(), credential_redactor(vec![])).unwrap());
            let held = Arc::new(Held { open: Mutex::new(false), cv: Condvar::new() });
            let dispatcher = Dispatcher::new(store, Arc::new(HeldExecutor(held.clone())), clock.clone());
            let scheduler = Arc::new(Mutex::new(Scheduler::new(|d| d.enabled_by_default, crate::local_time::beijing_tariff_zone(), clock.now_ms())));
            let api = TasksApi { dispatcher, scheduler, desired: DesiredStore::new(root.0.join("lifecycle")) };
            Self { api, held, _root: root, context, cfg }
        }

        fn release(&self) {
            *self.held.open.lock().unwrap() = true;
            self.held.cv.notify_all();
        }

        fn call(&self, method: &str, path: &str, query: &[(&str, &str)], body: &str) -> (u16, Value) {
            let query: HashMap<String, String> = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let req = Request {
                method: method.to_string(),
                path: path.to_string(),
                query,
                headers: HashMap::new(),
                body: body.to_string(),
                body_too_large: false,
            };
            let (status, content_type, body) = route_with_api(AdminCaller::new(&self.context), &self.cfg, &req, Some(&self.api));
            assert_eq!(content_type, JSON_TYPE);
            (status, serde_json::from_str(&body).unwrap())
        }

        fn wait_state(&self, run_id: &str, terminal: bool) -> Value {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let (status, body) = self.call("GET", &format!("/api/schedule/runs/{run_id}"), &[], "");
                assert_eq!(status, 200, "{body}");
                let state = body["run"]["state"].as_str().unwrap().to_string();
                let done = !matches!(state.as_str(), "queued" | "running");
                if done == terminal && (terminal || state == "running") {
                    return body["run"].clone();
                }
                assert!(Instant::now() < deadline, "{body}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.release();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn reminder_owner_item_actions_propagate_one_immediate_mode_diagnostic() {
        use crate::runtime::MODE_READ_TEST_HOOK;
        use crate::schedule::{Creator, NewItem, Repeat};

        struct Restore(Option<Box<dyn FnMut(Duration)>>);
        impl Drop for Restore {
            fn drop(&mut self) {
                MODE_READ_TEST_HOOK.with(|slot| slot.replace(self.0.take()));
            }
        }
        let fixture = Fixture::new("item-mode");
        let context = &fixture.context;
        let now = crate::parity_clock::now_ms();
        let item = ScheduleStore::new(context)
            .create(
                NewItem {
                    creator: Creator::Owner,
                    conversation: "private:7001".into(),
                    text: "fixture".into(),
                    at: now + 120_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                },
                now,
            )
            .unwrap();
        let file = context.data_dir().join(crate::schedule::STORE_FILE);
        let original = std::fs::read(&file).unwrap();
        for doc in [r#"{"mode":"reserved"}"#, "{broken"] {
            std::fs::write(context.data_dir().join("mode.json"), doc).unwrap();
            let expected = crate::social_state::mode_stamp_now(context)
                .unwrap_err()
                .into_http();
            for action in ["edit", "pause", "resume", "cancel", "run"] {
                let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                let record = waits.clone();
                let _restore = Restore(MODE_READ_TEST_HOOK.with(|slot| {
                    slot.replace(Some(Box::new(move |wait| record.borrow_mut().push(wait))))
                }));
                let result = item_action(
                    front::AdminCaller::new(context),
                    &item.id,
                    action,
                    &serde_json::Map::new(),
                );
                assert_eq!(*waits.borrow(), [Duration::ZERO]);
                assert_eq!(std::fs::read(&file).unwrap(), original);
                assert_eq!(result.unwrap_err(), expected, "{action}");
            }
        }
    }

    #[test]
    fn mode_console_reminder_approval_uses_one_immediate_selection() {
        use crate::schedule::{Creator, NewItem, PendingApprovalRequest, Repeat};
        let fixture = Fixture::new("approval");
        let store = ScheduleStore::new(&fixture.context);
        let now = crate::parity_clock::now_ms();
        let pending = store.request_group_approval(PendingApprovalRequest::Create(NewItem {
            creator: Creator::Her, conversation: "group:420042".into(), text: "fixture".into(),
            at: now + 3_600_000, repeat: Repeat::Once, target_user_id: None, target_name: None,
        }), now).unwrap();
        let caller = front::AdminCaller::new(&fixture.context);
        let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = waits.clone();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |wait| seen.borrow_mut().push(wait)));
        });
        let result = approval_action(caller, &pending.id, "approve");
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(result.unwrap().0, 200);
        assert_eq!(*waits.borrow(), [Duration::ZERO]);
        assert!(store.pending_approvals().unwrap().is_empty());
    }

    #[test]
    fn non_schedule_paths_are_left_to_the_console() {
        for path in ["/api/status", "/api/tasks", "/api/tasks/runs", "/api/schedulex", "/schedule", "/"] {
            assert!(!is_schedule_path(path), "{path}");
        }
        for path in [
            "/api/schedule",
            "/api/schedule/tasks",
            "/api/schedule/runs",
            "/api/schedule/runs/run-1",
            "/api/schedule/runs/run-1/log",
            "/api/schedule/lifecycle",
            "/api/schedule/system:backup/run",
        ] {
            assert!(is_schedule_path(path), "{path}");
        }
    }

    #[test]
    fn tasks_list_schedule_next_run_desired_state_and_legacy_dispositions() {
        let f = Fixture::new("list");
        let (status, body) = f.call("GET", "/api/schedule/tasks", &[], "");
        assert_eq!(status, 200);
        let tasks = body["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), REGISTRY.len());
        let backup = tasks.iter().find(|t| t["id"] == "backup").unwrap();
        assert_eq!(backup["schedule"], "每天 04:00");
        assert_eq!(backup["enabled"], true);
        assert_eq!(backup["nextRunAt"], 1_793_289_600_000i64 + 4 * 3_600_000);
        assert_eq!(backup["replaces"], "QQBot-Backup");
        assert!(!tasks.iter().any(|t| t["id"] == "ab-report"));
        assert_eq!(body["desired"]["state"], "running");
        let legacy = body["legacy"].as_array().unwrap();
        assert_eq!(legacy.len(), 10);
        let shadow = legacy.iter().find(|t| t["name"] == "QQBot-RBridgeShadow").unwrap();
        assert_eq!(shadow["disposition"], "retired");

        f.api.desired.write(DesiredState::Stopped, "cli", "rollback", None, 1).unwrap();
        let (_, body) = f.call("GET", "/api/schedule/tasks", &[], "");
        assert_eq!(body["desired"]["state"], "stopped");
        assert_eq!(body["desired"]["record"]["reason"], "rollback");
        std::fs::write(f.api.desired.path(), "{").unwrap();
        let (_, body) = f.call("GET", "/api/schedule/tasks", &[], "");
        assert_eq!(body["desired"]["state"], "unknown");
    }

    #[test]
    fn manual_trigger_is_deduplicated_and_reports_the_real_result() {
        let f = Fixture::new("trigger");
        let (status, started) = f.call(
            "POST",
            "/api/schedule/system:backup/run",
            &[],
            r#"{"confirm":true,"requestId":"req-click-0001"}"#,
        );
        assert_eq!(status, 202, "{started}");
        assert_eq!(started["state"], "queued", "accepted, not reported as done");
        let run_id = started["runId"].as_str().unwrap().to_string();
        f.wait_state(&run_id, false);

        // double click: same request id, same run
        let (status, again) = f.call(
            "POST",
            "/api/schedule/system:backup/run",
            &[],
            r#"{"confirm":true,"requestId":"req-click-0001"}"#,
        );
        assert_eq!((status, again["duplicate"].clone(), again["runId"].as_str()), (200, json!(true), Some(run_id.as_str())));
        // another click while it runs: refused, pointing at the running run
        let (status, busy) = f.call(
            "POST",
            "/api/schedule/system:backup/run",
            &[],
            r#"{"confirm":true,"requestId":"req-click-0002"}"#,
        );
        assert_eq!((status, busy["runId"].as_str()), (409, Some(run_id.as_str())));
        let (_, list) = f.call("GET", "/api/schedule/tasks", &[], "");
        assert_eq!(list["tasks"].as_array().unwrap().iter().find(|t| t["id"] == "backup").unwrap()["running"], true);

        f.release();
        let run = f.wait_state(&run_id, true);
        assert_eq!((run["state"].clone(), run["exitCode"].clone(), run["source"].clone()), (json!("failed"), json!(2), json!("manual")));
        assert_eq!(run["reason"], "exit code 2");
        assert_eq!(run["by"], "console");
        assert!(run["startedAt"].is_number() && run["endedAt"].is_number());
        let (_, runs) = f.call("GET", "/api/schedule/runs", &[("task", "backup")], "");
        assert_eq!(runs["runs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn trigger_input_is_validated_and_only_registered_tasks_run() {
        let f = Fixture::new("validate");
        assert_eq!(f.call("POST", "/api/schedule/system:rm%20-rf/run", &[], r#"{"confirm":true,"requestId":"req-valid-001"}"#).0, 404);
        assert_eq!(f.call("POST", "/api/schedule/system:../backup/run", &[], r#"{"confirm":true,"requestId":"req-valid-001"}"#).0, 404);
        assert_eq!(f.call("POST", "/api/schedule/system:backup/run", &[], "not json").0, 400);
        assert_eq!(f.call("POST", "/api/schedule/system:backup/run", &[], "[]").0, 400);
        assert_eq!(f.call("POST", "/api/schedule/system:backup/run", &[], "{}").0, 400);
        assert_eq!(f.call("POST", "/api/schedule/system:backup/run", &[], r#"{"requestId":"req-valid-001"}"#).0, 400);
        assert_eq!(f.call("POST", "/api/schedule/system:backup/run", &[], r#"{"confirm":true,"requestId":"x"}"#).0, 400);
        assert_eq!(f.call("POST", "/api/schedule/system:backup/run", &[], r#"{"confirm":true,"requestId":"has space here"}"#).0, 400);
        assert_eq!(f.call("GET", "/api/schedule/system:backup/run", &[], "").0, 405);
        assert_eq!(f.call("POST", "/api/schedule/tasks", &[], "{}").0, 405);
        assert_eq!(f.call("GET", "/api/schedule/nothing", &[], "").0, 404);
        assert_eq!(f.call("GET", "/api/schedule/runs", &[("task", "nope")], "").0, 404);
        assert_eq!(f.call("GET", "/api/schedule/runs", &[("limit", "-1")], "").0, 400);
        assert!(f.api.dispatcher.store().list(&RunQuery::default()).unwrap().runs.is_empty());
        // the same request id cannot start a second task
        assert_eq!(f.call("POST", "/api/schedule/system:backup/run", &[], r#"{"confirm":true,"requestId":"req-shared-01"}"#).0, 202);
        assert_eq!(f.call("POST", "/api/schedule/system:memory-digest/run", &[], r#"{"confirm":true,"requestId":"req-shared-01"}"#).0, 409);
    }

    #[test]
    fn logs_are_redacted_paged_and_hide_chat_output() {
        let f = Fixture::new("logs");
        f.release();
        let (_, backup) = f.call("POST", "/api/schedule/system:backup/run", &[], r#"{"confirm":true,"requestId":"req-logs-0001"}"#);
        let (_, digest) = f.call("POST", "/api/schedule/system:memory-digest/run", &[], r#"{"confirm":true,"requestId":"req-logs-0002"}"#);
        let backup_id = backup["runId"].as_str().unwrap();
        let digest_id = digest["runId"].as_str().unwrap();
        f.wait_state(backup_id, true);
        f.wait_state(digest_id, true);

        let (status, log) = f.call("GET", &format!("/api/schedule/runs/{backup_id}/log"), &[], "");
        assert_eq!(status, 200);
        let text = log["lines"].as_array().unwrap().iter().map(|l| l["text"].as_str().unwrap().to_string()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("hello"), "backup output is not chat-bearing: {text}");
        for secret in ["abcdef123", "123456789", "987654321"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        let (_, log) = f.call("GET", &format!("/api/schedule/runs/{digest_id}/log"), &[], "");
        assert_eq!(log["stdoutHidden"], true);
        let lines = log["lines"].as_array().unwrap();
        assert!(lines.is_empty(), "old chat-bearing stdout and stderr must both be hidden: {log}");
        assert!(!log.to_string().contains("hello"));

        let (_, page) = f.call("GET", &format!("/api/schedule/runs/{backup_id}/log"), &[("limit", "1")], "");
        assert_eq!(page["lines"].as_array().unwrap().len(), 1);
        let (_, next) = f.call("GET", &format!("/api/schedule/runs/{backup_id}/log"), &[("after", &page["nextAfter"].to_string())], "");
        assert_eq!(next["lines"][0]["n"], 2);
        assert_eq!(f.call("GET", "/api/schedule/runs/..%2Fruns/log", &[], "").0, 404);
        assert_eq!(f.call("GET", "/api/schedule/runs/backup-1-2-3/log", &[], "").0, 404);
    }

    #[test]
    fn run_history_pages_newest_first() {
        let f = Fixture::new("history");
        f.release();
        let mut ids = Vec::new();
        for i in 0..3 {
            let (_, r) = f.call("POST", "/api/schedule/system:backup/run", &[], &format!(r#"{{"confirm":true,"requestId":"req-hist-000{i}"}}"#));
            let id = r["runId"].as_str().unwrap().to_string();
            f.wait_state(&id, true);
            ids.push(id);
        }
        let (_, page) = f.call("GET", "/api/schedule/runs", &[("limit", "2")], "");
        let got: Vec<&str> = page["runs"].as_array().unwrap().iter().map(|r| r["runId"].as_str().unwrap()).collect();
        assert_eq!(got, [ids[2].as_str(), ids[1].as_str()]);
        let before = page["nextBefore"].to_string();
        let (_, rest) = f.call("GET", "/api/schedule/runs", &[("limit", "2"), ("before", &before)], "");
        assert_eq!(rest["runs"][0]["runId"], ids[0]);
        assert_eq!(rest["nextBefore"], Value::Null);
        assert_eq!(rest["runs"][0]["state"], json!(RunState::Failed));
    }

    #[test]
    fn number_masking_keeps_short_numbers() {
        assert_eq!(mask_numbers("exit 2 after 12345 ms for 1234567"), "exit 2 after 12345 ms for <num>");
    }
}
