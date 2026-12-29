//! A rerun: the agent's own program run again and answered from a recording
//! of it. Here the program is a loop in this file, driving the run that
//! `tether_core::rerun` makes. `tether rerun` and the daemon's `Rerun` put a
//! real program behind the same run; their tests are with them.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::json;
use tether_core::rerun::{self, Prepared, RerunWith, Started};
use tether_core::resume::ResumeError;
use tether_core::{
    Clock, Recording, Run, RunConfig, RunDeps, RunError, SandboxRef, SystemClock, Unattended,
    DIVERGED,
};
use tether_mcp::sandbox_server::{SandboxServer, SERVER};
use tether_mcp::McpClient;
use tether_models::fake::FakeAdapter;
use tether_models::{Block, Completion, CompletionRequest, Message, Role};
use tether_policy::{KillSwitch, RulePolicy};
use tether_sandbox::process::ProcessSandbox;
use tether_sandbox::{Sandbox, SandboxSpec};
use tether_trace::TraceReader;
use tether_types::{Event, EventType, RunId, RunState, Usage, RERUN};

const POLICY: &str = r#"
[[rule]]
name = "all"
action = "allow"
"#;

/// A clock that moves 250 ms a read, so recorded timings are not all zero.
struct Ticking(AtomicU64);

impl Clock for Ticking {
    fn now_ms(&self) -> u64 {
        self.0.fetch_add(250, Ordering::SeqCst)
    }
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

/// What the scripted model says: write a file, read it back, report.
fn replies() -> Vec<Completion> {
    let usage = Usage {
        input_tokens: 100,
        output_tokens: 10,
        ..Usage::default()
    };
    vec![
        Completion::tool_use(
            "call_1",
            "write_file",
            json!({"path": "hello.txt", "content": "hello\n"}),
        )
        .with_usage(usage),
        Completion::tool_use("call_2", "read_file", json!({"path": "hello.txt"})).with_usage(usage),
        Completion::text("Wrote hello.txt and read it back.").with_usage(usage),
    ]
}

/// The program: a plain tool loop that reads its notes before each request
/// and tells the model each one. `changed_at` is the one line of it that a
/// test changes: from that request on it asks for something more.
async fn program(
    run: &mut Run,
    changed_at: Option<usize>,
) -> Result<(String, Vec<String>), RunError> {
    let mut messages = vec![
        Message::text(Role::System, "Use the tools."),
        Message::text(Role::User, "Write hello.txt, then show it to me."),
    ];
    let mut notes = Vec::new();
    for request in 1.. {
        for note in run.take_steers().await? {
            messages.push(Message::text(Role::User, format!("A note: {}", note.text)));
            notes.push(format!("request {request}: {}", note.text));
        }
        if changed_at == Some(request) {
            messages.push(Message::text(Role::User, "And say it in French."));
        }
        let asked = CompletionRequest {
            model: "fake-1".into(),
            messages: messages.clone(),
            tools: vec![],
            params: json!({}),
        };
        let reply = run.complete(asked).await?.message;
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
            return Ok((said, notes));
        }
        messages.push(Message {
            role: Role::Tool,
            content: results,
        });
    }
    unreachable!("the loop ends by returning")
}

/// How a recording is made.
#[derive(Default)]
struct Recorded {
    model_only: bool,
    steerable: bool,
    /// Post this note before the program's second request.
    note: Option<&'static str>,
    /// Stop the run from outside once this many requests are answered.
    killed_after: Option<usize>,
    launched: bool,
}

/// A run with real sandbox tools in `<trace>.workspace`.
async fn live_run(trace: &Path, config: RunConfig, model: FakeAdapter, kill: KillSwitch) -> Run {
    let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
    let spec = SandboxSpec::new(trace.with_extension("workspace"));
    let handle = sandbox.start(&spec).await.expect("sandbox");
    let builtin: Arc<dyn McpClient> = Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
    let tools = tether_core::tools::connect(Some((SERVER.to_owned(), builtin)), &[])
        .await
        .expect("tools");
    let deps = RunDeps {
        model: Arc::new(model),
        tools: Arc::new(tools),
        policy: Arc::new(RulePolicy::from_toml(POLICY).expect("policy")),
        sandbox: Some(SandboxRef { sandbox, handle }),
        answerer: Arc::new(Unattended),
        kill,
        clock: Arc::new(Ticking(AtomicU64::new(1_700_000_000_000))),
        replay: None,
    };
    Run::start(config, deps).await.expect("start")
}

/// Record one run of the program and return its trace.
async fn record(dir: &Path, how: Recorded) -> PathBuf {
    let trace = dir.join("recorded.jsonl");
    let config = RunConfig {
        model_only: how.model_only,
        steerable: how.steerable || how.note.is_some(),
        launched_from: how.launched.then(|| tether_types::LaunchedFrom {
            agent: "fixer".into(),
            task_sha256: "e3b0".into(),
            by: "operator".into(),
            device: None,
            signature: None,
            signature_alg: None,
        }),
        ..RunConfig::new(RunId("recorded".into()), &trace)
    };
    let kill = KillSwitch::new();
    let model = FakeAdapter::new(replies()).priced(0.01);
    let mut run = live_run(&trace, config, model, kill.clone()).await;
    if how.launched {
        assert!(run.launch().await.expect("launch").allowed);
    }
    if how.note.is_none() && how.killed_after.is_none() {
        let (answer, _) = program(&mut run, None).await.expect("the program");
        run.finish(json!(answer)).await.expect("finish");
        return trace;
    }
    // The same loop, a request at a time, so something can happen between.
    let mut messages = vec![
        Message::text(Role::System, "Use the tools."),
        Message::text(Role::User, "Write hello.txt, then show it to me."),
    ];
    for request in 1..=3 {
        if let (2, Some(text)) = (request, how.note) {
            let note = tether_core::Note::new(text.into(), "operator".into(), Default::default());
            drop(run.steers().post(note.expect("note")));
        }
        if how.killed_after == Some(request - 1) {
            kill.trip("stopped by the test");
        }
        let taken = match run.take_steers().await {
            Ok(notes) => notes,
            Err(_) => return trace,
        };
        for note in taken {
            messages.push(Message::text(Role::User, format!("A note: {}", note.text)));
        }
        let asked = CompletionRequest {
            model: "fake-1".into(),
            messages: messages.clone(),
            tools: vec![],
            params: json!({}),
        };
        let reply = match run.complete(asked).await {
            Ok(reply) => reply.message,
            // Halted by the kill switch: the recording ends here.
            Err(_) => return trace,
        };
        messages.push(reply.clone());
        let mut results = Vec::new();
        for block in reply.content {
            if let Block::ToolUse {
                id,
                name,
                arguments,
            } = block
            {
                let result = run.call_tool(&id, &name, arguments).await.expect("tool");
                results.push(Block::ToolResult {
                    id,
                    content: json!(result.content),
                    is_error: result.is_error,
                });
            }
        }
        if !results.is_empty() {
            messages.push(Message {
                role: Role::Tool,
                content: results,
            });
        }
    }
    run.finish(json!("done")).await.expect("finish");
    trace
}

/// Start a rerun of `recorded` with `live` to answer once it has left the
/// recording.
async fn start(
    recorded: &Path,
    out: &Path,
    live: &Arc<FakeAdapter>,
    live_after_divergence: bool,
) -> Started {
    let recording = Recording::load(recorded).expect("load");
    let prepared = Prepared::new(recording, None, live_after_divergence).expect("prepared");
    let with = RerunWith {
        model: live.clone(),
        answerer: Arc::new(Unattended),
        clock: Arc::new(SystemClock),
        start_servers: false,
    };
    prepared
        .start(out, RunId("rerun".into()), with)
        .await
        .expect("start")
}

fn refused(recorded: &Path) -> String {
    let recording = Recording::load(recorded).expect("load");
    match Prepared::new(recording, None, false) {
        Err(ResumeError::Refused(why)) => why,
        Err(other) => panic!("refused another way: {other}"),
        Ok(_) => panic!("it was not refused"),
    }
}

fn halted(events: &[Event]) -> Option<(u64, &str)> {
    events.iter().rev().find_map(|event| match &event.body {
        EventType::RunStateChanged {
            state: RunState::Halted,
            reason,
            ..
        } => Some((event.seq, reason.as_str())),
        _ => None,
    })
}

/// What a trace asked for, in order: each model request by its message
/// hashes, each tool call by its name and arguments.
fn asked(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.body {
            EventType::ModelRequest(request) => Some(request.messages.join(",")),
            EventType::ToolCall(call) => Some(format!("{} {}", call.name, call.arguments)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_unchanged_program_is_answered_from_the_recording_and_nothing_live_is_asked() {
    let dir = dir("rerun_unchanged");
    let recorded = record(&dir, Recorded::default()).await;
    let out = dir.join("rerun.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));

    let mut started = start(&recorded, &out, &live, false).await;
    let (answer, _) = program(&mut started.run, None).await.expect("the program");
    started.run.finish(json!(answer)).await.expect("finish");

    assert_eq!(answer, "Wrote hello.txt and read it back.");
    // The run never left its recording, and the live model was never asked.
    assert!(!started.state.left());
    assert_eq!(live.requests().len(), 0);
    // No tool ran: the workspace the live tools would work in is empty.
    let made: Vec<_> = fs::read_dir(&started.workspace)
        .expect("workspace")
        .collect();
    assert!(made.is_empty(), "{made:?}");

    let (before, after) = (read(&recorded), read(&out));
    assert_eq!(asked(&before), asked(&after));
    // Every event is the recorded one again, its timestamp, latency and
    // price included: all but the first, which names the recording.
    assert_eq!(before.len(), after.len());
    for (old, new) in before.iter().zip(&after).skip(1) {
        assert_eq!(
            serde_json::to_value(&old.body).expect("json"),
            json!(new.body)
        );
        assert_eq!(
            (old.ts, old.step, old.parent),
            (new.ts, new.step, new.parent)
        );
    }
    let last = before.last().expect("events");
    let parent = tether_trace::fork::rerun_of(&after[0]).expect("a recording named");
    assert_eq!(
        (
            parent.run_id.as_str(),
            parent.step,
            parent.seq,
            &parent.hash
        ),
        ("recorded", 3, last.seq, &last.hash)
    );
    assert_eq!(parent.mode.as_deref(), Some(RERUN));
    // It names the recording and carries none of it.
    assert!(tether_trace::fork::parent_of(&after[0]).is_none());
    tether_trace::verify(&out).expect("the rerun verifies alone");

    let report = rerun::report(
        &Recording::load(&recorded).expect("load"),
        &Recording::load(&out).expect("load"),
    );
    assert_eq!((report.requests, report.matched), (3, 3));
    assert_eq!((report.matched_through, report.diverged), (3, None));
}

#[tokio::test]
async fn a_changed_third_request_halts_the_run_as_diverged_on_that_request() {
    let dir = dir("rerun_diverged");
    let recorded = record(&dir, Recorded::default()).await;
    let out = dir.join("rerun.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));

    let mut started = start(&recorded, &out, &live, false).await;
    let stopped = program(&mut started.run, Some(3)).await;

    let why = "model request 3 has no recorded response: message 7 of 7 differs from the recording";
    match stopped {
        Err(RunError::Halted { reason }) => assert_eq!(reason, format!("{DIVERGED}: {why}")),
        other => panic!("not halted as diverged: {other:?}"),
    }
    assert_eq!(started.run.state(), RunState::Halted);
    assert_eq!(started.state.why().as_deref(), Some(why));
    // Nothing live was asked: the divergence is reported, not gone past.
    assert_eq!(live.requests().len(), 0);

    let events = read(&out);
    let (at, reason) = halted(&events).expect("a halt");
    assert_eq!(reason, format!("{DIVERGED}: {why}"));
    // The request that differs is in the trace, with its decision, and the
    // halt is the next event.
    let request = &events[at as usize - 2];
    assert!(
        matches!(request.body, EventType::ModelRequest(_)),
        "{request:?}"
    );
    assert_eq!(request.step, 3);
    assert!(matches!(
        events[at as usize - 1].body,
        EventType::PolicyDecision { subject, .. } if subject == request.seq
    ));
    assert_eq!(at as usize, events.len() - 1);

    let report = rerun::report(
        &Recording::load(&recorded).expect("load"),
        &Recording::load(&out).expect("load"),
    );
    assert_eq!((report.requests, report.matched), (3, 2));
    assert_eq!((report.matched_through, report.diverged_at), (2, Some(3)));
    assert_eq!(report.diverged.as_deref(), Some(why));
    assert!(report.stopped);
}

#[tokio::test]
async fn with_live_after_divergence_the_changed_request_goes_to_the_live_model() {
    let dir = dir("rerun_diverged_live");
    let recorded = record(&dir, Recorded::default()).await;
    let out = dir.join("rerun.jsonl");
    let live = Arc::new(FakeAdapter::new([
        Completion::tool_use("call_3", "read_file", json!({"path": "hello.txt"})),
        Completion::text("J'ai ecrit hello.txt."),
    ]));

    let mut started = start(&recorded, &out, &live, true).await;
    let (answer, _) = program(&mut started.run, Some(3))
        .await
        .expect("the program");
    started.run.finish(json!(answer)).await.expect("finish");

    assert_eq!(answer, "J'ai ecrit hello.txt.");
    assert!(started.state.diverged());
    assert_eq!(live.requests().len(), 2);
    // Before the first live tool call the workspace was brought to where
    // the recording left its own, so the live read found the file.
    let written = fs::read_to_string(started.workspace.join("hello.txt")).expect("the file");
    assert_eq!(written, "hello\n");
    let events = read(&out);
    assert!(halted(&events).is_none());
    let live_read = events
        .iter()
        .rev()
        .find_map(|event| match &event.body {
            EventType::ToolResult(result) => Some(result),
            _ => None,
        })
        .expect("a result");
    assert!(!live_read.is_error, "{live_read:?}");

    let report = rerun::report(
        &Recording::load(&recorded).expect("load"),
        &Recording::load(&out).expect("load"),
    );
    assert_eq!((report.requests, report.matched), (4, 2));
    assert_eq!((report.diverged_at, report.stopped), (Some(3), false));
}

#[tokio::test]
async fn where_the_recording_ends_the_run_goes_live_and_that_is_no_divergence() {
    let dir = dir("rerun_ended");
    // Stopped from outside after two requests: the third was never made.
    let how = Recorded {
        killed_after: Some(2),
        ..Recorded::default()
    };
    let recorded = record(&dir, how).await;
    let (_, reason) = {
        let events = read(&recorded);
        let (at, reason) = halted(&events).expect("the recording halted");
        (at, reason.to_owned())
    };
    assert_eq!(reason, "kill switch: stopped by the test");
    let out = dir.join("rerun.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("Done, live.")]).priced(0.05));

    // Without `live_after_divergence`: the end of a recording is not one.
    let mut started = start(&recorded, &out, &live, false).await;
    let (answer, _) = program(&mut started.run, None).await.expect("the program");
    started.run.finish(json!(answer)).await.expect("finish");

    assert_eq!(answer, "Done, live.");
    assert!(started.state.left());
    assert!(!started.state.diverged());
    assert_eq!(live.requests().len(), 1);
    let events = read(&out);
    assert!(halted(&events).is_none());
    // The two recorded requests cost what they were recorded as costing,
    // and the live one what the live model charges.
    let spent: Vec<f64> = events
        .iter()
        .filter_map(|event| match &event.body {
            EventType::BudgetTick {
                price: Some(price), ..
            } => Some(price.usd),
            _ => None,
        })
        .collect();
    assert_eq!(spent, [0.01, 0.01, 0.05]);

    let report = rerun::report(
        &Recording::load(&recorded).expect("load"),
        &Recording::load(&out).expect("load"),
    );
    assert_eq!((report.requests, report.matched), (3, 2));
    assert_eq!((report.matched_through, report.diverged), (2, None));
}

#[tokio::test]
async fn the_program_gets_the_recorded_note_at_the_same_request() {
    let dir = dir("rerun_note");
    let how = Recorded {
        note: Some("keep it short"),
        ..Recorded::default()
    };
    let recorded = record(&dir, how).await;
    let out = dir.join("rerun.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));

    // Nobody posts anything: the note in the recording is the run's to
    // bring back, where the recording has it.
    let mut started = start(&recorded, &out, &live, false).await;
    let (_, notes) = program(&mut started.run, None).await.expect("the program");
    started.run.finish(json!("done")).await.expect("finish");

    assert_eq!(notes, ["request 2: keep it short"]);
    assert!(!started.state.left());
    assert_eq!(live.requests().len(), 0);
    let kinds = |events: &[Event]| -> Vec<String> {
        events
            .iter()
            .map(|e| json!(e)["type"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let (before, after) = (read(&recorded), read(&out));
    assert_eq!(kinds(&before), kinds(&after));
    let note = |events: &[Event]| {
        events.iter().find_map(|event| match &event.body {
            EventType::SteerNote { id, text, .. } => Some((event.seq, id.clone(), text.clone())),
            _ => None,
        })
    };
    assert_eq!(note(&before), note(&after));
}

#[tokio::test]
async fn a_rerun_that_is_launched_again_makes_the_launch_where_the_recording_has_it() {
    let dir = dir("rerun_relaunched");
    let how = Recorded {
        launched: true,
        ..Recorded::default()
    };
    let recorded = record(&dir, how).await;
    let from = |agent: &str| tether_types::LaunchedFrom {
        agent: agent.into(),
        task_sha256: "abcd".into(),
        by: "link:phone-1".into(),
        device: Some("phone-1".into()),
        signature: None,
        signature_alg: None,
    };
    let prepared = || {
        let recording = Recording::load(&recorded).expect("load");
        Prepared::new(recording, None, false).expect("prepared")
    };
    // Only from the table the recording was launched from, and only a
    // recording that was launched.
    let other = prepared().launched(from("sweeper")).err().expect("refused");
    assert!(
        other.to_string().contains("\"fixer\", not \"sweeper\""),
        "{other}"
    );
    let plain = record(&self::dir("rerun_relaunched_plain"), Recorded::default()).await;
    let plain = Prepared::new(Recording::load(&plain).expect("load"), None, false)
        .expect("prepared")
        .launched(from("fixer"))
        .err()
        .expect("refused");
    assert!(plain.to_string().contains("was not launched"), "{plain}");

    let out = dir.join("rerun.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));
    let with = RerunWith {
        model: live.clone(),
        answerer: Arc::new(Unattended),
        clock: Arc::new(SystemClock),
        start_servers: false,
    };
    let mut started = prepared()
        .launched(from("fixer"))
        .expect("launched")
        .start(&out, RunId("rerun".into()), with)
        .await
        .expect("start");
    // The launch is put to the policy before the program asks anything.
    let launched = started.run.launch().await.expect("launch");
    assert!(launched.allowed);
    assert_eq!(launched.seq, 2);
    let (answer, _) = program(&mut started.run, None).await.expect("the program");
    started.run.finish(json!(answer)).await.expect("finish");

    assert!(!started.state.left());
    assert!(live.requests().is_empty());
    let (before, after) = (read(&recorded), read(&out));
    // Event for event the recording, with the launch made once, under the
    // id and at the time it was recorded with, by whoever asked this time.
    assert_eq!(before.len(), after.len());
    assert_eq!(
        json!(after[0])["data"]["launched_from"],
        json!({"agent": "fixer", "task_sha256": "abcd", "by": "link:phone-1", "device": "phone-1"})
    );
    for (old, new) in before.iter().zip(&after).skip(1) {
        assert_eq!(old.ts, new.ts);
        assert_eq!(json!(old)["type"], json!(new)["type"]);
    }
    let call = |events: &[Event]| match &events[2].body {
        EventType::ToolCall(call) => (call.id.clone(), call.name.clone()),
        other => panic!("{other:?}"),
    };
    assert_eq!(call(&before), call(&after));
    assert_eq!(call(&after).1, tether_types::LAUNCH);
    let said = |events: &[Event]| json!(events[4])["data"]["content"].clone();
    assert_eq!(said(&before), json!("fixer launched by operator"));
    assert_eq!(said(&after), json!("fixer launched by link:phone-1"));
}

#[tokio::test]
async fn a_launched_recording_is_rerun_without_its_launch() {
    let dir = dir("rerun_launched");
    let how = Recorded {
        launched: true,
        ..Recorded::default()
    };
    let recorded = record(&dir, how).await;
    let out = dir.join("rerun.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));

    let mut started = start(&recorded, &out, &live, false).await;
    let (answer, _) = program(&mut started.run, None).await.expect("the program");
    started.run.finish(json!(answer)).await.expect("finish");

    assert!(!started.state.left());
    let (before, after) = (read(&recorded), read(&out));
    // The launch was the recorded run's: three events the rerun does not
    // have, and it does not say it was launched.
    assert_eq!(before.len(), after.len() + 3);
    assert!(json!(after[0])["data"].get("launched_from").is_none());
    let launches = |events: &[Event]| {
        events
            .iter()
            .filter(|e| matches!(&e.body, EventType::ToolCall(c) if c.name == tether_types::LAUNCH))
            .count()
    };
    assert_eq!((launches(&before), launches(&after)), (1, 0));
    // What is left lines up with the recording, time for time.
    let times = |events: &[Event]| -> Vec<_> {
        events
            .iter()
            .filter(|e| matches!(e.body, EventType::ModelResponse(_)))
            .map(|e| e.ts)
            .collect()
    };
    assert_eq!(times(&before), times(&after));
}

#[tokio::test]
async fn a_recording_whose_agent_ran_its_own_tools_is_refused_before_anything_starts() {
    let dir = dir("rerun_refused");
    let how = Recorded {
        model_only: true,
        ..Recorded::default()
    };
    let model_only = record(&dir, how).await;

    let why = refused(&model_only);

    assert!(
        why.starts_with("this run cannot be rerun: the run was model-only"),
        "{why}"
    );
    assert!(why.contains("run them again for real"), "{why}");
    // Nothing was made: no trace, no workspace.
    assert!(!dir.join("rerun.jsonl").exists());
    assert!(!dir.join("rerun.workspace").exists());
}

#[tokio::test]
async fn a_recording_with_tool_calls_the_agent_reported_is_refused() {
    let dir = dir("rerun_refused_hook");
    let trace = dir.join("recorded.jsonl");
    let model = FakeAdapter::new([Completion::text("Done.")]);
    let config = RunConfig::new(RunId("recorded".into()), &trace);
    let mut run = live_run(&trace, config, model, KillSwitch::new()).await;
    let asked = CompletionRequest {
        model: "fake-1".into(),
        messages: vec![Message::text(Role::User, "Read notes.txt.")],
        tools: vec![],
        params: json!({}),
    };
    run.complete(asked).await.expect("complete");
    run.agent_tool_call("toolu_1", "Read", json!({"file_path": "notes.txt"}))
        .await
        .expect("asked");
    run.agent_tool_result("toolu_1", json!("the notes"), false)
        .await
        .expect("reported");
    run.finish(json!("done")).await.expect("finish");

    let why = refused(&trace);

    assert!(why.contains("ran tools of its own"), "{why}");
}

/// Answers every ask the same way, and counts them.
struct Says {
    allow: bool,
    asked: AtomicU64,
}

#[async_trait::async_trait]
impl tether_core::Answerer for Says {
    async fn answer(&self, _ask: &tether_core::AskRequest) -> tether_core::AskOutcome {
        self.asked.fetch_add(1, Ordering::SeqCst);
        tether_core::AskOutcome::Answered {
            allow: self.allow,
            answered_by: "test".into(),
            detail: Default::default(),
        }
    }
}

const ASK_TO_WRITE: &str = r#"
[[rule]]
name = "writes"
match = { tool = "sandbox.write_file" }
action = "ask"

[[rule]]
name = "rest"
action = "allow"
"#;

#[tokio::test]
async fn a_recorded_yes_is_never_given_to_another_call_which_a_person_is_asked_about() {
    let dir = dir("rerun_answer_bound");
    // Recorded under a policy that asks before a write, with a yes.
    let recorded = dir.join("recorded.jsonl");
    {
        let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
        let spec = SandboxSpec::new(recorded.with_extension("workspace"));
        let handle = sandbox.start(&spec).await.expect("sandbox");
        let builtin: Arc<dyn McpClient> =
            Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
        let tools = tether_core::tools::connect(Some((SERVER.to_owned(), builtin)), &[])
            .await
            .expect("tools");
        let deps = RunDeps {
            model: Arc::new(FakeAdapter::new(replies())),
            tools: Arc::new(tools),
            policy: Arc::new(RulePolicy::from_toml(ASK_TO_WRITE).expect("policy")),
            sandbox: Some(SandboxRef { sandbox, handle }),
            answerer: Arc::new(Says {
                allow: true,
                asked: AtomicU64::new(0),
            }),
            kill: KillSwitch::new(),
            clock: Arc::new(SystemClock),
            replay: None,
        };
        let config = RunConfig::new(RunId("recorded".into()), &recorded);
        let mut run = Run::start(config, deps).await.expect("start");
        let (answer, _) = program(&mut run, None).await.expect("the program");
        run.finish(json!(answer)).await.expect("finish");
    }

    // Run again by a program that writes somewhere else. Whoever is there
    // now says no.
    let out = dir.join("rerun.jsonl");
    let now = Arc::new(Says {
        allow: false,
        asked: AtomicU64::new(0),
    });
    let prepared =
        Prepared::new(Recording::load(&recorded).expect("load"), None, true).expect("prepared");
    let with = RerunWith {
        model: Arc::new(FakeAdapter::new([Completion::text("never said")])),
        answerer: now.clone(),
        clock: Arc::new(SystemClock),
        start_servers: false,
    };
    let mut started = prepared
        .start(&out, RunId("rerun".into()), with)
        .await
        .expect("start");
    let first = CompletionRequest {
        model: "fake-1".into(),
        messages: vec![
            Message::text(Role::System, "Use the tools."),
            Message::text(Role::User, "Write hello.txt, then show it to me."),
        ],
        tools: vec![],
        params: json!({}),
    };
    started
        .run
        .complete(first)
        .await
        .expect("the recorded reply");
    let elsewhere = json!({"path": "elsewhere.txt", "content": "not what was approved\n"});
    let result = started
        .run
        .call_tool("call_1", "write_file", elsewhere)
        .await
        .expect("a result");

    // The yes in the recording was for hello.txt. It was not given to this
    // call: the person there now was asked, said no, and nothing was
    // written.
    assert_eq!(now.asked.load(Ordering::SeqCst), 1);
    assert!(result.is_error, "{result:?}");
    assert!(
        json!(result.content).to_string().contains("denied by test"),
        "{result:?}"
    );
    assert!(!started.workspace.join("elsewhere.txt").exists());
    let answers: Vec<_> = read(&out)
        .into_iter()
        .filter_map(|event| match event.body {
            EventType::PolicyAnswer {
                answered_by, allow, ..
            } => Some((answered_by, allow)),
            _ => None,
        })
        .collect();
    assert_eq!(answers, [("test".to_owned(), false)]);
}

#[tokio::test]
async fn a_recorded_yes_is_given_again_to_the_call_it_was_for() {
    let dir = dir("rerun_answer_same");
    let recorded = dir.join("recorded.jsonl");
    {
        let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
        let spec = SandboxSpec::new(recorded.with_extension("workspace"));
        let handle = sandbox.start(&spec).await.expect("sandbox");
        let builtin: Arc<dyn McpClient> =
            Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
        let tools = tether_core::tools::connect(Some((SERVER.to_owned(), builtin)), &[])
            .await
            .expect("tools");
        let deps = RunDeps {
            model: Arc::new(FakeAdapter::new(replies())),
            tools: Arc::new(tools),
            policy: Arc::new(RulePolicy::from_toml(ASK_TO_WRITE).expect("policy")),
            sandbox: Some(SandboxRef { sandbox, handle }),
            answerer: Arc::new(Says {
                allow: true,
                asked: AtomicU64::new(0),
            }),
            kill: KillSwitch::new(),
            clock: Arc::new(SystemClock),
            replay: None,
        };
        let config = RunConfig::new(RunId("recorded".into()), &recorded);
        let mut run = Run::start(config, deps).await.expect("start");
        let (answer, _) = program(&mut run, None).await.expect("the program");
        run.finish(json!(answer)).await.expect("finish");
    }
    let out = dir.join("rerun.jsonl");
    let now = Arc::new(Says {
        allow: false,
        asked: AtomicU64::new(0),
    });
    let prepared =
        Prepared::new(Recording::load(&recorded).expect("load"), None, false).expect("prepared");
    let with = RerunWith {
        model: Arc::new(FakeAdapter::new([Completion::text("never said")])),
        answerer: now.clone(),
        clock: Arc::new(SystemClock),
        start_servers: false,
    };
    let mut started = prepared
        .start(&out, RunId("rerun".into()), with)
        .await
        .expect("start");

    let (answer, _) = program(&mut started.run, None).await.expect("the program");

    // The same call, answered from the recording: nobody is asked again,
    // and nothing runs.
    assert_eq!(answer, "Wrote hello.txt and read it back.");
    assert_eq!(now.asked.load(Ordering::SeqCst), 0);
    assert!(!started.state.left());
}

// ---------- a fork with the program run again ----------

fn note(text: &str) -> tether_core::Note {
    tether_core::Note::new(text.into(), "operator".into(), Default::default()).expect("note")
}

/// Start a fork of `recorded` at the end of `step`, with `live` to answer
/// from there.
async fn start_fork(
    recorded: &Path,
    out: &Path,
    live: &Arc<FakeAdapter>,
    step: u64,
    policy: Option<&str>,
    with_note: Option<&str>,
) -> Started {
    let recording = Recording::load(recorded).expect("load");
    let prepared = Prepared::fork(
        recording,
        step,
        policy.map(str::to_owned),
        with_note.map(note),
    )
    .expect("prepared");
    let with = RerunWith {
        model: live.clone(),
        answerer: Arc::new(Unattended),
        clock: Arc::new(SystemClock),
        start_servers: false,
    };
    prepared
        .start(out, RunId("fork".into()), with)
        .await
        .expect("start")
}

/// Where a trace has its fork marker, and the policy on it.
fn fork_marker(events: &[Event]) -> Option<(u64, u64, Option<&str>)> {
    events.iter().find_map(|event| match &event.body {
        EventType::RunStateChanged {
            state: RunState::Running,
            reason,
            policy,
        } if reason == "forked" => Some((event.seq, event.step, policy.as_deref())),
        _ => None,
    })
}

/// The type of each event, as the trace spells it.
fn names(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|event| json!(event)["type"].as_str().expect("type").to_owned())
        .collect()
}

#[tokio::test]
async fn a_fork_is_answered_from_the_recording_to_its_step_and_the_program_has_the_note_after() {
    let dir = dir("rerun_fork_note");
    let recorded = record(
        &dir,
        Recorded {
            steerable: true,
            ..Recorded::default()
        },
    )
    .await;
    let out = dir.join("fork.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("Said live.")]).priced(0.05));
    let mut started = start_fork(&recorded, &out, &live, 1, None, Some("Stop there.")).await;

    let (answer, notes) = program(&mut started.run, None).await.expect("the program");
    started.run.finish(json!(answer)).await.expect("finish");

    // Step 1 came from the recording. The note was there for the reading
    // before the second request, which went to the live model.
    assert_eq!(answer, "Said live.");
    assert_eq!(notes, ["request 2: Stop there."]);
    assert_eq!(live.requests().len(), 1);
    assert!(started.state.left() && !started.state.diverged());
    let (before, after) = (read(&recorded), read(&out));
    let (at, step, policy) = fork_marker(&after).expect("a fork marker");
    assert_eq!((step, policy), (1, None));
    let at = at as usize;
    // Up to the marker it is the recording again.
    for (old, again) in before[1..at].iter().zip(&after[1..at]) {
        assert_eq!((&old.body, old.ts), (&again.body, again.ts));
    }
    assert_eq!(
        names(&after[at..at + 9]),
        [
            "run.state",
            "budget.tick",
            "tool.call",
            "policy.decision",
            "steer.note",
            "tool.result",
            "steer.read",
            "checkpoint",
            "model.request",
        ]
    );
    assert_eq!(after[at + 8].step, 2);
    // The marker is written when it happens, not at a recorded time.
    assert!(after[at].ts > after[at - 1].ts);

    // It names the recording, the step, and the event the step ends on.
    let EventType::RunCreated(created) = &after[0].body else {
        panic!("no run.created");
    };
    let parent = &created["parent"];
    assert_eq!(parent["mode"], RERUN);
    assert_eq!(parent["run_id"], "recorded");
    assert_eq!(parent["step"], 1);
    let end = parent["seq"].as_u64().expect("seq") as usize;
    assert_eq!(before[end].step, 1);
    assert_eq!(before[end + 1].step, 2);
    assert_eq!(parent["hash"], json!(before[end].hash));

    // The fork's trace is a recording like any other: the program run
    // again against it is forked at the same place, with the same note,
    // and nothing is asked live.
    let again = dir.join("again.jsonl");
    let never = Arc::new(FakeAdapter::new([Completion::text("never said")]));
    let mut rerun = start(&out, &again, &never, false).await;
    let (answer, notes) = program(&mut rerun.run, None).await.expect("the program");
    rerun.run.finish(json!(answer)).await.expect("finish");
    assert_eq!(answer, "Said live.");
    assert_eq!(notes, ["request 2: Stop there."]);
    assert_eq!(never.requests().len(), 0);
    let twice = read(&again);
    assert_eq!(names(&twice), names(&after));
    for (old, new) in after[1..].iter().zip(&twice[1..]) {
        assert_eq!((&old.body, old.ts), (&new.body, new.ts));
    }
}

const ONE_TOOL_CALL: &str = r#"
[budget]
max_tool_calls = 1

[[rule]]
name = "all"
action = "allow"
"#;

#[tokio::test]
async fn a_forks_policy_holds_from_the_fork_point_and_not_before_it() {
    let dir = dir("rerun_fork_policy");
    let recorded = record(&dir, Recorded::default()).await;
    let out = dir.join("fork.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));
    // By the end of step 2 the recorded run had made two tool calls.
    let mut started = start_fork(&recorded, &out, &live, 2, Some(ONE_TOOL_CALL), None).await;

    let err = program(&mut started.run, None).await.expect_err("halted");

    // Both went by untouched, under the recording's own policy. The limit
    // came in at the fork point and halted the run before its first live
    // request.
    let why = "budget exceeded: max_tool_calls (2 of 1)";
    assert!(
        matches!(&err, RunError::Halted { reason } if reason == why),
        "{err}"
    );
    assert_eq!(live.requests().len(), 0);
    let after = read(&out);
    let (at, step, policy) = fork_marker(&after).expect("a fork marker");
    assert_eq!((step, policy), (2, Some(ONE_TOOL_CALL)));
    let at = at as usize;
    let EventType::BudgetTick { budget, price } = &after[at + 1].body else {
        panic!("no tick after the marker");
    };
    assert_eq!(
        (budget.tool_calls_used, budget.tool_calls_limit),
        (2, Some(1))
    );
    assert!(price.is_none());
    // The finished step is checkpointed first, as before any request.
    assert_eq!(halted(&after), Some((at as u64 + 3, why)));
    assert_eq!(asked(&after).len(), 4);
    // A reader of the trace alone knows which policy held where.
    let policies = tether_trace::resumed::policies(&after);
    assert_eq!(policies.len(), 2);
    assert_eq!(policies[1], (at as u64, ONE_TOOL_CALL));
}

#[tokio::test]
async fn a_program_that_differs_before_the_step_is_halted_there_and_never_forked() {
    let dir = dir("rerun_fork_diverged");
    let recorded = record(
        &dir,
        Recorded {
            steerable: true,
            ..Recorded::default()
        },
    )
    .await;
    let out = dir.join("fork.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));
    let mut started = start_fork(&recorded, &out, &live, 2, None, Some("Never read.")).await;

    let err = program(&mut started.run, Some(2))
        .await
        .expect_err("halted");

    assert!(
        matches!(&err, RunError::Halted { reason } if reason.starts_with(DIVERGED)),
        "{err}"
    );
    assert_eq!(live.requests().len(), 0);
    let after = read(&out);
    assert!(fork_marker(&after).is_none());
    assert!(!names(&after).iter().any(|name| name == "steer.note"));
    let (_, why) = halted(&after).expect("halted");
    assert!(
        why.contains("model request 2 has no recorded response"),
        "{why}"
    );
    assert_eq!(after.last().expect("events").step, 2);
}

#[tokio::test]
async fn a_fork_that_cannot_be_made_is_refused_before_anything_starts() {
    let dir = dir("rerun_fork_refused");
    let recorded = record(&dir, Recorded::default()).await;
    let refused = |step: u64, with_note: Option<&str>| {
        let recording = Recording::load(&recorded).expect("load");
        match Prepared::fork(recording, step, None, with_note.map(note)) {
            Err(ResumeError::Refused(why)) => why,
            Err(other) => panic!("refused another way: {other}"),
            Ok(_) => panic!("it was not refused"),
        }
    };

    // No such step.
    let why = refused(9, None);
    assert!(
        why.contains("it has no step 9 to fork at; its steps are 1 to 3"),
        "{why}"
    );
    // A note for a program that reads none.
    let why = refused(1, Some("Read by nobody."));
    assert!(
        why.contains("the recorded run's program does not read notes"),
        "{why}"
    );
}

const NO_WRITES: &str = r#"
[[rule]]
name = "no-writes"
match = { tool = "sandbox.write_file" }
action = "deny"
reason = "nothing is written in this run"

[[rule]]
name = "rest"
action = "allow"
"#;

#[tokio::test]
async fn a_policy_the_caller_gives_holds_past_a_looser_one_on_a_recorded_fork_marker() {
    let dir = dir("rerun_fork_policy_given");
    // Recorded under a policy that refuses writes, then forked at step 1
    // under one that allows everything: the fork's trace starts under the
    // first and has the second on its marker.
    let trace = dir.join("recorded.jsonl");
    let config = RunConfig::new(RunId("recorded".into()), &trace);
    let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
    let spec = SandboxSpec::new(trace.with_extension("workspace"));
    let handle = sandbox.start(&spec).await.expect("sandbox");
    let builtin: Arc<dyn McpClient> = Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
    let tools = tether_core::tools::connect(Some((SERVER.to_owned(), builtin)), &[])
        .await
        .expect("tools");
    let again = || {
        Completion::tool_use(
            "call_9",
            "write_file",
            json!({"path": "late.txt", "content": "late\n"}),
        )
    };
    let deps = RunDeps {
        model: Arc::new(FakeAdapter::new([
            replies().remove(0),
            again(),
            Completion::text("Done."),
        ])),
        tools: Arc::new(tools),
        policy: Arc::new(RulePolicy::from_toml(NO_WRITES).expect("policy")),
        sandbox: Some(SandboxRef { sandbox, handle }),
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(SystemClock),
        replay: None,
    };
    let mut run = Run::start(config, deps).await.expect("start");
    let (answer, _) = program(&mut run, None).await.expect("the program");
    run.finish(json!(answer)).await.expect("finish");

    let forked = dir.join("fork.jsonl");
    let live = Arc::new(FakeAdapter::new([again(), Completion::text("Done.")]));
    let mut started = start_fork(&trace, &forked, &live, 1, Some(POLICY), None).await;
    let (answer, _) = program(&mut started.run, None).await.expect("the program");
    started.run.finish(json!(answer)).await.expect("finish");
    let fork = read(&forked);
    assert_eq!(fork_marker(&fork).expect("a marker").2, Some(POLICY));
    // In the fork, the write after the marker was allowed.
    assert!(started.workspace.join("late.txt").exists());

    // Rerun the fork's trace, giving the policy it started under by name.
    // It is the caller's, so it holds to the end: the marker is written
    // again and its looser policy is not taken up.
    let out = dir.join("again.jsonl");
    let recording = Recording::load(&forked).expect("load");
    assert_eq!(recording.first_policy_toml(), Some(NO_WRITES));
    let prepared = Prepared::new(recording, Some(NO_WRITES.to_owned()), true).expect("prepared");
    assert!(!prepared.policy_changed());
    let with = RerunWith {
        model: Arc::new(FakeAdapter::new([Completion::text("Done.")])),
        answerer: Arc::new(Unattended),
        clock: Arc::new(SystemClock),
        start_servers: false,
    };
    let mut rerun = prepared
        .start(&out, RunId("again".into()), with)
        .await
        .expect("start");
    let _ = program(&mut rerun.run, None).await;

    let after = read(&out);
    assert!(fork_marker(&after).is_some());
    let denied = after
        .iter()
        .filter(|event| {
            matches!(
                &event.body,
                EventType::PolicyDecision { rule: Some(rule), .. } if rule == "no-writes"
            )
        })
        .count();
    // Both writes, the one before the marker and the one after it.
    assert_eq!(denied, 2, "{:?}", names(&after));
    assert!(!rerun.workspace.join("late.txt").exists());
}

#[tokio::test]
async fn a_step_that_ends_in_a_refused_call_is_forked_after_that_call_and_never_inside_it() {
    let dir = dir("rerun_fork_refused_call");
    // Step 1 of the recording ends with a write its policy refused, so
    // the recording has no result of it to give.
    let trace = dir.join("recorded.jsonl");
    let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
    let spec = SandboxSpec::new(trace.with_extension("workspace"));
    let handle = sandbox.start(&spec).await.expect("sandbox");
    let builtin: Arc<dyn McpClient> = Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
    let tools = tether_core::tools::connect(Some((SERVER.to_owned(), builtin)), &[])
        .await
        .expect("tools");
    let deps = RunDeps {
        model: Arc::new(FakeAdapter::new([
            replies().remove(0),
            Completion::text("Done."),
        ])),
        tools: Arc::new(tools),
        policy: Arc::new(RulePolicy::from_toml(NO_WRITES).expect("policy")),
        sandbox: Some(SandboxRef { sandbox, handle }),
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: Arc::new(SystemClock),
        replay: None,
    };
    let config = RunConfig::new(RunId("recorded".into()), &trace);
    let mut run = Run::start(config, deps).await.expect("start");
    let (answer, _) = program(&mut run, None).await.expect("the program");
    run.finish(json!(answer)).await.expect("finish");

    // Forked at step 1 under a policy that allows the write. The write is
    // in the kept step: it is refused again, by the recording's policy,
    // and the fork is made after it.
    let out = dir.join("fork.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("Done, live.")]));
    let mut started = start_fork(&trace, &out, &live, 1, Some(POLICY), None).await;
    let (answer, _) = program(&mut started.run, None).await.expect("the program");
    assert_eq!(answer, "Done, live.");
    assert!(!started.workspace.join("hello.txt").exists());
    let after = read(&out);
    let (at, ..) = fork_marker(&after).expect("a marker");
    let call = after
        .iter()
        .position(
            |event| matches!(&event.body, EventType::ToolCall(call) if call.name == "write_file"),
        )
        .expect("the write");
    assert!((call as u64) < at, "{:?}", names(&after));

    // A program that skips that call and asks the model has left the
    // recording short of the fork point: halted, and nothing asked live.
    let out = dir.join("skipped.jsonl");
    let live = Arc::new(FakeAdapter::new([Completion::text("never said")]));
    let mut started = start_fork(&trace, &out, &live, 1, Some(POLICY), None).await;
    let first = CompletionRequest {
        model: "fake-1".into(),
        messages: vec![
            Message::text(Role::System, "Use the tools."),
            Message::text(Role::User, "Write hello.txt, then show it to me."),
        ],
        tools: vec![],
        params: json!({}),
    };
    let reply = started.run.complete(first.clone()).await.expect("recorded");
    let mut second = first;
    second.messages.push(reply.message);
    let err = started.run.complete(second).await.expect_err("halted");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason.starts_with(DIVERGED)),
        "{err}"
    );
    assert_eq!(live.requests().len(), 0);
    assert!(fork_marker(&read(&out)).is_none());
}
