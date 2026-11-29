//! Chat Completions from the other side: reading a request an agent wrote
//! for it, and writing a response in its shape.
//!
//! This is what lets Tether stand in as the model's endpoint. The agent's
//! request is read into Tether's form so the trace can record it;
//! [`OpenAiCompatAdapter::forward`](super::OpenAiCompatAdapter::forward)
//! carries the request itself to the server untouched. A response is written
//! here only when there is no server body to hand back: a scripted model, or
//! a recording made another way.

use serde_json::{json, Map, Value};

use super::PROVIDER;
use crate::http::provider;
use crate::{Block, Completion, CompletionRequest, Message, ModelError, Role};

/// A Chat Completions request body in Tether's form.
///
/// `model` and `messages` are taken out; every other field is `params` as
/// the agent sent it, `tools` and `stream` included, and `tools` is left
/// empty: those are the agent's own tools, not ones Tether listed.
///
/// A message is taken apart into text, tool calls and a tool result only
/// when it is nothing more than those. Any other (content in parts, an
/// image, a `name`, a role this build does not know) is kept whole as one
/// [`Block::Provider`], and goes back out whole.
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

    let params: Map<String, Value> = fields
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "model" | "messages"))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    Ok(CompletionRequest {
        model: model.to_owned(),
        messages: turns.iter().map(message_from_request).collect(),
        tools: Vec::new(),
        params: Value::Object(params),
    })
}

fn message_from_request(message: &Value) -> Message {
    let role = match message["role"].as_str() {
        Some("system" | "developer") => Role::System,
        Some("assistant") => Role::Assistant,
        Some("tool") => Role::Tool,
        _ => Role::User,
    };
    let content = plain(message).unwrap_or_else(|| {
        vec![Block::Provider {
            provider: PROVIDER.into(),
            block: message.clone(),
        }]
    });
    Message { role, content }
}

/// The blocks of a message that `messages_to_api` would write back as the
/// same message, or `None` for one it would not.
fn plain(message: &Value) -> Option<Vec<Block>> {
    let fields = message.as_object()?;
    let only = |allowed: &[&str]| fields.keys().all(|name| allowed.contains(&name.as_str()));
    let text = |name: &str| fields.get(name).and_then(Value::as_str);
    let mut blocks = Vec::new();
    match text("role")? {
        "system" | "user" if only(&["role", "content"]) => {
            blocks.push(Block::Text {
                text: text("content")?.to_owned(),
            });
        }
        "tool" if only(&["role", "tool_call_id", "content"]) => {
            blocks.push(Block::ToolResult {
                id: text("tool_call_id")?.to_owned(),
                content: json!(text("content")?),
                is_error: false,
            });
        }
        "assistant" if only(&["role", "content", "tool_calls", "refusal"]) => {
            match fields.get("content") {
                None | Some(Value::Null) => {}
                Some(Value::String(text)) if text.is_empty() => {}
                Some(Value::String(text)) => blocks.push(Block::Text { text: text.clone() }),
                Some(_) => return None,
            }
            match fields.get("tool_calls") {
                None | Some(Value::Null) => {}
                Some(calls) => {
                    for call in calls.as_array()? {
                        blocks.push(tool_call(call)?);
                    }
                }
            }
            match fields.get("refusal") {
                None | Some(Value::Null) => {}
                Some(refusal) => blocks.push(Block::Provider {
                    provider: PROVIDER.into(),
                    block: json!({"type": "refusal", "refusal": refusal.as_str()?}),
                }),
            }
        }
        _ => return None,
    }
    // A message with nothing in it would not be written back at all.
    (!blocks.is_empty()).then_some(blocks)
}

/// A function call, when it is one and its arguments are a JSON object.
fn tool_call(call: &Value) -> Option<Block> {
    let fields = call.as_object()?;
    let function = fields.get("function")?.as_object()?;
    let plain = fields.len() == 3 && function.len() == 2 && call["type"] == "function";
    let arguments: Value = serde_json::from_str(function.get("arguments")?.as_str()?).ok()?;
    (plain && arguments.is_object()).then_some(())?;
    Some(Block::ToolUse {
        id: fields.get("id")?.as_str()?.to_owned(),
        name: function.get("name")?.as_str()?.to_owned(),
        arguments,
    })
}

/// `completion` as the body a request that was not streamed gets back.
///
/// `id` is the completion id to give it and `model` the model to name when
/// the completion does not say which one answered. Blocks from another
/// provider are left out. `created` is 0: nothing here reads a clock.
pub fn response_body(completion: &Completion, id: &str, model: &str) -> Value {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    let mut refusal = None;
    for block in &completion.message.content {
        match block {
            Block::Text { text: piece } => text.push_str(piece),
            Block::ToolUse {
                id,
                name,
                arguments,
            } => tool_calls.push(json!({
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()},
            })),
            Block::Provider { provider, block } if provider == PROVIDER => {
                if let Some(said) = block["refusal"].as_str() {
                    refusal = Some(said.to_owned());
                }
            }
            Block::ToolResult { .. } | Block::Provider { .. } => {}
        }
    }
    let finish_reason = completion
        .stop_reason
        .as_deref()
        .unwrap_or(if tool_calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        });
    let mut message = json!({
        "role": "assistant",
        "content": if text.is_empty() { Value::Null } else { json!(text) },
    });
    if !tool_calls.is_empty() {
        message["tool_calls"] = json!(tool_calls);
    }
    if let Some(refusal) = refusal {
        message["refusal"] = json!(refusal);
    }
    // Tokens read from a cache are counted inside `prompt_tokens` here.
    let usage = completion.usage;
    let prompt = usage.input_tokens + usage.cache_read_tokens;
    json!({
        "id": id,
        "object": "chat.completion",
        "created": 0,
        "model": completion.model.as_deref().unwrap_or(model),
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
        "usage": {
            "prompt_tokens": prompt,
            "completion_tokens": usage.output_tokens,
            "total_tokens": prompt + usage.output_tokens,
            "prompt_tokens_details": {"cached_tokens": usage.cache_read_tokens},
        },
    })
}

/// A whole body, as [`response_body`] makes it, as the chunks a streamed
/// request gets back. [`StreamCollector`](super::StreamCollector) collapses
/// the result into `body` again.
///
/// Token counts go in a last chunk only when `usage` is set, which is when
/// the request asked for them with `stream_options.include_usage`.
pub fn response_events(body: &Value, usage: bool) -> Vec<u8> {
    let mut out = String::new();
    let mut chunk = |choices: Value, usage: Option<&Value>| {
        let mut chunk = json!({
            "id": body["id"],
            "object": "chat.completion.chunk",
            "created": body["created"],
            "model": body["model"],
            "choices": choices,
        });
        if let Some(usage) = usage {
            chunk["usage"] = usage.clone();
        }
        out.push_str(&format!("data: {chunk}\n\n"));
    };
    let mut delta = |delta: Value, finish_reason: &Value| {
        chunk(
            json!([{"index": 0, "delta": delta, "finish_reason": finish_reason}]),
            None,
        );
    };

    let choice = &body["choices"][0];
    let message = &choice["message"];
    delta(
        json!({"role": "assistant", "content": message["content"].as_str().unwrap_or_default()}),
        &Value::Null,
    );
    for (index, call) in message["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let mut call = call.clone();
        call["index"] = json!(index);
        delta(json!({"tool_calls": [call]}), &Value::Null);
    }
    if let Some(refusal) = message["refusal"].as_str() {
        delta(json!({"refusal": refusal}), &Value::Null);
    }
    delta(json!({}), &choice["finish_reason"]);
    if usage {
        chunk(json!([]), Some(&body["usage"]));
    }
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}
