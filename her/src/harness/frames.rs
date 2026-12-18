//! Verify the provider identities and terminal facts the SDK's accumulated content omits.
//! Only the completed SDK output can enter the tool loop.
use super::routes::Protocol;
use crate::model_failure::Failure;
use genai::chat::{ContentPart, StopReason, StreamEnd};
use serde_json::Value;
use std::collections::{btree_map::Entry, BTreeMap};

#[derive(Default)]
pub(super) struct Frames {
    pub(super) search: super::search::Activity,
    calls: BTreeMap<u64, Proposal>,
    ended: bool,
    final_text: Option<String>,
    pub(super) received: bool,
    pub(super) usage: Option<genai::chat::Usage>,
    pub(super) usage_late: bool,
    pub(super) failure: Option<Failure>,
}

struct Proposal {
    item: Option<String>,
    id: String,
    name: String,
    arguments: String,
    done: bool,
}

fn invalid() -> Failure {
    Failure::new("backend", "INVALID_TOOL_STREAM")
}

fn truncated() -> Failure {
    Failure::new("output-truncated", "MAX_OUTPUT_TOKENS")
}

fn refusal() -> Failure {
    Failure::new("refusal", "MODEL_REFUSAL")
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, Failure> {
    value[key]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(invalid)
}

impl Frames {
    pub(super) fn new(mode: super::routes::Search) -> Self {
        Self {
            search: super::search::Activity::new(mode),
            ..Default::default()
        }
    }

    pub(super) fn observe(&mut self, protocol: Protocol, frame: &Value) {
        self.received = true;
        let counters = match protocol {
            Protocol::ChatCompletions => &frame["usage"],
            Protocol::Responses => &frame["response"]["usage"],
        };
        if counters.is_object() {
            self.usage_late = self.ended;
            self.usage = super::usage::parse(counters);
        }
        if protocol == Protocol::Responses {
            if let Err(error) = self.search.observe(frame) {
                self.failure.get_or_insert(error);
            }
        }
        if self.failure.is_none() {
            self.failure = match protocol {
                Protocol::ChatCompletions => self.chat(frame),
                Protocol::Responses => self.responses(frame),
            }
            .err();
        }
    }

    fn chat(&mut self, frame: &Value) -> Result<(), Failure> {
        let choice = &frame["choices"][0];
        let delta = &choice["delta"];
        if chat_refusal(frame) {
            return Err(refusal());
        }
        if choice["finish_reason"] == "length" {
            return Err(truncated());
        }
        if !delta["tool_calls"].is_null() {
            if self.ended {
                return Err(invalid());
            }
            for part in delta["tool_calls"].as_array().ok_or_else(invalid)? {
                let index = part["index"].as_u64().ok_or_else(invalid)?;
                let function = &part["function"];
                if !part["type"].is_null() && part["type"] != "function" {
                    return Err(invalid());
                }
                let call = match self.calls.entry(index) {
                    Entry::Occupied(slot) => {
                        let call = slot.into_mut();
                        if (!part["id"].is_null() && part["id"] != call.id)
                            || (!function["name"].is_null() && function["name"] != call.name)
                        {
                            return Err(invalid());
                        }
                        call
                    }
                    Entry::Vacant(slot) => slot.insert(Proposal {
                        item: None,
                        id: field(part, "id")?.to_owned(),
                        name: field(function, "name")?.to_owned(),
                        arguments: String::new(),
                        done: false,
                    }),
                };
                // The SDK drops a non-string fragment. Verify the original
                // stream before accepting its reconstructed call.
                if let Some(piece) = function.get("arguments") {
                    call.arguments.push_str(piece.as_str().ok_or_else(invalid)?);
                }
            }
        }
        self.ended |= !choice["finish_reason"].is_null();
        Ok(())
    }

    fn responses(&mut self, frame: &Value) -> Result<(), Failure> {
        let index = || frame["output_index"].as_u64().ok_or_else(invalid);
        let item = &frame["item"];
        let response = &frame["response"];
        match frame["type"].as_str() {
            Some("response.refusal.delta" | "response.refusal.done") => return Err(refusal()),
            Some("response.output_item.added" | "response.output_item.done") => {
                if item["type"] == "function_call" {
                    self.item(index()?, item, frame["type"] == "response.output_item.done")?;
                } else if is_refusal(item) {
                    return Err(refusal());
                }
            }
            Some(
                "response.function_call_arguments.delta" | "response.function_call_arguments.done",
            ) => {
                let proposal = self.calls.get_mut(&index()?).ok_or_else(invalid)?;
                if proposal.item.as_deref() != Some(field(frame, "item_id")?) {
                    return Err(invalid());
                }
                if frame["type"] == "response.function_call_arguments.delta" {
                    if proposal.done {
                        return Err(invalid());
                    }
                    proposal
                        .arguments
                        .push_str(frame["delta"].as_str().ok_or_else(invalid)?);
                } else {
                    proposal.finish(field(frame, "arguments")?)?;
                }
            }
            Some("response.completed") => {
                self.ended = true;
                if response["status"] != "completed" || !response["error"].is_null() {
                    return Err(invalid());
                }
                if let Some(items) = response["output"].as_array() {
                    let mut text = String::new();
                    let mut count = 0;
                    for (i, item) in items.iter().enumerate() {
                        if is_refusal(item) {
                            return Err(refusal());
                        }
                        match item["type"].as_str() {
                            Some("reasoning" | "web_search_call") => {}
                            Some("message") => text.push_str(&message_text(item)?),
                            Some("function_call") => {
                                self.item(i as u64, item, true)?;
                                count += 1;
                            }
                            _ => return Err(invalid()),
                        }
                    }
                    if count != self.calls.len() {
                        return Err(invalid());
                    }
                    self.final_text = Some(text);
                }
                if self.calls.values().any(|call| !call.done) {
                    return Err(invalid());
                }
            }
            Some("response.incomplete") => {
                self.ended = true;
                return Err(match response["incomplete_details"]["reason"].as_str() {
                    Some("content_filter") => refusal(),
                    Some("max_output_tokens") => truncated(),
                    _ => Failure::new("backend", "UNSAFE_FINISH_REASON"),
                });
            }
            Some("response.failed") => {
                return Err(crate::model_failure::json_output_failure(response)
                    .unwrap_or_else(|| Failure::new("backend", "RESPONSE_FAILED")));
            }
            _ => {}
        }
        Ok(())
    }

    fn item(&mut self, index: u64, item: &Value, done: bool) -> Result<(), Failure> {
        let id = field(item, "call_id")?;
        let name = field(item, "name")?;
        let item_id = field(item, "id")?;
        let call = self.calls.entry(index).or_insert_with(|| Proposal {
            item: Some(item_id.to_owned()),
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: String::new(),
            done: false,
        });
        if call.id != id || call.name != name || call.item.as_deref() != Some(item_id) {
            return Err(invalid());
        }
        if done {
            if !item["status"].is_null() && item["status"] != "completed" {
                return Err(invalid());
            }
            call.finish(field(item, "arguments")?)?;
        }
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        protocol: Protocol,
        end: &mut StreamEnd,
    ) -> Result<(), Failure> {
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        if !self.ended && protocol == Protocol::Responses {
            return Err(Failure::new("network", "INCOMPLETE_STREAM"));
        }
        if protocol == Protocol::Responses {
            // Do not replay provider-owned IDs, hidden reasoning or encrypted continuation data.
            end.captured_response_id = None;
            end.captured_reasoning_content = None;
            let content = end.captured_content.take().unwrap_or_default();
            let text = self.final_text.take().or_else(|| content.joined_texts());
            let mut parts = Vec::new();
            if let Some(text) = text.filter(|s| !s.is_empty()) {
                parts.push(ContentPart::Text(text));
            }
            for part in content {
                if let ContentPart::ToolCall(mut call) = part {
                    call.thought_signatures = None;
                    parts.push(ContentPart::ToolCall(call));
                }
            }
            end.captured_content = Some(parts.into());
        }
        let calls = end
            .captured_content
            .as_ref()
            .map(|content| content.tool_calls())
            .unwrap_or_default();
        if calls.len() != self.calls.len()
            || calls
                .iter()
                .zip(self.calls.values())
                .any(|(call, proposal)| {
                    call.call_id != proposal.id
                        || call.fn_name != proposal.name
                        || !proposal.matches_arguments(protocol, &call.fn_arguments)
                })
        {
            return Err(invalid());
        }
        match end.captured_stop_reason {
            Some(StopReason::MaxTokens(_)) => Err(truncated()),
            Some(StopReason::ContentFilter(_)) => Err(refusal()),
            Some(StopReason::Completed(_))
                if protocol == Protocol::Responses || calls.is_empty() =>
            {
                Ok(())
            }
            Some(StopReason::ToolCall(_)) if !calls.is_empty() => Ok(()),
            _ => Err(Failure::new("backend", "UNSAFE_FINISH_REASON")),
        }
    }
}

impl Proposal {
    fn matches_arguments(&self, protocol: Protocol, captured: &Value) -> bool {
        match serde_json::from_str::<Value>(&self.arguments) {
            Ok(args) => args.is_object() && &args == captured,
            // Chat retains unparseable JSON verbatim. Only the exact text can
            // reach schema validation for a paired refusal instead of dispatch.
            Err(_) => {
                protocol == Protocol::ChatCompletions
                    && !self.arguments.trim().is_empty()
                    && captured.as_str() == Some(self.arguments.as_str())
            }
        }
    }

    fn finish(&mut self, arguments: &str) -> Result<(), Failure> {
        if self.arguments.is_empty() {
            self.arguments.push_str(arguments);
        }
        if self.arguments != arguments {
            return Err(invalid());
        }
        self.done = true;
        Ok(())
    }
}

pub(super) fn message_text(item: &Value) -> Result<String, Failure> {
    if item["role"] != "assistant" || (!item["status"].is_null() && item["status"] != "completed") {
        return Err(Failure::new("backend", "UNSAFE_FINISH_REASON"));
    }
    let mut text = String::new();
    for part in item["content"].as_array().ok_or_else(invalid)? {
        if part["type"] != "output_text" {
            return Err(invalid());
        }
        text.push_str(part["text"].as_str().ok_or_else(invalid)?);
    }
    Ok(text)
}

fn chat_refusal(frame: &Value) -> bool {
    frame["choices"].as_array().is_some_and(|choices| {
        choices.iter().any(|choice| {
            choice["finish_reason"] == "content_filter"
                || ["delta", "message"].iter().any(|part| {
                    let refused = &choice[*part]["refusal"];
                    refused == true || refused.as_str().is_some_and(|s| !s.is_empty())
                })
        })
    })
}

pub(super) fn is_refusal(item: &Value) -> bool {
    item["type"] == "refusal"
        || item["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|part| part["type"] == "refusal"))
}

/// A tool-free job accepts only an unfiltered final message. The SDK otherwise
/// returns text alongside a refusal and drops the unsupported output items.
pub(super) fn tool_free_text(
    protocol: Protocol,
    response: &genai::chat::ChatResponse,
) -> Result<String, Failure> {
    let raw = response.captured_raw_body.as_ref().ok_or_else(invalid)?;
    if let Some(failure) = crate::model_failure::json_output_failure(raw) {
        return Err(failure);
    }
    if chat_refusal(raw) || matches!(response.stop_reason, Some(StopReason::ContentFilter(_))) {
        return Err(refusal());
    }
    if !matches!(response.stop_reason, Some(StopReason::Completed(_))) {
        return Err(Failure::new("backend", "UNSAFE_FINISH_REASON"));
    }
    if protocol == Protocol::Responses {
        let output = raw["output"].as_array().ok_or_else(invalid)?;
        if output.iter().any(is_refusal) {
            return Err(refusal());
        }
        if raw["status"] != "completed" {
            return Err(Failure::new("backend", "UNSAFE_FINISH_REASON"));
        }
        let mut text = String::new();
        for item in output {
            match item["type"].as_str() {
                Some("reasoning") => {}
                Some("message") => text.push_str(&message_text(item)?),
                _ => return Err(Failure::new("backend", "UNEXPECTED_JOB_OUTPUT")),
            }
        }
        return Ok(text);
    }
    if !response.content.tool_calls().is_empty() {
        return Err(Failure::new("backend", "UNEXPECTED_JOB_OUTPUT"));
    }
    Ok(response.content.joined_texts().unwrap_or_default())
}
