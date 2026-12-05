//! A run with no agent attached, carried on as a plain tool loop.
//!
//! Tether runs agents and has no loop of its own. A run that is resumed, or
//! a replay that leaves its recording, has lost the agent that was driving
//! it, and something has to make the next call: this does, in the simplest
//! way there is. It runs the tools the model asked for, feeds the results
//! back, and stops when the model asks for none. `tether resume`,
//! `tether replay --live` and the daemon's `Resume` all carry on with it.

use serde_json::json;
use tether_core::{ResumeNext, Run, RunError};
use tether_models::{Block, Completion, CompletionRequest, Message, Role};

/// Where a run had got to: enough to carry on.
pub struct Turn {
    /// The last request made, to copy its model, tools and params.
    pub request: CompletionRequest,
    /// The reply to it.
    pub reply: Completion,
    /// Results of the tool calls the reply asked for that have been made.
    pub results: Vec<Block>,
}

/// A tool call's result as the block that goes back to the model.
pub fn result_block(id: &str, result: &tether_types::ToolResult) -> Block {
    Block::ToolResult {
        id: id.to_owned(),
        content: json!(result.content),
        is_error: result.is_error,
    }
}

/// Carry on from `turn`: run the tools the model asked for, feed the
/// results back, stop when it asks for none. Returns what the model said
/// last.
pub async fn carry_on(run: &mut Run, mut turn: Turn) -> Result<String, RunError> {
    loop {
        let mut said = String::new();
        let mut asked = 0;
        for block in &turn.reply.message.content {
            match block {
                Block::Text { text } => said.push_str(text),
                Block::ToolUse {
                    id,
                    name,
                    arguments,
                } => {
                    asked += 1;
                    // Calls made already have results.
                    if asked > turn.results.len() {
                        let result = run.call_tool(id, name, arguments.clone()).await?;
                        turn.results.push(result_block(id, &result));
                    }
                }
                Block::ToolResult { .. } | Block::Provider { .. } => {}
            }
        }
        match turn.reply.stop_reason.as_deref() {
            Some(reason @ ("refusal" | "max_tokens")) => {
                return Ok(format!("stopped early ({reason}): {said}"));
            }
            _ if turn.results.is_empty() => return Ok(said),
            _ => {}
        }
        let mut request = turn.request;
        request.messages.push(turn.reply.message);
        request.messages.push(Message {
            role: Role::Tool,
            content: turn.results,
        });
        let reply = run.complete(request.clone()).await?;
        turn = Turn {
            request,
            reply,
            results: Vec::new(),
        };
    }
}

/// Carry a resumed run on from where its resume left it: make the request
/// of the step that was under way again, or pick up after the last step
/// that finished.
pub async fn carry_on_resumed(run: &mut Run, next: ResumeNext) -> Result<String, RunError> {
    let turn = match next {
        ResumeNext::Ask(request) => {
            let reply = run.complete(request.clone()).await?;
            Turn {
                request,
                reply,
                results: Vec::new(),
            }
        }
        ResumeNext::Continue {
            request,
            reply,
            results,
        } => Turn {
            request,
            reply: *reply,
            results,
        },
    };
    carry_on(run, turn).await
}
