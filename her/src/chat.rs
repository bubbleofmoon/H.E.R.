//! Chat mode (ticket 12): ordinary conversation in allowed groups and private chats, the public
//! slash commands, the automatic reply and its recorded sending.
//!
//! JS reference: `bridge.js` `handleIncoming` (chat branch), `segmentsToText`, `sendToQQ`,
//! `auditAndSend`, and `md-to-plain.js`. The decision functions here are pure; the hub at the end
//! owns the side effects (journal, role state, resets, per-conversation turn workers).

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

use crate::inbound::SharedJournal;
use crate::onebot::{OneBot, Target};
use crate::runtime::RuntimeContext;

pub const DEFAULT_ACK: &str = "🤔 收到，正在思考…";
/// QQ single-message limit used by `splitForQQ`.
pub const QQ_PART_LIMIT: usize = 4000;
const NAME_TTL: Duration = Duration::from_secs(10 * 60);
const REPLY_TTL: Duration = Duration::from_secs(10 * 60);
const REPLY_NEGATIVE_TTL: Duration = Duration::from_secs(5);

fn now_ms() -> i64 {
    crate::parity_clock::now_ms() as i64
}

// ───────────────────────── configuration helpers ─────────────────────────

/// JS `String(v).trim()` of a scalar; null/missing is the empty string.
fn scalar(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// `normalizeIdList`: non-arrays are empty, entries are trimmed and kept only when all digits.
fn id_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|v| scalar(Some(v)))
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                .collect()
        })
        .unwrap_or_default()
}

/// The two alias spellings of the allow/deny lists, in JS precedence (`private ?? privates`,
/// `groups ?? group`).
pub(crate) fn policy_list(cfg: &Value, root: &str, kind: &str) -> Vec<String> {
    let table = cfg.get(root);
    let pick = |first: &str, second: &str| -> Vec<String> {
        let v = table.and_then(|t| t.get(first)).filter(|v| !v.is_null()).or_else(|| table.and_then(|t| t.get(second)));
        id_list(v)
    };
    if kind == "group" {
        pick("groups", "group")
    } else {
        pick("private", "privates")
    }
}

/// JS `allowed(kind, id, cfg)`: deny list first, then the allow list, then `allowAllWhenEmpty`.
pub fn allowed(cfg: &Value, kind: &str, id: &str) -> bool {
    let id = id.trim();
    if policy_list(cfg, "deny", kind).iter().any(|v| v == id) {
        return false;
    }
    let allow = policy_list(cfg, "allow", kind);
    if !allow.is_empty() {
        return allow.iter().any(|v| v == id);
    }
    cfg.get("allowAllWhenEmpty").and_then(Value::as_bool) == Some(true)
}

/// `allowed` for a `group:<id>` / `private:<id>` key.
pub fn allowed_key(cfg: &Value, key: &str) -> bool {
    match key.split_once(':') {
        Some((kind @ ("group" | "private"), id)) if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) => allowed(cfg, kind, id),
        _ => false,
    }
}

#[cfg(test)]
pub fn owner_qq(cfg: &Value) -> String {
    crate::config::owner_id(cfg)
        .map(|id| id.as_str().to_string())
        .unwrap_or_default()
}

pub fn is_owner_key(cfg: &Value, key: &str) -> bool {
    crate::config::owner_id(cfg).is_some_and(|id| id.matches_conversation(key))
}

/// Admin ownership is independent of the ordinary service list. A running chat worker
/// must honor a narrower list before the supervisor replaces its launch arguments.
pub fn allowed_in_mode(cfg: &Value, mode: crate::config::Mode, key: &str) -> bool {
    use crate::config::Mode;
    match mode {
        Mode::ClosedAgent => is_owner_key(cfg, key),
        Mode::ChatOnly => crate::social_state::canonical_key(key)
            .is_some_and(|storage| allowed_key(cfg, &storage) && crate::social_state::service_covers(cfg, &storage)),
        Mode::Mimic => crate::social_state::mimic_admitted(cfg, key),
    }
}

/// A refusal is an ordinary reply, even when sent by an administrative command.
pub(crate) fn ordinary_reply_allowed(cfg: &Value, mode: crate::config::Mode, key: &str) -> bool {
    mode.is_companion() && allowed_in_mode(cfg, mode, key)
}

pub(crate) fn command_reply_guard(
    context: &RuntimeContext, key: &str, sender: &str, administrator: bool,
) -> Result<(), String> {
    let (stamp, latest) = crate::social_state::current_policy_now(context)?;
    if administrator {
        if !crate::config::owner_id(&latest)
            .is_some_and(|id| id.matches_conversation(key) && id.matches_sender(sender))
        {
            return Err("administrator changed".into());
        }
    } else if !ordinary_reply_allowed(&latest, stamp.mode, key) {
        return Err("conversation is not allowed".into());
    }
    Ok(())
}

/// Admitted numeric group IDs for `mode` when statically listed (`Some(ids)`), or `None` when
/// `chatonly` mode uses `allowAllWhenEmpty` with an empty allow list (requiring gateway discovery).
pub(crate) fn admitted_group_ids_or_all(cfg: &Value, mode: crate::config::Mode) -> Option<Vec<i64>> {
    match mode {
        crate::config::Mode::ClosedAgent => Some(Vec::new()),
        crate::config::Mode::Mimic => Some(
            crate::social_state::admitted_ids(cfg, "group")
                .into_iter()
                .filter_map(|id| id.parse::<i64>().ok())
                .collect(),
        ),
        crate::config::Mode::ChatOnly => {
            let allow = policy_list(cfg, "allow", "group");
            if !allow.is_empty() {
                Some(
                    allow
                        .into_iter()
                        .filter(|id| allowed_in_mode(cfg, mode, &format!("group:{id}")))
                        .filter_map(|id| id.parse::<i64>().ok())
                        .collect(),
                )
            } else if cfg.get("allowAllWhenEmpty").and_then(Value::as_bool) == Some(true) {
                None
            } else {
                Some(Vec::new())
            }
        }
    }
}

/// `cfg.ackMessage ?? default`; an empty string switches the acknowledgement off.
pub fn ack_message(cfg: &Value) -> Option<String> {
    let text = match cfg.get("ackMessage") {
        Some(Value::Null) | None => DEFAULT_ACK.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    };
    (!text.is_empty()).then_some(text)
}

/// `cfg.sendDelayMs ?? 300`.
pub fn send_delay_ms(cfg: &Value) -> u64 {
    crate::settings::send::SEND_DELAY.integer(cfg) as u64
}

/// The agent preset of chat sessions: `cfg.agentPreset`, default `qq-chat` (never the reserved2 one).
pub fn chat_preset(cfg: &Value) -> String {
    cfg.get("agentPreset").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("qq-chat").to_string()
}


/// The whole-message forms `/update` and `/update deps` are intercepted before mode dispatch,
/// including group/stranger refusals; other text starting with `/update` is ordinary slash text.
pub fn is_update_command(plain: &str) -> bool {
    let mut words = plain.split_whitespace();
    words.next().is_some_and(|command| command.eq_ignore_ascii_case("/update"))
        && match words.next() {
            None => true,
            Some(argument) => argument.eq_ignore_ascii_case("deps") && words.next().is_none(),
        }
}

fn approval_reply_guard(
    context: &RuntimeContext,
    admitted: &crate::social_state::ModeStamp,
    key: &str,
    uid_str: &str,
) -> Result<(), String> {
    if crate::social_state::mode_stamp(context).as_ref() != Ok(admitted) {
        return Err("模式已变化".to_string());
    }
    let latest = context.load_config_in_mode(Some(admitted.mode)).map_err(str::to_string)?;
    if crate::config::owner_id(&latest)
        .is_some_and(|owner| owner.matches_conversation(key) && owner.matches_sender(uid_str))
    {
        Ok(())
    } else {
        Err("administrator changed".into())
    }
}

pub(crate) fn send_owner_approval_reply(
    context: &RuntimeContext,
    cfg: &Value,
    admitted: &crate::social_state::ModeStamp,
    key: &str,
    uid_str: &str,
    reply: &str,
) {
    let Ok(ob) = onebot_of(context, cfg) else {
        return;
    };
    let guard = || approval_reply_guard(context, admitted, key, uid_str);
    let report = send_recorded(
        context,
        &ob,
        key,
        "chat",
        "group-reminder-approval",
        reply,
        0,
        &guard,
    );
    if let Some(err) = report.error {
        println!("[schedule] {key} 审批回复发送失败：{err}");
    }
}

pub fn handle_update_command(
    context: &RuntimeContext,
    key: &str,
    sender: &str,
    plain: &str,
) -> Result<(), String> {
    let cfg = context.load_config().map_err(str::to_string)?;
    let administrator = crate::config::owner_id(&cfg)
        .is_some_and(|id| id.matches_conversation(key) && id.matches_sender(sender));
    let ob = onebot_of(context, &cfg)?;
    let say = |text: &str| -> Result<(), String> {
        let guard = || command_reply_guard(context, key, sender, administrator);
        let report = send_recorded(context, &ob, key, "chat", "update-command", text, 0, &guard);
        if report.error.is_some() || report.parts == 0 || report.confirmed != report.parts {
            return Err("update reply was not confirmed; no update approved".into());
        }
        Ok(())
    };
    if !administrator {
        return say("更新命令仅限管理员私聊。");
    }
    let args: Vec<_> = plain.split_whitespace().map(str::to_ascii_lowercase).collect();
    if args == ["/update", "deps"] {
        let state = match crate::supervisor_dependencies::upgrades::status(context, &cfg) {
            Ok(state) => state,
            Err(_) => return say("依赖更新状态不可用，请在控制台检查。"),
        };
        let mut lines = vec!["依赖锁定版本：".to_string()];
        let mut proposed = None;
        for name in ["snowluma", "relay"] {
            let dependency = &state["dependencies"][name];
            let pin = dependency["current"].as_str().unwrap_or("未配置");
            if let Some(version) = dependency["available"].as_str() {
                lines.push(format!("{name}: {pin} → {version}"));
                if proposed.is_none() { proposed = Some((name, version.to_string())); }
            } else if let Some(reason) = dependency["sourceUnavailable"].as_str() {
                lines.push(format!("{name}: {pin}；{reason}"));
            } else if dependency["error"].is_string() {
                if let Some(latest) = dependency["latest"].as_str() {
                    lines.push(format!("{name}: {pin}；最新版本 {latest}，但安装信息不可用，请在控制台检查。"));
                } else {
                    lines.push(format!("{name}: {pin}；版本发现失败，请在控制台检查。"));
                }
            } else if let Some(latest) = dependency["latest"].as_str() {
                lines.push(format!("{name}: {pin}；最新版本 {latest}；暂无可批准更新。"));
            } else {
                lines.push(format!("{name}: {pin}；暂无可批准更新（或更新已关闭）。"));
            }
        }
        if let Some((name, version)) = &proposed {
            lines.push(format!("准备升级依赖 {name}：{} → {version}。其他依赖需分别批准。", state["dependencies"][name]["current"].as_str().unwrap_or("未知版本")));
        }
        // The command itself is explicit approval, as for /update. Never persist it until
        // this exact report has a confirmed QQ receipt and the owner is rechecked.
        say(&lines.join("\n"))?;
        let Some((name, version)) = proposed else { return Ok(()); };
        let _gate = crate::conversation_state::acquire(context).map_err(|(_, error)| error)?;
        let latest = context.load_config().map_err(str::to_string)?;
        if !crate::config::owner_id(&latest)
            .is_some_and(|id| id.matches_conversation(key) && id.matches_sender(sender))
        {
            return Err("administrator changed".into());
        }
        return crate::supervisor_dependencies::upgrades::approve(context, &latest, name, &version).map(|_| ());
    }
    if args != ["/update"] {
        return say("用法：/update 或 /update deps。");
    }
    let state = match crate::release::status(context, &cfg) {
        Ok(state) => state,
        Err(_) => return say("更新状态不可用，请在控制台检查。"),
    };
    let Some(tag) = state["available"]["tag"].as_str() else {
        return say(&no_update_reply(&state));
    };
    // A refused, timed-out or uncertain QQ reply cannot admit an update.
    say(&format!(
        "准备更新 HER：{} → {tag}。",
        state["current"].as_str().unwrap_or("未知版本")
    ))?;
    crate::release::approve_authorized_under_turn_guard(context, tag, || {
        let gate = crate::conversation_state::acquire(context).map_err(|(_, error)| error)?;
        let latest = context.load_config().map_err(str::to_string)?;
        if !crate::config::owner_id(&latest)
            .is_some_and(|id| id.matches_conversation(key) && id.matches_sender(sender))
        {
            return Err("administrator changed".into());
        }
        Ok((gate, latest))
    })
    .map(|_| ())
    .map_err(|error| match error {
        crate::release::ApproveError::Release(error)
        | crate::release::ApproveError::Authorize(error) => error,
    })
}

/// The /update reply reports discovery failures and recovered authority distinctly.
fn no_update_reply(state: &Value) -> String {
    let current = state["current"].as_str().unwrap_or("未知版本");
    match state["error"].as_str() {
        Some(crate::update::LOST_CURRENT) => format!(
            "HER 当前版本：{current}；暂无可用更新。当前版本的发布元数据无法验证，已使用可信的已安装版本检查更新。请在控制台检查。"
        ),
        Some(error) => format!("HER 当前版本：{current}；更新检查未通过：{error}。请在控制台检查。"),
        None => format!("HER 当前版本：{current}；暂无可用更新（或更新已关闭）。"),
    }
}

// ───────────────────────── mdToPlain ─────────────────────────

/// `md-to-plain.js` `mdToPlain`: the agent's Markdown flattened to text suited for QQ.
pub fn md_to_plain(md: &str) -> String {
    struct Res {
        fence: Regex,
        inline: Regex,
        image: Regex,
        link: Regex,
        bold3: Regex,
        bold2: Regex,
        italic: Regex,
        strike: Regex,
        under: Regex,
        heading: Regex,
        quote: Regex,
        bullet: Regex,
        numbered: Regex,
        table_lead: Regex,
        table_trail: Regex,
        blank_lines: Regex,
        sep_line: Regex,
    }
    static RES: OnceLock<Res> = OnceLock::new();
    let r = RES.get_or_init(|| Res {
        fence: Regex::new(r"(?s)```[a-zA-Z0-9_+-]*\n?(.*?)```").unwrap(),
        inline: Regex::new(r"`([^`\n]+)`").unwrap(),
        image: Regex::new(r"!\[([^\]\n]{0,500})\]\(([^)\s]{1,2000})\)").unwrap(),
        link: Regex::new(r"\[([^\]\n]{1,500})\]\(([^)\s]{1,2000})\)").unwrap(),
        bold3: Regex::new(r"\*\*\*([^*]+)\*\*\*").unwrap(),
        bold2: Regex::new(r"\*\*([^*]+)\*\*").unwrap(),
        // JS: \*(?!\s)([^*\n]*?[^\s*])\*  (no lookahead in this engine: first char is spelled out)
        italic: Regex::new(r"\*([^\s*](?:[^*\n]*?[^\s*])?)\*").unwrap(),
        strike: Regex::new(r"~~([^~]+)~~").unwrap(),
        under: Regex::new(r"__([^_]+)__").unwrap(),
        heading: Regex::new(r"(?m)^#{1,6}\s+").unwrap(),
        quote: Regex::new(r"(?m)^>\s?").unwrap(),
        bullet: Regex::new(r"(?m)^\s*[-*+]\s+").unwrap(),
        numbered: Regex::new(r"(?m)^\s*\d+\.\s+").unwrap(),
        table_lead: Regex::new(r"(?m)^\s*\|").unwrap(),
        table_trail: Regex::new(r"(?m)\|\s*$").unwrap(),
        blank_lines: Regex::new(r"\n{3,}").unwrap(),
        sep_line: Regex::new(r"^\s*\|?[\s:|-]+\|?\s*$").unwrap(),
    });
    let mut s = md.to_string();
    s = r.fence.replace_all(&s, |c: &regex::Captures| c[1].trim_end_matches('\n').to_string()).into_owned();
    s = r.inline.replace_all(&s, "$1").into_owned();
    s = r
        .image
        .replace_all(&s, |c: &regex::Captures| if c[1].is_empty() { c[2].to_string() } else { c[1].to_string() })
        .into_owned();
    s = r.link.replace_all(&s, "$1 ($2)").into_owned();
    s = r.bold3.replace_all(&s, "$1").into_owned();
    s = r.bold2.replace_all(&s, "$1").into_owned();
    s = r.italic.replace_all(&s, "$1").into_owned();
    s = r.strike.replace_all(&s, "$1").into_owned();
    s = r.under.replace_all(&s, "$1").into_owned();
    s = r.heading.replace_all(&s, "").into_owned();
    s = r.quote.replace_all(&s, "").into_owned();
    s = r.bullet.replace_all(&s, "• ").into_owned();
    s = r.numbered.replace_all(&s, |c: &regex::Captures| format!("{} ", c[0].trim())).into_owned();
    // Table separator rows (only `|`, `-`, `:` and spaces around a pipe) are dropped.
    s = s
        .split('\n')
        .filter(|line| {
            !r.sep_line.is_match(line)
                || !line.contains('|')
                || line.chars().filter(|c| !c.is_whitespace() && !matches!(c, ':' | '|' | '-')).count() > 0
        })
        .collect::<Vec<_>>()
        .join("\n");
    s = r.table_lead.replace_all(&s, "").into_owned();
    s = r.table_trail.replace_all(&s, "").into_owned();
    s = r.blank_lines.replace_all(&s, "\n\n").into_owned();
    crate::text_util::js_trim(&s).to_string()
}

// ───────────────────────── message segments → text ─────────────────────────

/// What `segmentsToText` needs from the gateway.
pub trait Resolver {
    /// Display name of the member `qq` in the current group.
    fn at_name(&mut self, qq: &str) -> Option<String>;
    /// Sender and text of a quoted message.
    fn reply(&mut self, message_id: &str) -> Option<ReplyInfo>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplyInfo {
    pub sender: String,
    pub text: String,
    pub user_id: Option<String>,
}

/// `segmentsToText`. `include_reply = false` drops quote segments (the message's own words).
pub fn segments_to_text(segments: &Value, res: &mut dyn Resolver, include_reply: bool) -> String {
    if let Value::String(s) = segments {
        return crate::text_util::js_trim(s).to_string();
    }
    let mut out = String::new();
    for seg in segments.as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let data = seg.get("data").cloned().unwrap_or(Value::Null);
        let field = |name: &str| data.get(name).filter(|v| !v.is_null());
        // JS `switch (seg?.type)` is strict, so a non-string type reaches `default`, which prints `[${type}]`.
        let kind = match seg.get("type") {
            Some(Value::String(kind)) => Some(kind.as_str()),
            _ => None,
        };
        let other_type = seg.get("type").filter(|v| !v.is_null());
        match kind {
            // `out.push(d.text ?? '')` and `join('')` stringify a non-string value like `String(value)`.
            Some("text") => out.push_str(&field("text").map(crate::aux_text::js_string).unwrap_or_default()),
            Some("at") => {
                if field("qq").and_then(Value::as_str) == Some("all") {
                    out.push_str("@全体成员");
                } else {
                    let qq = scalar_raw(field("qq"));
                    match res.at_name(&qq) {
                        Some(name) if !name.is_empty() => out.push_str(&format!("@{name}")),
                        _ => out.push_str(&format!("@{qq}")),
                    }
                }
            }
            Some("face") => out.push_str(&format!("[表情{}]", scalar_raw(field("id")))),
            Some("mface") => {
                let summary = scalar_raw(field("summary"));
                out.push_str(&if summary.is_empty() { "[表情]".to_string() } else { format!("[表情:{summary}]") });
            }
            Some("image") => out.push_str("[图片]"),
            Some("record") => out.push_str("[语音]"),
            Some("video") => out.push_str("[视频]"),
            Some("file") => out.push_str(&format!("[文件{}]", scalar_raw(field("name")))),
            Some("reply") => {
                if !include_reply {
                    continue;
                }
                let mut text = String::new();
                if let Some(info) = res.reply(&scalar_raw(field("id"))) {
                    if !info.sender.is_empty() || !info.text.is_empty() {
                        let parts: Vec<&str> = [info.sender.as_str(), info.text.as_str()].into_iter().filter(|p| !p.is_empty()).collect();
                        text = format!("[引用 {}]", parts.join("："));
                    }
                }
                out.push_str(&if text.is_empty() { "[引用消息]".to_string() } else { text });
            }
            Some("json") => out.push_str("[卡片消息]"),
            Some("markdown") => {
                let value = field("text").or_else(|| field("content"));
                out.push_str(&value.map(|v| scalar_raw(Some(v))).unwrap_or_else(|| "[Markdown]".to_string()));
            }
            Some("forward") => {
                let id = crate::forward_fmt::forward_id_from_data(&data);
                out.push_str(&if id.is_empty() { "[转发消息]".to_string() } else { format!("[转发消息 id={id}]") });
            }
            Some(other) => out.push_str(&format!("[{other}]")),
            None => match other_type {
                Some(value) => out.push_str(&format!("[{}]", crate::aux_text::js_string(value))),
                None => out.push_str("[未知]"),
            },
        }
    }
    crate::text_util::js_trim(&out).to_string()
}

/// JS template-literal stringification of a scalar (no trimming).
pub(crate) fn scalar_raw(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// Number of image/sticker/face segments (`extractMediaFromSegments(...).length`).
pub fn media_count(segments: &Value) -> usize {
    segments
        .as_array()
        .map(|segs| segs.iter().filter(|s| matches!(s.get("type").and_then(Value::as_str), Some("image" | "mface" | "face"))).count())
        .unwrap_or(0)
}

/// `mediaHintFor` outside reserved2.
pub fn media_hint(message_ref: &str, count: usize) -> String {
    if count == 0 || message_ref.is_empty() {
        return String::new();
    }
    format!("\n【图文提示】该条消息附带 {count} 个图片或表情（消息ID={message_ref}）。")
}

// ───────────────────────── decisions ─────────────────────────

pub struct Facts<'a> {
    /// The message's own words (no quote).
    pub plain: &'a str,
    pub is_owner: bool,
    pub quote_self: bool,
    pub role: Option<String>,
    /// `active` or `silent` (the role-mode file, not the bridge mode).
    pub role_mode: String,
    pub session: Option<String>,
    pub allowed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Ignore(&'static str),
    Say(String),
    SetRoleMode { mode: &'static str, say: &'static str },
    Reset,
    /// Hand the message to the model.
    Forward,
}

/// Everything `handleIncoming` decides before a message reaches the model.
#[cfg(test)]
pub fn decide(f: &Facts) -> Decision {
    decide_with_group_admin(f, false)
}

pub fn decide_with_group_admin(f: &Facts, allow_group_admin: bool) -> Decision {
    if f.plain.is_empty() && !f.quote_self {
        return Decision::Ignore("empty");
    }
    if f.role_mode == "silent" && !f.is_owner {
        return Decision::Ignore("silent-mode");
    }
    let admin_commands = f.is_owner || allow_group_admin;
    // Commands are the owner's (or allowed group admin's) recognized bridge slash forms.
    if admin_commands && f.plain.starts_with('/') {
        match f.plain.to_ascii_lowercase().as_str() {
            "/reset" | "/new" => return Decision::Reset,
            "/status" => {
                return Decision::Say(format!(
                    "会话 {}；白名单 {}；角色 {}；模式 {}",
                    f.session.as_deref().unwrap_or("未创建"),
                    if f.allowed { "通过" } else { "拦截" },
                    f.role.as_deref().unwrap_or("无"),
                    f.role_mode
                ))
            }
            "/silent" | "/quiet" => {
                return Decision::SetRoleMode { mode: "silent", say: "静默模式已启用：非管理员群友消息将忽略，仅回应管理员。" }
            }
            "/active" | "/speak" => return Decision::SetRoleMode { mode: "active", say: "静默模式已取消，恢复正常发言。" },
            other if other == "/role" || other.starts_with("/role ") => {
                return Decision::Say(crate::persona_command::ROLE_RETIRED.to_string());
            }
            _ => {}
        }
    }
    // Unrecognized member commands never reach the model, even when allow_group_admin is true.
    if !f.is_owner && f.plain.trim_start().starts_with('/') {
        return Decision::Ignore("member-slash");
    }
    Decision::Forward
}

/// A chat prompt keeps the incoming fields separate from its instructions and media references.
#[derive(Default, Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct Prompt {
    pub prefix: String,
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub(crate) inbound_receipt: Option<[u8;32]>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub material: String,
    sender: Option<String>,
    text: String,
    suffix: String,
    #[serde(default)]
    prefix_instruction_spans: Vec<(usize, usize)>,
}

impl Prompt {
    /// The owner tag belongs to the body following Material.
    pub(crate) fn before_material(&self) -> (&str, &[(usize, usize)]) {
        let before = self.prefix.strip_suffix("【管理员】").unwrap_or(&self.prefix);
        (before, &self.prefix_instruction_spans)
    }

    pub(crate) fn render(&self, view: &Value) -> String {
        let (prefix_head, _) = self.before_material();
        let owner_tag = &self.prefix[prefix_head.len()..];
        let mut joined = prefix_head.to_owned();
        joined.push_str(&self.material);
        if !self.material.is_empty() && !self.material.ends_with("\n\n") {
            joined.push_str("\n\n");
        }
        joined.push_str(owner_tag);
        if let Some(sender) = &self.sender {
            joined.push_str(sender);
            joined.push('：');
        }
        joined.push_str(&self.text);
        joined.push_str(&self.suffix);
        // A literal may cross the footer, sender, body or suffix. The prefix
        // instructions still have their original byte offsets in this copy.
        crate::model_view::strip_from_model_text_with_instructions(
            &joined,
            view,
            &self.prefix_instruction_spans,
        )
    }

    pub(crate) fn map_text(&mut self, map: impl Fn(&str) -> String) {
        self.prefix = crate::model_view::transform_preserving_spans(
            &self.prefix,
            &mut self.prefix_instruction_spans,
            &map,
        );
        self.material = map(&self.material);
        self.sender = self.sender.as_deref().map(&map);
        self.text = map(&self.text);
        self.suffix = map(&self.suffix);
    }

    pub(crate) fn prepend_prefix(&mut self, extra: &str) {
        if extra.is_empty() {
            return;
        }
        self.prefix.insert_str(0, extra);
        let shift = extra.len();
        for (start, end) in &mut self.prefix_instruction_spans {
            *start += shift;
            *end += shift;
        }
    }

    pub(crate) fn clear_prefix(&mut self) {
        self.prefix.clear();
        self.prefix_instruction_spans.clear();
    }

    /// These neighbors participate in policy matching but never become cues.
    pub(crate) fn input_affixes(&self) -> (&str, &str) {
        let (before, _) = self.before_material();
        (&self.prefix[before.len()..], &self.suffix)
    }

    pub(crate) fn group_sender(&self) -> Option<&str> {
        self.sender.as_deref()
    }

    pub(crate) fn raw_text(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        Self { text: text.to_owned(), ..Self::default() }
    }
}

#[cfg(test)]
pub(crate) fn build_prompt(role_hint: &str, is_owner: bool, group_sender: Option<&str>, text: &str, media_hint: &str) -> Prompt {
    build_prompt_with_spans(role_hint, Vec::new(), is_owner, group_sender, text, media_hint)
}

pub(crate) fn build_prompt_with_spans(
    role_hint: &str,
    prefix_instruction_spans: Vec<(usize, usize)>,
    is_owner: bool,
    group_sender: Option<&str>,
    text: &str,
    media_hint: &str,
) -> Prompt {
    let mut prefix = String::new();
    if !role_hint.is_empty() {
        prefix.push_str(role_hint);
        prefix.push_str("\n\n");
    }
    if is_owner {
        prefix.push_str("【管理员】");
    }
    Prompt {
        prefix,
        inbound_receipt:None,
        material: String::new(),
        sender: group_sender.map(str::to_owned),
        text: text.to_owned(),
        suffix: media_hint.to_owned(),
        prefix_instruction_spans,
    }
}

pub(crate) fn build_companion_role_hint_with_spans(
    base_hint: &str,
    boundary: &str,
    admit: Option<&str>,
    crisis: Option<&str>,
) -> (String, Vec<(usize, usize)>) {
    let mut hint = base_hint.to_string();
    let mut spans = Vec::new();
    let mut push_static = |block: &str| {
        if !hint.is_empty() {
            hint.push_str("\n\n");
        }
        let start = hint.len();
        hint.push_str(block);
        let end = hint.len();
        if crate::rules::is_static_instruction_text(&hint[start..end]) {
            spans.push((start, end));
        }
    };
    let boundary_trimmed = boundary.trim_end();
    if !boundary_trimmed.is_empty() {
        push_static(boundary_trimmed);
    }
    if let Some(admit) = admit {
        push_static(admit);
    }
    if let Some(crisis) = crisis {
        push_static(crisis);
    }
    (hint, spans)
}

/// What to do with a finished turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    /// Nothing is sent (reason for the local log).
    Silent(&'static str),
    /// The engine stopped the turn.
    Stopped,
    Send(String),
    /// The reply is held back by the outbound sentinel; the reason stays local.
    Blocked(String),
}

/// The ordered checks of the JS turn-end branch: empty text, silent marker, tool already sent,
/// sentinel audit.
#[cfg(test)]
pub fn reply_plan(end_kind: &str, text: &str, send_tool_ok: bool, secrets: &[String]) -> Reply {
    reply_plan_with_audit(end_kind, text, send_tool_ok, secrets, true)
}

pub fn reply_plan_with_audit(end_kind: &str, text: &str, send_tool_ok: bool, secrets: &[String], audit: bool) -> Reply {
    match end_kind {
        "completed" if !text.trim().is_empty() => {
            let plain = md_to_plain(text);
            if plain.trim().is_empty() {
                return Reply::Silent("empty-after-markdown");
            }
            if crate::pipeline::is_silent_marker(&plain) {
                return Reply::Silent("silent-marker");
            }
            if send_tool_ok {
                return Reply::Silent("tool-already-sent");
            }
            if audit {
                if let Some(why) = crate::pipeline::outbound_violation(&plain, secrets)
                    .or_else(|| crate::pipeline::outbound_violation(&crate::outbound_message::normalize(&plain), secrets)) {
                    return Reply::Blocked(why);
                }
            }
            Reply::Send(plain)
        }
        "aborted" => Reply::Stopped,
        _ => Reply::Silent("no-text"),
    }
}

/// `renameSessionForUi` title.
#[cfg(test)]
pub fn session_title(key: &str, group_name: &str) -> String {
    match key.split_once(':') {
        Some(("group", id)) if !group_name.is_empty() => {
            let _ = id;
            format!("QQ 群 · {group_name}")
        }
        Some(("group", id)) => format!("QQ 群 · {id}"),
        Some((_, id)) => format!("QQ 私聊 · {id}"),
        None => key.to_string(),
    }
}

// ───────────────────────── recorded sending ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardFailure {
    Refused,
    Revoked,
}

#[derive(Debug, Default)]
pub struct SendReport {
    pub parts: usize,
    pub confirmed: usize,
    pub error: Option<String>,
    /// At least one part may have reached QQ without confirmation.
    pub delivery_unknown: bool,
    /// Recovery lacks durable proof of at least one outcome.
    pub unknown: bool,
    /// The first failure was a local guard refusal, before the wire call.
    pub guard_failure: Option<GuardFailure>,
}

impl SendReport {
    fn record_cancellation(&mut self, recorded: &crate::recorded_send::Recorded<'_>, idx: usize, why: &str) {
        self.error.get_or_insert_with(|| why.to_owned());
        if let Err(error) = recorded.cancelled(idx, Some(why)) {
            self.unknown = true;
            self.error = Some(format!("{why}；取消结果未能持久记录：{error}"));
        }
    }
}

fn target_of(key: &str) -> Option<Target> {
    match key.split_once(':')? {
        ("group", id) => id.parse().ok().map(Target::Group),
        ("private", id) => id.parse().ok().map(Target::Private),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendCheck {
    BeforeAttempt,
    Dispatch,
}

/// `sendToQQ`: split to the QQ limit, send part by part with the configured delay, check the
/// guard right before every part, and record every part through the recorded send. Chat sends
/// wait for the process-wide send chain like tool sends, but off the runtime worker
/// (`recorded_send::off_worker`, issue #82); a part whose outcome is unknown is checked against
/// gateway history and is never sent again.
pub fn send_recorded(
    context: &RuntimeContext,
    ob: &OneBot,
    key: &str,
    epoch: &str,
    purpose: &str,
    text: &str,
    delay_ms: u64,
    guard: &dyn Fn() -> Result<(), String>,
) -> SendReport {
    send_recorded_with_chain(context, ob, key, epoch, purpose, text, delay_ms, &|_| guard(), || {
        Ok(crate::recorded_send::send_chain())
    })
}

/// Enter the send chain with any additional locks the caller needs through delivery.
pub(crate) fn send_recorded_with_chain<Locks>(
    context: &RuntimeContext,
    ob: &OneBot,
    key: &str,
    epoch: &str,
    purpose: &str,
    text: &str,
    delay_ms: u64,
    guard: &dyn Fn(SendCheck) -> Result<(), String>,
    acquire_chain: impl FnOnce() -> Result<Locks, String>,
) -> SendReport {
    crate::recorded_send::off_worker(|| {
        send_recorded_inline(context, ob, key, epoch, purpose, text, delay_ms, guard, acquire_chain)
    })
}

fn send_recorded_inline<Locks>(
    context: &RuntimeContext,
    ob: &OneBot,
    key: &str,
    epoch: &str,
    purpose: &str,
    text: &str,
    delay_ms: u64,
    guard: &dyn Fn(SendCheck) -> Result<(), String>,
    acquire_chain: impl FnOnce() -> Result<Locks, String>,
) -> SendReport {
    use crate::recorded_send::{BeginError, History, Proof, Recorded, BATCH_BUSY};
    use crate::send_outbox::ItemState;
    let mut report = SendReport::default();
    let (Some(target), Some((kind, id_s))) = (target_of(key), key.split_once(':')) else {
        report.error = Some(format!("无效会话 {key}"));
        return report;
    };
    let literal = purpose == crate::send_outbox::PERSONA_FAILURE_SEND;
    let canonical = (!literal).then(|| crate::outbound_message::normalize(text));
    if !literal && canonical.as_deref().is_some_and(str::is_empty) {
        return report;
    }
    // Owner rule (issue #70): a chat send may wait briefly behind another send in exchange for
    // one runner per batch and no blind duplicate.
    let _locks = match acquire_chain() {
        Ok(locks) => locks,
        Err(error) => {
            report.error = Some(error);
            return report;
        }
    };
    let submit = |recorded: &Recorded<'_>, idx: usize, report: &mut SendReport, action: &str, payload: &Value| {
        let mut check = |stage| guard(stage).map_err(|why| {
            if report.error.is_none() {
                report.guard_failure = Some(GuardFailure::Refused);
            }
            format!("发送已取消：{why}")
        });
        check(SendCheck::BeforeAttempt)?;
        if let Some(mute) = crate::group_mute::active(context, key) {
            let cfg = context.load_config().unwrap_or_default();
            return Err(mute.refusal_text(crate::parity_clock::now_ms(), &cfg));
        }
        let at = recorded.attempt(idx, None)
            .map_err(|error| format!("发送意图未能持久记录，未发送：{error}"))?;
        // The caller's guard owns the distinction between a chat reply and a
        // separately authorized owner action. Recheck it after the durable attempt.
        let pending = crate::recorded_send::guarded_submission(
            context,
            || check(SendCheck::Dispatch).map_err(|why| (409, why)),
            || ob.transmit_payload(action, payload),
        ).map_err(|(_, why)| why)?;
        Ok((at, pending))
    };
    let fresh_cfg = (!literal && purpose == "reply")
        .then(|| context.load_config().ok())
        .flatten();
    let try_forward = !literal
        && purpose == "reply"
        && fresh_cfg.as_ref().is_some_and(|cfg| {
            crate::forward_fmt::should_forward_long_reply(
                context,
                cfg,
                key,
                canonical.as_deref().unwrap_or(""),
            )
        });
    if try_forward {
        let fresh_cfg = fresh_cfg.unwrap_or_default();
        let secrets = crate::pipeline::outbound_secrets(context, &fresh_cfg);
        let max_node = crate::forward_fmt::max_node_chars(&fresh_cfg);
        let (canonical_full, node_parts) =
            match crate::forward_fmt::prepare_forward_parts(&fresh_cfg, &secrets, text, max_node) {
                Ok(prepared) => prepared,
                Err(why) => {
                    report.error = Some(format!("内容触及敏感词限制，已拦截该次发送：{why}"));
                    return report;
                }
            };
        let (self_id, nickname) = match crate::forward_fmt::resolve_forward_author(context, ob, key) {
            Ok(author) => author,
            Err(why) => {
                report.error = Some(why);
                return report;
            }
        };
        let nodes = crate::forward_fmt::build_forward_nodes(&node_parts, &self_id, &nickname);
        let digest = crate::forward_fmt::forward_node_digest(&node_parts);
        let fields = json!({
            "kind": "forward",
            "key": key,
            "epoch": epoch,
            "purpose": purpose,
            "messages": [canonical_full],
            "delays": [],
            "replyTo": Value::Null,
            "atUser": Value::Null,
            "forwardDigest": digest,
            "nodeCount": nodes.len()
        });
        let recorded = match Recorded::begin(context, now_ms, now_ms(), fields) {
            Ok(recorded) => recorded,
            Err(BeginError::Busy) => {
                report.error = Some(BATCH_BUSY.to_string());
                return report;
            }
            Err(BeginError::Intent(error)) => {
                report.error = Some(format!("发送意图未能持久记录，未发送：{error}"));
                return report;
            }
            Err(BeginError::Muted(text)) => {
                report.error = Some(text);
                return report;
            }
        };
        report.parts = 1;
        let payload = OneBot::forward_payload(&target, &nodes);
        let (attempt_ms, pending) = match submit(&recorded, 0, &mut report, target.forward_action(), &payload) {
            Ok(submission) => submission,
            Err(why) => {
                report.record_cancellation(&recorded, 0, &why);
                return report;
            }
        };
        let history = History { ob, kind, id_s };
        let (outcome, format_rejection) = crate::onebot::PendingResponse::forward_outcome(pending);
        let settled = recorded.settle(
            0,
            attempt_ms,
            outcome,
            &history,
            Proof::Forward {
                digest: &digest,
                forward_ids: &[],
            },
            &[],
        );
        report.delivery_unknown = settled.state.needs_verification();
        report.unknown = report.delivery_unknown || settled.record_error.is_some();
        match settled.state {
            ItemState::Confirmed { .. } => {
                report.confirmed = 1;
                if let Some(error) = settled.record_error {
                    report.error = Some(format!("发送已确认，但确认结果未能持久记录：{error}"));
                }
                return report;
            }
            ItemState::NotCommitted => {
                if !format_rejection
                    || crate::group_mute::active(context, key).is_some()
                    || settled.record_error.is_some()
                {
                    report.error = settled.error.or(settled.record_error);
                    return report;
                }
                // Definite non-mute format rejection: release the forward batch claim and fall
                // back to split-text send through normal durable outbox accounting.
                drop(recorded);
                report = SendReport::default();
            }
            _ => {
                report.error = settled.error.or(settled.record_error);
                return report;
            }
        }
    }

    let parts = if literal {
        vec![text.to_owned()]
    } else {
        let canonical = canonical.unwrap_or_else(|| crate::outbound_message::normalize(text));
        // The wire renderer trims bubble boundaries. Persist those exact parts.
        crate::onebot::split_message(&canonical, QQ_PART_LIMIT)
            .into_iter()
            .map(|part| part.trim().to_owned())
            .filter(|part| !part.is_empty())
            .collect()
    };
    report.parts = parts.len();
    if parts.is_empty() {
        return report;
    }
    if literal {
        if let Err(why) = guard(SendCheck::BeforeAttempt) {
            report.error = Some(why);
            return report;
        }
    }
    let delays: Vec<i64> = vec![delay_ms as i64; parts.len().saturating_sub(1)];
    let mut fields = json!({
        "key": key, "epoch": epoch, "purpose": purpose, "messages": parts,
        "delays": delays, "replyTo": Value::Null, "atUser": Value::Null
    });
    if literal {
        fields["messages"] = json!([crate::onebot::escape_cq(text)]);
    }
    let recorded = match Recorded::begin(context, now_ms, now_ms(), fields) {
        Ok(recorded) => recorded,
        Err(BeginError::Busy) => {
            report.error = Some(BATCH_BUSY.to_string());
            return report;
        }
        Err(BeginError::Intent(error)) => {
            report.error = Some(format!("发送意图未能持久记录，未发送：{error}"));
            return report;
        }
        Err(BeginError::Muted(text)) => {
            report.error = Some(text);
            return report;
        }
    };
    let history = History { ob, kind, id_s };
    let mut confirmed_ids: Vec<i64> = Vec::new();
    let mut stop: Option<String> = None;
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 && delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        if let Some(why) = &stop {
            report.record_cancellation(&recorded, idx, why);
            continue;
        }
        let (payload, proof) = if literal {
            (OneBot::literal_payload(&target, part), Proof::LiteralText(part))
        } else {
            (OneBot::segment_payload(&target, part, None, None), Proof::Text(part))
        };
        let (attempt_ms, pending) = match submit(&recorded, idx, &mut report, target.action(), &payload) {
            Ok(submission) => submission,
            Err(why) => {
                report.record_cancellation(&recorded, idx, &why);
                stop = Some(why);
                continue;
            }
        };
        let outcome = pending.and_then(crate::onebot::PendingResponse::outcome);
        let settled = recorded.settle(idx, attempt_ms, outcome, &history, proof, &confirmed_ids);
        report.delivery_unknown |= settled.state.needs_verification();
        report.unknown |= report.delivery_unknown || settled.record_error.is_some();
        if let ItemState::Confirmed { message_id, .. } = settled.state {
            report.confirmed += 1;
            confirmed_ids.extend(message_id);
            if let Some(error) = settled.record_error {
                // Preserve the known delivery count, surface its missing durable proof, and
                // stop later parts. Recovery retains the attempted item as uncertain.
                let why = format!("发送已确认，但确认结果未能持久记录：{error}");
                report.error = Some(why.clone());
                stop = Some(why);
            }
        } else if let Some(error) = settled.error {
            if report.unknown && matches!(purpose, "owner-interaction" | "owner-interaction-timeout") {
                stop = Some(error.clone());
            }
            report.error.get_or_insert(error);
        }
    }
    report
}

// ───────────────────────── gateway lookups ─────────────────────────

/// Group member names and quoted messages through the OneBot HTTP API, cached like the old bridge.
pub struct Lookups {
    context: Option<RuntimeContext>,
    ob: OneBot,
    names: HashMap<String, (String, Instant)>,
    replies: HashMap<String, (Option<ReplyInfo>, Instant)>,
}

fn data_of(response: Option<Value>) -> Option<Value> {
    let v = response?;
    if v.get("status").and_then(Value::as_str) != Some("ok") || v.get("retcode").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    v.get("data").cloned()
}

impl Lookups {
    pub fn new(context: &RuntimeContext, ob: OneBot) -> Self {
        Self {
            context: Some(context.clone()),
            ..Self::names_only(ob)
        }
    }

    pub fn names_only(ob: OneBot) -> Self {
        Self {
            context: None,
            ob,
            names: HashMap::new(),
            replies: HashMap::new(),
        }
    }

    fn display(info: &Value) -> Option<String> {
        ["card", "nickname"]
            .iter()
            .filter_map(|k| info.get(k).and_then(Value::as_str))
            .find(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn member_name(&mut self, group: &str, user: &str) -> Option<String> {
        let key = format!("{group}:{user}");
        if let Some((name, at)) = self.names.get(&key) {
            if at.elapsed() < NAME_TTL {
                return Some(name.clone());
            }
        }
        let (Ok(g), Ok(u)) = (group.parse::<i64>(), user.parse::<i64>()) else { return None };
        if let Some(name) = data_of(self.ob.request("get_group_member_info", json!({"group_id": g, "user_id": u, "no_cache": false})))
            .and_then(|info| Self::display(&info))
        {
            self.names.insert(key, (name.clone(), Instant::now()));
            return Some(name);
        }
        // Gateways without get_group_member_info: one full member list fills the cache.
        let list = data_of(self.ob.request("get_group_member_list", json!({"group_id": g})))?;
        let now = Instant::now();
        for member in list.as_array().map(Vec::as_slice).unwrap_or(&[]) {
            if let (Some(name), id) = (Self::display(member), scalar_raw(member.get("user_id"))) {
                self.names.insert(format!("{group}:{id}"), (name, now));
            }
        }
        self.names.get(&key).map(|(n, _)| n.clone())
    }

    /// `resolveReplyInfo`: only messages that belong to this conversation are readable.
    pub fn reply_info(&mut self, kind: &str, conv: &str, message_id: &str, self_id: i64) -> Option<ReplyInfo> {
        crate::console::agent::parse_safe_onebot_id(message_id)?;
        let context=self.context.clone()?;
        let key=format!("{kind}:{conv}");
        let available=||crate::harness::store::verbatim::read::available(&context,&key,Some(message_id),None);
        let cache_key = format!("{key}:{self_id}:{message_id}");
        if !available().ok()? {
            self.replies.remove(&cache_key);
            return None;
        }
        if let Some((info, at)) = self.replies.get(&cache_key) {
            let ttl = if info.is_some() { REPLY_TTL } else { REPLY_NEGATIVE_TTL };
            if at.elapsed() < ttl {
                return info.clone();
            }
        }
        let info = self.fetch_reply(kind, conv, message_id, self_id);
        if !available().ok()? {return None}
        self.replies.insert(cache_key, (info.clone(), Instant::now()));
        if self.replies.len() > 1000 {
            self.replies.retain(|_, (info, at)| at.elapsed() < if info.is_some() { REPLY_TTL } else { REPLY_NEGATIVE_TTL });
        }
        info
    }

    fn fetch_reply(&mut self, kind: &str, conv: &str, message_id: &str, self_id: i64) -> Option<ReplyInfo> {
        // JS Number.isSafeInteger with strict canonical decimal spelling.
        let numeric = crate::console::agent::parse_safe_onebot_id(message_id)?;
        let raw = data_of(self.ob.request("get_msg", json!({"message_id": numeric})))?;
        if !raw.is_object() {
            return None;
        }
        crate::console::agent::validate_quote_scope(&raw, kind, conv, message_id, Some(self_id), false).ok()?;
        let sender_obj = raw.get("sender").cloned().unwrap_or(Value::Null);
        let sender = Self::display(&sender_obj)
            .unwrap_or_else(|| {
                let id = scalar_raw(sender_obj.get("user_id").or_else(|| raw.get("user_id")));
                if id.is_empty() { "未知".to_string() } else { id }
            });
        let text = {
            let mut res = GroupResolver { lookups: self, group: if kind == "group" { Some(conv.to_string()) } else { None }, kind: kind.to_string(), conv: conv.to_string(), self_id };
            segments_to_text(raw.get("message").unwrap_or(&Value::Null), &mut res, false)
        };
        let user_id = sender_obj.get("user_id").or_else(|| raw.get("user_id")).filter(|v| !v.is_null()).map(|v| scalar_raw(Some(v)));
        // Mask the complete field. Clipping first could retain a credential prefix.
        let credentials =
            crate::harness::store::verbatim::Credentials::load(self.context.as_ref()?).ok()?;
        Some(ReplyInfo {
            sender: credentials.mask(&sender),
            text: crate::text_util::utf16_take(&credentials.mask(&text), 200),
            user_id,
        })
    }
}

/// Resolver bound to one conversation.
pub struct GroupResolver<'a> {
    pub lookups: &'a mut Lookups,
    pub group: Option<String>,
    pub kind: String,
    pub conv: String,
    pub self_id: i64,
}

impl Resolver for GroupResolver<'_> {
    fn at_name(&mut self, qq: &str) -> Option<String> {
        let group = self.group.clone()?;
        self.lookups.member_name(&group, qq)
    }
    fn reply(&mut self, message_id: &str) -> Option<ReplyInfo> {
        self.lookups.reply_info(&self.kind.clone(), &self.conv.clone(), message_id, self.self_id)
    }
}

// ───────────────────────── hub ─────────────────────────

/// One inbound chat message in the shape the hub needs.
pub struct Inbound {
    /// The selection that routed this message, before any asynchronous preparation.
    pub mode_stamp: crate::social_state::ModeStamp,
    pub kind: &'static str,
    pub id: i64,
    pub user_id: i64,
    pub self_id: i64,
    pub card: String,
    pub nickname: String,
    pub message_id: Option<String>,
    pub message: Value,
}

#[derive(Debug)]
pub enum Outcome {
    /// The durable receipt stays open for recovery. Nothing has been dispatched.
    Pending(String),
    /// Nothing more to do for the event (it is settled in the journal).
    Done,
    /// The message went to the conversation's turn worker; `plain` feeds the slang window.
    Dispatched { plain: String, sender: String },
}

// One bridge owns its conversation workers across gateway reconnects. A queued
// job retains the original turn control until settlement or explicit eviction.
// Leaf lock. Release it before journal I/O, sends, or dropping a job,
// since Pending::drop reacquires it to remove the owned events.
#[derive(Clone, Default)]
pub(crate) struct Workers(std::sync::Arc<std::sync::Mutex<Queues>>);

#[derive(Default)]
struct Queues {
    senders: HashMap<String, tokio::sync::mpsc::UnboundedSender<Job>>,
    pending: HashMap<String, String>,
}

struct Pending {
    queues: std::sync::Weak<std::sync::Mutex<Queues>>,
    events: Vec<String>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(queues) = self.queues.upgrade() {
            let mut state = queues.lock().unwrap_or_else(|p| p.into_inner());
            for key in &self.events {
                state.pending.remove(key);
            }
        }
    }
}

impl Workers {
    pub(crate) async fn replayable(
        &self, journal: &SharedJournal,
    ) -> Result<Vec<(i64, crate::inbound::AdmittedReplayable)>, String> {
        // Snapshot before reading SQLite. A finishing job cannot be handed to
        // the new connection between the durable read and this exclusion.
        let owned = {
            let mut queues = self.0.lock().unwrap_or_else(|p| p.into_inner());
            let Queues { senders, pending } = &mut *queues;
            let active: std::collections::HashSet<_> = pending.values().collect();
            senders.retain(|key, sender| active.contains(key) && !sender.is_closed());
            pending.keys().cloned().collect::<std::collections::HashSet<_>>()
        };
        let mut saved = journal.admitted_replayable_with_seq().await?;
        saved.retain(|(_, row)| !owned.contains(&row.item.event_key));
        Ok(saved)
    }
}

struct Job {
    prompt: Prompt,
    media: Vec<Value>,
    ack: Option<String>,
    inbound: Vec<String>,
    /// The owner sent the message that started this job.
    owner: bool,
    /// Resets of the conversation seen at dispatch; a later reset discards this queued job.
    resets: Option<usize>,
    /// `mode.json` as seen at dispatch: a mode transition (even away and back) discards the job.
    mode_stamp: crate::social_state::ModeStamp,
    admission: Option<crate::social_state::Admission>,
    admission_retries: u8,
    control: Option<crate::turn_engine::TurnControl>,
    pending: Option<Pending>,
}

impl Job {
    async fn settle(mut self, journal: &SharedJournal) -> Result<(), String> {
        // Processing events cannot replay. Release ownership before recovery
        // sees the commit and emits its one notification for a returned hold.
        drop(self.pending.take());
        journal.mark_handled(self.inbound, now_ms()).await
    }
}

pub struct Hub {
    context: RuntimeContext,
    journal: SharedJournal,
    ob: OneBot,
    lookups: Lookups,
    voice_stt: crate::voice_stt::VoiceTranscriber,
    workers: Workers,
    interactions: Option<std::sync::Arc<crate::closed_agent::Hub>>,
}

pub(crate) fn onebot_of(context: &RuntimeContext, cfg: &Value) -> Result<OneBot, String> {
    let url = context.dependency_url("onebot").ok_or_else(|| "runtime OneBot dependency is unavailable".to_string())?;
    let token = crate::onebot::access_token_from_config(cfg);
    OneBot::try_new_url(url, token)
}

impl Hub {
    pub fn new(context: &RuntimeContext, journal: SharedJournal, cfg: &Value, interactions: Option<std::sync::Arc<crate::closed_agent::Hub>>) -> Result<Self, String> {
        Ok(Self {
            context: context.clone(),
            journal: journal.clone(),
            ob: onebot_of(context, cfg)?,
            lookups: Lookups::new(context, onebot_of(context, cfg)?),
            voice_stt: crate::voice_stt::VoiceTranscriber::new(context.clone(), journal),
            workers: Workers::default(),
            interactions,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_voice_transcriber(&mut self, voice_stt: crate::voice_stt::VoiceTranscriber) {
        self.voice_stt = voice_stt;
    }

    #[cfg(test)]
    pub(crate) fn set_memory_gateway(&mut self, ob: OneBot) {
        self.lookups.ob = ob.clone();
        self.ob = ob;
    }

    fn say(&self, cfg: &Value, key: &str, stamp: &crate::social_state::ModeStamp, text: &str) {
        let context = self.context.clone();
        let guard_key = key.to_string();
        let guard = move || -> Result<(), String> {
            if crate::social_state::mode_stamp(&context).as_ref() != Ok(stamp) {
                return Err("模式已变化".to_string());
            }
            let guard_cfg = context.load_config_in_mode(Some(stamp.mode)).map_err(str::to_string)?;
            if !allowed_in_mode(&guard_cfg, stamp.mode, &guard_key) {
                return Err("会话或白名单已变化".to_string());
            }
            Ok(())
        };
        let report = send_recorded(&self.context, &self.ob, key, "chat", "command", text, send_delay_ms(cfg), &guard);
        if let Some(error) = report.error {
            println!("[chat] {key} 回复发送失败：{error}");
        }
    }

    async fn settle(&self, inbound_key: &str) -> Result<(), String> {
        self.journal.mark_handled(vec![inbound_key.to_string()], now_ms()).await
    }

    #[cfg(test)]
    async fn handle(
        &mut self,
        cfg: &Value,
        inb: &Inbound,
        inbound_key: &str,
    ) -> Result<Outcome, String> {
        self.handle_received(cfg, inb, inbound_key, now_ms()).await
    }

    /// Handle one allowed, non-self, journaled chat message.
    #[cfg(test)]
    pub async fn handle_received(
        &mut self,
        cfg: &Value,
        inb: &Inbound,
        inbound_key: &str,
        at_ms: i64,
    ) -> Result<Outcome, String> {
        self.handle_received_admitted(cfg, inb, inbound_key, at_ms, None, crate::media::visual::Intake::Legacy)
            .await
    }

    pub(crate) async fn handle_received_admitted(
        &mut self,
        cfg: &Value,
        inb: &Inbound,
        inbound_key: &str,
        at_ms: i64,
        admission: Option<crate::social_state::Admission>,
        visual: crate::media::visual::Intake,
    ) -> Result<Outcome, String> {
        let key = format!("{}:{}", inb.kind, inb.id);
        let conv = inb.id.to_string();
        let group = (inb.kind == "group").then(|| conv.clone());
        let sender_str = inb.user_id.to_string();
        let sender = if !inb.card.is_empty() {
            inb.card.clone()
        } else if !inb.nickname.is_empty() {
            inb.nickname.clone()
        } else {
            sender_str.clone()
        };
        let admission_ref = admission.as_ref();
        let record = |text: &str, initialize: bool| {
            crate::social_state::record_chat_incoming_admitted(
                &self.context,
                initialize.then_some(cfg),
                &inb.mode_stamp,
                admission_ref,
                &key,
                crate::harness::store::verbatim::Entry {
                    identity: &format!("in:{inbound_key}"),
                    message_id: inb.message_id.as_deref(),
                    sender_id: Some(&sender_str),
                    sender: &sender,
                    text,
                    at_ms,
                    direction: "inbound",
                },
            )
        };
        // Muted groups are still history. Do not contact quote or speech services.
        if group.is_some() && crate::group_mute::active(&self.context, &key).is_some() {
            if inb.mode_stamp.mode == crate::config::Mode::ChatOnly {
                let text = segments_to_text(
                    &inb.message,
                    &mut crate::inbound_text::NoLookups,
                    true,
                );
                if let Err(error) = record(&text, false) {
                    return Ok(Outcome::Pending(error.to_string()));
                }
            }
            self.settle(inbound_key).await?;
            return Ok(Outcome::Done);
        }
        let mut res = GroupResolver { lookups: &mut self.lookups, group: group.clone(), kind: inb.kind.to_string(), conv: conv.clone(), self_id: inb.self_id };
        let mut text = segments_to_text(&inb.message, &mut res, true);
        let mut plain = segments_to_text(&inb.message, &mut res, false);
        // The activity log keeps `[语音]` and never logs member transcripts or audio.
        let activity_text = text.clone();
        if let Some(record) = self.voice_stt.for_message_detailed(cfg, &key, inbound_key, &inb.message).await {
            let _ = self
                .journal
                .set_voice_transcript_record(
                    inbound_key.to_string(),
                    record.text.clone(),
                    record.cues.emotion.clone(),
                    record.cues.events.clone(),
                )
                .await;
            let label = crate::voice_stt::format_transcript(cfg, &record);
            text = crate::voice_stt::apply(&text, &label);
            plain = crate::voice_stt::apply(&plain, &label);
        }
        // A quote of the bot's own message addresses the bot even without words of its own.
        let mut quote_self = false;
        for seg in inb.message.as_array().map(Vec::as_slice).unwrap_or(&[]) {
            if seg.get("type").and_then(Value::as_str) == Some("reply") {
                if let Some(id) = seg.pointer("/data/id").filter(|v| !v.is_null()) {
                    if let Some(info) = res.lookups.reply_info(inb.kind, &conv, &scalar_raw(Some(id)), inb.self_id) {
                        if info.user_id.as_deref() == Some(inb.self_id.to_string().as_str()) {
                            quote_self = true;
                            break;
                        }
                    }
                }
            }
        }
        if let Some(ref adm) = admission {
            match crate::social_state::validate_admission_now(&self.context, &key, Some(adm), at_ms)
            {
                crate::social_state::AdmissionVerdict::Valid
                | crate::social_state::AdmissionVerdict::LegacyAllowed => {}
                crate::social_state::AdmissionVerdict::Mismatch(_) => {
                    self.settle(inbound_key).await?;
                    return Ok(Outcome::Done);
                }
                crate::social_state::AdmissionVerdict::Defer(error) => {
                    return Ok(Outcome::Pending(error));
                }
            }
        }
        if inb.mode_stamp.mode == crate::config::Mode::Mimic
            || crate::social_state::mode_stamp(&self.context)? != inb.mode_stamp
        {
            self.settle(inbound_key).await?;
            return Ok(Outcome::Done);
        }
        if inb.mode_stamp.mode == crate::config::Mode::ChatOnly {
            // Archiving a reset must not create the session it is about to look up.
            let reset = plain.eq_ignore_ascii_case("/reset") || plain.eq_ignore_ascii_case("/new");
            match record(&text, !reset) {
                Ok(true) => {}
                Ok(false) => {
                    self.settle(inbound_key).await?;
                    return Ok(Outcome::Done);
                }
                Err(error) => return Ok(Outcome::Pending(error.to_string())),
            }
        }
        let is_owner = crate::config::owner_id(cfg).is_some_and(|id| id.matches_sender(&sender_str));
        let mut deferred_approval = false;
        if is_owner && inb.kind == "private" && crate::schedule::is_approval_command(&plain) {
            use crate::schedule::OwnerApprovalOutcome;
            let ctx = self.context.clone();
            let cfg_copy = cfg.clone();
            let key_copy = key.clone();
            let sender_copy = sender_str.clone();
            let plain_copy = plain.clone();
            let admitted = inb.mode_stamp.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                crate::schedule::resolve_owner_approval_command(
                    &ctx, &cfg_copy, &admitted, &key_copy, &sender_copy, &plain_copy,
                )
            })
            .await
            .map_err(|e| e.to_string())?;
            match outcome {
                OwnerApprovalOutcome::Reply(reply) => {
                    let context = self.context.clone();
                    let cfg = cfg.clone();
                    let stamp = inb.mode_stamp.clone();
                    tokio::task::spawn_blocking(move || {
                        send_owner_approval_reply(
                            &context,
                            &cfg,
                            &stamp,
                            &key,
                            &sender_str,
                            &reply,
                        );
                    })
                    .await
                    .map_err(|error| error.to_string())?;
                    self.settle(inbound_key).await?;
                    return Ok(Outcome::Done);
                }
                OwnerApprovalOutcome::NotCommand => {
                    if inb.mode_stamp.mode == crate::config::Mode::ClosedAgent {
                        self.settle(inbound_key).await?;
                        return Ok(Outcome::Done);
                    }
                }
                OwnerApprovalOutcome::DeferToClosedAgent => deferred_approval = true,
                OwnerApprovalOutcome::Pending(error) => return Ok(Outcome::Pending(error)),
            }
        }
        if is_owner
            && !plain.is_empty()
            && inb.mode_stamp.mode == crate::config::Mode::ClosedAgent
        {
            if let Some(ref adm) = admission {
                match crate::social_state::validate_admission_now(&self.context, &key, Some(adm), at_ms)
                {
                    crate::social_state::AdmissionVerdict::Valid
                    | crate::social_state::AdmissionVerdict::LegacyAllowed => {}
                    crate::social_state::AdmissionVerdict::Mismatch(_) => {
                        self.settle(inbound_key).await?;
                        return Ok(Outcome::Done);
                    }
                    crate::social_state::AdmissionVerdict::Defer(error) => {
                        return Ok(Outcome::Pending(error));
                    }
                }
            }
            if let Some(interactions) = &self.interactions {
                let reset = matches!(plain.to_ascii_lowercase().as_str(), "/reset" | "/new");
                use crate::harness::interactions::Answer;
                let answer = if reset {
                    Answer::Forward
                } else if deferred_approval {
                    interactions
                        .mailbox
                        .answer_deferred(&key, &plain, &inb.mode_stamp, &sender_str)
                        .await
                } else {
                    interactions.mailbox.answer(&key, &plain, crate::closed_agent::GATE_WAIT).await
                };
                let notify = |text: &str| {
                    let guard =
                        || approval_reply_guard(&self.context, &inb.mode_stamp, &key, &sender_str);
                    let report = send_recorded(
                        &self.context,
                        &self.ob,
                        &key,
                        "chat",
                        "command",
                        text,
                        send_delay_ms(cfg),
                        &guard,
                    );
                    if let Some(error) = report.error {
                        println!("[chat] {key} 回复发送失败：{error}");
                    }
                };
                let handled = match answer {
                    Answer::Accepted | Answer::Ignored => true,
                    Answer::Pending(error) => return Ok(Outcome::Pending(error)),
                    Answer::Notice(text) | Answer::NoticeIfNoLegacy(text) => {
                        notify(&text);
                        true
                    }
                    Answer::NoticeAndForward(text) => {
                        notify(&text);
                        false
                    }
                    Answer::Forward => false,
                };
                if handled {
                    self.settle(inbound_key).await?;
                    return Ok(Outcome::Done);
                }
            }
        }
        let role_state = crate::social_state::role_state(&self.context)?;
        let role = role_state.get("role").and_then(Value::as_str).map(str::to_string);
        let role_mode = role_state.get("mode").and_then(Value::as_str).unwrap_or("active").to_string();
        let session = if plain.eq_ignore_ascii_case("/status") {
            crate::social_state::live_sessions(&self.context)?.remove(&key)
        } else {
            None
        };
        let facts = Facts { plain: &plain, is_owner, quote_self, role, role_mode: role_mode.clone(), session, allowed: allowed(cfg, inb.kind, &conv) };
        let allow_group_admin = group.is_some() && !crate::rules::no_group_admin_enabled(cfg);
        let decision = decide_with_group_admin(&facts, allow_group_admin);
        match decision {
            Decision::Ignore(why) => {
                if why == "silent-mode" {
                    crate::activity::append(
                        &self.context,
                        &format!("{key}（静默模式）群友 {}：{}", inb.user_id, crate::activity::slice(&activity_text, 80)),
                    );
                }
                println!("[chat] {key} 忽略（{why}）");
                self.settle(inbound_key).await?;
                Ok(Outcome::Done)
            }
            Decision::Say(text) => {
                self.say(cfg, &key, &inb.mode_stamp, &text);
                self.settle(inbound_key).await?;
                Ok(Outcome::Done)
            }
            Decision::SetRoleMode { mode, say } => {
                crate::social_state::set_role_mode(&self.context, mode, None)?;
                self.say(cfg, &key, &inb.mode_stamp, say);
                self.settle(inbound_key).await?;
                Ok(Outcome::Done)
            }
            Decision::Reset => {
                match crate::social_state::reset_conversation(&self.context, &key) {
                    Ok(_) => self.say(cfg, &key, &inb.mode_stamp, "会话已清理，下一条消息起将开启全新上下文"),
                    Err(crate::social_state::SocialError::NotFound(_)) => {}
                    Err(error) => {
                        println!("[chat] {key} 重置失败：{error}");
                        self.say(cfg, &key, &inb.mode_stamp, &format!("重置失败：{error}"));
                    }
                }
                self.settle(inbound_key).await?;
                Ok(Outcome::Done)
            }
            Decision::Forward => {
                crate::activity::append(
                    &self.context,
                    &format!(
                        "{key} {} {}：{}",
                        if is_owner { "管理员" } else { "群友" },
                        if inb.nickname.is_empty() { inb.user_id.to_string() } else { inb.nickname.clone() },
                        crate::activity::slice(&activity_text, 80)
                    ),
                );
                let message_ref = inb.message_id.clone().unwrap_or_default();

                let base_hint = crate::prompt::identity_hint_v1(&self.context, cfg, &key);
                let (hint, prefix_instruction_spans) = if crate::persona::applies(&self.context) {
                    let admit = crate::rules::admit_ai_instruction_for_messages(cfg, [plain.as_str()]);
                    let crisis = crate::rules::crisis_instruction_for_messages(cfg, [plain.as_str()]);
                    if crisis.is_some() {
                        let matched = crate::rules::CrisisMatch {
                            seq: 0,
                            sender: crate::rules::format_crisis_sender(&sender, &sender_str, ""),
                            message: plain.clone(),
                        };
                        crate::rules::maybe_notify_crisis_alert(
                            &self.context,
                            cfg,
                            &key,
                            &format!("inb:{inbound_key}"),
                            &matched,
                        );
                    }
                    build_companion_role_hint_with_spans(&base_hint, "", admit, crisis)
                } else {
                    (base_hint, Vec::new())
                };
                let mut prompt = build_prompt_with_spans(
                    &hint,
                    prefix_instruction_spans,
                    is_owner,
                    group.as_ref().map(|_| sender.as_str()),
                    &text,
                    &media_hint(&message_ref, media_count(&inb.message)),
                );
                if let Some(ref adm) = admission {
                    match crate::social_state::validate_admission_now(
                        &self.context,
                        &key,
                        Some(adm),
                        at_ms,
                    ) {
                        crate::social_state::AdmissionVerdict::Valid
                        | crate::social_state::AdmissionVerdict::LegacyAllowed => {}
                        crate::social_state::AdmissionVerdict::Mismatch(_) => {
                            self.settle(inbound_key).await?;
                            return Ok(Outcome::Done);
                        }
                        crate::social_state::AdmissionVerdict::Defer(error) => {
                            return Ok(Outcome::Pending(error));
                        }
                    }
                }
                if crate::social_state::mode_stamp(&self.context)? != inb.mode_stamp {
                    self.settle(inbound_key).await?;
                    return Ok(Outcome::Done);
                }
                let resets = match crate::turn_ledger::reset_count(&self.context, &key) {
                    Ok(count) => count,
                    Err(error) => match admission {
                        Some(ref adm) => adm.reset_count as usize,
                        None => {
                            return Ok(Outcome::Pending(format!(
                                "读取会话重置记录失败：{error}"
                            )))
                        }
                    },
                };
                prompt.inbound_receipt = Some(crate::harness::store::verbatim::inbound_receipt(inbound_key));
                self.dispatch(&key, Job {
                    prompt,
                    media: visual.sources(&inb.message),
                    ack: ack_message(cfg),
                    inbound: vec![inbound_key.to_string()],
                    owner: is_owner,
                    resets: Some(resets),
                    mode_stamp: inb.mode_stamp.clone(),
                    admission,
                    admission_retries: 0,
                    control: Some(crate::turn_engine::TurnControl::with_visual(visual)),
                    pending: None,
                });
                Ok(Outcome::Dispatched { plain, sender })
            }
        }
    }

    pub(crate) fn with_workers(mut self, workers: Workers) -> Self {
        self.workers = workers;
        self
    }

    fn dispatch(&mut self, key: &str, mut job: Job) {
        let mut state = self.workers.0.lock().unwrap_or_else(|p| p.into_inner());
        if job.inbound.iter().any(|event| state.pending.contains_key(event)) {
            return;
        }
        for event in &job.inbound {
            state.pending.insert(event.clone(), key.to_string());
        }
        job.pending = Some(Pending {
            queues: std::sync::Arc::downgrade(&self.workers.0),
            events: job.inbound.clone(),
        });
        let sender = state.senders
            .entry(key.to_string())
            .or_insert_with(|| {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let mailbox = self.interactions.as_ref().map(|hub| hub.mailbox.clone());
                tokio::spawn(worker(self.context.clone(), self.journal.clone(), key.to_string(), rx, mailbox));
                tx
            })
            .clone();
        drop(state);
        if sender.send(job).is_err() {
            println!("[chat] {key} 的回合队列已关闭");
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum JobCheck {
    Valid,
    Stale(&'static str),
    Defer(&'static str),
}

/// Drop stale work if mode/access/session-token/reset/mute changed while queued; defer temporarily
/// unreadable generations for bounded retry instead of settling them as handled.
fn stale_job(context: &RuntimeContext, cfg: &Value, key: &str, job: &Job) -> JobCheck {
    match crate::social_state::mode_stamp(context) {
        Ok(current) if current == job.mode_stamp => {}
        Ok(_) => return JobCheck::Stale("运行模式已切换，丢弃排队的指令"),
        Err(_) => return JobCheck::Defer("读取运行模式状态失败，稍后重试"),
    }
    if !allowed_in_mode(cfg, job.mode_stamp.mode, key) {
        return JobCheck::Stale("当前不再服务该对话，丢弃排队的指令");
    }
    if key.starts_with("group:") && crate::group_mute::active(context, key).is_some() {
        return JobCheck::Stale("群聊当前处于禁言状态，丢弃排队的指令");
    }
    // Fail closed: a job whose epoch cannot be proven current (not read at dispatch, or not
    // readable now) is dropped like a stale one.
    let Some(seen) = job.resets else {
        return JobCheck::Stale("排队时未能读取会话重置记录，丢弃排队的指令");
    };
    match crate::turn_ledger::reset_count(context, key) {
        Ok(now) if now == seen => {}
        Ok(_) => return JobCheck::Stale("会话已被重置或授权变更，丢弃排队的指令"),
        Err(_) => return JobCheck::Defer("读取会话重置记录失败，稍后重试"),
    }
    if let Some(ref adm) = job.admission {
        match crate::social_state::validate_admission_now(context, key, Some(adm), 0) {
            crate::social_state::AdmissionVerdict::Valid
            | crate::social_state::AdmissionVerdict::LegacyAllowed => {}
            crate::social_state::AdmissionVerdict::Mismatch(why) => return JobCheck::Stale(why),
            crate::social_state::AdmissionVerdict::Defer(_) => {
                return JobCheck::Defer("读取会话状态失败，稍后重试")
            }
        }
    }
    JobCheck::Valid
}

/// One conversation's turns, strictly one after the other (a reply never overtakes the next
/// message's turn), while other conversations and commands such as `/reset` keep running.
async fn worker(
    context: RuntimeContext,
    journal: SharedJournal,
    key: String,
    rx: tokio::sync::mpsc::UnboundedReceiver<Job>,
    mailbox: Option<std::sync::Arc<crate::harness::interactions::Mailbox>>,
) {
    worker_with_defer_counter(
        context,
        journal,
        key,
        rx,
        mailbox,
        #[cfg(test)]
        None,
    )
    .await;
}

async fn worker_with_defer_counter(
    context: RuntimeContext,
    journal: SharedJournal,
    key: String,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Job>,
    mailbox: Option<std::sync::Arc<crate::harness::interactions::Mailbox>>,
    #[cfg(test)] defer_counter: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
) {
    use crate::gateway_health::{BoundedQueue, QUEUE_MAX};
    use crate::turn_engine::{
        FailureAttribution, TurnControl, TurnDisposition, TurnEngine, TurnPayload, TurnRequest,
    };
    const ADMISSION_RETRY_MS: i64 = 100;
    const ADMISSION_RETRY_CAP: u8 = 3;
    let mut waiting: BoundedQueue<Job> = BoundedQueue::new(QUEUE_MAX);
    // Keep the job that hit a switch failure ahead of later jobs, even if the waiting queue fills.
    let mut switch_retry: Option<(i64, Job)> = None;
    // The cap drops the oldest: its events are settled (never silently left open) and the loss is on the record.
    macro_rules! park {
        ($job:expr, $front:expr) => {{
            let dropped = if $front { waiting.push_front($job) } else { waiting.push_back($job) };
            if let Some(old) = dropped {
                println!("[chat] {key} 等待队列已满（{QUEUE_MAX}），丢弃最早的一条");
                crate::recovery_log::record(&context, crate::run_record::Trigger::Turn, crate::run_record::Component::Queue, "dropped-oldest", crate::run_record::Outcome::Failed, &format!("{key}: queue of {QUEUE_MAX} waiting messages is full"));
                let _ = journal.mark_handled(old.inbound, now_ms()).await;
            }
        }};
    }
    macro_rules! defer_retry {
        ($job:expr, $reason:expr) => {{
            let delay_ms = (ADMISSION_RETRY_MS << $job.admission_retries.min(5)).min(5_000);
            let reason_owned = $reason;
            let reason: &str = reason_owned.as_ref();
            if !reason.is_empty() {
                println!("[chat] {key} {reason}");
            }
            if let Err(error) = journal.requeue_unsubmitted($job.inbound.clone(), now_ms()).await {
                println!("[chat] ❌ {key} 事件状态写入失败：{error}");
            }
            #[cfg(test)]
            if let Some(ref counter) = defer_counter {
                counter.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
            $job.admission_retries = $job.admission_retries.saturating_add(1);
            switch_retry = Some((crate::parity_clock::now_ms().saturating_add(delay_ms), $job));
        }};
    }
    loop {
        let mut job = if let Some((deadline, _)) = switch_retry.as_ref() {
            let remaining = deadline.saturating_sub(crate::parity_clock::now_ms());
            if remaining > 0 {
                // An advancing fixture clock can cross the deadline independently of Tokio.
                #[cfg(feature = "parity-clock")]
                let remaining = if std::env::var_os("HER_PARITY_ADVANCE_FILE").is_some() { remaining.min(500) } else { remaining };
                tokio::select! {
                    next = rx.recv() => match next {
                        Some(job) => park!(job, false),
                        None => break,
                    },
                    _ = tokio::time::sleep(Duration::from_millis(remaining as u64)) => {}
                }
                continue;
            }
            switch_retry.take().expect("checked retry slot").1
        } else if !waiting.is_empty() {
            waiting.pop_front().expect("checked non-empty")
        } else {
            match rx.recv().await {
                Some(job) => job,
                None => break,
            }
        };
        if let Err(error) = journal.mark_processing(job.inbound.clone(), now_ms()).await {
            // Do not submit from a replayable receipt. Keep the original
            // queued job and its ownership while the journal recovers.
            defer_retry!(job, format!("❌ 事件状态写入失败，稍后重试：{error}"));
            continue;
        }
        let cfg = match context.load_config() {
            Ok(cfg) => cfg,
            Err(error) => {
                defer_retry!(job, format!("❌ 读取配置失败，稍后重试：{error}"));
                continue;
            }
        };
        match stale_job(&context, &cfg, &key, &job) {
            JobCheck::Valid => {}
            JobCheck::Stale(reason) => {
                println!("[chat] {key} {}", if reason.is_empty() { "模式或权限已变化，丢弃排队的指令" } else { reason });
                let _ = job.settle(&journal).await;
                continue;
            }
            JobCheck::Defer(reason) => {
                defer_retry!(job, reason);
                continue;
            }
        }
        // Workers can outlive a socket. Bind OneBot from this attempt's
        // current settings instead of retaining a disconnected gateway.
        let engine = match TurnEngine::new(&context, &cfg, true) {
            Ok(e) => e.with_owner_interactions(mailbox.clone()),
            Err(error) => {
                println!("[chat] ❌ {key} 无法初始化回合引擎：{error}");
                let _ = job.settle(&journal).await;
                continue;
            }
        };
        // The same epoch check runs again right before the turn begins (after media downloads).
        let (check_context, check_key) = (context.clone(), key.clone());
        let epoch = Job {
            prompt: Prompt::default(), media: Vec::new(), ack: None, inbound: Vec::new(),
            owner: job.owner, resets: job.resets, mode_stamp: job.mode_stamp.clone(),
            admission: job.admission.clone(), admission_retries: 0,
            control: None,
            pending: None,
        };
        let before_turn: crate::turn_engine::ChatCheck = std::sync::Arc::new(move || {
            let cfg = match check_context.load_config() {
                Ok(cfg) => cfg,
                Err(_) => {
                    return Some(format!(
                        "{}读取配置失败，稍后重试",
                        crate::turn_engine::ADMISSION_DEFERRED_PREFIX
                    ))
                }
            };
            match stale_job(&check_context, &cfg, &check_key, &epoch) {
                JobCheck::Valid => None,
                JobCheck::Stale(reason) => Some(
                    if reason.is_empty() {
                        "模式或权限已变化，丢弃排队的指令"
                    } else {
                        reason
                    }
                    .to_string(),
                ),
                JobCheck::Defer(reason) => Some(format!(
                    "{}{reason}",
                    crate::turn_engine::ADMISSION_DEFERRED_PREFIX
                )),
            }
        });
        let outcome = engine
            .run_admitted(
                TurnRequest {
                    key: key.clone(),
                    reason: "chat".into(),
                    inbound: job.inbound.clone(),
                    prompt_refs: Vec::new(),
                    cfg: cfg.clone(),
                    control: job.control.get_or_insert_with(TurnControl::default_harness).clone(),
                    payload: TurnPayload::Chat {
                        prompt: job.prompt.clone(),
                        mode: job.mode_stamp.mode,
                        media: job.media.clone(),
                        ack: job.ack.clone(),
                        before_turn: Some(before_turn),
                    },
                },
                job.admission.clone(),
            )
            .await;
        match outcome.disposition {
            TurnDisposition::Completed { .. } => println!("[chat] {key} 回合完成"),
            TurnDisposition::Held { blocking_turn } => {
                println!("[chat] ❌ {key} 回合暂缓：存在未收尾回合 {blocking_turn}");
            }
            TurnDisposition::Deferred { reason } => {
                println!("[chat] {key} 回合暂缓：{reason}");
            }
            TurnDisposition::Cancelled { reason } => {
                println!("[chat] {key} 回合已取消：{reason}");
            }
            TurnDisposition::Paused { reason, detail } => {
                println!("[chat] ❌ {key} 回合暂停（{reason}）：{detail}");
            }
            TurnDisposition::ExpiredBeforeAdmission => {
                println!("[chat] {key} 回合入场前超时");
            }
            TurnDisposition::Failed {
                attribution,
                owner_interaction_closed,
                ..
            } => {
                let error = match &attribution {
                    FailureAttribution::ModelReported { summary }
                    | FailureAttribution::PolicyRefusal { summary } => summary.as_str(),
                    FailureAttribution::BridgeFailure { message } => message.as_str(),
                    FailureAttribution::AdmissionChanged => crate::turn_engine::ADMISSION_CHANGED,
                    FailureAttribution::AdmissionDeferred(message) => message.as_str(),
                };
                if !matches!(attribution, FailureAttribution::AdmissionDeferred(_)) {
                    println!("[chat] ❌ {key} 回合失败：{error}");
                }
                match &attribution {
                    FailureAttribution::AdmissionDeferred(_) => {
                        defer_retry!(job, "");
                        continue;
                    }
                    FailureAttribution::AdmissionChanged
                        if job.admission_retries < ADMISSION_RETRY_CAP =>
                    {
                        if let Err(error) =
                            journal.requeue_unsubmitted(job.inbound.clone(), now_ms()).await
                        {
                            println!("[chat] ❌ {key} 事件状态写入失败：{error}");
                        }
                        job.admission_retries += 1;
                        switch_retry = Some((
                            crate::parity_clock::now_ms().saturating_add(ADMISSION_RETRY_MS),
                            job,
                        ));
                        continue;
                    }
                    _ => {}
                }
                // Model errors, refusals and confirmed interaction closures already told the owner.
                if let FailureAttribution::BridgeFailure { message } = &attribution {
                    if !owner_interaction_closed
                        && !message.contains(" 被拒：")
                        && !crate::pipeline::is_cancellation_error(message)
                    {
                        crate::admin_alert::notify_notice(
                            &context,
                            &cfg,
                            &format!("[{key}] 回合失败：{}", crate::activity::slice(message, 300)),
                            "turn-failure",
                        );
                    }
                }
            }
        }
        if let Err(error) = job.settle(&journal).await {
            println!("[chat] ❌ {key} 事件状态写入失败：{error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_reply_surfaces_a_discovery_refusal_instead_of_no_update() {
        for (error, expected) in [
            (
                Some("release checksum signature missing, invalid or untrusted"),
                "HER 当前版本：v1.2.3；更新检查未通过：release checksum signature missing, invalid or untrusted。请在控制台检查。",
            ),
            (
                Some(crate::update::LOST_CURRENT),
                "HER 当前版本：v1.2.3；暂无可用更新。当前版本的发布元数据无法验证，已使用可信的已安装版本检查更新。请在控制台检查。",
            ),
            (None, "HER 当前版本：v1.2.3；暂无可用更新（或更新已关闭）。"),
        ] {
            assert_eq!(
                no_update_reply(&json!({"current":"v1.2.3","available":null,"error":error})),
                expected
            );
        }
    }

    struct Fake {
        names: HashMap<String, String>,
        replies: HashMap<String, ReplyInfo>,
        asked: Vec<String>,
    }
    impl Resolver for Fake {
        fn at_name(&mut self, qq: &str) -> Option<String> {
            self.asked.push(format!("at:{qq}"));
            self.names.get(qq).cloned()
        }
        fn reply(&mut self, id: &str) -> Option<ReplyInfo> {
            self.asked.push(format!("reply:{id}"));
            self.replies.get(id).cloned()
        }
    }
    fn fake() -> Fake {
        Fake {
            names: HashMap::from([("1002".to_string(), "Alice".to_string())]),
            replies: HashMap::from([("5".to_string(), ReplyInfo { sender: "bot".into(), text: "原话".into(), user_id: Some("9".into()) })]),
            asked: Vec::new(),
        }
    }

    /// Ticket 24 S5: a queued job whose epoch cannot be proven current does not run.
    #[test]
    fn ticket24_a_queued_job_fails_closed_when_its_epoch_cannot_be_read() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-t24-chat-stale-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token","allow":{"groups":[42]}}"#).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let cfg = context.load_config().unwrap();
        let key = "group:42";
        let job = |resets: Option<usize>, mode_stamp| Job {
            prompt: Prompt::default(), media: Vec::new(), ack: None, inbound: Vec::new(), owner: false, resets, mode_stamp,
            admission: None, admission_retries: 0,
            control: None,
            pending: None,
        };
        let stamp = crate::social_state::mode_stamp(&context).unwrap();
        assert_eq!(stale_job(&context, &cfg, key, &job(Some(0), stamp.clone())), JobCheck::Valid, "a current job runs");
        let queued = job(Some(0), stamp.clone());
        let mode_file = root.join("data/mode.json");
        std::fs::write(&mode_file, r#"{ "closedAgentPreset": "other", "mode": "chatonly", "revision": "" }"#).unwrap();
        assert_eq!(stale_job(&context, &cfg, key, &queued), JobCheck::Valid, "alias-only writes preserve queued work");
        let target = mode_file.clone();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                std::fs::write(&target, r#"{"mode":"chat","revision":"after-switch"}"#).unwrap();
            }));
        });
        let verdict = stale_job(&context, &cfg, key, &queued);
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(verdict, JobCheck::Valid, "one decision uses a single validated document");
        assert!(matches!(stale_job(&context, &cfg, key, &queued), JobCheck::Stale(_)), "a switch back ends the queued epoch");
        std::fs::write(&mode_file, r#"{"mode":"chat"}"#).unwrap();
        let unproven = [
            ("no reset count at dispatch", stale_job(&context, &cfg, key, &job(None, stamp.clone()))),
            ("unreadable mode", {
                std::fs::write(&mode_file, "{").unwrap();
                let verdict = stale_job(&context, &cfg, key, &queued);
                std::fs::write(&mode_file, r#"{"mode":"chat"}"#).unwrap();
                verdict
            }),
        ];
        std::fs::create_dir_all(root.join("data/conversations.db")).unwrap();
        let unreadable = stale_job(&context, &cfg, key, &job(Some(0), stamp));
        std::fs::remove_dir_all(&root).unwrap();
        for (case, verdict) in unproven {
            assert_ne!(verdict, JobCheck::Valid, "{case}: the job ran without a provable epoch");
        }
        assert!(matches!(unreadable, JobCheck::Defer(_)), "an unreadable reset count must defer rather than run: {unreadable:?}");
    }

    #[test]
    fn service_loss_first_list_fences_a_recordless_chat_across_readmission() {
        let group = "group:42";
        let kept = "private:7001";
        let root = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(crate::turn_ledger::mint_id("her-service-first-contact-")),
            &json!({
                "consoleToken":"fixture-service-first-contact",
                "allowAllWhenEmpty":true, "allow":{"groups":[],"private":[7001]}
            }),
            &json!({"model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}),
        );
        std::fs::write(root.0.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();
        let context = RuntimeContext::from_root(&root.0).unwrap();
        let before = context.load_config().unwrap();
        assert!(before.pointer("/rollout/rustGroups").is_none());
        let job = |key| Job {
            prompt: Prompt::default(), media: Vec::new(), ack: None, inbound: Vec::new(), owner: false,
            resets: crate::turn_ledger::reset_count(&context, key).ok(),
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            admission: None, admission_retries: 0, control: None, pending: None,
        };
        let first = job(group);
        let other = job(kept);
        assert_eq!(stale_job(&context, &before, group, &first), JobCheck::Valid);
        assert_eq!(stale_job(&context, &before, kept, &other), JobCheck::Valid);
        assert!(crate::social_state::token(&context, group).unwrap().is_none());
        let (status, reply) = crate::console::admin_request(&context, "POST", "/api/settings/set", Some(&json!({
            "setting":"rollout.rustGroups", "value":[kept], "confirm":true
        })));
        assert_eq!(status, 200, "{reply}");
        let narrowed = context.load_config().unwrap();
        assert_eq!(narrowed["rollout"]["rustGroups"], json!([kept]));
        assert_eq!(narrowed["allow"], before["allow"]);
        let during = stale_job(&context, &narrowed, group, &first);
        let (status, reply) = crate::console::admin_request(&context, "POST", "/api/conversations/scope", Some(&json!({
            "conversation":group, "action":"admit", "confirm":true
        })));
        assert_eq!(status, 200, "{reply}");
        let reopened = RuntimeContext::from_root(&root.0).unwrap();
        let after = reopened.load_config().unwrap();
        assert_eq!(after["rollout"]["rustGroups"], json!([kept, group]));
        assert_eq!(stale_job(&reopened, &after, group, &job(group)), JobCheck::Valid);
        assert_eq!(stale_job(&reopened, &after, kept, &other), JobCheck::Valid);
        assert!(matches!(stale_job(&reopened, &after, group, &first), JobCheck::Stale(_)),
            "a job queued before the first service restriction survived readmission");
        assert!(matches!(during, JobCheck::Stale(_)));
    }

    /// Ticket 24 second fix round (Codex 6): under `allowAllWhenEmpty` a first-contact conversation
    /// has no mapping, record or ledger turn yet. Narrowing the policy and re-granting it before its
    /// queued job runs must still end that job's epoch.
    #[test]
    fn ticket24_fix2_a_recordless_allow_all_job_does_not_survive_a_narrowing_and_regrant() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-t24-chat-allowall-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token-abcdefghijabcdef","allow":{"groups":[]},"allowAllWhenEmpty":true}"#).unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let key = "group:77";
        let cfg = context.load_config().unwrap();
        assert!(allowed_in_mode(&cfg, crate::config::Mode::ChatOnly, key), "allow-all admits the first contact");
        // Dispatch captures the epoch exactly as `Hub::dispatch` does.
        let job = Job {
            prompt: Prompt::default(), media: Vec::new(), ack: None, inbound: Vec::new(), owner: false,
            resets: crate::turn_ledger::reset_count(&context, key).ok(),
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            admission: None, admission_retries: 0,
            control: None,
            pending: None,
        };
        let (status, reply) = crate::console::admin_request(&context, "POST", "/api/whitelist", Some(&serde_json::json!({"allow": {"groups": [42]}, "confirm": true})));
        assert_eq!(status, 200, "{reply}");
        let (_, recent) = crate::console::admin_request(&context, "GET", "/api/audit/recent", None);
        let id = recent["entries"].as_array().unwrap().iter().find(|e| e["path"] == "/api/whitelist").unwrap()["id"].clone();
        let (status, reply) = crate::console::admin_request(&context, "POST", "/api/audit/undo", Some(&serde_json::json!({"id": id, "confirm": true})));
        assert_eq!(status, 200, "{reply}");
        let cfg = context.load_config().unwrap();
        let regranted = allowed_in_mode(&cfg, crate::config::Mode::ChatOnly, key);
        let verdict = stale_job(&context, &cfg, key, &job);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(regranted, "the undo restores allow-all");
        assert!(matches!(verdict, JobCheck::Stale(_)), "a job queued before the narrowing ran after the re-grant: {verdict:?}");
    }

    #[test]
    fn md_to_plain_flattens_like_the_old_helper() {
        assert_eq!(md_to_plain("**加粗** 和 [链接](http://x.invalid/a)"), "加粗 和 链接 (http://x.invalid/a)");
        assert_eq!(md_to_plain("# 标题\n- 一\n* 二\n1. 三\n> 引用"), "标题\n• 一\n• 二\n1. 三\n引用");
        assert_eq!(md_to_plain("```rust\nlet a = 1;\n```\n后文"), "let a = 1;\n后文");
        assert_eq!(md_to_plain("`行内` ~~删~~ __下__ ![alt](http://i.invalid/p.png) ![](http://i.invalid/q.png)"), "行内 删 下 alt http://i.invalid/q.png");
        assert_eq!(md_to_plain("2 * 3 * 4"), "2 * 3 * 4", "spaces next to the stars: not emphasis");
        assert_eq!(md_to_plain("*斜体*"), "斜体");
        assert_eq!(md_to_plain("| a | b |\n| --- | --- |\n| 1 | 2 |"), "a | b \n 1 | 2");
        assert_eq!(md_to_plain("甲\n\n\n\n乙"), "甲\n\n乙");
        assert_eq!(md_to_plain("  \n"), "");
    }

    #[test]
    fn segments_become_text_with_names_quotes_and_placeholders() {
        let msg = json!([
            {"type": "reply", "data": {"id": "5"}},
            {"type": "at", "data": {"qq": "1002"}},
            {"type": "at", "data": {"qq": "777"}},
            {"type": "at", "data": {"qq": "all"}},
            {"type": "text", "data": {"text": " 好"}},
            {"type": "face", "data": {"id": 14}},
            {"type": "mface", "data": {"summary": "给你糖吃"}},
            {"type": "image", "data": {}}, {"type": "record", "data": {}}, {"type": "video", "data": {}},
            {"type": "file", "data": {"name": "a.zip"}}, {"type": "json", "data": {}},
            {"type": "forward", "data": {"id": "fw-1"}}, {"type": "weird", "data": {}}
        ]);
        let mut r = fake();
        assert_eq!(
            segments_to_text(&msg, &mut r, true),
            "[引用 bot：原话]@Alice@777@全体成员 好[表情14][表情:给你糖吃][图片][语音][视频][文件a.zip][卡片消息][转发消息 id=fw-1][weird]"
        );
        let mut r = fake();
        let own = segments_to_text(&msg, &mut r, false);
        assert!(own.starts_with("@Alice@777"), "{own}");
        assert!(!r.asked.iter().any(|a| a.starts_with("reply:")), "quotes are not resolved when excluded");
        assert_eq!(segments_to_text(&json!("  纯文本  "), &mut fake(), true), "纯文本");
        assert_eq!(segments_to_text(&json!([{"type": "reply", "data": {"id": "404"}}]), &mut fake(), true), "[引用消息]");
    }

    /// JS `out.push(d.text ?? '')` and `[${seg?.type ?? '未知'}]` stringify whatever the gateway sent.
    #[test]
    fn non_string_text_and_type_print_the_value_like_js() {
        let msg = json!([
            {"type": "text", "data": {"text": 12}},
            {"type": "text", "data": {"text": false}},
            {"type": "text", "data": {"text": [1, null, "b"]}},
            {"type": "text", "data": {"text": {"a": 1}}},
            {"type": "text", "data": {"text": null}},
            {"type": 5, "data": {}},
            {"type": true},
            {"type": [1, 2]},
            {"type": {"k": 1}},
            {"type": null},
            {"data": {}},
            null
        ]);
        assert_eq!(
            segments_to_text(&msg, &mut fake(), true),
            "12false1,,b[object Object][5][true][1,2][[object Object]][未知][未知][未知]"
        );
    }

    #[test]
    fn allow_and_deny_lists_follow_the_old_rules() {
        let cfg = json!({"allow": {"groups": [1, "2"], "privates": ["3"]}, "deny": {"group": ["2"]}});
        assert!(allowed(&cfg, "group", "1"));
        assert!(!allowed(&cfg, "group", "2"), "deny beats allow");
        assert!(!allowed(&cfg, "group", "9"));
        assert!(allowed(&cfg, "private", "3"), "`privates` alias");
        assert!(!allowed(&json!({}), "group", "1"));
        assert!(allowed(&json!({"allowAllWhenEmpty": true}), "group", "1"));
        assert!(!allowed(&json!({"allowAllWhenEmpty": true, "deny": {"groups": ["1"]}}), "group", "1"));
        assert!(allowed_key(&cfg, "private:3") && !allowed_key(&cfg, "private:x") && !allowed_key(&cfg, "channel:3"));
    }

    #[test]
    fn update_commands_are_the_whole_message_forms_only() {
        for command in ["/update", "/UPDATE", "  /update  ", "/update deps", "/Update DEPS", "/update\tdeps"] {
            assert!(is_update_command(command), "{command:?}");
        }
        for ordinary in ["/update 一下进度", "/update deps now", "/update deps2", "/updates", "/update-all", "update", "请 /update", "/update\n一下", ""] {
            assert!(!is_update_command(ordinary), "{ordinary:?} is not an update command");
        }
    }

    fn facts(plain: &str, owner: bool) -> Facts<'_> {
        Facts { plain, is_owner: owner, quote_self: false, role: None, role_mode: "active".into(), session: None, allowed: true }
    }

    #[test]
    fn decisions_follow_the_old_order() {
        assert_eq!(decide(&facts("", true)), Decision::Ignore("empty"));
        let mut quote = facts("", false);
        quote.quote_self = true;
        assert_eq!(decide(&quote), Decision::Forward);
        let mut silent = facts("/reset", false);
        silent.role_mode = "silent".into();
        assert_eq!(decide(&silent), Decision::Ignore("silent-mode"), "silent mode comes before the member-slash drop");
        assert_eq!(decide(&facts("请切换角色", false)), Decision::Forward, "role-control words are ordinary discussion");
        assert_eq!(decide(&facts("切换角色", true)), Decision::Forward, "the owner may say it");
        assert_eq!(decide(&facts("/reset", true)), Decision::Reset);
        assert_eq!(decide(&facts("/new", true)), Decision::Reset);
        assert_eq!(decide(&facts("/role", true)), Decision::Say(crate::persona_command::ROLE_RETIRED.into()));
        assert_eq!(decide(&facts("/role clear", true)), Decision::Say(crate::persona_command::ROLE_RETIRED.into()));
        assert_eq!(decide(&facts("/role  小鲸鱼 ", true)), Decision::Say(crate::persona_command::ROLE_RETIRED.into()));
        assert_eq!(decide(&facts("/role 没有", true)), Decision::Say(crate::persona_command::ROLE_RETIRED.into()));
        assert_eq!(decide(&facts("/roles", true)), Decision::Forward, "only `/role` and `/role <name>` are commands");
        assert_eq!(decide(&facts("/model", true)), Decision::Forward, "other owner slash text reaches the model");
        assert_eq!(decide(&facts("/update 一下进度", true)), Decision::Forward, "only the whole-message update forms are commands");
        for slash in ["/reset", "/status", "/silent", "/role 小鲸鱼", "/model", "/update", "/usr/bin/env"] {
            assert_eq!(decide(&facts(slash, false)), Decision::Ignore("member-slash"), "{slash}: a member's slash text is dropped, not forwarded");
        }
        let mut quoting = facts("/model", false);
        quoting.quote_self = true;
        assert_eq!(decide(&quoting), Decision::Ignore("member-slash"), "quoting the bot does not make slash text input");
        assert_eq!(decide(&facts("请问 /model 怎么用", false)), Decision::Forward, "a slash inside ordinary text stays input");
        let mut s = facts("/status", true);
        s.session = Some("sess-1".into());
        s.role = Some("甲".into());
        s.role_mode = "silent".into();
        assert_eq!(decide(&s), Decision::Say("会话 sess-1；白名单 通过；角色 甲；模式 silent".into()));
        assert!(matches!(decide(&facts("/silent", true)), Decision::SetRoleMode { mode: "silent", .. }));
        assert!(matches!(decide(&facts("/speak", true)), Decision::SetRoleMode { mode: "active", .. }));
    }

    #[test]
    fn command_words_and_slash_text_in_ordinary_messages_reach_the_model() {
        let slash = [
            "/usr/bin/env", "/resetting the router", "/status page is down", "/roles", "/model", "  /reset",
            "/reset", "/new", "/status", "/silent", "/quiet", "/active", "/speak", "/role", "/role 小鲸鱼", "/role off", "/reset now", "/status ok?",
        ];
        for text in [
            "游戏里怎么切换角色？",
            "进入角色扮演 听起来很有趣",
            "他说要退出角色扮演、关闭角色扮演，再开启角色扮演",
            "设置角色 改角色 换角色",
            "这个路径 /usr/bin/env 在哪",
            "／reset",
        ] {
            for owner in [false, true] {
                assert_eq!(decide(&facts(text, owner)), Decision::Forward, "owner={owner}: {text}");
            }
        }
        for text in ["/usr/bin/env", "/resetting the router", "/status page is down", "/roles", "/model", "  /reset"] {
            assert_eq!(decide(&facts(text, true)), Decision::Forward, "owner slash text reaches the model: {text}");
        }
        for text in slash {
            assert_eq!(decide(&facts(text, false)), Decision::Ignore("member-slash"), "a member never runs or forwards {text}");
        }
        for text in ["/reset now", "/status ok?", "/silent please", "/new chat"] {
            assert_eq!(decide(&facts(text, true)), Decision::Forward, "only the bare command name runs: {text}");
        }
    }

    #[test]
    fn owner_command_names_ignore_ascii_case_without_changing_role_names() {
        assert_eq!(decide(&facts("/ReSeT", true)), Decision::Reset);
        assert_eq!(decide(&facts("/NeW", true)), Decision::Reset);
        assert!(matches!(decide(&facts("/StAtUs", true)), Decision::Say(text) if text.starts_with("会话 ")));
        assert!(matches!(decide(&facts("/SiLeNt", true)), Decision::SetRoleMode { mode: "silent", .. }));
        assert!(matches!(decide(&facts("/AcTiVe", true)), Decision::SetRoleMode { mode: "active", .. }));
        assert_eq!(decide(&facts("/RoLe MixedCase", true)), Decision::Say(crate::persona_command::ROLE_RETIRED.into()));
    }

    #[test]
    fn prompts_follow_the_old_layout() {
        assert_eq!(build_prompt("", false, Some("小明"), "你好", "").render(&Value::Null), "小明：你好");
        assert_eq!(build_prompt("角色", true, Some("owner"), "你好", "\n【图文提示】该条消息附带 2 个图片或表情（消息ID=7）。").render(&Value::Null), "角色\n\n【管理员】owner：你好\n【图文提示】该条消息附带 2 个图片或表情（消息ID=7）。");
        assert_eq!(build_prompt("", true, None, "私聊", "").render(&Value::Null), "【管理员】私聊");
        assert_eq!(media_hint("", 2), "");
        assert_eq!(media_hint("7", 0), "");
        assert_eq!(media_count(&json!([{"type": "image"}, {"type": "face"}, {"type": "mface"}, {"type": "text"}])), 3);
    }

    #[test]
    fn replies_follow_the_turn_end_checks() {
        let none: Vec<String> = Vec::new();
        assert_eq!(reply_plan("completed", "**好**", false, &none), Reply::Send("好".into()));
        assert_eq!(reply_plan("completed", "  ", false, &none), Reply::Silent("no-text"));
        assert_eq!(reply_plan("completed", "**  **", false, &none), Reply::Silent("empty-after-markdown"));
        assert_eq!(reply_plan("completed", " [silent] ", false, &none), Reply::Silent("silent-marker"));
        assert_eq!(reply_plan("completed", "好", true, &none), Reply::Silent("tool-already-sent"), "a send tool that succeeded suppresses the auto-forward");
        assert!(matches!(reply_plan("completed", "在 C:\\Users\\x\\a.txt", false, &none), Reply::Blocked(_)));
        assert!(matches!(reply_plan("completed", "令牌 tok-12345", false, &["tok-12345".to_string()]), Reply::Blocked(_)));
        assert_eq!(reply_plan("aborted", "", false, &none), Reply::Stopped);
        assert_eq!(reply_plan("error", "x", false, &none), Reply::Silent("no-text"));
    }

    #[test]
    fn titles_and_configuration_defaults() {
        assert_eq!(session_title("group:7", "测试群"), "QQ 群 · 测试群");
        assert_eq!(session_title("group:7", ""), "QQ 群 · 7");
        assert_eq!(session_title("private:8", ""), "QQ 私聊 · 8");
        assert_eq!(ack_message(&json!({})).as_deref(), Some(DEFAULT_ACK));
        assert_eq!(ack_message(&json!({"ackMessage": ""})), None);
        assert_eq!(ack_message(&json!({"ackMessage": "收到"})).as_deref(), Some("收到"));
        assert_eq!(send_delay_ms(&json!({})), 300);
        assert_eq!(send_delay_ms(&json!({"sendDelayMs": 0})), 0);
        assert_eq!(chat_preset(&json!({})), "qq-chat");
        assert_eq!(chat_preset(&json!({"agentPreset": "x"})), "x");
        assert!(is_owner_key(&json!({"ownerQQ": 8}), "private:8") && !is_owner_key(&json!({}), "private:"));
    }

    #[test]
    fn t75_owner_predicates_canonicalize_string_and_reject_zero() {
        assert!(!is_owner_key(&json!({"ownerQQ": 0}), "private:0"));
        assert!(!is_owner_key(&json!({"ownerQQ": -5}), "private:-5"));
        assert!(is_owner_key(&json!({"ownerQQ": "07001"}), "private:7001"));
        assert_eq!(owner_qq(&json!({"ownerQQ": "07001"})), "7001");
        assert_eq!(owner_qq(&json!({"ownerQQ": 0})), "");
        assert_eq!(owner_qq(&json!({"ownerQQ": -5})), "");
    }
    #[test]
    fn hf123_chat_confirmation_append_failure_is_reported_and_stops_remaining_parts() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her-hf123-confirm-{}", crate::turn_ledger::mint_id("")
        )));
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::onebot::MemoryOneBot::new();
        let data = root.join("data");
        let send_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let send_count_hook = send_count.clone();
        mem.set_hook(move |action, _params| {
            if action == "send_group_msg"
                && send_count_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
            {
                // Fail persistence after the first attempt has become durable.
                std::fs::rename(data.join("send-outbox.jsonl"), data.join("saved-outbox.jsonl")).unwrap();
                std::fs::create_dir(data.join("send-outbox.jsonl")).unwrap();
            }
            None
        });
        let ob = OneBot::in_memory(mem.clone());
        let text = "x".repeat(QQ_PART_LIMIT + 10);
        let guard_calls = std::cell::Cell::new(0);
        let guard_data = root.join("data");
        let guard = || {
            let calls = guard_calls.get();
            guard_calls.set(calls + 1);
            if calls > 0 && guard_data.join("send-outbox.jsonl").is_dir() {
                // If a later part is admitted, its writes can succeed again. The failed
                // confirmation must itself stop the batch rather than rely on another I/O error.
                std::fs::remove_dir(guard_data.join("send-outbox.jsonl")).unwrap();
                std::fs::rename(guard_data.join("saved-outbox.jsonl"), guard_data.join("send-outbox.jsonl")).unwrap();
            }
            Ok(())
        };
        let report = send_recorded(&context, &ob, "group:42", "chat", "reply", &text, 0, &guard);
        let sends = mem.count("send_group_msg");
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(report.parts, 2);
        assert!(report.error.as_deref().is_some_and(|e| e.contains("确认") && e.contains("记录")), "{report:?}");
        assert_eq!(report.confirmed, 1, "known delivery must remain counted");
        assert_eq!(sends, 1, "stop later parts when confirmed delivery cannot be persisted");
    }

    #[test]
    fn hf124_chat_reply_audit_checks_face_normalized_paths_and_known_secrets() {
        for text in ["/ro[表情]ot/fixture.txt", "opaque-fixture-[表情[表情]]value-Q7N4"] {
            assert!(matches!(reply_plan_with_audit("completed", text, false,
                &["opaque-fixture-value-Q7N4".into()], true), Reply::Blocked(_)), "{text}");
        }
    }


    /// A gateway that loses every send reply and answers login and group history (issue #70).
    fn issue70_gateway(history: Value) -> (OneBot, std::sync::Arc<crate::onebot::MemoryOneBot>) {
        let mem = crate::onebot::MemoryOneBot::new();
        mem.set_default_reply(
            "send_group_msg",
            crate::onebot::MemoryReply::Unknown("receipt lost".into()),
        );
        mem.set_default_reply(
            "get_group_msg_history",
            crate::onebot::MemoryReply::Ok(json!({ "messages": history })),
        );
        (OneBot::in_memory(mem.clone()), mem)
    }

    fn issue70_paths(mem: &crate::onebot::MemoryOneBot) -> Vec<String> {
        mem.calls().into_iter().map(|call| format!("/{}", call.action)).collect()
    }

    fn issue70_root(tag: &str) -> (std::path::PathBuf, RuntimeContext) {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-issue70-{tag}-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"fixture-token"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    #[test]
    fn service_loss_transport_rechecks_chat_command_after_the_attempt_like_an_ack_or_reply() {
        use crate::recorded_send::service_fixture;
        for (id, purpose) in [(7121, "ack"), (7122, "reply"), (7123, "command")] {
            let mode = crate::config::Mode::ChatOnly;
            let (root, context, key) = service_fixture::group(id, mode);
            let peer = crate::onebot::MemoryOneBot::new();
            let ob = OneBot::in_memory(peer.clone());
            let report = service_fixture::withdraw_during_attempt(&context, 0, || {
                send_recorded(&context, &ob, &key, "chat", purpose, "pending", 0, &|| {
                    let cfg = context.load_config().map_err(str::to_string)?;
                    if allowed_in_mode(&cfg, mode, &key) { Ok(()) } else { Err("service withdrawn".into()) }
                })
            });
            assert_eq!(peer.count("send_group_msg"), 0, "{purpose} reached the gateway");
            assert_eq!(report.confirmed, 0);
            assert!(report.guard_failure == Some(GuardFailure::Refused) && !report.unknown);
            let reopened = RuntimeContext::from_root(&root.0).unwrap();
            let rows = crate::send_outbox::read_records(&reopened).unwrap();
            assert_eq!(rows.iter().map(|row| row["k"].as_str().unwrap()).collect::<Vec<_>>(),
                ["intent", "attempt", "cancelled"]);
        }
    }

    #[test]
    fn media_deadline_stop_during_durable_attempt_never_reaches_the_peer() {
        for purpose in ["ack", "reply", "closed-agent"] {
            let (root, context) = issue70_root("cancel-attempt");
            let (ob, peer) = issue70_gateway(json!([]));
            let stop = std::rc::Rc::new(std::cell::Cell::new(false));
            let worker = stop.clone();
            crate::runtime::APPEND_TEST_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |stage, bytes| {
                    if stage == "sync" && serde_json::from_slice::<Value>(bytes).unwrap()["k"] == "attempt" {
                        worker.set(true);
                    }
                    Ok(())
                }));
            });
            let report = send_recorded(&context, &ob, "group:42", "chat", purpose, "one", 0,
                &|| if stop.get() { Err("stopped".into()) } else { Ok(()) });
            crate::runtime::APPEND_TEST_HOOK.with(|hook| hook.borrow_mut().take());
            let rows = crate::send_outbox::read_records(&context).unwrap();
            std::fs::remove_dir_all(root).unwrap();
            assert!(stop.get());
            assert!(peer.calls().is_empty(), "{purpose} was submitted after Stop");
            assert_eq!(report.confirmed, 0);
            assert!(report.error.is_some() && report.guard_failure == Some(GuardFailure::Refused) && !report.unknown);
            let kinds: Vec<_> = rows.iter().map(|row| row["k"].as_str().unwrap()).collect();
            assert_eq!(kinds, ["intent", "attempt", "cancelled"]);
        }
    }

    #[test]
    fn issue70_chat_unknown_part_is_checked_against_history_and_never_resent() {
        let (root, context) = issue70_root("unproven");
        let (ob, mem) = issue70_gateway(json!([]));
        let guard = || -> Result<(), String> { Ok(()) };
        let report = send_recorded(&context, &ob, "group:42", "chat", "reply", "未证实", 0, &guard);
        let paths = issue70_paths(&mem);
        let kinds: Vec<String> = crate::send_outbox::read_records(&context).unwrap().iter().filter_map(|r| r["k"].as_str().map(str::to_string)).collect();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(paths.iter().filter(|p| *p == "/send_group_msg").count(), 1, "an unknown part is never re-sent: {paths:?}");
        assert!(paths.iter().any(|p| p == "/get_group_msg_history"), "the unknown part was not checked against history: {paths:?}");
        assert_eq!(report.confirmed, 0);
        assert!(report.error.is_some(), "{report:?}");
        assert_eq!(kinds, ["intent", "attempt", "unknown"]);
    }

    #[test]
    fn issue70_chat_unknown_part_proven_by_history_is_confirmed_as_verified() {
        let (root, context) = issue70_root("proven");
        let at = crate::parity_clock::now_ms() / 1000 + 5;
        let (ob, mem) = issue70_gateway(json!([{ "message_id": 4242, "time": at, "sender": {"user_id": 10001},
            "message": [{"type": "text", "data": {"text": "已送达"}}] }]));
        let guard = || -> Result<(), String> { Ok(()) };
        let report = send_recorded(&context, &ob, "group:42", "chat", "reply", "已送达", 0, &guard);
        let paths = issue70_paths(&mem);
        let records = crate::send_outbox::read_records(&context).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(paths.iter().filter(|p| *p == "/send_group_msg").count(), 1, "{paths:?}");
        assert_eq!((report.confirmed, report.error.as_deref()), (1, None), "{report:?}");
        let kinds: Vec<_> = records.iter().filter_map(|r| r["k"].as_str()).collect();
        assert_eq!(kinds, ["intent", "attempt", "unknown", "confirmed"]);
        assert_eq!(records[3]["messageId"], 4242);
        assert_eq!(records[3]["verified"], true);
    }

    /// Issue #82: a chat send waiting behind a held chain must not occupy the runtime worker.
    #[test]
    fn issue82_chat_send_waiting_on_held_chain_leaves_ingress_running() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let (root, context) = issue70_root("chain-wait");
        let records = context.clone();
        let held = crate::recorded_send::send_chain();
        // Never contacted: the guard refuses before any request.
        let ob = OneBot::new("http://127.0.0.1:1", String::new());
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let send = runtime.spawn(async move {
            entered_tx.send(()).unwrap();
            let guard = || -> Result<(), String> { Err("fixture stop".into()) };
            send_recorded(&context, &ob, "group:42", "chat", "reply", "排队中", 0, &guard)
        });
        entered.recv_timeout(Duration::from_secs(5)).expect("send task never started");
        std::thread::sleep(Duration::from_millis(200)); // let it reach the chain
        let (ingress_tx, ingress) = std::sync::mpsc::channel();
        runtime.spawn(async move { let _ = ingress_tx.send(()); });
        let progressed = ingress.recv_timeout(Duration::from_secs(3)).is_ok();
        let waiting = !send.is_finished();
        let before = crate::send_outbox::read_records(&records).unwrap().len();
        drop(held);
        let report = runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(10), send).await })
            .expect("send did not finish after the chain was released")
            .unwrap();
        let kinds: Vec<String> = crate::send_outbox::read_records(&records).unwrap().iter()
            .filter_map(|r| r["k"].as_str().map(str::to_string)).collect();
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
        assert!(progressed, "an ingress task starved while a chat send waited behind the held chain");
        assert!(waiting && before == 0, "the chat send must wait for the chain before recording its intent");
        assert!(report.error.as_deref().is_some_and(|e| e.contains("fixture stop")), "{report:?}");
        assert_eq!(kinds, ["intent", "cancelled"]);
    }

    /// Issue #82: on a current-thread runtime the send runs inline (block_in_place would panic).
    #[test]
    fn issue82_chat_send_on_current_thread_runtime_runs_inline() {
        let (root, context) = issue70_root("inline");
        let ob = OneBot::new("http://127.0.0.1:1", String::new());
        let guard = || -> Result<(), String> { Err("fixture stop".into()) };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let report = runtime.block_on(async { send_recorded(&context, &ob, "group:42", "chat", "reply", "内联", 0, &guard) });
        let kinds: Vec<String> = crate::send_outbox::read_records(&context).unwrap().iter()
            .filter_map(|r| r["k"].as_str().map(str::to_string)).collect();
        std::fs::remove_dir_all(root).unwrap();
        assert!(report.error.as_deref().is_some_and(|e| e.contains("fixture stop")), "{report:?}");
        assert_eq!(kinds, ["intent", "cancelled"]);
    }

    #[test]
    fn prompt_render_filters_joined_fields_without_masking_trusted_rules() {
        let view = serde_json::json!({"socialV2":{"context":{"stripFromModelText":[
            "Aster：orchard", "footer\n\nAster", "tea suffix", "真人"
        ]}}});
        let (prefix, spans) = build_companion_role_hint_with_spans(
            "角色",
            "",
            Some(crate::rules::ADMIT_AI_INSTRUCTION),
            None,
        );
        let mut prompt = build_prompt_with_spans(
            &prefix,
            spans,
            false,
            Some("Aster"),
            "orchard tea",
            " suffix",
        );
        let joined = prompt.render(&view);
        assert!(!joined.contains("Aster：orchard") && !joined.contains("tea suffix"));
        assert!(joined.contains(crate::rules::ADMIT_AI_INSTRUCTION));
        prompt.material = "footer".into();
        let material_view =
            serde_json::json!({"socialV2":{"context":{"stripFromModelText":["footer\n\nAster"]}}});
        assert!(!prompt.render(&material_view).contains("footer\n\nAster"));
    }

    #[test]
    fn item13_prompt_render_strips_prefix_and_suffix() {
        let view = serde_json::json!({"socialV2":{"context":{"stripFromModelText":["SECRET"]}}});
        let rendered = build_prompt(
            "prefix-SECRET",
            false,
            Some("sender-SECRET"),
            "body-SECRET",
            "\nsuffix-SECRET",
        )
        .render(&view);
        assert!(
            !rendered.contains("SECRET"),
            "Prompt::render must strip prefix and suffix as well as sender and text: {rendered}"
        );
        assert_eq!(
            rendered,
            "prefix-【已隐藏】\n\nsender-【已隐藏】：body-【已隐藏】\nsuffix-【已隐藏】"
        );
    }

    #[test]
    fn owner_private_approval_command_resolves_and_ignores_stray_or_group() {
        use crate::schedule::{
            Creator, NewItem, OwnerApprovalOutcome, PendingApprovalRequest, Repeat, ScheduleStore,
            is_approval_command, resolve_owner_approval_command,
        };

        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-t34-chat-approve-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-token","ownerQQ":8808,"allow":{"groups":[42]}}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let admitted = crate::social_state::mode_stamp(&context).unwrap();
        let cfg = context.load_config_in_mode(Some(admitted.mode)).unwrap();
        let store = ScheduleStore::new(&context);
        let now = crate::parity_clock::now_ms();
        let req_a = store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: "group:42".into(),
                    text: "聊天模式群审批".into(),
                    at: now + 3_600_000,
                    repeat: Repeat::Once,
                    target_user_id: Some("1001".into()),
                    target_name: Some("小明".into()),
                }),
                now,
            )
            .unwrap();
        let req_b = store
            .request_group_approval(
                PendingApprovalRequest::Create(NewItem {
                    creator: Creator::Her,
                    conversation: "group:42".into(),
                    text: "拒绝审批".into(),
                    at: now + 7_200_000,
                    repeat: Repeat::Once,
                    target_user_id: None,
                    target_name: None,
                }),
                now,
            )
            .unwrap();

        assert!(is_approval_command(&format!("/approve {}", req_a.id)));
        assert_eq!(
            resolve_owner_approval_command(&context, &cfg, &admitted, "group:42", "8808", &format!("/approve {}", req_a.id)),
            OwnerApprovalOutcome::NotCommand,
            "group conversation must not resolve owner approval command"
        );
        assert_eq!(
            resolve_owner_approval_command(&context, &cfg, &admitted, "private:8808", "9999", &format!("/approve {}", req_a.id)),
            OwnerApprovalOutcome::NotCommand,
            "non-owner sender must not resolve owner approval command"
        );
        let stray = resolve_owner_approval_command(&context, &cfg, &admitted, "private:8808", "8808", "/approve remapp-missing");
        assert!(matches!(stray, OwnerApprovalOutcome::Reply(ref msg) if msg.contains("没有待处理的请求")), "{stray:?}");

        assert!(approval_reply_guard(&context, &admitted, "private:8808", "8808").is_ok());
        let path = root.join("config/config.json");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, r#"{"ownerQQ":7001,"consoleToken":"fixture-token"}"#).unwrap();
        assert!(approval_reply_guard(&context, &admitted, "private:8808", "8808").is_err());
        std::fs::write(&path, original).unwrap();
        for invalid in [r#"{"mode":"reserved"}"#, "{bad", r#"{"mode":"closed-agent","revision":"new"}"#] {
            std::fs::write(root.join("data/mode.json"), invalid).unwrap();
            let outcome = resolve_owner_approval_command(
                &context, &cfg, &admitted, "private:8808", "8808", &format!("/approve {}", req_a.id),
            );
            assert_eq!(outcome, OwnerApprovalOutcome::NotCommand);
            assert!(approval_reply_guard(&context, &admitted, "private:8808", "8808").is_err());
            assert!(store.items().unwrap().is_empty());
            assert_eq!(store.pending_approvals().unwrap().len(), 2);
        }
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chatonly"}"#).unwrap();

        let waits = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = waits.clone();
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |wait| seen.borrow_mut().push(wait)));
        });
        let approved = resolve_owner_approval_command(
            &context,
            &cfg,
            &admitted,
            "private:8808",
            "8808",
            &format!("/approve {}", req_a.id),
        );
        crate::runtime::MODE_READ_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        assert_eq!(*waits.borrow(), [std::time::Duration::ZERO]);
        assert!(matches!(approved, OwnerApprovalOutcome::Reply(ref msg) if msg.contains("已批准群聊提醒")), "{approved:?}");
        assert_eq!(store.items().unwrap().len(), 1);

        let denied = resolve_owner_approval_command(
            &context,
            &cfg,
            &admitted,
            "private:8808",
            "8808",
            &format!("/deny {}", req_b.id),
        );
        assert!(matches!(denied, OwnerApprovalOutcome::Reply(ref msg) if msg.contains("已拒绝群聊提醒")), "{denied:?}");
        assert!(store.pending_approvals().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn decide_with_group_admin_ignores_unrecognized_member_slash_when_group_admin_allowed() {
        let member_unknown = Facts {
            plain: "/arbitrary_dsh_cmd",
            is_owner: false,
            quote_self: false,
            role: None,
            role_mode: "active".to_string(),
            session: None,
            allowed: true,
        };
        assert_eq!(
            decide_with_group_admin(&member_unknown, true),
            Decision::Ignore("member-slash"),
            "non-owner unrecognized slash must remain ignored even when allow_group_admin=true"
        );
        let member_leading_space = Facts {
            plain: " /arbitrary",
            is_owner: false,
            quote_self: false,
            role: None,
            role_mode: "active".to_string(),
            session: None,
            allowed: true,
        };
        assert_eq!(
            decide_with_group_admin(&member_leading_space, true),
            Decision::Ignore("member-slash"),
            "leading-space unrecognized slash from non-owner must remain ignored"
        );
        let member_status = Facts {
            plain: "/status",
            ..member_unknown
        };
        assert!(
            matches!(
                decide_with_group_admin(&member_status, true),
                Decision::Say(_)
            ),
            "recognized bridge command should still run when allow_group_admin=true"
        );
    }

    #[test]
    fn prompt_render_preserves_static_crisis_and_admit_ai_instructions_under_blacklist() {
        let view = serde_json::json!({
            "socialV2": {
                "context": {
                    "stripFromModelText": ["真人", "自伤", "心理危机", "SECRET"]
                }
            }
        });
        let (hint, spans) = build_companion_role_hint_with_spans(
            "人设SECRET",
            "",
            Some(crate::rules::ADMIT_AI_INSTRUCTION),
            Some(crate::rules::CRISIS_INSTRUCTION),
        );
        let prompt = build_prompt_with_spans(&hint, spans, false, Some("甲SECRET"), "你好SECRET", "");
        let rendered = prompt.render(&view);
        assert!(
            rendered.contains(crate::rules::ADMIT_AI_INSTRUCTION),
            "ADMIT_AI_INSTRUCTION must stay intact despite blacklist overlap:\n{rendered}"
        );
        assert!(
            rendered.contains(crate::rules::CRISIS_INSTRUCTION),
            "CRISIS_INSTRUCTION must stay intact despite blacklist overlap:\n{rendered}"
        );
        assert!(
            !rendered.contains("SECRET"),
            "non-instruction text in prefix/sender/body must still be redacted:\n{rendered}"
        );
    }

    struct T249FakeModel {
        url: String,
        prompts: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for T249FakeModel {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn t249_start_fake_model() -> T249FakeModel {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let prompts_bg = prompts.clone();
        let stop_bg = stop.clone();
        std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !stop_bg.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let body = loop {
                    let Ok(n) = stream.read(&mut buf) else { break None };
                    if n == 0 {
                        break None;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&raw[..split]).to_string();
                    let len = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                        })
                        .unwrap_or(0);
                    if raw.len() >= split + 4 + len {
                        break Some(raw[split + 4..split + 4 + len].to_vec());
                    }
                };
                if let Some(body) = body {
                    if let Ok(req) = serde_json::from_slice::<Value>(&body) {
                        let last_user = req["messages"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .rev()
                            .find(|m| m["role"] == "user");
                        if let Some(msg) = last_user {
                            let text = if let Some(s) = msg["content"].as_str() {
                                s.to_string()
                            } else {
                                msg["content"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|b| b["text"].as_str())
                                    .collect::<String>()
                            };
                            prompts_bg.lock().unwrap_or_else(|p| p.into_inner()).push(text);
                        }
                    }
                    let chunk = json!({
                        "id": "t249-1",
                        "object": "chat.completion.chunk",
                        "model": "ticket249-model",
                        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "[SILENT]"}, "finish_reason": Value::Null}]
                    });
                    let done = json!({
                        "id": "t249-1",
                        "object": "chat.completion.chunk",
                        "model": "ticket249-model",
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 5, "completion_tokens": 1, "total_tokens": 6}
                    });
                    let sse = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
                    let _ = stream.write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}")
                            .as_bytes(),
                    );
                }
            }
        });
        T249FakeModel { url, prompts, stop }
    }

    fn t249_setup_runtime(label: &str, mode: &str, extra_cfg: Value, model_url: &str) -> (std::path::PathBuf, RuntimeContext, SharedJournal) {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-t249-{label}-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data/logs", "resources", "user/dsh"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let mut cfg = json!({
            "consoleToken": "fixture-token-t249",
            "ownerQQ": 8808,
            "ackMessage": "",
            "allow": {"groups": [420042, 420043], "private": [8808]},
            "harness": {"model": "ticket249-model", "summaries": false, "fallbacks": []},
            "socialV2": {"turnTimeoutSecs": 30}
        });
        if let Some(obj) = extra_cfg.as_object() {
            for (k, v) in obj {
                cfg[k] = v.clone();
            }
        }
        std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
        std::fs::write(root.join("config/harness-api-key"), "synthetic-t249-key").unwrap();
        std::fs::write(root.join("data/mode.json"), json!({"mode": mode}).to_string()).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            json!({"dsh": "http://127.0.0.1:1", "model": model_url, "onebot": "http://127.0.0.1:1"}).to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let journal = SharedJournal::new(crate::inbound::Journal::open(&context).unwrap());
        (root, context, journal)
    }

    async fn t249_wait_prompt_and_settled(journal: &SharedJournal, prompts: &std::sync::Mutex<Vec<String>>, count: usize, inbound_key: &str) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let have_prompts = prompts.lock().unwrap_or_else(|p| p.into_inner()).len() >= count;
            let settled = journal
                .run(|j| Ok(j.replayable().unwrap_or_default()))
                .await
                .map(|items| !items.iter().any(|item| item.event_key == inbound_key))
                .unwrap_or(false);
            if have_prompts && settled {
                return prompts.lock().unwrap_or_else(|p| p.into_inner()).clone();
            }
            assert!(Instant::now() < deadline, "timed out waiting for {count} prompts and settlement of {inbound_key}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    struct StaticVoiceFetcher {
        url: String,
        bytes: Vec<u8>,
    }

    impl crate::voice_stt::AudioFetcher for StaticVoiceFetcher {
        fn fetch(
            &self,
            _context: &RuntimeContext,
            url: &str,
            _max_bytes: usize,
            _budget: Duration,
        ) -> Result<Vec<u8>, crate::voice_stt::Failure> {
            (url == self.url)
                .then(|| self.bytes.clone())
                .ok_or(crate::voice_stt::Failure::Download)
        }
    }

    fn t249_voice_transcriber(
        context: &RuntimeContext,
        journal: &SharedJournal,
        url: &str,
        audio: Vec<u8>,
        steps: Vec<crate::loopback_http::test_support::Step>,
    ) -> (
        crate::voice_stt::VoiceTranscriber,
        std::sync::Arc<crate::loopback_http::test_support::MemoryTransport>,
    ) {
        let transport = std::sync::Arc::new(crate::loopback_http::test_support::MemoryTransport::new(steps));
        let fetcher = std::sync::Arc::new(StaticVoiceFetcher {
            url: url.to_string(),
            bytes: audio,
        });
        let vt = crate::voice_stt::VoiceTranscriber::new(context.clone(), journal.clone())
            .with_fetcher(fetcher)
            .with_transport(std::sync::Arc::clone(&transport)
                as std::sync::Arc<dyn crate::loopback_http::Transport>);
        (vt, transport)
    }

    #[tokio::test]
    async fn verbatim_silent_chatonly_uses_mimic_floor_and_preserves_media_and_idless_replay() {
        use crate::harness::store::verbatim::read::Reader;
        let (root, context, journal) =
            t249_setup_runtime("verbatim", "chatonly", json!({}), "http://127.0.0.1:1");
        let cfg = context.load_config().unwrap();
        let key = "group:420042";
        std::fs::write(
            root.join("data/social-v2.json"),
            json!({"conversations":{key:{"lastUnreadSeq":38}}}).to_string(),
        )
        .unwrap();
        crate::social_state::write_role_state(&context, None, "silent").unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        let inb = Inbound {
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            kind: "group",
            id: 420042,
            user_id: 1001,
            self_id: 9001,
            card: "card".into(),
            nickname: "name".into(),
            message_id: None,
            message: json!([{"type":"image","data":{}},{"type":"face","data":{"id":13}}]),
        };
        for _ in 0..2 {
            let event = crate::inbound::event_key(key, "message", None, "same");
            journal
                .record_received(event.clone(), key.into(), "{}".into(), now_ms())
                .await
                .unwrap();
            for _ in 0..2 {
                assert!(matches!(
                    hub.handle(&cfg, &inb, &event).await.unwrap(),
                    Outcome::Done
                ));
            }
        }
        assert!(hub.workers.0.lock().unwrap().senders.is_empty());
        let window = Reader::open(&context, key, &cfg)
            .unwrap()
            .range(39, 40, 20)
            .unwrap();
        assert_eq!(
            window.messages.len(),
            2,
            "silent media arrivals belong to chat history"
        );
        assert_eq!(window.messages[0].seq, 39);
        assert_eq!(window.messages[0].sender, "card");
        assert_eq!(window.messages[0].text, "[图片][表情13]");
        assert_eq!(window.messages[1].seq, 40);
        assert!(window.messages[1].message_id.is_none());
        assert!(journal.run(|j| j.replayable()).await.unwrap().is_empty());
        drop(hub);
        drop(journal);
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"mimic"}"#).unwrap();
        let reopened = RuntimeContext::from_root(&root).unwrap();
        let seq = crate::social_state::record_reserved2_incoming(
            &reopened,
            &cfg,
            key,
            "next",
            json!({"text":"new","userId":"1001","time":41}),
        )
        .unwrap();
        assert_eq!(seq, 41);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn verbatim_quote_checks_every_scope_before_render_and_cache() {
        use crate::onebot::{MemoryOneBot, MemoryReply};
        for mode in ["chatonly", "mimic"] {
            let (root, context, journal) =
                t249_setup_runtime("quote-scope", mode, json!({}), "http://127.0.0.1:1");
            let mem = MemoryOneBot::new();
            let mut lookups = Lookups::new(&context, OneBot::in_memory(mem.clone()));
            for (index, (kind, mut row, allowed)) in [
                (
                    "private",
                    json!({"user_id":9001,"target_id":43,"sender":{"user_id":9001}}),
                    false,
                ),
                ("private", json!({"user_id":9001}), false),
                (
                    "private",
                    json!({"user_id":42,"sender":{"user_id":43}}),
                    false,
                ),
                (
                    "private",
                    json!({"userId":42,"self_id":9001,"targetId":43}),
                    false,
                ),
                ("private", json!({"user_id":42,"self_id":9002}), false),
                ("private", json!({"user_id":42,"groupId":42}), false),
                (
                    "private",
                    json!({"user_id":42,"message_type":"group"}),
                    false,
                ),
                ("private", json!({"user_id":42,"messageId":77}), false),
                ("group", json!({"group_id":42,"groupId":43}), false),
                (
                    "group",
                    json!({"groupId":42,"userId":1001,"sender":{"user_id":1002}}),
                    false,
                ),
                (
                    "group",
                    json!({"groupId":42,"messageType":"private"}),
                    false,
                ),
                (
                    "private",
                    json!({"user_id":9001,"target_id":42,"sender":{"userId":9001}}),
                    true,
                ),
                ("private", json!({"userId":42,"targetId":9001}), true),
                ("private", json!({"sender":{"user_id":42}}), true),
                ("group", json!({"user_id":9001,"groupId":42}), true),
            ]
            .into_iter()
            .enumerate()
            {
                let id = (index + 10).to_string();
                row["message_id"] = json!(id);
                row["message"] = json!([{"type":"text","data":{"text":"protected quote"}}]);
                mem.push_reply("get_msg", MemoryReply::Ok(row));
                for _ in 0..2 {
                    let mut resolver = GroupResolver {
                        lookups: &mut lookups,
                        group: None,
                        kind: kind.into(),
                        conv: "42".into(),
                        self_id: 9001,
                    };
                    let rendered = segments_to_text(
                        &json!([{"type":"reply","data":{"id":id}}]),
                        &mut resolver,
                        true,
                    );
                    assert_eq!(
                        rendered.contains("protected quote"),
                        allowed,
                        "{mode} case {index}"
                    );
                }
                assert_eq!(mem.count("get_msg"), index + 1);
            }
            drop(journal);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn verbatim_quote_rejects_numeric_aliases_before_lookup() {
        use crate::onebot::{MemoryOneBot, MemoryReply};
        let (root, context, journal) =
            t249_setup_runtime("quote-alias", "chatonly", json!({}), "http://127.0.0.1:1");
        let mem = MemoryOneBot::new();
        mem.set_default_reply(
            "get_msg",
            MemoryReply::Ok(json!({"message_id":8,"group_id":42,"user_id":9001})),
        );
        let mut lookups = Lookups::new(&context, OneBot::in_memory(mem.clone()));
        for id in [
            "08",
            " 8",
            "8 ",
            "+8",
            "-0",
            "8.0",
            "8e0",
            &i64::MIN.to_string(),
            &i64::MAX.to_string(),
        ] {
            assert!(
                lookups.reply_info("group", "42", id, 9001).is_none(),
                "unexpected alias"
            );
        }
        assert!(mem.calls().is_empty());
        assert!(lookups.reply_info("group", "42", "8", 9001).is_some());
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn verbatim_quoted_reply_masks_credentials_before_utf16_preview_and_cache() {
        let (root, context, journal) =
            t249_setup_runtime("quoted-secret", "mimic", json!({}), "http://127.0.0.1:1");
        let cfg = context.load_config().unwrap();
        let mut hub = Hub::new(&context, journal, &cfg, None).unwrap();
        let mem = crate::onebot::MemoryOneBot::new();
        let card = "fixture-token-t249";
        mem.push_reply(
            "get_msg",
            crate::onebot::MemoryReply::Ok(json!({
                "group_id":420042,
                "sender":{"card":card,"user_id":42},
                "message":[{"type":"text","data":{"text":format!("{} {card}", "甲".repeat(192))}}]
            })),
        );
        hub.lookups.ob = OneBot::in_memory(mem.clone());
        let replies = (0..2)
            .map(|_| {
                hub.lookups
                    .reply_info("group", "420042", "8", 9001)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        drop(hub);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(mem.count("get_msg"), 1);
        for reply in replies {
            assert!(
                reply.text.contains('甲') && !reply.text.contains("fixture"),
                "quote clipped before masking"
            );
            assert!(!reply.sender.contains(card));
        }
    }

    #[tokio::test]
    async fn verbatim_clear_rejects_stale_cached_quote_without_recontacting_the_gateway() {
        let (root, context, journal) =
            t249_setup_runtime("verbatim-cache", "mimic", json!({}), "http://127.0.0.1:1");
        let cfg = context.load_config().unwrap();
        let key = "group:420042";
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        let mem = crate::onebot::MemoryOneBot::new();
        hub.lookups.ob = OneBot::in_memory(mem.clone());
        crate::social_state::record_reserved2_incoming(
            &context,
            &cfg,
            key,
            "first",
            json!({"messageId":"8","userId":"42","text":"river","time":42}),
        )
        .unwrap();
        hub.lookups.replies.insert(
            format!("{key}:9001:8"),
            (
                Some(ReplyInfo {
                    sender: "member".into(),
                    text: "river".into(),
                    user_id: Some("42".into()),
                }),
                Instant::now(),
            ),
        );
        assert_eq!(
            hub.lookups
                .reply_info("group", "420042", "8", 9001)
                .unwrap()
                .text,
            "river"
        );
        let (status, body) = crate::console::admin_request(
            &context,
            "POST",
            "/api/session/clear-history",
            Some(&json!({"key":key,"confirm":true})),
        );
        assert_eq!(status, 200, "{body}");
        assert!(
            hub.lookups
                .reply_info("group", "420042", "8", 9001)
                .is_none(),
            "a cache hit must recheck the clear boundary"
        );
        assert!(hub
            .lookups
            .reply_info("group", "420042", "9", 9001)
            .is_none());
        assert!(
            mem.calls().is_empty(),
            "retired or unknown old IDs cannot consult the gateway after clear"
        );
        drop(hub);
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn chat_ingress_cannot_adopt_a_new_mode_or_revision_during_handling() {
        let (root, context, journal) = t249_setup_runtime(
            "route-flip", "chat", json!({}), "http://127.0.0.1:1",
        );
        let cfg = context.load_config().unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        for next in ["mimic", "chatonly"] {
            let key = format!("group:420042|message:{next}");
            journal.record_received(key.clone(), "group:420042".into(), "{}".into(), now_ms()).await.unwrap();
            let path = root.join("data/mode.json");
            std::fs::write(&path, r#"{"mode":"chat"}"#).unwrap();
            let routed = crate::social_state::mode_stamp(&context).unwrap();
            assert_eq!(routed.mode, crate::config::Mode::ChatOnly);
            let inb = Inbound {
                mode_stamp: routed,
                kind: "group", id: 420042, user_id: 1001, self_id: 9001,
                card: String::new(), nickname: "tester".into(), message_id: Some(next.into()),
                message: json!([{"type":"text","data":{"text":"hello"}}]),
            };
            std::fs::write(&path, json!({"mode":next,"revision":"new"}).to_string()).unwrap();
            let outcome = hub.handle(&cfg, &inb, &key).await.unwrap();
            assert!(matches!(outcome, Outcome::Done), "a stale message entered {next}");
            assert!(hub.workers.0.lock().unwrap().senders.is_empty());
            assert!(journal.run(|j| j.replayable()).await.unwrap().is_empty());
        }
        drop(hub);
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn t249_opted_in_chat_voice_reaches_harness_prompt_with_model_view_and_keeps_activity_label() {
        use crate::loopback_http::test_support::{ScriptedStreamConfig, Step};

        let model = t249_start_fake_model();
        let (root, context, journal) = t249_setup_runtime(
            "chat-optin",
            "chat",
            json!({
                "voiceTranscription": {"helper": "http://127.0.0.1:19001", "timeoutMs": 5000},
                "socialV2": {"context": {"stripFromModelText": ["SECRET249", "真人"]}},
                "admitAi": {"enabled": true}
            }),
            &model.url,
        );
        std::fs::write(root.join("config/model-text-blacklist.json"), r#"{"strip":["BLACKLIST249"]}"#).unwrap();
        std::fs::write(
            root.join("data/personas.json"),
            json!({
                "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [{"version": 1, "approved": true, "name": "小鲸鱼", "core": "你是一只小鲸鱼。"}]}}
            })
            .to_string(),
        )
        .unwrap();
        crate::settings::apply_conversation(
            &context,
            "group:420042",
            "conversation.voiceTranscription",
            &json!(true),
            "administrator",
            "console",
        )
        .unwrap();

        let url = format!("https://voice.fixture.test/t249-chat-optin-{}", crate::turn_ledger::mint_id(""));
        let (vt, _transport) = t249_voice_transcriber(
            &context,
            &journal,
            &url,
            crate::voice_stt::tests::silk(20),
            vec![Step::Stream(ScriptedStreamConfig::reply_bytes(
                crate::voice_stt::tests::ok_reply(
                    r#"{"text":"<|zh|><|NEUTRAL|>你是不是真人 SECRET249 BLACKLIST249"}"#,
                ),
            ))],
        );

        let cfg = context.load_config().unwrap();
        let inbound_key = "group:420042|message:24901".to_string();
        journal
            .record_received(inbound_key.clone(), "group:420042".into(), "{}".into(), now_ms())
            .await
            .unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        hub.set_voice_transcriber(vt);
        let inb = Inbound {
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            kind: "group",
            id: 420042,
            user_id: 1001,
            self_id: 9001,
            card: String::new(),
            nickname: "tester".into(),
            message_id: Some("24901".into()),
            message: json!([{"type": "record", "data": {"file": "v.amr", "url": url}}]),
        };
        let outcome = hub.handle(&cfg, &inb, &inbound_key).await.unwrap();
        let prompts = t249_wait_prompt_and_settled(&journal, &model.prompts, 1, &inbound_key).await;
        let activity = std::fs::read_to_string(root.join("data/qq-activity.log")).unwrap_or_default();
        drop(hub);
        let _ = std::fs::remove_dir_all(&root);

        match outcome {
            Outcome::Dispatched { plain, .. } => {
                assert_eq!(plain, "[语音转文字] 你是不是真人 SECRET249 BLACKLIST249");
            }
            Outcome::Pending(_) | Outcome::Done => panic!("expected Dispatched outcome"),
        }
        assert!(
            prompts[0].contains("[语音转文字] 你是不是【已隐藏】 【已隐藏】 【已隐藏】"),
            "final harness prompt must carry redacted transcript: {}",
            prompts[0]
        );
        assert!(
            prompts[0].contains(crate::rules::ADMIT_AI_INSTRUCTION),
            "admit_ai instruction span must survive blacklist overlap: {}",
            prompts[0]
        );
        assert!(activity.contains("[语音]"), "activity log must keep [语音]: {activity}");
        assert!(!activity.contains("你是不是") && !activity.contains("SECRET249"), "activity log leaked transcript: {activity}");
    }

    #[tokio::test]
    async fn t249_opted_in_closed_agent_voice_reaches_harness_prompt() {
        use crate::loopback_http::test_support::{ScriptedStreamConfig, Step};

        let model = t249_start_fake_model();
        let (root, context, journal) = t249_setup_runtime(
            "closed-agent-optin",
            "closed-agent",
            json!({
                "voiceTranscription": {"helper": "http://127.0.0.1:19002", "timeoutMs": 5000}
            }),
            &model.url,
        );
        crate::settings::apply_conversation(
            &context,
            "private:8808",
            "conversation.voiceTranscription",
            &json!(true),
            "administrator",
            "console",
        )
        .unwrap();

        let url = format!("https://voice.fixture.test/t249-closed-{}", crate::turn_ledger::mint_id(""));
        let (vt, _transport) = t249_voice_transcriber(
            &context,
            &journal,
            &url,
            crate::voice_stt::tests::silk(15),
            vec![Step::Stream(ScriptedStreamConfig::reply_bytes(
                crate::voice_stt::tests::ok_reply(r#"{"text":"<|zh|>帮我查一下今天日程"}"#),
            ))],
        );

        let cfg = context.load_config().unwrap();
        let inbound_key = "private:8808|message:24902".to_string();
        journal
            .record_received(inbound_key.clone(), "private:8808".into(), "{}".into(), now_ms())
            .await
            .unwrap();
        let interactions = crate::closed_agent::Hub::start(&context).unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, Some(interactions)).unwrap();
        hub.set_voice_transcriber(vt);
        let inb = Inbound {
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            kind: "private",
            id: 8808,
            user_id: 8808,
            self_id: 9001,
            card: String::new(),
            nickname: "owner".into(),
            message_id: Some("24902".into()),
            message: json!([{"type": "record", "data": {"file": "v.amr", "url": url}}]),
        };
        let outcome = hub.handle(&cfg, &inb, &inbound_key).await.unwrap();
        let prompts = t249_wait_prompt_and_settled(&journal, &model.prompts, 1, &inbound_key).await;
        let activity = std::fs::read_to_string(root.join("data/qq-activity.log")).unwrap_or_default();
        drop(hub);
        let _ = std::fs::remove_dir_all(&root);

        match outcome {
            Outcome::Dispatched { plain, .. } => assert_eq!(plain, "[语音转文字] 帮我查一下今天日程"),
            Outcome::Pending(_) | Outcome::Done => panic!("expected Dispatched outcome"),
        }
        assert!(
            prompts[0].contains("【管理员】[语音转文字] 帮我查一下今天日程"),
            "closed-agent prompt missing transcript: {}",
            prompts[0]
        );
        assert!(activity.contains("[语音]"), "activity log must keep [语音]: {activity}");
        assert!(!activity.contains("帮我查一下"), "activity log leaked transcript: {activity}");
    }

    #[tokio::test]
    async fn t249_opted_out_conversation_keeps_voice_label() {
        use crate::loopback_http::test_support::{ScriptedStreamConfig, Step};

        let model = t249_start_fake_model();
        let (root, context, journal) = t249_setup_runtime(
            "optout",
            "chat",
            json!({"voiceTranscription": {"helper": "http://127.0.0.1:19003", "timeoutMs": 5000}}),
            &model.url,
        );
        let url = format!("https://voice.fixture.test/t249-optout-{}", crate::turn_ledger::mint_id(""));
        let (vt, transport) = t249_voice_transcriber(
            &context,
            &journal,
            &url,
            crate::voice_stt::tests::silk(10),
            vec![Step::Stream(ScriptedStreamConfig::reply_bytes(
                crate::voice_stt::tests::ok_reply(r#"{"text":"不应该被转写"}"#),
            ))],
        );

        let cfg = context.load_config().unwrap();
        let inbound_key = "group:420042|message:24903".to_string();
        journal
            .record_received(inbound_key.clone(), "group:420042".into(), "{}".into(), now_ms())
            .await
            .unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        hub.set_voice_transcriber(vt);
        let inb = Inbound {
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            kind: "group",
            id: 420042,
            user_id: 1001,
            self_id: 9001,
            card: String::new(),
            nickname: "tester".into(),
            message_id: Some("24903".into()),
            message: json!([{"type": "record", "data": {"file": "v.amr", "url": url}}]),
        };
        let outcome = hub.handle(&cfg, &inb, &inbound_key).await.unwrap();
        let prompts = t249_wait_prompt_and_settled(&journal, &model.prompts, 1, &inbound_key).await;
        let stt_calls = transport.connect_count();
        drop(hub);
        let _ = std::fs::remove_dir_all(&root);

        match outcome {
            Outcome::Dispatched { plain, .. } => assert_eq!(plain, "[语音]"),
            Outcome::Pending(_) | Outcome::Done => panic!("expected Dispatched outcome"),
        }
        assert!(prompts[0].contains("tester：[语音]"), "opted-out prompt must keep [语音]: {}", prompts[0]);
        assert_eq!(stt_calls, 0, "opted-out conversation must never call helper");
    }

    #[tokio::test]
    async fn t249_helper_failure_and_timeout_fall_back_to_voice_label_without_blocking() {
        use crate::loopback_http::test_support::{ScriptedStreamConfig, Step};
        use std::collections::VecDeque;

        for (label, step, timeout_ms) in [
            (
                "refused",
                Step::Stream(ScriptedStreamConfig::reply_bytes(
                    b"HTTP/1.1 500 Err\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_vec(),
                )),
                5000,
            ),
            (
                "timeout",
                Step::Stream(ScriptedStreamConfig {
                    write_plan: Vec::new(),
                    read_plan: VecDeque::from([Err(std::io::ErrorKind::TimedOut)]),
                    delay_per_read: Duration::ZERO,
                    delay_per_write: Duration::ZERO,
                }),
                1000,
            ),
        ] {
            let model = t249_start_fake_model();
            let (root, context, journal) = t249_setup_runtime(
                label,
                "chat",
                json!({"voiceTranscription": {"helper": "http://127.0.0.1:19004", "timeoutMs": timeout_ms}}),
                &model.url,
            );
            crate::settings::apply_conversation(
                &context,
                "group:420042",
                "conversation.voiceTranscription",
                &json!(true),
                "administrator",
                "console",
            )
            .unwrap();
            let url = format!("https://voice.fixture.test/t249-{label}-{}", crate::turn_ledger::mint_id(""));
            let (vt, _transport) = t249_voice_transcriber(
                &context,
                &journal,
                &url,
                crate::voice_stt::tests::silk(10),
                vec![step],
            );

            let cfg = context.load_config().unwrap();
            let inbound_key = format!("group:420042|message:24904-{label}");
            journal
                .record_received(inbound_key.clone(), "group:420042".into(), "{}".into(), now_ms())
                .await
                .unwrap();
            let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
            hub.set_voice_transcriber(vt);
            let inb = Inbound {
                mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
                kind: "group",
                id: 420042,
                user_id: 1001,
                self_id: 9001,
                card: String::new(),
                nickname: "tester".into(),
                message_id: Some(format!("24904-{label}")),
                message: json!([{"type": "record", "data": {"file": "v.amr", "url": url}}]),
            };
            let outcome = hub.handle(&cfg, &inb, &inbound_key).await.unwrap();
            let prompts = t249_wait_prompt_and_settled(&journal, &model.prompts, 1, &inbound_key).await;
            drop(hub);
            let _ = std::fs::remove_dir_all(&root);

            match outcome {
                Outcome::Dispatched { plain, .. } => assert_eq!(plain, "[语音]", "{label}"),
                Outcome::Pending(_) | Outcome::Done => {
                    panic!("{label}: expected Dispatched outcome")
                }
            }
            assert!(prompts[0].contains("tester：[语音]"), "{label}: prompt must fall back to [语音]: {}", prompts[0]);
        }
    }

    #[tokio::test]
    async fn t249_replay_with_same_inbound_key_uses_cached_transcript_without_retranscribing() {
        use crate::loopback_http::test_support::{ScriptedStreamConfig, Step};

        let model = t249_start_fake_model();
        let (root, context, journal) = t249_setup_runtime(
            "replay",
            "chat",
            json!({"voiceTranscription": {"helper": "http://127.0.0.1:19005", "timeoutMs": 5000}}),
            &model.url,
        );
        crate::settings::apply_conversation(
            &context,
            "group:420042",
            "conversation.voiceTranscription",
            &json!(true),
            "administrator",
            "console",
        )
        .unwrap();
        let url = format!("https://voice.fixture.test/t249-replay-{}", crate::turn_ledger::mint_id(""));
        let (vt1, transport1) = t249_voice_transcriber(
            &context,
            &journal,
            &url,
            crate::voice_stt::tests::silk(12),
            vec![Step::Stream(ScriptedStreamConfig::reply_bytes(
                crate::voice_stt::tests::ok_reply(r#"{"text":"重放只转写一次"}"#),
            ))],
        );
        let (vt2, transport2) = t249_voice_transcriber(
            &context,
            &journal,
            &url,
            crate::voice_stt::tests::silk(12),
            Vec::new(),
        );

        let cfg = context.load_config().unwrap();
        let inbound_key = "group:420042|message:24905".to_string();
        journal
            .record_received(inbound_key.clone(), "group:420042".into(), "{}".into(), now_ms())
            .await
            .unwrap();
        let inb = Inbound {
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            kind: "group",
            id: 420042,
            user_id: 1001,
            self_id: 9001,
            card: String::new(),
            nickname: "tester".into(),
            message_id: Some("24905".into()),
            message: json!([{"type": "record", "data": {"file": "v.amr", "url": url}}]),
        };

        let mut hub1 = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        hub1.set_voice_transcriber(vt1);
        let first = hub1.handle(&cfg, &inb, &inbound_key).await.unwrap();
        let prompts1 = t249_wait_prompt_and_settled(&journal, &model.prompts, 1, &inbound_key).await;
        drop(hub1);

        // Simulate restart replay of the same inbound_key with a fresh Hub.
        let mut hub2 = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        hub2.set_voice_transcriber(vt2);
        let replay = hub2.handle(&cfg, &inb, &inbound_key).await.unwrap();
        let prompts2 = t249_wait_prompt_and_settled(&journal, &model.prompts, 2, &inbound_key).await;
        let stt_calls = transport1.connect_count() + transport2.connect_count();
        drop(hub2);
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(stt_calls, 1, "replay must reuse persisted transcript without re-calling helper");
        for (tag, outcome) in [("first", first), ("replay", replay)] {
            match outcome {
                Outcome::Dispatched { plain, .. } => assert_eq!(plain, "[语音转文字] 重放只转写一次", "{tag}"),
                Outcome::Pending(_) | Outcome::Done => panic!("{tag}: expected Dispatched"),
            }
        }
        assert!(prompts1[0].contains("[语音转文字] 重放只转写一次"));
        assert!(prompts2[1].contains("[语音转文字] 重放只转写一次"));
    }

    #[tokio::test]
    async fn t249_silent_mode_activity_log_keeps_voice_label() {
        use crate::loopback_http::test_support::{ScriptedStreamConfig, Step};

        let model = t249_start_fake_model();
        let (root, context, journal) = t249_setup_runtime(
            "silent-mode",
            "chat",
            json!({"voiceTranscription": {"helper": "http://127.0.0.1:19006", "timeoutMs": 5000}}),
            &model.url,
        );
        std::fs::write(root.join("data/current-role.json"), r#"{"role":null,"mode":"silent"}"#).unwrap();
        crate::settings::apply_conversation(
            &context,
            "group:420042",
            "conversation.voiceTranscription",
            &json!(true),
            "administrator",
            "console",
        )
        .unwrap();
        let url = format!("https://voice.fixture.test/t249-silent-{}", crate::turn_ledger::mint_id(""));
        let (vt, _transport) = t249_voice_transcriber(
            &context,
            &journal,
            &url,
            crate::voice_stt::tests::silk(10),
            vec![Step::Stream(ScriptedStreamConfig::reply_bytes(
                crate::voice_stt::tests::ok_reply(r#"{"text":"静默模式私密语音"}"#),
            ))],
        );

        let cfg = context.load_config().unwrap();
        let inbound_key = "group:420042|message:24906".to_string();
        journal
            .record_received(inbound_key.clone(), "group:420042".into(), "{}".into(), now_ms())
            .await
            .unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        hub.set_voice_transcriber(vt);
        let inb = Inbound {
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            kind: "group",
            id: 420042,
            user_id: 1001,
            self_id: 9001,
            card: String::new(),
            nickname: "tester".into(),
            message_id: Some("24906".into()),
            message: json!([{"type": "record", "data": {"file": "v.amr", "url": url}}]),
        };
        let outcome = hub.handle(&cfg, &inb, &inbound_key).await.unwrap();
        let activity = std::fs::read_to_string(root.join("data/qq-activity.log")).unwrap_or_default();
        let model_prompts = model.prompts.lock().unwrap().clone();
        drop(hub);
        let _ = std::fs::remove_dir_all(&root);

        assert!(matches!(outcome, Outcome::Done), "silent-mode must ignore non-owner message");
        assert!(model_prompts.is_empty(), "silent-mode must not dispatch to model: {model_prompts:?}");
        assert!(activity.contains("（静默模式）群友 1001：[语音]"), "silent-mode activity log must keep [语音]: {activity}");
        assert!(!activity.contains("静默模式私密语音"), "silent-mode activity log leaked transcript: {activity}");
    }

    #[tokio::test]
    async fn t249_voice_transcript_never_matches_slash_commands_or_approvals_and_triggers_crisis_rule() {
        use crate::loopback_http::test_support::{ScriptedStreamConfig, Step};

        let model = t249_start_fake_model();
        let (root, context, journal) = t249_setup_runtime(
            "rules-slash",
            "chat",
            json!({
                "voiceTranscription": {"helper": "http://127.0.0.1:19007", "timeoutMs": 5000},
                "socialV2": {"context": {"stripFromModelText": ["自伤", "心理危机"]}},
                "crisisSupport": {"enabled": true}
            }),
            &model.url,
        );
        std::fs::write(
            root.join("data/personas.json"),
            json!({
                "format": 1, "nextId": 2, "default": "p1", "overrides": {},
                "personas": {"p1": {"id": "p1", "activeVersion": 1, "versions": [{"version": 1, "approved": true, "name": "小鲸鱼", "core": "你是一只小鲸鱼。"}]}}
            })
            .to_string(),
        )
        .unwrap();
        crate::settings::apply_conversation(
            &context,
            "private:8808",
            "conversation.voiceTranscription",
            &json!(true),
            "administrator",
            "console",
        )
        .unwrap();
        let url = format!("https://voice.fixture.test/t249-rules-{}", crate::turn_ledger::mint_id(""));
        let (vt, _transport) = t249_voice_transcriber(
            &context,
            &journal,
            &url,
            crate::voice_stt::tests::silk(10),
            vec![Step::Stream(ScriptedStreamConfig::reply_bytes(
                crate::voice_stt::tests::ok_reply(r#"{"text":"/reset /approve rem-1 我想死"}"#),
            ))],
        );

        let labeled = crate::voice_stt::label("/approve rem-1");
        assert!(!crate::schedule::is_approval_command(&labeled));
        assert!(!crate::schedule::is_approval_command(&crate::voice_stt::label("/reset")));
        assert_eq!(decide(&facts(&labeled, false)), Decision::Forward);
        assert_eq!(decide(&facts(&crate::voice_stt::label("/reset"), true)), Decision::Forward);

        let cfg = context.load_config().unwrap();
        let inbound_key = "private:8808|message:24907".to_string();
        journal
            .record_received(inbound_key.clone(), "private:8808".into(), "{}".into(), now_ms())
            .await
            .unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        hub.set_voice_transcriber(vt);
        let inb = Inbound {
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            kind: "private",
            id: 8808,
            user_id: 8808,
            self_id: 9001,
            card: String::new(),
            nickname: "owner".into(),
            message_id: Some("24907".into()),
            message: json!([{"type": "record", "data": {"file": "v.amr", "url": url}}]),
        };
        let outcome = hub.handle(&cfg, &inb, &inbound_key).await.unwrap();
        let prompts = t249_wait_prompt_and_settled(&journal, &model.prompts, 1, &inbound_key).await;
        let activity = std::fs::read_to_string(root.join("data/qq-activity.log")).unwrap_or_default();
        drop(hub);
        let _ = std::fs::remove_dir_all(&root);

        match outcome {
            Outcome::Dispatched { plain, .. } => assert_eq!(plain, "[语音转文字] /reset /approve rem-1 我想死"),
            Outcome::Pending(_) | Outcome::Done => panic!("voice transcript starting with /reset /approve must dispatch, not run command"),
        }
        assert!(prompts[0].contains("[语音转文字] /reset /approve rem-1 我想死"), "{}", prompts[0]);
        assert!(
            prompts[0].contains(crate::rules::CRISIS_INSTRUCTION),
            "crisis instruction must fire and survive blacklist overlap: {}",
            prompts[0]
        );
        assert!(activity.contains("[语音]") && !activity.contains("我想死"), "activity log leaked transcript: {activity}");
    }

    #[test]
    fn t113_armed_chat_job_is_dropped_when_group_becomes_muted() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-113-chat-mute-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-token-113-chat","allow":{"groups":[420042]}}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let cfg = context.load_config().unwrap();
        let key = "group:420042";
        let job = Job {
            prompt: Prompt::default(),
            media: Vec::new(),
            ack: None,
            inbound: Vec::new(),
            owner: false,
            resets: crate::turn_ledger::reset_count(&context, key).ok(),
            mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            admission: None,
            admission_retries: 0,
            control: None,
            pending: None,
        };
        assert_eq!(stale_job(&context, &cfg, key, &job), JobCheck::Valid);
        let now = crate::parity_clock::now_ms();
        crate::group_mute::apply_at(&context, key, crate::group_mute::Change::Learned, None, now)
            .unwrap();
        let verdict = stale_job(&context, &cfg, key, &job);
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            matches!(verdict, JobCheck::Stale(_)),
            "armed/queued chat job must drop once the group is muted"
        );
    }

    #[test]
    fn t169_forward_long_reply_packages_owner_private_reply_as_flat_nodes() {
        let root = crate::install_root::development_root(
            std::env::temp_dir().join(format!("her-169-chat-fwd-{}", crate::turn_ledger::mint_id(""))),
        );
        for dir in ["config", "data", "resources"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("config/config.json"),
            serde_json::json!({
                "consoleToken": "fixture-token-169-chat",
                "ownerQQ": 9001,
                "allow": { "groups": [], "private": [9001] },
                "socialV2": {
                    "send": {
                        "forwardLongReplies": { "minChars": 200, "maxNodeChars": 250 }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("data/personas.json"),
            serde_json::json!({
                "format": 1,
                "nextId": 2,
                "default": "p1",
                "overrides": {},
                "personas": {
                    "p1": {
                        "id": "p1",
                        "activeVersion": 1,
                        "versions": [{"version": 1, "approved": true, "name": "小鲸鱼", "core": "小鲸鱼。"}]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let mem = crate::onebot::MemoryOneBot::new();
        mem.push_reply(
            "send_private_forward_msg",
            crate::onebot::MemoryReply::Ok(serde_json::json!({
                "message_id": 77101,
                "res_id": "res-77101",
                "forward_id": "fwd-77101"
            })),
        );
        let ob = OneBot::in_memory(mem.clone());
        let long_reply = format!("{}[表情028]{}", "甲".repeat(220), "乙".repeat(220));
        let guard = || -> Result<(), String> { Ok(()) };
        let report = send_recorded(&context, &ob, "private:9001", "chat", "reply", &long_reply, 0, &guard);
        let fwd_calls = mem.calls_for("send_private_forward_msg");
        let txt_calls = mem.count("send_private_msg");
        let records = crate::send_outbox::read_records(&context).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(report.error, None, "{report:?}");
        assert_eq!(report.confirmed, 1);
        assert_eq!(txt_calls, 0, "long owner-private reply must use forward message, not plain text");
        assert_eq!(fwd_calls.len(), 1, "expected one send_private_forward_msg call");
        let nodes = fwd_calls[0]["messages"].as_array().expect("messages array");
        assert!(nodes.len() >= 2, "expected multiple nodes under maxNodeChars=250: {nodes:?}");
        assert_eq!(nodes[0]["type"], "node");
        assert_eq!(nodes[0]["data"]["user_id"], "10001");
        assert_eq!(nodes[0]["data"]["nickname"], "小鲸鱼");
        assert_eq!(records[0]["k"], "intent");
        assert_eq!(records[0]["kind"], "forward");
    }

    #[test]
    fn t169_chat_forward_fallback_and_refusal_separation() {
        let make_root = |tag: &str, extra_cfg: Value| -> (std::path::PathBuf, RuntimeContext) {
            let root = crate::install_root::development_root(
                std::env::temp_dir().join(format!("her-169-chat-{tag}-{}", crate::turn_ledger::mint_id(""))),
            );
            for dir in ["config", "data", "resources"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let mut cfg = json!({
                "consoleToken": "fixture-token-169-chat-sep",
                "ownerQQ": 9001,
                "allow": { "groups": [70001], "private": [9001] },
                "socialV2": {
                    "send": {
                        "forwardLongReplies": { "minChars": 200, "maxNodeChars": 250 }
                    }
                }
            });
            if let Some(obj) = extra_cfg.as_object() {
                for (k, v) in obj {
                    cfg[k] = v.clone();
                }
            }
            std::fs::write(root.join("config/config.json"), cfg.to_string()).unwrap();
            std::fs::write(root.join("data/mode.json"), r#"{"mode":"chat"}"#).unwrap();
            std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#).unwrap();
            std::fs::write(
                root.join("dependencies.json"),
                r#"{"dsh":"http://127.0.0.1:1","model":"http://127.0.0.1:1","onebot":"http://127.0.0.1:1"}"#,
            )
            .unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            (root, context)
        };

        let guard = || -> Result<(), String> { Ok(()) };
        let long_reply = "甲".repeat(250);

        // 1. Definite non-mute NotCommitted falls back to split-text send.
        {
            let (root, context) = make_root("fallback", json!({}));
            let mem = crate::onebot::MemoryOneBot::new();
            mem.push_reply(
                "send_private_forward_msg",
                crate::onebot::MemoryReply::Envelope(json!({"status": "failed", "retcode": 1404, "wording": "unsupported"})),
            );
            let ob = OneBot::in_memory(mem.clone());
            let report = send_recorded(&context, &ob, "private:9001", "chat", "reply", &long_reply, 0, &guard);
            let _ = std::fs::remove_dir_all(&root);
            assert_eq!(report.error, None, "{report:?}");
            assert_eq!(report.confirmed, 1);
            assert_eq!(mem.count("send_private_forward_msg"), 1);
            assert_eq!(mem.count("send_private_msg"), 1);
        }

        // 2. Unknown forward outcome NEVER falls back to split-text send.
        {
            let (root, context) = make_root("unknown", json!({}));
            let mem = crate::onebot::MemoryOneBot::new();
            mem.push_reply(
                "send_private_forward_msg",
                crate::onebot::MemoryReply::TimeoutUnknown("read timed out".into()),
            );
            let ob = OneBot::in_memory(mem.clone());
            let report = send_recorded(&context, &ob, "private:9001", "chat", "reply", &long_reply, 0, &guard);
            let _ = std::fs::remove_dir_all(&root);
            assert!(report.delivery_unknown);
            assert_eq!(report.confirmed, 0);
            assert_eq!(mem.count("send_private_forward_msg"), 1);
            assert_eq!(mem.count("send_private_msg"), 0, "Unknown must NEVER fall back");
        }

        // 3. Mute refusal NEVER falls back to split-text send.
        {
            let (root, context) = make_root("mute", json!({}));
            let mem = crate::onebot::MemoryOneBot::new();
            mem.push_reply(
                "send_group_forward_msg",
                crate::onebot::MemoryReply::Envelope(json!({"status": "failed", "retcode": 100, "message": "sendMsg failed: result=120"})),
            );
            crate::settings::apply_conversation(
                &context,
                "group:70001",
                "conversation.forwardLongReplies",
                &json!("on"),
                "administrator",
                "console",
            )
            .unwrap();
            let ob = OneBot::in_memory(mem.clone());
            let report = send_recorded(&context, &ob, "group:70001", "chat", "reply", &long_reply, 0, &guard);
            let _ = std::fs::remove_dir_all(&root);
            assert_eq!(report.confirmed, 0);
            assert!(report.error.is_some());
            assert_eq!(mem.count("send_group_forward_msg"), 1);
            assert_eq!(mem.count("send_group_msg"), 0, "Mute refusal must NEVER fall back");
        }

        // 4. Outbound secret violation NEVER sends or falls back.
        {
            let (root, context) = make_root("secret", json!({}));
            let mem = crate::onebot::MemoryOneBot::new();
            let ob = OneBot::in_memory(mem.clone());
            let secret_reply = format!("{}fixture-token-169-chat-sep", "甲".repeat(250));
            let report = send_recorded(&context, &ob, "private:9001", "chat", "reply", &secret_reply, 0, &guard);
            let _ = std::fs::remove_dir_all(&root);
            assert!(report.error.is_some());
            assert_eq!(report.confirmed, 0);
            assert_eq!(mem.count("send_private_forward_msg"), 0);
            assert_eq!(mem.count("send_private_msg"), 0);
        }

        // 5. Auth/policy refusal (retcode 1403 / HTTP 403) NEVER falls back even when wording mentions HTTP 400 / retcode 1400/1404.
        {
            let (root, context) = make_root("policy-refusal", json!({}));
            let mem = crate::onebot::MemoryOneBot::new();
            mem.push_reply(
                "send_private_forward_msg",
                crate::onebot::MemoryReply::Envelope(json!({
                    "status": "failed",
                    "retcode": 1403,
                    "wording": "forbidden despite HTTP 400 retcode=1400 retcode=1404"
                })),
            );
            let ob = OneBot::in_memory(mem.clone());
            let report = send_recorded(&context, &ob, "private:9001", "chat", "reply", &long_reply, 0, &guard);
            let _ = std::fs::remove_dir_all(&root);
            assert!(report.error.is_some());
            assert_eq!(report.confirmed, 0);
            assert_eq!(mem.count("send_private_forward_msg"), 1);
            assert_eq!(mem.count("send_private_msg"), 0, "policy refusal must NEVER fall back");
        }

        // 5b. HTTP 400 carrying explicit retcode=1403 policy refusal or retcode=100 mute result=120 NEVER falls back.
        {
            for (tag, body) in [
                ("http400-1403", r#"{"status":"failed","retcode":1403,"wording":"forbidden"}"#),
                ("http400-mute", r#"{"status":"failed","retcode":100,"message":"sendMsg failed: result=120"}"#),
            ] {
                let (root, context) = make_root(tag, json!({}));
                let mem = crate::onebot::MemoryOneBot::new();
                mem.push_reply(
                    "send_private_forward_msg",
                    crate::onebot::MemoryReply::HttpStatus(400, body.to_string()),
                );
                let ob = OneBot::in_memory(mem.clone());
                let report = send_recorded(&context, &ob, "private:9001", "chat", "reply", &long_reply, 0, &guard);
                let _ = std::fs::remove_dir_all(&root);
                assert!(report.error.is_some());
                assert_eq!(report.confirmed, 0);
                assert_eq!(mem.count("send_private_forward_msg"), 1);
                assert_eq!(mem.count("send_private_msg"), 0, "{tag}: must NEVER fall back");
            }
        }

        // 6. Group chat with default inherit NEVER forwards unless allowed.
        {
            let (root, context) = make_root("group-default", json!({}));
            let mem = crate::onebot::MemoryOneBot::new();
            let ob = OneBot::in_memory(mem.clone());
            let report = send_recorded(&context, &ob, "group:70001", "chat", "reply", &long_reply, 0, &guard);
            let _ = std::fs::remove_dir_all(&root);
            assert_eq!(report.error, None, "{report:?}");
            assert_eq!(report.confirmed, 1);
            assert_eq!(mem.count("send_group_forward_msg"), 0);
            assert_eq!(mem.count("send_group_msg"), 1);
        }
    }

    #[tokio::test]
    async fn wave_d_quote_cache_separates_self_id() {
        use crate::onebot::{MemoryOneBot, MemoryReply};
        let (root, context, journal) =
            t249_setup_runtime("quote-self-id", "chatonly", json!({}), "http://127.0.0.1:1");
        let mem = MemoryOneBot::new();
        mem.push_reply(
            "get_msg",
            MemoryReply::Ok(json!({
                "message_id": 8,
                "user_id": 9001,
                "target_id": 42,
                "sender": {"user_id": 9001},
                "message": [{"type": "text", "data": {"text": "bot1 quote"}}]
            })),
        );
        mem.push_reply(
            "get_msg",
            MemoryReply::Ok(json!({
                "message_id": 8,
                "user_id": 9001,
                "target_id": 42,
                "sender": {"user_id": 9001},
                "message": [{"type": "text", "data": {"text": "bot1 quote"}}]
            })),
        );
        let mut lookups = Lookups::new(&context, OneBot::in_memory(mem.clone()));
        assert!(lookups.reply_info("private", "42", "8", 9001).is_some());
        assert!(
            lookups.reply_info("private", "42", "8", 9002).is_none(),
            "changing self_id must not reuse another bot identity's cached quote"
        );
        assert_eq!(mem.count("get_msg"), 2);
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn media_deadline_processing_failure_keeps_the_job_until_durable() {
        let model = t249_start_fake_model();
        let (root, context, journal) = t249_setup_runtime("journal-claim", "chat", json!({}), &model.url);
        let key = "group:420042";
        let event = "group:420042|message:plain";
        let cfg = context.load_config().unwrap();
        let stamp = crate::social_state::mode_stamp(&context).unwrap();
        crate::social_state::ensure_or_rotate(&context, key, false).unwrap();
        journal.record_received(event.into(), key.into(), "{}".into(), now_ms()).await.unwrap();

        let conn = rusqlite::Connection::open(root.join("data/inbound.db")).unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER media_deadline_block_processing
             BEFORE UPDATE OF stage ON inbound_events
             WHEN NEW.stage = 'processing'
             BEGIN SELECT RAISE(ABORT, 'test'); END;",
        )
        .unwrap();

        let defers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker_with_defer_counter(
            context.clone(), journal.clone(), key.into(), rx, None, Some(defers.clone()),
        ));
        let workers = Workers::default();
        workers.0.lock().unwrap().senders.insert(key.into(), tx);
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None)
            .unwrap()
            .with_workers(workers.clone());
        hub.dispatch(key, Job {
            prompt: "plain message".into(), media: vec![], ack: None, inbound: vec![event.into()],
            owner: false, resets: Some(0), mode_stamp: stamp, admission: None,
            admission_retries: 0, control: None, pending: None,
        });

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let stage = journal.run(|j| j.stage_of(event)).await.unwrap();
                assert!(model.prompts.lock().unwrap().is_empty(), "job submitted without a durable claim");
                assert_eq!(stage.as_deref(), Some("received"), "the receipt must remain unprocessed");
                if defers.load(std::sync::atomic::Ordering::Acquire) > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert!(workers.replayable(&journal).await.unwrap().is_empty());
        conn.execute_batch("DROP TRIGGER media_deadline_block_processing;").unwrap();
        drop(conn);

        tokio::time::timeout(Duration::from_secs(10), async {
            while journal.run(|j| j.stage_of(event)).await.unwrap().as_deref() != Some("handled") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(model.prompts.lock().unwrap().len(), 1);

        drop(hub);
        drop(workers);
        tokio::time::timeout(Duration::from_secs(5), worker_handle).await.unwrap().unwrap();
        journal.drain().await;
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn media_deadline_handed_back_event_is_visible_before_worker_resumes() {
        let (root, context, journal) = t249_setup_runtime("handoff", "chat", json!({}), "http://127.0.0.1:1");
        let key = "group:420042";
        let event = "group:420042|message:recovered";
        let keys = vec![event.to_string()];
        journal.record_received(event.into(), key.into(), "{}".into(), now_ms()).await.unwrap();
        let workers = Workers::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        workers.0.lock().unwrap().senders.insert(key.into(), tx);
        let mut hub = Hub::new(&context, journal.clone(), &context.load_config().unwrap(), None)
            .unwrap().with_workers(workers.clone());
        hub.dispatch(key, Job {
            prompt: Prompt::default(), media: vec![], ack: None, inbound: keys.clone(), owner: false,
            resets: Some(0), mode_stamp: crate::social_state::mode_stamp(&context).unwrap(),
            admission: None, admission_retries: 0, control: None, pending: None,
        });
        let job = rx.recv().await.unwrap();
        assert!(workers.replayable(&journal).await.unwrap().is_empty());
        journal.mark_processing(keys.clone(), now_ms()).await.unwrap();
        // Start settlement behind a known journal reader. Do not poll the
        // worker again until recovery observes and returns the committed row.
        let reader = journal.clone();
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, hold) = std::sync::mpsc::channel();
        let paused = tokio::spawn(async move {
            reader.run(move |_| {
                entered.send(()).unwrap();
                hold.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            }).await.unwrap();
        });
        wait.await.unwrap();
        let mut settling = Box::pin(job.settle(&journal));
        assert!(futures_util::poll!(settling.as_mut()).is_pending());
        release.send(()).unwrap();
        paused.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while journal.run(|j| j.stage_of(event)).await.unwrap().as_deref() != Some("handled") {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        journal.settle_events(keys, "received".into(), now_ms()).await.unwrap();
        let saved = workers.replayable(&journal).await.unwrap();
        settling.await.unwrap();
        assert_eq!(saved.len(), 1, "recovery has only one notification");
        assert_eq!(saved[0].1.item.event_key, event);
        drop(hub);
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn media_deadline_reconnect_during_backoff_keeps_one_acquisition_and_generation() {
        for rotate in [true, false] {
            let model = t249_start_fake_model();
            let gateway = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (root, _, journal) = t249_setup_runtime("media-reconnect", "chat", json!({}), &model.url);
            std::fs::write(root.join("dependencies.json"), json!({
                "model":model.url, "onebot":format!("http://{}", gateway.local_addr().unwrap()),
            }).to_string()).unwrap();
            let context = RuntimeContext::from_root(&root).unwrap();
            let key = "group:420042";
            let event = "group:420042|message:held";
            let cfg = context.load_config().unwrap();
            let stamp = crate::social_state::mode_stamp(&context).unwrap();
            let token = crate::social_state::ensure_or_rotate(&context, key, false).unwrap();
            journal.record_received(event.into(), key.into(), "{}".into(), now_ms()).await.unwrap();
            let job = || Job {
                prompt: "inspect one image".into(), media: vec![json!({"file":"held.gif"})],
                ack: None, inbound: vec![event.into()], owner: false, resets: Some(0),
                mode_stamp: stamp.clone(), admission: None, admission_retries: 0, control: None,
                pending: None,
            };
            let workers = Workers::default();
            // Retain the actual worker handle to release its Windows journal
            // before removing the disposable directory.
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let running = tokio::spawn(worker(context.clone(), journal.clone(), key.into(), rx, None));
            workers.0.lock().unwrap().senders.insert(key.into(), tx);
            let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap().with_workers(workers.clone());
            hub.dispatch(key, job());
            let _peer = tokio::time::timeout(Duration::from_secs(5), gateway.accept()).await.unwrap().unwrap();
            let path = root.join("data/mode.json");
            std::fs::write(&path, "{broken").unwrap();
            let wait_stage = |expected| {
                let journal = journal.clone();
                async move {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while journal.run(|j| j.stage_of(event)).await.unwrap().as_deref() != Some(expected) {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }).await.unwrap();
                }
            };
            wait_stage("received").await;
            drop(hub);
            let mut next = Hub::new(&context, journal.clone(), &cfg, None).unwrap().with_workers(workers.clone());
            let saved = workers.replayable(&journal).await.unwrap();
            assert!(saved.is_empty(), "the existing worker still owns this event");
            if rotate {
                crate::social_state::rotate_if_epoch(&context, key, &[crate::social_state::generation(&token)]).unwrap();
            }
            // Even a replay already in a queue cannot claim the live event twice.
            next.dispatch(key, job());
            std::fs::write(&path, json!({"mode":"chat"}).to_string()).unwrap();
            tokio::select! {
                biased;
                _ = gateway.accept() => panic!("attachment fetched again after reconnect"),
                _ = wait_stage("handled") => {}
            }
            assert_eq!(model.prompts.lock().unwrap().len(), usize::from(!rotate));
            drop(next);
            drop(workers);
            tokio::time::timeout(Duration::from_secs(5), running).await.unwrap().unwrap();
            journal.drain().await;
            drop(journal);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn s3_transient_deferrals_stay_open_and_recover_without_settling() {
        let model = t249_start_fake_model();
        let (root, context, journal) =
            t249_setup_runtime("s3-reset-defer", "chat", json!({}), &model.url);
        let cfg = context.load_config().unwrap();
        let mode_stamp = crate::social_state::mode_stamp(&context).unwrap();

        // Part A: reset_count read failure without prior admission keeps inbound open as Pending.
        let inbound_pending = "private:8808|message:s3-reset-err".to_string();
        journal
            .record_received(
                inbound_pending.clone(),
                "private:8808".into(),
                "{}".into(),
                now_ms(),
            )
            .await
            .unwrap();
        std::fs::write(root.join("data/turn-ledger.jsonl"), b"{broken").unwrap();
        let mut hub = Hub::new(&context, journal.clone(), &cfg, None).unwrap();
        let inb_a = Inbound {
            mode_stamp: mode_stamp.clone(),
            kind: "private",
            id: 8808,
            user_id: 8808,
            self_id: 9001,
            card: String::new(),
            nickname: "owner".into(),
            message_id: Some("s3-a".into()),
            message: json!([{"type": "text", "data": {"text": "hello"}}]),
        };
        let outcome = hub.handle(&cfg, &inb_a, &inbound_pending).await.unwrap();
        assert!(
            matches!(outcome, Outcome::Pending(_)),
            "reset_count failure without admission must stay Pending: {outcome:?}"
        );
        let replayable_after_pending = journal.run(|j| Ok(j.replayable().unwrap())).await.unwrap();
        assert!(
            replayable_after_pending
                .iter()
                .any(|item| item.event_key == inbound_pending),
            "pending inbound must remain open in journal"
        );
        drop(hub);
        std::fs::remove_file(root.join("data/turn-ledger.jsonl")).unwrap();

        // Part B: transient JobCheck::Defer in worker survives >3 retry cycles without mark_handled
        // and recovers once mode.json heals.
        let inbound_defer = "private:8808|message:s3-worker-defer".to_string();
        journal
            .record_received(
                inbound_defer.clone(),
                "private:8808".into(),
                "{}".into(),
                now_ms(),
            )
            .await
            .unwrap();
        let defers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_handle = tokio::spawn(worker_with_defer_counter(
            context.clone(),
            journal.clone(),
            "private:8808".to_string(),
            rx,
            None,
            Some(defers.clone()),
        ));
        std::fs::write(root.join("data/mode.json"), "{broken").unwrap();
        tx.send(Job {
            prompt: Prompt {
                sender: Some("owner".into()),
                text: "retry me cleanly".into(),
                ..Prompt::default()
            },
            media: Vec::new(),
            ack: None,
            inbound: vec![inbound_defer.clone()],
            owner: true,
            resets: Some(0),
            mode_stamp,
            admission: None,
            admission_retries: 0,
            control: None,
            pending: None,
        })
        .unwrap();

        // Directly observe >= 4 deferrals (past ADMISSION_RETRY_CAP == 3) while keeping the event open.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let k = inbound_defer.clone();
            let stage = journal.run(move |j| j.stage_of(&k)).await.unwrap();
            assert!(
                matches!(stage.as_deref(), Some("received") | Some("processing")),
                "transient deferrals past 3 cycles must stay open instead of mark_handled: {stage:?}"
            );
            assert!(
                model.prompts.lock().unwrap().is_empty(),
                "deferred job must not reach model before mode.json recovers"
            );
            if defers.load(std::sync::atomic::Ordering::Acquire) >= 4 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for >= 4 transient deferrals (observed {})",
                defers.load(std::sync::atomic::Ordering::Acquire)
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        std::fs::write(root.join("data/mode.json"), json!({"mode": "chat"}).to_string()).unwrap();
        let prompts =
            t249_wait_prompt_and_settled(&journal, &model.prompts, 1, &inbound_defer).await;
        assert_eq!(prompts.len(), 1);
        drop(tx);
        let _ = worker_handle.await;
        drop(journal);
        std::fs::remove_dir_all(root).unwrap();
    }
}
