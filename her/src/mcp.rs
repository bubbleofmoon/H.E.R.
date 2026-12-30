//! Stdio JSON-RPC MCP server. Harness and stdio share tool definitions and the conversation-bound
//! memory action handler. Neither supplies an administrator credential.

use std::io::{BufRead, Write};

use serde_json::{json, Value};

use crate::memory;
use crate::runtime::RuntimeContext;

/// 校验会话令牌：读所选运行时 `social-v2.json` 里的 agentToken。
#[cfg(test)]
fn token_ok(context: &RuntimeContext, key: &str, token: &str) -> bool {
    crate::conversation_state::ConversationState::for_runtime(context)
        .read(key)
        .ok()
        .flatten()
        .is_some_and(|conv| conv.matches_token(token))
}

#[cfg(test)]
fn get_path<'a>(cfg: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = cfg;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

#[cfg(test)]
fn set_path(cfg: &mut Value, path: &str, value: Value) -> bool {
    let mut cur = cfg;
    let segs: Vec<&str> = path.split('.').collect();
    for seg in &segs[..segs.len() - 1] {
        let Some(next) = cur.get_mut(*seg) else {
            return false;
        };
        if !next.is_object() {
            *next = json!({});
        }
        cur = next;
    }
    if let Some(obj) = cur.as_object_mut() {
        obj.insert(segs[segs.len() - 1].to_string(), value);
        return true;
    }
    false
}

/// Shared memory and settings definitions.
fn memory_tools() -> Value {
    json!({
        "tools": [
            {
                "name": "memory_write",
                "description": "保存一条长期记忆，适用于成员喜好、约定规则、踩坑经验或群内持续话题；流水碎语不要写入。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "key": {"type": "string", "description": "对话标识（group:群号 或 private:QQ号）"},
                        "token": {"type": "string", "description": "会话令牌"},
                        "content": {"type": "string", "minLength": 1, "description": "要记录的要点，单句概括且不超过 200 字"},
                        "kind": {"type": "string", "enum": ["fact","topic","thought","impression","event","preference"], "description": "类型，默认 fact"},
                        "subject": {"type": "string", "description": "关联对象或主题名，填写后更易在指代模糊时检索命中"},
                        "tags": {"type": "string", "description": "逗号分隔的标签"},
                        "importance": {"type": "number", "minimum": 0, "maximum": 1, "description": "重要度 0~1，默认 0.5"},
                        "occurredAt": {"type": "string", "description": "事件发生日期或时间（如 2026-12-01），与保存时间分开；仅 kind=event 时使用"},
                        "participants": {"type": "array", "items": {"type": "string"}, "description": "事件参与者列表；仅 kind=event 时使用"},
                        "sources": {
                            "type": "array",
                            "items": {
                                "anyOf": [
                                    {"type": "string"},
                                    {
                                        "type": "object",
                                        "properties": {
                                            "conversation": {"type": "string"},
                                            "messageSeq": {"type": "integer"},
                                            "messageId": {"type": "string"},
                                            "quote": {"type": "string"}
                                        }
                                    }
                                ]
                            },
                            "description": "来源引用列表；仅 kind=event 时使用"
                        }
                    },
                    "required": ["key", "token", "content"]
                }
            },
            {
                "name": "memory_search",
                "description": "用 query 检索长期记忆，或仅传 directory=true 列出有权读取的记忆主题（无正文）。两者只能选一。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "key": {"type": "string"},
                        "token": {"type": "string"},
                        "query": {"type": "string", "description": "关键词或主题词，避免填入长整句"},
                        "directory": {"type": "boolean", "enum": [true], "description": "仅列主题，不能同时提供 query、limit 或 kinds"},
                        "limit": {"type": "number", "minimum": 1, "maximum": 50, "description": "返回条数上限，默认 8"},
                        "kinds": {"type": "string", "description": "逗号分隔的类型过滤列表"}
                    },
                    "additionalProperties": false,
                    "required": ["key", "token"]
                }
            },
            {
                "name": "history_lookup",
                "description": "只读当前对话的原文记录。三选一：以 aroundSeq 为中心查看前后消息，按 fromSeq 到 toSeq 闭区间读取，或用 keyword、speaker、fromDate、toDate 任意组合查找。序号为本地记录编号。内容缺失时请勿猜测。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "key": {"type": "string", "description": "当前对话标识"},
                        "token": {"type": "string", "description": "留空，由当前对话绑定"},
                        "aroundSeq": {"type": "integer", "minimum": 1},
                        "radius": {"type": "integer", "minimum": 0, "maximum": 9, "description": "仅用于 aroundSeq，默认前后各 3 条"},
                        "fromSeq": {"type": "integer", "minimum": 1},
                        "toSeq": {"type": "integer", "minimum": 1},
                        "keyword": {"type": "string", "minLength": 1, "description": "正文关键词"},
                        "speaker": {"type": "string", "minLength": 1, "description": "发言人的账号或显示名，完全匹配"},
                        "fromDate": {"type": "string", "description": "起始日期 YYYY-MM-DD（含）"},
                        "toDate": {"type": "string", "description": "结束日期 YYYY-MM-DD（含）"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 20}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "memory_forget",
                "description": "删掉一条记忆（按 id）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "key": {"type": "string"},
                        "token": {"type": "string"},
                        "id": {"type": "number", "description": "记忆 id（来自 memory_search 的 #编号）"}
                    },
                    "required": ["key", "token", "id"]
                }
            },
            {
                "name": "memory_acl",
                "description": "管理记忆读取授权（grant / revoke / list）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "key": {"type": "string"},
                        "token": {"type": "string"},
                        "action": {"type": "string", "enum": ["grant", "revoke", "list"]},
                        "readerType": {"type": "string", "enum": ["session", "person", "team"]},
                        "readerId": {"type": "string"},
                        "readType": {"type": "string", "enum": ["session", "person", "team", "*"]},
                        "readId": {"type": "string"}
                    },
                    "required": ["key", "token", "action"]
                }
            },
            {
                "name": "settings_get",
                "description": "读取可热改的配置项。",
                "inputSchema": {
                    "type": "object",
                    "properties": {"key": {"type": "string"}, "token": {"type": "string"}, "settingKey": {"type": "string"}},
                    "required": ["key", "token"]
                }
            },
            {
                "name": "settings_set",
                "description": "修改一个可热改的配置项（立即生效）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "key": {"type": "string"},
                        "token": {"type": "string"},
                        "settingKey": {"type": "string"},
                        "value": {"anyOf": [{"type":"string"},{"type":"number"},{"type":"boolean"}]}
                    },
                    "required": ["key", "token", "settingKey", "value"]
                }
            }
        ]
    })
}

/// The QQ and memory/settings call schemas in registration order.
pub fn tool_list(cfg: &Value) -> Value {
    let mut tools = crate::qq_tools::registered_tools(cfg);
    if let Some(extra) = memory_tools().get("tools").and_then(|t| t.as_array()) {
        tools.extend(extra.iter().cloned());
    }
    json!({ "tools": tools })
}

/// The model-visible snowluma-safe tools for the selected mode. The shared server can
/// serve several conversations, so without a bound key it offers the mode's union.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn discovered_tools(
    cfg: &Value,
    mode: Option<crate::config::Mode>,
    key: Option<&str>,
) -> Vec<Value> {
    discovered_tools_for_runtime(None, cfg, mode, key)
}

/// Runtime-aware `discovered_tools` resolving per-conversation store overrides (such as `conversation.voiceTts`).
pub(crate) fn discovered_tools_for_runtime(
    context: Option<&RuntimeContext>,
    cfg: &Value,
    mode: Option<crate::config::Mode>,
    key: Option<&str>,
) -> Vec<Value> {
    use crate::config::Mode;
    use crate::harness::profile::Profile;

    let Some(mode) = mode else {
        return Vec::new();
    };
    let profile = if let Some(key) = key {
        if !crate::social_state::participation_admitted(cfg, mode, key) {
            return Vec::new();
        }
        Profile::of_conversation(cfg, mode, key)
    } else {
        let has_owner = crate::config::owner_id(cfg).is_some();
        match mode {
            Mode::ChatOnly if has_owner => Some(Profile::OwnerPrivate),
            Mode::ChatOnly => Some(Profile::Chat),
            Mode::ClosedAgent if has_owner => Some(Profile::ClosedAgent),
            Mode::Mimic if has_owner => Some(Profile::Reserved2Owner),
            Mode::Mimic => Some(Profile::Reserved2),
            Mode::ClosedAgent => None,
        }
    };
    let Some(profile) = profile else {
        return Vec::new();
    };
    tool_list(cfg)["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tool| {
            let name = tool["name"].as_str().unwrap_or_default();
            // The Admin agent's approved group send belongs to the harness interaction handler.
            !(mode == Mode::ClosedAgent && name == "qq_send_group_message")
                && profile.allows_tool_for_runtime(context, cfg, key, name)
        })
        .cloned()
        .collect()
}

/// Execute a tool using the caller's explicit runtime selection.
#[cfg(test)]
pub fn call_tool(
    name: &str,
    args: &Value,
    context: &RuntimeContext,
) -> Result<String, String> {
    call_tool_with_source(name, args, context).map(|(text, _)| text).map_err(|(_, error)| error)
}

/// Check the original fields before generic MCP validation drops unknown keys. Both the
/// direct and turn-local dispatch paths use the same selector and live token check.
fn search_action(args: &Value) -> Result<&'static str, (u16, String)> {
    let invalid = || (400, "请提供 query 或单独使用 directory=true".to_string());
    let fields = args.as_object().ok_or_else(invalid)?;
    if fields.keys().any(|key| !matches!(key.as_str(), "key" | "token" | "query" | "directory" | "limit" | "kinds")) {
        return Err(invalid());
    }
    match (args.get("query"), args.get("directory")) {
        (Some(Value::String(_)), None)
            if args.get("kinds").is_none_or(Value::is_string)
                && args.get("limit").is_none_or(|v| v.as_f64().is_some_and(|limit| (1.0..=50.0).contains(&limit))) => Ok("search"),
        (None, Some(Value::Bool(true))) if !fields.contains_key("kinds") && !fields.contains_key("limit") => Ok("index"),
        _ => Err(invalid()),
    }
}

fn memory_tool_action_name(name: &str, args: &Value) -> Result<&'static str, (u16, String)> {
    match name {
        "memory_write" => Ok("write"),
        "memory_search" => search_action(args),
        "memory_forget" => Ok("forget"),
        "memory_acl" => Ok("acl"),
        "settings_get" => Ok("settings-get"),
        "settings_set" => Ok("settings-set"),
        _ => Err((404, format!("未知工具：{name}"))),
    }
}

fn format_tool_with_source(
    name: &str,
    args: &Value,
    context: &RuntimeContext,
    source: Value,
) -> Result<(String, Value), (u16, String)> {
    let cfg = if name == "memory_search" {
        let cfg = context.load_config().map_err(|error| (503, error.to_string()))?;
        crate::model_view::with_blacklist(context, &cfg)
    } else {
        Value::Null
    };
    let text = format_tool_result(name, args, &source, &cfg).map_err(|error| (500, error))?;
    Ok((text, source))
}

fn call_tool_with_source(
    name: &str,
    args: &Value,
    context: &RuntimeContext,
) -> Result<(String, Value), (u16, String)> {
    let action = memory_tool_action_name(name, args)?;
    let source = crate::memory_actions::tool_action_with_status(context, action, args)?;
    format_tool_with_source(name, args, context, source)
}

#[cfg(test)]
std::thread_local! {
    static AFTER_MEMORY_AUTHORIZATION: std::cell::Cell<Option<fn(&RuntimeContext)>> =
        const { std::cell::Cell::new(None) };
}

fn call_tool_with_source_and_store(
    name: &str,
    args: &Value,
    context: &RuntimeContext,
    turn_store: &crate::harness::TurnMemoryStore,
    write_learning: crate::memory_actions::WriteLearning,
    verify: impl FnOnce(&RuntimeContext, &Value, crate::config::Mode) -> Result<(), (u16, String)>,
) -> Result<(String, Value), (u16, String)> {
    let action = memory_tool_action_name(name, args)?;
    let prepared = crate::memory_actions::prepare_tool_action(context, action, args, write_learning, verify)?;
    #[cfg(test)]
    if let Some(probe) = AFTER_MEMORY_AUTHORIZATION.take() {
        probe(context);
    }
    let source = turn_store.execute_tool(context, prepared)?;
    format_tool_with_source(name, args, context, source)
}

/// Render generated IDs/counters only after filtering the structured chat fields.
pub(crate) fn format_tool_result(name: &str, args: &Value, source: &Value, cfg: &Value) -> Result<String, String> {
    let result = crate::model_view::strip_model_chat_data(source, cfg);
    Ok(match name {
        "memory_write" => {
            if result["deduped"] == true {
                if result["archived"] == true {
                    format!(
                        "已存在相同记忆（#{}，已归档，当前不会参与检索）。",
                        result["id"]
                    )
                } else {
                    format!("已存在相同记忆（#{}），已更新使用时间。", result["id"])
                }
            } else {
                format!("已记住（#{}）。", result["id"])
            }
        }
        // Older canonical tool facts retain their original name solely for replay.
        "memory_index" | "memory_search" if result.get("terms").is_some() => {
            if result["total"] == 0 {
                "记忆库还是空的。".to_string()
            } else {
                let terms = result["terms"]
                    .as_array()
                    .ok_or("invalid memory index result")?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("、");
                let terms = crate::model_view::strip_from_model_text(&terms, cfg);
                format!(
                    "共 {} 条，覆盖主题：{terms}（查阅正文请调用检索工具）",
                    result["total"]
                )
            }
        }
        "memory_search" => {
            let hits: Vec<memory::Hit> =
                serde_json::from_value(result["memories"].clone()).map_err(|e| e.to_string())?;
            if hits.is_empty() {
                "未查到匹配的长期记忆。".to_string()
            } else {
                hits.iter()
                    .enumerate()
                    .map(|(i, m)| {
                        format!(
                            "{}. [#{} {}·{}{}] {}",
                            i + 1,
                            m.id,
                            m.provenance_label(),
                            m.kind,
                            m.subject
                                .as_ref()
                                .filter(|s| !s.is_empty())
                                .map(|s| format!(" · {s}"))
                                .unwrap_or_default(),
                            m.content
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        "memory_forget" => format!("已删除 #{}。", args["id"]),
        "memory_acl" => {
            let rows = result["acl"].as_array().ok_or("invalid memory ACL result")?;
            match args["action"].as_str().unwrap_or("list") {
                "grant" => format!("已授权。当前共 {} 条授权。", rows.len()),
                "revoke" => format!("已撤销。当前共 {} 条授权。", rows.len()),
                _ if rows.is_empty() => "还没有任何授权。".to_string(),
                _ => rows
                    .iter()
                    .map(|a| {
                        format!(
                            "[#{}] {}:{} 可读 {}:{} ({})",
                            a["id"],
                            a["reader_type"].as_str().unwrap_or(""),
                            a["reader_id"].as_str().unwrap_or(""),
                            a["read_type"].as_str().unwrap_or(""),
                            a["read_id"].as_str().unwrap_or(""),
                            a["level"].as_str().unwrap_or("")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            }
        }
        "settings_get" => {
            if let Some(path) = args
                .get("settingKey")
                .or_else(|| args.get("setting"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                format!("{path} = {}", result.get("value").map(Value::to_string).unwrap_or_else(|| "undefined".to_string()))
            } else {
                let mut lines = result["settings"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(k, v)| format!("{k} = {v}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                lines.push_str(&format!(
                    "\n\n禁止在聊天中更改：{}",
                    result["readonly"].as_str().unwrap_or("")
                ));
                lines
            }
        }
        "settings_set" => {
            let key = result["key"].as_str().unwrap_or("");
            let note = result["note"].as_str().unwrap_or("");
            // Only a registry setting's reply names its value. A config.json setting's reply names the key alone, so the
            // owner's raw value never reaches the model.
            if crate::settings::chat_setting(key).is_some() {
                format!("已改 {key} = {}。{note}", result["value"])
            } else {
                format!("已改 {key}。{note}")
            }
        }
        _ => return Err("unknown memory/settings result".into()),
    })
}

/// Protocol versions the JS server (MCP SDK 1.30) negotiates; an unknown request gets the latest.
const SUPPORTED_PROTOCOLS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];
const SERVER_NAME: &str = "snowluma-safe";
/// Same string as the JS server so that clients see an identical `serverInfo`.
const SERVER_VERSION: &str = "0.2.0-r4";

fn text_outcome(text: String, is_error: bool) -> Value {
    if is_error {
        json!({ "content": [{ "type": "text", "text": text }], "isError": true })
    } else {
        json!({ "content": [{ "type": "text", "text": text }] })
    }
}

fn received_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
        Some(Value::String(_)) => "string",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
    }
}

/// One zod `invalid_type` issue: `(path, expected, received)`.
type Issue = (Vec<&'static str>, &'static str, &'static str);

fn issues_error(issues: &[Issue]) -> String {
    let list: Vec<Value> = issues
        .iter()
        .map(|(path, expected, received)| {
            json!({
                "expected": expected, "code": "invalid_type", "path": path,
                "message": format!("Invalid input: expected {expected}, received {received}")
            })
        })
        .collect();
    serde_json::to_string_pretty(&Value::Array(list)).unwrap_or_default()
}

/// `field` of an object `params`, checked against a zod `expected` kind (`record` and `object` both mean a JSON
/// object; arrays are neither). `required` fields also report `undefined`.
fn check_field(params: &Value, path: &[&'static str], expected: &'static str, required: bool, issues: &mut Vec<Issue>) {
    let value = path.iter().skip(1).try_fold(params, |cur, key| cur.get(*key));
    let ok = match (expected, value) {
        (_, None) => !required,
        ("string", Some(v)) => v.is_string(),
        (_, Some(v)) => v.is_object(),
    };
    if !ok {
        issues.push((path.to_vec(), expected, received_name(value)));
    }
}

/// The SDK's request-schema checks that precede dispatch (params shape of `initialize`, `tools/list`, `tools/call`).
fn request_issues(method: &str, params: Option<&Value>) -> Vec<Issue> {
    let mut issues = Vec::new();
    match method {
        "initialize" => match params {
            Some(p) if p.is_object() => {
                check_field(p, &["params", "protocolVersion"], "string", true, &mut issues);
                check_field(p, &["params", "capabilities"], "object", true, &mut issues);
                match p.get("clientInfo") {
                    Some(info) if info.is_object() => {
                        check_field(p, &["params", "clientInfo", "name"], "string", true, &mut issues);
                        check_field(p, &["params", "clientInfo", "version"], "string", true, &mut issues);
                    }
                    other => issues.push((vec!["params", "clientInfo"], "object", received_name(other))),
                }
            }
            other => issues.push((vec!["params"], "object", received_name(other))),
        },
        "tools/list" => {
            if let Some(p) = params.filter(|p| p.is_object()) {
                check_field(p, &["params", "cursor"], "string", false, &mut issues);
            }
        }
        "tools/call" => match params {
            Some(p) if p.is_object() => {
                check_field(p, &["params", "name"], "string", true, &mut issues);
                check_field(p, &["params", "arguments"], "record", false, &mut issues);
                check_field(p, &["params", "task"], "object", false, &mut issues);
            }
            other => issues.push((vec!["params"], "object", received_name(other))),
        },
        _ => {}
    }
    issues
}

/// Result (or `Err((code, message))`) of one request.
fn handle_request(
    method: &str,
    params: Option<&Value>,
    tools: &ToolDiscovery,
    server_name: &str,
    dispatch: &ToolDispatch,
) -> Result<Value, (i64, String)> {
    let issues = request_issues(method, params);
    if !issues.is_empty() {
        return Err((-32603, issues_error(&issues)));
    }
    match method {
        "initialize" => {
            let wanted = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let version = if SUPPORTED_PROTOCOLS.contains(&wanted) {
                wanted
            } else {
                SUPPORTED_PROTOCOLS[0]
            };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": { "name": server_name, "version": SERVER_VERSION }
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let params = params.expect("validated above");
            let name = params.get("name").and_then(Value::as_str).expect("validated above");
            Ok(dispatch(name, params.get("arguments")))
        }
        _ => Err((-32601, "Method not found".to_string())),
    }
}

/// The validated arguments of a registered tool, or the ready-made error outcome (unknown tool, invalid input).
pub(crate) fn prepare_call(name: &str, arguments: Option<&Value>, tools: &[Value]) -> Result<Value, Value> {
    let Some(definition) = tools
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
    else {
        return Err(text_outcome(format!("MCP error -32602: Tool {name} not found"), true));
    };
    let schema = definition
        .get("inputSchema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object"}));
    if name == "memory_search" {
        if let Some(args) = arguments {
            search_action(args).map_err(|(_, message)| {
                text_outcome(format!("MCP error -32602: Input validation error: Invalid arguments for tool {name}: {message}"), true)
            })?;
        }
    }
    let args = crate::mcp_validate::validate(&schema, arguments).map_err(|issues| {
        text_outcome(
            format!("MCP error -32602: Input validation error: Invalid arguments for tool {name}: {}", issues.join("\n")),
            true,
        )
    })?;
    // These selectors are exclusive. Reject fields discarded by the generic SDK-compatible parser.
    if name == "qq_get_message_detail" && (Some(&args) != arguments || !crate::harness::history::detail::valid(&args)) {
        return Err(text_outcome("请仅指定一个有效的本地记录编号或 QQ 消息编号。".into(), true));
    }
    if name == "history_lookup" && (Some(&args) != arguments || !crate::harness::history::valid(&args)) {
        return Err(text_outcome("请仅指定一个有效的记录范围、中心序号或检索条件。".into(), true));
    }
    Ok(args)
}

/// `tools/call` for a registered tool: validation, session defaults, dispatch, result shape.
fn call_registered(
    name: &str,
    arguments: Option<&Value>,
    tools: &[Value],
    context: &RuntimeContext,
    bound_key: &str,
) -> Value {
    let mut args = match prepare_call(name, arguments, tools) {
        Ok(args) => args,
        Err(outcome) => return outcome,
    };
    if matches!(name, "memory_search" | "history_lookup" | "qq_get_message_detail") {
        let bound_token = std::env::var("QQ_SESSION_TOKEN").unwrap_or_default();
        for (field, bound) in [("key", bound_key), ("token", bound_token.trim())] {
            if !bound.is_empty() {
                if args[field].as_str().is_some_and(|s| !s.is_empty() && s != bound) {
                    return text_outcome("工具会话与当前会话不符".to_string(), true);
                }
                args[field] = json!(bound);
            }
        }
    }
    if name.starts_with("qq_") {
        // Clients may supply session defaults through the environment.
        let env_key = std::env::var("QQ_SESSION_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        let env_token = std::env::var("QQ_SESSION_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        if let Some(obj) = args.as_object_mut() {
            let absent = |obj: &serde_json::Map<String, Value>, k: &str| !matches!(obj.get(k), Some(Value::String(s)) if !s.is_empty());
            if !env_token.is_empty() && absent(obj, "token") {
                obj.insert("token".to_string(), Value::String(env_token));
            }
            if !env_key.is_empty() && absent(obj, "key") {
                obj.insert("key".to_string(), Value::String(env_key));
            }
        }
    }
    call_prepared(name, &args, context)
}

/// Shared in-process dispatch after schema validation and explicit session binding.
pub(crate) fn call_prepared(name: &str, args: &Value, context: &RuntimeContext) -> Value {
    call_prepared_inner(name, args, context, false)
}

/// Canonical harness tool facts keep source data for later field-aware model copies.
pub(crate) fn call_prepared_recorded(name: &str, args: &Value, context: &RuntimeContext) -> Value {
    call_prepared_inner(name, args, context, true)
}

/// Canonical harness memory tool dispatch using the turn's scoped store provider.
pub(crate) fn call_prepared_recorded_with_store(
    name: &str,
    args: &Value,
    context: &RuntimeContext,
    turn_store: &crate::harness::TurnMemoryStore,
    write_learning: crate::memory_actions::WriteLearning,
    verify: impl FnOnce(&RuntimeContext, &Value, crate::config::Mode) -> Result<(), (u16, String)>,
) -> Value {
    format_memory_tool_outcome(
        name,
        args,
        true,
        call_tool_with_source_and_store(name, args, context, turn_store, write_learning, verify),
    )
}

fn format_memory_tool_outcome(
    name: &str,
    args: &Value,
    recorded: bool,
    result: Result<(String, Value), (u16, String)>,
) -> Value {
    match result {
        Ok((text, source)) => {
            let mut outcome = text_outcome(text, false);
            if recorded && name.starts_with("memory_") {
                // Only formatter inputs: never persist the bound agent token or arbitrary arguments.
                let args: serde_json::Map<String, Value> = ["id", "action"]
                    .into_iter()
                    .filter_map(|key| args.get(key).map(|value| (key.into(), value.clone())))
                    .collect();
                outcome["_meta"] =
                    json!({"herMemoryResult":{"v":1,"name":name,"args":args,"data":source}});
            }
            outcome
        }
        Err((status, error)) => {
            let prefix = match name {
                "memory_write" => "写入失败",
                "memory_search" => "检索失败",
                "memory_forget" => "删除失败",
                "memory_acl" => "权限操作失败",
                "settings_set" => "改配置失败",
                _ => "读取失败",
            };
            let class = if (400..500).contains(&status) {
                "refusal"
            } else {
                "error"
            };
            let mut outcome = text_outcome(format!("{prefix}：{error}"), true);
            outcome["structuredContent"] = json!({"class": class});
            outcome
        }
    }
}

fn call_prepared_inner(name: &str, args: &Value, context: &RuntimeContext, recorded: bool) -> Value {
    if recorded && name == "qq_get_message_detail" {
        return crate::harness::history::detail::lookup(context, args, true)
            .unwrap_or_else(|_| text_outcome("当前无法读取这条消息。".into(), true));
    }
    if name == "history_lookup" {
        return crate::harness::history::lookup(context, args, recorded)
            .unwrap_or_else(|_| text_outcome("当前无法读取这段记录。".into(), true));
    }
    if name.starts_with("qq_") {
        let outcome = if recorded {
            crate::qq_tools::call_tool_recorded(name, args, context)
        } else {
            crate::qq_tools::call_tool(name, args, context)
        };
        let mut result = if outcome.is_error {
            json!({ "content": outcome.content, "isError": true })
        } else {
            json!({ "content": outcome.content })
        };
        if outcome.delivery_unknown {
            result["_meta"] = json!({"herDelivery":"unknown"});
        }
        return result;
    }
    format_memory_tool_outcome(name, args, recorded, call_tool_with_source(name, args, context))
}

fn menu_config(context: &RuntimeContext, mode: Option<crate::config::Mode>, key: &str) -> Option<Value> {
    if key.is_empty() {
        context.load_config_document().ok()
    } else {
        context.load_config_in_mode(Some(mode?)).ok()
    }
}

fn serve_handlers(context: &RuntimeContext, key: &str) -> (ToolDiscovery, ToolDispatch) {
    use std::sync::Arc;
    let discovery_context = context.clone();
    let list_key = key.to_string();
    let tools: ToolDiscovery = Arc::new(move || {
        let mode = crate::social_state::mode_checked(&discovery_context).ok();
        let key = list_key.trim();
        let Some(cfg) = menu_config(&discovery_context, mode, key) else {
            return Vec::new();
        };
        discovered_tools_for_runtime(Some(&discovery_context), &cfg, mode, (!key.is_empty()).then_some(key))
    });
    let dispatch_context = context.clone();
    let call_key = key.to_string();
    let dispatch: ToolDispatch = Arc::new(move |name, arguments| {
        let mode = crate::social_state::mode_checked(&dispatch_context).ok();
        let key = call_key.trim();
        let current_tools = match menu_config(&dispatch_context, mode, key) {
            Some(cfg) => discovered_tools_for_runtime(
                Some(&dispatch_context),
                &cfg,
                mode,
                (!key.is_empty()).then_some(key),
            ),
            // Unbound memory/settings calls report structured config errors from `memory_actions`,
            // while `qq_*` tools remain blocked when config cannot be loaded.
            None if mode.is_some() && key.is_empty() => memory_tools()
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            None => Vec::new(),
        };
        call_registered(name, arguments, &current_tools, &dispatch_context, key)
    });
    (tools, dispatch)
}

/// stdio JSON-RPC loop bound to an explicit runtime context. Requests run concurrently (a long
/// `qq_wait_for_messages` must not hold up another session's tool calls); responses are written whole.
pub fn serve(context: &RuntimeContext) -> std::io::Result<()> {
    let key = std::env::var("QQ_SESSION_KEY").unwrap_or_default();
    let (tools, dispatch) = serve_handlers(context, &key);
    serve_stdio(SERVER_NAME, tools, dispatch)
}

/// The config document the served tool list and call schemas are built from, from the loader (`{}` when it cannot be read).
#[cfg(test)]
pub(crate) fn served_config(context: &RuntimeContext) -> Value {
    context.load_config_document().unwrap_or_else(|_| json!({}))
}

pub(crate) type ToolDiscovery = std::sync::Arc<dyn Fn() -> Vec<Value> + Send + Sync>;

/// How a server answers `tools/call` for a tool name (after the protocol layer has parsed the request).
pub(crate) type ToolDispatch = std::sync::Arc<dyn Fn(&str, Option<&Value>) -> Value + Send + Sync>;

/// The stdio JSON-RPC protocol shared by every MCP server of this binary (SDK-compatible envelope handling).
pub(crate) fn serve_stdio(
    server_name: &'static str,
    tools: ToolDiscovery,
    dispatch: ToolDispatch,
) -> std::io::Result<()> {
    use std::sync::{Arc, Mutex};
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let stdin = std::io::stdin();
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        // Unparsable lines and messages that are not JSON-RPC 2.0 requests are dropped silently (as the SDK does).
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if req.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            continue;
        }
        let Some(method) = req
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        // Notifications (no id) get no answer.
        let Some(id) = req.get("id").cloned() else {
            continue;
        };
        // Frozen SDK RequestIdSchema: string | number().int(). Invalid envelopes
        // are dropped before dispatch, so an uncorrelatable request cannot send.
        if !id.is_string()
            && !id
                .as_f64()
                .is_some_and(|n| n.is_finite() && n.fract() == 0.0)
        {
            continue;
        }
        // The SDK's request envelope: `params` (and its `_meta`) must be objects, otherwise the message is dropped.
        // `params: null` is the one exception kept from ticket 14: it is answered (the JS server stays silent).
        let params = req.get("params").cloned();
        if params.as_ref().is_some_and(|p| !p.is_null() && (!p.is_object() || p.get("_meta").is_some_and(|m| !m.is_object()))) {
            continue;
        }
        workers.retain(|w| !w.is_finished());
        const MAX_IN_FLIGHT_REQUESTS: usize = 64;
        if workers.len() >= MAX_IN_FLIGHT_REQUESTS {
            if let Ok(mut stdout) = out.lock() {
                let resp = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "Too many in-flight MCP requests"}});
                let _ = writeln!(stdout, "{resp}");
                let _ = stdout.flush();
            }
            continue;
        }
        let (tools, worker_out, dispatch) = (Arc::clone(&tools), Arc::clone(&out), Arc::clone(&dispatch));
        let worker_id = id.clone();
        let worker = std::thread::Builder::new().name("mcp-request".into()).spawn(move || {
            let resp = match handle_request(&method, params.as_ref(), &tools, server_name, &dispatch) {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": worker_id, "result": result }),
                Err((code, message)) => json!({ "jsonrpc": "2.0", "id": worker_id, "error": { "code": code, "message": message } }),
            };
            if let Ok(mut stdout) = worker_out.lock() {
                let _ = writeln!(stdout, "{resp}");
                let _ = stdout.flush();
            }
        });
        match worker {
            Ok(worker) => workers.push(worker),
            Err(_) => {
                if let Ok(mut stdout) = out.lock() {
                    let resp = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "MCP request worker unavailable"}});
                    let _ = writeln!(stdout, "{resp}");
                    let _ = stdout.flush();
                }
            }
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_list_merges_memory_and_qq() {
        let cfg = json!({"socialV2": {"voice": {"enabled": true}, "tools": {"sendVoice": true, "setStickerRemark": true}}});
        let v = tool_list(&cfg);
        let tools = v.get("tools").and_then(|t| t.as_array()).unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|t| t.get("name")?.as_str())
            .collect();
        let mem = names
            .iter()
            .filter(|n| n.starts_with("memory_") || n.starts_with("settings_"))
            .count();
        let qq = names.iter().filter(|n| n.starts_with("qq_")).count();
        let history = names.iter().filter(|n| **n == "history_lookup").count();
        let expected_qq = crate::qq_tools::registered_tools(&cfg).len();
        assert_eq!(mem, 6, "memory 系列应有 6 个工具");
        assert_eq!(qq, expected_qq, "qq_* 工具数应与 registered_tools 一致");
        assert_eq!(history, 1, "应注册 history_lookup 工具");
        assert_eq!(
            tools.len(),
            mem + qq + history,
            "合计应等于 mem + qq + history"
        );
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "工具名不得重复");
    }

    #[test]
    fn settings_path_helpers() {
        let mut cfg = json!({"socialV2": {"send": {"maxSendPerMinute": 8}}});
        assert_eq!(
            get_path(&cfg, "socialV2.send.maxSendPerMinute"),
            Some(&json!(8))
        );
        assert!(set_path(
            &mut cfg,
            "socialV2.send.maxSendPerMinute",
            json!(5)
        ));
        assert_eq!(
            get_path(&cfg, "socialV2.send.maxSendPerMinute"),
            Some(&json!(5))
        );
        assert!(!set_path(&mut cfg, "不存在的.路径", json!(1)));
    }

    #[test]
    fn invalid_token_rejected() {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!("her-mcp-invalid-token-{}", std::process::id())),
            &json!({"consoleToken": "fixture-mcp-token"}),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        assert!(!token_ok(&context, "group:1", ""));
    }

    #[test]
    fn r6_restore_turn_memory_excludes_restore_from_authorization_through_execution() {
        use crate::runtime::RuntimeArea;

        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-mcp-restore-")),
            &json!({"consoleToken":"fixture-mcp-token", "allow":{"groups":[101]}}),
            &json!({"model":"http://127.0.0.1:1", "onebot":"http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let token = crate::social_state::ensure_or_rotate(&context, "group:101", false).unwrap();
        let provider = crate::harness::TurnMemoryStore::new();
        let opens = memory::install_open_probe(&context);
        let dispatch = |name: &str, args: Value| {
            AFTER_MEMORY_AUTHORIZATION.set(Some(|ctx| {
                drop(crate::conversation_state::try_acquire(ctx).expect("social gate still held"));
                let restore = ctx.open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock");
                assert_eq!(
                    restore.err().as_deref(),
                    Some("runtime file is already locked"),
                    "restore could replace memory.db after authorization"
                );
            }));
            let result =
                call_prepared_recorded_with_store(
                    name, &args, &context, &provider, crate::memory_actions::WriteLearning::Current,
                    |_, _, _| Ok(()),
                );
            assert!(AFTER_MEMORY_AUTHORIZATION.take().is_none());
            assert_ne!(result["isError"], true);
            drop(
                context
                    .open_locked_file(RuntimeArea::Data, "locks/restore-writers.lock")
                    .expect("tool retained the restore gate"),
            );
            result["_meta"]["herMemoryResult"]["data"].clone()
        };
        let written = dispatch(
            "memory_write",
            json!({"key":"group:101", "token":token, "content":"violet"}),
        );
        let forgotten = dispatch(
            "memory_forget",
            json!({"key":"group:101", "token":token, "id":written["id"]}),
        );
        assert_eq!(forgotten["ok"], true);
        assert_eq!(opens.opens(), 2);
    }

    #[test]
    fn memory_search_bound_server_refuses_other_live_keys_and_invalid_direct_selectors() {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-directory-")),
            &json!({"consoleToken":"fixture-mcp-token", "allow":{"groups":[101,202]}}),
            &json!({"model":"http://127.0.0.1:1", "onebot":"http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        let token = crate::social_state::ensure_or_rotate(&context, "group:202", false).unwrap();
        let (_, dispatch) = serve_handlers(&context, "group:101");
        let mut args = json!({"key":"group:202","token":token,"query":"unrelated"});
        let response = dispatch("memory_search", Some(&args));
        assert_eq!(response["isError"], true, "bound key was overridden: {response}");
        args["directory"] = json!(true);
        assert!(call_tool("memory_search", &args, &context).is_err());
        args.as_object_mut().unwrap().remove("query");
        assert_eq!(dispatch("memory_search", Some(&args))["isError"], true);
        assert!(call_tool("memory_search", &args, &context).unwrap().contains("空"));
        args["token"] = json!("stale");
        assert!(call_tool("memory_search", &args, &context).is_err());
    }

    #[test]
    fn s4_l1_mcp_serve_dispatch_enforces_discovered_tools_parity() {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-mcp-s4-l1-")),
            &json!({
                "consoleToken": "fixture-mcp-token",
                "allow": { "groups": [101], "private": [] }
            }),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = RuntimeContext::from_root(&fixture.0).unwrap();

        // Case 1: Denied session key hides qq_status from tools/list and must refuse tools/call.
        let (tools, dispatch) = serve_handlers(&context, "group:999");
        assert!(tools().is_empty(), "denied session key must advertise no tools");
        let denied = dispatch("qq_status", Some(&json!({})));
        assert_eq!(denied["isError"], json!(true), "{denied}");
        let msg = denied["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            msg.contains("Tool qq_status not found"),
            "dispatch must reject qq_status when unadvertised for denied session: {denied}"
        );

        // Case 2: Corrupt mode.json hides all tools from tools/list and must refuse tools/call.
        std::fs::write(fixture.0.join("data/mode.json"), b"{corrupt").unwrap();
        let (tools, dispatch) = serve_handlers(&context, "");
        assert!(tools().is_empty(), "corrupt mode.json must advertise no tools");
        let corrupt = dispatch("qq_status", Some(&json!({})));
        assert_eq!(corrupt["isError"], json!(true), "{corrupt}");
        let msg = corrupt["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            msg.contains("Tool qq_status not found"),
            "dispatch must reject qq_status when mode.json is corrupt: {corrupt}"
        );
    }
}
