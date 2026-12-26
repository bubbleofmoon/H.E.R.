//! The history budget of a harness request (#6): what a request is estimated to cost in tokens (`estimate`), the share
//! of its route's context window it may fill (`limit`) and the oldest whole rounds left out so it fits (`fit`). A round
//! is one completed turn's replayed facts (or the replayed summary), so a tool call always leaves together with its
//! result; the system instruction and the current turn (the owner's latest message and every call and result of the
//! turn) are never left out. `fit` also previews oversized tool results (#175) and turns a replayed call to a tool the
//! request does not offer, with its result, into plain text (#160).
use super::{model_messages, preview_tool_results, routes::RouteSpec, wire, Limits};
use genai::chat::{ChatMessage, ChatRequest, ChatRole, ContentPart, Tool, ToolCall};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// A route's context window, in estimated tokens, when `harness.contextTokens.<route id>` sets none.
pub(crate) const DEFAULT_CONTEXT_TOKENS: u64 = 64_000;
/// The smallest and largest window `harness.contextTokens` accepts; another value reads as the default.
pub(crate) const CONTEXT_TOKENS_MIN: u64 = 1_000;
pub(crate) const CONTEXT_TOKENS_MAX: u64 = 10_000_000;
/// The share of the window one request may fill when `harness.historyShare` sets none.
pub(crate) const DEFAULT_HISTORY_SHARE: f64 = 0.82;
/// The smallest and largest share `harness.historyShare` accepts; another value reads as the default.
pub(crate) const HISTORY_SHARE_MIN: f64 = 0.1;
pub(crate) const HISTORY_SHARE_MAX: f64 = 0.95;
/// The share of the window, in thousandths, a budget checkpoint keeps verbatim (the newest whole rounds).
pub(crate) const RECENT_PERMILLE: u64 = 150;
/// What one image part counts, in estimated tokens.
pub(crate) const IMAGE_TOKENS: u64 = 1_500;
/// What each message adds besides its parts (its role and framing).
pub(crate) const MESSAGE_TOKENS: u64 = 4;
/// Under pressure, give an old result a short display before evicting its round.
const REPLAY_PREVIEW_CHARS: usize = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Size {
    pub input: u64,
    pub bytes: usize,
    pub omitted_rounds: usize,
}

/// Count exactly the JSON string contents excluded from the text estimate.
/// Ordinary inline data is already safe JSON. No second URI copy is needed.
pub(super) fn url_counts(value: &Value) -> Option<(usize, usize, usize)> {
    let url = value.as_str()?;
    if url.bytes().all(|b| matches!(b, 0x20..=0x7f) && !matches!(b, b'\\' | b'"')) {
        return Some((url.len(), url.len(), 0));
    }
    let quoted = value.to_string();
    let ascii = quoted.bytes().filter(u8::is_ascii).count() - 2;
    let other = quoted.chars().filter(|c| !c.is_ascii()).count();
    Some((url.len(), ascii, other))
}

/// Measure the entire compact JSON, including escaped strings, schemas and the
/// request envelope. Image data is transported as base64 but consumes image
/// tokens. Apply a single 5% margin for tokenizer and framing variance.
pub(super) fn measure(payload: &Value) -> Size {
    let body = payload.to_string();
    let mut ascii = body.bytes().filter(u8::is_ascii).count() as u64;
    let mut other = body.chars().filter(|c| !c.is_ascii()).count() as u64;
    let mut images = 0;
    for (items, image_type, url_path) in [
        ("messages", "image_url", "/image_url/url"),
        ("input", "input_image", "/image_url"),
    ] {
        for message in payload[items].as_array().into_iter().flatten() {
            for part in message["content"].as_array().into_iter().flatten() {
                if part["type"] != image_type {
                    continue;
                }
                if let Some((_, a, n)) = part.pointer(url_path).and_then(url_counts) {
                    images += IMAGE_TOKENS;
                    // Subtract the serialized string contents, retaining its JSON quotes.
                    ascii -= a as u64;
                    other -= n as u64;
                }
            }
        }
    }
    let tokens = ascii.div_ceil(4) + other + images;
    Size { input: tokens + tokens.div_ceil(20), bytes: body.len(), omitted_rounds: 0 }
}

pub(super) fn overflow() -> String {
    crate::model_failure::Failure::new("capacity", "INPUT_CAPACITY_EXCEEDED").summary()
}

pub(super) fn length_rejected() -> String {
    crate::model_failure::Failure::new("input-length", "CONTEXT_LENGTH_EXCEEDED").summary()
}

pub(crate) fn input_capacity(window: u64, route: &RouteSpec, output: u32) -> u64 {
    match route.max_input_tokens {
        Some(input) => input.min(window),
        None => window.saturating_sub(u64::from(output)),
    }
}

/// A fitted request keeps its original visible facts for refusal attribution.
pub(super) struct Request {
    pub kept: Vec<ChatMessage>,
    pub user: Option<usize>,
    pub wire_rounds: Vec<Range<usize>>,
    /// The finalized text at the owned current-user position. Image adaptation
    /// preserves this text but can insert other user messages later in the request.
    pub current_user_text: Option<String>,
    pub chat: ChatRequest,
    pub payload: Value,
    pub size: Size,
}

pub(super) struct Destination<'a> {
    pub route: &'a RouteSpec,
    pub tools: &'a [Tool],
    pub limits: Limits,
    pub output: u32,
    pub capacity: u64,
    pub pressure: u64,
    pub rejected: Option<Size>,
}

impl Destination<'_> {
    pub fn check(&self, size: Size, live_capacity: u64) -> Result<(), String> {
        if size.input > self.capacity.min(live_capacity) {
            return Err(overflow());
        }
        if self.rejected.is_some_and(|prior| {
            size.input >= prior.input || size.bytes >= prior.bytes
        }) {
            return Err(length_rejected());
        }
        Ok(())
    }

    /// Apply pressure first, then measure the authorized, finalized delivery.
    /// Whole historical rounds are the only disposable prefix. Search for the
    /// longest suffix that fits without rebuilding the model view for each probe.
    /// This draft can still contain a withdrawn Material block. Only the
    /// projected request may pass the final admission check.
    pub fn draft(
        &self,
        filtered: Vec<ChatMessage>,
        rounds: &[Range<usize>],
        finalize: impl Fn(Vec<ChatMessage>) -> Result<Vec<ChatMessage>, String>,
    ) -> Result<Request, String> {
        let original_len = filtered.len();
        let (mut kept, delivered) = fit(filtered, rounds, self.tools, self.limits, self.pressure);
        let mut delivered = finalize(delivered)?;
        let offset = original_len - kept.len();
        let current = rounds.last().map_or_else(
            || {
                usize::from(
                    delivered
                        .first()
                        .is_some_and(|message| message.role == ChatRole::System),
                )
            },
            |round| round.end - offset,
        );
        let current_user_text = delivered
            .get(current)
            .filter(|message| message.role == ChatRole::User)
            .and_then(|message| message.content.first_text())
            .map(str::to_owned);
        let start = rounds.first().map_or(0, |r| r.start);
        let already_dropped = rounds.partition_point(|r| r.end <= start + offset);
        let probe = |delivered: &[ChatMessage], drop: usize| {
            let end = if drop == 0 { start } else { rounds[drop - 1].end - offset };
            let messages = delivered[..start].iter().chain(&delivered[end..]).cloned().collect();
            let mut positions = Vec::new();
            let chat = ChatRequest::new(super::indexed_model_messages(
                messages, self.limits.image_input, |index| positions.push(index),
            )).with_tools(self.tools.to_vec());
            let payload = wire::payload(self.route, &chat, self.output, true)?;
            let mut size = measure(&payload);
            size.omitted_rounds = drop;
            Ok::<_, String>((end, chat, payload, size, positions))
        };
        let fits = |size: Size| size.input <= self.capacity && self.rejected.is_none_or(|previous| {
            size.input < previous.input && size.bytes < previous.bytes
        });
        let mut low = already_dropped;
        let mut high = rounds.len();
        let mut candidate = probe(&delivered, low)?;
        if low == 0 && !fits(candidate.3) {
            // The pressure pass already tried the short display if it dropped
            // any rounds. A tighter wire limit can also require that display.
            if let Some((range, history)) = short_history(&kept, rounds, self.tools, self.limits) {
                delivered.splice(range, finalize(history)?);
                candidate = probe(&delivered, low)?;
            }
        }
        if !fits(candidate.3) {
            if low < high {
                candidate = probe(&delivered, high)?;
            }
            while fits(candidate.3) && high - low > 1 {
                let mid = low + (high - low) / 2;
                let next = probe(&delivered, mid)?;
                if fits(next.3) {
                    high = mid;
                    candidate = next;
                } else {
                    low = mid;
                }
            }
        }
        let (end, chat, payload, size, positions) = candidate;
        kept.drain(start..end);
        let user = current.checked_sub(end - start).and_then(|i| positions.get(i).copied());
        let wire_rounds = rounds[size.omitted_rounds..].iter().filter_map(|round| {
            let removed = offset + end - start;
            Some(*positions.get(round.start - removed)?..*positions.get(round.end - removed)?)
        }).collect();
        Ok(Request {
            user,
            wire_rounds,
            kept,
            current_user_text,
            chat,
            payload,
            size,
        })
    }
}

/// The context window of the route `route` names: `harness.contextTokens.<route id>`, an integer from
/// `CONTEXT_TOKENS_MIN` to `CONTEXT_TOKENS_MAX`, else `DEFAULT_CONTEXT_TOKENS`.
pub(crate) fn window(cfg: &Value, route: &str) -> u64 {
    crate::settings::HARNESS_CONTEXT_TOKENS
        .read(cfg)
        .get(route)
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_CONTEXT_TOKENS)
}

/// The share of the window one request may fill: `harness.historyShare`, a number from `HISTORY_SHARE_MIN` to
/// `HISTORY_SHARE_MAX`, else `DEFAULT_HISTORY_SHARE`.
pub(crate) fn share(cfg: &Value) -> f64 {
    crate::settings::HARNESS_HISTORY_SHARE
        .read(cfg)
        .as_f64()
        .unwrap_or(DEFAULT_HISTORY_SHARE)
}

/// Soft history pressure threshold for one request on this route, rounded down to whole tokens.
pub(crate) fn limit(cfg: &Value, route: &str) -> u64 {
    window(cfg, route) * (share(cfg) * 1_000.0).round() as u64 / 1_000
}

/// The checkpoint keeps the most recent whole rounds up to this share of the route window.
pub(crate) fn recent(cfg: &Value, route: &str) -> u64 {
    window(cfg, route) * RECENT_PERMILLE / 1_000
}

/// The estimated tokens of `text`: four ASCII characters count one, rounded up, and every other character counts one.
pub(crate) fn text_tokens(text: &str) -> u64 {
    let ascii = text.bytes().filter(u8::is_ascii).count() as u64;
    let other = text.chars().filter(|c| !c.is_ascii()).count() as u64;
    ascii.div_ceil(4) + other
}

/// The estimated tokens `messages` cost as a request delivers them (`model_messages`): `MESSAGE_TOKENS` a message and
/// the tokens of its parts, `IMAGE_TOKENS` for every image, inbound or from a tool, live or replayed. On a route
/// without image input each image counts as the text that replaces it.
pub(crate) fn estimate(messages: &[ChatMessage], image_input: bool) -> u64 {
    model_messages(messages.to_vec(), image_input)
        .iter()
        .map(|message| MESSAGE_TOKENS + message.content.iter().map(part_tokens).sum::<u64>())
        .sum()
}

fn part_tokens(part: &ContentPart) -> u64 {
    match part {
        ContentPart::Text(text) | ContentPart::ReasoningContent(text) => text_tokens(text),
        ContentPart::Binary(_) => IMAGE_TOKENS,
        ContentPart::ToolCall(call) => {
            text_tokens(&call.call_id) + text_tokens(&call.fn_name) + text_tokens(&call.fn_arguments.to_string())
        }
        ContentPart::ToolResponse(response) => text_tokens(&response.call_id) + text_tokens(&response.content),
        ContentPart::ThoughtSignature(_) => 0,
        ContentPart::Custom(custom) => text_tokens(&custom.data.to_string()),
    }
}

/// One request's copies of the turn's messages. `filtered` is the model-view copy (`filter_model_messages`) and
/// `rounds` the index ranges of its history rounds, oldest first, contiguous and all before the current turn. The
/// delivered copy previews oversized tool results, turns the history's calls to a tool `offered` does not hold into
/// text (a call of the current turn stays a call: the turn captured its menu) and leaves out the oldest whole rounds
/// until it is estimated within `limit`. Returns the filtered messages the request kept (whole, for its message
/// references) and the delivered copy; both have the same messages.
pub(super) fn fit(
    filtered: Vec<ChatMessage>,
    rounds: &[Range<usize>],
    offered: &[Tool],
    limits: Limits,
    limit: u64,
) -> (Vec<ChatMessage>, Vec<ChatMessage>) {
    let names: HashSet<&str> = offered.iter().map(|tool| tool.name.as_str()).collect();
    let mut delivered = preview_tool_results(filtered.clone(), limits.tool_result_chars);
    if let (Some(first), Some(last)) = (rounds.first(), rounds.last()) {
        let current = delivered.split_off(last.end);
        let history = delivered.split_off(first.start);
        delivered.extend(off_menu_as_text(history, &names));
        delivered.extend(current);
    }
    let mut kept = filtered;
    let mut dropped = dropped_rounds(&delivered, rounds, limits.image_input, limit);
    if dropped > 0 {
        if let Some((range, history)) = short_history(&kept, rounds, offered, limits) {
            delivered.splice(range, history);
            dropped = dropped_rounds(&delivered, rounds, limits.image_input, limit);
        }
    }
    if dropped > 0 {
        let cut = rounds[0].start..rounds[dropped - 1].end;
        kept.drain(cut.clone());
        delivered.drain(cut);
    }
    (kept, delivered)
}

fn short_history(
    filtered: &[ChatMessage],
    rounds: &[Range<usize>],
    offered: &[Tool],
    limits: Limits,
) -> Option<(Range<usize>, Vec<ChatMessage>)> {
    let range = rounds.first()?.start..rounds.last()?.end;
    let history = &filtered[range.clone()];
    if limits.tool_result_chars <= REPLAY_PREVIEW_CHARS || !history.iter().any(|message| {
        message.content.tool_responses().iter()
            .any(|response| response.content.chars().nth(REPLAY_PREVIEW_CHARS).is_some())
    }) {
        return None;
    }
    let names = offered.iter().map(|tool| tool.name.as_str()).collect();
    let preview = preview_tool_results(history.to_vec(), REPLAY_PREVIEW_CHARS);
    Some((range, off_menu_as_text(preview, &names)))
}

/// How many of the oldest `rounds` of `messages` leave so the rest is estimated within `limit`. Only history rounds
/// ever leave: when the system instruction and the current turn alone are over the limit, every round leaves and the
/// request still goes.
pub(crate) fn dropped_rounds(messages: &[ChatMessage], rounds: &[Range<usize>], image_input: bool, limit: u64) -> usize {
    let (Some(first), Some(last)) = (rounds.first(), rounds.last()) else {
        return 0;
    };
    let costs: Vec<u64> = rounds.iter().map(|round| estimate(&messages[round.clone()], image_input)).collect();
    let fixed = estimate(&messages[..first.start], image_input) + estimate(&messages[last.end..], image_input);
    let mut history: u64 = costs.iter().sum();
    let mut dropped = 0;
    while dropped < costs.len() && fixed + history > limit {
        history -= costs[dropped];
        dropped += 1;
    }
    dropped
}

/// The text a call leaves in the history when it cannot stay a call (model-visible: `model_text_guard_tests`).
pub(crate) fn call_text(call: &ToolCall) -> String {
    if call.fn_name == "web_search" {
        return "〔我用了 web_search〕".into();
    }
    format!("〔我用了 {}〕{}", call.fn_name, call.fn_arguments)
}

/// The text a tool result leaves in the history when its call became text (model-visible: `model_text_guard_tests`).
pub(crate) fn result_text(name: &str, content: &str) -> String {
    format!("〔{name} 的结果〕{content}")
}

/// #160: an assistant message with a call to a tool `offered` does not hold has every call turned into text
/// (`call_text`), and each tool message answering those calls becomes a user message with the result as text
/// (`result_text`) and its images kept, so the provider never sees a call to a tool it was not offered and the facts
/// stay. Every other message passes unchanged; the count and order of messages never change.
pub(crate) fn off_menu_as_text(messages: Vec<ChatMessage>, offered: &HashSet<&str>) -> Vec<ChatMessage> {
    let mut rewritten: HashMap<String, String> = HashMap::new();
    let mut result = Vec::with_capacity(messages.len());
    for mut message in messages {
        let off_menu = message.role == ChatRole::Assistant
            && message
                .content
                .tool_calls()
                .iter()
                .any(|call| !offered.contains(call.fn_name.as_str()));
        let answers = message.role == ChatRole::Tool
            && message
                .content
                .tool_responses()
                .iter()
                .any(|response| rewritten.contains_key(&response.call_id));
        if off_menu {
            let mut parts = Vec::new();
            for part in message.content.into_parts() {
                parts.push(match part {
                    ContentPart::ToolCall(call) => {
                        let text = call_text(&call);
                        rewritten.insert(call.call_id, call.fn_name);
                        ContentPart::Text(text)
                    }
                    other => other,
                });
            }
            message.content = parts.into();
        } else if answers {
            let mut parts = Vec::new();
            for part in message.content.into_parts() {
                parts.push(match part {
                    ContentPart::ToolResponse(response) => {
                        let name = rewritten.get(&response.call_id).map_or("", String::as_str);
                        ContentPart::Text(result_text(name, &response.content))
                    }
                    other => other,
                });
            }
            message = ChatMessage::user(parts);
        }
        result.push(message);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use genai::chat::Binary;
    use serde_json::json;

    fn call(id: &str, name: &str) -> ToolCall {
        ToolCall {
            call_id: id.into(),
            fn_name: name.into(),
            fn_arguments: json!({"q": id}),
            thought_signatures: None,
        }
    }

    fn result(call: &ToolCall, text: &str) -> ChatMessage {
        super::super::tool_message(call, &json!({"content":[{"type":"text","text":text}]}))
    }

    fn image() -> ContentPart {
        ContentPart::Binary(Binary::from_base64("image/png", "iVBORw0KGgo=", None))
    }

    #[test]
    fn harness_history_budget_limit_is_the_routes_window_times_the_share() {
        assert_eq!(limit(&json!({}), "r"), 52_480, "64000 × 0.82");
        let cfg = |window: Value, share: Value| json!({"harness":{"contextTokens":{"r":window},"historyShare":share}});
        assert_eq!(limit(&cfg(json!(10_000), json!(0.5)), "r"), 5_000, "the route's own window and the share");
        assert_eq!(limit(&cfg(json!(10_000), json!(0.5)), "other"), 32_000, "another route has the default window");
        assert_eq!(recent(&cfg(json!(10_000), json!(null)), "r"), 1_500, "a checkpoint keeps 15% verbatim");
        assert_eq!(window(&cfg(json!(1_000), json!(null)), "r"), 1_000, "the smallest window");
        assert_eq!(window(&cfg(json!(999), json!(null)), "r"), DEFAULT_CONTEXT_TOKENS, "below the smallest");
        assert_eq!(window(&cfg(json!(10_000_000), json!(null)), "r"), 10_000_000, "the largest window");
        assert_eq!(window(&cfg(json!(10_000_001), json!(null)), "r"), DEFAULT_CONTEXT_TOKENS, "above the largest");
        for bad in [json!("8000"), json!(-1), json!(1.5e3), json!(null), json!(true)] {
            assert_eq!(window(&cfg(bad.clone(), json!(null)), "r"), DEFAULT_CONTEXT_TOKENS, "{bad}");
        }
        assert_eq!(share(&cfg(json!(null), json!(0.1))), 0.1, "the smallest share");
        assert_eq!(share(&cfg(json!(null), json!(0.0999))), DEFAULT_HISTORY_SHARE, "below the smallest");
        assert_eq!(share(&cfg(json!(null), json!(0.95))), 0.95, "the largest share");
        assert_eq!(share(&cfg(json!(null), json!(0.9501))), DEFAULT_HISTORY_SHARE, "above the largest");
        assert_eq!(share(&cfg(json!(null), json!("0.5"))), DEFAULT_HISTORY_SHARE);
    }

    #[test]
    fn harness_history_budget_estimate_counts_text_and_every_image() {
        assert_eq!(text_tokens(""), 0);
        assert_eq!(text_tokens("abcd"), 1);
        assert_eq!(text_tokens("abcde"), 2, "ASCII rounds up");
        assert_eq!(text_tokens("你好"), 2, "every other character counts one");
        assert_eq!(text_tokens("ab你"), 2);
        assert_eq!(estimate(&[ChatMessage::user("abcd".to_string())], true), MESSAGE_TOKENS + 1);
        let inbound = ChatMessage::user(vec![ContentPart::Text("abcd".into()), image()]);
        assert_eq!(
            estimate(std::slice::from_ref(&inbound), true),
            MESSAGE_TOKENS + 1 + IMAGE_TOKENS,
            "a replayed inbound image counts"
        );
        assert_eq!(
            estimate(&[inbound], false),
            MESSAGE_TOKENS + 1 + text_tokens(super::super::NO_IMAGE_INPUT),
            "a route without image input counts the text that replaces the image"
        );
        let shot = call("shot", "qq_get_message_images");
        let mut tool = result(&shot, "ok");
        tool.content.push(image());
        let messages = [ChatMessage::assistant(vec![ContentPart::ToolCall(shot.clone())]), tool];
        let with = estimate(&messages, true);
        assert!(with >= IMAGE_TOKENS, "a tool image counts too: {with}");
        assert_eq!(
            with - estimate(&messages, false),
            IMAGE_TOKENS - text_tokens(super::super::NO_IMAGE_INPUT)
        );
    }

    /// The system instruction, two history rounds (the first with a tool call and its result) and a current turn with a
    /// pending tool result; the history rounds are messages 1..5 and 5..7.
    fn sample() -> (Vec<ChatMessage>, Vec<Range<usize>>) {
        let old = call("old-call", "web_search");
        let now = call("now-call", "web_search");
        let messages = vec![
            ChatMessage::system("instruction".to_string()),
            ChatMessage::user("x".repeat(400)),
            ChatMessage::assistant(vec![ContentPart::ToolCall(old.clone())]),
            result(&old, "old result"),
            ChatMessage::assistant("y".repeat(40)),
            ChatMessage::user("z".repeat(400)),
            ChatMessage::assistant("w".repeat(40)),
            ChatMessage::user("latest owner message".to_string()),
            ChatMessage::assistant(vec![ContentPart::ToolCall(now.clone())]),
            result(&now, "pending tool result"),
        ];
        (messages, vec![1..5, 5..7])
    }

    #[test]
    fn harness_history_budget_leaves_out_the_oldest_whole_rounds_and_never_the_current_turn() {
        let (messages, rounds) = sample();
        let total = estimate(&messages, true);
        let first = estimate(&messages[1..5], true);
        assert_eq!(dropped_rounds(&messages, &rounds, true, total), 0, "at the limit nothing is left out");
        assert_eq!(dropped_rounds(&messages, &rounds, true, total - 1), 1, "one token over leaves out the oldest round");
        assert_eq!(dropped_rounds(&messages, &rounds, true, total - first), 1);
        assert_eq!(dropped_rounds(&messages, &rounds, true, total - first - 1), 2);
        assert_eq!(dropped_rounds(&messages, &rounds, true, 0), 2, "only history rounds are ever left out");
        assert_eq!(dropped_rounds(&messages, &[], true, 0), 0, "without history nothing is left out");
        let limits = Limits::from_config(&json!({}));
        let offered = [Tool::new("web_search")];
        let (kept, delivered) = fit(messages.clone(), &rounds, &offered, limits, total - first - 1);
        assert_eq!(delivered.len(), 4, "the system instruction and the current turn stay");
        assert_eq!(kept.len(), delivered.len(), "the kept filtered copy has the same messages");
        assert_eq!(delivered[0].role, ChatRole::System);
        assert_eq!(delivered[1].content.first_text(), Some("latest owner message"), "the owner's latest message stays");
        assert!(
            delivered[3].content.tool_responses().iter().any(|response| response.call_id == "now-call"),
            "the pending tool result stays"
        );
        let (_, one_left) = fit(messages, &rounds, &offered, limits, total - 1);
        let calls: Vec<String> = one_left
            .iter()
            .flat_map(|message| message.content.tool_calls())
            .map(|call| call.call_id.clone())
            .collect();
        let answered: Vec<String> = one_left
            .iter()
            .flat_map(|message| message.content.tool_responses())
            .map(|response| response.call_id.clone())
            .collect();
        assert_eq!(calls, answered, "a call leaves only together with its result");
        assert_eq!(calls, ["now-call"]);
        let (_, unoffered) = fit(sample().0, &rounds, &[], limits, u64::MAX);
        assert!(unoffered[2].content.tool_calls().is_empty(), "a replayed call to a tool not offered becomes text");
        assert_eq!(unoffered[3].role, ChatRole::User, "and its result too");
        assert_eq!(unoffered[8].content.tool_calls().len(), 1, "a call of the current turn stays a call");
        assert_eq!(unoffered[9].role, ChatRole::Tool);
    }

    #[test]
    fn capacity_keeps_the_owned_user_position_when_a_later_tool_adds_an_image_message() {
        let (mut messages, rounds) = sample();
        messages.last_mut().unwrap().content.push(image());
        let route = RouteSpec::implicit("fixture".into());
        let limits = Limits::from_config(&json!({}));
        let tools = [Tool::new("web_search")];
        let output = 128;
        let current_and_system = messages[..1]
            .iter()
            .chain(&messages[7..])
            .cloned()
            .collect();
        let minimum =
            ChatRequest::new(model_messages(current_and_system, true)).with_tools(tools.to_vec());
        let capacity = measure(&wire::payload(&route, &minimum, output, true).unwrap()).input;
        let fitted = Destination {
            route: &route,
            tools: &tools,
            limits,
            output,
            capacity,
            pressure: u64::MAX,
            rejected: None,
        }
        .draft(messages, &rounds, Ok)
        .unwrap();
        assert_eq!(fitted.size.omitted_rounds, 2);
        let adapted_image = fitted.chat.messages.last().unwrap();
        assert_eq!(adapted_image.role, ChatRole::User);
        assert_eq!(adapted_image.content.binaries().len(), 1);
        assert_eq!(
            fitted.current_user_text.as_deref(),
            Some("latest owner message")
        );
        assert_eq!(
            fitted.payload["messages"][1]["content"],
            "latest owner message"
        );
    }

    #[test]
    fn harness_history_budget_turns_calls_to_a_tool_off_the_menu_and_their_results_into_text() {
        let gone = call("gone-call", "qq_send_group_message");
        let also = call("also-call", "web_search");
        let still = call("still-call", "web_search");
        let mut sent = result(&gone, "sent");
        sent.content.push(image());
        let messages = vec![
            ChatMessage::assistant(vec![
                ContentPart::Text("both".into()),
                ContentPart::ToolCall(gone.clone()),
                ContentPart::ToolCall(also.clone()),
            ]),
            sent,
            result(&also, "found"),
            ChatMessage::assistant(vec![ContentPart::ToolCall(still.clone())]),
            result(&still, "found again"),
        ];
        let offered: HashSet<&str> = ["web_search"].into_iter().collect();
        let rewritten = off_menu_as_text(messages, &offered);
        assert_eq!(rewritten.len(), 5, "one message for each");
        assert!(
            rewritten[0].content.tool_calls().is_empty(),
            "every call of a message with an off-menu call becomes text"
        );
        assert_eq!(rewritten[0].content.texts(), ["both", &call_text(&gone)[..], &call_text(&also)[..]]);
        let sent_text = json!({"content":[{"type":"text","text":"sent"}]}).to_string();
        assert_eq!(rewritten[1].role, ChatRole::User, "its result becomes text the owner's side carries");
        assert_eq!(
            rewritten[1].content.first_text(),
            Some(&result_text("qq_send_group_message", &sent_text)[..])
        );
        assert_eq!(rewritten[1].content.binaries().len(), 1, "the result's image stays");
        assert_eq!(rewritten[2].role, ChatRole::User, "the offered call of the same message goes with it");
        assert_eq!(rewritten[3].content.tool_calls().len(), 1, "a message whose calls are all offered keeps them");
        assert_eq!(rewritten[4].role, ChatRole::Tool);
        let none = off_menu_as_text(vec![ChatMessage::assistant(vec![ContentPart::ToolCall(still)])], &HashSet::new());
        assert!(none[0].content.tool_calls().is_empty(), "an empty menu leaves no call");
    }

    #[test]
    fn harness_history_pressure_follows_context_and_share_only() {
        let equal = json!({"harness":{"contextTokens":{"r":1_000_000},"maxTokens":20_000,"maxSteps":8}});
        assert_eq!(window(&equal, "r"), 1_000_000);
        assert_eq!(limit(&equal, "r"), 820_000);
        assert_eq!(recent(&equal, "r"), 150_000);

        let smaller_route = json!({"harness":{"contextTokens":{"r":40_000}}});
        assert_eq!(window(&smaller_route, "r"), 40_000);
        assert_eq!(limit(&smaller_route, "r"), 32_800);
        assert_eq!(recent(&smaller_route, "r"), 6_000);
    }
}
