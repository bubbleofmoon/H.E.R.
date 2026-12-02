//! Shared turn helpers: session store lookup, outbound sentinel/redaction, and turn budget helpers.

use std::collections::HashMap;
#[cfg(test)]
use std::path::PathBuf;

use crate::runtime::{RuntimeArea, RuntimeContext};

/// The explicit per-conversation CLI route, using the same rules as turn dispatch.
pub(crate) fn pinned_cli_backend<'a>(cfg: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    cfg.pointer("/backends/sessions")
        .and_then(|sessions| sessions.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// 一个 QQ 会话在 DSH 侧的映射。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionRef {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "workspaceId", default)]
    pub workspace_id: String,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SessionStore {
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub sessions: HashMap<String, SessionRef>,
}

impl SessionStore {
    pub fn load(context: &RuntimeContext) -> Result<Self, String> {
        // The selected runtime shares one mapping with the admin console (`session_map`).
        let workspace_id = crate::session_map::workspace_id(context)?.unwrap_or_default();
        let mut store = Self {
            workspace_id,
            ..Default::default()
        };
        for (key, session_id) in crate::session_map::all(context)? {
            store.sessions.insert(key, SessionRef { session_id, workspace_id: store.workspace_id.clone() });
        }
        Ok(store)
    }
}

/// 出站哨兵：这些内容绝不允许发到 QQ。
///
/// 与 JS 版 `sensitive.js` 的 `SENSITIVE_RE` 等价（那条规则曾把带路径的回复整条拦下）。
/// JS 的 `isSilentMarker`：整段只有 `[SILENT]`（大小写不敏感、允许首尾空白）才算静默。
/// 注意是**整段相等**，不是包含 —— 「他说 [SILENT] 这个词」不该被判成静默。
pub fn is_silent_marker(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("[SILENT]")
}
/// The four alternatives of the frozen JS `SENSITIVE_RE`, in alternation order: Windows path,
/// UNC path, Unix path and credential assignment. Two of them carry a JS lookbehind that this
/// engine lacks; callers check the character before a match themselves.
fn sensitive_patterns() -> &'static (regex::Regex, regex::Regex, regex::Regex, regex::Regex) {
    use regex::Regex;
    use std::sync::OnceLock;
    static RE: OnceLock<(Regex, Regex, Regex, Regex)> = OnceLock::new();
    RE.get_or_init(|| {
        (
            Regex::new(r#"[A-Za-z]:[\\/][^\s'"<>|]+"#).unwrap(),
            Regex::new(r#"\\\\[^\\\s'"<>|]+\\[^\s'"<>|]+"#).unwrap(),
            Regex::new(r#"(?i)(?:/home/|/Users/|/etc/|/var/|/root/)[^\s'"<>|]*"#).unwrap(),
            Regex::new(concat!(
                r#"(?i)(?:token|密码|密钥|口令|password|passwd|secret|api[_-]?key|"#,
                r#"authorization|bearer|access[_-]?key|credential)['"]?"#,
                r#"(?:\s*(?:[:=：]|是|为)\s*['"]?[^\s，。；、'"]{3,}"#,
                r#"|\s+[A-Za-z0-9_\-./]{3,})"#
            ))
            .unwrap(),
        )
    })
}

/// Sensitive patterns retain JS precedence; token and sensitive spans are matched
/// in the original text and masked together so neither can hide the other.
pub fn redact_sensitive_text(text: &str, known_tokens: &[String]) -> String {
    redact_sensitive_text_as(text, known_tokens, "***")
}

pub(crate) fn redact_sensitive_text_as(text: &str, known_tokens: &[String], mask: &str) -> String {
    let (win, unc, unix, cred) = sensitive_patterns();
    let boundary_ok = |s: &str, start: usize| -> bool {
        start == 0 || !s[..start].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric())
    };
    // First valid match of one alternative at or after `from`: (start, end).
    let first = |re: &regex::Regex, bounded: bool, from: usize| -> Option<(usize, usize)> {
        let mut pos = from;
        while pos <= text.len() {
            let m = re.find_at(text, pos)?;
            if !bounded || boundary_ok(text, m.start()) {
                return Some((m.start(), m.end()));
            }
            pos = m.start() + text[m.start()..].chars().next().map(char::len_utf8).unwrap_or(1);
        }
        None
    };
    let mut ranges = crate::activity::session_token_ranges(text, known_tokens);
    let mut from = 0usize;
    while from <= text.len() {
        let candidates = [first(win, true, from), first(unc, false, from), first(unix, true, from), first(cred, false, from)];
        let mut best: Option<(usize, usize)> = None;
        for c in candidates.into_iter().flatten() {
            if best.is_none_or(|b| c.0 < b.0) {
                best = Some(c);
            }
        }
        let Some((start, end)) = best else { break };
        if end == start {
            // JS would advance one code point past an empty match; none of the patterns can be empty.
            break;
        }
        ranges.push((start, end));
        from = end;
    }
    crate::activity::mask_ranges(text, ranges, mask)
}

/// Mask the full output before any cut, drop an initial reasoning block, and
/// keep one bounded diagnostic line. This is local logging, independent of DLP.
pub(crate) fn internal_output_preview(context: &RuntimeContext, text: &str) -> String {
    let safe = crate::activity::mask_session_tokens(text, &crate::activity::known_session_tokens(context));
    let normalized = safe.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    let thought = trimmed.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("thought"))
        && trimmed[7..].chars().next().is_none_or(|c| c.is_whitespace() || c == ':');
    let visible = if thought {
        let mut end = 0;
        trimmed.split_inclusive('\n').find_map(|line| {
            end += line.len();
            line.trim().is_empty().then_some(trimmed[end..].trim())
        }).unwrap_or("[reasoning omitted]")
    } else { trimmed };
    let line = visible.replace(['\r', '\n'], " ");
    let mut preview: String = line.chars().take(80).collect();
    if line.chars().count() > 80 { preview.push('…'); }
    preview
}

/// `security.outboundGuard` (#154) and `rules.redLines.noLeaks` (#22): only an explicit false disables outbound auditing; missing or
/// invalid values read as on.
pub fn outbound_guard_enabled(cfg: &serde_json::Value) -> bool {
    crate::settings::OUTBOUND_GUARD.switch(cfg) && crate::rules::no_leaks_enabled(cfg)
}

pub fn configured_outbound_violation(
    cfg: &serde_json::Value,
    text: &str,
    secrets: &[String],
) -> Option<String> {
    // Audit the same canonical text that the shared send path persists and puts on the wire.
    // Removing face summaries can join otherwise harmless fragments into a path or known secret.
    outbound_guard_enabled(cfg)
        .then(|| {
            outbound_violation(text, secrets)
                .or_else(|| outbound_violation(&crate::outbound_message::normalize(text), secrets))
        })
        .flatten()
}

pub fn outbound_violation(text: &str, secrets: &[String]) -> Option<String> {
    // 与 JS `sensitive.js` 的 SENSITIVE_RE 等价。**这是红线的一部分**（出站哨兵零漏放）。
    // 原实现只查 `X:\` 一种形态，UNC 路径、Unix 路径、`token=xxx` 这类凭据赋值全漏 ——
    // 而那些恰恰是最该拦的东西。
    //
    // JS 用了 lookbehind `(?<![A-Za-z0-9])`，Rust 的 regex crate 不支持，
    // 所以拆成四条：带左边界的两条自己校验前一个字符，另外两条直接匹配。
    let (win, unc, unix, cred) = sensitive_patterns();
    // 「前面不是字母数字」——JS lookbehind 的语义
    let boundary_ok = |s: &str, start: usize| -> bool {
        if start == 0 {
            return true;
        }
        !s[..start]
            .chars()
            .next_back()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
    };
    // A candidate whose left neighbour fails the boundary must not hide a later start inside it
    // (`file:///C:/x`: the match from the `e` is refused, the one from `C` is not), so every start is tried.
    let bounded = |re: &regex::Regex| -> bool {
        let mut pos = 0usize;
        while pos <= text.len() {
            let Some(m) = re.find_at(text, pos) else { return false };
            if boundary_ok(text, m.start()) {
                return true;
            }
            pos = m.start() + text[m.start()..].chars().next().map(char::len_utf8).unwrap_or(1);
        }
        false
    };
    if bounded(win) {
        return Some("消息含本机绝对路径".to_string());
    }
    if unc.is_match(text) {
        return Some("消息含 UNC 路径".to_string());
    }
    if bounded(unix) {
        return Some("消息含本机绝对路径".to_string());
    }
    if cred.is_match(text) {
        return Some("消息含凭据".to_string());
    }
    for s in secrets {
        if !s.is_empty() && text.contains(s.as_str()) {
            return Some("消息含凭据".to_string());
        }
    }
    if text.contains("dsh-auth-") {
        return Some("消息含会话 Cookie".to_string());
    }
    None
}

#[derive(Clone, Copy)]
pub(crate) struct Reserved2Budget {
    pub(crate) deadline: i64,
    pub(crate) cap_ms: i64,
    pub(crate) ceiling: i64,
    pub(crate) began: i64,
}

impl Reserved2Budget {
    pub(crate) fn deadline_for(&self, conv: &serde_json::Value) -> i64 {
        crate::social_state::reserved2_deadline(
            self.deadline,
            self.cap_ms,
            self.ceiling,
            self.began,
            conv,
        )
    }

    pub(crate) fn expired_at(&self, now: i64, conv: &serde_json::Value) -> bool {
        now >= self.deadline_for(conv)
    }

    pub(crate) fn expired(&self, conv: &serde_json::Value) -> bool {
        self.expired_at(crate::turn_ledger::now_ms(), conv)
    }
}

pub(crate) fn append_runtime_log(context: &RuntimeContext, relative: &str, line: &str) -> Result<(), String> {
    let safe = crate::activity::mask_log_text(line, &crate::activity::known_session_tokens(context));
    let mut bytes = safe.into_bytes();
    bytes.push(b'\n');
    context.append_bytes(RuntimeArea::Logs, relative, &bytes)
}

/// Chat/first-generation collector budget (`socialV2.turnTimeoutSecs`, default 180).
pub(crate) fn turn_timeout_secs(cfg: &serde_json::Value) -> u64 {
    cfg.pointer("/socialV2/turnTimeoutSecs")
        .and_then(|v| v.as_u64())
        .map(|v| v.clamp(3, 900))
        .unwrap_or(180)
}

/// Covers an engaged turn up to its absolute ceiling; the hub's cap stays the enforcer.
#[cfg(test)]
fn reserved2_turn_timeout(cfg: &serde_json::Value) -> std::time::Duration {
    std::time::Duration::from_millis(crate::wake::reserved2_collector_ms(cfg))
}

/// Prefix of the error when a turn refuses to start because the conversation has a
/// paused or unreconciled turn. The wake is recorded (`held`) and handed back once nothing blocks.
pub const HELD_ERROR_PREFIX: &str = "暂缓唤醒：";

/// An error that only says the turn was cancelled or held because its conversation changed (reset, revoked, mode switch,
/// a paused turn): not a dependency failure, so it raises no administrator alert.
pub fn is_cancellation_error(error: &str) -> bool {
    // The bridge's own wording only (`chat::stale_job` reasons, the turn validity checks): a model or error that
    // happens to contain one of these words is a failure and still raises its alert.
    const OWN_PREFIXES: [&str; 8] = [
        "回合已取消",
        HELD_ERROR_PREFIX,
        "模式已变化",
        "会话或白名单已变化",
        "会话映射已变化",
        "会话令牌已变化",
        "创建对话过程中发生重置或权限变动",
        "候场等待期间对话发生重置或权限变动",
    ];
    OWN_PREFIXES.iter().any(|p| error.starts_with(p))
        || error.ends_with("丢弃排队的指令")
        || error.contains("token invalidated")
        || error.contains("mode or permission changed")
}

/// The send tools of the QQ MCP surface (JS `SEND_TOOL_RE`), with or without the server prefix.
pub fn is_send_tool(name: &str) -> bool {
    let bare = name.rsplit("__").next().unwrap_or(name);
    matches!(
        bare,
        "qq_send_group_message" | "qq_send_private_message" | "qq_reply" | "qq_send_burst" | "qq_send_message"
    )
}

/// Put `token` into the `【会话令牌】<token>（…` line of a wake prompt. The prompt is built from the
/// social state before the turn starts; the turn may have minted or rotated the token since.
pub fn patch_token_line(prompt: &str, token: &str) -> String {
    const MARK: &str = "【会话令牌】";
    if let Some(start) = prompt.find(MARK) {
        let after = start + MARK.len();
        if let Some(end) = prompt[after..].find('（') {
            return format!("{}{}{}", &prompt[..after], token, &prompt[after + end..]);
        }
    }
    prompt.to_string()
}

#[cfg(test)]
mod tests {
    include!("pipeline_cli_relay_tests.rs");
    include!("pipeline_engine_tests.rs");
    use super::*;
    use serde_json::{json, Value};
    use std::sync::{atomic::Ordering, Arc, Mutex};

    #[test]
    fn hotfix128_wrapped_fix1_structured_strings_are_masked_before_serialization() {
        let root = fake_runtime_root("wrapped-log-128");
        std::fs::write(root.join("data/social-v2.json"),
            r#"{"conversations":{"group:42":{"agentToken":"known-structured-token-128"}}}"#).unwrap();
        let context = crate::runtime::RuntimeContext::from_root(&root).unwrap();
        for newline in ["\n", "\r\n"] {
            let record = json!({"message":format!("prefix known-structured- {newline} token-128 suffix"),
                "nested":[{"detail":format!("known-structured-{newline}token-128"),"ok":true}],"count":2});
            append_runtime_log(&context, "logs/wrapped128.jsonl", &record.to_string()).unwrap();
        }
        let raw = std::fs::read_to_string(root.join("data/logs/wrapped128.jsonl" )).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let values: Vec<Value> = raw.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(values, vec![json!({"message":"prefix *** suffix","nested":[{"detail":"***","ok":true}],"count":2}); 2]);
    }

    #[test]
    fn hotfix128_structured_pipeline_logs_mask_tokens_with_the_guard_off() {
        let root = fake_runtime_root("token-log-128");
        std::fs::write(root.join("data/social-v2.json"),
            r#"{"conversations":{"group:42":{"agentToken":"known-structured-token-128"}}}"#).unwrap();
        std::fs::write(root.join("config/config.json"),
            r#"{"consoleToken":"fixture-console-token-128","security":{"outboundGuard":false}}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let shape = "0123456789abcdef0123456789abcdef0123456789abcdef";
        let record = json!({"err":format!("ordinary known-structured-token-128 {shape}"),"ok":false});
        append_runtime_log(&context, "logs/pipeline128.jsonl", &record.to_string()).unwrap();
        let raw = std::fs::read_to_string(root.join("data/logs/pipeline128.jsonl")).unwrap();
        let value: Value = serde_json::from_str(&raw).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(value, json!({"err":"ordinary *** ***","ok":false}), "{raw}");
    }

    #[derive(Debug)]
    struct FakeDshRequest {
        path: String,
        body: String,
    }

    fn fake_dsh_accept(
        listener: &std::net::TcpListener,
        timeout: std::time::Duration,
    ) -> Option<(std::net::TcpStream, FakeDshRequest)> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    // Accepted sockets inherit the listener's nonblocking mode on Windows.
                    // Read the complete fixture request under the existing deadline instead.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                        .unwrap();
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let body_start;
                    let body_len;
                    loop {
                        let count = std::io::Read::read(&mut stream, &mut chunk).unwrap();
                        assert!(count > 0, "fake DSH client closed before sending a full request");
                        raw.extend_from_slice(&chunk[..count]);
                        let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let header = String::from_utf8_lossy(&raw[..header_end]);
                        let length = header
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if raw.len() >= header_end + 4 + length {
                            body_start = header_end + 4;
                            body_len = length;
                            break;
                        }
                    }
                    let header_end = body_start - 4;
                    let header = String::from_utf8_lossy(&raw[..header_end]);
                    let first_line = header.lines().next().unwrap_or("");
                    let path = first_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    assert_eq!(raw.len(), body_start + body_len, "unexpected bytes after request body");
                    let body = String::from_utf8_lossy(&raw[body_start..]).to_string();
                    let _ = header;
                    return Some((stream, FakeDshRequest { path, body }));
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.raw_os_error() == Some(10035) =>
                {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => panic!("fake DSH accept failed: {error}"),
            }
        }
    }

    fn fake_runtime_root(tag: &str) -> PathBuf {
        let (root, _context) = isolated_fixture(tag);
        root
    }

    fn isolated_fixture(tag: &str) -> (PathBuf, RuntimeContext) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!(
            "her ticket04 pipeline fixture 中文 {tag} {} {stamp}",
            std::process::id()
        )));
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        std::fs::create_dir_all(root.join("resources")).unwrap();
        // The fixture conversation `group:42` is allowed (JS `ensureSession` refuses others).
        std::fs::write(
            root.join("config/config.json"),
            r#"{"consoleToken":"fixture-token","allow":{"groups":[42]}}"#,
        )
        .unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{}}"#)
            .unwrap();
        std::fs::write(
            root.join("dependencies.json"),
            r#"{"dsh":"http://127.0.0.1:43201","model":"http://127.0.0.1:43202","onebot":"http://127.0.0.1:43203"}"#,
        )
        .unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        (root, context)
    }

    fn cli_recall_fixture(tag: &str) -> (PathBuf, RuntimeContext, crate::memory::MemoryStore) {
        let (root, context) = isolated_fixture(tag);
        let cfg = context.load_config().unwrap();
        let store = crate::memory::open_store(&context, &cfg).unwrap();
        store
            .for_reader("group:42")
            .write(&crate::memory::NewMemory {
                owner_type: "session",
                scope: Some("group"),
                kind: "fact",
                subject: None,
                content: "recalled fixture memory",
                tags: None,
                source: "fixture",
                importance: 0.5,
            })
            .unwrap();
        (root, context, store)
    }

    fn recall_hits_of(store: &crate::memory::MemoryStore) -> i64 {
        crate::memory::recall(
            &store.for_reader("group:42"),
            "recalled fixture memory",
            None,
            5,
            &[],
        )
        .unwrap()
        .iter()
        .map(|h| h.hits)
        .sum()
    }

    #[test]
    fn a_cli_fallback_that_fails_delivers_nothing_and_counts_no_recall_hit() {
        let (root, context, store) = cli_recall_fixture("cli-recall-failed");
        let cfg = json!({"backends":{"list":[{"id":"fixture-cli","kind":"cli","cmd":"definitely-not-a-real-command-xyz"}]}});
        assert!(crate::backend::cli_fallback_by_id_with_runtime(&context, &cfg, "fixture-cli", "group:42", "prompt", 5).is_err());
        assert!(crate::backend::cli_fallback_by_id_with_runtime(&context, &json!({}), "fixture-cli", "group:42", "prompt", 5).is_err());
        assert_eq!(recall_hits_of(&store), 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hf136_fix1_intent_write_failure_still_stops_and_revokes() {
        let root = fake_runtime_root("hf136-fix1-intent-failure");
        let context = RuntimeContext::from_root(&root).unwrap();
        let key = "group:42";
        let before = crate::social_state::ensure_or_rotate(&context, key, false).unwrap();
        let epoch = crate::send_outbox::token_epoch(&before);
        let _turn = crate::turn_ledger::Recorder::begin(&context, key, "cli", "test", &epoch, &[], None).unwrap();
        // Force turn_ledger access to fail closed (unsupported future schema version) while cancel_with_reason runs.
        {
            let db = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
            db.execute_batch("PRAGMA user_version = 99;").unwrap();
        }
        let result = crate::turn_engine::TurnEngine::cancel_with_reason(&context, key, "turnTimeout");
        let after = crate::social_state::token(&context, key).unwrap().unwrap();
        assert_ne!(after, before, "the cap must revoke authority even when turn ledger access fails");
        assert_eq!(result.unwrap().as_deref(), Some(after.as_str()));
        {
            let db = rusqlite::Connection::open(root.join("data/conversations.db")).unwrap();
            db.execute_batch("PRAGMA user_version = 3;").unwrap();
        }
        let _ = crate::turn_engine::TurnEngine::cancel_with_reason(&context, key, "turnTimeout").unwrap();
        let turns = crate::turn_ledger::read_turns(&context).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(turns.iter().any(|t| t.state == crate::turn_ledger::State::Cancelled && t.outcome_reason == "turnTimeout"), "retain terminal evidence when that write is available");
    }

    #[tokio::test]
    async fn hf129_fix1_pausing_an_unknown_turn_publishes_its_rotated_epoch() {
        let root = fake_runtime_root("hf129-owned-pause");
        let context = RuntimeContext::from_root(&root).unwrap();
        let cfg = serde_json::json!({"allow":{"groups":[42]}});
        let key = "group:42";
        let before = crate::social_state::ensure_or_rotate(&context, key, false).unwrap();
        let control = crate::turn_engine::TurnControl::default_harness();
        let engine = crate::turn_engine::TurnEngine::new(&context, &cfg, true)
            .unwrap()
            .with_scripted(crate::turn_engine::Script::sequence(vec![
                crate::turn_engine::ScriptTurn::paused("turn-unverified", "synthetic unknown collector outcome"),
            ]));
        let outcome = engine
            .run(crate::turn_engine::TurnRequest {
                key: key.into(),
                reason: "atMention".into(),
                inbound: vec![],
                prompt_refs: vec![],
                cfg,
                control: control.clone(),
                payload: crate::turn_engine::TurnPayload::Reserved2 {
                    harness_prompt: "hi".into(),
                    cli_prompt: String::new(),
                    cli_prompt_refs: vec![],
                    self_identity: None,
                    dispatch_token: Some(before.clone()),
                    dispatch_deadline: None,
                    dispatch_wake: None,
                    retries_remaining: None,
                },
                cli_provider: None,
            })
            .await;
        let after = crate::social_state::token(&context, key).unwrap().unwrap();
        let published = control.minted_token();
        std::fs::remove_dir_all(root).unwrap();
        assert!(matches!(
            outcome.disposition,
            crate::turn_engine::TurnDisposition::Paused { ref reason, .. } if reason == "turn-unverified"
        ));
        assert_ne!(after, before);
        assert_eq!(published.as_deref(), Some(after.as_str()), "the turn must publish every token it owns, including unknown outcomes");
    }

    #[test]
    fn missing_candidate_session_store_is_a_noncreating_empty_store() {
        let (root, context) = isolated_fixture("missing-session");
        let store = SessionStore::load(&context).unwrap();
        assert!(store.sessions.is_empty());
        assert!(store.workspace_id.is_empty());
        assert!(!root.join("data/sessions.json").exists());
        assert!(!root.join("user/dsh").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_candidate_session_store_stops_pipeline_before_live_setup() {
        let (root, context) = isolated_fixture("corrupt-session");
        let session_file = root.join("data/sessions.json");
        let original = b"{this is deliberately invalid";
        std::fs::write(&session_file, original).unwrap();

        let error = match crate::turn_engine::TurnEngine::new(&context, &serde_json::json!({}), true) {
            Ok(_) => panic!("corrupt selected session data must not initialize a live turn engine"),
            Err(error) => error,
        };
        assert!(error.contains("候选会话映射 JSON 损坏"), "unexpected error: {error}");
        assert_eq!(std::fs::read(&session_file).unwrap(), original);
        assert!(
            !root.join("data/agents").exists(),
            "corrupt candidate state must not create a fresh workspace"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ticket25_cancellation_errors_are_recognised_by_the_bridges_own_wording_only() {
        for real in [
            "回合已取消：会话映射已变化（重置或替换）",
            "暂缓唤醒：该对话存在尚未收尾的暂停回合",
            "模式已变化",
            "会话或白名单已变化",
            "会话令牌已变化（重置、取消或被替代）",
            "创建对话过程中发生重置或权限变动，放弃新建会话",
            "模式已切换，丢弃排队的指令",
            "会话已被重置或授权变更，丢弃排队的指令",
        ] {
            assert!(is_cancellation_error(real), "{real}");
        }
        for failure in [
            "回合失败（upstream 429 请丢弃旧的请求）",
            "provider error: 配额已变化",
            "HTTP 连接失败：session/prompt",
        ] {
            assert!(!is_cancellation_error(failure), "{failure}");
        }
    }

    #[test]
    fn reserved2_collector_budget_tracks_effective_observation_and_cap() {
        // A ceiling below the cap is the cap itself: default cap 515000 (observation 300000 +
        // quiet extension 125000 + 90000) plus 30000.
        assert_eq!(reserved2_turn_timeout(&serde_json::json!({"socialV2":{"wake":{"turnCeilingMs":1}}})).as_millis(), 545000);
        assert_eq!(reserved2_turn_timeout(&serde_json::json!({"socialV2":{"wake":{"turnCeilingMs":1,"preSleepWaitMs":450000}}})).as_millis(), 695000);
        assert_eq!(reserved2_turn_timeout(&serde_json::json!({"socialV2":{"wake":{"turnCeilingMs":1,"turnHardCapMs":500123}}})).as_millis(), 530123);
        assert_eq!(reserved2_turn_timeout(&serde_json::json!({"socialV2":{"wake":{"turnCeilingMs":1,"turnHardCapMs":"bad"}}})).as_millis(), 545000);
        // An engaged turn may run until its absolute ceiling (default 30 minutes); the collector covers it.
        assert_eq!(reserved2_turn_timeout(&serde_json::json!({})).as_millis(), 1_830_000);
        assert_eq!(reserved2_turn_timeout(&serde_json::json!({"socialV2":{"wake":{"turnCeilingMs":2_400_000}}})).as_millis(), 2_430_000);
        for invalid in [serde_json::json!("bad"), serde_json::json!(0), serde_json::json!(-5), serde_json::json!(1.5)] {
            assert_eq!(reserved2_turn_timeout(&serde_json::json!({"socialV2":{"wake":{"turnCeilingMs":invalid}}})).as_millis(), 1_830_000);
        }
        assert_eq!(turn_timeout_secs(&serde_json::json!({})),180,"chat keeps its own collector setting");
    }

    #[test]
    fn silent_marker_is_exact_and_case_insensitive() {
        // 与 JS `/^\s*\[SILENT\]\s*$/i` 一致：整段相等才算
        assert!(is_silent_marker("[SILENT]"));
        assert!(is_silent_marker("  [silent]  "));
        assert!(is_silent_marker("[Silent]"));
        assert!(!is_silent_marker("他说 [SILENT] 这个词"));
        assert!(!is_silent_marker("[SILENT] 后面还有字"));
        assert!(!is_silent_marker(""));
        assert!(!is_silent_marker("[SILENTX]"));
    }
    #[test]
    fn outbound_sentinel_matches_js_categories() {
        // 四类必须拦：本机路径（Win/UNC/Unix）+ 凭据赋值
        assert!(outbound_violation(r"C:\qqbot\config.json", &[]).is_some()); // layout-literal: sanitizer fixture
        assert!(outbound_violation(r"\\192.168.1.5\share\x.txt", &[]).is_some());
        assert!(outbound_violation("/home/me/.dsh/config", &[]).is_some());
        assert!(outbound_violation("/etc/passwd", &[]).is_some());
        assert!(outbound_violation("token=abcd1234", &[]).is_some());
        assert!(outbound_violation("密码：qwerty123", &[]).is_some());
        assert!(outbound_violation("api_key=sk-aaaaaaaaaa", &[]).is_some());
        assert!(outbound_violation("authorization: Bearer abc.def", &[]).is_some());

        // 必须放过：常见误伤面
        assert!(outbound_violation("今天天气不错", &[]).is_none());
        assert!(outbound_violation("C:盘满了", &[]).is_none(), "盘符后不是斜杠不该拦");
        assert!(outbound_violation("12:30 吃午饭", &[]).is_none());
        assert!(outbound_violation("他说 token 这个词本身没问题", &[]).is_none());
        assert!(outbound_violation("https://example.com/path/to/file", &[]).is_none());
        assert!(
            outbound_violation("md5 是 d41d8cd98f00b204e9800998ecf8427e", &[]).is_none(),
            "32 位十六进制不该被当令牌拦下（表情 md5/图片 URL 都是这种形态）"
        );

        // 精确名单仍然有效
        assert!(outbound_violation("随便一句话", &["随便".to_string()]).is_some());
    }


    #[test]
    fn sentinel_blocks_paths() {
        let secrets = vec!["TOPSECRET".to_string()];
        assert!(outbound_violation("看 C:\\qqbot\\docs 里的文件", &secrets).is_some()); // layout-literal: sanitizer fixture
        assert!(outbound_violation("路径 C:/qqbot/x", &secrets).is_some()); // layout-literal: sanitizer fixture
        assert!(outbound_violation("token 是 TOPSECRET", &secrets).is_some());
        assert!(outbound_violation("cookie dsh-auth-abc=def", &secrets).is_some());
    }

    #[test]
    fn sentinel_allows_normal_chat() {
        let secrets = vec!["TOPSECRET".to_string()];
        assert!(outbound_violation("今天天气不错，出去走走？", &secrets).is_none());
        assert!(outbound_violation("我记得你说过喜欢鲸鱼", &secrets).is_none());
    }

    #[test]
    fn store_roundtrip_shape() {
        let mut s = SessionStore {
            workspace_id: "ws-1".into(),
            ..Default::default()
        };
        s.sessions.insert(
            "group:1".into(),
            SessionRef { session_id: "s-1".into(), workspace_id: "ws-1".into() },
        );
        let text = serde_json::to_string(&s).unwrap();
        let back: SessionStore = serde_json::from_str(&text).unwrap();
        assert_eq!(back.workspace_id, "ws-1");
        assert_eq!(back.sessions.get("group:1").unwrap().session_id, "s-1");
        // 字段名必须是 JS 兼容的 camelCase
        assert!(text.contains("\"sessionId\""));
    }
}
