//! Materialize the exact body we measure and send. The pinned client's
//! adapter merges `extra_body` last, replacing the empty request's fields.
use super::routes::{Protocol, RouteSpec};
use genai::chat::{ChatMessage, ChatRequest, ChatRole, ContentPart, ReasoningEffort, ToolName};
use serde_json::{json, Value};

pub(super) fn tool_free_request(system: String, input: String) -> ChatRequest {
    let mut messages = Vec::with_capacity(2);
    if !system.is_empty() {
        messages.push(ChatMessage::system(system));
    }
    messages.push(ChatMessage::user(input));
    ChatRequest::new(messages).with_tools(Vec::<genai::chat::Tool>::new())
}

/// The pinned adapters normally infer an effort from a model-name suffix before
/// merging our final body. Both OpenAI adapters omit Budget values, which lets
/// wire::payload own explicit efforts without inventing one for the Max model.
pub(super) fn options(payload: Value) -> genai::chat::ChatOptions {
    let mut options = genai::chat::ChatOptions::default();
    if payload["model"] == "qwen4-max" {
        options = options.with_reasoning_effort(ReasoningEffort::Budget(0));
    }
    options.with_extra_body(payload)
}

pub(super) fn payload(
    route: &RouteSpec,
    request: &ChatRequest,
    max_tokens: u32,
    streaming: bool,
) -> Result<Value, String> {
    let model = genai::ModelName::new(route.model.as_str());
    let (_, name) = model.namespace_and_name();
    let (effort, name) = match route.effort.as_deref() {
        Some(keyword) => (ReasoningEffort::from_keyword(keyword), name),
        // Here the suffix is part of the provider model identifier.
        None if name == "qwen4-max" => (None, name),
        None => ReasoningEffort::from_model_name(name),
    };
    let mut body = json!({"model": name, "stream": streaming});
    let responses = route.protocol == Protocol::Responses;
    let effort = effort.and_then(|value| value.as_keyword()).map(|keyword| {
        if keyword == "zero" {
            "none"
        } else {
            keyword
        }
    });
    if responses {
        body["store"] = json!(false);
        body["max_output_tokens"] = json!(max_tokens);
        if let Some(effort) = effort {
            body["reasoning"] = json!({"effort":effort});
        }
    } else {
        if streaming {
            body["stream_options"] = json!({"include_usage": true});
        }
        let completion_cap = ["gpt-5", "gpt-6", "o1", "o3", "o4"]
            .iter()
            .any(|prefix| name.starts_with(prefix));
        body[if completion_cap {
            "max_completion_tokens"
        } else {
            "max_tokens"
        }] = json!(max_tokens);
        if let Some(effort) = effort {
            body["reasoning_effort"] = json!(effort);
        }
    }
    if let Some(tools) = &request.tools {
        // An ordinary HER function named web_search is never a hosted capability.
        if tools.iter().any(|t| t.name == ToolName::WebSearch) && !responses {
            return Err("native search requires responses".into());
        }
        body["tools"] = Value::Array(tools.iter().map(|tool| {
            if tool.name == ToolName::WebSearch {
                return json!({"type":"web_search"});
            }
            let mut function = json!({
                "name":tool.name, "description":tool.description, "parameters":tool.schema, "strict":false
            });
            if responses {
                function["type"] = json!("function");
                function
            } else {
                json!({"type":"function", "function":function})
            }
        }).collect());
    }
    let mut messages = Vec::with_capacity(request.messages.len());
    if let Some(system) = &request.system {
        messages.push(json!({"role":"system", "content":system}));
    }
    for message in &request.messages {
        let content = &message.content;
        match message.role {
            ChatRole::System => {
                messages.push(json!({"role":"system","content":content.joined_texts()}))
            }
            ChatRole::User if content.is_text_only() => {
                messages.push(
                    json!({"role":"user","content":content.joined_texts().unwrap_or_default()}),
                );
            }
            ChatRole::User => {
                let mut parts = Vec::new();
                for part in content.iter() {
                    parts.push(match part {
                        ContentPart::Text(text) if responses => {
                            json!({"type":"input_text","text":text})
                        }
                        ContentPart::Binary(image) if responses && image.is_image() => {
                            json!({"type":"input_image","image_url":image.clone().into_url()})
                        }
                        ContentPart::Text(text) => json!({"type":"text", "text":text}),
                        ContentPart::Binary(image) if image.is_image() => {
                            json!({"type":"image_url","image_url":{"url":image.clone().into_url()}})
                        }
                        _ => return Err("unsupported harness input part".into()),
                    });
                }
                messages.push(json!({"role":"user","content":parts}));
            }
            ChatRole::Assistant if responses => {
                let text = content.texts().join("\n\n");
                if !text.is_empty() {
                    messages.push(json!({"role":"assistant","content":text}));
                }
                for call in content.tool_calls() {
                    messages.push(json!({"type":"function_call","call_id":call.call_id,
                        "name":call.fn_name,"arguments":call.fn_arguments.to_string()}));
                }
            }
            ChatRole::Assistant => messages.push(assistant(message)),
            ChatRole::Tool => {
                for response in content.tool_responses() {
                    messages.push(if responses {
                        json!({"type":"function_call_output", "call_id":response.call_id, "output":response.content})
                    } else {
                        json!({"role":"tool", "tool_call_id":response.call_id, "content":response.content})
                    });
                }
            }
        }
    }
    body[if responses { "input" } else { "messages" }] = Value::Array(messages);
    Ok(body)
}

fn assistant(message: &ChatMessage) -> Value {
    let content = &message.content;
    let mut result = json!({"role":"assistant", "content":content.texts().join("\n\n")});
    let calls = content.tool_calls();
    if !calls.is_empty() {
        result["tool_calls"] = Value::Array(
            calls
                .into_iter()
                .map(|call| {
                    json!({"id":call.call_id, "type":"function", "function":{
                        "name":call.fn_name, "arguments":call.fn_arguments.to_string()
                    }})
                })
                .collect(),
        );
    }
    let mut reasoning = Vec::new();
    let mut details = Vec::new();
    for part in content.iter() {
        match part {
            ContentPart::ReasoningContent(text) => reasoning.push(text.as_str()),
            ContentPart::Custom(item)
                if item.typ().is_some_and(|t| t.starts_with("reasoning."))
                    && item
                        .adapter_kind()
                        .is_none_or(|kind| kind == genai::adapter::AdapterKind::OpenAI) =>
            {
                details.push(&item.data);
            }
            _ => {}
        }
    }
    if !reasoning.is_empty() {
        result["reasoning_content"] = json!(reasoning.join("\n"));
    }
    if !details.is_empty() {
        result["reasoning_details"] = json!(details);
    }
    result
}
