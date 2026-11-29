//! The Messages API from the other side: reading a request an agent wrote
//! for it, and writing a response in its shape.
//!
//! This is what lets Tether stand in as the model's endpoint. The agent's
//! request is read into Tether's form so the trace can record it;
//! [`AnthropicAdapter::forward`](super::AnthropicAdapter::forward) carries
//! the request itself to the provider untouched. A response is written here
//! only when there is no provider body to hand back: a scripted model, or a
//! recording made another way.

use serde_json::{json, Map, Value};

use super::{block_to_api, PROVIDER};
use crate::http::provider;
use crate::{Block, Completion, CompletionRequest, Message, ModelError, Role};

/// A Messages API request body in Tether's form.
///
/// `model` and the conversation are taken out; every other field is `params`
/// as the agent sent it, `tools` and `stream` included. The system prompt
/// becomes a leading system message. The tool list stays in `params` whole,
/// so [`request_body`](super::request_body) of the result is the request the
/// agent made, and `tools` is left empty: those are the agent's own tools,
/// not ones Tether listed.
///
/// A block is read as text, a tool call or a tool result only when it is
/// nothing more than that. One with any other field (`cache_control`,
/// citations, a result holding an image) is kept whole as a
/// [`Block::Provider`], so nothing the agent wrote is dropped.
pub fn decode_request(body: &Value) -> Result<CompletionRequest, ModelError> {
    let fields = body
        .as_object()
        .ok_or_else(|| provider("the request body must be a JSON object"))?;
    let model = fields
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| provider("the request has no model"))?;
    let turns = fields
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| provider("the request has no messages list"))?;

    let mut messages = Vec::with_capacity(turns.len() + 1);
    match fields.get("system") {
        None | Some(Value::Null) => {}
        Some(system) => messages.push(Message {
            role: Role::System,
            content: content(system).ok_or_else(|| provider("system must be text or a list"))?,
        }),
    }
    for turn in turns {
        let role = match turn["role"].as_str() {
            Some("user") => Role::User,
            Some("assistant") => Role::Assistant,
            Some("system") => Role::System,
            other => {
                return Err(provider(format!(
                    "a message has the role {other:?}; expected user or assistant"
                )))
            }
        };
        messages.push(Message {
            role,
            content: content(&turn["content"])
                .ok_or_else(|| provider("message content must be text or a list"))?,
        });
    }

    let params: Map<String, Value> = fields
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "model" | "messages" | "system"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Ok(CompletionRequest {
        model: model.to_owned(),
        messages,
        tools: Vec::new(),
        params: Value::Object(params),
    })
}

/// Message content, which the API takes as one string or a list of blocks.
fn content(value: &Value) -> Option<Vec<Block>> {
    match value {
        Value::String(text) => Some(vec![Block::Text { text: text.clone() }]),
        Value::Array(blocks) => Some(blocks.iter().map(block_from_request).collect()),
        _ => None,
    }
}

/// A block of a request. Only a block that [`block_to_api`] would write
/// back exactly as it is becomes one of Tether's own.
fn block_from_request(block: &Value) -> Block {
    let kept = || Block::Provider {
        provider: PROVIDER.into(),
        block: block.clone(),
    };
    let Some(fields) = block.as_object() else {
        return kept();
    };
    let only = |allowed: &[&str]| fields.keys().all(|name| allowed.contains(&name.as_str()));
    let text = |name: &str| fields.get(name).and_then(Value::as_str).map(str::to_owned);
    match fields.get("type").and_then(Value::as_str) {
        Some("text") if only(&["type", "text"]) => match text("text") {
            Some(text) => Block::Text { text },
            None => kept(),
        },
        Some("tool_use") if only(&["type", "id", "name", "input"]) => {
            match (text("id"), text("name"), fields.get("input")) {
                (Some(id), Some(name), Some(input)) => Block::ToolUse {
                    id,
                    name,
                    arguments: input.clone(),
                },
                _ => kept(),
            }
        }
        Some("tool_result") if only(&["type", "tool_use_id", "content", "is_error"]) => {
            let is_error = match fields.get("is_error") {
                None => Some(false),
                Some(flag) => flag.as_bool(),
            };
            // Content that is not plain text would be turned into text on
            // the way back out, so it is not taken apart here.
            match (text("tool_use_id"), text("content"), is_error) {
                (Some(id), Some(content), Some(is_error)) => Block::ToolResult {
                    id,
                    content: json!(content),
                    is_error,
                },
                _ => kept(),
            }
        }
        _ => kept(),
    }
}

/// `completion` as the message a request that was not streamed gets back.
///
/// `id` is the message id to give it and `model` the model to name when the
/// completion does not say which one answered. Blocks from another provider
/// are left out, as they are from a request.
pub fn response_body(completion: &Completion, id: &str, model: &str) -> Value {
    let content: Vec<Value> = completion
        .message
        .content
        .iter()
        .filter_map(block_to_api)
        .collect();
    let calls_a_tool = content.iter().any(|block| block["type"] == "tool_use");
    let stop_reason = completion
        .stop_reason
        .as_deref()
        .unwrap_or(if calls_a_tool { "tool_use" } else { "end_turn" });
    json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": completion.model.as_deref().unwrap_or(model),
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": completion.usage.input_tokens,
            "output_tokens": completion.usage.output_tokens,
            "cache_read_input_tokens": completion.usage.cache_read_tokens,
            "cache_creation_input_tokens": completion.usage.cache_write_tokens,
        },
    })
}

/// A whole message, as [`response_body`] makes it, as the event stream a
/// streamed request gets back. [`StreamCollector`](super::StreamCollector)
/// collapses the result into `message` again.
///
/// Text and tool input each arrive as one delta. Any other block arrives
/// whole in the event that starts it.
pub fn response_events(message: &Value) -> Vec<u8> {
    let mut out = String::new();
    let mut event = |name: &str, data: Value| {
        out.push_str(&format!("event: {name}\ndata: {data}\n\n"));
    };

    let mut start = message.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["stop_sequence"] = Value::Null;
    event(
        "message_start",
        json!({"type": "message_start", "message": start}),
    );

    for (index, block) in message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let (opening, delta) = match block["type"].as_str() {
            Some("text") => {
                let mut opening = block.clone();
                opening["text"] = json!("");
                let text = block["text"].as_str().unwrap_or_default();
                let delta = json!({"type": "text_delta", "text": text});
                (opening, (!text.is_empty()).then_some(delta))
            }
            Some("tool_use") => {
                let mut opening = block.clone();
                opening["input"] = json!({});
                let input = block["input"].to_string();
                let delta = json!({"type": "input_json_delta", "partial_json": input});
                (opening, Some(delta))
            }
            _ => (block.clone(), None),
        };
        event(
            "content_block_start",
            json!({"type": "content_block_start", "index": index, "content_block": opening}),
        );
        if let Some(delta) = delta {
            event(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": index, "delta": delta}),
            );
        }
        event(
            "content_block_stop",
            json!({"type": "content_block_stop", "index": index}),
        );
    }

    event(
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": message["stop_reason"],
                "stop_sequence": message["stop_sequence"],
            },
            "usage": {"output_tokens": message["usage"]["output_tokens"]},
        }),
    );
    event("message_stop", json!({"type": "message_stop"}));
    out.into_bytes()
}
