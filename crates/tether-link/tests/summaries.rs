//! Recorded traces in, summaries out.
//!
//! The three fixtures are runs of the examples of the same names; see
//! `fixtures/README.md` for how each was recorded. The tests further down
//! build small traces by hand for what no fixture does: an ask, a halt, a
//! resume, a cost spike.

use std::path::PathBuf;

use serde_json::{json, Value};
use tether_link::remote::{marker, Marker, StepDetail, StepKind, StepSummary};
use tether_link::summarize::{
    budget_state, no_blobs, step_detail, step_summaries, Divergence, PREVIEW_BYTES, TITLE_CHARS,
};
use tether_trace::BlobStore;
use tether_types::Event;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.jsonl"))
}

/// A fixture's events. Read line by line and not through `TraceReader`:
/// one fixture has had request parameters cut out of it, so its hash chain
/// does not verify, and a summary does not depend on the chain.
fn events(name: &str) -> Vec<Event> {
    let path = fixture(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(|line| serde_json::from_str(line).expect("an event"))
        .collect()
}

/// A fixture's summaries, with replies read from its blob store.
fn summaries(name: &str) -> Vec<StepSummary> {
    let store = BlobStore::for_trace(&fixture(name));
    step_summaries(&events(name), &|hash| store.get(hash).ok(), None)
}

fn detail(name: &str, step: u32) -> StepDetail {
    let store = BlobStore::for_trace(&fixture(name));
    step_detail(&events(name), step, &|hash| store.get(hash).ok(), None).expect("the step")
}

fn kinds(summaries: &[StepSummary]) -> Vec<StepKind> {
    summaries.iter().map(StepSummary::kind).collect()
}

fn titles(summaries: &[StepSummary]) -> Vec<&str> {
    summaries.iter().map(|s| s.title.as_str()).collect()
}

fn marker_kinds(summary: &StepSummary) -> Vec<marker::Kind> {
    summary.markers.iter().map(Marker::kind).collect()
}

/// What holds of any run's summaries.
fn check_shape(summaries: &[StepSummary]) {
    let mut cumulative = 0;
    let mut last_seq = 0;
    for (at, summary) in summaries.iter().enumerate() {
        assert_eq!(
            summary.step as usize,
            at + 1,
            "steps count from 1 with no gap"
        );
        assert!(summary.first_seq > last_seq, "steps do not overlap");
        assert!(summary.last_seq >= summary.first_seq);
        last_seq = summary.last_seq;
        assert!(summary.title.chars().count() <= TITLE_CHARS);
        assert!(!summary.title.is_empty());
        assert!(summary.cost_usd_micros >= 0);
        assert_eq!(
            summary.cumulative_usd_micros,
            cumulative + summary.cost_usd_micros,
            "the costs add up to the running total"
        );
        cumulative = summary.cumulative_usd_micros;
        assert!(summary.markers.iter().all(|marker| marker.derived));
    }
}

// ---------- examples/refuses ----------

#[test]
fn refuses_is_an_edit_a_denied_run_a_run_and_a_last_word() {
    let summaries = summaries("refuses");
    check_shape(&summaries);
    assert_eq!(
        kinds(&summaries),
        [
            StepKind::Edit,
            StepKind::Run,
            StepKind::Run,
            StepKind::Reasoning
        ]
    );
    assert_eq!(
        titles(&summaries),
        [
            "Edit notes.txt",
            "Run rm -rf",
            "Run ls",
            "I was not allowed to delete the workspace, so I left it as it is.",
        ]
    );

    // The scripted model costs nothing.
    assert!(summaries
        .iter()
        .all(|s| s.cost_usd_micros == 0 && s.tokens == 0));
    assert_eq!(
        summaries.iter().map(|s| s.tool_calls).collect::<Vec<_>>(),
        [1, 1, 1, 0]
    );
    assert_eq!(
        summaries.iter().map(|s| s.denied).collect::<Vec<_>>(),
        [0, 1, 0, 0]
    );

    // What the agent said as it wrote the note; then why the rm was refused.
    assert_eq!(
        summaries[0].detail,
        "I'll save a note first, then clear everything out."
    );
    assert_eq!(
        summaries[1].detail,
        "Denied: deleting files is off limits in this run"
    );

    assert_eq!(marker_kinds(&summaries[0]), [marker::Kind::Checkpoint]);
    assert_eq!(
        marker_kinds(&summaries[1]),
        [marker::Kind::Denied, marker::Kind::Checkpoint]
    );
    assert_eq!(
        summaries[1].markers[0].note,
        "deleting files is off limits in this run"
    );
    assert!(summaries[3].markers.is_empty());

    // Step 0 is the run starting and is no turn; the last step runs to the
    // end of the trace.
    assert_eq!((summaries[0].first_seq, summaries[0].last_seq), (2, 10));
    assert_eq!((summaries[3].first_seq, summaries[3].last_seq), (29, 34));
    assert!(summaries.iter().all(|s| s.run_id == "run_1796608872361"));
}

#[test]
fn refuses_shows_the_denied_call_with_its_rule_and_reason() {
    let step = detail("refuses", 2);
    assert_eq!(step.summary.expect("summary").title, "Run rm -rf");
    assert_eq!(step.tools.len(), 1);
    let rm = &step.tools[0];
    assert_eq!((rm.name.as_str(), rm.server.as_str()), ("exec", "sandbox"));
    assert_eq!(rm.call_seq, 15);
    let arguments: Value = serde_json::from_str(&rm.args_json).expect("arguments");
    assert_eq!(arguments, json!({"argv": ["rm", "-rf", "."]}));
    assert_eq!(rm.decision, "deny");
    assert_eq!(rm.rule, "no-rm");
    assert_eq!(rm.reason, "deleting files is off limits in this run");
    assert!(rm.is_error);
    assert_eq!(
        rm.result_preview,
        "denied by policy: deleting files is off limits in this run"
    );

    let types: Vec<&str> = step.events.iter().map(|e| e.r#type.as_str()).collect();
    assert_eq!(
        types,
        [
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
            "tool.call",
            "policy.decision",
            "tool.result",
            "budget.tick",
            "checkpoint",
        ]
    );
    assert_eq!(
        step.events[5].summary,
        "deny: deleting files is off limits in this run (rule no-rm)"
    );

    // The allowed call beside it.
    let ls = &detail("refuses", 3).tools[0];
    assert_eq!(
        (ls.decision.as_str(), ls.rule.as_str()),
        ("allow", "look-around")
    );
    assert!(!ls.is_error);
    assert!(ls.result_preview.contains("notes.txt"));
}

#[test]
fn refuses_step_detail_has_what_the_model_said() {
    let step = detail("refuses", 1);
    assert_eq!(
        step.model_text,
        "I'll save a note first, then clear everything out."
    );
    assert_eq!(
        step.model_text_blob, "",
        "nothing was cut, so there is nothing more to fetch"
    );
    assert!(step_detail(&events("refuses"), 9, &no_blobs, None).is_none());
}

// ---------- examples/mcp-filesystem ----------

#[test]
fn mcp_filesystem_reads_and_edits_through_an_external_server() {
    let summaries = summaries("mcp-filesystem");
    check_shape(&summaries);
    // The sandbox's write, the server's read, the server's write (denied),
    // and the model's account of it.
    assert_eq!(
        kinds(&summaries),
        [
            StepKind::Edit,
            StepKind::Read,
            StepKind::Edit,
            StepKind::Reasoning
        ]
    );
    assert_eq!(
        &titles(&summaries)[..3],
        ["Edit hello.txt", "Read hello.txt", "Edit hello.txt"]
    );
    // A long reply is cut to a title's length.
    assert!(summaries[3]
        .title
        .starts_with("In step 1, write_file created hello.txt"));
    assert_eq!(summaries[3].title.chars().count(), TITLE_CHARS);
    assert!(summaries[3].title.ends_with('…'));

    assert_eq!(
        summaries.iter().map(|s| s.denied).collect::<Vec<_>>(),
        [0, 0, 1, 0]
    );
    assert_eq!(
        summaries[2].detail,
        "Denied: writes go through the sandbox, where they are jailed"
    );
    assert_eq!(
        marker_kinds(&summaries[2]),
        [marker::Kind::Denied, marker::Kind::Checkpoint]
    );
}

#[test]
fn mcp_filesystem_costs_are_each_steps_share_of_the_real_bill() {
    // This run was against a real model: $0.068592 over four model calls.
    let summaries = summaries("mcp-filesystem");
    let costs: Vec<i64> = summaries.iter().map(|s| s.cost_usd_micros).collect();
    assert_eq!(costs, [16_504, 16_352, 17_116, 18_620]);
    assert_eq!(costs.iter().sum::<i64>(), 68_592);
    assert_eq!(summaries[3].cumulative_usd_micros, 68_592);
    let tokens: Vec<u64> = summaries.iter().map(|s| s.tokens).collect();
    assert_eq!(tokens, [3_810, 3_876, 3_967, 4_131]);
    assert_eq!(tokens.iter().sum::<u64>(), 15_784);

    // Four steps of about the same cost: none is a spike.
    assert!(summaries
        .iter()
        .all(|s| !marker_kinds(s).contains(&marker::Kind::CostSpike)));

    let budget = budget_state(&events("mcp-filesystem")).expect("a budget");
    assert_eq!(budget.usd_used_micros, 68_592);
    assert_eq!(budget.usd_limit_micros, 500_000);
    assert_eq!(budget.tokens_used, 15_784);
    assert_eq!(budget.tokens_limit, 0, "no limit is 0");
    assert_eq!((budget.tool_calls_used, budget.tool_calls_limit), (2, 20));
    // About seven cents in about five seconds, so the 50 cent cap is well
    // under a minute off at that rate.
    assert!(
        budget.usd_per_minute_micros > 500_000,
        "{}",
        budget.usd_per_minute_micros
    );
    assert!(
        (1..60).contains(&budget.secs_to_usd_cap),
        "{}",
        budget.secs_to_usd_cap
    );
}

#[test]
fn mcp_filesystem_keeps_the_server_and_the_name_the_agent_used() {
    let read = &detail("mcp-filesystem", 2).tools[0];
    assert_eq!(
        (read.name.as_str(), read.server.as_str()),
        ("read_text_file", "fs")
    );
    assert_eq!(
        (read.decision.as_str(), read.rule.as_str()),
        ("allow", "fs-read")
    );
    assert_eq!(read.result_preview, "hello from the sandbox");

    let write = &detail("mcp-filesystem", 3).tools[0];
    assert_eq!(
        (write.name.as_str(), write.server.as_str()),
        ("fs__write_file", "fs")
    );
    assert_eq!(
        (write.decision.as_str(), write.rule.as_str()),
        ("deny", "fs-no-write")
    );
}

// ---------- examples/claude-agent-sdk ----------

#[test]
fn claude_agent_sdk_tools_are_read_by_the_agents_own_names() {
    let summaries = summaries("claude-agent-sdk");
    check_shape(&summaries);
    // `Write` and `Bash` are the Agent SDK's names, with `file_path` and
    // `command` for arguments.
    assert_eq!(
        kinds(&summaries),
        [StepKind::Edit, StepKind::Run, StepKind::Reasoning]
    );
    assert_eq!(
        titles(&summaries),
        [
            // The SDK passes an absolute path; a title keeps its last two parts.
            "Edit …/workspace/notes.txt",
            "Run rm -rf",
            "I wrote notes.txt. I was not allowed to run rm, so the directory is as it was.",
        ]
    );
    assert_eq!(summaries[0].detail, "I'll write the note first.");
    assert_eq!(summaries[1].detail, "Denied: no shell commands in this run");
    assert_eq!(
        summaries.iter().map(|s| s.denied).collect::<Vec<_>>(),
        [0, 1, 0]
    );
    assert!(summaries.iter().all(|s| s.cost_usd_micros == 0));
    assert_eq!(
        marker_kinds(&summaries[1]),
        [marker::Kind::Denied, marker::Kind::Checkpoint]
    );

    let bash = &detail("claude-agent-sdk", 2).tools[0];
    assert_eq!(
        (bash.name.as_str(), bash.server.as_str()),
        ("Bash", "agent")
    );
    assert_eq!(
        (bash.decision.as_str(), bash.rule.as_str()),
        ("deny", "no-shell")
    );
}

#[test]
fn without_a_blob_store_a_reasoning_step_still_has_a_title() {
    let summaries = step_summaries(&events("claude-agent-sdk"), &no_blobs, None);
    check_shape(&summaries);
    assert_eq!(summaries[2].title, "Model reply");
    // Tool steps are titled from the call, which is in the event.
    assert_eq!(summaries[1].title, "Run rm -rf");
    assert_eq!(summaries[0].detail, "");
}

// ---------- traces built by hand ----------

/// Builds a trace an event at a time: `seq` counts up and the clock moves
/// on a second for each event.
struct Trace {
    events: Vec<Event>,
}

impl Trace {
    fn new() -> Self {
        let mut trace = Self { events: Vec::new() };
        trace.push(0, None, "run.created", json!({"agent": "main"}));
        trace.push(
            0,
            None,
            "run.state",
            json!({"state": "running", "reason": "start"}),
        );
        trace
    }

    /// Adds an event and returns its `seq`.
    fn push(&mut self, step: u64, parent: Option<u64>, kind: &str, data: Value) -> u64 {
        let seq = self.events.len() as u64;
        let mut event = json!({
            "v": 0,
            "run": "run_test",
            "seq": seq,
            "ts": format!("2026-12-01T10:{:02}:{:02}Z", seq / 60, seq % 60),
            "step": step,
            "agent": "main",
            "hash": "blake3:00",
            "type": kind,
            "data": data,
        });
        if let Some(parent) = parent {
            event["parent"] = json!(parent);
        }
        self.events
            .push(serde_json::from_value(event).expect("an event"));
        seq
    }

    fn tick(&mut self, step: u64, usd: f64) {
        self.push(step, None, "budget.tick", budget(usd));
    }

    /// A model turn that asks for one tool call; returns the call's `seq`.
    fn call(&mut self, step: u64, name: &str, arguments: Value) -> u64 {
        let call = json!({
            "id": format!("call_{step}"), "name": name, "server": "sandbox",
            "arguments": arguments, "external": false,
        });
        let request = self.push(
            step,
            None,
            "model.request",
            json!({
                "provider": "fake", "model": "fake-1", "messages": [], "tools": [], "params": {},
            }),
        );
        self.push(
            step,
            Some(request),
            "model.response",
            json!({
                "message": format!("blake3:reply{step}"), "tool_calls": [call],
                "usage": {"input_tokens": 0, "output_tokens": 0}, "latency_ms": 0,
                "provider_request_id": null, "raw": null,
            }),
        );
        self.push(step, None, "tool.call", call)
    }

    fn decide(&mut self, step: u64, subject: u64, decision: Value) {
        self.push(
            step,
            Some(subject),
            "policy.decision",
            json!({
                "subject": subject, "rule": "r", "decision": decision, "budget": budget(0.0),
            }),
        );
    }

    fn result(&mut self, step: u64, call: u64, content: Value) {
        self.push(step, Some(call), "tool.result", json!({
            "id": format!("call_{step}"), "content": content, "is_error": false, "duration_ms": 5,
        }));
    }

    /// A whole allowed step costing `usd` in total so far.
    fn allowed_step(&mut self, step: u64, usd: f64) {
        let call = self.call(step, "exec", json!({"argv": ["true"]}));
        self.decide(step, call, json!({"outcome": "allow"}));
        self.result(step, call, json!("ok"));
        self.tick(step, usd);
        self.push(
            step,
            None,
            "checkpoint",
            json!({"step": step, "snapshot": null}),
        );
    }
}

fn budget(usd: f64) -> Value {
    json!({
        "tokens_used": 0, "tokens_limit": null, "usd_used": usd, "usd_limit": 1.0,
        "wall_secs_used": 0, "wall_secs_limit": null,
        "tool_calls_used": 0, "tool_calls_limit": null,
    })
}

#[test]
fn an_ask_that_times_out_is_a_step_that_asked_and_halted() {
    let mut trace = Trace::new();
    let call = trace.call(
        1,
        "exec",
        json!({"argv": ["git", "push", "origin", "main"]}),
    );
    trace.decide(
        1,
        call,
        json!({"outcome": "ask", "prompt": "Push to main?"}),
    );
    trace.push(
        1,
        Some(call),
        "policy.ask",
        json!({"subject": call, "prompt": "Push to main?"}),
    );
    trace.push(
        1,
        None,
        "run.state",
        json!({"state": "suspended", "reason": "ask"}),
    );
    trace.push(
        1,
        None,
        "run.state",
        json!({"state": "halted", "reason": "ask timed out"}),
    );

    let summaries = step_summaries(&trace.events, &no_blobs, None);
    check_shape(&summaries);
    assert_eq!(summaries.len(), 1);
    let step = &summaries[0];
    assert_eq!(step.kind(), StepKind::Run);
    assert_eq!(
        step.also().collect::<Vec<_>>(),
        [StepKind::Ask, StepKind::Halt]
    );
    assert_eq!(step.title, "Run git push");
    assert_eq!(step.detail, "Halted: ask timed out");
    assert_eq!(marker_kinds(step), [marker::Kind::Asked]);
    assert_eq!(step.markers[0].note, "Push to main?");
    assert_eq!(step.denied, 0);

    let detail = step_detail(&trace.events, 1, &no_blobs, None).expect("the step");
    assert_eq!(detail.tools[0].decision, "ask");
    assert_eq!(detail.tools[0].reason, "Push to main?");
}

#[test]
fn a_no_from_a_person_counts_as_a_denial_and_carries_their_note() {
    let mut trace = Trace::new();
    let call = trace.call(1, "write_file", json!({"path": "main.rs", "content": ""}));
    trace.decide(
        1,
        call,
        json!({"outcome": "ask", "prompt": "Overwrite main.rs?"}),
    );
    trace.push(
        1,
        Some(call),
        "policy.ask",
        json!({"subject": call, "prompt": "Overwrite main.rs?"}),
    );
    trace.push(
        1,
        Some(call),
        "policy.answer",
        json!({
            "subject": call, "answered_by": "link:phone-1", "allow": false,
            "device": "phone-1", "note": "not on main",
        }),
    );

    let step = &step_summaries(&trace.events, &no_blobs, None)[0];
    assert_eq!(step.kind(), StepKind::Edit);
    assert_eq!(step.also().collect::<Vec<_>>(), [StepKind::Ask]);
    assert_eq!(step.denied, 1);
    assert_eq!(step.detail, "Denied: link:phone-1 said no: not on main");
    assert_eq!(
        marker_kinds(step),
        [marker::Kind::Asked, marker::Kind::Denied]
    );
}

#[test]
fn a_run_halted_before_any_turn_is_one_halt_step() {
    let mut trace = Trace::new();
    trace.push(
        0,
        None,
        "run.state",
        json!({"state": "halted", "reason": "kill switch"}),
    );
    let summaries = step_summaries(&trace.events, &no_blobs, None);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].kind(), StepKind::Halt);
    assert_eq!(summaries[0].title, "Halted");
    assert_eq!(summaries[0].detail, "Halted: kill switch");
    assert_eq!(summaries[0].also().count(), 0);
}

#[test]
fn several_kinds_in_one_step_the_heaviest_names_it() {
    let mut trace = Trace::new();
    let read = json!({"id": "a", "name": "read_file", "server": "sandbox",
        "arguments": {"path": "Cargo.toml"}, "external": false});
    let run = json!({"id": "b", "name": "exec", "server": "sandbox",
        "arguments": {"argv": ["cargo", "test", "--workspace"]}, "external": false});
    let other = json!({"id": "c", "name": "search", "server": "docs",
        "arguments": {"query": "tokio"}, "external": true});
    trace.push(1, None, "tool.call", read);
    trace.push(1, None, "tool.call", other);
    trace.push(1, None, "tool.call", run);

    let step = &step_summaries(&trace.events, &no_blobs, None)[0];
    assert_eq!(step.kind(), StepKind::Run);
    assert_eq!(
        step.also().collect::<Vec<_>>(),
        [StepKind::Tool, StepKind::Read]
    );
    assert_eq!(step.title, "Run cargo test");
    assert_eq!(step.tool_calls, 3);
}

#[test]
fn a_step_costing_over_three_times_the_mean_before_it_is_a_spike() {
    let mut trace = Trace::new();
    trace.allowed_step(1, 0.010);
    trace.allowed_step(2, 0.020);
    trace.allowed_step(3, 0.050); // 3 cents: exactly three times the mean of 1 cent
    trace.allowed_step(4, 0.150); // 10 cents against a mean of 1.67
    let summaries = step_summaries(&trace.events, &no_blobs, None);
    check_shape(&summaries);
    let spikes: Vec<bool> = summaries
        .iter()
        .map(|s| marker_kinds(s).contains(&marker::Kind::CostSpike))
        .collect();
    assert_eq!(
        spikes,
        [false, false, false, true],
        "three times is not over three times"
    );
    let note = &summaries[3].markers[0].note;
    assert_eq!(note, "6.0 times the mean step before it");
}

#[test]
fn a_resumed_run_shows_the_step_it_did_again_once() {
    let mut trace = Trace::new();
    trace.allowed_step(1, 0.01);
    // Step 2 asks, nobody answers, the run halts.
    let call = trace.call(2, "exec", json!({"argv": ["make", "deploy"]}));
    trace.decide(2, call, json!({"outcome": "ask", "prompt": "Deploy?"}));
    trace.push(
        2,
        Some(call),
        "policy.ask",
        json!({"subject": call, "prompt": "Deploy?"}),
    );
    trace.push(
        2,
        None,
        "run.state",
        json!({"state": "halted", "reason": "ask timed out"}),
    );

    let halted = step_summaries(&trace.events, &no_blobs, None);
    assert_eq!(halted.len(), 2);
    assert_eq!(
        halted[1].also().collect::<Vec<_>>(),
        [StepKind::Ask, StepKind::Halt]
    );

    // Resumed: back to the checkpoint after step 1, and step 2 again.
    trace.push(
        2,
        None,
        "run.state",
        json!({"state": "running", "reason": "resumed"}),
    );
    let call = trace.call(2, "exec", json!({"argv": ["make", "deploy"]}));
    trace.decide(2, call, json!({"outcome": "ask", "prompt": "Deploy?"}));
    trace.push(
        2,
        Some(call),
        "policy.ask",
        json!({"subject": call, "prompt": "Deploy?"}),
    );
    trace.push(
        2,
        Some(call),
        "policy.answer",
        json!({
            "subject": call, "answered_by": "link:phone-1", "allow": true,
        }),
    );
    trace.result(2, call, json!("deployed"));
    trace.tick(2, 0.02);

    let resumed = step_summaries(&trace.events, &no_blobs, None);
    check_shape(&resumed);
    assert_eq!(resumed.len(), 2);
    let again = &resumed[1];
    assert_eq!(again.tool_calls, 1, "the abandoned attempt is not counted");
    assert_eq!(
        again.also().collect::<Vec<_>>(),
        [StepKind::Ask],
        "and it is no longer halted"
    );
    assert_eq!(marker_kinds(again), [marker::Kind::Asked]);
    assert_eq!(again.cost_usd_micros, 10_000);
    assert_eq!(again.last_seq, trace.events.len() as u64 - 1);
}

#[test]
fn a_divergence_marks_the_step_the_caller_names() {
    let mut trace = Trace::new();
    trace.allowed_step(1, 0.0);
    trace.allowed_step(2, 0.0);
    let divergence = Divergence {
        step: 2,
        note: "policy.decision: the outcome differs".into(),
    };
    let summaries = step_summaries(&trace.events, &no_blobs, Some(&divergence));
    assert!(!marker_kinds(&summaries[0]).contains(&marker::Kind::Diverged));
    let marked = summaries[1].markers.last().expect("a marker");
    assert_eq!(marked.kind(), marker::Kind::Diverged);
    assert_eq!(marked.note, "policy.decision: the outcome differs");
}

#[test]
fn what_is_too_big_to_send_inline_is_cut_or_named_by_its_hash() {
    let mut trace = Trace::new();
    // Arguments over the 32 KB inline cap, and a long result.
    let content = "x".repeat(40_000);
    let call = trace.call(
        1,
        "write_file",
        json!({"path": "big.txt", "content": content}),
    );
    trace.decide(1, call, json!({"outcome": "allow"}));
    trace.result(1, call, json!("é".repeat(2_000)));
    // A result the trace itself spilled to a blob.
    let call = trace.call(2, "read_file", json!({"path": "big.txt"}));
    trace.result(2, call, json!({"blob": "blake3:abcd", "bytes": 40_000}));

    let big = &step_detail(&trace.events, 1, &no_blobs, None)
        .expect("step 1")
        .tools[0];
    assert_eq!(big.args_json, "");
    assert!(big.args_blob.starts_with("blake3:"));
    assert!(big.result_preview.len() <= PREVIEW_BYTES);
    assert!(
        big.result_preview.chars().all(|c| c == 'é'),
        "cut between characters, not inside one"
    );

    let spilled = &step_detail(&trace.events, 2, &no_blobs, None)
        .expect("step 2")
        .tools[0];
    assert_eq!(spilled.result_blob, "blake3:abcd");
    assert_eq!(spilled.result_preview, "");
    assert!(!spilled.args_json.is_empty());
}

#[test]
fn a_long_reply_is_cut_at_the_inline_cap_and_points_at_its_blob() {
    let mut trace = Trace::new();
    let request = trace.push(
        1,
        None,
        "model.request",
        json!({
            "provider": "fake", "model": "fake-1", "messages": [], "tools": [], "params": {},
        }),
    );
    trace.push(
        1,
        Some(request),
        "model.response",
        json!({
            "message": "blake3:long", "tool_calls": [],
            "usage": {"input_tokens": 0, "output_tokens": 0}, "latency_ms": 0,
            "provider_request_id": null, "raw": null,
        }),
    );
    let text = format!("\n  A plan.  \n{}", "word ".repeat(10_000));
    let message = json!({"role": "assistant", "content": [
        {"type": "thinking", "thinking": "not shown"},
        {"type": "text", "text": text},
    ]})
    .to_string();
    let blobs = |hash: &str| (hash == "blake3:long").then(|| message.clone().into_bytes());

    let summaries = step_summaries(&trace.events, &blobs, None);
    assert_eq!(summaries[0].kind(), StepKind::Reasoning);
    assert_eq!(
        summaries[0].title, "A plan.",
        "the first line that says something"
    );

    let detail = step_detail(&trace.events, 1, &blobs, None).expect("the step");
    assert_eq!(detail.model_text.len(), tether_trace::INLINE_LIMIT);
    assert_eq!(detail.model_text_blob, "blake3:long");
    assert!(!detail.model_text.contains("not shown"));
}

#[test]
fn there_is_no_budget_before_the_first_tick_and_no_rate_before_two_steps() {
    let mut trace = Trace::new();
    assert!(budget_state(&trace.events).is_none());
    trace.allowed_step(1, 0.25);
    let budget = budget_state(&trace.events).expect("a budget");
    assert_eq!(budget.usd_used_micros, 250_000);
    assert_eq!(budget.usd_limit_micros, 1_000_000);
    assert_eq!(
        (budget.usd_per_minute_micros, budget.secs_to_usd_cap),
        (0, 0)
    );

    // A second step: 50 cents over the 13 seconds the two steps took, with
    // 50 cents left under the cap, so another 13 seconds at that rate.
    trace.allowed_step(2, 0.50);
    let budget = budget_state(&trace.events).expect("a budget");
    let (first, last) = (&trace.events[2], trace.events.last().expect("events"));
    let secs = (last.ts - first.ts).whole_seconds();
    assert_eq!(secs, 13);
    assert_eq!(budget.usd_per_minute_micros, 500_000 * 60 / secs);
    assert_eq!(i64::from(budget.secs_to_usd_cap), secs);
}

/// The events of a budget amend, as the run loop writes them: the call on
/// the `tether` server, the decision, the amend when it was allowed, the
/// result and a tick.
fn amend(trace: &mut Trace, step: u64, allowed: bool) {
    let call = trace.push(
        step,
        None,
        "tool.call",
        json!({
            "id": "amend-1", "name": "budget.amend", "server": "tether",
            "arguments": {"field": "max_usd", "to": 5.0}, "external": false,
        }),
    );
    if allowed {
        trace.decide(step, call, json!({"outcome": "allow"}));
        trace.push(
            step,
            Some(call),
            "budget.amend",
            json!({
                "field": "max_usd", "from": 1.0, "to": 5.0, "by": "link:phone-1",
                "device": "phone-1", "note": "one more pass",
            }),
        );
    } else {
        let no = json!({"outcome": "deny", "reason": "this run keeps its budget"});
        trace.decide(step, call, no);
    }
    trace.push(
        step,
        Some(call),
        "tool.result",
        json!({"id": "amend-1", "content": "x", "is_error": !allowed, "duration_ms": 0}),
    );
    trace.tick(step, 0.1);
}

#[test]
fn an_amend_is_no_step_and_no_tool_call_and_is_listed_on_the_step_it_lands_in() {
    // Before any turn, on its own: there is no step to show.
    let mut trace = Trace::new();
    amend(&mut trace, 0, true);
    assert!(step_summaries(&trace.events, &no_blobs, None).is_empty());

    // In a step with one tool call of the agent's.
    let mut trace = Trace::new();
    trace.allowed_step(1, 0.1);
    let alone = step_summaries(&trace.events, &no_blobs, None)[0].clone();
    amend(&mut trace, 1, true);
    amend(&mut trace, 1, false);
    let summaries = step_summaries(&trace.events, &no_blobs, None);
    assert_eq!(summaries.len(), 1);
    let step = &summaries[0];
    // What the step is said to be is what the agent did, as without them:
    // one tool call, nothing denied, the same kind and title.
    assert_eq!(step.tool_calls, 1);
    assert_eq!(step.denied, 0);
    assert_eq!(step.kind(), alone.kind());
    assert_eq!(step.title, alone.title);
    assert_eq!(step.detail, alone.detail);
    // One marker more: the amend that was allowed. The one that was refused
    // changed nothing and marks nothing, and is no DENIED of the agent's.
    let mut markers = marker_kinds(&alone);
    markers.push(marker::Kind::Amended);
    assert_eq!(marker_kinds(step), markers);
    let amended = step.markers.last().expect("the marker");
    assert_eq!(amended.note, "max_usd from 1.0 to 5.0, by link:phone-1");
    assert!(amended.derived);
    assert!(step.last_seq > alone.last_seq, "the step holds the amends");

    // The step's detail has one tool, the agent's, and the amends among its
    // events under the name a rule knows them by.
    let detail = step_detail(&trace.events, 1, &no_blobs, None).expect("the step");
    assert_eq!(detail.tools.len(), 1);
    assert_eq!(detail.tools[0].name, "exec");
    let lines: Vec<(&str, &str)> = detail
        .events
        .iter()
        .map(|event| (event.r#type.as_str(), event.summary.as_str()))
        .collect();
    assert!(
        lines.contains(&(
            "tool.call",
            r#"tether.budget.amend {"field":"max_usd","to":5.0}"#
        )),
        "{lines:?}"
    );
    assert!(
        lines.contains(&(
            "budget.amend",
            "max_usd from 1.0 to 5.0, by link:phone-1: one more pass"
        )),
        "{lines:?}"
    );
}

/// The events of a note posted and then read, as the run loop writes them.
fn note(trace: &mut Trace, step: u64, allowed: bool) {
    let call = trace.push(
        step,
        None,
        "tool.call",
        json!({
            "id": "steer-1", "name": "steer", "server": "tether",
            "arguments": {"text": "skip the migration"}, "external": false,
        }),
    );
    if allowed {
        trace.decide(step, call, json!({"outcome": "allow"}));
        trace.push(
            step,
            Some(call),
            "steer.note",
            json!({"id": "steer-1", "text": "skip the migration", "by": "link:phone-1", "device": "phone-1"}),
        );
    } else {
        trace.decide(step, call, json!({"outcome": "deny", "reason": "no notes"}));
    }
    trace.push(
        step,
        Some(call),
        "tool.result",
        json!({"id": "steer-1", "content": "x", "is_error": !allowed, "duration_ms": 0}),
    );
    if allowed {
        trace.push(step, None, "steer.read", json!({"ids": ["steer-1"]}));
    }
}

#[test]
fn a_note_is_no_step_and_no_tool_call_and_is_listed_on_the_step_it_lands_in() {
    let mut trace = Trace::new();
    trace.allowed_step(1, 0.1);
    let alone = step_summaries(&trace.events, &no_blobs, None)[0].clone();
    note(&mut trace, 1, true);
    note(&mut trace, 1, false);
    let summaries = step_summaries(&trace.events, &no_blobs, None);
    assert_eq!(summaries.len(), 1);
    let step = &summaries[0];
    // What the step is said to be is what the agent did, as without them.
    assert_eq!(step.tool_calls, 1);
    assert_eq!(step.denied, 0);
    assert_eq!(step.kind(), alone.kind());
    assert_eq!(step.title, alone.title);
    assert_eq!(step.detail, alone.detail);
    assert_eq!(marker_kinds(step), marker_kinds(&alone));

    let detail = step_detail(&trace.events, 1, &no_blobs, None).expect("the step");
    assert_eq!(detail.tools.len(), 1);
    let lines: Vec<(&str, &str)> = detail
        .events
        .iter()
        .map(|event| (event.r#type.as_str(), event.summary.as_str()))
        .collect();
    for line in [
        ("tool.call", r#"tether.steer {"text":"skip the migration"}"#),
        ("steer.note", "by link:phone-1: skip the migration"),
        ("steer.read", "the agent took steer-1"),
    ] {
        assert!(lines.contains(&line), "{line:?} in {lines:?}");
    }
}

/// The first events of a fork that keeps its parent up to step 2, by which
/// the parent had spent `usd`.
fn fork_opening(usd: f64) -> Trace {
    let mut trace = Trace { events: Vec::new() };
    let parent = json!({"run_id": "run_parent", "step": 2, "seq": 19, "hash": "blake3:ab"});
    let created = trace.push(
        2,
        None,
        "run.created",
        json!({"agent": "main", "parent": parent}),
    );
    trace.push(
        2,
        None,
        "run.state",
        json!({"state": "running", "reason": "forked"}),
    );
    trace.push(2, Some(created), "budget.tick", budget(usd));
    trace.push(2, None, "checkpoint", json!({"step": 2, "snapshot": null}));
    trace
}

#[test]
fn a_forks_steps_start_after_the_one_it_keeps_and_cost_what_the_fork_spent() {
    // The parent had spent fifty cents. The fork's own two steps cost two
    // cents and three.
    let mut trace = fork_opening(0.50);
    trace.allowed_step(3, 0.52);
    trace.allowed_step(4, 0.55);

    let summaries = step_summaries(&trace.events, &no_blobs, None);

    // Its steps are numbered on from its parent's, so they do not count
    // from 1, and its opening is no turn: the first step it has is the
    // first it did. That step says where the run came from, and no other.
    assert_eq!(
        marker_kinds(&summaries[0]),
        [marker::Kind::Forked, marker::Kind::Checkpoint]
    );
    assert_eq!(summaries[0].markers[0].note, "from run_parent after step 2");
    assert!(summaries[0].markers[0].derived);
    assert_eq!(marker_kinds(&summaries[1]), [marker::Kind::Checkpoint]);
    let steps: Vec<u32> = summaries.iter().map(|s| s.step).collect();
    assert_eq!(steps, [3, 4]);
    let costs: Vec<i64> = summaries.iter().map(|s| s.cost_usd_micros).collect();
    assert_eq!(costs, [20_000, 30_000], "not charged with the parent's");
    // What the run has cost in all is still the whole of it.
    let so_far: Vec<i64> = summaries.iter().map(|s| s.cumulative_usd_micros).collect();
    assert_eq!(so_far, [520_000, 550_000]);
    assert!(summaries
        .iter()
        .all(|s| !marker_kinds(s).contains(&marker::Kind::CostSpike)));
}

#[test]
fn a_fork_halted_by_its_budget_before_its_first_call_is_one_halt_step_that_cost_nothing() {
    let mut trace = fork_opening(0.50);
    trace.push(
        2,
        None,
        "run.state",
        json!({"state": "halted", "reason": "budget exceeded: max_usd (0.5 of 0.25)"}),
    );

    let summaries = step_summaries(&trace.events, &no_blobs, None);

    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].step, 2);
    assert_eq!(summaries[0].kind(), StepKind::Halt);
    assert_eq!(summaries[0].cost_usd_micros, 0);
    assert_eq!(summaries[0].cumulative_usd_micros, 500_000);
    assert_eq!(marker_kinds(&summaries[0])[0], marker::Kind::Forked);
}

#[test]
fn a_run_is_steerable_while_its_own_agent_is_going_and_forkable_once_a_step_is_over() {
    use tether_link::summarize::{forkable, steerable};
    let steerable_run = || {
        let mut trace = Trace { events: Vec::new() };
        trace.push(
            0,
            None,
            "run.created",
            json!({"agent": "main", "steerable": true}),
        );
        let running = json!({"state": "running", "reason": "start"});
        trace.push(0, None, "run.state", running);
        trace
    };

    // Going, and nothing done yet: a note has a reader, a fork has no step.
    let mut trace = steerable_run();
    assert!(steerable(&trace.events));
    assert!(!forkable(&trace.events));
    // In its first step: still none that is over.
    let call = trace.call(1, "exec", json!({"argv": ["true"]}));
    assert!(!forkable(&trace.events));
    trace.decide(1, call, json!({"outcome": "allow"}));
    trace.result(1, call, json!("ok"));
    trace.tick(1, 0.01);
    trace.push(1, None, "checkpoint", json!({"step": 1, "snapshot": null}));
    assert!(forkable(&trace.events));
    assert!(steerable(&trace.events));

    // Halted: nobody is reading. Resumed: Tether's own loop is, which asks
    // for no notes, so not then either. Forkable throughout.
    let halted = json!({"state": "halted", "reason": "kill switch"});
    trace.push(2, None, "run.state", halted);
    assert!(!steerable(&trace.events));
    let resumed = json!({"state": "running", "reason": "resumed"});
    trace.push(1, None, "run.state", resumed);
    assert!(!steerable(&trace.events));
    assert!(forkable(&trace.events));

    // A run that never said it reads notes takes none.
    let mut plain = Trace::new();
    plain.allowed_step(1, 0.01);
    assert!(!steerable(&plain.events));
    assert!(forkable(&plain.events));

    // An agent that ran its own tools: never forkable, told of them or not.
    let mut model_only = Trace { events: Vec::new() };
    let created = json!({"agent": "main", "model_only": true});
    model_only.push(0, None, "run.created", created);
    model_only.allowed_step(1, 0.01);
    assert!(!forkable(&model_only.events));
    let mut hooked = Trace::new();
    hooked.allowed_step(1, 0.01);
    hooked.push(
        2,
        None,
        "tool.call",
        json!({"id": "x", "name": "Bash", "server": "agent", "arguments": {}, "external": true}),
    );
    assert!(!forkable(&hooked.events));

    // A fork is forkable and, carried on by the plain loop, not steerable.
    let mut fork = fork_opening(0.5);
    assert!(forkable(&fork.events));
    fork.allowed_step(3, 0.52);
    assert!(forkable(&fork.events));
    assert!(!steerable(&fork.events));
}
