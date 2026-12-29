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
        parent_run_id: text(&made["parent"]["run_id"]),
        parent_step: made["parent"]["step"].as_u64().unwrap_or(0),
        rerunnable: made["launched_from"].is_object() && rerunnable(path),
    })
}

/// Whether nothing refuses a rerun of the launched run at `path`. Asked
/// of what a rerun itself asks, so the two cannot disagree; only a
/// launched run's trace is read a second time for it.
fn rerunnable(path: &Path) -> bool {
    tether_core::Recording::load(path)
        .is_ok_and(|recording| tether_core::rerun::refusal(&recording).is_none())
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

/// Put `runs` in the order `ListRuns` gives them: newest first.
///
/// By the time each started and not by the text of it. A trace writes a
/// whole number of milliseconds without its trailing zeros, so `.33Z` is
/// 10 ms before `.34Z` and 1 ms before `.331Z`, and as text it sorts after
/// both. Runs that started in the same instant go by id, and one whose time
/// cannot be read goes last.
pub fn newest_first(runs: &mut [proto::RunSummary]) {
    use time::format_description::well_known::Rfc3339;
    let started =
        |run: &proto::RunSummary| time::OffsetDateTime::parse(&run.started_at, &Rfc3339).ok();
    runs.sort_by(|a, b| (started(b), &b.run_id).cmp(&(started(a), &a.run_id)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, started_at: &str) -> proto::RunSummary {
        proto::RunSummary {
            run_id: id.into(),
            started_at: started_at.into(),
            ..Default::default()
        }
    }

    fn ids(runs: &[proto::RunSummary]) -> Vec<&str> {
        runs.iter().map(|run| run.run_id.as_str()).collect()
    }

    #[test]
    fn newest_first_goes_by_the_time_and_not_by_its_text() {
        // 330 ms is written `.33`, which as text is after `.331`.
        let mut runs = vec![
            run("older", "2026-12-06T18:41:15.33Z"),
            run("newer", "2026-12-06T18:41:15.331Z"),
            run("oldest", "2026-12-06T18:41:15Z"),
        ];

        newest_first(&mut runs);

        assert_eq!(ids(&runs), ["newer", "older", "oldest"]);
    }

    #[test]
    fn newest_first_breaks_a_tie_by_id_and_puts_an_unreadable_time_last() {
        let mut runs = vec![
            run("unreadable", "yesterday"),
            run("run_1_0", "2026-12-06T18:41:15.5Z"),
            run("run_1_1", "2026-12-06T18:41:15.500Z"),
        ];

        newest_first(&mut runs);

        assert_eq!(ids(&runs), ["run_1_1", "run_1_0", "unreadable"]);
    }
}
