//! Replay with the agent itself running again: the case the v0.3 demo needs.
//! The CLI's tests cover replay driven from the recording alone.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use tether_core::{
    Clock, Live, Recording, Run, RunConfig, RunDeps, RunError, SystemClock, Unattended,
};
use tether_mcp::{McpClient, McpError, ToolSpec};
use tether_models::fake::FakeAdapter;
use tether_models::{Block, Completion, CompletionRequest, Message, Role};
use tether_policy::{AllowAll, KillSwitch};
use tether_trace::diff::{diff, What};
use tether_trace::TraceReader;
use tether_types::{Event, Payload, RunId, ToolCall, ToolResult, Usage};

/// Counts calls, and answers with the count so a live result is recognisable.
#[derive(Default)]
struct Counter {
    calls: AtomicU64,
}

#[async_trait]
impl McpClient for Counter {
    async fn list_tools(&self) -> Result<Vec<ToolSpec>, McpError> {
        Ok(vec![ToolSpec {
            name: "count".into(),
            server: "test".into(),
            description: "Count calls".into(),
            input_schema: json!({"type": "object"}),
            external: false,
        }])
    }

    async fn call(&self, call: &ToolCall) -> Result<ToolResult, McpError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ToolResult {
            id: call.id.clone(),
            content: Payload::Inline(json!({"call": n})),
            is_error: false,
            duration_ms: 0,
        })
    }
}

/// A clock that moves 250 ms a read, so recorded timings are not all zero.
struct Ticking(AtomicU64);

impl Clock for Ticking {
    fn now_ms(&self) -> u64 {
        self.0.fetch_add(250, Ordering::SeqCst)
    }
}

/// The agent: a plain tool loop with a system prompt.
async fn agent(run: &mut Run, system: &str) -> Result<String, RunError> {
    let mut messages = vec![
        Message::text(Role::System, system),
        Message::text(Role::User, "Count twice."),
    ];
    loop {
        let request = CompletionRequest {
            model: "fake-1".into(),
            messages: messages.clone(),
            tools: vec![],
            params: json!({}),
        };
        let reply = run.complete(request).await?.message;
        messages.push(reply.clone());
        let mut results = Vec::new();
        let mut said = String::new();
        for block in reply.content {
            match block {
                Block::Text { text } => said.push_str(&text),
                Block::ToolUse {
                    id,
                    name,
                    arguments,
                } => {
                    let result = run.call_tool(&id, &name, arguments).await?;
                    results.push(Block::ToolResult {
                        id,
                        content: json!(result.content),
                        is_error: result.is_error,
                    });
                }
                _ => {}
            }
        }
        if results.is_empty() {
            return Ok(said);
        }
        messages.push(Message {
            role: Role::Tool,
            content: results,
        });
    }
}

fn model() -> FakeAdapter {
    let usage = Usage {
        input_tokens: 100,
        output_tokens: 10,
        ..Usage::default()
    };
    FakeAdapter::new([
        Completion::tool_use("call_1", "count", json!({"n": 1})).with_usage(usage),
        Completion::tool_use("call_2", "count", json!({"n": 2})).with_usage(usage),
        Completion::text("Counted twice.").with_usage(usage),
    ])
    .priced(0.01)
}

fn dir(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn read(path: &Path) -> Vec<Event> {
    TraceReader::open(path)
        .expect("open")
        .collect::<Result<_, _>>()
        .expect("read")
}

/// Record one run of the agent and return its trace.
async fn record(dir: &Path) -> PathBuf {
    let trace = dir.join("recorded.jsonl");
    let deps = RunDeps {
        model: Arc::new(model()),
        tools: Arc::new(Counter::default()),
        policy: Arc::new(AllowAll),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    let mut run = Run::start(RunConfig::new(RunId("recorded".into()), &trace), deps)
        .await
        .expect("start");
    let answer = agent(&mut run, "Be brief.").await.expect("agent");
    run.finish(json!(answer)).await.expect("finish");
    trace
}

/// Run the agent again against `recorded`, with `live` to fall back on.
async fn rerun(
    recorded: &Path,
    out: &Path,
    system: &str,
    live: Live,
) -> (Result<String, RunError>, Option<String>) {
    let recording = Recording::load(recorded).expect("load");
    let parts = recording.parts(live).expect("parts");
    let deps = RunDeps {
        model: parts.model.clone(),
        tools: parts.tools.clone(),
        // The recording had no policy file, so its decisions are played back.
        policy: parts.recorded_policy.clone(),
        sandbox: None,
        answerer: parts.answerer.clone(),
        kill: parts.kill.clone(),
        clock: Arc::new(SystemClock),
        replay: Some(parts.timeline.clone()),
    };
    let config = RunConfig {
        checkpoint_every: recording.checkpoint_every(),
        ..RunConfig::new(RunId("replayed".into()), out)
    };
    let mut run = Run::start(config, deps).await.expect("start");
    let answer = agent(&mut run, system).await;
    if let Ok(answer) = &answer {
        run.finish(json!(answer)).await.expect("finish");
    }
    (answer, parts.state.why())
}

#[tokio::test]
async fn the_same_agent_replays_to_the_same_trace_without_touching_anything() {
    let dir = dir("replay_same_agent");
    let recorded = record(&dir).await;
    let live_tools = Arc::new(Counter::default());
    let live_model = Arc::new(FakeAdapter::new([]));
    let live = Live {
        model: Some(live_model.clone()),
        tools: Some(live_tools.clone()),
        answerer: None,
    };

    let out = dir.join("replayed.jsonl");
    let (answer, diverged) = rerun(&recorded, &out, "Be brief.", live).await;

    assert_eq!(answer.expect("agent"), "Counted twice.");
    assert_eq!(diverged, None);
    // Nothing live was asked for anything.
    assert_eq!(live_tools.calls.load(Ordering::SeqCst), 0);
    assert!(live_model.requests().is_empty());

    let (before, after) = (read(&recorded), read(&out));
    assert!(diff(&before, &after).is_empty());
    // Stricter than diff: every event equal but for run id and hash, so
    // timestamps, latencies, durations, wall time and prices were restored.
    assert_eq!(before.len(), after.len());
    for (old, new) in before.iter().zip(&after) {
        let same = Event {
            run: old.run.clone(),
            hash: old.hash.clone(),
            ..new.clone()
        };
        assert_eq!(*old, same);
    }
    // And the recording did have timings worth restoring.
    assert!(serde_json::to_string(&before)
        .expect("json")
        .contains(r#""latency_ms":250"#));
}

#[tokio::test]
async fn a_changed_prompt_diverges_at_the_first_request_and_goes_live() {
    let dir = dir("replay_changed_prompt");
    let recorded = record(&dir).await;
    let live_tools = Arc::new(Counter::default());
    let live_model = Arc::new(FakeAdapter::new([
        Completion::tool_use("live_1", "count", json!({"n": 9})),
        Completion::text("Counted once, live."),
    ]));
    let live = Live {
        model: Some(live_model.clone()),
        tools: Some(live_tools.clone()),
        answerer: None,
    };

    let out = dir.join("replayed.jsonl");
    let (answer, diverged) = rerun(&recorded, &out, "Be thorough.", live).await;

    assert_eq!(answer.expect("agent"), "Counted once, live.");
    let why = diverged.expect("diverged");
    assert!(why.contains("message 1 of 2 differs"), "{why}");
    // Everything after the divergence was live.
    assert_eq!(live_model.requests().len(), 2);
    assert_eq!(live_tools.calls.load(Ordering::SeqCst), 1);

    let result = diff(&read(&recorded), &read(&out));
    let first = result.first().expect("divergence");
    assert_eq!((first.step, first.what), (1, What::ModelRequest));
}

#[tokio::test]
async fn a_changed_prompt_with_nothing_live_stops_the_run() {
    let dir = dir("replay_no_live");
    let recorded = record(&dir).await;

    let out = dir.join("replayed.jsonl");
    let (answer, diverged) = rerun(&recorded, &out, "Be thorough.", Live::default()).await;

    assert!(matches!(answer, Err(RunError::Model(_))), "{answer:?}");
    assert!(diverged.is_some());
    let events = read(&out);
    let last = serde_json::to_string(events.last().expect("events")).expect("json");
    assert!(
        last.contains("model error: replay: no recorded response"),
        "{last}"
    );
}

/// A recording in which every response has the same large raw body, as
/// many times as there are responses. On disk that is one blob.
async fn record_shared_body(dir: &Path, responses: usize, body: &[u8]) -> PathBuf {
    let trace = dir.join("recorded.jsonl");
    let replies = (0..responses).map(|n| Completion {
        raw: Some(body.to_vec()),
        ..Completion::text(format!("reply {n}"))
    });
    let deps = RunDeps {
        model: Arc::new(FakeAdapter::new(replies)),
        tools: Arc::new(Counter::default()),
        policy: Arc::new(AllowAll),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    let mut run = Run::start(RunConfig::new(RunId("recorded".into()), &trace), deps)
        .await
        .expect("start");
    for n in 0..responses {
        run.complete(turn(n)).await.expect("complete");
    }
    run.finish(json!("done")).await.expect("finish");
    trace
}

fn turn(n: usize) -> CompletionRequest {
    CompletionRequest {
        model: "fake-1".into(),
        messages: vec![Message::text(Role::User, format!("turn {n}"))],
        tools: vec![],
        params: json!({}),
    }
}

/// A run that answers from `recording` alone.
async fn replaying(recording: &Recording, out: &Path) -> Run {
    let parts = recording.parts(Live::default()).expect("parts");
    let deps = RunDeps {
        model: parts.model.clone(),
        tools: parts.tools.clone(),
        policy: parts.recorded_policy.clone(),
        sandbox: None,
        answerer: parts.answerer.clone(),
        kill: parts.kill.clone(),
        clock: Arc::new(SystemClock),
        replay: Some(parts.timeline.clone()),
    };
    let config = RunConfig {
        checkpoint_every: recording.checkpoint_every(),
        ..RunConfig::new(RunId("replayed".into()), out)
    };
    Run::start(config, deps).await.expect("start")
}

#[tokio::test]
async fn a_body_many_responses_share_is_read_as_each_is_handed_back_and_not_before() {
    let dir = dir("replay_shared_body");
    let body = vec![b'x'; 2 * 1024 * 1024];
    let responses = 24;
    let recorded = record_shared_body(&dir, responses, &body).await;
    // One blob for the body, however many responses name it.
    let report = tether_trace::verify(&recorded).expect("verify");
    assert!(report.blob_bytes < 2 * body.len() as u64, "{report:?}");

    // It replays to the same trace, each response with its body whole.
    let recording = Recording::load(&recorded).expect("load");
    let out = dir.join("replayed.jsonl");
    let mut run = replaying(&recording, &out).await;
    for n in 0..responses {
        let reply = run.complete(turn(n)).await.expect("complete");
        assert_eq!(reply.raw.as_deref(), Some(body.as_slice()));
        assert_eq!(
            reply.message,
            Message::text(Role::Assistant, format!("reply {n}"))
        );
    }
    run.finish(json!("done")).await.expect("finish");
    assert!(diff(&read(&recorded), &read(&out)).is_empty());

    // The stand-ins hold the events and not the bodies: with the stand-ins
    // made and the store then taken away, there is nothing to hand back.
    let again = dir.join("again.jsonl");
    let mut run = replaying(&recording, &again).await;
    run.complete(turn(0)).await.expect("complete");
    fs::remove_dir_all(recorded.with_extension("blobs")).expect("remove the store");
    let err = run.complete(turn(1)).await.expect_err("no body to give");
    assert!(
        matches!(&err, RunError::Model(e) if e.to_string().contains("replay:")),
        "{err}"
    );

    // And a recording whose store is short a blob is refused at the start,
    // not part of the way through.
    let recording = Recording::load(&recorded).expect("load");
    assert!(recording.parts(Live::default()).is_err());
}

/// Writes the trace issue 61 describes and leaves it for measuring: 150
/// responses that all name one 8 MB body. Run it on purpose, then replay
/// what it wrote under a memory profiler or `/usr/bin/time`:
///
///     cargo test -p tether-core --test replay issue_61 -- --ignored
///     tether replay target/tmp/replay_issue_61/recorded.jsonl
#[tokio::test]
#[ignore = "writes a 150-response trace to measure `tether replay` with"]
async fn issue_61_one_large_body_named_by_many_responses() {
    let dir = dir("replay_issue_61");
    let recorded = record_shared_body(&dir, 150, &vec![b'x'; 8 * 1024 * 1024]).await;
    println!("wrote {}", recorded.display());
}

// ---------- budget amends ----------

const TWO_CENTS: &str = r#"
[budget]
max_usd = 0.02

[[rule]]
name = "all"
action = "allow"
"#;

const TWO_CENTS_AND_NO_AMENDS: &str = r#"
[budget]
max_usd = 0.02

[[rule]]
name = "no-amends"
match = { tool = "tether.budget.amend" }
action = "deny"

[[rule]]
name = "all"
action = "allow"
"#;

/// Record the agent under a two-cent budget at a cent a call. After its
/// first call the budget is amended, or the run would halt at its third.
async fn record_amended(dir: &Path) -> PathBuf {
    let trace = dir.join("recorded.jsonl");
    let deps = RunDeps {
        model: Arc::new(model()),
        tools: Arc::new(Counter::default()),
        policy: Arc::new(tether_policy::RulePolicy::from_toml(TWO_CENTS).expect("policy")),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    let mut run = Run::start(RunConfig::new(RunId("recorded".into()), &trace), deps)
        .await
        .expect("start");
    run.complete(turn(0)).await.expect("first");
    run.call_tool("call_1", "count", json!({"n": 1}))
        .await
        .expect("count");
    let amend = tether_core::Amend::new(
        "max_usd",
        1.0,
        "link:phone-1".into(),
        tether_core::AnswerDetail {
            device: Some("phone-1".into()),
            note: Some("carry on".into()),
            ..Default::default()
        },
    )
    .expect("amend");
    let told = run.amends().post(amend);
    run.apply_posted().await.expect("apply");
    assert!(told.await.expect("the outcome").allowed);
    run.complete(turn(1)).await.expect("second");
    run.complete(turn(2)).await.expect("third, past two cents");
    run.finish(json!("done")).await.expect("finish");
    trace
}

/// The same calls again, against the recording, under `policy` if one is
/// given and the recorded decisions if not. Nobody posts an amend: the one
/// in the recording is the run loop's to bring back.
async fn replay_amended(recorded: &Path, out: &Path, policy: Option<&str>) -> Result<(), RunError> {
    let recording = Recording::load(recorded).expect("load");
    let parts = recording
        .parts(Live {
            model: None,
            tools: None,
            answerer: None,
        })
        .expect("parts");
    let deps = RunDeps {
        model: parts.model.clone(),
        tools: parts.tools.clone(),
        policy: match policy {
            Some(text) => Arc::new(tether_policy::RulePolicy::from_toml(text).expect("policy")),
            None => parts.recorded_policy.clone(),
        },
        sandbox: None,
        answerer: parts.answerer.clone(),
        kill: parts.kill.clone(),
        clock: Arc::new(SystemClock),
        replay: Some(parts.timeline.clone()),
    };
    let mut run = Run::start(RunConfig::new(RunId("replayed".into()), out), deps)
        .await
        .expect("start");
    run.complete(turn(0)).await?;
    run.call_tool("call_1", "count", json!({"n": 1})).await?;
    run.complete(turn(1)).await?;
    run.complete(turn(2)).await?;
    run.finish(json!("done")).await
}

#[tokio::test]
async fn a_replay_applies_a_recorded_amend_where_the_recording_has_it() {
    let dir = dir("replay_amend");
    let recorded = record_amended(&dir).await;

    // From the recorded decisions, and again from the recorded policy.
    for (name, policy) in [("decisions", None), ("policy", Some(TWO_CENTS))] {
        let out = dir.join(format!("replayed-{name}.jsonl"));
        replay_amended(&recorded, &out, policy)
            .await
            .expect("the replay finishes as the recording did");
        let (before, after) = (read(&recorded), read(&out));
        assert!(diff(&before, &after).is_empty(), "{name}");
        assert_eq!(before.len(), after.len(), "{name}");
        for (old, new) in before.iter().zip(&after) {
            let same = Event {
                run: old.run.clone(),
                hash: old.hash.clone(),
                ..new.clone()
            };
            // `run.created` holds the policy, which the first replay has none of.
            if old.seq > 0 {
                assert_eq!(*old, same, "{name}");
            }
        }
        // The amend is there, with who made it.
        let amend = after
            .iter()
            .find_map(|e| match &e.body {
                tether_types::EventType::BudgetAmend {
                    by, device, note, ..
                } => Some((by.clone(), device.clone(), note.clone())),
                _ => None,
            })
            .expect("a budget.amend");
        assert_eq!(
            amend,
            (
                "link:phone-1".to_owned(),
                Some("phone-1".to_owned()),
                Some("carry on".to_owned())
            )
        );
    }
}

#[tokio::test]
async fn a_replay_under_a_policy_that_refuses_the_amend_drops_it_and_halts_where_the_recording_did_not(
) {
    let dir = dir("replay_amend_refused");
    let recorded = record_amended(&dir).await;
    let out = dir.join("replayed.jsonl");
    let err = replay_amended(&recorded, &out, Some(TWO_CENTS_AND_NO_AMENDS))
        .await
        .expect_err("two cents is spent after two calls");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason.contains("max_usd (0.02 of 0.02)")),
        "{err}"
    );

    let (before, after) = (read(&recorded), read(&out));
    let amends = |events: &[Event]| {
        events
            .iter()
            .filter(|e| matches!(e.body, tether_types::EventType::BudgetAmend { .. }))
            .count()
    };
    assert_eq!((amends(&before), amends(&after)), (1, 0));
    // The decision about the amend is the one that flipped, and it is the
    // first thing the two traces disagree on. Who asked is still known.
    let changed = diff(&before, &after);
    let first = changed.decisions().next().expect("a decision changed");
    let about = |side: &Option<tether_trace::diff::Side>| {
        let decision = side.as_ref().and_then(|side| side.decision.clone());
        decision.map(|decision| (decision.outcome, decision.about))
    };
    let amend = r#"tether.budget.amend {"field":"max_usd","to":1.0}"#.to_owned();
    assert_eq!(about(&first.a), Some(("allow", amend.clone())));
    assert_eq!(about(&first.b), Some(("deny", amend)));
    let refused = after.iter().find_map(|e| match &e.body {
        tether_types::EventType::ToolResult(ToolResult {
            content: Payload::Inline(text),
            is_error: true,
            ..
        }) => text.as_str().map(str::to_owned),
        _ => None,
    });
    assert_eq!(
        refused.as_deref(),
        Some("denied by rule no-amends: amend of max_usd to 1.0 by link:phone-1")
    );
}

#[tokio::test]
async fn a_recorded_verdict_about_an_amend_is_never_given_to_a_tool_call_of_the_agents() {
    use tether_policy::RunCtx;
    use tether_types::Decision;

    // Recorded: an amend that was refused, then a tool call that was allowed.
    let dir = dir("replay_amend_verdicts");
    let trace = dir.join("recorded.jsonl");
    let policy = TWO_CENTS_AND_NO_AMENDS.replace("max_usd = 0.02", "max_usd = 5.0");
    let deps = RunDeps {
        model: Arc::new(model()),
        tools: Arc::new(Counter::default()),
        policy: Arc::new(tether_policy::RulePolicy::from_toml(&policy).expect("policy")),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    let mut run = Run::start(RunConfig::new(RunId("recorded".into()), &trace), deps)
        .await
        .expect("start");
    run.complete(turn(0)).await.expect("first");
    let amend = tether_core::Amend::new("max_usd", 9.0, "operator".into(), Default::default())
        .expect("amend");
    let told = run.amends().post(amend);
    run.apply_posted().await.expect("apply");
    assert!(!told.await.expect("the outcome").allowed);
    run.call_tool("call_1", "count", json!({"n": 1}))
        .await
        .expect("count");
    run.finish(json!("done")).await.expect("finish");

    let live = Live {
        model: None,
        tools: None,
        answerer: None,
    };
    let recording = Recording::load(&trace).expect("load");
    let recorded = recording.parts(live).expect("parts").recorded_policy;
    let ctx = RunCtx {
        step: 1,
        agent: "main".into(),
        budget: Default::default(),
    };
    let call = |server: &str, name: &str| ToolCall {
        id: "x".into(),
        name: name.into(),
        server: server.into(),
        arguments: json!({}),
        external: false,
    };
    // Asked out of order, the agent's call first: each still gets its own.
    // Were the two in one queue, the agent's call would be handed the deny.
    let agents = recorded.decide(&call("sandbox", "count"), &ctx);
    assert_eq!(agents.decision, Decision::Allow);
    let amends = recorded.decide(&call("tether", "budget.amend"), &ctx);
    assert!(matches!(amends.decision, Decision::Deny { .. }));
    assert_eq!(amends.rule.as_deref(), Some("no-amends"));
    // Past the recording an amend is the operator's, and allowed.
    let later = recorded.decide(&call("tether", "budget.amend"), &ctx);
    assert_eq!(later.decision, Decision::Allow);
}

// ---------- steering notes ----------

const ALLOW_ALL: &str = r#"
[[rule]]
name = "all"
action = "allow"
"#;

const NO_NOTES: &str = r#"
[[rule]]
name = "no-notes"
match = { tool = "tether.steer" }
action = "deny"

[[rule]]
name = "all"
action = "allow"
"#;

/// The agent of these tests: three turns and one tool call, asking for its
/// notes before every turn, as a loop that polls does. Returns the texts
/// each asking got.
async fn polling_agent(
    run: &mut Run,
    mut between: impl FnMut(&mut Run, usize),
) -> Result<Vec<Vec<String>>, RunError> {
    let mut got = Vec::new();
    for at in 0..3 {
        between(run, at);
        let notes = run.take_steers().await?;
        got.push(notes.into_iter().map(|note| note.text).collect());
        run.complete(turn(at)).await?;
        if at == 0 {
            run.call_tool("call_1", "count", json!({"n": 1})).await?;
        }
    }
    Ok(got)
}

/// Record the agent with four notes posted along the way: none before the
/// first turn, two before the second, one before the third, and one after
/// the last reading, which nobody reads.
async fn record_steered(dir: &Path) -> (PathBuf, Vec<Vec<String>>) {
    let trace = dir.join("recorded.jsonl");
    let deps = RunDeps {
        model: Arc::new(model()),
        tools: Arc::new(Counter::default()),
        policy: Arc::new(tether_policy::RulePolicy::from_toml(ALLOW_ALL).expect("policy")),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    let config = RunConfig {
        steerable: true,
        ..RunConfig::new(RunId("recorded".into()), &trace)
    };
    let mut run = Run::start(config, deps).await.expect("start");
    let note = |text: &str, by: &str| {
        let detail = tether_core::AnswerDetail {
            device: by.strip_prefix("link:").map(str::to_owned),
            ..Default::default()
        };
        tether_core::Note::new(text.into(), by.into(), detail).expect("note")
    };
    // Posted and left: the reading that follows is what records each.
    let got = polling_agent(&mut run, |run, at| {
        let steers = run.steers();
        match at {
            1 => {
                drop(steers.post(note("skip the migration", "operator")));
                drop(steers.post(note("use the staging key", "link:phone-1")));
            }
            2 => drop(steers.post(note("and stop after this", "operator"))),
            _ => {}
        }
    })
    .await
    .expect("the agent");
    drop(run.steers().post(note("too late to be read", "operator")));
    run.apply_posted().await.expect("apply");
    run.finish(json!("done")).await.expect("finish");
    (trace, got)
}

/// The same agent again, against the recording. Nobody posts a note: the
/// ones in the recording are the run loop's to bring back.
async fn replay_steered(
    recorded: &Path,
    out: &Path,
    policy: Option<&str>,
) -> Result<Vec<Vec<String>>, RunError> {
    let recording = Recording::load(recorded).expect("load");
    assert!(recording.steerable());
    let parts = recording
        .parts(Live {
            model: None,
            tools: None,
            answerer: None,
        })
        .expect("parts");
    let deps = RunDeps {
        model: parts.model.clone(),
        tools: parts.tools.clone(),
        policy: match policy {
            Some(text) => Arc::new(tether_policy::RulePolicy::from_toml(text).expect("policy")),
            None => parts.recorded_policy.clone(),
        },
        sandbox: None,
        answerer: parts.answerer.clone(),
        kill: parts.kill.clone(),
        clock: Arc::new(SystemClock),
        replay: Some(parts.timeline.clone()),
    };
    let config = RunConfig {
        steerable: true,
        ..RunConfig::new(RunId("replayed".into()), out)
    };
    let mut run = Run::start(config, deps).await.expect("start");
    let got = polling_agent(&mut run, |_, _| {}).await?;
    run.finish(json!("done")).await?;
    Ok(got)
}

#[tokio::test]
async fn a_replay_hands_the_agent_the_same_notes_at_the_same_request() {
    let dir = dir("replay_steer");
    let (recorded, got) = record_steered(&dir).await;
    assert_eq!(
        got,
        [
            vec![],
            vec![
                "skip the migration".to_owned(),
                "use the staging key".to_owned()
            ],
            vec!["and stop after this".to_owned()],
        ]
    );

    // From the recorded decisions, and again from the recorded policy.
    for (name, policy) in [("decisions", None), ("policy", Some(ALLOW_ALL))] {
        let out = dir.join(format!("replayed-{name}.jsonl"));
        let again = replay_steered(&recorded, &out, policy)
            .await
            .expect("the replay finishes as the recording did");
        assert_eq!(again, got, "{name}");
        let (before, after) = (read(&recorded), read(&out));
        assert!(diff(&before, &after).is_empty(), "{name}");
        assert_eq!(before.len(), after.len(), "{name}");
        for (old, new) in before.iter().zip(&after) {
            let same = Event {
                run: old.run.clone(),
                hash: old.hash.clone(),
                ..new.clone()
            };
            // `run.created` holds the policy, which the first replay has none of.
            if old.seq > 0 {
                // Ids included: a replay makes none of its own.
                assert_eq!(*old, same, "{name}");
            }
        }
        // The asking that found nothing left no event, then or now, and
        // the note posted last was recorded and never read.
        let kinds = |wanted: &str| {
            after
                .iter()
                .filter(|e| serde_json::to_value(e).expect("json")["type"] == wanted)
                .count()
        };
        assert_eq!((kinds("steer.note"), kinds("steer.read")), (4, 2), "{name}");
    }
}

#[tokio::test]
async fn a_replay_under_a_policy_that_refuses_notes_hands_the_agent_none() {
    let dir = dir("replay_steer_refused");
    let (recorded, _) = record_steered(&dir).await;
    let out = dir.join("replayed.jsonl");
    let got = replay_steered(&recorded, &out, Some(NO_NOTES))
        .await
        .expect("the run still finishes");
    assert_eq!(got, [vec![], vec![], Vec::<String>::new()]);

    let after = read(&out);
    let count = |wanted: &str| {
        after
            .iter()
            .filter(|e| serde_json::to_value(e).expect("json")["type"] == wanted)
            .count()
    };
    assert_eq!((count("steer.note"), count("steer.read")), (0, 0));
    // All four postings are there, each refused, and the first is where
    // the two traces part.
    let refused = after
        .iter()
        .filter(|e| {
            matches!(&e.body, tether_types::EventType::ToolResult(ToolResult {
                content: Payload::Inline(text), is_error: true, ..
            }) if text.as_str().is_some_and(|t| t.starts_with("denied by rule no-notes: note by ")))
        })
        .count();
    assert_eq!(refused, 4);
    let changed = diff(&read(&recorded), &after);
    let first = changed.decisions().next().expect("a decision changed");
    let about = |side: &Option<tether_trace::diff::Side>| {
        let decision = side.as_ref().and_then(|side| side.decision.clone());
        decision.map(|decision| (decision.outcome, decision.about))
    };
    let note = r#"tether.steer {"text":"skip the migration"}"#.to_owned();
    assert_eq!(about(&first.a), Some(("allow", note.clone())));
    assert_eq!(about(&first.b), Some(("deny", note)));
}

// ---------- launches ----------

const NO_LAUNCHES: &str = r#"
[[rule]]
name = "no-launches"
match = { tool = "tether.launch" }
action = "deny"
reason = "not from here"

[[rule]]
name = "all"
action = "allow"
"#;

fn launched_from(by: &str) -> tether_types::LaunchedFrom {
    tether_types::LaunchedFrom {
        agent: "fixer".into(),
        task_sha256: "ab".repeat(32),
        by: by.into(),
        device: by.strip_prefix("link:").map(str::to_owned),
        signature: None,
        signature_alg: None,
    }
}

/// Record a launched run under `policy`: the launch is put to it, and the
/// agent runs only if it is allowed, as whoever launches a program does.
async fn record_launched(dir: &Path, policy: &str) -> (PathBuf, tether_core::Launched) {
    let trace = dir.join("recorded.jsonl");
    let deps = RunDeps {
        model: Arc::new(model()),
        tools: Arc::new(Counter::default()),
        policy: Arc::new(tether_policy::RulePolicy::from_toml(policy).expect("policy")),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    let config = RunConfig {
        launched_from: Some(launched_from("link:phone-1")),
        ..RunConfig::new(RunId("recorded".into()), &trace)
    };
    let mut run = Run::start(config, deps).await.expect("start");
    let launched = run.launch().await.expect("launch");
    let outcome = if launched.allowed {
        json!(agent(&mut run, "Be brief.").await.expect("agent"))
    } else {
        json!({"launched": false})
    };
    run.finish(outcome).await.expect("finish");
    (trace, launched)
}

/// The recording again, from the recording alone. Nobody launches
/// anything: the launch in the recording is the run loop's to bring back.
async fn replay_launched(recorded: &Path, out: &Path, policy: &str, run_the_agent: bool) {
    let recording = Recording::load(recorded).expect("load");
    assert_eq!(
        recording.launched_from(),
        Some(launched_from("link:phone-1"))
    );
    let parts = recording
        .parts(Live {
            model: None,
            tools: None,
            answerer: None,
        })
        .expect("parts");
    let deps = RunDeps {
        model: parts.model.clone(),
        tools: parts.tools.clone(),
        // The policy the recording was held to, so `run.created` has it.
        policy: Arc::new(tether_policy::RulePolicy::from_toml(policy).expect("policy")),
        sandbox: None,
        answerer: parts.answerer.clone(),
        kill: parts.kill.clone(),
        clock: Arc::new(SystemClock),
        replay: Some(parts.timeline.clone()),
    };
    let config = RunConfig {
        launched_from: recording.launched_from(),
        ..RunConfig::new(RunId("replayed".into()), out)
    };
    let mut run = Run::start(config, deps).await.expect("start");
    let outcome = if run_the_agent {
        json!(agent(&mut run, "Be brief.").await.expect("agent"))
    } else {
        json!({"launched": false})
    };
    run.finish(outcome).await.expect("finish");
    assert_eq!(parts.state.why(), None);
}

fn same_but_for_run_and_hash(before: &[Event], after: &[Event]) {
    assert_eq!(before.len(), after.len());
    for (old, new) in before.iter().zip(after) {
        let same = Event {
            run: old.run.clone(),
            hash: old.hash.clone(),
            ..new.clone()
        };
        assert_eq!(*old, same);
    }
}

#[tokio::test]
async fn a_launched_run_says_what_it_was_launched_from_and_replays_to_the_same_trace() {
    let dir = dir("replay_launched");
    let (recorded, launched) = record_launched(&dir, ALLOW_ALL).await;
    assert!(launched.allowed);
    assert_eq!(launched.rule.as_deref(), Some("all"));

    let before = read(&recorded);
    let created = serde_json::to_value(&before[0]).expect("json");
    assert_eq!(
        created["data"]["launched_from"],
        json!({"agent": "fixer", "task_sha256": "ab".repeat(32), "by": "link:phone-1",
               "device": "phone-1"})
    );
    // The launch is the run's first call, and it is not one of the agent's:
    // it counts toward no step and no budget.
    let call = serde_json::to_value(&before[launched.seq as usize]).expect("json");
    assert_eq!(call["type"], "tool.call");
    assert_eq!(
        call["data"],
        json!({"id": call["data"]["id"], "name": "launch", "server": "tether",
               "arguments": {"name": "fixer"}, "external": false})
    );
    assert_eq!(call["step"], 0);
    let result = serde_json::to_value(&before[launched.seq as usize + 2]).expect("json");
    assert_eq!(result["type"], "tool.result");
    assert_eq!(result["data"]["content"], "fixer launched by link:phone-1");

    let out = dir.join("replayed.jsonl");
    replay_launched(&recorded, &out, ALLOW_ALL, true).await;
    same_but_for_run_and_hash(&before, &read(&out));
}

#[tokio::test]
async fn a_refused_launch_ends_the_run_saying_so_and_replays_to_the_same_trace() {
    let dir = dir("replay_launch_refused");
    let (recorded, launched) = record_launched(&dir, NO_LAUNCHES).await;
    assert!(!launched.allowed);
    assert_eq!(launched.rule.as_deref(), Some("no-launches"));
    assert_eq!(launched.reason, "not from here");

    let before = read(&recorded);
    let types: Vec<String> = before
        .iter()
        .map(|e| {
            serde_json::to_value(e).expect("json")["type"]
                .as_str()
                .expect("type")
                .to_owned()
        })
        .collect();
    assert_eq!(
        types,
        [
            "run.created",
            "run.state",
            "tool.call",
            "policy.decision",
            "tool.result",
            "run.state",
            "run.finished"
        ]
    );
    let ended = serde_json::to_value(&before[5]).expect("json");
    assert_eq!(ended["data"]["state"], "finished");
    assert_eq!(ended["data"]["reason"], "launch refused: not from here");
    let result = serde_json::to_value(&before[4]).expect("json");
    assert_eq!(
        result["data"]["content"],
        "denied by rule no-launches: launch by link:phone-1"
    );

    let out = dir.join("replayed.jsonl");
    replay_launched(&recorded, &out, NO_LAUNCHES, false).await;
    same_but_for_run_and_hash(&before, &read(&out));
}

#[tokio::test]
async fn a_run_that_was_not_launched_has_no_launch_to_put_to_its_policy() {
    let dir = dir("launch_not_launched");
    let trace = dir.join("run.jsonl");
    let deps = RunDeps {
        model: Arc::new(model()),
        tools: Arc::new(Counter::default()),
        policy: Arc::new(AllowAll),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    let mut run = Run::start(RunConfig::new(RunId("run".into()), &trace), deps)
        .await
        .expect("start");
    assert!(matches!(run.launch().await, Err(RunError::NotLaunched)));
    run.finish(json!("done")).await.expect("finish");
    let created = serde_json::to_value(&read(&trace)[0]).expect("json");
    assert!(created["data"].get("launched_from").is_none());
}
