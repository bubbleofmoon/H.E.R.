//! The `qq_*` MCP tools (port of `qq-bridge/src/mcp-snowluma-safe.js`).
//!
//! Recorded tool definitions live in `spec/tools-snowluma-safe.json`, with current wait guidance
//! applied at registration. Tools are thin console clients; authorization belongs to the console
//! (`x-agent-token`). Wait deadlines cover batching and the reserved final observation. Registration
//! follows `TOOL_CONFIG_FLAGS` and the sticker, voice and image switches.

use serde_json::{json, Map, Value};

use crate::model_view::serialize_model_data;
use crate::runtime::RuntimeContext;

const SPEC: &str = include_str!("../spec/tools-snowluma-safe.json");

/// Result of one tool call as the MCP `tools/call` result carries it.
pub struct ToolOutcome {
    pub content: Vec<Value>,
    pub is_error: bool,
    pub delivery_unknown: bool,
}

impl ToolOutcome {
    fn text(text: String) -> Self {
        Self { content: vec![json!({"type": "text", "text": text})], is_error: false, delivery_unknown: false }
    }
    fn error(text: String) -> Self {
        Self { content: vec![json!({"type": "text", "text": text})], is_error: true, delivery_unknown: false }
    }
}

pub fn spec() -> Value {
    serde_json::from_str(SPEC).unwrap_or_else(|_| json!({ "tools": [] }))
}

/// JS `TOOL_CONFIG_FLAGS`: tool -> `socialV2.tools.<flag>` (false removes the tool at registration).
fn tool_flag(name: &str) -> Option<&'static str> {
    Some(match name {
        "qq_get_prompt" => "getPrompt",
        "qq_get_unread_messages" => "getUnread",
        "qq_get_recent_messages" => "getRecent",
        "qq_social_state" => "socialState",
        "qq_mark_read" => "markRead",
        "qq_set_wake_config" => "setWakeConfig",
        "qq_send_burst" => "sendBurst",
        "qq_send_message" => "sendMessage",
        "qq_wait_for_messages" => "waitMessages",
        "qq_report_feedback" => "feedback",
        "qq_get_my_recent_messages" => "getMyRecent",
        "qq_get_message_detail" => "getMessageDetail",
        "qq_get_active_members" => "getActiveMembers",
        "qq_memory_append" | "qq_memory_query" | "qq_memory_remove" | "qq_memory_clear" => "memory",
        "qq_slang_query" => "slangQuery",
        "qq_slang_submit" => "slangSubmit",
        "qq_send_voice" | "qq_list_voices" | "qq_say_voice" => "sendVoice",
        "qq_send_poke" => "sendPoke",
        "qq_get_message_images" => "getImages",
        "qq_get_forward_msg" => "getForwardMsg",
        "qq_list_stickers" => "listStickers",
        "qq_get_sticker_image" => "getStickerImage",
        "qq_send_sticker" => "sendSticker",
        "qq_collect_sticker" => "collectSticker",
        "qq_get_self_image" => "getSelfImage",
        "qq_sticker_note" => "stickerNote",
        "qq_set_sticker_remark" => "setStickerRemark",
        _ => return None,
    })
}

/// Tools that need `socialV2.sticker.enabled !== false` / `socialV2.voice.enabled !== false` as well.
fn needs_sticker_system(name: &str) -> bool {
    matches!(
        name,
        "qq_list_stickers" | "qq_get_sticker_image" | "qq_send_sticker" | "qq_collect_sticker" | "qq_sticker_note" | "qq_set_sticker_remark"
    )
}

fn needs_voice_system(name: &str) -> bool {
    matches!(name, "qq_send_voice" | "qq_list_voices" | "qq_say_voice")
}

/// Is the tool registered under the effective config?
pub fn registered(name: &str, cfg: &Value) -> bool {
    if let Some(flag) = tool_flag(name) {
        if !crate::settings::tool_enabled(cfg, flag) {
            return false;
        }
    }
    if needs_sticker_system(name) && !crate::sticker::enabled(cfg) {
        return false;
    }
    if name == "qq_collect_sticker" && !crate::settings::COLLECT_ENABLED.switch(cfg) {
        return false;
    }
    if needs_voice_system(name) && !crate::settings::VOICE_ENABLED.switch(cfg) {
        return false;
    }
    true
}

/// The registered tool definitions in registration order.
pub fn registered_tools(cfg: &Value) -> Vec<Value> {
    spec()
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter(|t| t.get("name").and_then(Value::as_str).map(|n| registered(n, cfg)).unwrap_or(false))
                .map(|tool| {
                    let mut tool = tool.clone();
                    if matches!(tool["name"].as_str(), Some("qq_send_message" | "qq_send_burst")) {
                        describe_text_batch(&mut tool, cfg);
                    }
                    if matches!(tool["name"].as_str(), Some("qq_send_message" | "qq_send_burst" | "qq_reply" | "qq_send_group_message" | "qq_send_private_message")) {
                        let description = tool["description"].as_str().unwrap_or("");
                        tool["description"] = json!(format!("{description} {} 重复消息或本轮发送上限会拒绝整个批次，请遵循返回的停止指令。", crate::outbound_message::GUIDANCE));
                    }
                    if tool["name"] == "qq_wait_for_messages" {
                        let policy = crate::social_state::wait_policy(cfg);
                        tool["inputSchema"]["properties"]["purpose"]["description"] = json!("messages：等待对方下文/回复或沉睡前观察；reply：可选的短静默观察。发送工具自动控制回复节奏，首答无需先调用等待工具");
                        tool["description"] = json!(format!("发送工具自动控制回复节奏，首答无需先等待；本工具留给确实要等对方下文或沉睡观察时。等待分两种用途：reply 仅确认距末条消息是否已达 quietMs 静音时长，满足即返回，不能代替沉睡观察；messages 等到新消息后合批，每条来信重置 {}ms 窗口，从首条起最多 {}ms；你成功发送后的互动窗口（preSleepWaitMs，只有你自己的发送重新计时）内则只在有给你的消息（forYou=true）时立即返回、不合批，只有闲聊时等到互动窗口结束再一起返回。@你或管理员来信立即返回。每条 newMessages 带桥接提示 forYou（true/false）和 forYouReason；它只是提示，是否回复由你决定。返回了给你的消息的等待不占本轮次数（每轮最多与发送上限 send.maxPerTurn 相同的次数）。互动窗口结束时返回 engagementEnded=true 和退出指令，桥接让你干净地沉睡并保留唤醒配置。直接读取 newMessages 和 readThroughSeq，无需重复查询。本轮两种用途合计最多 {} 次，最后一次在需要时自动转为完整沉睡观察。waitLimitReached=true 后唯一退出指令：end this turn now: produce your final answer and make no further tool calls。不要为退出而发送消息。若最后一次等待带回给你的消息，先处理该消息；用完额度后桥接按当前唤醒配置结束本轮。需要沉睡观察时使用 messages，时长按会话指引；preSleepWaitSatisfied/Observed 表示观察资格。", policy.window_ms, policy.max_ms, policy.max_per_turn));
                        tool["inputSchema"]["properties"]["quietMs"]["description"] = json!("reply 用途的静默窗口；messages 的合批窗口由后台 batchWindowMs/batchMaxMs 决定");
                        tool["inputSchema"]["properties"]["minNewMessages"]["description"] = json!("messages 用途期望的最少新消息数，默认 1；从首条起的合批硬上限到时仍返回已收集消息。reply 和保留的沉睡观察忽略此参数");
                    }
                    tool
                })
                .collect()
        })
        .unwrap_or_default()
}

fn describe_text_batch(tool: &mut Value, cfg: &Value) {
    use crate::settings::send::{TextBatch, BURST_MAX, MAX_CHARS};

    let unified = tool["name"] == "qq_send_message";
    let purpose = if unified {
        "二代仿真模式的文本发送工具。回复较早或指代不明确的消息时可引用，群聊可点名。"
    } else {
        "二代仿真模式的群聊文本发送工具，本工具不支持引用。"
    };
    let max_chars = MAX_CHARS.integer(cfg);
    let max_messages = BURST_MAX.integer(cfg);
    let policy = TextBatch::configured(cfg);
    let messages = match policy {
        TextBatch::Merge => format!(
            "数组各段用换行合并成一条消息。每段和合并后的整条消息（含换行）最多 {max_chars} 个 UTF-16 单元。"
        ),
        TextBatch::Split => format!(
            "数组各段分别发送，每段一个气泡。请在完整句子的边界分段。一次最多 {max_messages} 条，每条最多 {max_chars} 个 UTF-16 单元。"
        ),
        TextBatch::Single => format!("一次只允许一条消息，最多 {max_chars} 个 UTF-16 单元。"),
    };
    let properties = &mut tool["inputSchema"]["properties"];
    properties["messages"]["description"] = json!(format!("接收单条文本字符串或文本数组，同时兼容传入数组的序列化文字。{messages}"));
    if unified && policy != TextBatch::Split {
        for field in ["gapMode", "gapMs", "gaps"] {
            properties[field]["description"] = json!("当前每次只发一个气泡，忽略此参数。");
        }
    }
    tool["description"] = json!(format!("{purpose}{messages}"));
}

// ----- HTTP plumbing --------------------------------------------------------------------------------------

fn post_wake_snapshot(
    context: &RuntimeContext,
    cfg: &Value,
    body: Value,
    label: &str,
) -> Result<Value, String> {
    let port = context
        .console_port()
        .or_else(|| cfg["consolePort"].as_u64().and_then(|p| u16::try_from(p).ok()))
        .ok_or_else(|| format!("{label} console port unavailable"))?;
    let endpoint = crate::loopback_http::LoopbackEndpoint::localhost_v4(port)?;
    let console_token = context.effective_console_token(cfg);
    let body = body.to_string();
    let reply = crate::loopback_http::request(
        &crate::loopback_http::TcpTransport,
        &endpoint,
        &crate::loopback_http::HttpRequest {
            method: "POST",
            path: "/api/socialV2/wake-snapshot",
            headers: &[
                ("x-console-token", console_token.as_str()),
                ("Content-Type", "application/json"),
            ],
            body: Some(body.as_bytes()),
        },
        crate::loopback_http::Deadlines::with_shared_transmit(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_secs(5),
        ),
        crate::loopback_http::ResponseLimits::new(crate::loopback_http::DEFAULT_MAX_BODY_BYTES),
    )
    .map_err(|err| err.to_qq_tools_message())?;
    if reply.status != 200 {
        return Err(format!("{label} refused: {}", reply.status));
    }
    reply
        .parse_json::<Value>(crate::loopback_http::JsonSurrogates::Strict)
        .map(|(packet, _)| packet)
}

/// Fetch the raw (unredacted) wake message snapshot packet from the console without reading `model-text-blacklist.json`.
pub(crate) fn fetch_wake_snapshot_packet(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    token: &str,
    turn: &str,
) -> Result<Option<Value>, String> {
    let packet = post_wake_snapshot(
        context,
        cfg,
        serde_json::json!({"key": key, "token": token, "turnId": turn}),
        "wake snapshot",
    )?;
    if packet.is_null() { Ok(None) } else { Ok(Some(packet)) }
}

/// Format a wake snapshot packet using an already-overlaid model-view configuration (never re-reading the blacklist).
pub(crate) fn format_wake_snapshot(packet: Option<&Value>, delivery_cfg: &Value, redact: bool) -> String {
    let Some(packet) = packet.filter(|p| !p.is_null()) else {
        return String::new();
    };
    let guidance = "下方已附带当前最新对话记录，不必再重复拉取列表；只有返回未完标记时再按已读上限接续抓取余下内容。先看懂这批对话再决定动作：要回话就调用对应发件工具（发件停顿由底层统一调度）；若返回需修订标志则先看新消息后再改发。收尾时切记只把真正看过处理好的本地已读上限 readThroughSeq（勿填平台全局消息编号）提交给已读接口或唤醒设置接口的 throughSeq 参数，剩下未处理的留给下一轮。";
    // DSH sends this text immediately. The harness keeps the original packet for replay.
    let (packet, guidance) = if redact {
        (
            crate::model_view::strip_model_chat_data(packet, delivery_cfg),
            crate::model_view::strip_from_model_text(guidance, delivery_cfg),
        )
    } else {
        (packet.clone(), guidance.to_owned())
    };
    format!("\n\n【本次消息快照】\n{packet}\n{guidance}")
}

/// Fetch and format a wake snapshot; `delivery_cfg` must already carry any blacklist overlay when `redact` is true.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn wake_snapshot(
    context: &RuntimeContext,
    delivery_cfg: &Value,
    key: &str,
    token: &str,
    turn: &str,
    redact: bool,
) -> Result<String, String> {
    let packet = fetch_wake_snapshot_packet(context, delivery_cfg, key, token, turn)?;
    Ok(format_wake_snapshot(packet.as_ref(), delivery_cfg, redact))
}

/// Query only positive urgent-message delivery evidence; never grant new receipts.
pub(crate) fn wake_delivered_urgent(context: &RuntimeContext, cfg: &Value, key: &str, token: &str, turn: &str) -> Result<Vec<i64>, String> {
    let packet = post_wake_snapshot(
        context,
        cfg,
        serde_json::json!({"key": key, "token": token, "turnId": turn, "readOnly": true}),
        "wake evidence",
    )?;
    serde_json::from_value(packet["urgentDeliveredSeqs"].clone()).map_err(|e|e.to_string())
}

/// Bridge console port. The console serves `/api/*` on `consolePort`, not on the OneBot port.
fn console_port(context: &RuntimeContext, cfg: &Value) -> Result<u16, String> {
    let configured_port = cfg
        .get("consolePort")
        .and_then(|p| p.as_u64())
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0);
    context
        .console_port()
        .filter(|port| *port != 0)
        .or(configured_port)
        .ok_or_else(|| "isolated runtime requires an explicit console port".to_string())
}

/// Selected OneBot adapter. Accepts only the selected runtime's dependency URL.
fn onebot_for_tools(context: &RuntimeContext, cfg: &Value) -> Result<crate::onebot::OneBot, String> {
    let url = context
        .dependency_url("onebot")
        .ok_or_else(|| "isolated runtime OneBot dependency is unavailable".to_string())?;
    let token = crate::onebot::access_token_from_config(cfg);
    crate::onebot::OneBot::try_new_url(url, token)
        .map_err(|_| "isolated runtime OneBot dependency is invalid".to_string())
}

/// Selected-runtime config document from the loader.
pub(crate) fn config(context: &RuntimeContext) -> Result<Value, String> {
    match context.load_config_document() {
        Ok(value) => Ok(value),
        Err(crate::runtime::ConfigReadError::Unavailable(_)) => Err("selected runtime config is unavailable".to_string()),
        Err(crate::runtime::ConfigReadError::Invalid) => Err("selected runtime config is invalid".to_string()),
    }
}

/// JS `readConsoleToken`: a configured token only counts when the bridge would accept it.
fn console_token(context: &RuntimeContext, cfg: &Value) -> String {
    let configured = cfg.get("consoleToken").map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())).unwrap_or_default();
    let configured = configured.trim();
    let valid = (16..=128).contains(&configured.len()) && configured.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if valid {
        return configured.to_string();
    }
    // The credential the selected console accepts (its generated token in `data/console-token`
    // when `consoleToken` is "").
    context.effective_console_token(cfg)
}

/// JS `errorText(value, fallback)`.
fn error_text(value: Option<&Value>, fallback: &str) -> String {
    match value {
        Some(Value::String(s)) if !s.trim().is_empty() => return s.trim().to_string(),
        Some(v @ Value::Object(_)) | Some(v @ Value::Array(_)) => {
            let text = v.to_string();
            if text != "{}" {
                return text.chars().take(500).collect();
            }
            if let Some(obj) = v.as_object() {
                for key in ["message", "msg", "error"] {
                    if let Some(Value::String(m)) = obj.get(key) {
                        if !m.trim().is_empty() {
                            return m.trim().chars().take(500).collect();
                        }
                    }
                }
            }
        }
        Some(Value::Number(n)) => return n.to_string(),
        Some(Value::Bool(b)) => return b.to_string(),
        _ => {}
    }
    fallback.to_string()
}

struct Api<'a> {
    context: &'a RuntimeContext,
    filter_reads: bool,
}

struct ApiCall {
    method: &'static str,
    path: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    timeout_ms: u64,
    connect_timeout_ms: u64,
    long_poll: bool,
}

impl ApiCall {
    fn get(path: String) -> Self {
        Self { method: "GET", path, headers: Vec::new(), body: None, timeout_ms: 15_000, connect_timeout_ms: 10_000, long_poll: false }
    }
    fn post(path: &str, body: Value) -> Self {
        Self { method: "POST", path: path.to_string(), headers: Vec::new(), body: Some(body.to_string()), timeout_ms: 15_000, connect_timeout_ms: 10_000, long_poll: false }
    }
    fn token(mut self, token: &str) -> Self {
        self.headers.push(("x-agent-token".to_string(), token.to_string()));
        self
    }
    fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = ms;
        self
    }
}

#[derive(Debug)]
pub(crate) struct ApiFailure {
    pub(crate) message: String,
    pub(crate) delivery_unknown: bool,
}
impl From<String> for ApiFailure {
    fn from(message: String) -> Self { Self { message, delivery_unknown: false } }
}

fn is_mute_send_response(body: &Value) -> bool {
    body.get("muted") == Some(&Value::Bool(true))
        || body.get("error").and_then(Value::as_str).is_some_and(|e| {
            crate::onebot::is_mute_refusal(e)
                || e.contains("muted until")
                || e.contains("muted end unknown")
        })
}

fn format_burst_send_progress(message: String, parsed: Option<&Value>) -> String {
    let Some(body) = parsed else { return message };
    let sent = body.get("sent").and_then(Value::as_u64);
    let pending = body.get("pending").and_then(Value::as_array);
    let (Some(sent), Some(pending)) = (sent, pending) else {
        return message;
    };
    if sent == 0 && pending.is_empty() {
        return message;
    }
    let pending_indices: Vec<String> = pending
        .iter()
        .filter_map(|v| v.as_u64().map(|n| n.to_string()))
        .collect();
    let pending_detail = if pending_indices.is_empty() {
        format!("未发 {} 条", pending.len())
    } else {
        format!("未发 {} 条（待发索引：[{}]）", pending.len(), pending_indices.join(", "))
    };
    if message.contains(&format!("已发 {sent} 条")) {
        format!("{message}（{pending_detail}）")
    } else {
        format!("{message}（已发 {sent} 条，{pending_detail}）")
    }
}

impl Api<'_> {
    /// JS `agentApi` / `agentApiLongPoll`: Ok(parsed body, `null` when it is not JSON), Err(message).
    fn call(&self, call: ApiCall) -> Result<Value, String> {
        self.call_classified(call, false).map_err(|e| e.message)
    }

    fn call_classified(&self, call: ApiCall, send: bool) -> Result<Value, ApiFailure> {
        let reply = self.request(call, send)?;
        let parsed: Option<Value> = serde_json::from_slice(&reply.body).ok();
        // Only a parsed refusal or complete outbox progress proves non-delivery. A lost,
        // malformed or truncated response cannot give the model permission to send again.
        let progress = parsed.as_ref().and_then(|b| b["unknown"].as_array());
        let is_mute = send && parsed.as_ref().is_some_and(is_mute_send_response);
        let unknown = send && (progress.is_some_and(|items| !items.is_empty())
            || (!is_mute && progress.is_some() && parsed.as_ref().is_some_and(|b|
                b["sent"].as_u64().unwrap_or(0) > 0 && b["pending"].as_array().is_some_and(|p| !p.is_empty())))
            || (progress.is_none() && (parsed.is_none() || reply.status == 408 || reply.status >= 500)));
        if !(200..300).contains(&reply.status) {
            let mut message = error_text(parsed.as_ref().and_then(|b| b.get("error")), &format!("桥接 API HTTP {}", reply.status));
            if is_mute && !unknown {
                message = format_burst_send_progress(message, parsed.as_ref());
            }
            return Err(ApiFailure { message, delivery_unknown: unknown });
        }
        if let Some(body) = &parsed {
            if body.get("ok") == Some(&Value::Bool(false)) {
                let mut message = error_text(body.get("error"), "桥接接口返回 ok:false，未附说明");
                if is_mute && !unknown {
                    message = format_burst_send_progress(message, parsed.as_ref());
                }
                return Err(ApiFailure { message, delivery_unknown: unknown });
            }
        }
        if send && parsed.as_ref().is_none_or(|b| b["ok"] != true) {
            return Err(ApiFailure { message: "发送响应无法确认".into(), delivery_unknown: true });
        }
        Ok(parsed.unwrap_or(Value::Null))
    }

    fn request(&self, call: ApiCall, send: bool) -> Result<crate::loopback_http::HttpResponse, ApiFailure> {
        let cfg = config(self.context)?;
        let port = console_port(self.context, &cfg)?;
        let endpoint = crate::loopback_http::LoopbackEndpoint::localhost_v4(port)?;
        let token = console_token(self.context, &cfg);
        if token.is_empty() {
            return Err("isolated runtime console token is unavailable".to_string().into());
        }
        let mut headers: Vec<(String, String)> = vec![("content-type".to_string(), "application/json".to_string())];
        if !token.is_empty() {
            headers.push(("x-console-token".to_string(), token));
        }
        headers.extend(call.headers.iter().cloned());
        headers.push(("x-agent-call".to_string(), "1".to_string()));
        let header_refs: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let timeout = std::time::Duration::from_millis(call.timeout_ms.max(if call.long_poll { 1000 } else { 1 }));
        let connect_timeout = std::time::Duration::from_millis(call.connect_timeout_ms);
        let req = crate::loopback_http::HttpRequest {
            method: call.method,
            path: &call.path,
            headers: &header_refs,
            body: call.body.as_deref().map(str::as_bytes),
        };
        crate::loopback_http::request(
            &crate::loopback_http::TcpTransport,
            &endpoint,
            &req,
            crate::loopback_http::Deadlines::with_shared_transmit(connect_timeout, timeout),
            crate::loopback_http::ResponseLimits::new(crate::loopback_http::DEFAULT_MAX_BODY_BYTES),
        )
        .map_err(|err| {
            let delivery_unknown = send && err.status == crate::loopback_http::CommitStatus::Unknown;
            if call.long_poll && err.timed_out {
                ApiFailure {
                    message: format!("等待超时（{}s）", (call.timeout_ms as f64 / 1000.0).round() as i64),
                    delivery_unknown,
                }
            } else {
                ApiFailure {
                    message: err.to_qq_tools_message(),
                    delivery_unknown,
                }
            }
        })
    }

    /// JS `onebot(action, params)`: Ok(data) or Err(message).
    fn onebot(&self, action: &str, params: Value) -> Result<Value, String> {
        let cfg = config(self.context)?;
        let ob = onebot_for_tools(self.context, &cfg)?;
        let reply = ob
            .post_raw(
                &format!("/{action}"),
                &params.to_string(),
                crate::loopback_http::Deadlines::with_shared_transmit(
                    std::time::Duration::from_secs(10),
                    std::time::Duration::from_secs(15),
                ),
                crate::loopback_http::ResponseLimits::new(
                    crate::loopback_http::DEFAULT_MAX_BODY_BYTES,
                ),
            )
            .map_err(|err| err.to_qq_tools_message())?;
        if !(200..300).contains(&reply.status) {
            let hint = if reply.status == 426 {
                "；收到 HTTP 426 说明配置中的接口地址可能填成了长连接入口，请到配置里核对网关 HTTP 入口是否写对"
            } else {
                ""
            };
            return Err(format!("HTTP {}{hint}", reply.status));
        }
        // Accepted deviation 18: a lone surrogate escape becomes U+FFFD instead of failing the call.
        let (body, _) = reply
            .parse_json::<Value>(crate::loopback_http::JsonSurrogates::ReplaceLoneWithFffd)
            .map_err(|_| "Unexpected end of JSON input".to_string())?;
        let status_ok = body.get("status").and_then(Value::as_str) == Some("ok");
        let retcode_ok = body.get("retcode").and_then(Value::as_i64) == Some(0);
        if !status_ok || !retcode_ok {
            let retcode = body.get("retcode").map(js_text).unwrap_or_else(|| "undefined".to_string());
            let wording = body.get("wording").and_then(Value::as_str).unwrap_or("");
            return Err(format!("OneBot {action} 失败: retcode={retcode} {wording}"));
        }
        Ok(body.get("data").cloned().unwrap_or(Value::Null))
    }
}

// ----- JS value helpers -----------------------------------------------------------------------------------

/// JS `String(value)` for JSON values.
fn js_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => js_number(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        Value::Array(items) => items.iter().map(|v| if v.is_null() { String::new() } else { js_text(v) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JS `Number.prototype.toString` for finite doubles.
pub fn js_number(n: f64) -> String {
    if n == 0.0 {
        return "0".to_string();
    }
    let abs = n.abs();
    if (1e-6..1e21).contains(&abs) {
        return format!("{n}");
    }
    let formatted = format!("{n:e}");
    match formatted.split_once('e') {
        Some((mantissa, exp)) => {
            let sign = if exp.starts_with('-') { "" } else { "+" };
            format!("{mantissa}e{sign}{exp}")
        }
        None => formatted,
    }
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `URLSearchParams` serialisation (space becomes `+`).
fn encode_form_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn query_string(pairs: &[(&str, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", encode_form_component(k), encode_form_component(v))).collect::<Vec<_>>().join("&")
}

/// `x ?? default` for an optional number rendered into a URL.
fn num_or(args: &Value, name: &str, default: &str) -> String {
    args.get(name).filter(|v| !v.is_null()).map(js_text).unwrap_or_else(|| default.to_string())
}

fn arg_str<'a>(args: &'a Value, name: &str) -> &'a str {
    args.get(name).and_then(Value::as_str).unwrap_or("")
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Some(_) => true,
    }
}

/// JS `unquoteJsonString`: a model that serialised one message as a JSON string ("\"hi\"") gets "hi".
fn unquote_json_string(value: &str) -> String {
    let t = value.trim();
    if t.starts_with('"') {
        if let Ok(Value::String(parsed)) = serde_json::from_str::<Value>(t) {
            return parsed;
        }
    }
    value.to_string()
}

/// The `messages` normalisation shared by `qq_send_burst` and `qq_send_message`.
fn normalize_messages(messages: &Value) -> Value {
    let Some(raw) = messages.as_str() else { return messages.clone() };
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
            return Value::Array(items.iter().map(|v| Value::String(js_text(v))).collect());
        }
    } else if trimmed.starts_with('"') {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::String(s)) => return Value::String(s),
            Ok(Value::Array(items)) => return Value::Array(items.iter().map(|v| Value::String(js_text(v))).collect()),
            _ => {}
        }
    }
    messages.clone()
}

fn put(map: &mut Map<String, Value>, key: &str, value: Option<&Value>) {
    if let Some(v) = value {
        map.insert(key.to_string(), v.clone());
    }
}

// ----- tool execution -------------------------------------------------------------------------------------

fn model_delivery_cfg(api: &Api<'_>) -> Result<Option<Value>, ToolOutcome> {
    if !api.filter_reads {
        return Ok(None);
    }
    config(api.context)
        .map(|cfg| Some(crate::model_view::with_blacklist(api.context, &cfg)))
        .map_err(ToolOutcome::error)
}

fn filter_model_text(text: String, delivery_cfg: Option<&Value>) -> String {
    match delivery_cfg {
        Some(cfg) => crate::model_view::strip_from_model_text(&text, cfg),
        None => text,
    }
}

fn data_text_with_cfg(data: Value, delivery_cfg: Option<&Value>) -> ToolOutcome {
    match delivery_cfg {
        Some(cfg) => ToolOutcome::text(serialize_model_data(&crate::model_view::strip_model_chat_data(&data, cfg))),
        None => ToolOutcome::text(serialize_model_data(&data)),
    }
}

fn data_text(api: &Api<'_>, data: Value) -> ToolOutcome {
    match model_delivery_cfg(api) {
        Ok(delivery_cfg) => data_text_with_cfg(data, delivery_cfg.as_ref()),
        Err(outcome) => outcome,
    }
}

fn fail(prefix: &str, error: String) -> ToolOutcome {
    ToolOutcome::error(format!("{prefix}{error}"))
}

fn is_allowed(allow: &[String], deny: &[String], id: &str, allow_all_when_empty: bool) -> bool {
    if deny.iter().any(|d| d == id) {
        return false;
    }
    if !allow.is_empty() {
        return allow.iter().any(|a| a == id);
    }
    allow_all_when_empty
}

fn id_list(cfg: &Value, a: &str, b: &str) -> Vec<String> {
    cfg.get(a)
        .and_then(|x| x.get(b))
        .and_then(Value::as_array)
        .map(|l| l.iter().map(js_text).collect())
        .unwrap_or_default()
}

/// Legacy read tools have no session token: they are only for the closed agent (administrator private chat).
fn legacy_read_allowed(api: &Api<'_>) -> Result<bool, String> {
    let status = api.call(ApiCall::get("/api/status".to_string()))?;
    Ok(status
        .get("mode")
        .and_then(Value::as_str)
        .and_then(crate::config::Mode::parse)
        == Some(crate::config::Mode::ClosedAgent))
}

const LEGACY_DENIED: &str = "旧只读工具只开放给封闭通道（管理端私聊）；其他模式请调用带会话令牌的新读工具";

/// `args` is the validated, stripped input; session defaults from the environment are already applied.
pub fn call_tool(name: &str, args: &Value, context: &RuntimeContext) -> ToolOutcome {
    call_tool_inner(name, args, context, true)
}

/// Harness persists original packets and filters each model request, including replay.
pub(crate) fn call_tool_recorded(name: &str, args: &Value, context: &RuntimeContext) -> ToolOutcome {
    call_tool_inner(name, args, context, false)
}

fn call_tool_inner(name: &str, args: &Value, context: &RuntimeContext, filter_reads: bool) -> ToolOutcome {
    let api = Api { context, filter_reads };
    let token = arg_str(args, "token");
    let key = arg_str(args, "key");
    let with_token = |c: ApiCall| c.token(token);
    match name {
        "qq_status" => {
            let login = match api.onebot("get_login_info", json!({})) {
                Ok(l) => l,
                Err(e) => return fail("查询失败：", e),
            };
            let status = api.onebot("get_status", json!({})).unwrap_or(json!({}));
            let mut out = login.as_object().cloned().unwrap_or_default();
            if let Some(v) = status.get("online") {
                out.insert("online".to_string(), v.clone());
            }
            if let Some(v) = status.get("good") {
                out.insert("good".to_string(), v.clone());
            }
            data_text(&api, Value::Object(out))
        }
        "qq_list_groups" => {
            match legacy_read_allowed(&api) {
                Ok(true) => {}
                Ok(false) => return ToolOutcome::error(LEGACY_DENIED.to_string()),
                Err(e) => return fail("无法识别当前运行模式，已拒绝执行：", e),
            }
            let cfg = config(context).unwrap_or(json!({}));
            let data = match api.onebot("get_group_list", json!({})) {
                Ok(d) => d,
                Err(e) => return fail("查询失败：", e),
            };
            let (allow, deny) = (id_list(&cfg, "allow", "groups"), id_list(&cfg, "deny", "groups"));
            let all_when_empty = cfg.get("allowAllWhenEmpty") == Some(&Value::Bool(true));
            let list = onebot_list(&data);
            let out: Vec<Value> = list
                .iter()
                .filter(|g| is_allowed(&allow, &deny, &g.get("group_id").map(js_text).unwrap_or_default(), all_when_empty))
                .map(|g| json!({"group_id": g.get("group_id"), "group_name": g.get("group_name")}))
                .map(strip_null_members)
                .collect();
            data_text(&api, Value::Array(out))
        }
        "qq_get_group_members" | "qq_get_group_history" => {
            let group = args.get("groupId").map(js_text).unwrap_or_default();
            match legacy_read_allowed(&api) {
                Ok(true) => {}
                Ok(false) => return ToolOutcome::error(LEGACY_DENIED.to_string()),
                Err(e) => return fail("无法识别当前运行模式，已拒绝读取：", e),
            }
            let cfg = config(context).unwrap_or(json!({}));
            let (allow, deny) = (id_list(&cfg, "allow", "groups"), id_list(&cfg, "deny", "groups"));
            if !is_allowed(&allow, &deny, &group, cfg.get("allowAllWhenEmpty") == Some(&Value::Bool(true))) {
                return ToolOutcome::error(format!("拒绝：群 {group} 未在只读允许列表内"));
            }
            let group_id = group.trim().parse::<f64>().map(|n| json!(n as i64)).unwrap_or(Value::Null);
            if name == "qq_get_group_members" {
                match api.onebot("get_group_member_list", json!({"group_id": group_id})) {
                    Ok(data) => {
                        let list: Vec<Value> = onebot_list(&data)
                            .iter()
                            .map(|m| strip_null_members(json!({"user_id": m.get("user_id"), "nickname": m.get("nickname"), "card": m.get("card")})))
                            .collect();
                        data_text(&api, Value::Array(list))
                    }
                    Err(e) => fail("查询失败：", e),
                }
            } else {
                let mut params = json!({"group_id": group_id});
                if let Some(seq) = args.get("messageSeq") {
                    params["message_seq"] = seq.clone();
                }
                match api.onebot("get_group_msg_history", params) {
                    Ok(data) => data_text(&api, data),
                    Err(e) => fail("查询失败：", e),
                }
            }
        }
        "qq_send_group_message" | "qq_reply" | "qq_send_private_message" => {
            let (path, target_key, target) = match name {
                "qq_send_group_message" => ("/api/send/group", "groupId", args.get("groupId")),
                "qq_reply" => ("/api/send/reply", "groupId", args.get("groupId")),
                _ => ("/api/send/private", "userId", args.get("userId")),
            };
            let message = unquote_json_string(arg_str(args, "message"));
            let mut body = Map::new();
            body.insert(target_key.to_string(), Value::String(target.map(js_text).unwrap_or_default()));
            if name == "qq_reply" {
                put(&mut body, "replyToMessageId", args.get("replyToMessageId"));
                body.insert("message".to_string(), Value::String(message));
            } else {
                body.insert("message".to_string(), Value::String(message));
                put(&mut body, "replyToMessageId", args.get("replyToMessageId"));
            }
            if name != "qq_send_private_message" {
                put(&mut body, "atUserId", args.get("atUserId").filter(|v| !v.is_null()));
            }
            if truthy(args.get("token")) {
                body.insert("token".to_string(), args["token"].clone());
            }
            let mut call = ApiCall::post(path, Value::Object(body)).timeout(300_000);
            if truthy(args.get("token")) {
                call = call.token(token);
            }
            result(&api, call, "发送失败：")
        }
        "qq_get_prompt" => result(&api, with_token(ApiCall::get(format!("/api/socialV2/prompt?key={}", encode_uri_component(key)))), "获取提示词失败："),
        "qq_get_unread_messages" => {
            let mut path = format!("/api/socialV2/unread?key={}&limit={}", encode_uri_component(key), num_or(args, "limit", "30"));
            if let Some(after) = args.get("afterSeq") {
                path.push_str(&format!("&afterSeq={}", js_text(after)));
            }
            result(&api, with_token(ApiCall::get(path)), "读取未读消息出错：")
        }
        "qq_get_recent_messages" => result(
            &api,
            with_token(ApiCall::get(format!(
                "/api/socialV2/recent?key={}&limit={}&offset={}",
                encode_uri_component(key),
                num_or(args, "limit", "20"),
                num_or(args, "offset", "0")
            ))),
            "读取最近消息出错：",
        ),
        "qq_social_state" => result(&api, with_token(ApiCall::get(format!("/api/socialV2/state?key={}", encode_uri_component(key)))), "获取状态失败："),
        "qq_mark_read" => {
            let mut body = Map::new();
            body.insert("key".to_string(), json!(key));
            put(&mut body, "throughSeq", args.get("throughSeq"));
            result(&api, with_token(ApiCall::post("/api/socialV2/mark-read", Value::Object(body))), "标记已读失败：")
        }
        "qq_set_wake_config" => {
            let mut body = Map::new();
            body.insert("key".to_string(), json!(key));
            put(&mut body, "config", args.get("config"));
            put(&mut body, "throughSeq", args.get("throughSeq"));
            result(&api, with_token(ApiCall::post("/api/socialV2/wake-config", Value::Object(body))), "更新唤醒策略出错：")
        }
        "qq_send_burst" => {
            let group_key = format!("group:{}", args.get("groupId").map(js_text).unwrap_or_default());
            let messages = normalize_messages(args.get("messages").unwrap_or(&Value::Null));
            result(
                &api,
                with_token(ApiCall::post("/api/socialV2/send-burst", json!({"key": group_key, "messages": messages})).timeout(300_000)),
                "分条发送失败：",
            )
        }
        "qq_send_message" => {
            let mut body = Map::new();
            body.insert("key".to_string(), json!(key));
            body.insert("messages".to_string(), normalize_messages(args.get("messages").unwrap_or(&Value::Null)));
            put(&mut body, "replyToMessageId", args.get("replyToMessageId"));
            body.insert("atUserId".to_string(), args.get("atUserId").cloned().unwrap_or(Value::Null));
            put(&mut body, "gapMode", args.get("gapMode"));
            put(&mut body, "gapMs", args.get("gapMs"));
            put(&mut body, "gaps", args.get("gaps"));
            result(&api, with_token(ApiCall::post("/api/socialV2/send-message", Value::Object(body)).timeout(300_000)), "发送失败：")
        }
        "qq_send_poke" => {
            let target = args.get("targetUserId").filter(|v| !v.is_null()).map(js_text).unwrap_or_default();
            result(
                &api,
                with_token(ApiCall::post("/api/socialV2/send-poke", json!({"key": key, "targetUserId": target})).timeout(60_000)),
                "拍一拍失败：",
            )
        }
        "qq_wait_for_messages" => {
            let mut body = Map::new();
            body.insert("key".to_string(), json!(key));
            for field in ["purpose", "timeoutMs", "minNewMessages", "quietMs"] {
                put(&mut body, field, args.get(field));
            }
            let cfg = match config(context) { Ok(cfg) => cfg, Err(e) => return fail("等待失败：", e) };
            let mut call = with_token(ApiCall::post("/api/socialV2/wait", Value::Object(body)));
            call.long_poll = true;
            call.timeout_ms = crate::social_state::wait_client_timeout_ms(&cfg, args);
            result(&api, call, "等待失败：")
        }
        "qq_report_feedback" => {
            let mut body = Map::new();
            body.insert("key".to_string(), json!(key));
            put(&mut body, "level", args.get("level"));
            put(&mut body, "message", args.get("message"));
            result(&api, with_token(ApiCall::post("/api/socialV2/feedback", Value::Object(body))), "反馈失败：")
        }
        "qq_get_my_recent_messages" => result(
            &api,
            with_token(ApiCall::get(format!("/api/socialV2/my-recent?key={}&limit={}", encode_uri_component(key), num_or(args, "limit", "10")))),
            "读取己方消息出错：",
        ),
        "qq_get_message_detail" => result(
            &api,
            with_token(ApiCall::get(format!(
                "/api/socialV2/message-detail?key={}&messageId={}",
                encode_uri_component(key),
                encode_uri_component(&args.get("messageId").map(js_text).unwrap_or_default())
            ))),
            "读取消息详情出错：",
        ),
        "qq_get_active_members" => result(
            &api,
            with_token(ApiCall::get(format!("/api/socialV2/active-members?key={}&limit={}", encode_uri_component(key), num_or(args, "limit", "10")))),
            "读取活跃成员出错：",
        ),
        "qq_memory_append" => {
            let extra = if truthy(args.get("extra")) { args["extra"].clone() } else { json!({}) };
            result(
                &api,
                with_token(ApiCall::post("/api/socialV2/memory-append", json!({"key": key, "category": args.get("category"), "content": args.get("content"), "extra": extra}))),
                "记忆写入失败：",
            )
        }
        "qq_memory_query" => {
            let mut pairs = vec![("key", key.to_string())];
            if truthy(args.get("category")) {
                pairs.push(("category", arg_str(args, "category").to_string()));
            }
            result(&api, with_token(ApiCall::get(format!("/api/socialV2/memory?{}", query_string(&pairs)))), "记忆读取失败：")
        }
        "qq_memory_remove" => result(
            &api,
            with_token(ApiCall::post(
                "/api/socialV2/memory-remove",
                json!({"key": key, "category": args.get("category"), "content": arg_str(args, "content"), "target": arg_str(args, "target")}),
            )),
            "记忆删除失败：",
        ),
        "qq_memory_clear" => result(
            &api,
            with_token(ApiCall::post("/api/socialV2/memory-clear", json!({"key": key, "category": arg_str(args, "category")}))),
            "记忆清空失败：",
        ),
        "qq_slang_query" => {
            let q = arg_str(args, "q");
            let query = if q.is_empty() { String::new() } else { format!("&q={}", encode_uri_component(q)) };
            result(&api, with_token(ApiCall::get(format!("/api/socialV2/slang/query?key={}{}", encode_uri_component(key), query))), "查询黑话失败：")
        }
        "qq_slang_submit" => result(
            &api,
            with_token(ApiCall::post("/api/socialV2/slang/submit", json!({"key": key, "content": args.get("content"), "context": arg_str(args, "context")}))),
            "提交黑话失败：",
        ),
        "qq_get_message_images" => {
            let message_id = args.get("messageId").map(js_text).unwrap_or_default();
            let q = query_string(&[("key", key.to_string()), ("messageId", message_id.clone())]);
            let mut call = ApiCall::get(format!("/api/images/message?{q}")).timeout(180_000);
            if truthy(args.get("token")) {
                call = call.token(token);
            }
            match api.call(call) {
                Ok(data) => {
                    let delivery_cfg = match model_delivery_cfg(&api) {
                        Ok(cfg) => cfg,
                        Err(outcome) => return outcome,
                    };
                    images_message_outcome(&message_id, &data, delivery_cfg.as_ref())
                }
                Err(e) => fail("获取图片失败：", e),
            }
        }
        "qq_list_stickers" => {
            let query = if truthy(args.get("query")) { js_text(&args["query"]) } else { String::new() };
            let mut body = Map::new();
            body.insert("key".to_string(), json!(key));
            body.insert("query".to_string(), json!(query));
            put(&mut body, "count", args.get("count"));
            body.insert("refresh".to_string(), json!(args.get("refresh") == Some(&Value::Bool(true))));
            body.insert("token".to_string(), json!(token));
            result(&api, with_token(ApiCall::post("/api/socialV2/sticker-list", Value::Object(body))), "拉取表情列表出错：")
        }
        "qq_get_sticker_image" => {
            let sticker_id = arg_str(args, "stickerId");
            let q = query_string(&[("key", key.to_string()), ("stickerId", sticker_id.to_string())]);
            match api.call(with_token(ApiCall::get(format!("/api/socialV2/sticker-image?{q}")).timeout(180_000))) {
                Ok(data) => {
                    let delivery_cfg = match model_delivery_cfg(&api) {
                        Ok(cfg) => cfg,
                        Err(outcome) => return outcome,
                    };
                    let image_content = image_content_with_cfg(&data, delivery_cfg.as_ref());
                    if image_content.is_empty() {
                        let reason = filter_model_text(error_text(data.get("error"), "未知"), delivery_cfg.as_ref());
                        return ToolOutcome::error(format!("该表情暂无可展示图片：{reason}"));
                    };
                    let sticker = data.get("sticker");
                    let id = sticker.and_then(|s| s.get("id")).filter(|v| truthy(Some(v))).map(js_text).unwrap_or_else(|| sticker_id.to_string());
                    let desc = sticker
                        .and_then(|s| s.get("desc"))
                        .filter(|v| truthy(Some(v)))
                        .map(|v| filter_model_text(js_text(v), delivery_cfg.as_ref()));
                    let note = desc.map(|d| format!("（备注：{d}）")).unwrap_or_default();
                    ToolOutcome {
                        content: std::iter::once(json!({"type": "text", "text": format!("表情 {id}{note} 的图片内容：")})).chain(image_content).collect(),
                        is_error: false,
                        delivery_unknown: false,
                    }
                }
                Err(e) => fail("拉取表情图片出错：", e),
            }
        }
        "qq_send_sticker" => {
            let mut body = Map::new();
            body.insert("key".to_string(), json!(key));
            body.insert("stickerId".to_string(), json!(arg_str(args, "stickerId")));
            put(&mut body, "replyToMessageId", args.get("replyToMessageId"));
            body.insert("atUserId".to_string(), args.get("atUserId").cloned().unwrap_or(Value::Null));
            result(&api, with_token(ApiCall::post("/api/socialV2/send-sticker", Value::Object(body)).timeout(300_000)), "发送表情失败：")
        }
        "qq_collect_sticker" => result(
            &api,
            with_token(ApiCall::post("/api/socialV2/collect-sticker", json!({"key": key, "messageId": arg_str(args, "messageId"), "remark": arg_str(args, "remark")})).timeout(60_000)),
            "收藏表情失败：",
        ),
        "qq_send_voice" => result(
            &api,
            with_token(
                ApiCall::post(
                    "/api/socialV2/send-voice",
                    json!({
                        "key": key, "voice": arg_str(args, "voice"), "label": arg_str(args, "label"),
                        "verify": args.get("verify") != Some(&Value::Bool(false)),
                        "readback": args.get("readback") == Some(&Value::Bool(true)), "token": token
                    }),
                )
                .timeout(300_000),
            ),
            "发送语音失败：",
        ),
        "qq_list_voices" => {
            let mut pairs = vec![("key", key.to_string())];
            if args.get("probe") == Some(&Value::Bool(false)) {
                pairs.push(("probe", "0".to_string()));
            }
            result(&api, with_token(ApiCall::get(format!("/api/socialV2/voices?{}", query_string(&pairs)))), "获取语音库失败：")
        }
        "qq_say_voice" => {
            if !filter_reads {
                return say_voice_direct(args, context);
            }
            let mut body = json!({
                "key": key,
                "text": arg_str(args, "text"),
                "verify": args.get("verify") != Some(&Value::Bool(false)),
                "readback": args.get("readback") == Some(&Value::Bool(true)),
                "token": token,
            });
            if let Some(emo) = args.get("emotion").and_then(Value::as_str) {
                body["emotion"] = json!(emo);
            }
            result(
                &api,
                with_token(
                    ApiCall::post("/api/socialV2/say-voice", body).timeout(300_000),
                ),
                "语音合成发送失败：",
            )
        }
        "qq_get_self_image" => {
            let q = query_string(&[("key", key.to_string())]);
            // 45 s: the console may wait up to 15 s for another caller's avatar fetch, then fetch itself
            // (5 s lookup + 8 s transfer) and normalize.
            match api.call(with_token(ApiCall::get(format!("/api/socialV2/self-image?{q}")).timeout(45_000))) {
                Ok(data) => self_image_outcome(&data),
                Err(e) => fail("拉取形象图片出错：", e),
            }
        }
        "qq_sticker_note" => {
            let mut payload = Map::new();
            payload.insert("key".to_string(), json!(key));
            payload.insert("stickerId".to_string(), json!(arg_str(args, "stickerId")));
            if let Some(note) = args.get("note").filter(|v| !v.is_null()) {
                payload.insert("note".to_string(), json!(js_text(note)));
            }
            if let Some(tags) = args.get("tags").filter(|v| !v.is_null()) {
                let list: Vec<Value> = tags.as_array().map(|a| a.iter().map(|t| json!(js_text(t))).collect()).unwrap_or_default();
                payload.insert("tags".to_string(), Value::Array(list));
            }
            if let Some(usage) = args.get("usage").filter(|v| !v.is_null()) {
                payload.insert("usage".to_string(), json!(js_text(usage)));
            }
            result(&api, with_token(ApiCall::post("/api/socialV2/sticker-note", Value::Object(payload))), "保存表情备注出错：")
        }
        "qq_set_sticker_remark" => result(
            &api,
            with_token(ApiCall::post("/api/socialV2/sticker-remark", json!({"key": key, "stickerId": arg_str(args, "stickerId"), "remark": arg_str(args, "remark")}))),
            "更新表情备注出错：",
        ),
        "qq_get_forward_msg" => forward_msg(&api, key, token, arg_str(args, "id")),
        other => ToolOutcome::error(format!("MCP error -32602: Tool {other} not found")),
    }
}

struct RuntimeVoiceDelivery;

impl crate::voice_delivery::VoiceDeliveryAdapter for RuntimeVoiceDelivery {
    fn onebot(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
    ) -> Result<crate::onebot::OneBot, String> {
        crate::voice_delivery::onebot_for_runtime(context, cfg)
    }

    fn check_mute(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        key: &str,
        token: &str,
    ) -> Result<(), (u16, String)> {
        crate::console::mute_send_denial(context, cfg, key, token)
    }

    fn send_fallback_text(
        &self,
        context: &RuntimeContext,
        cfg: &Value,
        req: &crate::voice_delivery::TextFallbackRequest<'_>,
    ) -> (u16, Value) {
        crate::console::say_voice_fallback_text(context, cfg, req)
    }
}

fn say_voice_direct(args: &Value, context: &RuntimeContext) -> ToolOutcome {
    let cfg = match config(context) {
        Ok(cfg) => cfg,
        Err(e) => return fail("语音合成发送失败：", e),
    };
    let req = crate::voice_delivery::SayVoiceRequest {
        key: arg_str(args, "key"),
        token: arg_str(args, "token"),
        text: arg_str(args, "text"),
        emotion: args.get("emotion").and_then(Value::as_str),
        verify: Some(args.get("verify") != Some(&Value::Bool(false))),
        readback: args.get("readback") == Some(&Value::Bool(true)),
    };
    let outcome = crate::voice_delivery::say_voice(
        context,
        &cfg,
        &req,
        None,
        &RuntimeVoiceDelivery,
    );
    if (200..300).contains(&outcome.status) {
        if outcome.body.get("ok") == Some(&Value::Bool(true)) {
            return ToolOutcome::text(serialize_model_data(&outcome.body));
        }
        if outcome.body.get("ok") != Some(&Value::Bool(false)) {
            let mut unknown = fail("语音合成发送失败：", "发送响应无法确认".to_string());
            unknown.delivery_unknown = true;
            return unknown;
        }
    }
    let message = error_text(
        outcome.body.get("error"),
        &format!("桥接 API HTTP {}", outcome.status),
    );
    let mut tool_outcome = fail("语音合成发送失败：", message);
    tool_outcome.delivery_unknown = outcome.delivery_unknown;
    tool_outcome
}

fn result(api: &Api<'_>, call: ApiCall, prefix: &str) -> ToolOutcome {
    let send = matches!(call.path.as_str(), "/api/send/group" | "/api/send/private" | "/api/send/reply"
        | "/api/socialV2/send-message" | "/api/socialV2/send-burst" | "/api/socialV2/send-poke"
        | "/api/socialV2/send-sticker" | "/api/socialV2/send-voice" | "/api/socialV2/say-voice");
    match api.call_classified(call, send) {
        Ok(data) => data_text(api, data),
        Err(e) => {
            let message = match model_delivery_cfg(api) {
                Ok(cfg) => filter_model_text(e.message, cfg.as_ref()),
                Err(mut outcome) => {
                    outcome.delivery_unknown = e.delivery_unknown;
                    return outcome;
                }
            };
            let mut outcome = fail(prefix, message);
            outcome.delivery_unknown = e.delivery_unknown;
            outcome
        }
    }
}

fn onebot_list(data: &Value) -> Vec<Value> {
    match data {
        Value::Array(a) => a.clone(),
        other => other.get("data").and_then(Value::as_array).cloned().unwrap_or_default(),
    }
}

/// JSON.stringify drops `undefined` members; a missing OneBot field must not become `null`.
fn strip_null_members(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(map.into_iter().filter(|(_, v)| !v.is_null()).collect()),
        other => other,
    }
}

fn image_content(data: &Value) -> Vec<Value> {
    image_content_with_cfg(data, None)
}

fn image_content_with_cfg(data: &Value, delivery_cfg: Option<&Value>) -> Vec<Value> {
    let images = data.get("images").and_then(Value::as_array).cloned()
        .unwrap_or_else(|| data.get("image").cloned().into_iter().collect());
    let mut content = Vec::new();
    for img in images {
        if let Some(text) = img.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            content.push(json!({"type": "text", "text": filter_model_text(text.to_string(), delivery_cfg)}));
        }
        if img.get("data").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            && img.get("mimeType").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
            content.push(json!({"type": "image", "mimeType": img["mimeType"], "data": img["data"]}));
        }
    }
    content
}

/// `qq_get_self_image`'s result: a fixed lead line for the source and the image blocks. Nothing else
/// from the console answer reaches the model (no file name, path or address).
pub(crate) fn self_image_outcome(data: &Value) -> ToolOutcome {
    let image_content: Vec<Value> = image_content(data).into_iter().filter(|block| block["type"] == "image").collect();
    if image_content.is_empty() {
        return ToolOutcome::error(format!("暂无可用的形象图片：{}", error_text(data.get("error"), "未知")));
    }
    let lead = if data.get("source").and_then(Value::as_str) == Some("qqAvatar") { "这是你现在的 QQ 头像：" } else { "这是你的默认形象图：" };
    ToolOutcome {
        content: std::iter::once(json!({"type": "text", "text": lead})).chain(image_content).collect(),
        is_error: false,
        delivery_unknown: false,
    }
}

fn images_message_outcome(message_id: &str, data: &Value, delivery_cfg: Option<&Value>) -> ToolOutcome {
    let images = data.get("images").and_then(Value::as_array).cloned().unwrap_or_default();
    if images.is_empty() {
        let note = data
            .get("note")
            .filter(|v| truthy(Some(v)))
            .map(|v| filter_model_text(js_text(v), delivery_cfg))
            .unwrap_or_else(|| "未找到".to_string());
        return ToolOutcome::text(format!("消息 {message_id} 不含可提取的图片或表情：{note}"));
    }
    let mut content = Vec::new();
    let mut parts = Vec::new();
    for img in &images {
        let label = if img.get("kind").and_then(Value::as_str) == Some("face") { "表情" } else { "图片" };
        let index = img.get("index").filter(|v| !v.is_null()).map(js_text).unwrap_or_default();
        let text = img
            .get("text")
            .filter(|v| truthy(Some(v)))
            .map(|v| filter_model_text(js_text(v), delivery_cfg));
        let data_ok = truthy(img.get("data")) && truthy(img.get("mimeType"));
        if data_ok {
            let extra = text.map(|t| format!(" {t}")).unwrap_or_default();
            parts.push(format!("[{label}{index}{extra}]"));
            content.push(json!({"type": "image", "mimeType": img["mimeType"], "data": img["data"]}));
        } else {
            let extra = text.map(|t| format!(" {t}")).unwrap_or_else(|| "（获取失败）".to_string());
            parts.push(format!("[{label}{index}{extra}]"));
        }
    }
    if !parts.is_empty() {
        content.insert(0, json!({"type": "text", "text": format!("编号 {message_id} 对应的媒体清单（共 {} 项）：\n{}", images.len(), parts.join("\n"))}));
    }
    ToolOutcome { content, is_error: false, delivery_unknown: false }
}

fn forward_msg(api: &Api<'_>, key: &str, token: &str, id: &str) -> ToolOutcome {
    let q = query_string(&[("key", key.to_string()), ("id", id.to_string())]);
    let data = match api.call(ApiCall::get(format!("/api/socialV2/forward-message?{q}")).token(token).timeout(120_000)) {
        Ok(d) => d,
        Err(e) => return fail("读取合并转发出错：", e),
    };
    let delivery_cfg = match model_delivery_cfg(api) {
        Ok(cfg) => cfg,
        Err(outcome) => return outcome,
    };
    let outcome = data_text_with_cfg(data.clone(), delivery_cfg.as_ref());
    if outcome.is_error { return outcome; }
    let mut content = outcome.content;
    let cfg = config(api.context).unwrap_or(Value::Null);
    let max_images = crate::settings::MEDIA_COUNT.integer(&cfg) as usize;
    let mut images: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut collect = |msgs: Option<&Value>| {
        let Some(list) = msgs.and_then(Value::as_array) else { return };
        for m in list {
            let Some(media) = m.get("media").and_then(Value::as_array) else { continue };
            for item in media.iter().filter(|i| i.is_object()) {
                if images.len() == max_images {
                    return;
                }
                let key_id = ["url", "file", "faceId"]
                    .iter()
                    .find_map(|k| item.get(*k).filter(|v| truthy(Some(v))).map(js_text))
                    .unwrap_or_default();
                if key_id.is_empty() || seen.contains(&key_id) {
                    continue;
                }
                seen.push(key_id);
                images.push(item.clone());
            }
        }
    };
    collect(data.get("messages"));
    if let Some(previews) = data.get("nestedPreviews").and_then(Value::as_array) {
        for p in previews {
            collect(p.get("messages"));
        }
    }
    let mut image_texts: Vec<String> = Vec::new();
    if !images.is_empty() {
        match api.call(ApiCall::post("/api/socialV2/forward-media", json!({"key": key, "media": images})).token(token).timeout(180_000)) {
            Ok(media) => {
                for img in media.get("images").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let index = img.get("index").filter(|v| !v.is_null()).map(|v| format!(" {}", js_text(v))).unwrap_or_default();
                    let text = img
                        .get("text")
                        .filter(|v| truthy(Some(v)))
                        .map(|v| filter_model_text(js_text(v), delivery_cfg.as_ref()));
                    if truthy(img.get("data")) && truthy(img.get("mimeType")) {
                        content.push(json!({"type": "image", "mimeType": img["mimeType"], "data": img["data"]}));
                        image_texts.push(format!("[转发内图片{index}{}]", text.map(|t| format!(" {t}")).unwrap_or_default()));
                    } else {
                        image_texts.push(format!("[转发内图片{index}（{}）]", text.unwrap_or_else(|| "获取失败".to_string())));
                    }
                }
            }
            Err(e) => {
                let err = filter_model_text(e, delivery_cfg.as_ref());
                image_texts.push(format!("[转发内图片拉取出错：{err}]"));
            }
        }
    }
    if !image_texts.is_empty() {
        content.insert(0, json!({"type": "text", "text": format!("合并转发 {id} 的图片内容（{} 项）：\n{}", image_texts.len(), image_texts.join("\n"))}));
    }
    ToolOutcome { content, is_error: false, delivery_unknown: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_has_every_js_tool_and_gating_follows_the_js_flags() {
        let tools = spec()["tools"].as_array().unwrap().clone();
        assert_eq!(tools.len(), 39);
        let all = registered_tools(&json!({"socialV2": {"voice": {"enabled": true}, "tools": {"sendVoice": true, "setStickerRemark": true}}}));
        assert_eq!(all.len(), 39);
        let off = json!({"socialV2": {"sticker": {"enabled": false}, "voice": {"enabled": false}, "tools": {"sendPoke": false, "memory": false, "getImages": false}}});
        let names: Vec<String> = registered_tools(&off).iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        let gone_all = [
            "qq_list_stickers", "qq_get_sticker_image", "qq_send_sticker", "qq_collect_sticker", "qq_sticker_note", "qq_set_sticker_remark",
            "qq_send_voice", "qq_list_voices", "qq_say_voice", "qq_send_poke", "qq_memory_append", "qq_memory_query", "qq_memory_remove", "qq_memory_clear", "qq_get_message_images",
        ];
        for gone in gone_all {
            assert!(!names.contains(&gone.to_string()), "{gone} must be unregistered");
        }
        assert!(names.contains(&"qq_get_self_image".to_string()), "self image only needs getSelfImage");
        assert_eq!(names.len(), 39 - gone_all.len());
    }

    #[test]
    fn js_number_formatting_matches_template_literals() {
        assert_eq!(js_number(30.0), "30");
        assert_eq!(js_number(1.5), "1.5");
        assert_eq!(js_number(-1.0), "-1");
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1.5e-7), "1.5e-7");
        assert_eq!(js_number(0.000001), "0.000001");
    }

    #[test]
    fn encoders_differ_like_the_js_apis() {
        assert_eq!(encode_uri_component("a b!c"), "a%20b!c");
        assert_eq!(encode_form_component("a b!c"), "a+b%21c");
        assert_eq!(encode_uri_component("群:1"), "%E7%BE%A4%3A1");
    }

    #[test]
    fn message_string_forms_are_unwrapped_like_the_js_tools() {
        assert_eq!(normalize_messages(&json!("[\"a\",5,null]")), json!(["a", "5", "null"]));
        assert_eq!(normalize_messages(&json!("\"hi\"")), json!("hi"));
        assert_eq!(normalize_messages(&json!("plain")), json!("plain"));
        assert_eq!(normalize_messages(&json!(["x"])), json!(["x"]));
        assert_eq!(unquote_json_string("\"你好\""), "你好");
    }

    #[test]
    fn error_text_matches_the_js_helper() {
        assert_eq!(error_text(Some(&json!(" boom ")), "f"), "boom");
        assert_eq!(error_text(Some(&json!({"code": 1})), "f"), "{\"code\":1}");
        assert_eq!(error_text(Some(&json!({})), "f"), "f");
        assert_eq!(error_text(Some(&json!(7)), "f"), "7");
        assert_eq!(error_text(None, "f"), "f");
    }

    #[test]
    fn gap_ledger_a_lone_surrogate_in_a_onebot_reply_is_replaced_not_an_error() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            let body = r#"{"status":"ok","retcode":0,"data":{"messages":[{"raw_message":"hi \ud83d there"}]}}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let root = crate::install_root::development_root(std::env::temp_dir().join(crate::turn_ledger::mint_id("her-onebot-surrogate-")));
        for dir in ["config", "data", "resources", "user/dsh"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-review-token-abcdefghij"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), format!(r#"{{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:{port}"}}"#)).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let data = Api { context: &context, filter_reads: true }.onebot("get_group_msg_history", json!({"group_id": 1})).expect("a lone surrogate must not fail the call");
        assert_eq!(data["messages"][0]["raw_message"], "hi \u{FFFD} there");
        server.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn qq_tools_console_and_onebot_handle_chunked_replies_and_failure_modes() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let replies = [
                // 1. Chunked 200 ok:true for console send.
                ("200 OK", true, r#"{"ok":true,"sent":1}"#),
                // 2. HTTP 429 refusal -> delivery_unknown: false.
                ("429 Too Many Requests", false, r#"{"ok":false,"error":"rate limit"}"#),
                // 3. HTTP 503 -> delivery_unknown: true.
                ("503 Service Unavailable", false, r#"{"error":"busy"}"#),
                // 4. HTTP 200 missing ok:true on send -> delivery_unknown: true.
                ("200 OK", false, r#"{"sent":0}"#),
                // 5. HTTP 200 ok:false on send -> delivery_unknown: false.
                ("200 OK", false, r#"{"ok":false,"error":"muted"}"#),
                // 6. Chunked OneBot reply with lone surrogate.
                ("200 OK", true, r#"{"status":"ok","retcode":0,"data":{"nickname":"n\ud83d"}}"#),
                // 7. OneBot HTTP 426 hint.
                ("426 Upgrade Required", false, "upgrade"),
                // 8. OneBot HTTP 200 non-ok envelope.
                ("200 OK", false, r#"{"status":"failed","retcode":1404,"wording":"nope"}"#),
            ];
            for (status, chunked, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).unwrap();
                if chunked {
                    let mid = body.len() / 2;
                    let (a, b) = body.split_at(mid);
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
                        a.len(),
                        b.len()
                    )
                    .unwrap();
                } else {
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
            // 9. Accept and hold open to force read timeout on console send.
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(400));
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-qq-tools-modes-")),
        );
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"synthetic-review-token-abcdefghij"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            format!(
                r#"{{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:{port}"}}"#
            ),
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap().with_console_port(port);
        let api = Api {
            context: &context,
            filter_reads: false,
        };

        let ok = api
            .call_classified(
                ApiCall::post("/api/socialV2/send-message", json!({"key":"group:1","messages":["hi"]}))
                    .token("t"),
                true,
            )
            .unwrap();
        assert_eq!(ok["sent"], 1);

        let e429 = api
            .call_classified(ApiCall::post("/api/socialV2/send-message", json!({})), true)
            .unwrap_err();
        assert!(!e429.delivery_unknown, "429 is a definite refusal");

        let e503 = api
            .call_classified(ApiCall::post("/api/socialV2/send-message", json!({})), true)
            .unwrap_err();
        assert!(e503.delivery_unknown, "5xx without outbox proof is unknown");

        let unconfirmed = api
            .call_classified(ApiCall::post("/api/socialV2/send-message", json!({})), true)
            .unwrap_err();
        assert!(unconfirmed.delivery_unknown);

        let refused = api
            .call_classified(ApiCall::post("/api/socialV2/send-message", json!({})), true)
            .unwrap_err();
        assert!(!refused.delivery_unknown);

        let login = api.onebot("get_login_info", json!({})).unwrap();
        assert_eq!(login["nickname"], "n\u{FFFD}");

        let e426 = api.onebot("get_login_info", json!({})).unwrap_err();
        assert!(e426.contains("426"), "{e426}");

        let non_ok = api.onebot("get_login_info", json!({})).unwrap_err();
        assert!(non_ok.contains("1404"), "{non_ok}");

        // 9. Read timeout on send -> delivery_unknown: true.
        let timed_out = api
            .call_classified(
                ApiCall::post("/api/socialV2/send-message", json!({})).timeout(120),
                true,
            )
            .unwrap_err();
        assert!(timed_out.delivery_unknown, "read timeout after write is unknown");
        assert_eq!(timed_out.message, "The operation was aborted due to timeout");

        server.join().unwrap();

        // 10. Closed port (connect refused -> NotCommitted) on send -> delivery_unknown: false.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let closed_ctx = RuntimeContext::from_root(&root).unwrap().with_console_port(closed);
        let closed_api = Api {
            context: &closed_ctx,
            filter_reads: false,
        };
        let not_committed = closed_api
            .call_classified(ApiCall::post("/api/socialV2/send-message", json!({})), true)
            .unwrap_err();
        assert!(!not_committed.delivery_unknown, "connect refusal is not committed");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn qq_tools_filters_sticker_images_forward_media_and_chat_post_responses() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for body in [
                json!({
                    "ok": true,
                    "sticker": {"id": "s1", "desc": "SECRET-sticker-desc"},
                    "image": {"mimeType": "image/png", "data": "AA==", "text": "SECRET-sticker-img"}
                })
                .to_string(),
                json!({"ok": true, "images": [], "note": "SECRET-empty-note"}).to_string(),
                json!({
                    "ok": true,
                    "images": [{"kind": "image", "index": 1, "mimeType": "image/png", "data": "AA==", "text": "SECRET-msg-img"}]
                })
                .to_string(),
                json!({
                    "ok": true,
                    "messages": [{"seq": 1, "text": "SECRET-fwd-msg", "media": [{"kind": "image", "url": "https://example.test/a.png"}]}]
                })
                .to_string(),
                json!({
                    "ok": true,
                    "images": [{"index": 1, "mimeType": "image/png", "data": "AA==", "text": "SECRET-fwd-img"}]
                })
                .to_string(),
                json!({
                    "ok": true,
                    "key": "group:1",
                    "category": "activeTopic",
                    "content": "SECRET-topic",
                    "memory": "SECRET-memory"
                })
                .to_string(),
                json!({
                    "ok": true,
                    "sticker": {"id": "s1", "desc": "SECRET-desc", "localNote": "SECRET-local", "tags": ["SECRET-tag"]}
                })
                .to_string(),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-469-qq-tools-")),
        );
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "tok-469",
                "socialV2": {
                    "context": {"stripFromModelText": ["SECRET"]},
                    "tools": {
                        "getStickerImage": true,
                        "getImages": true,
                        "getForwardMsg": true,
                        "memory": true,
                        "stickerNote": true
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap().with_console_port(port);

        let sticker = call_tool("qq_get_sticker_image", &json!({"key":"group:1","token":"t","stickerId":"s1"}), &context);
        let img_empty = call_tool("qq_get_message_images", &json!({"key":"group:1","token":"t","messageId":"m1"}), &context);
        let img_ok = call_tool("qq_get_message_images", &json!({"key":"group:1","token":"t","messageId":"m2"}), &context);
        let fwd = call_tool("qq_get_forward_msg", &json!({"key":"group:1","token":"t","id":"f1"}), &context);
        let mem_post = call_tool("qq_memory_append", &json!({"key":"group:1","token":"t","category":"activeTopic","content":"x"}), &context);
        let sticker_post = call_tool("qq_sticker_note", &json!({"key":"group:1","token":"t","stickerId":"s1","note":"x"}), &context);

        server.join().unwrap();

        for (label, outcome) in [
            ("qq_get_sticker_image", sticker),
            ("images_message_outcome empty", img_empty),
            ("images_message_outcome ok", img_ok),
            ("qq_get_forward_msg", fwd),
            ("qq_memory_append", mem_post),
            ("qq_sticker_note", sticker_post),
        ] {
            let texts: String = outcome
                .content
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!texts.contains("SECRET"), "{label} leaked SECRET: {texts}");
        }
    }

    #[test]
    fn qq_tools_filters_result_error_messages() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"error":"SECRET-console-err"}"#;
            write!(
                stream,
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-469-qq-err-")),
        );
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "tok-469-err",
                "socialV2": {
                    "context": {"stripFromModelText": ["SECRET"]},
                    "tools": {"memory": true}
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap().with_console_port(port);
        let outcome = call_tool(
            "qq_memory_append",
            &json!({"key":"group:1","token":"t","category":"activeTopic","content":"x"}),
            &context,
        );
        server.join().unwrap();
        assert!(outcome.is_error);
        let err_text = outcome.content[0]["text"].as_str().unwrap();
        assert!(!err_text.contains("SECRET"), "result Err(e) leaked stripped term: {err_text}");
    }

    #[test]
    fn t113_mid_burst_mute_returns_definite_refusal_with_sent_and_pending() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = json!({
            "ok": false,
            "muted": true,
            "batchId": "b-113",
            "total": 3,
            "sent": 1,
            "failed": 2,
            "unknown": [],
            "pending": [1, 2],
            "notCommitted": [1],
            "cancelled": [2],
            "superseded": [],
            "error": "发送失败（已发 1 条）：OneBot 网关退回并拒绝了此次发信请求（被禁言 result=120）；当前群内正处于禁言状态且解禁时间未明（muted end unknown）"
        })
        .to_string();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                write!(
                    stream,
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-113-burst-")),
        );
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "tok-113-burst",
                "socialV2": {"tools": {"sendBurst": true, "sendMessage": true}}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap().with_console_port(port);
        for (tool, args) in [
            ("qq_send_burst", json!({"groupId": "70001", "token": "t", "messages": ["a", "b", "c"]})),
            ("qq_send_message", json!({"key": "group:70001", "token": "t", "messages": ["a", "b", "c"]})),
        ] {
            let outcome = call_tool(tool, &args, &context);
            assert!(outcome.is_error, "{tool} must report error");
            assert!(
                !outcome.delivery_unknown,
                "{tool} mid-burst mute refusal must not report delivery_unknown=true"
            );
            let text = outcome.content[0]["text"].as_str().unwrap();
            assert!(
                text.contains("已发 1") && text.contains("未发 2"),
                "{tool} must report sent and pending counts accurately: {text}"
            );
            assert!(
                text.contains("禁言"),
                "{tool} must report mute refusal: {text}"
            );
        }
        server.join().unwrap();
    }

    #[test]
    fn t113_poke_first_refusal_returns_definite_refusal() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let body = json!({
            "ok": false,
            "error": "拍一拍失败：当前群内正处于禁言状态且解禁时间未明（muted end unknown），消息没有发出，也不会重发。禁言结束前不要再在这个群发消息。[END_TURN]"
        })
        .to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            write!(
                stream,
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-113-poke-")),
        );
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        for dir in ["config", "data", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            json!({
                "consoleToken": "tok-113-poke",
                "socialV2": {"tools": {"sendPoke": true}}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();

        let context = RuntimeContext::from_root(&root).unwrap().with_console_port(port);
        let outcome = call_tool(
            "qq_send_poke",
            &json!({"key": "group:70001", "token": "t", "targetUserId": "822"}),
            &context,
        );
        server.join().unwrap();
        assert!(outcome.is_error);
        assert!(
            !outcome.delivery_unknown,
            "qq_send_poke mute refusal must not report delivery_unknown"
        );
        let text = outcome.content[0]["text"].as_str().unwrap();
        assert!(text.contains("禁言") && text.contains("END_TURN"), "{text}");
    }
}
