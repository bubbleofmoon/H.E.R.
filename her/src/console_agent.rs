//! Agent-facing console surface (ticket 14): the global agent-call gate, the in-memory read
//! receipts, the group-member check and the group poke.
//!
//! This module is a child of `console.rs` (`#[path]`), so it uses that file's private helpers. It
//! ports the JS bridge's central agent middleware (`bridge.js`, around 3405-3500) and the
//! handlers whose JS code has no equivalent in the older Rust console.

use super::*;
use crate::conversation_state::{Conversation, ConversationState, SocialDocument};
pub(super) use crate::wake_snapshot::{
    attach_receipts_conv, build_wake_snapshot_conv, clear_snapshot_grant, epoch_of_conv,
    grant_snapshot, note_receipts, note_receipts_conv, note_urgent_delivery, receipt_scope,
    receipts_of_conv, through_of, through_of_conv, urgent_delivered_seqs, write_state_receipts,
};
#[cfg(test)]
pub(super) use crate::wake_snapshot::receipts_for;
use std::collections::{BTreeSet, HashMap as StdHashMap};
use std::sync::Mutex;

/// The live bridge and console share state, but delivery receipts belong to the console process.
pub(super) fn wake_snapshot(context: &RuntimeContext, _cfg: &Value, body: &str) -> Result<Value, (u16, String)> {
    let input = parse_object_body(body)?;
    let key = body_text(&input, "key");
    let token = body_text(&input, "token");
    let evidence_only = input.get("readOnly") == Some(&json!(true));
    let scoped = context.without_read_retries();
    let context = &scoped;
    let (_gate, current, fresh) = social_state::acquire_wake_policy(context, evidence_only)
        .map_err(SocialError::into_http)?;
    let cfg = &fresh;
    let doc = ConversationState::for_runtime(context).read_document()?;
    if current.mode != crate::config::Mode::Mimic
        || doc.verified_pause()?
        || !crate::config::social_v2_enabled(cfg)
        || !crate::social_state::mimic_admitted(cfg, &key)
        || !agent_token_matches_doc(&doc, &key, &token)
    {
        return Err((403, "wake snapshot invalidated".into()));
    }
    let conv_typed = doc.conversation(&key).unwrap_or_default();
    let conv_val = conv_typed.to_value();
    let conv = &conv_val;
    if evidence_only {
        let turn = body_text(&input, "turnId");
        let delivered = urgent_delivered_seqs(context, &key, &turn);
        return Ok(json!({"urgentDeliveredSeqs":delivered}));
    }
    let epoch = epoch_of_conv(&conv_typed);
    let turn = body_text(&input, "turnId");
    let (_, mut budget) = captured_turn_budget(context, cfg, &key, &epoch, conv, false)?
        .filter(|(id, _)| !turn.is_empty() && id == &turn)
        .ok_or_else(|| (409, "wake snapshot turn changed".to_owned()))?;
    clear_snapshot_grant(context, &key);
    let Some(mut packet) = build_wake_snapshot_conv(context, cfg, &key, &conv_typed) else {
        return Ok(Value::Null);
    };
    // A later engagement cannot extend authority beyond the deadline of this offer.
    budget.ceiling = budget.deadline_for(conv);
    if budget.expired(conv) { return Err((409, "wake snapshot expired".into())); }
    let seqs: BTreeSet<i64> = packet["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| js_safe_integer(&message["seq"]).filter(|seq| *seq > 0))
        .collect();
    grant_snapshot(context, &key, epoch, budget, seqs);
    packet["readThroughSeq"] = json!(through_of_conv(context, &key, &conv_typed));
    Ok(packet)
}

// ----- the central agent gate -------------------------------------------------------------------------------

fn is_live_agent_token(context: &RuntimeContext, token: &str) -> Result<bool, (u16, String)> {
    let doc = ConversationState::for_runtime(context).read_document()?;
    let matched = doc.conversations().any(|(_, conv)| conv.matches_token(token));
    Ok(matched)
}

const ADMIN_ONLY_V2_PATHS: [&str; 6] = [
    "/api/socialV2/config",
    "/api/socialV2/activity",
    "/api/socialV2/reset",
    "/api/socialV2/states",
    "/api/socialV2/wake",
    "/api/socialV2/initial-prompt",
];

/// Routes an agent session token may reach (bridge.js `agentAllowed`).
fn agent_surface(path: &str) -> bool {
    path == "/api/status"
        || path.starts_with("/api/socialV2/")
        || path.starts_with("/api/memory/")
        || path.starts_with("/api/send/")
        || path.starts_with("/api/images/")
        || path == "/api/authorize/read"
}

/// Everything the JS server checks, in its order, for a request that declares itself an agent call
/// (`x-agent-call`) or carries an `x-agent-token`. Runs after the console token check.
pub(super) fn agent_global_denial(req: &Request, cfg: &Value, context: &RuntimeContext) -> Option<(u16, String)> {
    let path = req.path.as_str();
    let token = req.headers.get("x-agent-token");
    let token_present = token.map(|t| !t.is_empty()).unwrap_or(false);
    if req.headers.contains_key("x-agent-call") {
        if token_present {
            match is_live_agent_token(context, token.unwrap()) {
                Ok(true) => {}
                Ok(false) => return Some((403, "未授权：所附会话令牌校验不通过".to_string())),
                Err(error) => return Some(error),
            }
        } else if !(path == "/api/status" || path.starts_with("/api/send/") || path.starts_with("/api/images/")) {
            return Some((403, "未授权：该接口的工具调用方须附上合法的会话令牌".to_string()));
        }
    }
    let token = token?;
    if token.is_empty() {
        return Some((403, "agent token 不能为空".to_string()));
    }
    let v2_surface = path.starts_with("/api/socialV2/") || path.starts_with("/api/send/") || path.starts_with("/api/images/");
    if v2_surface {
        match ConversationState::for_runtime(context).read_document() {
            Ok(doc) => {
                if doc.paused() {
                    return Some((403, "当前已暂停，不允许执行 v2 工具".to_string()));
                }
            }
            Err(error) => return Some(error),
        }
        if !crate::config::social_v2_enabled(cfg) {
            return Some((403, "二代社交功能已停用，禁止调用 v2 工具".to_string()));
        }
    }
    if path.starts_with("/api/socialV2/") {
        match current_mode_for(context) {
            Ok(crate::config::Mode::Mimic) => {}
            Ok(_) => return Some((403, "当前接口仅限 mimic 模式调用".to_string())),
            Err(error) => return Some(error),
        }
    }
    let admin_only = ADMIN_ONLY_V2_PATHS.contains(&path)
        || (path == "/api/socialV2/feedback" && req.method == "GET")
        || (path == "/api/socialV2/tool-log" && req.method == "GET")
        || path == "/api/stickers"
        || path.starts_with("/api/stickers/");
    if admin_only || !agent_surface(path) {
        return Some((403, "此操作仅开放给控制台访问".to_string()));
    }
    None
}

// ----- JS helpers ------------------------------------------------------------------------------------------

/// `String(value ?? '').trim()` for an optional body member.
pub(super) fn body_text(body: &Value, name: &str) -> String {
    match body.get(name) {
        None | Some(Value::Null) => String::new(),
        Some(v) => social_policy_js_string(v).trim_matches(social_policy_js_trim_char).to_string(),
    }
}

/// A `(status, message)` error as a JSON reply; messages that already are JSON objects pass through.
pub(super) fn error_value(error: (u16, String)) -> (u16, Value) {
    let (status, message) = error;
    if message.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(&message) {
            return (status, value);
        }
    }
    (status, json!({ "ok": false, "error": message }))
}

pub(super) use crate::social_state::{
    access_allowed as mode_allowed, parse_key, KEY_FORMAT_ERROR,
};

// ----- group poke -----------------------------------------------------------------------------------------

/// JS `assertGroupMember`: Some(reason) when the target is not provably a member (fail closed).
fn assert_group_member(ob: &crate::onebot::OneBot, group_id: i64, user_id: &str) -> Option<String> {
    let reply = match ob.request("get_group_member_list", json!({ "group_id": group_id })) {
        Some(r) => r,
        None => return Some(format!("拉取群 {group_id} 成员清单出错：OneBot 成员接口通讯异常")),
    };
    if reply.get("status").and_then(Value::as_str) != Some("ok") || reply.get("retcode").and_then(Value::as_i64) != Some(0) {
        let retcode = reply.get("retcode").map(social_policy_js_string).unwrap_or_else(|| "undefined".to_string());
        let wording = reply.get("wording").and_then(Value::as_str).unwrap_or("");
        return Some(format!("拉取群 {group_id} 成员清单出错：网关动作被拒（retcode={retcode} {wording}）"));
    }
    let data = reply.get("data").cloned().unwrap_or(Value::Null);
    let members: Vec<Value> = match &data {
        Value::Array(a) => a.clone(),
        other => other.get("data").and_then(Value::as_array).cloned().unwrap_or_default(),
    };
    let ids: Vec<String> = members
        .iter()
        .map(|m| m.get("user_id").filter(|v| !v.is_null()).map(social_policy_js_string).unwrap_or_default())
        .filter(|s| !s.is_empty())
        .collect();
    if ids.is_empty() {
        return Some(format!("群 {group_id} 名单返回为空，无法核验拍一拍对象"));
    }
    if ids.iter().any(|id| id == user_id) {
        None
    } else {
        Some(format!("账号 {user_id} 不在群 {group_id} 成员中，未执行拍一拍"))
    }
}

/// `POST /api/socialV2/send-poke` (bridge.js 5529). The group member check, the quota reservation and the
/// pre-send validity check run before the poke leaves; a refused or failed poke gives its quota back.
pub(super) fn send_poke(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    body: &str,
) -> (u16, Value) {
    match send_poke_inner(context, cfg, headers, body) {
        Ok(reply) => reply,
        Err(error) => error_value(error),
    }
}

fn send_poke_inner(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    body: &str,
) -> Result<(u16, Value), (u16, String)> {
    let b = parse_object_body(body)?;
    let key = body_text(&b, "key");
    let target = {
        let t = body_text(&b, "targetUserId");
        if b.get("targetUserId").map(|v| !v.is_null()).unwrap_or(false) { t } else { body_text(&b, "userId") }
    };
    if key.is_empty() {
        return Err((400, "key 不能为空".to_string()));
    }
    if current_mode_for(context)? != crate::config::Mode::Mimic {
        return Err((403, "当前接口仅限 mimic 模式调用".to_string()));
    }
    let token = headers.get("x-agent-token").cloned().unwrap_or_default();
    if token.is_empty() {
        return Err((403, "处于二代仿真态调用该动作时，必须附带对应会话口令".to_string()));
    }
    if !agent_token_ok_for(context, &key, &token)? {
        return Err((403, "agent token 无效".to_string()));
    }
    if !social_v2_projection_session_allowed(cfg, &key) {
        return Err((403, "目标会话未被当前运行模式放行".to_string()));
    }
    if !tool_enabled(cfg, "sendPoke") {
        return Err((403, "工具未启用：qq_send_poke".to_string()));
    }
    if ConversationState::for_runtime(context).read_document()?.paused() {
        return Err((403, "当前处于暂停态，禁用拍一拍".to_string()));
    }
    let Some((kind, id_s, id)) = parse_key(&key) else {
        return Err((400, KEY_FORMAT_ERROR.to_string()));
    };
    if !mode_allowed(cfg, crate::config::Mode::Mimic, &key) {
        return Err((403, "当前运行模式无权改动此会话".to_string()));
    }
    if silent_blocks_send(context, cfg, &key)? {
        return Err((403, "当前处于静默状态，暂停拍一拍动作".to_string()));
    }
    if kind == "group" && target.is_empty() {
        return Err((400, "群聊场景发起拍一拍动作时必须写明目标群友编号（targetUserId）".to_string()));
    }
    let target_ok = target.as_bytes().first().map(|b| (b'1'..=b'9').contains(b)).unwrap_or(false) && target.bytes().all(|b| b.is_ascii_digit());
    if !target.is_empty() && !target_ok {
        return Err((400, "targetUserId 必须是正整数 QQ 号".to_string()));
    }
    if let Some(storage) = canonical_v2_key(&key) {
        mute_send_denial(context, cfg, &storage, &token)?;
    }
    let ob = onebot_for_runtime(context, cfg).map_err(|error| (503, error))?;
    if kind == "group" {
        if let Some(reason) = assert_group_member(&ob, id, &target) {
            return Err((403, reason));
        }
    }
    let storage_key = canonical_v2_key(&key).ok_or((400, format!("无效的会话 key：{key}")))?;
    let epoch = crate::send_outbox::token_epoch(&token);
    // The token was accepted before the blocking member lookup. A revocation during
    // that lookup cancels this send before reserving quota, just like a later guard.
    send_guard_for(context, cfg, &storage_key, &epoch, GuardPolicy::Reserved2, "sendPoke")
        .map_err(|(status, message)| (status, format!("拍一拍失败：{message}")))?;
    let now = now_ms();
    reserve_send_quota(context, cfg, &storage_key, 1, now, &epoch)?;
    // The member check was asynchronous in JS and the operator may have changed mode, allow-list or silence
    // meanwhile: confirm once more right before the request.
    let outcome: Result<(), (u16, String)> = (|| {
        let (action, params) = if kind == "group" {
            ("group_poke", json!({ "group_id": id, "user_id": target.parse::<f64>().unwrap_or(0.0) as i64 }))
        } else {
            ("send_poke", json!({ "user_id": id }))
        };
        let submission = guarded_qq_submission(context, &ob, action, &params, || {
            send_guard_for(context, cfg, &storage_key, &epoch, GuardPolicy::Reserved2, "sendPoke")
                .map_err(|(status, m)| (if status == 403 { 403 } else { 500 }, m))
        })?;
        let reply = submission.ok().and_then(crate::onebot::PendingResponse::envelope)
            .ok_or((500, format!("OneBot {action} 连接失败")))?;
        if crate::onebot::is_mute_reply(&reply) {
            crate::group_mute::learn_from_refusal(context, &storage_key);
            return Err(mute_send_denial(context, cfg, &storage_key, &token).err()
                .unwrap_or((403, format!("OneBot {action} 被拒绝：禁言中（result=120）"))));
        }
        if reply.get("status").and_then(Value::as_str) != Some("ok") || reply.get("retcode").and_then(Value::as_i64) != Some(0) {
            let retcode = reply.get("retcode").map(social_policy_js_string).unwrap_or_else(|| "undefined".to_string());
            let wording = reply.get("wording").and_then(Value::as_str).unwrap_or("");
            return Err((500, format!("OneBot {action} 失败: retcode={retcode} {wording}")));
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            crate::group_mute::note_send_confirmed(context, &storage_key);
            let poke_text = if kind == "group" { format!("[拍一拍] 轻拍了 {target}") } else { "[拍一拍] 轻拍了你".to_string() };
            let recent_limit = crate::config::social_v2(cfg).context.recent_limit;
            let target_id = if target.is_empty() { id_s.to_string() } else { target.clone() };
            ConversationState::for_runtime(context)
                .update_existing(&storage_key, |conv| {
                    let record = json!({
                        "messageId": Value::Null, "sender": "我", "text": poke_text, "plain": poke_text, "tail": poke_text,
                        "kind": "poke", "quoteTargetIsSelf": false, "isOwner": true, "ownerLabel": "我", "isSelf": true,
                        "media": [], "hasMedia": false, "forwardIds": [], "hasForward": false,
                        "poke": { "targetId": target_id, "targetIsSelf": false, "groupId": if kind == "group" { json!(id_s) } else { Value::Null } },
                        "time": now_ms()
                    });
                    let mut list = conv
                        .field("recentMessages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    list.push(record);
                    if list.len() > recent_limit {
                        let excess = list.len() - recent_limit;
                        list.drain(0..excess);
                    }
                    conv.set_field("recentMessages", Value::Array(list));
                    crate::wake_sm::record_send_engagement(conv, now_ms(), true, true);
                    Ok(())
                })?
                .ok_or((404, format!("会话不存在：{storage_key}")))?;
            crate::safe_println!("[console] send-poke {key} 成功");
            crate::activity::append(
                context,
                &format!("{key} [mimic] 工具拍一拍{}", if kind == "group" { format!(" -> {target}") } else { String::new() }),
            );
            Ok((200, json!({ "ok": true, "key": key, "kind": kind, "targetUserId": if target.is_empty() { id_s.to_string() } else { target } })))
        }
        Err((status, message)) => {
            release_send_quota(context, &storage_key, now, 1);
            let status = if (400..600).contains(&status) { status } else { 500 };
            Err((status, format!("拍一拍失败：{message}")))
        }
    }
}

// ----- sending: one execution core for send-message, send-burst and /api/send/* -----------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SendFlavor {
    /// `POST /api/socialV2/send-message`
    Message,
    /// `POST /api/socialV2/send-burst`
    Burst,
    /// `POST /api/send/{group,private,reply}`
    Direct,
}

pub(super) struct SendCall<'a> {
    pub key: &'a str,
    pub kind: &'a str,
    pub id_s: &'a str,
    pub token: &'a str,
    pub messages: Vec<String>,
    pub reply_ref: String,
    pub at_user: Option<i64>,
    pub gap_mode: &'a str,
    pub body: &'a Value,
    pub flavor: SendFlavor,
    pub policy: GuardPolicy<'a>,
    /// Quote already resolved by the caller (JS resolves it before the quota for `/api/send/*`).
    pub resolved_quote: Option<(Value, Option<i64>)>,
    /// Whether this call is eligible to package a long reply as a forward message.
    pub can_forward: bool,
}

fn last_tool_send() -> &'static Mutex<StdHashMap<(String, String), i64>> {
    static LAST: std::sync::OnceLock<Mutex<StdHashMap<(String, String), i64>>> = std::sync::OnceLock::new();
    LAST.get_or_init(|| Mutex::new(StdHashMap::new()))
}

/// JS `dupSendBlock`: with `socialV2.send.duplicateWindowMs` > 0 a conversation takes one tool send per window.
pub(super) fn dup_send_block(context: &RuntimeContext, cfg: &Value, key: &str) -> Option<String> {
    duplicate_window(context, cfg, key, None)
}

fn claim_tool_send(context: &RuntimeContext, cfg: &Value, key: &str, at: i64) -> Option<String> {
    duplicate_window(context, cfg, key, Some(at))
}

fn release_unsent_tool_claim(context: &RuntimeContext, key: &str, at: i64) {
    let mut sends=last_tool_send().lock().unwrap_or_else(|p|p.into_inner());
    let scope=(receipt_scope(context),key.to_string());
    if sends.get(&scope)==Some(&at) {sends.remove(&scope);}
}

fn duplicate_window(context: &RuntimeContext, cfg: &Value, key: &str, mark: Option<i64>) -> Option<String> {
    let window = crate::settings::send::DUPLICATE_WINDOW.integer(cfg);
    let mut sends = last_tool_send().lock().unwrap_or_else(|p| p.into_inner());
    let scope = (receipt_scope(context), key.to_string());
    let now = mark.unwrap_or_else(now_ms);
    let gap = now - sends.get(&scope).copied().unwrap_or(0);
    if window > 0 && gap < window {
        return Some(format!("{} 秒前刚发过消息，同轮请勿连发；若有补充请并回上一句。", ((gap as f64) / 1000.0).round() as i64));
    }
    if mark.is_some() {
        sends.insert(scope, now);
    }
    None
}

fn js_slice_200(text: &str) -> String {
    String::from_utf16_lossy(&text.encode_utf16().take(200).collect::<Vec<u16>>())
}

fn truthy_json(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        _ => true,
    }
}

/// Parse a canonical OneBot integer message ID matching `Number.isSafeInteger`
/// with strict canonical decimal spelling (no whitespace, sign, leading zero,
/// decimal, exponent, or unsafe 64-bit value).
pub(crate) fn parse_safe_onebot_id(raw: &str) -> Option<i64> {
    let n = raw.parse::<i64>().ok()?;
    (n.to_string() == raw && n.unsigned_abs() <= 9_007_199_254_740_991).then_some(n)
}

/// Aliases describe one identifier. A conflict or malformed value disqualifies
/// the whole reply (including fields nested under the sender).
fn checked_id(fields: &[&Value], textual: bool) -> Result<Option<String>, ()> {
    let mut id = None;
    for field in fields.iter().filter(|v| !v.is_null()) {
        let value = match field {
            Value::String(text) if !text.trim().is_empty() && text.trim() == text => {
                if textual {
                    text.clone()
                } else {
                    parse_safe_onebot_id(text).ok_or(())?.to_string()
                }
            }
            _ if !textual => {
                let n = field.as_i64().ok_or(())?;
                if n.unsigned_abs() > 9_007_199_254_740_991 {
                    return Err(());
                }
                n.to_string()
            }
            _ => return Err(()),
        };
        if id.as_ref().is_some_and(|old| old != &value) {
            return Err(());
        }
        id = Some(value);
    }
    Ok(id)
}

pub(crate) fn validate_quote_scope(
    raw: &Value,
    kind: &str,
    conv_id: &str,
    message_id: &str,
    self_id: Option<i64>,
    projection: bool,
) -> Result<Option<String>, ()> {
    let opaque_projection_id = projection && parse_safe_onebot_id(message_id).is_none();
    let message = checked_id(&[&raw["message_id"], &raw["messageId"]], opaque_projection_id)?;
    let group = checked_id(&[&raw["group_id"], &raw["groupId"]], false)?;
    let user = checked_id(
        &[
            &raw["user_id"],
            &raw["userId"],
            &raw["sender"]["user_id"],
            &raw["sender"]["userId"],
        ],
        false,
    )?;
    let own = checked_id(&[&raw["self_id"], &raw["selfId"]], false)?;
    let target = checked_id(&[&raw["target_id"], &raw["targetId"]], false)?;
    let declared = checked_id(&[&raw["message_type"], &raw["messageType"]], true)?;
    if message
        .as_deref()
        .is_some_and(|actual| actual != message_id)
        || declared.as_deref().is_some_and(|actual| actual != kind)
    {
        return Err(());
    }
    if kind == "group" {
        if group.as_deref().is_some_and(|g| g != conv_id) || (!projection && group.is_none()) {
            return Err(());
        }
        return Ok(user);
    }
    if group.is_some() {
        return Err(());
    }
    let expected_self = self_id.map(|id| id.to_string());
    if let Some(ref expected) = expected_self {
        if own.as_deref().is_some_and(|actual| actual != expected) {
            return Err(());
        }
    }
    let bot_id = expected_self.or(own);
    let Some(ref speaker) = user else {
        return Err(());
    };
    if speaker == conv_id {
        if bot_id.as_deref() == Some(conv_id) {
            return Err(());
        }
        if let Some(ref tgt) = target {
            if bot_id.as_deref() != Some(tgt.as_str()) {
                return Err(());
            }
        }
        return Ok(user);
    }
    if bot_id.as_deref() == Some(speaker.as_str()) && target.as_deref() == Some(conv_id) {
        return Ok(user);
    }
    Err(())
}

/// JS `resolveReplyInfo`: the quoted message must demonstrably belong to this conversation.
pub(super) fn resolve_reply_info_js(
    context: Option<&RuntimeContext>,
    ob: &crate::onebot::OneBot,
    kind: &str,
    conv_id: &str,
    message_id: &str,
) -> Option<Value> {
    let mut info = reply_info_js(ob, kind, conv_id, message_id)?;
    if let Some(ctx) = context {
        let credentials = crate::harness::store::verbatim::Credentials::load(ctx).ok()?;
        if let Some(sender) = info["sender"].as_str() {
            info["sender"] = json!(credentials.mask(sender));
        }
        if let Some(text) = info["text"].as_str() {
            info["text"] = json!(js_slice_200(&credentials.mask(text)));
            return Some(info);
        }
    }
    info["text"] = json!(js_slice_200(info["text"].as_str()?));
    Some(info)
}

fn reply_info_js(
    ob: &crate::onebot::OneBot,
    kind: &str,
    conv_id: &str,
    message_id: &str,
) -> Option<Value> {
    let numeric = parse_safe_onebot_id(message_id)?;
    let reply = ob.request("get_msg", json!({ "message_id": numeric }))?;
    if reply["status"] != "ok" || reply["retcode"] != 0 {
        return None;
    }
    let raw = reply.get("data").filter(|data| data.is_object())?;
    let user = validate_quote_scope(raw, kind, conv_id, message_id, None, false).ok()?;
    let sender = ["card", "nickname"]
        .iter()
        .find_map(|key| raw["sender"][*key].as_str().filter(|s| !s.is_empty()))
        .or(user.as_deref())
        .unwrap_or("未知");
    let text = reply_text_of(ob.clone(), kind, conv_id, &raw["message"]);
    Some(json!({"sender":sender,"text":text,"userId":user}))
}

/// JS `resolveReplyTargetV2`: a reference may be a QQ message id or a local `seq` of `recentMessages`.
pub(super) fn resolve_quote_js(
    context: &RuntimeContext,
    ob: &crate::onebot::OneBot,
    storage_key: &str,
    kind: &str,
    id_s: &str,
    reference: &str,
) -> Option<(Value, String)> {
    if reference.is_empty()
        || reference.trim() != reference
        || parse_safe_onebot_id(reference).is_none()
    {
        return None;
    }
    let conv = ConversationState::for_runtime(context).read(storage_key).ok().flatten();
    let found = conv
        .as_ref()
        .and_then(|c| c.field("recentMessages"))
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|m| m.get("seq").map(social_policy_js_string).as_deref() == Some(reference)).cloned());
    let from_local = |found: &Value, real: &str| -> Option<Value> {
        let credentials = crate::harness::store::verbatim::Credentials::load(context).ok()?;
        let text = found
            .get("text")
            .filter(|v| truthy_json(v))
            .or_else(|| found.get("plain"))
            .map(social_policy_js_string)
            .unwrap_or_default();
        let sender = found
            .get("sender")
            .filter(|v| truthy_json(v))
            .map(social_policy_js_string)
            .unwrap_or_default();
        Some(json!({
            "sender": credentials.mask(&sender),
            "text": js_slice_200(&credentials.mask(&text)),
            "userId": Value::Null,
            "messageId": real,
            "seq": found.get("seq").cloned().unwrap_or(Value::Null),
        }))
    };
    let local_id = found.as_ref().and_then(|f| f.get("messageId")).filter(|v| truthy_json(v)).map(social_policy_js_string);
    let target=local_id.as_deref().unwrap_or(reference);
    parse_safe_onebot_id(target)?;
    let sequence=found.as_ref().and_then(|m|m["seq"].as_i64());
    let available=||crate::harness::store::verbatim::read::available(
        context,storage_key,Some(target),sequence,
    );
    if !available().ok()? {return None}
    let info=resolve_reply_info_js(Some(context),ob,kind,id_s,target)
        .or_else(||from_local(found.as_ref()?,local_id.as_deref()?))?;
    if !available().ok()? {return None}
    Some((info,target.to_string()))
}

pub(super) const UNRESOLVED_QUOTE: &str = "查不到待引用的原消息，请核对编号是否正确且归属当前对话（可先查详情确认）";

/// The process-wide send order (JS `sendChain`), owned by the recorded send.
pub(super) use crate::recorded_send::send_chain;

fn approved_group_pre_send_guard(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    message: &str,
    authorized: &dyn Fn() -> bool,
) -> Result<(), (u16, String)> {
    if !authorized()
        || !approved_group_allowed(cfg, key, message)
        || crate::pipeline::configured_outbound_violation(
            cfg,
            message,
            &crate::pipeline::outbound_secrets(context, cfg),
        )
        .is_some()
        || silent_blocks_send(context, cfg, key)?
    {
        return Err((403, "approved group send refused".into()));
    }
    mute_send_denial(context, cfg, key, "")?;
    let paused = ConversationState::for_runtime(context).read_document()?.paused();
    let mode_ok = current_mode_for(context).is_ok_and(|m| m == crate::config::Mode::ClosedAgent);
    if paused || !crate::config::social_v2_enabled(cfg) || !mode_ok {
        return Err((409, SEND_CANCELLED_MESSAGE.to_string()));
    }
    Ok(())
}

enum ForwardAttempt {
    Done(Result<(u16, Value), (u16, String)>),
    Fallback {
        messages: Vec<String>,
        claimed_tool_send_at: Option<i64>,
    },
}

#[allow(clippy::too_many_arguments)]
fn try_forward_send(
    context: &RuntimeContext,
    cfg: &Value,
    ob: &crate::onebot::OneBot,
    key: &str,
    kind: &str,
    id_s: &str,
    token: &str,
    flavor: SendFlavor,
    policy: GuardPolicy<'_>,
    tool_flag: &str,
    initial: &Value,
    joined: &str,
    chain: std::sync::MutexGuard<'static, ()>,
) -> ForwardAttempt {
    use crate::send_outbox::{token_epoch, ItemState};

    let secrets = crate::pipeline::outbound_secrets(context, cfg);
    let max_node = crate::forward_fmt::max_node_chars(cfg);
    let (canonical_full, node_parts) =
        match crate::forward_fmt::prepare_forward_parts(cfg, &secrets, joined, max_node) {
            Ok(prepared) => prepared,
            Err(why) => {
                crate::safe_println!("[console] forward 被哨兵拦下：{why}");
                return ForwardAttempt::Done(Err((
                    403,
                    "内容触及敏感词限制，已拦截该次发送".to_string(),
                )));
            }
        };
    let forward_msgs = vec![canonical_full.clone()];
    let turn_scope = if token.is_empty() {
        String::new()
    } else {
        match repeat_guard::admit(context, key, &forward_msgs) {
            Ok(scope) => scope,
            Err(err) => return ForwardAttempt::Done(Err(err)),
        }
    };
    let now = now_ms();
    let epoch = if token.is_empty() {
        String::new()
    } else {
        token_epoch(token)
    };
    let mut claimed_tool_send_at: Option<i64> = None;
    if flavor == SendFlavor::Message {
        if let Some(blocked) = claim_tool_send(context, cfg, key, now) {
            return ForwardAttempt::Done(Err((429, blocked)));
        }
        claimed_tool_send_at = Some(now);
    }
    if let Err(error) = reserve_send_quota(context, cfg, key, 1, now, &epoch) {
        if let Some(at) = claimed_tool_send_at {
            release_unsent_tool_claim(context, key, at);
        }
        return ForwardAttempt::Done(Err(error));
    }
    let (self_id, nickname) = match crate::forward_fmt::resolve_forward_author(context, ob, key) {
        Ok(author) => author,
        Err(why) => {
            release_send_quota(context, key, now, 1);
            if let Some(at) = claimed_tool_send_at {
                release_unsent_tool_claim(context, key, at);
            }
            return ForwardAttempt::Done(Err((503, why)));
        }
    };
    let nodes = crate::forward_fmt::build_forward_nodes(&node_parts, &self_id, &nickname);
    let digest = crate::forward_fmt::forward_node_digest(&node_parts);
    let purpose = match intent_purpose(context, policy) {
        Ok(purpose) => purpose,
        Err(error) => {
            release_send_quota(context, key, now, 1);
            if let Some(at) = claimed_tool_send_at {
                release_unsent_tool_claim(context, key, at);
            }
            return ForwardAttempt::Done(Err(error));
        }
    };
    let fields = json!({
        "kind": "forward",
        "key": key,
        "epoch": epoch,
        "purpose": purpose,
        "messages": [canonical_full],
        "delays": [],
        "replyTo": Value::Null,
        "atUser": Value::Null,
        "turnScope": turn_scope,
        "forwardDigest": digest,
        "nodeCount": nodes.len()
    });
    let recorded = match crate::recorded_send::Recorded::begin(context, now_ms, now, fields) {
        Ok(recorded) => recorded,
        Err(error) => {
            release_send_quota(context, key, now, 1);
            if let Some(at) = claimed_tool_send_at {
                release_unsent_tool_claim(context, key, at);
            }
            return ForwardAttempt::Done(Err(match error {
                crate::recorded_send::BeginError::Busy => {
                    (409, crate::recorded_send::BATCH_BUSY.to_string())
                }
                crate::recorded_send::BeginError::Intent(error) => {
                    (503, format!("发送意图未能持久记录，未发送：{error}"))
                }
                crate::recorded_send::BeginError::Muted(text) => {
                    mute_send_denial(context, cfg, key, token)
                        .err()
                        .unwrap_or((403, text))
                }
            }));
        }
    };
    let batch_id = recorded.batch_id().to_string();
    let mut stop: Option<(u16, String)> = None;
    let mut revision: Option<Value> = None;
    let mut discard_error: Option<String> = None;
    if let Err(err) = send_guard_for(context, cfg, key, &epoch, policy, tool_flag) {
        stop = Some(err);
    }
    if stop.is_none() {
        match console_reply::hold(
            context,
            cfg,
            ob,
            key,
            kind,
            id_s,
            &epoch,
            policy,
            tool_flag,
            &canonical_full,
            initial,
            None,
        ) {
            Ok(Some(packet)) => {
                revision = Some(packet);
                stop = Some((409, "对方又说了… 待发内容已取消，请修改或重新发送".into()));
            }
            Ok(None) => {}
            Err(err) => stop = Some(err),
        }
    }
    if stop.is_none() {
        if let Err(err) = send_guard_for(context, cfg, key, &epoch, policy, tool_flag) {
            stop = Some(err);
        }
    }
    let mut attempt_ms = 0;
    if stop.is_none() {
        match recorded.attempt(0, Some(&turn_scope)) {
            Ok(at) => attempt_ms = at,
            Err(error) => stop = Some((503, format!("发送意图未能持久记录，未发送：{error}"))),
        }
    }
    let target = if kind == "private" {
        crate::onebot::Target::Private(id_s.parse().unwrap_or(0))
    } else {
        crate::onebot::Target::Group(id_s.parse().unwrap_or(0))
    };
    let submission = match stop {
        Some(error) => Err(error),
        None => {
            let payload = crate::onebot::OneBot::forward_payload(&target, &nodes);
            guarded_qq_submission(context, ob, target.forward_action(), &payload, || {
                send_guard_for(context, cfg, key, &epoch, policy, tool_flag)
            })
        }
    };
    let pending = match submission {
        Ok(pending) => pending,
        Err(stop_err) => {
            drop(chain);
            if let Some(mut rev) = revision {
                let state = match recorded.superseded(&[0], &stop_err.1) {
                    Ok(()) => ItemState::Superseded,
                    Err(error) => {
                        discard_error = Some(format!("待发内容取消决定未能持久记录：{error}"));
                        ItemState::Cancelled
                    }
                };
                let states = vec![state];
                if let Err((s, e)) = finish_send_batch(context, cfg, key, Some(&epoch), now, 1, &[], false, None) {
                    return ForwardAttempt::Done(Err((
                        s,
                        format!("已发送 0 条消息，但运行时状态更新未能确认：{e}"),
                    )));
                }
                if let Some(error) = discard_error {
                    return ForwardAttempt::Done(Err((
                        503,
                        format!("批次已停止（已发 0 条），{error}"),
                    )));
                }
                if let Some(at) = claimed_tool_send_at {
                    release_unsent_tool_claim(context, key, at);
                }
                rev["key"] = json!(key);
                rev["batchId"] = json!(batch_id);
                rev["sent"] = json!(0);
                rev["progress"] = crate::send_outbox::progress_json(&batch_id, &states);
                if let Err(err) = console_reply::publish_revision(context, key, &epoch, &mut rev) {
                    return ForwardAttempt::Done(Err(err));
                }
                return ForwardAttempt::Done(Ok((200, rev)));
            }
            let record_err = recorded.cancelled(0, Some(&stop_err.1)).err();
            let states = vec![ItemState::Cancelled];
            if let Err((s, e)) = finish_send_batch(context, cfg, key, Some(&epoch), now, 1, &[], false, None) {
                return ForwardAttempt::Done(Err((
                    s,
                    format!("已发送 0 条消息，但运行时状态更新未能确认：{e}"),
                )));
            }
            if let Some(at) = claimed_tool_send_at {
                release_unsent_tool_claim(context, key, at);
            }
            let mut out = crate::send_outbox::progress_json(&batch_id, &states);
            out["ok"] = json!(false);
            let err_msg = match record_err {
                Some(re) => format!("{}；发送结果未能持久记录：{re}", stop_err.1),
                None => format!("{}（已发 0 条）", stop_err.1),
            };
            out["error"] = json!(err_msg);
            out["key"] = json!(key);
            if flavor != SendFlavor::Burst {
                out["quoted"] = Value::Null;
            }
            if flavor == SendFlavor::Message {
                out["delays"] = json!([]);
            }
            if crate::group_mute::active(context, key).is_some() || stop_err.0 == 403 {
                if let Err((_, text)) = mute_send_denial(context, cfg, key, token) {
                    out["muted"] = json!(true);
                    out["error"] = json!(text);
                }
            }
            return ForwardAttempt::Done(Ok((500, out)));
        }
    };
    let history = crate::recorded_send::History { ob, kind, id_s };
    let (outcome, format_rejection) = crate::onebot::PendingResponse::forward_outcome(pending);
    let settled = recorded.settle(
        0,
        attempt_ms,
        outcome,
        &history,
        crate::recorded_send::Proof::Forward {
            digest: &digest,
            forward_ids: &[],
        },
        &[],
    );
    match settled.state {
        ItemState::Confirmed { .. } => {
            drop(chain);
            if let Some(error) = settled.record_error {
                let _ = finish_send_batch(
                    context,
                    cfg,
                    key,
                    Some(&epoch),
                    now,
                    0,
                    &[(recorded.batch_id(), 0)],
                    true,
                    None,
                );
                return ForwardAttempt::Done(Err((
                    503,
                    format!("已发送 1 条消息，但确认结果未能持久记录：{error}"),
                )));
            }
            if let Err((status, error)) =
                finish_send_batch(context, cfg, key, Some(&epoch), now, 0, &[(recorded.batch_id(),0)], true, None)
            {
                return ForwardAttempt::Done(Err((
                    status,
                    format!("已发送 1 条消息，但运行时状态更新未能确认：{error}"),
                )));
            }
            let mut out = match flavor {
                SendFlavor::Message => json!({
                    "ok": true, "key": key, "batchId": batch_id, "sent": 1, "failed": 0,
                    "delays": [], "quoted": Value::Null, "forward": true, "nodeCount": nodes.len()
                }),
                SendFlavor::Burst => json!({
                    "ok": true, "key": key, "batchId": batch_id, "sent": 1, "failed": 0,
                    "forward": true, "nodeCount": nodes.len()
                }),
                SendFlavor::Direct => json!({
                    "ok": true, "key": key, "batchId": batch_id, "sent": 1, "failed": 0,
                    "quoted": Value::Null, "forward": true, "nodeCount": nodes.len()
                }),
            };
            if flavor != SendFlavor::Direct {
                if let Some(w) = find_cjk_space_warning(&forward_msgs) {
                    out["warn"] = json!(w);
                }
            }
            crate::safe_println!(
                "[console] send {key}: 成功转发 1 条（{} 节点）",
                nodes.len()
            );
            crate::activity::append(
                context,
                &format!(
                    "{key} [mimic] 已以合并转发发出长回复（{} 节点）",
                    nodes.len()
                ),
            );
            ForwardAttempt::Done(Ok((200, out)))
        }
        ItemState::NotCommitted
            if format_rejection
                && crate::group_mute::active(context, key).is_none()
                && settled.record_error.is_none() =>
        {
            // Definite non-mute format rejection: release the forward reservation and fall
            // back to split-text delivery through normal send admission and outbox accounting.
            if let Err((status, error)) =
                finish_send_batch(context, cfg, key, Some(&epoch), now, 1, &[], false, None)
            {
                return ForwardAttempt::Done(Err((status, format!("发送状态清理失败：{error}"))));
            }
            drop(recorded);
            drop(chain);
            let max_chars = crate::settings::send::MAX_CHARS.integer(cfg) as usize;
            let max_msgs = crate::settings::send::BURST_MAX.integer(cfg) as usize;
            let parts: Vec<String> = crate::onebot::split_message(&canonical_full, max_chars)
                .into_iter()
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty())
                .collect();
            if parts.is_empty() {
                if let Some(at) = claimed_tool_send_at {
                    release_unsent_tool_claim(context, key, at);
                }
                return ForwardAttempt::Done(Err((400, "归一化后没有可发送的消息".into())));
            }
            if parts.len() > 1
                && crate::settings::send::TextBatch::configured(cfg)
                    == crate::settings::send::TextBatch::Single
            {
                if let Some(at) = claimed_tool_send_at {
                    release_unsent_tool_claim(context, key, at);
                }
                return ForwardAttempt::Done(Err((
                    403,
                    "未开启分段发送，请把内容并作一条发出".to_string(),
                )));
            }
            if parts.len() > max_msgs {
                if let Some(at) = claimed_tool_send_at {
                    release_unsent_tool_claim(context, key, at);
                }
                return ForwardAttempt::Done(Err((400, format!("最多发送 {max_msgs} 条"))));
            }
            for part in &parts {
                if let Some(why) =
                    crate::pipeline::configured_outbound_violation(cfg, part, &secrets)
                {
                    if let Some(at) = claimed_tool_send_at {
                        release_unsent_tool_claim(context, key, at);
                    }
                    crate::safe_println!("[console] forward-fallback 被哨兵拦下：{why}");
                    return ForwardAttempt::Done(Err((
                        403,
                        "内容触及敏感词限制，已拦截该次发送".to_string(),
                    )));
                }
            }
            ForwardAttempt::Fallback {
                messages: parts,
                claimed_tool_send_at,
            }
        }
        other_state => {
            drop(chain);
            let release = if matches!(other_state, ItemState::NotCommitted) {
                1
            } else {
                0
            };
            if let Err((status, error)) =
                finish_send_batch(context, cfg, key, Some(&epoch), now, release, &[], false, None)
            {
                return ForwardAttempt::Done(Err((
                    status,
                    format!("已发送 0 条消息，但运行时状态更新未能确认：{error}"),
                )));
            }
            let states = vec![other_state];
            let mut out = crate::send_outbox::progress_json(&batch_id, &states);
            out["ok"] = json!(false);
            let error_text = match (&settled.error, &settled.record_error) {
                (Some(e), Some(re)) => {
                    format!("发送失败（已发 0 条）：{e}；发送结果未能持久记录：{re}")
                }
                (Some(e), None) => format!("发送失败（已发 0 条）：{e}"),
                (None, Some(re)) => format!("发送结果未能持久记录：{re}"),
                (None, None) => "发送失败（已发 0 条）".to_string(),
            };
            out["error"] = json!(error_text);
            out["key"] = json!(key);
            if flavor != SendFlavor::Burst {
                out["quoted"] = Value::Null;
            }
            if flavor == SendFlavor::Message {
                out["delays"] = json!([]);
            }
            if crate::group_mute::active(context, key).is_some()
                || settled
                    .error
                    .as_deref()
                    .is_some_and(crate::onebot::is_mute_refusal)
            {
                if let Err((_, text)) = mute_send_denial(context, cfg, key, token) {
                    out["muted"] = json!(true);
                    out["error"] = json!(text);
                }
            }
            ForwardAttempt::Done(Ok((500, out)))
        }
    }
}

/// Everything after the request-specific validation: quota reservation (persisted before any request),
/// quote resolution, the durable intent record, item-by-item sending with the validity check before each
/// item, and settlement of the conversation state.
pub(super) fn execute_send(context: &RuntimeContext, cfg: &Value, call: &SendCall<'_>) -> Result<(u16, Value), (u16, String)> {
    use crate::send_outbox::token_epoch;
    let (key, kind, id_s, token) = (call.key, call.kind, call.id_s, call.token);
    let normalized: Vec<String> = call.messages.iter().map(|m| crate::outbound_message::normalize(m))
        .filter(|m| !m.is_empty()).collect();
    if normalized.is_empty() { return Err((400, "归一化后没有可发送的消息".into())); }
    use crate::settings::send::{BURST_MIN_MS, GAP_BASE, GAP_MAX, GAP_PER_CHAR};
    let (at_user, flavor, policy) = (call.at_user, call.flavor, call.policy);
    mute_send_denial(context, cfg, key, token)?;
    let ob = onebot_for_runtime(context, cfg).map_err(|error| (503, error))?;
    let initial = ConversationState::for_runtime(context)
        .read(key)?
        .map(|c| c.to_value())
        .unwrap_or(Value::Null);
    let chain = send_chain();
    let fresh = context
        .load_config()
        .map_err(|_| (503, "send settings are unavailable".to_string()))?;
    let cfg = &fresh;
    let tool_flag = match flavor {
        SendFlavor::Message => "sendMessage",
        SendFlavor::Burst => "sendBurst",
        SendFlavor::Direct if kind == "private" => "sendPrivate",
        SendFlavor::Direct if !call.reply_ref.is_empty() => "reply",
        SendFlavor::Direct => "sendGroup",
    };

    let joined_for_forward = if call.can_forward
        && call.reply_ref.is_empty()
        && at_user.is_none()
        && !matches!(policy, GuardPolicy::ApprovedGroup { .. })
    {
        let joined = crate::outbound_message::normalize(&normalized.join("\n"));
        crate::forward_fmt::should_forward_long_reply(context, cfg, key, &joined).then_some(joined)
    } else {
        None
    };

    let (chain, fallback_messages, claimed_tool_send_at) = if let Some(joined) = joined_for_forward
    {
        match try_forward_send(
            context, cfg, &ob, key, kind, id_s, token, flavor, policy, tool_flag, &initial,
            &joined, chain,
        ) {
            ForwardAttempt::Done(result) => return result,
            ForwardAttempt::Fallback {
                messages: parts,
                claimed_tool_send_at: claimed,
            } => (send_chain(), Some(parts), claimed),
        }
    } else {
        (chain, None, None)
    };

    let text_messages = match fallback_messages {
        Some(parts) => parts,
        None => {
            if call.can_forward {
                prepare_text_batch(context, cfg, normalized, "send")?
            } else {
                normalized
            }
        }
    };
    let messages = &text_messages;
    let mut turn_scope = match policy {
        GuardPolicy::ApprovedGroup { turn, authorized } => {
            approved_group_pre_send_guard(context, cfg, key, &messages[0], authorized)?;
            repeat_guard::admit_in_scope(context, key, messages, Some(turn))?
        }
        _ if token.is_empty() => String::new(),
        _ => repeat_guard::admit(context, key, messages)?,
    };
    let clamp_gap = |ms: i64| -> i64 {
        let min = BURST_MIN_MS.integer(cfg);
        let max = GAP_MAX.integer(cfg);
        ms.clamp(min.min(max), max.max(min))
    };
    let count = messages.len();
    let mut delays: Vec<i64> = Vec::new();
    if count > 1 {
        match call.gap_mode {
            "fixed" => {
                let gaps: Vec<i64> = call
                    .body
                    .get("gaps")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
                    .unwrap_or_default();
                if gaps.len() >= count - 1 {
                    for g in gaps.iter().take(count - 1) {
                        delays.push(clamp_gap(*g));
                    }
                } else {
                    let g = clamp_gap(
                        call.body
                            .get("gapMs")
                            .and_then(|v| v.as_i64())
                            .unwrap_or_else(|| BURST_MIN_MS.integer(cfg)),
                    );
                    for _ in 0..count - 1 {
                        delays.push(g);
                    }
                }
            }
            "byLength" => {
                let base = GAP_BASE.integer(cfg);
                let per = GAP_PER_CHAR.integer(cfg);
                for m in messages.iter().take(count - 1) {
                    let chars = m.chars().count().max(1) as i64;
                    delays.push(clamp_gap(base.saturating_add(chars.saturating_mul(per))));
                }
            }
            _ => {
                for _ in 0..count - 1 {
                    delays.push(clamp_gap(crate::reply_timing::automatic_gap(cfg, rand01(), rand01())));
                }
            }
        }
    }
    let now = claimed_tool_send_at.unwrap_or_else(now_ms);
    let mut epoch = if token.is_empty() { String::new() } else { token_epoch(token) };
    if flavor == SendFlavor::Message && claimed_tool_send_at.is_none() {
        // All checks passed and the send is about to start: the duplicate window opens now (JS markToolSend).
        if let Some(blocked) = claim_tool_send(context, cfg, key, now) {
            return Err((429, blocked));
        }
    }
    // 1. Persist the quota reservation before anything else can fail or send.
    let approved_token = if let GuardPolicy::ApprovedGroup { turn, .. } = policy {
        let ensured = reserve_approved_group_send_quota(context, cfg, key, count, now)?;
        epoch = token_epoch(&ensured);
        turn_scope = format!("{epoch}:{turn}");
        Some(ensured)
    } else {
        if let Err(error) = reserve_send_quota(context, cfg, key, count, now, &epoch) {
            if flavor == SendFlavor::Message {
                release_unsent_tool_claim(context, key, now);
            }
            return Err(error);
        }
        None
    };
    let token = approved_token.as_deref().unwrap_or(token);
    // 2. Resolve the quote target. A refusal gives the reservation back; nothing was sent.
    let mut quoted = Value::Null;
    let mut actual_reply: Option<i64> = None;
    if let Some((info, id)) = call.resolved_quote.clone() {
        quoted = info;
        actual_reply = id;
    } else if !call.reply_ref.is_empty() {
        match resolve_quote_js(context, &ob, key, kind, id_s, &call.reply_ref) {
            Some((info, message_id)) => {
                let Some(parsed) = parse_safe_onebot_id(&message_id) else {
                    release_send_quota(context, key, now, count);
                    return Err((400, UNRESOLVED_QUOTE.to_string()));
                };
                actual_reply = Some(parsed);
                quoted = info;
            }
            None => {
                release_send_quota(context, key, now, count);
                return Err((400, UNRESOLVED_QUOTE.to_string()));
            }
        }
    }
    // 3. Claim the batch and record the intent before the first OneBot request. The claim is
    // held until the batch settles, so a resume cannot run it alongside this send.
    let approved = matches!(policy, GuardPolicy::ApprovedGroup { .. });
    let purpose = match intent_purpose(context, policy) {
        Ok(purpose) => purpose,
        Err(error) => {
            release_send_quota(context, key, now, count);
            return Err(error);
        }
    };
    let fields = json!({
        "key": key, "epoch": epoch, "purpose": purpose, "messages": messages,
        "delays": delays, "replyTo": actual_reply, "atUser": at_user, "turnScope": turn_scope
    });
    let recorded = match crate::recorded_send::Recorded::begin(context, now_ms, now, fields) {
        Ok(recorded) => recorded,
        Err(error) => {
            release_send_quota(context, key, now, count);
            return Err(match error {
                crate::recorded_send::BeginError::Busy => (409, crate::recorded_send::BATCH_BUSY.to_string()),
                crate::recorded_send::BeginError::Intent(error) => (503, format!("发送意图未能持久记录，未发送：{error}")),
                crate::recorded_send::BeginError::Muted(text) => {
                    if flavor == SendFlavor::Message {
                        release_unsent_tool_claim(context, key, now);
                    }
                    mute_send_denial(context, cfg, key, token).err().unwrap_or((403, text))
                }
            });
        }
    };
    let batch_id = recorded.batch_id().to_string();
    // 4. Send item by item, with durable attempt and outcome records.
    let indices: Vec<usize> = (0..count).collect();
    let plan = plan_for(messages, actual_reply, at_user, &indices);
    let tool_flag = match flavor {
        SendFlavor::Message => "sendMessage",
        SendFlavor::Burst => "sendBurst",
        SendFlavor::Direct if kind == "private" => "sendPrivate",
        SendFlavor::Direct if !call.reply_ref.is_empty() => "reply",
        SendFlavor::Direct => "sendGroup",
    };
    // JS `sendChain`: every outbound bubble (text and sticker) is serialized in enqueue order, and a
    // burst occupies the chain through its typing wait and gaps. Held until the items are sent;
    // quota settlement and state updates run after it is released.
    let report = run_send_items(context, cfg, &ob, &recorded, key, kind, id_s, &epoch, policy, tool_flag, &plan, &delays, &[], &initial, &turn_scope);
    drop(chain);
    // 5. Settle the reservation and the conversation state.
    let states = ordered_states(count, &report);
    let sent_items = sent_items_of(recorded.batch_id(), &report);
    let sent = sent_items.len();
    let release = report
        .states
        .iter()
        .filter(|(_, s)| matches!(s, crate::send_outbox::ItemState::NotCommitted | crate::send_outbox::ItemState::Cancelled | crate::send_outbox::ItemState::Superseded))
        .count();
    let full = sent == count;
    let targeting = json!({"replyToMessageId":actual_reply,"atUserId":at_user,"replyToUserId":quoted["userId"]});
    let targeted_sent = report.states.iter().any(|(idx,state)| *idx == 0 && matches!(state,crate::send_outbox::ItemState::Confirmed {..}));
    let settlement = finish_send_batch(context, cfg, key, Some(&epoch), now, release, &sent_items, full, targeted_sent.then_some(&targeting));
    if approved && (report.record_uncertain || states.iter().any(|state| state.needs_verification())
        || (sent > 0 && settlement.is_err())) {
        let mut out = crate::send_outbox::progress_json(&batch_id, &states);
        out["ok"] = json!(false);
        out["unknown"] = json!([0]);
        return Ok((500, out));
    }
    settlement.map_err(|(status, error)| (status, format!("已发送 {sent} 条消息，但运行时状态更新未能确认：{error}")))?;
    if let Some(error) = &report.discard_error {
        return Err((503, format!("批次已停止（已发 {sent} 条），{error}")));
    }
    if let Some(mut revision) = report.revision.clone() {
        if sent==0 && flavor==SendFlavor::Message {release_unsent_tool_claim(context,key,now);}
        revision["key"] = json!(key);
        revision["batchId"] = json!(batch_id);
        revision["sent"] = json!(sent);
        revision["progress"] = crate::send_outbox::progress_json(&batch_id, &states);
        console_reply::publish_revision(context, key, &epoch, &mut revision)?;
        return Ok((200,revision));
    }
    if !full {
        let mut out = crate::send_outbox::progress_json(&batch_id, &states);
        out["ok"] = json!(false);
        out["error"] = json!(partial_error_message(&report, sent));
        out["key"] = json!(key);
        if flavor != SendFlavor::Burst {
            out["quoted"] = quoted;
        }
        if flavor == SendFlavor::Message {
            out["delays"] = json!(delays);
        }
        if crate::group_mute::active(context, key).is_some()
            || report.first_error.as_deref().is_some_and(crate::onebot::is_mute_refusal)
        {
            if let Err((_, text)) = mute_send_denial(context, cfg, key, token) {
                out["muted"] = json!(true);
                let earlier = out["error"].as_str().unwrap_or("").to_string();
                out["error"] = json!(if sent == 0 {
                    text
                } else if report.stop.as_ref().is_some_and(|(s, _)| *s == 403)
                    && (earlier.contains("muted until") || earlier.contains("muted end unknown"))
                {
                    earlier
                } else {
                    format!("{earlier}；{text}")
                });
            }
        }
        return Ok((500, out));
    }
    let mut out = match flavor {
        SendFlavor::Message => json!({ "ok": true, "key": key, "batchId": batch_id, "sent": sent, "failed": count - sent, "delays": delays, "quoted": quoted }),
        SendFlavor::Burst => json!({ "ok": true, "key": key, "batchId": batch_id, "sent": sent, "failed": count - sent }),
        SendFlavor::Direct => json!({ "ok": true, "key": key, "batchId": batch_id, "sent": sent, "failed": if sent > 0 { 0 } else { 1 }, "quoted": quoted }),
    };
    if flavor != SendFlavor::Direct {
        if let Some(w) = find_cjk_space_warning(messages) {
            out["warn"] = json!(w);
        }
        if let Some(w) = find_split_boundary_warning(messages) {
            out["splitWarn"] = json!(w);
        }
    }
    crate::safe_println!("[console] send {key}: 成功 {sent}/{count} 条");
    crate::activity::append(
        context,
        &match flavor {
            SendFlavor::Message => format!("{key} [mimic] 工具通道已把本批消息合为一条并投递完毕，总计成功发出 {sent} 条（计划共 {count} 条）"),
            SendFlavor::Burst => format!("{key} [mimic] 工具通道已把本批消息拆为逐条气泡投递完毕，总计成功发出 {sent} 条（计划共 {count} 条）"),
            SendFlavor::Direct => format!("{key} [send] 成功 {sent}/1 条：{}", crate::activity::slice(&messages[0], 80)),
        },
    );
    Ok((200, out))
}

/// Validate inbound send messages when forward packaging is allowed, permitting long joined
/// replies to pass through into forward packaging when enabled for `storage_key`.
pub(super) fn prepare_send_messages(
    context: &RuntimeContext,
    cfg: &Value,
    storage_key: &str,
    messages: Vec<String>,
    allow_forward: bool,
    what: &str,
) -> Result<(Vec<String>, bool), (u16, String)> {
    use crate::settings::send::{TextBatch, BURST_MAX};

    let policy = TextBatch::configured(cfg);
    if messages.len() > 1 && policy == TextBatch::Single {
        return Err((403, "未开启分段发送，请把内容并作一条发出".to_string()));
    }
    let max_msgs = BURST_MAX.integer(cfg) as usize;
    if messages.len() > max_msgs {
        return Err((400, format!("最多发送 {max_msgs} 条")));
    }
    let secrets = crate::pipeline::outbound_secrets(context, cfg);
    for message in &messages {
        if let Some(why) = crate::pipeline::configured_outbound_violation(cfg, message, &secrets) {
            crate::safe_println!("[console] {what} 被哨兵拦下：{why}");
            return Err((403, "内容触及敏感词限制，已拦截该次发送".to_string()));
        }
    }
    if allow_forward
        && crate::settings::send::forward_long_replies_enabled(context, cfg, storage_key)
    {
        let normalized: Vec<String> = messages
            .iter()
            .map(|m| crate::outbound_message::normalize(m))
            .filter(|m| !m.is_empty())
            .collect();
        if normalized.is_empty() {
            return Err((400, "归一化后没有可发送的消息".into()));
        }
        let joined = crate::outbound_message::normalize(&normalized.join("\n"));
        if crate::forward_fmt::should_forward_long_reply(context, cfg, storage_key, &joined) {
            if let Some(why) =
                crate::pipeline::configured_outbound_violation(cfg, &joined, &secrets)
            {
                crate::safe_println!("[console] {what} 被哨兵拦下：{why}");
                return Err((403, "内容触及敏感词限制，已拦截该次发送".to_string()));
            }
            return Ok((vec![joined], true));
        }
    }
    prepare_text_batch(context, cfg, messages, what).map(|m| (m, false))
}

/// Validate the text parts and the final bubbles before running any send.
pub(super) fn prepare_text_batch(
    context: &RuntimeContext,
    cfg: &Value,
    messages: Vec<String>,
    what: &str,
) -> Result<Vec<String>, (u16, String)> {
    use crate::settings::send::{TextBatch, BURST_MAX, MAX_CHARS};

    let policy = TextBatch::configured(cfg);
    let multiple = messages.len() > 1;
    if multiple && policy == TextBatch::Single {
        return Err((403, "未开启分段发送，请把内容并作一条发出".to_string()));
    }
    let max_chars = MAX_CHARS.integer(cfg) as usize;
    if messages.iter().any(|m| m.encode_utf16().count() > max_chars) {
        return Err((400, format!("单条文本长度上限为 {max_chars} 字")));
    }
    let merging = multiple && policy == TextBatch::Merge;
    let messages = merge_multi(messages, merging);
    if merging && messages[0].encode_utf16().count() > max_chars {
        return Err((400, format!("合并后的消息不能超过 {max_chars} 字（包括换行）")));
    }
    let max_msgs = BURST_MAX.integer(cfg) as usize;
    if messages.len() > max_msgs {
        return Err((400, format!("最多发送 {max_msgs} 条")));
    }
    let secrets = crate::pipeline::outbound_secrets(context, cfg);
    for message in &messages {
        if let Some(why) = crate::pipeline::configured_outbound_violation(cfg, message, &secrets) {
            crate::safe_println!("[console] {what} 被哨兵拦下：{why}");
            return Err((403, "内容触及敏感词限制，已拦截该次发送".to_string()));
        }
    }
    Ok(messages)
}

fn burst_inner(context: &RuntimeContext, cfg: &Value, headers: &HashMap<String, String>, body: &str) -> Result<(u16, Value), (u16, String)> {
    let b = parse_object_body(body)?;
    let key = body_text(&b, "key");
    let messages = parse_messages(&b.get("messages").cloned().unwrap_or(Value::Null));
    let reply_given = b
        .get("replyToMessageId")
        .map(|v| !v.is_null() && !social_policy_js_string(v).trim_matches(social_policy_js_trim_char).is_empty())
        .unwrap_or(false);
    if reply_given {
        return Err((400, "连续多条发送接口不支持直接引用，要引用请换用专用回复工具".to_string()));
    }
    if key.is_empty() || messages.is_empty() {
        return Err((400, "key 和 messages 不能为空".to_string()));
    }
    let token = headers.get("x-agent-token").cloned().unwrap_or_default();
    if !token.is_empty() {
        if !agent_token_ok_for(context, &key, &token)? {
            return Err((403, "agent token 无效".to_string()));
        }
        if !social_v2_projection_session_allowed(cfg, &key) {
            return Err((403, "目标会话未被当前运行模式放行".to_string()));
        }
        if !tool_enabled(cfg, "sendBurst") {
            return Err((403, "工具未启用：qq_send_burst".to_string()));
        }
    }
    if current_mode_for(context)? != crate::config::Mode::Mimic {
        return Err((403, "当前接口仅限 mimic 模式调用".to_string()));
    }
    if token.is_empty() {
        return Err((403, "处于二代仿真态调用该动作时，必须附带对应会话口令".to_string()));
    }
    let Some((kind, id_s, _)) = parse_key(&key) else {
        return Err((400, KEY_FORMAT_ERROR.to_string()));
    };
    if !mode_allowed(cfg, crate::config::Mode::Mimic, &key) {
        return Err((403, "目标会话未被当前运行模式放行".to_string()));
    }
    if silent_blocks_send(context, cfg, &key)? {
        return Err((403, "当前处于静默状态，暂停对外发送".to_string()));
    }
    let storage_key = canonical_v2_key(&key).ok_or((400, format!("无效的会话 key：{key}")))?;
    let (messages, can_forward) =
        prepare_send_messages(context, cfg, &storage_key, messages, true, "send-burst")?;
    let call = SendCall {
        key: &storage_key,
        kind,
        id_s,
        token: &token,
        messages,
        reply_ref: String::new(),
        at_user: None,
        gap_mode: "auto",
        body: &b,
        flavor: SendFlavor::Burst,
        policy: GuardPolicy::Reserved2,
        resolved_quote: None,
        can_forward,
    };
    let (status, mut out) = execute_send(context, cfg, &call)?;
    out["key"] = json!(key);
    Ok((status, out))
}

pub(super) fn send_burst(context: &RuntimeContext, cfg: &Value, headers: &HashMap<String, String>, body: &str) -> (u16, Value) {
    match burst_inner(context, cfg, headers, body) {
        Ok(reply) => reply,
        Err(error) => error_value(error),
    }
}

/// `POST /api/send/{group,private,reply}` (bridge.js 7172). The session token is read from the body, as JS does.
pub(super) fn send_direct(context: &RuntimeContext, cfg: &Value, path: &str, body: &str) -> (u16, Value) {
    match direct_inner(context, cfg, path, body) {
        Ok(reply) => reply,
        Err(error) => error_value(error),
    }
}

fn direct_inner(context: &RuntimeContext, cfg: &Value, path: &str, body: &str) -> Result<(u16, Value), (u16, String)> {
    let b = parse_object_body(body)?;
    let token = body_text(&b, "token");
    let is_private = path == "/api/send/private";
    let is_reply = path == "/api/send/reply";
    let target_id = body_text(&b, if is_private { "userId" } else { "groupId" });
    let message = {
        let raw = body_text(&b, "message");
        match serde_json::from_str::<Value>(raw.trim()) {
            Ok(Value::String(s)) if raw.trim().starts_with('"') => s,
            _ => raw,
        }
    };
    let reply_present = b
        .get("replyToMessageId")
        .is_some_and(|v| !v.is_null() && !social_policy_js_string(v).is_empty());
    let reply_ref = b
        .get("replyToMessageId")
        .filter(|_| reply_present)
        .map(social_policy_js_string)
        .unwrap_or_default();
    let at_present = b.get("atUserId").map(truthy_json).unwrap_or(false);
    let at_user = b
        .get("atUserId")
        .filter(|v| !v.is_null())
        .and_then(|v| social_policy_js_string(v).trim().parse::<f64>().ok())
        .map(|n| n as i64);
    let key = format!("{}:{}", if is_private { "private" } else { "group" }, target_id);
    let mode = current_mode_for(context)?;
    if mode == crate::config::Mode::ChatOnly {
        return Err((403, "该发件接口只在受控直连或二代仿真模式下开放使用".to_string()));
    }
    let doc = ConversationState::for_runtime(context).read_document()?;
    if doc.paused() && !token.is_empty() {
        return Err((403, "当前处于暂停态，禁止调用发送接口".to_string()));
    }
    if target_id.is_empty() || message.is_empty() {
        return Err((400, "目标 id 和 message 不能为空".to_string()));
    }
    if is_private && at_present {
        return Err((400, "私聊不需要 @".to_string()));
    }
    if is_reply && !reply_present {
        return Err((400, "replyToMessageId 不能为空".to_string()));
    }
    if mode == crate::config::Mode::Mimic && token.is_empty() {
        return Err((403, "处于二代仿真态调用该动作时，必须附带对应会话口令".to_string()));
    }
    if !token.is_empty() && !agent_token_ok_for(context, &key, &token)? {
        return Err((403, "agent token 无效".to_string()));
    }
    let flag = if is_private { "sendPrivate" } else if is_reply { "reply" } else { "sendGroup" };
    if !token.is_empty() && !tool_enabled(cfg, flag) {
        return Err((403, format!("工具未启用：{flag}")));
    }
    if silent_blocks_send(context, cfg, &key)? {
        return Err((403, "当前处于静默状态，暂停对外发送".to_string()));
    }
    let Some((kind, id_s, _)) = parse_key(&key) else {
        return Err((400, "key 格式无效".to_string()));
    };
    if !mode_allowed(cfg, mode, &key) {
        return Err((403, "目标会话未被当前运行模式放行".to_string()));
    }
    if reply_present
        && (reply_ref.trim() != reply_ref || parse_safe_onebot_id(&reply_ref).is_none())
    {
        return Err((
            400,
            "用于引用的消息编号须设为非零安全整数（平台部分编号允许为负）".to_string(),
        ));
    }
    let storage_key = canonical_v2_key(&key).ok_or((400, "key 格式无效".to_string()))?;
    mute_send_denial(context, cfg, &storage_key, &token)?;
    let ob = onebot_for_runtime(context, cfg).map_err(|error| (503, error))?;
    let mut resolved_quote = None;
    if reply_present {
        let Some((info, real)) = resolve_quote_js(context, &ob, &storage_key, kind, id_s, &reply_ref) else {
            return Err((400, UNRESOLVED_QUOTE.to_string()));
        };
        let Some(parsed) = parse_safe_onebot_id(&real) else {
            return Err((400, UNRESOLVED_QUOTE.to_string()));
        };
        resolved_quote = Some((info, Some(parsed)));
    }
    let (messages, can_forward) = prepare_send_messages(
        context,
        cfg,
        &storage_key,
        vec![message],
        !reply_present && at_user.is_none(),
        "send",
    )?;
    if token.is_empty() {
        // Closed-agent (administrator chat) sends carry no session token; JS creates the conversation lazily.
        ConversationState::for_runtime(context).update_document(|doc| {
            if !doc.has_conversation(&storage_key) {
                doc.set_conversation(&storage_key, Conversation::new_default(context));
            }
            Ok(())
        })?;
    }
    let call = SendCall {
        key: &storage_key,
        kind,
        id_s,
        token: &token,
        messages,
        reply_ref: String::new(),
        at_user,
        gap_mode: "auto",
        body: &b,
        flavor: SendFlavor::Direct,
        policy: GuardPolicy::Reserved2OrClosedAgent,
        resolved_quote,
        can_forward,
    };
    let (status, mut out) = execute_send(context, cfg, &call)?;
    out["key"] = json!(key);
    Ok((status, out))
}

// ----- read marks and wake configuration -----------------------------------------------------------------

fn intent_purpose(
    context: &RuntimeContext,
    policy: GuardPolicy<'_>,
) -> Result<&'static str, (u16, String)> {
    match policy {
        GuardPolicy::ApprovedGroup { .. } => Ok("approved-group"),
        GuardPolicy::Reserved2OrClosedAgent => match current_mode_for(context)? {
            crate::config::Mode::ClosedAgent => Ok("closed-agent"),
            _ => Ok("reply"),
        },
        GuardPolicy::Reserved2 => Ok("reply"),
    }
}

fn pre_sleep_error(context: &RuntimeContext, key: &str, cfg: &Value, conv: &Conversation, conv_val: &Value, now: i64, what: &str) -> Option<(u16, String)> {
    let remaining = crate::wake::pre_sleep_remaining(conv_val, cfg, key, now)?;
    // The observation the prompt asks for; the reserved2 turn budget covers it.
    let pre_sleep_ms = crate::wake::required_pre_sleep_ms(cfg, key);
    let used = match wait_usage(context, key, conv) {
        Ok((_, used)) => used,
        Err(error) => return Some(error),
    };
    // The turn can finish without another observation once its wait allowance is spent.
    if used >= wait_policy(cfg).max_per_turn { return None; }
    let remain_min = (remaining as f64 / 60_000.0).ceil() as i64;
    let error = if what == "mark_read" {
        format!("尚不能提交已读收尾：静默等待还差约 {remain_min} 分钟，可传 timeoutMs={pre_sleep_ms} 走完睡前守候。守候期间一旦收到新消息先读再定，不用插话即可落盘休眠；每次成功发话后会按【互动窗口】重算余时。")
    } else {
        format!("尚不能写入下次唤醒方案：静默等待还差约 {remain_min} 分钟，可传 timeoutMs={pre_sleep_ms} 走完睡前守候。守候期间收到新消息先读再定，确认无需接茬即可保存设定退入休眠；每次成功发话后会按【互动窗口】重算余时。")
    };
    Some((
        400,
        json!({ "ok": false, "error": error, "preSleepWaitMs": pre_sleep_ms, "preSleepWaitRemainingMs": remaining }).to_string(),
    ))
}

/// JS `requestedReadThroughSeqV2`: Ok(None) when the request has no `throughSeq` member at all.
fn requested_through(raw: Option<&Value>, conv: &Conversation, through_now: i64, is_agent: bool) -> Result<Option<i64>, (u16, String)> {
    let Some(raw) = raw else { return Ok(None) };
    let last_unread = conv.field("lastUnreadSeq").and_then(js_safe_integer).unwrap_or(0);
    let max = if is_agent { through_now } else { last_unread };
    match js_safe_integer(raw) {
        Some(seq) if seq >= 0 && seq <= max && seq <= last_unread => Ok(Some(seq)),
        _ => Err((
            400,
            "throughSeq 须为非负整数且不可越过已阅读的连续编号；请先拉取未读列表再填入其 readThroughSeq".to_string(),
        )),
    }
}

/// JS `acknowledgeMessagesV2`: drops the acknowledged unread messages and moves the persistent mark.
fn acknowledge(context: &RuntimeContext, key: &str, conv: &mut Conversation, through: Option<i64>) -> usize {
    let marked = conv.acknowledge_unread(through);
    let conv_val = conv.to_value();
    let unread_vals = conv.unread_values();
    note_receipts(context, key, &conv_val, &unread_vals, &[]);
    marked
}

fn agent_header_token(headers: &HashMap<String, String>) -> Option<&str> {
    headers.get("x-agent-token").map(String::as_str)
}

fn note_acknowledged_urgent(context: &RuntimeContext, before: Option<&SocialDocument>, body: &str, reply: &Value) {
    // A configuration-only call or failed write is not an acknowledgement. Use the
    // requested prefix, never the response cursor (which can skip retained gaps).
    if reply["markedCount"].as_u64().unwrap_or(0) == 0 { return; }
    let Some(doc) = before else { return };
    let key = reply["key"].as_str().unwrap_or("");
    let Some(conv) = doc.conversation(key) else { return };
    let conv_val = conv.to_value();
    let input: Value = serde_json::from_str(body).unwrap_or_default();
    let Some(through) = js_safe_integer(&input["throughSeq"]) else { return };
    let acknowledged: Vec<_> = conv.unread_values().into_iter()
        .filter(|m| js_safe_integer(&m["seq"]).is_some_and(|seq| seq <= through)).collect();
    note_urgent_delivery(context, key, &conv_val, &acknowledged);
}

pub(super) fn mark_read(context: &RuntimeContext, cfg: &Value, headers: &HashMap<String, String>, body: &str) -> (u16, Value) {
    let before = ConversationState::for_runtime(context).read_document().ok();
    match mark_read_inner(context, cfg, headers, body) {
        Ok(reply) => {
            if agent_header_token(headers).is_some_and(|token| !token.is_empty()) {
                note_acknowledged_urgent(context, before.as_ref(), body, &reply);
            }
            (200, reply)
        },
        Err(error) => error_value(error),
    }
}

fn mark_read_inner(context: &RuntimeContext, cfg: &Value, headers: &HashMap<String, String>, body: &str) -> Result<Value, (u16, String)> {
    let b = parse_object_body(body)?;
    let key = body_text(&b, "key");
    if key.is_empty() {
        return Err((400, "key 不能为空".to_string()));
    }
    let agent_token = agent_header_token(headers);
    let (_, is_agent) = social_projection_request_doc(context, cfg, &key, agent_token, "markRead", "qq_mark_read")?;
    let storage_key = projection_storage_key(&key)?;
    let auth = agent_token.map(|token| SocialProjectionWriteAuth { token, tool_flag: "markRead", tool_name: "qq_mark_read" });
    ConversationState::for_runtime(context).update_document(|doc| {
        // The token is checked again under the state gate: a token rotated while the request waited
        // (a cancelled or replaced turn) must not be able to acknowledge anything.
        if let Some(auth) = auth {
            social_projection_write_denial_doc(context, doc, &storage_key, auth)?;
        }
        let mut conv = doc.conversation(&storage_key).unwrap_or_else(|| Conversation::new_default(context));
        let now = now_ms();
        let (_, wait_used) = wait_usage(context, &storage_key, &conv)?;
        let wait_max = wait_policy(cfg).max_per_turn;
        let exhausted = wait_used >= wait_max;
        let conv_val = conv.to_value();
        if conv.wake_config().is_none_or(crate::conversation_state::WakeConfigRecord::is_sleeping) {
            if let Some(error) = pre_sleep_error(context, &storage_key, cfg, &conv, &conv_val, now, "mark_read") {
                return Err(error);
            }
        }
        let requested = b.get("throughSeq");
        if b.get("clearAll").is_some() && (is_agent || requested.is_some() || b["clearAll"] != true) {
            return Err((400, "clearAll=true 仅限管理端单独使用".to_string()));
        }
        if requested.is_none() && (is_agent || b["clearAll"] != true) {
            return Err((400, "提交的本地序号上限请直接填上一轮读取结果给出的已读水位数值".to_string()));
        }
        let through = requested_through(requested, &conv, through_of_conv(context, &storage_key, &conv), is_agent)
            .map_err(|(status, error)| (status, if exhausted { format!("{error} {END_TURN}") } else { error }))?;
        let marked = acknowledge(context, &storage_key, &mut conv, through);
        conv.wake_lifecycle_mut().set_last_action_at(now);
        let mut wc_rec = conv.wake_config().cloned().unwrap_or_default();
        wc_rec.set_no_action_count(0);
        if wc_rec.infinite() != Some(true) && wc_rec.sleep_until_is_null() {
            wc_rec.set_infinite(true);
        }
        let mut wc = wc_rec.to_value();
        crate::wake::ensure_wakeable(&mut wc, cfg, now, rand01());
        if let Some(mut next_rec) = crate::conversation_state::WakeConfigRecord::from_value(&wc) {
            if next_rec.infinite() == Some(true) || next_rec.sleep_until_is_string() {
                next_rec.clear_sleep_retired();
            }
            next_rec.set_confirmed_at(now);
            next_rec.set_confirmed_by("mark_read");
            wc = next_rec.to_value();
            conv.set_wake_config(next_rec);
        } else {
            conv.set_wake_config_value(wc.clone());
        }
        let unread_count = conv.unread_count();
        let read_through = through_of_conv(context, &storage_key, &conv);
        doc.set_conversation(&storage_key, conv);
        let safety = wake_safety(&wc, now);
        let mut out = json!({
            "ok": true, "key": key, "markedCount": marked, "unreadCount": unread_count, "readThroughSeq": read_through,
            "wakeGuaranteed": safety["guaranteed"].clone(), "wakeSafety": safety, "wakeConfig": wc,
        });
        if exhausted { note_wait_budget(&mut out, wait_used, wait_max); }
        Ok(out)
    })
}

pub(super) fn wake_config(context: &RuntimeContext, cfg: &Value, headers: &HashMap<String, String>, body: &str) -> (u16, Value) {
    let before = ConversationState::for_runtime(context).read_document().ok();
    match wake_config_inner(context, cfg, headers, body) {
        Ok(reply) => {
            if agent_header_token(headers).is_some_and(|token| !token.is_empty()) {
                note_acknowledged_urgent(context, before.as_ref(), body, &reply);
            }
            (200, reply)
        },
        Err(error) => error_value(error),
    }
}

fn wake_config_inner(context: &RuntimeContext, cfg: &Value, headers: &HashMap<String, String>, body: &str) -> Result<Value, (u16, String)> {
    let b = parse_object_body(body)?;
    let key = body_text(&b, "key");
    if key.is_empty() {
        return Err((400, "key 不能为空".to_string()));
    }
    let agent_token = agent_header_token(headers);
    let (_, is_agent) = social_projection_request_doc(context, cfg, &key, agent_token, "setWakeConfig", "qq_set_wake_config")?;
    let storage_key = projection_storage_key(&key)?;
    let auth = agent_token.map(|token| SocialProjectionWriteAuth { token, tool_flag: "setWakeConfig", tool_name: "qq_set_wake_config" });
    ConversationState::for_runtime(context).update_document(|doc| {
        if let Some(auth) = auth {
            social_projection_write_denial_doc(context, doc, &storage_key, auth)?;
        }
        let mut conv = doc.conversation(&storage_key).unwrap_or_else(|| Conversation::new_default(context));
        let now = now_ms();
        let (_, wait_used) = wait_usage(context, &storage_key, &conv)?;
        let wait_max = wait_policy(cfg).max_per_turn;
        let exhausted = wait_used >= wait_max;
        let conv_val = conv.to_value();

        let current = conv.wake_config_value();
        let input = b.get("config").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
        let next = crate::wake::normalize_wake_config(&current, &input, cfg, &storage_key, now, rand01())?;
        if crate::wake::is_sleeping_config(&next) {
            if let Some(error) = pre_sleep_error(context, &storage_key, cfg, &conv, &conv_val, now, "wake_config") {
                return Err(error);
            }
        }
        let through = requested_through(b.get("throughSeq"), &conv, through_of_conv(context, &storage_key, &conv), is_agent)
            .map_err(|(status, error)| (status, if exhausted { format!("{error} {END_TURN}") } else { error }))?;
        // With the markRead tool switched off the mark is ignored and only the configuration is set.
        let acknowledge_on_close = through.is_some() && tool_enabled(cfg, "markRead");
        let marked = if acknowledge_on_close { acknowledge(context, &storage_key, &mut conv, through) } else { 0 };
        let mut wc = next.clone();
        if let Some(obj) = wc.as_object_mut() {
            obj.insert("lastWakeAt".into(), obj.get("lastWakeAt").filter(|v| truthy_json(v)).cloned().unwrap_or(json!(0)));
            obj.insert("wakeCount".into(), obj.get("wakeCount").filter(|v| truthy_json(v)).cloned().unwrap_or(json!(0)));
            obj.insert("noActionCount".into(), json!(0));
            obj.insert("confirmedAt".into(), json!(now));
            obj.insert("confirmedBy".into(), json!("set_wake_config"));
        }
        // Her (agent) and console changes of keywords or dropNames are logged and undoable (`wake_words.rs`).
        let mut recorded_val = conv.to_value();
        if crate::wake_words::record(&mut recorded_val, &current, &wc, if is_agent { "her" } else { "console" }, now).is_some() {
            if let Some(updated) = Conversation::from_value(&recorded_val) {
                conv = updated;
            }
        }
        conv.set_wake_config_value(wc.clone());
        conv.wake_lifecycle_mut().set_last_action_at(now);
        conv.wake_lifecycle_mut().reset_pre_sleep_wait();
        let unread_count = conv.unread_count();
        let read_through = through_of_conv(context, &storage_key, &conv);
        doc.set_conversation(&storage_key, conv);
        let mut out = json!({
            "ok": true, "key": key, "markedCount": marked, "unreadCount": unread_count, "readThroughSeq": read_through,
            "wakeConfig": wc.clone(), "wakeSafety": wake_safety(&wc, now),
        });
        if exhausted { note_wait_budget(&mut out, wait_used, wait_max); }
        Ok(out)
    })
}

// ----- message detail ------------------------------------------------------------------------------------

/// `GET /api/socialV2/message-detail?key=&messageId=` (bridge.js 6534): one message by QQ messageId or explicit local seq.
pub(super) fn message_detail(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    query: &HashMap<String, String>,
) -> (u16, Value) {
    match message_detail_inner(context, cfg, headers, query) {
        Ok(reply) => (200, reply),
        Err(error) => error_value(error),
    }
}

fn message_detail_inner(
    context: &RuntimeContext,
    cfg: &Value,
    headers: &HashMap<String, String>,
    query: &HashMap<String, String>,
) -> Result<Value, (u16, String)> {
    use crate::harness::history::detail::{self, Selector, Source};
    use crate::harness::store::verbatim::read::{self, Reader};
    let bad = || {
        (
            400,
            "请仅指定一个有效的本地记录编号或 QQ 消息编号。".to_string(),
        )
    };
    let unavailable = |error| (503, error);
    let denied = || (403, "当前无法读取这条消息。".to_string());
    let key = query.get("key").map(String::as_str).unwrap_or_default();
    let (kind, peer, _) = parse_key(key)
        .filter(|_| crate::social_state::canonical_key(key).as_deref() == Some(key))
        .ok_or_else(|| (400, KEY_FORMAT_ERROR.to_string()))?;
    let seq = query
        .get("seq")
        .map(|s| s.parse::<i64>())
        .transpose()
        .map_err(|_| bad())?;
    let selector = Selector::parse(seq, query.get("messageId").cloned()).ok_or_else(bad)?;
    let token = agent_header_token(headers);
    let authorize = || match token {
        Some(token) => detail::authorize(context, key, token).map_err(|_| denied()),
        None => Ok(cfg.clone()),
    };
    let current = authorize()?;
    let (conv, _) = social_projection_request_conv(
        context,
        &current,
        key,
        token,
        "getMessageDetail",
        "qq_get_message_detail",
    )?;
    let view = crate::model_view::with_blacklist(context, &current);
    let selected = detail::source(
        context,
        key,
        &Reader::open(context, key, &view).map_err(unavailable)?,
        &selector,
    )
    .map_err(unavailable)?;
    let mut info = match &selected {
        Source::Local(message) => detail::local_info(message, &current),
        Source::Unavailable => Value::Null,
        Source::Legacy(_) => {
            let Selector::Transport(id) = &selector else {
                return Err(bad());
            };
            let recent = conv
                .as_ref()
                .and_then(|c| c.field("recentMessages"))
                .and_then(Value::as_array)
                .and_then(|list| {
                    list.iter().find(|m| {
                        ["messageId", "message_id"].iter().any(|field| {
                            m.get(*field).map(social_policy_js_string).as_deref() == Some(id)
                        })
                    })
                });
            let seq = recent.and_then(|m| m["seq"].as_i64());
            let available = || read::available(context, key, Some(id), seq).map_err(unavailable);
            if !available()? {
                return Ok(selector.packet(key, Value::Null));
            }
            let raw = if let Some(m) = recent {
                legacy_detail(&current, m, kind, peer, id)
            } else {
                let ob = onebot_for_runtime(context, &current).map_err(unavailable)?;
                reply_info_js(&ob, kind, peer, id).map(|info| (info, true))
            };
            if authorize()? != current || !available()? {
                return Err(denied());
            }
            if let Some((mut info, complete)) = raw {
                let latest = crate::model_view::with_blacklist(context, &current);
                let reader = Reader::open(context, key, &latest).map_err(unavailable)?;
                info["messageId"] = json!(id);
                for field in ["sender", "text", "userId"] {
                    if let Some(value) = info[field].as_str() {
                        info[field] = json!(reader.visible(value));
                    }
                }
                if let Some(ids) = info["forwardIds"].as_array_mut() {
                    for item in ids {
                        *item = json!(reader.visible(&social_policy_js_string(item)));
                    }
                }
                detail::limit_text(&mut info, &current, complete);
                info
            } else {
                Value::Null
            }
        }
    };
    let latest = crate::model_view::with_blacklist(context, &current);
    let reader = Reader::open(context, key, &latest).map_err(unavailable)?;
    if selected != detail::source(context, key, &reader, &selector).map_err(unavailable)?
        || view != latest
    {
        info = Value::Null;
    }
    if authorize()? != current {
        return Err(denied());
    }
    Ok(selector.packet(key, info))
}

/// A projection belongs to the already authorized conversation. Keep only
/// display fields, and distinguish the known text from a stored preview.
fn legacy_detail(
    cfg: &Value,
    m: &Value,
    kind: &str,
    peer: &str,
    id: &str,
) -> Option<(Value, bool)> {
    let user = validate_quote_scope(m, kind, peer, id, None, true).ok()?;
    let rendered = crate::voice_stt::render_message_with_cfg(cfg, m);
    let m = rendered.as_ref();
    let full = m["fullText"].as_str();
    let text = full
        .or_else(|| m["text"].as_str().filter(|s| !s.is_empty()))
        .or_else(|| m["plain"].as_str())
        .unwrap_or_default();
    let units = text.encode_utf16().count();
    let complete = match m.get("textChars") {
        Some(count) => count.as_u64() == Some(units as u64),
        None => m["textTruncated"] != true && units < crate::inbound_text::PREVIEW_UNITS as usize,
    };
    let forward: Vec<_> = m["forwardIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v.is_string() || v.is_i64())
        .collect();
    let info = json!({
        "sender":m["sender"].as_str().unwrap_or(""),"text":text,
        "userId":user,"seq":m["seq"].as_i64(),"forwardIds":forward,"hasForward":m["hasForward"]==true,
    });
    Some((info, complete))
}

// ----- dispatch -------------------------------------------------------------------------------------------

/// JS `Number(value)` of an optional member (`undefined` is NaN).
pub(super) fn js_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => parse_js_number(s.trim_matches(social_policy_js_trim_char)),
        Some(_) => f64::NAN,
    }
}

/// JS `Number(value) || fallback`.
pub(super) fn js_number_or(value: Option<&Value>, fallback: f64) -> f64 {
    let n = match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => parse_js_number(s.trim_matches(social_policy_js_trim_char)),
        Some(_) => f64::NAN,
    };
    if n.is_nan() || n == 0.0 { fallback } else { n }
}

/// The agent routes of this module; `None` for every other request.
pub(super) fn route(caller: &front::VerifiedCaller, req: &Request) -> Option<(u16, Value)> {
    let context = &caller.context;
    let cfg = &caller.config;
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/socialV2/mark-read") => Some(mark_read(context, cfg, &req.headers, &req.body)),
        ("POST", "/api/socialV2/wake-config") => Some(wake_config(context, cfg, &req.headers, &req.body)),
        ("POST", "/api/socialV2/wait") => Some(match handle_wait_post(context, cfg, &req.headers, &req.body) {
            Ok(value) => (200, value),
            Err(error) => error_value(error),
        }),
        ("GET", "/api/socialV2/message-detail") => Some(message_detail(context, cfg, &req.headers, &req.query)),
        ("POST", "/api/socialV2/send-burst") => Some(send_burst(context, cfg, &req.headers, &req.body)),
        ("POST", "/api/socialV2/send-poke") => Some(send_poke(context, cfg, &req.headers, &req.body)),
        ("POST", path @ ("/api/send/group" | "/api/send/private" | "/api/send/reply")) => Some(send_direct(context, cfg, path, &req.body)),
        _ => None,
    }
}

/// `GET /api/status`: the real mode (JS `currentMode`); an agent call only gets the minimal object, never the
/// administrator fields (owner, allow-lists, activity).
pub(super) fn finish_status(caller: &front::VerifiedCaller, cfg: &Value, mut payload: Value) -> Value {
    let context = &caller.context;
    if caller.is_agent() {
        return json!({
            "mode": payload["mode"],
            "role": payload["role"],
            "roleMode": payload["roleMode"],
            "socialV2Paused": payload["socialV2Paused"],
        });
    }
    // Administrator-only: the summary carries other conversations' text.
    payload["activity"] = json!(crate::activity::tail(context, 100));
    let gateway = crate::gateway_health::published_status_for(context, cfg);
    payload["snowluma"] = gateway.clone();
    payload["gateway"] = gateway;
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorded_send::service_fixture;

    fn service_burst(
        context: &RuntimeContext,
        key: &str,
        ob: &crate::onebot::OneBot,
        messages: &[String],
    ) -> RunReport {
        let _chain = send_chain();
        let cfg = context.load_config().unwrap();
        let initial = context.read_social_state().unwrap()["conversations"][key].clone();
        let epoch = crate::send_outbox::token_epoch(service_fixture::TOKEN);
        let indices: Vec<_> = (0..messages.len()).collect();
        let plan = plan_for(messages, None, None, &indices);
        let record = crate::recorded_send::Recorded::begin(context, now_ms, now_ms(), json!({
            "key":key, "epoch":epoch, "purpose":"reply", "messages":messages, "delays":[]
        })).unwrap();
        run_send_items(
            context, &cfg, ob, &record, key, "group", key.strip_prefix("group:").unwrap(),
            &epoch, GuardPolicy::Reserved2, "sendBurst", &plan, &[], &[], &initial, "fixture",
        )
    }

    #[test]
    fn service_loss_transport_stops_the_attempted_bubble_and_tail_but_keeps_the_prefix() {
        let (root, context, key) = service_fixture::group(7111, crate::config::Mode::Mimic);
        let peer = crate::onebot::MemoryOneBot::new();
        let ob = crate::onebot::OneBot::in_memory(peer.clone());
        let report = service_fixture::withdraw_during_attempt(&context, 1, || {
            service_burst(&context, &key, &ob, &["first".into(), "second".into(), "last".into()])
        });
        assert_eq!(peer.count("send_group_msg"), 1, "a withdrawn bubble reached the gateway");
        assert_eq!(report.confirmed_ids().len(), 1);
        assert!(report.stop.is_some());
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let rows = crate::send_outbox::read_records(&reopened).unwrap();
        let batch = crate::send_outbox::fold_batch(&rows, rows[0]["batch"].as_str().unwrap()).unwrap();
        assert_eq!(batch.items.iter().map(|state| state.label()).collect::<Vec<_>>(),
            ["confirmed", "cancelled", "cancelled"]);
    }

    #[test]
    fn service_loss_transport_stops_a_forward_after_the_attempt_without_text_fallback() {
        let (root, context, key) = service_fixture::group(7112, crate::config::Mode::Mimic);
        let peer = crate::onebot::MemoryOneBot::new();
        let ob = crate::onebot::OneBot::in_memory(peer.clone());
        let cfg = context.load_config().unwrap();
        let initial = context.read_social_state().unwrap()["conversations"][&key].clone();
        let result = service_fixture::withdraw_during_attempt(&context, 0, || {
            try_forward_send(&context, &cfg, &ob, &key, "group", "7112", service_fixture::TOKEN,
                SendFlavor::Burst, GuardPolicy::Reserved2, "sendBurst", &initial, "forward", send_chain())
        });
        assert_eq!(peer.count("send_group_forward_msg"), 0, "withdrawn forward was submitted");
        assert_eq!(peer.count("send_group_msg"), 0);
        match result {
            ForwardAttempt::Fallback { .. } => panic!("withdrawal authorized split text"),
            ForwardAttempt::Done(Ok((status, _))) => assert!(status >= 400),
            ForwardAttempt::Done(Err(_)) => {}
        }
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let rows = crate::send_outbox::read_records(&reopened).unwrap();
        assert_eq!(rows.iter().map(|row| row["k"].as_str().unwrap()).collect::<Vec<_>>(),
            ["intent", "attempt", "cancelled"]);
    }

    #[test]
    fn service_loss_transport_excludes_policy_publication_only_during_the_write() {
        use crate::onebot::{MemoryOneBot, MemoryReply, OneBot};
        let (_root, context, key) = service_fixture::group(7113, crate::config::Mode::Mimic);
        let peer = MemoryOneBot::new();
        let probe = context.clone();
        let observed = std::sync::Arc::new(Mutex::new(Vec::new()));
        let captured = observed.clone();
        peer.set_hook(move |action, _| {
            let response = match action {
                "send_group_msg" => MemoryReply::Unknown("no confirmation".into()),
                "get_group_msg_history" => MemoryReply::Ok(json!({"messages":[]})),
                _ => return None,
            };
            let blocked = match probe.try_authority_gate() {
                Ok(_) => false,
                Err(error) if error == "runtime file is already locked" => true,
                Err(_) => panic!("could not inspect transport authority"),
            };
            captured.lock().unwrap().push((action.to_owned(), blocked));
            Some(response)
        });
        let report = service_burst(&context, &key, &OneBot::in_memory(peer.clone()), &["unknown".into()]);
        assert_eq!(peer.count("send_group_msg"), 1);
        assert!(report.states[0].1.needs_verification());
        let states = observed.lock().unwrap();
        assert!(states.iter().any(|(action, _)| action == "get_group_msg_history"));
        assert!(states.iter().all(|(action, blocked)| *blocked == (action == "send_group_msg")),
            "submission must exclude a policy write and release it before history recovery");
        assert!(context.try_authority_gate().is_ok());
    }

    #[test]
    fn hf129_fix3_urgent_tool_evidence_is_scoped_to_one_turn() {
        let root = std::env::temp_dir().join(crate::turn_ledger::mint_id("rbridge-urgent-turn-"));
        for dir in ["config","data","resources","user/dsh"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        let cfg = json!({"allow":{"groups":[1]},"consoleToken":"synthetic-turn-evidence"});
        std::fs::write(root.join("config/config.json"),cfg.to_string()).unwrap();
        std::fs::write(root.join("data/mode.json"),r#"{"mode":"reserved2"}"#).unwrap();
        let key = "group:1";
        let conv = json!({"agentToken":"same-token","unread":[{"seq":1,"atSelf":true}]});
        std::fs::write(root.join("data/social-v2.json"),json!({"conversations":{key:conv}}).to_string()).unwrap();
        std::fs::write(root.join("dependencies.json"),r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let begin = || crate::turn_ledger::Recorder::begin(
            &context,
            key,
            "dsh",
            "atMention",
            &crate::send_outbox::token_epoch("same-token"),
            &[],
            None,
        )
        .unwrap();
        let one = begin();
        note_receipts(&context,key,&conv,conv["unread"].as_array().unwrap(),conv["unread"].as_array().unwrap());
        let query = |id: &str| wake_snapshot(&context,&cfg,&json!({"key":key,"token":"same-token","turnId":id,"readOnly":true}).to_string()).unwrap();
        assert_eq!(query(&one.id)["urgentDeliveredSeqs"],json!([1]));
        one.end("completed", "ok").unwrap();
        let two = begin();
        assert_eq!(query(&two.id)["urgentDeliveredSeqs"],json!([]),"prior tool evidence cannot cover a later turn");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The outbound sensitive-text filter must give the verdict of the frozen JS `SENSITIVE_RE` on every case of
    /// `tests/fixtures/sensitive-corpus.json`, the recorded sensitive-text regression corpus.
    #[test]
    fn sensitive_filter_matches_the_js_corpus() {
        let corpus: Value = serde_json::from_str(include_str!("../tests/fixtures/sensitive-corpus.json")).expect("corpus is JSON");
        let cases = corpus["cases"].as_array().expect("cases");
        assert!(cases.len() > 2000);
        let mut wrong: Vec<String> = Vec::new();
        for case in cases {
            let text = case["text"].as_str().expect("text");
            let expected = case["sensitive"].as_bool().expect("verdict");
            let got = crate::pipeline::outbound_violation(text, &[]).is_some();
            if got != expected {
                wrong.push(format!("{text:?}: js={expected} rust={got}"));
            }
        }
        assert!(wrong.is_empty(), "{} of {} cases differ, first: {:#?}", wrong.len(), cases.len(), &wrong[..wrong.len().min(12)]);
    }

    #[test]
    fn js_number_or_follows_number_or_fallback() {
        assert_eq!(js_number_or(None, 7.0), 7.0);
        assert_eq!(js_number_or(Some(&json!(null)), 7.0), 7.0);
        assert_eq!(js_number_or(Some(&json!("12")), 7.0), 12.0);
        assert_eq!(js_number_or(Some(&json!("x")), 7.0), 7.0);
        assert_eq!(js_number_or(Some(&json!(0)), 7.0), 7.0);
        assert_eq!(js_number_or(Some(&json!(true)), 7.0), 1.0);
        assert_eq!(js_number_or(Some(&json!([])), 7.0), 7.0);
    }

    #[test]
    fn keys_parse_like_the_js_regexp() {
        assert_eq!(parse_key("group:123"), Some(("group", "123", 123)));
        assert_eq!(parse_key("private:0123"), Some(("private", "0123", 123)));
        assert_eq!(parse_key("group:0"), None);
        assert_eq!(parse_key("group:-1"), None);
        assert_eq!(parse_key("friend:1"), None);
        assert_eq!(parse_key("group:"), None);
    }

    #[test]
    fn s4_m1_prepare_text_batch_and_direct_send_block_raw_secrets() {
        let console_secret = "synthetic-console-secret-xyz987";
        let onebot_secret = "synthetic-onebot-secret-abc654";
        let model_val = "fixture-model-val-321";
        let agent_secret = "synthetic-agent-secret-token-777";
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("rbridge-s4-m1-")),
            &json!({
                "consoleToken": console_secret,
                "allow": { "groups": [], "private": [7001] },
                "snowluma": { "httpUrl": "http://127.0.0.1:1", "accessToken": onebot_secret },
                "socialV2": { "tools": { "sendMessage": true, "sendPrivate": true } }
            }),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        std::fs::write(fixture.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        std::fs::write(
            fixture.0.join("data/social-v2.json"),
            json!({"conversations":{"private:7001":{"agentToken": agent_secret}}}).to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&fixture.0).unwrap();
        crate::settings::apply(
            &context,
            crate::settings::HARNESS_API_KEY.key,
            &json!(model_val),
            "test",
            "test",
        )
        .unwrap();
        let cfg = context.load_config().unwrap();

        for secret in [console_secret, onebot_secret, model_val, agent_secret] {
            let err = prepare_text_batch(
                &context,
                &cfg,
                vec![format!("raw {secret} here")],
                "send-message",
            )
            .expect_err("prepare_text_batch must block raw secret literal");
            assert_eq!(err.0, 403, "expected 403 for {secret}: {err:?}");

            let direct = direct_inner(
                &context,
                &cfg,
                "/api/send/private",
                &json!({"userId": "7001", "token": agent_secret, "message": format!("leak {secret}")}).to_string(),
            )
            .expect_err("direct_inner must block raw secret literal");
            assert_eq!(direct.0, 403, "expected 403 for direct_inner {secret}: {direct:?}");
        }
    }

    #[test]
    fn wave_d_intent_purpose_and_quote_scope_validation() {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("wave-d-ca-")),
            &json!({"consoleToken": "fixture-token"}),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        std::fs::write(fixture.0.join("data/mode.json"), r#"{"mode":"closed-agent"}"#).unwrap();
        let closed_ctx = RuntimeContext::from_root(&fixture.0).unwrap();
        assert_eq!(intent_purpose(&closed_ctx, GuardPolicy::Reserved2OrClosedAgent), Ok("closed-agent"));
        assert_eq!(
            intent_purpose(&closed_ctx, GuardPolicy::ApprovedGroup { turn: "t1", authorized: &|| true }),
            Ok("approved-group")
        );
        std::fs::write(fixture.0.join("data/mode.json"), r#"{"mode":"reserved2"}"#).unwrap();
        assert_eq!(intent_purpose(&closed_ctx, GuardPolicy::Reserved2OrClosedAgent), Ok("reply"));
        std::fs::write(fixture.0.join("data/mode.json"), "{broken-json").unwrap();
        assert!(intent_purpose(&closed_ctx, GuardPolicy::Reserved2OrClosedAgent).is_err());

        assert_eq!(parse_safe_onebot_id("8"), Some(8));
        assert_eq!(parse_safe_onebot_id("-1"), Some(-1));
        assert_eq!(parse_safe_onebot_id(&9_007_199_254_740_991_i64.to_string()), Some(9_007_199_254_740_991));
        for bad in ["08", " 8", "8 ", "+8", "-0", "8.0", "8e0", &i64::MIN.to_string(), &i64::MAX.to_string()] {
            assert_eq!(parse_safe_onebot_id(bad), None, "must reject {bad}");
        }

        assert!(validate_quote_scope(&json!({"group_id": 42, "groupId": 43}), "group", "42", "10", Some(9001), false).is_err());
        assert!(validate_quote_scope(&json!({"group_id": 42, "messageType": "private"}), "group", "42", "10", Some(9001), false).is_err());
        assert!(validate_quote_scope(&json!({"user_id": 42, "sender": {"userId": 43}}), "private", "42", "10", Some(9001), false).is_err());
        assert!(validate_quote_scope(&json!({"user_id": 9001, "target_id": 42}), "private", "42", "10", Some(9001), false).is_ok());
        assert!(validate_quote_scope(&json!({"user_id": 9001}), "private", "42", "10", Some(9001), false).is_err());
        assert!(validate_quote_scope(&json!({"messageId": "archive-A", "groupId": 42}), "group", "42", "archive-A", None, true).is_ok());
        assert!(validate_quote_scope(&json!({"messageId": "archive-B", "groupId": 42}), "group", "42", "archive-A", None, true).is_err());
        assert!(validate_quote_scope(&json!({"messageId": "archive-A", "groupId": 42}), "group", "42", "archive-A", None, false).is_err());

        // R6: resolve_quote_js rejects untrimmed refs and local seq pointing to non-canonical messageId.
        let root_ca = RuntimeContext::from_root(&fixture.0).unwrap();
        let ob = crate::onebot::OneBot::new("http://127.0.0.1:1", String::new());
        std::fs::write(
            fixture.0.join("data/social-v2.json"),
            json!({
                "conversations": {
                    "group:42": {
                        "agentToken": "tok-ca",
                        "recentMessages": [{"seq": 1, "messageId": "08", "text": "hi", "sender": "alice"}]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(resolve_quote_js(&root_ca, &ob, "group:42", "group", "42", " 1 ").is_none());
        assert!(resolve_quote_js(&root_ca, &ob, "group:42", "group", "42", "1").is_none());
    }
}
