// Pure formatting and sanitization helpers for OneBot merged forward messages:
//
// * Validate and normalize forward IDs before passing them to gateway calls or logs
// * Render `get_forward_msg` payloads into compact structured records with image/face metadata and nested forward IDs
//
// Preview truncation operates on UTF-16 code units so surrogate pairs are never split.

use serde_json::{json, Value};

/// Allowed characters for forward IDs (rejects whitespace and control chars).
pub fn sanitize_forward_id(value: &str) -> String {
    let s = value.trim();
    if s.is_empty() || s.chars().count() > 256 {
        return String::new();
    }
    let ok = s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '.' || c == '-' || c == '/' || c == '=' || c == '+' || c == '@');
    if ok {
        s.to_string()
    } else {
        String::new()
    }
}

/// 从单个 forward 消息段的 `data` 里取 id。
pub fn forward_id_from_data(data: &Value) -> String {
    for k in ["id", "res_id", "file_id", "forward_id"] {
        if let Some(v) = data.get(k) {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            let clean = sanitize_forward_id(&s);
            if !clean.is_empty() {
                return clean;
            }
        }
    }
    String::new()
}

fn segment_text(seg: &Value) -> String {
    let Some(kind) = seg.get("type").and_then(|t| t.as_str()) else {
        return String::new();
    };
    let d = seg.get("data").cloned().unwrap_or_else(|| json!({}));
    let s = |k: &str| -> String {
        match d.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    };
    match kind {
        "text" => s("text"),
        "at" => {
            if s("qq") == "all" {
                "@全体成员".to_string()
            } else {
                format!("@{}", s("qq"))
            }
        }
        "face" => format!("[表情{}]", s("id")),
        "image" => "[图片]".to_string(),
        "record" => "[语音]".to_string(),
        "video" => "[视频]".to_string(),
        "file" => format!("[文件{}]", s("name")),
        "reply" => "[引用]".to_string(),
        "forward" => "[转发]".to_string(),
        "json" => "[卡片消息]".to_string(),
        other => format!("[{other}]"),
    }
}

/// CQ 码不能原样塞给 AI —— 统一换成 `[媒体]` 占位符。
fn sanitize_cq_string(s: &str) -> String {
    let bytes: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        // 匹配 "[CQ:" ... "]"（大小写不敏感）
        if bytes[i] == '['
            && i + 3 < bytes.len()
            && bytes[i + 1].eq_ignore_ascii_case(&'c')
            && bytes[i + 2].eq_ignore_ascii_case(&'q')
            && bytes[i + 3] == ':'
        {
            let mut j = i + 4;
            while j < bytes.len() && bytes[j] != ']' {
                j += 1;
            }
            if j < bytes.len() {
                out.push_str("[媒体]");
                i = j + 1;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn content_to_text(content: &Value) -> String {
    match content {
        Value::String(s) => sanitize_cq_string(s),
        Value::Array(arr) => {
            let joined: String = arr.iter().map(segment_text).collect();
            sanitize_cq_string(joined.trim())
        }
        Value::Object(o) => {
            if o.contains_key("type") {
                return sanitize_cq_string(segment_text(content).trim());
            }
            if let Some(Value::String(t)) = o.get("text") {
                return sanitize_cq_string(t);
            }
            if let Some(Value::Array(arr)) = o.get("content") {
                let joined: String = arr.iter().map(segment_text).collect();
                return sanitize_cq_string(joined.trim());
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn node_data(node: &Value) -> Value {
    node.get("data")
        .filter(|d| d.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn node_text(node: &Value) -> String {
    let data = node_data(node);
    let top = node.get("message").or_else(|| node.get("content")).or_else(|| node.get("text"));
    let inner = data.get("message").or_else(|| data.get("content")).or_else(|| data.get("text"));
    let a = top.map(content_to_text).unwrap_or_default();
    if !a.is_empty() {
        return a;
    }
    inner.map(content_to_text).unwrap_or_default()
}

fn first_non_null_str(vals: &[Option<&Value>]) -> Option<String> {
    for v in vals {
        match v {
            Some(Value::String(s)) if !s.is_empty() => return Some(s.clone()),
            Some(Value::Number(n)) => return Some(n.to_string()),
            Some(Value::Bool(b)) => return Some(b.to_string()),
            _ => {}
        }
    }
    None
}

fn sender_name(node: &Value) -> String {
    let data = node_data(node);
    if let Some(sender) = node.get("sender") {
        if sender.is_object() {
            if let Some(name) = first_non_null_str(&[
                sender.get("nickname"),
                sender.get("card"),
                sender.get("user_id"),
            ]) {
                return truncate_text(&name, 100);
            }
        } else if let Some(Value::String(s)) = Some(sender) {
            if !s.is_empty() {
                return truncate_text(s, 100);
            }
        }
    }
    let name = first_non_null_str(&[
        data.get("name"),
        data.get("nickname"),
        data.get("card"),
        data.get("uin"),
        data.get("user_id"),
        node.get("name"),
        node.get("nickname"),
    ])
    .unwrap_or_default();
    truncate_text(&name, 100)
}

fn sender_user_id(node: &Value) -> Option<String> {
    let data = node_data(node);
    let sender = node.get("sender");
    if let Some(s) = sender {
        if s.is_object() {
            if let Some(id) = s.get("user_id") {
                return Some(match id {
                    Value::String(x) => x.clone(),
                    other => other.to_string(),
                });
            }
        }
    }
    first_non_null_str(&[
        data.get("uin"),
        data.get("user_id"),
        node.get("uin"),
        node.get("user_id"),
    ])
}

fn node_time(node: &Value) -> Option<i64> {
    let data = node_data(node);
    for v in [node.get("time"), data.get("time")].into_iter().flatten() {
        if let Some(n) = v.as_i64() {
            return Some(n);
        }
        if let Some(f) = v.as_f64() {
            return Some(f as i64);
        }
    }
    None
}
fn node_message_id(node: &Value) -> Option<String> {
    let data = node_data(node);
    first_non_null_str(&[
        node.get("message_id"),
        node.get("messageId"),
        data.get("message_id"),
        data.get("id"),
    ])
}

fn node_message_seq(node: &Value) -> Option<String> {
    let data = node_data(node);
    first_non_null_str(&[
        node.get("message_seq"),
        node.get("messageSeq"),
        data.get("message_seq"),
        data.get("seq"),
    ])
}

fn node_content(node: &Value) -> Vec<Value> {
    let data = node_data(node);
    let top = node.get("message").or_else(|| node.get("content")).or_else(|| node.get("text"));
    let inner = data.get("message").or_else(|| data.get("content")).or_else(|| data.get("text"));
    for cand in [top, inner] {
        if let Some(Value::Array(a)) = cand {
            return a.clone();
        }
    }
    // A standalone segment may carry an image or nested forward entry.
    for v in [top, inner].into_iter().flatten() {
        if v.is_object() {
            if v.get("type").is_some() {
                return vec![v.clone()];
            }
            if let Some(Value::Array(a)) = v.get("content") {
                return a.clone();
            }
        }
    }
    Vec::new()
}

pub(crate) fn segment_media(seg: &Value) -> Option<Value> {
    let kind = seg.get("type").and_then(|t| t.as_str())?;
    let d = seg.get("data").cloned().unwrap_or_else(|| json!({}));
    let s = |k: &str| -> String {
        match d.get(k) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    };
    match kind {
        "image" | "mface" => {
            let file = if s("file").is_empty() {
                if s("file_id").is_empty() {
                    s("filename")
                } else {
                    s("file_id")
                }
            } else {
                s("file")
            };
            let url = if s("url").is_empty() {
                s("src")
            } else {
                s("url")
            };
            let emoji_id = if d.get("emoji_id").is_some_and(|v| !v.is_null()) {
                s("emoji_id")
            } else {
                s("emojiId")
            };
            if file.is_empty() && url.is_empty() && emoji_id.is_empty() {
                None
            } else {
                let mut o = serde_json::Map::new();
                o.insert(
                    "kind".into(),
                    json!(if kind == "mface" { "sticker" } else { "image" }),
                );
                if !file.is_empty() {
                    o.insert("file".into(), json!(file));
                }
                if !url.is_empty() {
                    o.insert("url".into(), json!(url));
                }
                let sub_type = if kind == "mface" {
                    "1".to_string()
                } else if d.get("sub_type").is_some_and(|v| !v.is_null()) {
                    s("sub_type")
                } else {
                    s("subType")
                };
                let package = if d.get("emoji_package_id").is_some_and(|v| !v.is_null()) {
                    s("emoji_package_id")
                } else {
                    s("emojiPackageId")
                };
                for (key, value) in [
                    ("subType", sub_type),
                    ("summary", sanitize_media_summary(&s("summary"))),
                    ("emojiId", emoji_id),
                    ("emojiPackageId", package),
                    ("emojiKey", s("key")),
                ] {
                    if !value.is_empty() {
                        o.insert(key.into(), json!(value));
                    }
                }
                Some(Value::Object(o))
            }
        }
        "face" => {
            let face_id = if s("id").is_empty() {
                s("face_id")
            } else {
                s("id")
            };
            if face_id.is_empty() {
                None
            } else {
                let mut media = json!({ "kind": "face", "faceId": face_id });
                for (key, value) in [
                    ("url", s("url")),
                    ("summary", sanitize_media_summary(&s("summary"))),
                ] {
                    if !value.is_empty() {
                        media[key] = json!(value);
                    }
                }
                Some(media)
            }
        }
        _ => None,
    }
}

fn sanitize_media_summary(value: &str) -> String {
    let mut clean = String::new();
    let mut control_run = false;
    for c in value.chars() {
        let control = c <= '\u{001f}' || matches!(c, '\u{007f}' | '\u{2028}' | '\u{2029}');
        if !control || !control_run {
            clean.push(if control { ' ' } else { c });
        }
        control_run = control;
    }
    clean.trim().chars().take(60).collect()
}

fn segment_nested_forward_id(seg: &Value) -> Option<String> {
    if seg.get("type").and_then(|t| t.as_str()) != Some("forward") {
        return None;
    }
    let data = seg.get("data").cloned().unwrap_or_else(|| json!({}));
    let id = forward_id_from_data(&data);
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

pub fn collect_segment_meta(content: &[Value]) -> (Vec<Value>, Vec<String>) {
    let mut media = Vec::new();
    let mut nested: Vec<String> = Vec::new();
    for seg in content {
        if let Some(m) = segment_media(seg) {
            media.push(m);
        }
        if let Some(id) = segment_nested_forward_id(seg) {
            if !nested.contains(&id) {
                nested.push(id);
            }
        }
    }
    (media, nested)
}

/// 按**字符**截断（JS 的 `truncateText`）。
fn truncate_text(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 按 UTF-16 码元截断，且不切断代理对 —— 与 JS `slice` + 手工前移的判据一致。
fn cut_utf16(text: &str, max: usize) -> (String, bool) {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return (text.to_string(), false);
    }
    let mut cut = max;
    // Step back before a trailing high surrogate to keep the pair intact.
    if cut > 0 && (0xD800..=0xDBFF).contains(&units[cut - 1]) {
        cut -= 1;
    }
    // Never shrink to empty when limit is 1; retain one full Unicode scalar.
    if cut == 0 {
        let first = units.first().copied().unwrap_or(0);
        let second = units.get(1).copied().unwrap_or(0);
        cut = if (0xD800..=0xDBFF).contains(&first) && (0xDC00..=0xDFFF).contains(&second) {
            2
        } else {
            1
        };
    }
    (String::from_utf16_lossy(&units[..cut]), true)
}

/// `formatForwardResponse` 的移植。`max_messages` 默认 50、`max_chars` 默认 500。
pub fn format_forward_response(data: &Value, max_messages: Option<i64>, max_chars: Option<i64>) -> Value {
    let max_messages = max_messages.unwrap_or(50).clamp(1, 100) as usize;
    let max_chars = max_chars.unwrap_or(500).clamp(1, 2000) as usize;
    let raw: Vec<Value> = match data {
        Value::Array(a) => a.clone(),
        other => other
            .get("messages")
            .and_then(|m| m.as_array())
            .cloned()
            .unwrap_or_default(),
    };
    let total = raw.len();
    let truncated_by_count = total > max_messages;
    let mut text_truncated = false;
    let mut messages = Vec::new();
    for (index, node) in raw.iter().take(max_messages).enumerate() {
        let full = node_text(node);
        let (text, cut_happened) = cut_utf16(&full, max_chars);
        if cut_happened {
            text_truncated = true;
        }
        let content = node_content(node);
        let (media, nested) = collect_segment_meta(&content);
        messages.push(json!({
            "index": index + 1,
            "sender": sender_name(node),
            "userId": sender_user_id(node),
            "time": node_time(node),
            "messageId": node_message_id(node),
            "messageSeq": node_message_seq(node),
            "text": text,
            "media": media,
            "nestedForwardIds": nested,
        }));
    }
    json!({
        "total": total,
        "truncated": truncated_by_count || text_truncated,
        "textTruncated": text_truncated,
        "messages": messages,
    })
}

pub(crate) fn max_node_chars(cfg: &Value) -> usize {
    crate::settings::send::FORWARD_MAX_NODE_CHARS
        .integer(cfg)
        .max(1) as usize
}

pub(crate) fn should_forward_long_reply(
    context: &crate::runtime::RuntimeContext,
    cfg: &Value,
    conversation: &str,
    canonical_text: &str,
) -> bool {
    if canonical_text.is_empty() {
        return false;
    }
    let min_chars = crate::settings::send::FORWARD_MIN_CHARS.integer(cfg).max(1) as usize;
    canonical_text.encode_utf16().count() > min_chars
        && crate::settings::send::forward_long_replies_enabled(context, cfg, conversation)
}

/// Normalize and audit both the complete unsplit reply and every generated forward node.
pub(crate) fn prepare_forward_parts(
    cfg: &Value,
    secrets: &[String],
    raw_text: &str,
    max_node_chars: usize,
) -> Result<(String, Vec<String>), String> {
    let canonical = crate::outbound_message::normalize(raw_text);
    if let Some(why) = crate::pipeline::configured_outbound_violation(cfg, raw_text, secrets) {
        return Err(why);
    }
    if canonical.is_empty() {
        return Err("归一化后没有可发送的消息".to_string());
    }
    let raw_parts: Vec<String> = crate::onebot::split_message(&canonical, max_node_chars.max(1))
        .into_iter()
        .map(|part| part.trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect();
    let mut parts = Vec::with_capacity(raw_parts.len());
    for part in raw_parts {
        let normalized_part = crate::outbound_message::normalize(&part);
        if let Some(why) = crate::pipeline::configured_outbound_violation(cfg, &part, secrets)
            .or_else(|| {
                crate::pipeline::configured_outbound_violation(cfg, &normalized_part, secrets)
            })
        {
            return Err(why);
        }
        if !normalized_part.is_empty() {
            parts.push(normalized_part);
        }
    }
    if parts.is_empty() {
        return Err("归一化后没有可发送的消息".to_string());
    }
    Ok((canonical, parts))
}

/// Build flat 1-level OneBot forward node segments (`{ type: "node", data: { user_id, nickname, content } }`).
pub(crate) fn build_forward_nodes(parts: &[String], self_id: &str, nickname: &str) -> Vec<Value> {
    let uid = self_id.trim();
    let uid = if uid.is_empty() { "0" } else { uid };
    let nick = nickname.trim();
    let nick = if nick.is_empty() { "HER" } else { nick };
    parts
        .iter()
        .map(|part| {
            json!({
                "type": "node",
                "data": {
                    "user_id": uid,
                    "nickname": nick,
                    "content": crate::outbound_message::segments(part),
                }
            })
        })
        .collect()
}

/// Resolve `(self_id, nickname)` for authored forward nodes from runtime identity, gateway login info,
/// and the active approved persona for `key`. Fails closed if no valid `self_id` can be resolved.
pub(crate) fn resolve_forward_author(
    context: &crate::runtime::RuntimeContext,
    ob: &crate::onebot::OneBot,
    key: &str,
) -> Result<(String, String), String> {
    let identity = context
        .read_optional_text(crate::runtime::RuntimeArea::Data, "identity.json")
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let mut self_id = identity
        .as_ref()
        .and_then(|doc| match doc.get("userId") {
            Some(Value::String(s)) => Some(s.trim().to_string()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let mut fallback_nick = identity
        .as_ref()
        .and_then(|doc| doc.get("nickname").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if self_id.is_empty() {
        if let Some(login) = ob.request("get_login_info", json!({})) {
            if let Some(data) = login.get("data") {
                if let Some(uid) = first_non_null_str(&[data.get("user_id")]) {
                    let uid = uid.trim().to_string();
                    if !uid.is_empty() {
                        self_id = uid;
                    }
                }
                if fallback_nick.is_none() {
                    fallback_nick = data
                        .get("nickname")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
        }
    }
    if self_id.is_empty() {
        return Err("无法解析机器人自身 QQ 号（self_id），未发送合并转发".to_string());
    }
    let persona_nick = match crate::persona::lookup(context, key) {
        crate::persona::PersonaLookup::Active(persona) => {
            let trimmed = persona.name.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        _ => None,
    };
    let nickname = persona_nick
        .or(fallback_nick)
        .unwrap_or_else(|| "HER".to_string());
    Ok((self_id, nickname))
}

/// Deterministic SHA-256 digest over canonicalized node texts for uncertain forward correlation.
pub(crate) fn forward_node_digest(parts: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update((parts.len() as u64).to_le_bytes());
    for part in parts {
        let canonical = crate::onebot::escape_cq(&crate::outbound_message::normalize(part));
        hasher.update((canonical.len() as u64).to_le_bytes());
        hasher.update(canonical.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Extract canonical node texts from a `get_forward_msg` payload when every node contains only
/// text/face content (never voice, images, stickers, or nested forwards).
pub(crate) fn extract_forward_node_texts(data: &Value) -> Option<Vec<String>> {
    let raw: &[Value] = match data {
        Value::Array(arr) => arr.as_slice(),
        other => other.get("messages").and_then(Value::as_array)?.as_slice(),
    };
    if raw.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    for node in raw {
        let inner = node.get("data").filter(|d| d.is_object());
        let content = node
            .get("content")
            .or_else(|| node.get("message"))
            .or_else(|| inner.and_then(|d| d.get("content").or_else(|| d.get("message"))))?;
        let text = match content {
            Value::Array(segments) => {
                let mut joined = String::new();
                for seg in segments {
                    match seg.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let part = seg
                                .get("data")
                                .and_then(|d| d.get("text"))
                                .and_then(Value::as_str)?;
                            joined.push_str(part);
                        }
                        Some("face") => {
                            let id = seg
                                .get("data")
                                .map(|d| crate::social_state::js_string(&d["id"]))
                                .unwrap_or_default();
                            if id.is_empty() {
                                return None;
                            }
                            joined.push_str(&format!("[表情{id}]"));
                        }
                        _ => return None,
                    }
                }
                crate::outbound_message::normalize(&joined)
            }
            Value::String(s) => crate::outbound_message::normalize(s),
            _ => return None,
        };
        if text.is_empty() {
            return None;
        }
        out.push(text);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_id_rejects_bad_chars() {
        assert_eq!(sanitize_forward_id("abc-123_xyz:./=+@"), "abc-123_xyz:./=+@");
        assert_eq!(sanitize_forward_id("a b"), "");
        assert_eq!(sanitize_forward_id(""), "");
        assert_eq!(sanitize_forward_id(&"x".repeat(257)), "");
    }

    #[test]
    fn segment_text_covers_common_types() {
        assert_eq!(segment_text(&json!({"type":"text","data":{"text":"hi"}})), "hi");
        assert_eq!(segment_text(&json!({"type":"at","data":{"qq":"all"}})), "@全体成员");
        assert_eq!(segment_text(&json!({"type":"at","data":{"qq":"123"}})), "@123");
        assert_eq!(segment_text(&json!({"type":"image","data":{}})), "[图片]");
        assert_eq!(segment_text(&json!({"type":"face","data":{"id":"9"}})), "[表情9]");
        assert_eq!(segment_text(&json!({"type":"weird","data":{}})), "[weird]");
    }

    #[test]
    fn cq_codes_become_placeholder() {
        assert_eq!(sanitize_cq_string("[CQ:image,file=a.jpg]hi"), "[媒体]hi");
        assert_eq!(sanitize_cq_string("[cq:face,id=1]"), "[媒体]");
        assert_eq!(sanitize_cq_string("no cq here"), "no cq here");
        // 没有闭合方括号时原样保留，不能吞掉正文
        assert_eq!(sanitize_cq_string("[CQ:broken"), "[CQ:broken");
    }

    #[test]
    fn utf16_cut_never_splits_surrogate_pair() {
        // "😀" 占 2 个 UTF-16 码元；max=1 时不能切出半个
        let (out, cut) = cut_utf16("😀ab", 1);
        assert!(cut);
        assert_eq!(out, "😀");
        // 普通字符按码元切
        let (out, _) = cut_utf16("abcdef", 3);
        assert_eq!(out, "abc");
        // 未超长时不截断
        let (out, cut) = cut_utf16("ab", 5);
        assert!(!cut);
        assert_eq!(out, "ab");
    }

    #[test]
    fn format_keeps_media_and_nested_ids() {
        let data = json!({"messages": [
            {"sender": {"nickname": "甲"}, "time": 1700000000, "message_id": 7,
             "message": [{"type":"text","data":{"text":"看图"}},
                         {"type":"image","data":{"url":"https://x/y.png"}},
                         {"type":"forward","data":{"id":"fwd-1"}}]}
        ]});
        let out = format_forward_response(&data, None, None);
        assert_eq!(out["total"], 1);
        assert_eq!(out["truncated"], false);
        assert_eq!(out["messages"][0]["sender"], "甲");
        assert_eq!(out["messages"][0]["text"], "看图[图片][转发]");
        assert_eq!(out["messages"][0]["media"][0]["kind"], "image");
        assert_eq!(out["messages"][0]["nestedForwardIds"][0], "fwd-1");
    }

    #[test]
    fn review_segment_metadata_keeps_market_stickers_and_emoji_fallback_fields() {
        let (media, forwards) = collect_segment_meta(&[
            json!({"type":"image","data":{"file":"cache.png","sub_type":0,"subType":1,"summary":"  hi\n\u{0001}there\u{2028}! ","emoji_id":"aabbccddeeff00112233445566778899","emoji_package_id":42,"key":"market-key"}}),
            json!({"type":"mface","data":{"url":"https://public.example/sticker.gif","summary":"market","emojiId":"112233445566778899aabbccddeeff00","emojiPackageId":"package"}}),
            json!({"type":"image","data":{"subType":1,"emojiId":"112233445566778899aabbccddeeff00"}}),
            json!({"type":"face","data":{"id":14,"url":"https://public.example/face.png","summary":"smile"}}),
            json!({"type":"forward","data":{"id":"fwd-review"}}),
        ]);
        assert_eq!(forwards, vec!["fwd-review"]);
        assert_eq!(media.len(), 4);
        assert_eq!(
            media[0],
            json!({"kind":"image","file":"cache.png","subType":"0","summary":"hi there !","emojiId":"aabbccddeeff00112233445566778899","emojiPackageId":"42","emojiKey":"market-key"})
        );
        assert_eq!(
            media[1],
            json!({"kind":"sticker","url":"https://public.example/sticker.gif","subType":"1","summary":"market","emojiId":"112233445566778899aabbccddeeff00","emojiPackageId":"package"})
        );
        assert_eq!(media[2]["emojiId"], "112233445566778899aabbccddeeff00");
        assert_eq!(media[2]["subType"], "1");
        assert_eq!(media[3]["summary"], "smile");
        assert_eq!(media[3]["url"], "https://public.example/face.png");
        let (media, _) = collect_segment_meta(&[
            json!({"type":"image","data":{"file":"a","summary":"a".repeat(90)}}),
        ]);
        assert_eq!(media[0]["summary"], "a".repeat(60));
    }

    #[test]
    fn format_truncates_by_count() {
        let msgs: Vec<Value> = (0..3).map(|i| json!({"message": format!("m{i}")})).collect();
        let out = format_forward_response(&json!({ "messages": msgs }), Some(2), None);
        assert_eq!(out["total"], 3);
        assert_eq!(out["truncated"], true);
        assert_eq!(out["messages"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn t169_prepare_forward_parts_blocks_secret_reassembled_after_face_normalization() {
        let cfg = json!({});
        let secrets = vec!["synthetic-secret-169".to_string()];
        // Bare [表情] splits the secret in raw_text, AND the split boundary at max_node_chars=20
        // separates "synthetic-" into node 1 and "secret-169" into node 2. Only full canonical
        // unsplit auditing catches this.
        let disguised = format!("{}synthetic-[表情]secret-169 suffix", "a".repeat(10));
        let err = prepare_forward_parts(&cfg, &secrets, &disguised, 20)
            .expect_err("canonical unsplit audit must catch secrets reassembled by face stripping");
        assert!(!err.is_empty());
    }

    #[test]
    fn t169_extract_forward_node_texts_rejects_media_voice_and_nested_forwards() {
        let digest = forward_node_digest(&["hello [表情28]".to_string()]);
        let nodes = build_forward_nodes(&["hello [表情28]".to_string()], "10001", "HER");
        let extracted =
            extract_forward_node_texts(&Value::Array(nodes)).expect("text+face nodes extract");
        assert_eq!(forward_node_digest(&extracted), digest);

        for forbidden_seg in [
            json!({"type": "record", "data": {"file": "a.silk"}}),
            json!({"type": "image", "data": {"file": "a.png"}}),
            json!({"type": "forward", "data": {"id": "nested-1"}}),
            json!({"type": "poke", "data": {"id": 1}}),
        ] {
            let bad = json!({
                "messages": [{
                    "content": [
                        {"type": "text", "data": {"text": "hi"}},
                        forbidden_seg
                    ]
                }]
            });
            assert!(
                extract_forward_node_texts(&bad).is_none(),
                "non-text/face segment must fail forward extraction: {bad}"
            );
        }
    }

    #[test]
    fn t169_resolve_forward_author_fails_closed_without_identity_or_login_info() {
        let fixture = crate::runtime::tests::runtime_fixture(
            std::env::temp_dir().join(format!(
                "her-169-no-author-{}",
                crate::turn_ledger::mint_id("")
            )),
            &json!({"consoleToken": "fixture-token-169-author"}),
            &json!({"dsh": "http://127.0.0.1:1", "model": "http://127.0.0.1:1", "onebot": "http://127.0.0.1:1"}),
        );
        let context = crate::runtime::RuntimeContext::from_root(&fixture.0).unwrap();
        let mem = crate::onebot::MemoryOneBot::new();
        mem.push_reply(
            "get_login_info",
            crate::onebot::MemoryReply::Envelope(json!({"status": "failed", "retcode": 100})),
        );
        let ob = crate::onebot::OneBot::in_memory(mem);
        let err = resolve_forward_author(&context, &ob, "private:9001").expect_err(
            "must fail closed when neither identity.json nor get_login_info provides self_id",
        );
        assert!(err.contains("self_id"), "{err}");
    }
}
