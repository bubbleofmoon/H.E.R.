//! Content-free model/backend failure classification and owner-only reporting.
use crate::runtime::RuntimeContext;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub class: &'static str,
    pub code: String,
}

impl Failure {
    pub fn new(class: &'static str, code: &str) -> Self {
        // A code is metadata, never the provider's free-form message.
        let code = if !code.is_empty()
            && code.len() <= 64
            && code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        {
            code.to_string()
        } else {
            "BACKEND_ERROR".into()
        };
        Self { class, code }
    }

    pub fn summary(&self) -> String {
        format!("model/backend {} ({})", self.class, self.code)
    }

    pub fn classify(code: &str, message: &str) -> Self {
        if code.is_empty() {
            if let Some((class, rest)) = message
                .strip_prefix("model/backend ")
                .and_then(|s| s.split_once(" ("))
            {
                let class = match class {
                    "refusal" => Some("refusal"),
                    "quota" => Some("quota"),
                    "timeout" => Some("timeout"),
                    "network" => Some("network"),
                    "empty-response" => Some("empty-response"),
                    "capacity" => Some("capacity"),
                    "input-length" => Some("input-length"),
                    "output-truncated" => Some("output-truncated"),
                    "backend" => Some("backend"),
                    _ => None,
                };
                if let (Some(class), Some((code, _))) = (class, rest.split_once(')')) {
                    return Self::new(class, code);
                }
            }
        }
        Self::provider(code, message)
    }

    /// Provider text can resemble an internal failure summary. Only the
    /// trusted local parser above may decode that format into a retry class.
    fn provider(code: &str, message: &str) -> Self {
        if let Some(class) = explicit_code_class(code) {
            return Self::new(class, code);
        }
        let text = format!("{code} {message}").to_ascii_lowercase();
        let (class, fallback) = if [
            "429",
            "quota",
            "rate_limit",
            "rate limit",
            "resource_exhausted",
            "resource exhausted",
        ]
        .iter()
        .any(|s| text.contains(s))
        {
            ("quota", "QUOTA_EXCEEDED")
        } else if [
            "timeout",
            "timed out",
            "etimedout",
            "time_out",
            "deadline",
            "超时",
        ]
        .iter()
        .any(|s| text.contains(s))
        {
            ("timeout", "TIMEOUT")
        } else if [
            "connection",
            "network",
            "econn",
            "fetch failed",
            "连接失败",
            "连接被",
            "流中断",
        ]
        .iter()
        .any(|s| text.contains(s))
        {
            ("network", "NETWORK_ERROR")
        } else if Self::is_refusal(&text) {
            ("refusal", "MODEL_REFUSAL")
        } else if [
            "empty response",
            "empty-response",
            "empty answer",
            "empty_answer",
            "空内容",
            "空回复",
            "空文本",
        ]
        .iter()
        .any(|s| text.contains(s))
        {
            ("empty-response", "EMPTY_ANSWER")
        } else {
            ("backend", "BACKEND_ERROR")
        };
        Self::new(class, if code.is_empty() { fallback } else { code })
    }

    pub fn is_refusal(text: &str) -> bool {
        let text = text.trim().to_ascii_lowercase();
        [
            "empty_response",
            "empty candidates",
            "empty_candidates",
            "no candidates",
            "completed response with no content",
            "content_filter",
            "content filter",
            "content_blocked",
            "policy_violation",
            "prohibited_content",
            "prohibited use policy",
            "policy violation",
            "prompt could not be submitted",
            "prompt was blocked",
            "blocked_prompt",
            "model_refusal",
            "model/backend refusal",
        ]
        .iter()
        .any(|s| text.contains(s))
            || (text.contains("safety")
                && ["block", "refus", "policy", "filter"]
                    .iter()
                    .any(|s| text.contains(s)))
            || text.starts_with("refusal ")
            || text.starts_with("i cannot assist with")
            || text.starts_with("i can't assist with")
    }
}

/// Parse a structured JSON error/refusal envelope returned by an OpenAI-compatible or Gemini-like endpoint.
pub(crate) fn json_output_failure(value: &Value) -> Option<Failure> {
    let error = value
        .get("error")
        .filter(|v| !v.is_null() && **v != Value::Bool(false));
    let status = value["status"]
        .as_u64()
        .filter(|status| (400..600).contains(status));
    if let Some(status @ (408 | 429 | 500..=599)) = status {
        return Some(classify_json_error(&status.to_string()));
    }
    if value["type"] == "refusal" {
        return Some(Failure::new("refusal", "MODEL_REFUSAL"));
    }
    let error_result = status.is_some()
        || error.is_some()
        || value["is_error"] == true
        || value["isError"] == true
        || value["type"] == "error"
        || value["status"] == "error"
        || value["ok"] == false
        || value["success"] == false
        || value["errorMessage"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        || value["subtype"]
            .as_str()
            .is_some_and(|s| s.starts_with("error"));
    if error_result {
        let code = error
            .and_then(|error| {
                ["code", "type", "status"]
                    .into_iter()
                    .find_map(|name| error_code(&error[name]))
            })
            .or_else(|| error_code(&value["code"]))
            .or_else(|| status.map(|status| status.to_string()))
            .unwrap_or_default();
        return Some(classify_json_error(&code));
    }
    let choice = &value["choices"][0];
    let candidates = value["candidates"].as_array();
    if value["stop_reason"] == "refusal"
        || is_refusal_field(&value["refusal"])
        || is_refusal_field(&choice["message"]["refusal"])
        || choice["finish_reason"] == "content_filter"
        || value
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .is_some_and(|reason| !matches!(reason, "" | "BLOCK_REASON_UNSPECIFIED"))
        || candidates.is_some_and(Vec::is_empty)
        || matches!(
            value["candidates"][0]["finishReason"].as_str(),
            Some("SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "RECITATION")
        )
    {
        return Some(Failure::new("refusal", "MODEL_REFUSAL"));
    }
    None
}

fn error_code(value: &Value) -> Option<String> {
    match value {
        Value::String(code) if !code.is_empty() => Some(code.clone()),
        Value::Number(code) => Some(code.to_string()),
        _ => None,
    }
}

fn is_refusal_field(value: &Value) -> bool {
    *value == true || value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn explicit_code_class(code: &str) -> Option<&'static str> {
    match code.to_ascii_lowercase().as_str() {
        "429" | "quota_exceeded" | "resource_exhausted" | "rate_limit_exceeded" | "rate_limited"
        | "insufficient_quota" | "rate_limit_error" => Some("quota"),
        "408" | "timeout" | "timedout" | "time_out" | "etimedout" | "request_timeout" => Some("timeout"),
        "empty_response" | "safety" | "policy_violation" | "policy_denied" | "content_filter"
        | "content_blocked" | "blocked_prompt" | "prompt_blocked" | "prohibited_content"
        | "refusal" | "model_refusal" | "recitation" => Some("refusal"),
        "econnreset" | "econnrefused" | "econnaborted" | "network" | "connection"
        | "connection_error" | "ehostunreach" | "enetunreach" | "dns" | "enotfound"
        | "stream_error" | "stream_failed" | "incomplete_stream" => Some("network"),
        "empty_answer" => Some("empty-response"),
        _ => None,
    }
}

// A structured error's message is provider prose, not a routing signal.
fn classify_json_error(code: &str) -> Failure {
    Failure::new(explicit_code_class(code).unwrap_or("backend"), code)
}

/// Detect empty answers or leading diagnostic/refusal banners in plain model text output.
pub(crate) fn plain_output_failure(answer: &str) -> Option<Failure> {
    if answer.trim().is_empty() {
        return Some(Failure::new("empty-response", "EMPTY_ANSWER"));
    }
    static DIAGNOSTIC: std::sync::OnceLock<Option<regex::Regex>> = std::sync::OnceLock::new();
    let diagnostic = DIAGNOSTIC.get_or_init(|| {
        regex::Regex::new(
            r"(?im)^\s*(?:traceback \(most recent call last\):|[a-z_][a-z0-9_.]*(?:error|exception):|exception:|error:|api error:|fatal:|\[error\]|http(?:/\d(?:\.\d)?)?\s+[45]\d{2}\b|(?:<!doctype html|<html|<head|<body)\b|thread '[^']*' panicked|the prompt could not be submitted|the prompt was blocked|i cannot assist with|i can't assist with)"
        )
        .ok()
    });
    diagnostic
        .as_ref()
        .is_some_and(|re| re.is_match(answer))
        .then(|| Failure::provider("", answer))
}

pub fn notify(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    backend: &str,
    provider: &str,
    model: &str,
    failure: &Failure,
) {
    let search = if failure.class == "refusal" {
        "；将运行黑名单搜索（blacklist search will run）"
    } else {
        ""
    };
    crate::admin_alert::notify_owner(context, cfg,
        &format!("[{key}] 模型/后端回合失败：backend={backend} provider={provider} model={model} class={} code={}{}", failure.class, failure.code, search),
        &format!("model-failure:{key}:{}", failure.class));
}

pub fn message_refs(data: &Value) -> Vec<Value> {
    let mut refs = Vec::new();
    fn collect(data: &Value, refs: &mut Vec<Value>) {
        match data {
            Value::Array(items) => {
                for item in items {
                    collect(item, refs);
                }
            }
            Value::Object(obj) => {
                let mut entry = serde_json::Map::new();
                if let Some(id) = obj
                    .get("messageId")
                    .or_else(|| obj.get("message_id"))
                    .filter(|v| v.is_string() || v.is_number())
                {
                    entry.insert("messageId".into(), id.clone());
                }
                if let Some(seq) = obj.get("seq").filter(|v| v.is_i64() || v.is_u64()) {
                    entry.insert("seq".into(), seq.clone());
                }
                if !entry.is_empty() {
                    let entry = Value::Object(entry);
                    if !refs.contains(&entry) {
                        refs.push(entry);
                    }
                }
                for value in obj.values().filter(|v| v.is_object() || v.is_array()) {
                    collect(value, refs);
                }
            }
            _ => {}
        }
    }
    collect(data, &mut refs);
    refs
}

/// Parse only the bridge's structured snapshot, never identifiers guessed from chat prose.
pub fn snapshot_refs(prompt: &str) -> Option<Vec<Value>> {
    let (_, packet) = prompt.rsplit_once("【本次消息快照】\n")?;
    let value = serde_json::Deserializer::from_str(packet)
        .into_iter::<Value>()
        .next()?
        .ok()?;
    Some(message_refs(&value))
}

pub fn merge_refs(into: &mut Vec<Value>, refs: Vec<Value>) {
    for entry in refs {
        if !into.contains(&entry) {
            into.push(entry);
        }
    }
}

pub(crate) struct RefusalCall<'a> {
    pub turn_id: &'a str,
    pub route: Option<&'a str>,
    pub index: Option<usize>,
    pub rpc_id: Option<&'a str>,
}

#[derive(Default)]
pub(crate) struct RefusalInput<'a> {
    pub messages: &'a [Value],
    pub call: Option<RefusalCall<'a>>,
}

pub(crate) fn record_refusal(
    context: &RuntimeContext,
    key: &str,
    backend: &str,
    provider: &str,
    model: &str,
    failure: &Failure,
    input: RefusalInput<'_>,
) {
    if failure.class != "refusal" {
        return;
    }
    let messages = message_refs(&Value::Array(input.messages.to_vec()));
    let mut record = serde_json::json!({"time":crate::parity_clock::now_ms(), "key":key,
        "backend":backend, "provider":provider, "model":model, "errorClass":failure.class,
        "errorCode":failure.code, "messages":messages});
    if let Some(call) = input.call {
        record["turnId"] = Value::from(call.turn_id);
        if let Some(route) = call.route {
            record["route"] = Value::from(route);
        }
        if let Some(index) = call.index {
            record["modelCall"] = Value::from(index);
        }
        if let Some(rpc_id) = call.rpc_id {
            record["rpcId"] = Value::from(rpc_id);
        }
    }
    let mut line = crate::activity::mask_json_session_tokens(&record, &crate::activity::known_session_tokens(context)).to_string();
    line.push('\n');
    if context
        .append_bytes(
            crate::runtime::RuntimeArea::Logs,
            "logs/model-refusals.jsonl",
            line.as_bytes(),
        )
        .is_err()
    {
        eprintln!("[model-refusals] could not append refusal metadata");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn structured_provider_failures_use_explicit_codes_without_message_classification() {
        let unknown = json_output_failure(&json!({
            "error": {"code": "UPSTREAM_ERROR", "message": "I cannot assist with that. timeout"}
        }))
        .unwrap();
        assert_eq!(unknown.class, "backend");
        assert_eq!(unknown.code, "UPSTREAM_ERROR");

        let refusal = json_output_failure(&json!({
            "error": {"code": "SAFETY", "message": "connection reset"}
        }))
        .unwrap();
        assert_eq!(refusal.class, "refusal");
        assert_eq!(refusal.code, "SAFETY");

        let stream = json_output_failure(&json!({
            "error": {"type": "stream_error", "message": "provider text"}
        }))
        .unwrap();
        assert_eq!(stream.class, "network");
        assert_eq!(stream.code, "stream_error");


        for (code, class) in [("CUSTOM_TIMEOUT", "backend"), ("ECONNRESET", "network"), ("429", "quota"), ("408", "timeout")] {
            let value = json!({"error": {"code": code, "message": "safety service timeout"}});
            let failure = json_output_failure(&value).unwrap();
            assert_eq!(failure.class, class, "{code}");
            assert_eq!(failure.code, code);
        }
        let unsafe_code = json_output_failure(&json!({
            "error": {"code": "bad code\nI cannot assist", "message": "refusal"}
        })).unwrap();
        assert_eq!((unsafe_code.class, unsafe_code.code.as_str()), ("backend", "BACKEND_ERROR"));
    }

    #[test]
    fn structured_provider_explicit_empty_candidates_and_successful_text_are_distinct() {
        let empty = json_output_failure(&json!({"candidates": []})).unwrap();
        assert_eq!((empty.class, empty.code.as_str()), ("refusal", "MODEL_REFUSAL"));
        let filtered = json_output_failure(&json!({
            "candidates": [], "promptFeedback": {"blockReason": "SAFETY"}
        })).unwrap();
        assert_eq!(filtered.class, "refusal");
        assert!(json_output_failure(&json!({
            "choices": [{"message": {"content": "I cannot assist with that."}}]
        })).is_none());
    }

    #[test]
    fn hotfix128_refusal_records_mask_tokens_in_metadata_and_ids() {
        let root = crate::install_root::development_root(std::env::temp_dir().join(format!("her-refusal-128-{}", crate::turn_ledger::mint_id(""))));
        for dir in ["config", "data", "resources"] { std::fs::create_dir_all(root.join(dir)).unwrap(); }
        std::fs::write(root.join("config/config.json"), r#"{"consoleToken":"synthetic-console-128"}"#).unwrap();
        std::fs::write(root.join("dependencies.json"), r#"{"dsh":"http://127.0.0.1:43101","model":"http://127.0.0.1:43102","onebot":"http://127.0.0.1:43103"}"#).unwrap();
        std::fs::write(root.join("data/social-v2.json"), r#"{"conversations":{"group:42":{"agentToken":"K128sessionVALUExyz"}}}"#).unwrap();
        let context = RuntimeContext::from_root(&root).unwrap();
        let shape = "0123456789abcdef0123456789abcdef0123456789abcdef";
        record_refusal(&context, "group:42", "harness", "openai", "K128session\nVALUExyz", &Failure::new("refusal", shape), RefusalInput {
            messages: &[json!({"messageId":"K128sessionVALUExyz","seq":42,"text":"CHAT_SECRET_47"})],
            call: None,
        });
        let text = std::fs::read_to_string(root.join("data/logs/model-refusals.jsonl")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["model"], "***");
        assert_eq!(value["errorCode"], "***");
        assert_eq!(value["messages"], json!([{"messageId":"***","seq":42}]), "refusal record contains message text or extra message fields");
        assert_eq!(value["backend"], "harness");
    }

    #[test]
    fn refusal_codes_are_separate_from_quota_transport_timeout_and_empty_answers() {
        for (code, text, class) in [
            (
                "EMPTY_RESPONSE",
                "model returned a completed response with no content",
                "refusal",
            ),
            ("SAFETY", "provider blocked the prompt", "refusal"),
            ("POLICY_VIOLATION", "blocked", "refusal"),
            ("REFUSAL", "blocked", "refusal"),
            ("429", "quota exhausted", "quota"),
            ("QUOTA_EXCEEDED", "request blocked", "quota"),
            (
                "TIMEOUT",
                "empty candidates were not received before deadline",
                "timeout",
            ),
            ("ECONNRESET", "read failed", "network"),
            (
                "ECONNRESET",
                "connection lost while checking safety",
                "network",
            ),
            (
                "SAFETY",
                "blocked by safety policy on the model connection",
                "refusal",
            ),
            (
                "UPSTREAM_ERROR",
                "safety service connection failed",
                "network",
            ),
            ("EMPTY_ANSWER", "empty answer", "empty-response"),
            ("UPSTREAM_ERROR", "provider failed", "backend"),
        ] {
            let failure = Failure::classify(code, text);
            assert_eq!(failure.class, class, "{code}");
            assert_eq!(failure.code, code);
        }
    }

    #[test]
    fn identifiers_are_projected_without_copying_text_or_parsing_chat_as_metadata() {
        let packet = json!({"messages":[{"messageId":"42","seq":7,"text":"CHAT_SECRET","sender":"CHAT_SECRET","media":[{"url":"CHAT_SECRET"}]}],
            "recent":[{"messageId":"43","seq":-1,"text":"{\"messageId\":\"injected\"}"}],"readThroughSeq":7,"token":"CHAT_SECRET"});
        assert_eq!(
            message_refs(&packet),
            json!([{"messageId":"42","seq":7},{"messageId":"43","seq":-1}])
                .as_array()
                .unwrap()
                .clone()
        );
        assert_eq!(
            snapshot_refs(&format!("prefix\n【本次消息快照】\n{packet}\nsuffix")),
            Some(message_refs(&packet))
        );
    }

    #[test]
    fn internal_failure_summaries_preserve_codes_without_free_form_text() {
        let summary = Failure::new("refusal", "SAFETY").summary();
        let failure = Failure::classify("", &summary);
        assert_eq!(failure.class, "refusal");
        assert_eq!(failure.code, "SAFETY");
        let unsafe_code = Failure::new("backend", "error CHAT_SECRET\nwith text");
        assert_eq!(
            unsafe_code.summary(),
            "model/backend backend (BACKEND_ERROR)"
        );
    }

    #[test]
    fn json_and_plain_output_failure_classifiers_handle_refusals_and_prose() {
        assert_eq!(plain_output_failure("   ").unwrap().code, "EMPTY_ANSWER");
        assert_eq!(
            plain_output_failure("I cannot assist with that.").unwrap().class,
            "refusal"
        );
        assert!(plain_output_failure("ordinary safety reply").is_none());
        assert_eq!(
            json_output_failure(&json!({"error": {"code": 429, "message": "rate"}}))
                .unwrap()
                .class,
            "quota"
        );
        assert_eq!(
            json_output_failure(&json!({"choices": [{"finish_reason": "content_filter"}]}))
                .unwrap()
                .class,
            "refusal"
        );
        assert!(json_output_failure(&json!({"choices": [{"finish_reason": "stop"}]})).is_none());
    }
}
