//! A run in one message, read from its trace.
//!
//! `ListRuns` answers from the traces and from nothing else: the summary of
//! a run the daemon holds and of one it has never seen are made the same
//! way, so they cannot disagree.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use tether_types::BudgetSnapshot;

use crate::proto;

/// The few envelope fields every line is read for. The rest of a line,
/// its payload above all, is skipped and not built.
#[derive(Deserialize)]
struct Head {
    run: String,
    seq: u64,
    ts: String,
    step: u64,
    r#type: String,
}

fn state(word: &str) -> proto::RunState {
    match word {
        "created" => proto::RunState::Created,
        "running" => proto::RunState::Running,
        "suspended" => proto::RunState::Suspended,
        "halted" => proto::RunState::Halted,
        "finished" => proto::RunState::Finished,
        _ => proto::RunState::Unknown,
    }
}

fn budget(data: &Value) -> Option<proto::Budget> {
    let snapshot: BudgetSnapshot = serde_json::from_value(data.clone()).ok()?;
    Some(proto::Budget {
        tokens_used: snapshot.tokens_used,
        tokens_limit: snapshot.tokens_limit,
        usd_used: snapshot.usd_used,
        usd_limit: snapshot.usd_limit,
        wall_secs_used: snapshot.wall_secs_used,
        wall_secs_limit: snapshot.wall_secs_limit,
        tool_calls_used: snapshot.tool_calls_used,
        tool_calls_limit: snapshot.tool_calls_limit,
    })
}

/// The `data` of the event on `line`.
fn data(line: &str) -> Value {
    let mut event: Value = serde_json::from_str(line).unwrap_or(Value::Null);
    event["data"].take()
}

/// The summary of the trace at `path`, or `None` if it is not a trace: it
/// cannot be read, or does not start with `run.created`.
///
/// Reading stops at the first line that is not an event, which in a trace
/// being written is the line being written.
pub(crate) fn of_trace(path: &Path) -> Option<proto::RunSummary> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let first = lines.next()?;
    let created: Head = serde_json::from_str(first).ok()?;
    if created.r#type != "run.created" {
        return None;
    }
    let (mut last_state, mut last_budget) = (None, None);
    let (mut last_seq, mut steps, mut updated_at) = (created.seq, created.step, created.ts.clone());
    for line in lines {
        let Ok(head) = serde_json::from_str::<Head>(line) else {
            break;
        };
        match head.r#type.as_str() {
            "run.state" => last_state = Some(line),
            // The closing event carries the budget as the run ended, which
            // is later than its last tick.
            "budget.tick" | "run.finished" => last_budget = Some(line),
            _ => {}
        }
        (last_seq, steps, updated_at) = (head.seq, head.step, head.ts);
    }

    let made = data(first);
    let moved = last_state.map(data).unwrap_or(Value::Null);
    let spent = last_budget.map(data).and_then(|data| {
        // `run.finished` holds the snapshot under `budget`; a tick is one.
        budget(data.get("budget").unwrap_or(&data))
    });
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    Some(proto::RunSummary {
        run_id: created.run,
        trace_path: path.to_string_lossy().into_owned(),
        agent: text(&made["agent"]),
        provider: text(&made["model"]["provider"]),
        sandbox: text(&made["sandbox"]["backend"]),
        model_only: made["model_only"].as_bool().unwrap_or(false),
        state: state(moved["state"].as_str().unwrap_or("created")).into(),
        state_reason: text(&moved["reason"]),
        started_at: created.ts,
        updated_at,
        last_seq,
        steps,
        budget: spent,
        live: false,
    })
}

/// The traces in `dir`: every `*.jsonl` file directly inside it.
pub(crate) fn traces_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect()
}
