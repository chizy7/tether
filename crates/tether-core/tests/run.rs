use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use tether_core::{
    AgentCall, AnswerDetail, Answerer, AskOutcome, AskRequest, Clock, Run, RunConfig, RunDeps,
    RunError, SandboxRef, Unattended,
};
use tether_mcp::{McpClient, McpError, ToolSpec};
use tether_models::fake::FakeAdapter;
use tether_models::{Completion, CompletionRequest, Message, Role};
use tether_policy::{AllowAll, KillSwitch, Policy, RulePolicy, RunCtx, Verdict};
use tether_trace::{verify, TraceReader};
use tether_types::{
    Decision, Event, EventType, Payload, RunId, RunState, ToolCall, ToolResult, Usage,
};

/// Advances a fixed amount on every read, 7 ms unless told otherwise, so
/// traces are identical from run to run.
struct StepClock {
    now: AtomicU64,
    step_ms: u64,
}

impl StepClock {
    fn new() -> Arc<Self> {
        Self::every(7)
    }

    fn every(step_ms: u64) -> Arc<Self> {
        Arc::new(Self {
            now: AtomicU64::new(1_700_000_000_000),
            step_ms,
        })
    }
}

impl Clock for StepClock {
    fn now_ms(&self) -> u64 {
        self.now.fetch_add(self.step_ms, Ordering::SeqCst)
    }
}

/// One tool, `sandbox.echo`, that returns its arguments and counts calls.
#[derive(Default)]
struct EchoTools {
    calls: AtomicU64,
}

#[async_trait]
impl McpClient for EchoTools {
    async fn list_tools(&self) -> Result<Vec<ToolSpec>, McpError> {
        Ok(vec![ToolSpec {
            name: "sandbox.echo".into(),
            server: "sandbox".into(),
            description: "Return the arguments".into(),
            input_schema: json!({"type": "object"}),
            external: false,
        }])
    }

    async fn call(&self, call: &ToolCall) -> Result<ToolResult, McpError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolResult {
            id: call.id.clone(),
            content: Payload::Inline(call.arguments.clone()),
            is_error: false,
            duration_ms: 0,
        })
    }
}

struct DenyTools;

impl Policy for DenyTools {
    fn decide(&self, _call: &ToolCall, _ctx: &RunCtx) -> Verdict {
        Decision::Deny {
            reason: "no tools in this run".into(),
        }
        .into()
    }
}

struct AskTools;

impl Policy for AskTools {
    fn decide(&self, _call: &ToolCall, _ctx: &RunCtx) -> Verdict {
        Decision::Ask {
            prompt: "run echo?".into(),
        }
        .into()
    }
}

fn trace_path(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir.join("run.jsonl")
}

fn request(text: &str) -> CompletionRequest {
    CompletionRequest {
        model: "fake-1".into(),
        messages: vec![Message::text(Role::User, text)],
        tools: vec![],
        params: json!({}),
    }
}

fn script() -> FakeAdapter {
    FakeAdapter::new([
        Completion::tool_use("call_1", "sandbox.echo", json!({"say": "hi"})).with_usage(Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        }),
        Completion::text("done"),
    ])
}

async fn start(
    path: &Path,
    tools: Arc<EchoTools>,
    policy: Arc<dyn Policy>,
) -> Result<Run, RunError> {
    start_with(path, Arc::new(script()), tools, policy, StepClock::new()).await
}

async fn start_with(
    path: &Path,
    model: Arc<FakeAdapter>,
    tools: Arc<EchoTools>,
    policy: Arc<dyn Policy>,
    clock: Arc<StepClock>,
) -> Result<Run, RunError> {
    let config = RunConfig::new(RunId("run_test".into()), path.to_path_buf());
    let deps = RunDeps {
        model,
        tools,
        policy,
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock,
        replay: None,
    };
    Run::start(config, deps).await
}

/// Gives the same outcome to every ask and remembers what it was asked.
struct Scripted {
    outcome: AskOutcome,
    asked: Mutex<Vec<AskRequest>>,
}

impl Scripted {
    fn new(outcome: AskOutcome) -> Arc<Self> {
        Arc::new(Self {
            outcome,
            asked: Mutex::default(),
        })
    }

    fn says(allow: bool) -> Arc<Self> {
        Self::new(AskOutcome::Answered {
            allow,
            answered_by: "tester".into(),
            detail: AnswerDetail::default(),
        })
    }

    fn asked(&self) -> Vec<AskRequest> {
        self.asked.lock().expect("lock").clone()
    }
}

#[async_trait]
impl Answerer for Scripted {
    async fn answer(&self, ask: &AskRequest) -> AskOutcome {
        self.asked.lock().expect("lock").push(ask.clone());
        self.outcome.clone()
    }
}

const ASK_ECHO: &str = r#"
[budget]
ask_timeout_secs = 45

[[rule]]
name = "check-echo"
match = { tool = "sandbox.echo" }
action = "ask"
"#;

/// Start a run under `policy` with `answerer`, get one completion, then call
/// the echo tool, which the policy asks about.
async fn ask_run(
    test: &str,
    policy: &str,
    answerer: Arc<Scripted>,
) -> (PathBuf, Arc<EchoTools>, Run, Result<ToolResult, RunError>) {
    let path = trace_path(test);
    let tools = Arc::new(EchoTools::default());
    let config = RunConfig::new(RunId("run_test".into()), path.clone());
    let deps = RunDeps {
        model: Arc::new(script()),
        tools: tools.clone(),
        policy: Arc::new(RulePolicy::from_toml(policy).expect("policy")),
        sandbox: None,
        answerer,
        kill: KillSwitch::new(),
        clock: StepClock::new(),
        replay: None,
    };
    let mut run = Run::start(config, deps).await.expect("start");
    run.complete(request("say hi")).await.expect("completion");
    let result = run
        .call_tool("call_1", "sandbox.echo", json!({"say": "hi"}))
        .await;
    (path, tools, run, result)
}

/// Event types from the `tool.call` on.
fn tail(path: &Path) -> Vec<String> {
    read(path).iter().skip(6).map(type_of).collect()
}

/// Model asks for a tool, the agent calls it, the model wraps up.
async fn one_tool_run(path: &Path, tools: Arc<EchoTools>, policy: Arc<dyn Policy>) -> ToolResult {
    let mut run = start(path, tools, policy).await.expect("start");
    run.complete(request("say hi"))
        .await
        .expect("first completion");
    let result = run
        .call_tool("call_1", "sandbox.echo", json!({"say": "hi"}))
        .await
        .expect("tool call");
    run.complete(request("thanks"))
        .await
        .expect("second completion");
    run.finish(json!("ok")).await.expect("finish");
    result
}

fn read(path: &Path) -> Vec<Event> {
    TraceReader::open(path)
        .expect("open")
        .collect::<Result<_, _>>()
        .expect("read")
}

fn type_of(event: &Event) -> String {
    let value = serde_json::to_value(event).expect("serialize");
    value["type"].as_str().expect("type").to_owned()
}

#[tokio::test]
async fn one_step_leaves_the_events_the_spec_promises() {
    let path = trace_path("one_step");
    let tools = Arc::new(EchoTools::default());
    let result = one_tool_run(&path, tools.clone(), Arc::new(AllowAll)).await;

    assert!(!result.is_error);
    assert_eq!(result.content, Payload::Inline(json!({"say": "hi"})));
    assert_eq!(tools.calls.load(Ordering::SeqCst), 1);

    let events = read(&path);
    let types: Vec<String> = events.iter().map(type_of).collect();
    assert_eq!(
        types,
        [
            "run.created",
            "run.state",
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
            "tool.call",
            "policy.decision",
            "tool.result",
            "budget.tick",
            "checkpoint",
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
            "run.state",
            "run.finished",
        ]
    );
    // Steps: setup is 0, each model request opens a new one.
    let steps: Vec<u64> = events.iter().map(|e| e.step).collect();
    assert_eq!(steps, [0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2]);
    // Answers point at what they answer.
    assert_eq!(events[4].parent, Some(2));
    assert_eq!(events[5].parent, Some(2));
    assert_eq!(events[7].parent, Some(6));
    assert_eq!(events[8].parent, Some(6));
    assert_eq!(events[9].parent, Some(6));

    let EventType::ModelResponse(response) = &events[4].body else {
        panic!("not a model.response")
    };
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].server, "sandbox");

    let EventType::PolicyDecision {
        subject,
        decision,
        budget,
        ..
    } = &events[7].body
    else {
        panic!("not a policy.decision")
    };
    assert_eq!((*subject, decision), (6, &Decision::Allow));
    assert_eq!(budget.tokens_used, 15);

    // The tick after the tool call counts it and the tokens spent so far.
    let EventType::BudgetTick { budget: tick, .. } = &events[9].body else {
        panic!("not a budget.tick")
    };
    assert_eq!((tick.tokens_used, tick.tool_calls_used), (15, 1));
    assert_eq!(tick.tool_calls_limit, None);

    // Chain holds and every message blob is present: 2 requests + 2 responses.
    let report = verify(&path).expect("verify");
    assert_eq!((report.events, report.blobs), (17, 4));
}

#[tokio::test]
async fn same_inputs_and_clock_give_the_same_trace_bytes() {
    let a = trace_path("deterministic_a");
    let b = trace_path("deterministic_b");
    one_tool_run(&a, Arc::new(EchoTools::default()), Arc::new(AllowAll)).await;
    one_tool_run(&b, Arc::new(EchoTools::default()), Arc::new(AllowAll)).await;
    assert_eq!(fs::read(&a).expect("read a"), fs::read(&b).expect("read b"));
}

#[tokio::test]
async fn denied_tool_call_is_recorded_and_never_dispatched() {
    let path = trace_path("deny");
    let tools = Arc::new(EchoTools::default());
    let result = one_tool_run(&path, tools.clone(), Arc::new(DenyTools)).await;

    assert!(result.is_error);
    assert_eq!(
        result.content,
        Payload::Inline(json!("denied by policy: no tools in this run"))
    );
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);

    let events = read(&path);
    assert_eq!(type_of(&events[6]), "tool.call");
    let EventType::PolicyDecision { decision, .. } = &events[7].body else {
        panic!("not a policy.decision")
    };
    assert!(matches!(decision, Decision::Deny { .. }));
    assert!(matches!(&events[8].body, EventType::ToolResult(r) if r.is_error));
    verify(&path).expect("verify");
}

#[tokio::test]
async fn unknown_tool_fails_like_a_normal_call() {
    let path = trace_path("unknown_tool");
    let tools = Arc::new(EchoTools::default());
    let mut run = start(&path, tools.clone(), Arc::new(AllowAll))
        .await
        .expect("start");
    run.complete(request("say hi")).await.expect("completion");

    let result = run
        .call_tool("call_9", "net.fetch", json!({}))
        .await
        .expect("tool call");
    assert!(result.is_error);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
    assert_eq!(run.state(), RunState::Running);
}

#[tokio::test]
async fn ask_suspends_then_halts_the_run() {
    let path = trace_path("ask");
    let tools = Arc::new(EchoTools::default());
    let mut run = start(&path, tools.clone(), Arc::new(AskTools))
        .await
        .expect("start");
    run.complete(request("say hi")).await.expect("completion");

    let err = run
        .call_tool("call_1", "sandbox.echo", json!({}))
        .await
        .expect_err("must halt");
    assert!(matches!(err, RunError::Halted { .. }));
    assert_eq!(run.state(), RunState::Halted);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
    assert!(matches!(
        run.complete(request("again")).await,
        Err(RunError::NotRunning(RunState::Halted))
    ));
    drop(run);

    let tail: Vec<String> = read(&path).iter().skip(6).map(type_of).collect();
    assert_eq!(
        tail,
        [
            "tool.call",
            "policy.decision",
            "policy.ask",
            "run.state",
            "run.state"
        ]
    );
}

#[tokio::test]
async fn model_error_halts_the_run() {
    let path = trace_path("model_error");
    let mut run = start(&path, Arc::new(EchoTools::default()), Arc::new(AllowAll))
        .await
        .expect("start");
    run.complete(request("one")).await.expect("first");
    run.complete(request("two")).await.expect("second");

    let err = run
        .complete(request("three"))
        .await
        .expect_err("script is exhausted");
    assert!(matches!(err, RunError::Model(_)));
    assert_eq!(run.state(), RunState::Halted);
}

const NO_ECHO: &str = r#"
# Comments are part of the snapshot too.
[[rule]]
name = "no-echo"
match = { tool = "sandbox.echo" }
action = "deny"
reason = "echo is off limits"
"#;

#[tokio::test]
async fn matched_rule_name_is_recorded_in_the_decision() {
    let path = trace_path("rule_name");
    let tools = Arc::new(EchoTools::default());
    let policy = RulePolicy::from_toml(NO_ECHO).expect("policy");
    let result = one_tool_run(&path, tools.clone(), Arc::new(policy)).await;

    assert!(result.is_error);
    assert_eq!(
        result.content,
        Payload::Inline(json!("denied by policy: echo is off limits"))
    );
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);

    let events = read(&path);
    let rules: Vec<Option<String>> = events
        .iter()
        .filter_map(|e| match &e.body {
            EventType::PolicyDecision { rule, .. } => Some(rule.clone()),
            _ => None,
        })
        .collect();
    // Model calls match no rule; the tool call names the rule that denied it.
    assert_eq!(rules, [None, Some("no-echo".to_owned()), None]);
}

#[tokio::test]
async fn run_created_holds_the_policy_the_run_was_held_to() {
    let path = trace_path("policy_snapshot");
    let policy = RulePolicy::from_toml(NO_ECHO).expect("policy");
    one_tool_run(&path, Arc::new(EchoTools::default()), Arc::new(policy)).await;

    let EventType::RunCreated(created) = &read(&path)[0].body else {
        panic!("not run.created")
    };
    assert_eq!(created["policy"], json!(NO_ECHO));

    // The recorded text is enough to rebuild the policy and get the same rules.
    let recorded = created["policy"].as_str().expect("policy text");
    let rebuilt = RulePolicy::from_toml(recorded).expect("rebuild");
    assert_eq!(rebuilt.config().rules[0].name, "no-echo");
}

#[tokio::test]
async fn a_policy_with_no_file_snapshots_as_null() {
    let path = trace_path("policy_snapshot_null");
    one_tool_run(&path, Arc::new(EchoTools::default()), Arc::new(AllowAll)).await;

    let EventType::RunCreated(created) = &read(&path)[0].body else {
        panic!("not run.created")
    };
    assert!(created["policy"].is_null());
}

fn budget(limits: &str) -> Arc<dyn Policy> {
    let text = format!("[budget]\n{limits}\n\n[[rule]]\nname = \"all\"\naction = \"allow\"\n");
    Arc::new(RulePolicy::from_toml(&text).expect("policy"))
}

/// The reason on the `run.state` that halted the run, and what came before it.
fn halt_of(path: &Path) -> (String, String) {
    let events = read(path);
    let last = events.last().expect("events");
    let EventType::RunStateChanged {
        state: RunState::Halted,
        reason,
        ..
    } = &last.body
    else {
        panic!("trace does not end in a halt: {last:?}")
    };
    (reason.clone(), type_of(&events[events.len() - 2]))
}

#[tokio::test]
async fn tool_call_budget_allows_exactly_its_limit() {
    let path = trace_path("budget_tool_calls");
    let tools = Arc::new(EchoTools::default());
    let mut run = start(&path, tools.clone(), budget("max_tool_calls = 2"))
        .await
        .expect("start");
    run.complete(request("go")).await.expect("completion");
    for id in ["call_1", "call_2"] {
        run.call_tool(id, "sandbox.echo", json!({}))
            .await
            .expect("within budget");
    }

    let err = run
        .call_tool("call_3", "sandbox.echo", json!({}))
        .await
        .expect_err("third call is over budget");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason == "budget exceeded: max_tool_calls (2 of 2)"),
        "{err}"
    );
    assert_eq!(run.state(), RunState::Halted);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 2);
    drop(run);

    // The refused call left no events: the halt follows the last tick.
    let (reason, before) = halt_of(&path);
    assert_eq!(reason, "budget exceeded: max_tool_calls (2 of 2)");
    assert_eq!(before, "budget.tick");
    verify(&path).expect("verify");
}

#[tokio::test]
async fn token_budget_stops_the_next_model_call() {
    let path = trace_path("budget_tokens");
    let model = Arc::new(script());
    // The first scripted completion uses 15 tokens.
    let mut run = start_with(
        &path,
        model.clone(),
        Arc::new(EchoTools::default()),
        budget("max_tokens = 15"),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one"))
        .await
        .expect("first completion");

    let err = run.complete(request("two")).await.expect_err("over budget");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason.contains("max_tokens (15 of 15)")),
        "{err}"
    );
    // The model was not asked again, and the step did not advance.
    assert_eq!(model.remaining(), 1);
    assert_eq!(run.step(), 1);

    // A spent token budget stops tool calls too, but the run is already halted.
    assert!(matches!(
        run.call_tool("call_1", "sandbox.echo", json!({})).await,
        Err(RunError::NotRunning(RunState::Halted))
    ));
}

#[tokio::test]
async fn dollar_budget_names_max_usd() {
    let path = trace_path("budget_usd");
    let model = Arc::new(
        FakeAdapter::new([
            Completion::text("a"),
            Completion::text("b"),
            Completion::text("c"),
        ])
        .priced(0.5),
    );
    let mut run = start_with(
        &path,
        model.clone(),
        Arc::new(EchoTools::default()),
        budget("max_usd = 1.0"),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one")).await.expect("first");
    run.complete(request("two")).await.expect("second");

    let err = run
        .complete(request("three"))
        .await
        .expect_err("over budget");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason.contains("max_usd (1 of 1)")),
        "{err}"
    );
    assert_eq!(model.remaining(), 1);
}

#[tokio::test]
async fn wall_clock_budget_is_checked_at_the_next_call() {
    let path = trace_path("budget_wall");
    // Every clock read moves time on by a second.
    let mut run = start_with(
        &path,
        Arc::new(script()),
        Arc::new(EchoTools::default()),
        budget("max_wall_secs = 10"),
        StepClock::every(1000),
    )
    .await
    .expect("start");
    run.complete(request("one"))
        .await
        .expect("first completion");

    let err = run
        .call_tool("call_1", "sandbox.echo", json!({}))
        .await
        .expect_err("out of time");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason.contains("max_wall_secs")),
        "{err}"
    );
    drop(run);
    assert!(halt_of(&path)
        .0
        .starts_with("budget exceeded: max_wall_secs ("));
}

#[tokio::test]
async fn ticks_and_decisions_carry_the_limits() {
    let path = trace_path("budget_limits_recorded");
    let policy =
        budget("max_tokens = 1000\nmax_usd = 5.0\nmax_wall_secs = 600\nmax_tool_calls = 10");
    one_tool_run(&path, Arc::new(EchoTools::default()), policy).await;

    let events = read(&path);
    let ticks: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.body {
            EventType::BudgetTick { budget, .. } => Some(*budget),
            _ => None,
        })
        .collect();
    // One per model call and one per tool call.
    assert_eq!(ticks.len(), 3);
    let last = ticks[2];
    assert_eq!((last.tokens_used, last.tokens_limit), (15, Some(1000)));
    assert_eq!((last.tool_calls_used, last.tool_calls_limit), (1, Some(10)));
    assert_eq!(
        (last.usd_limit, last.wall_secs_limit),
        (Some(5.0), Some(600))
    );

    let EventType::PolicyDecision { budget, .. } = &events[7].body else {
        panic!("not a policy.decision")
    };
    assert_eq!(budget.tool_calls_limit, Some(10));
}

#[tokio::test]
async fn an_ask_answered_yes_runs_the_call() {
    let answerer = Scripted::says(true);
    let (path, tools, run, result) = ask_run("ask_yes", ASK_ECHO, answerer.clone()).await;

    let result = result.expect("tool call");
    assert!(!result.is_error);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
    assert_eq!(run.state(), RunState::Running);

    // The answerer got the question, the rule and the timeout from the file.
    let asked = answerer.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].subject, 6);
    assert_eq!(asked[0].rule.as_deref(), Some("check-echo"));
    assert_eq!(asked[0].timeout_secs, 45);
    assert_eq!(asked[0].prompt, r#"Allow sandbox.echo {"say":"hi"}?"#);
    drop(run);

    assert_eq!(
        tail(&path),
        [
            "tool.call",
            "policy.decision",
            "policy.ask",
            "run.state",
            "policy.answer",
            "run.state",
            "tool.result",
            "budget.tick",
        ]
    );
    let events = read(&path);
    assert!(matches!(
        &events[9].body,
        EventType::RunStateChanged {
            state: RunState::Suspended,
            ..
        }
    ));
    let EventType::PolicyAnswer {
        subject,
        answered_by,
        allow,
        ..
    } = &events[10].body
    else {
        panic!("not a policy.answer")
    };
    assert_eq!(
        (*subject, answered_by.as_str(), *allow),
        (6, "tester", true)
    );
    assert!(matches!(
        &events[11].body,
        EventType::RunStateChanged {
            state: RunState::Running,
            ..
        }
    ));
    verify(&path).expect("verify");
}

#[tokio::test]
async fn a_note_and_a_signature_on_an_answer_are_recorded_and_a_no_tells_the_agent_the_note() {
    let signed = Scripted::new(AskOutcome::Answered {
        allow: false,
        answered_by: "link:phone".into(),
        detail: AnswerDetail {
            device: Some("phone".into()),
            signature: Some("3045".into()),
            signature_alg: Some("ecdsa_p256_sha256".into()),
            note: Some("not on a Friday".into()),
        },
    });
    let (path, _tools, _run, result) = ask_run("ask_note", ASK_ECHO, signed).await;
    let result = result.expect("tool call");
    assert!(result.is_error);
    assert_eq!(
        result.content,
        Payload::Inline(json!("denied by link:phone: not on a Friday"))
    );
    let answer = read(&path)
        .into_iter()
        .find(|event| type_of(event) == "policy.answer")
        .expect("a policy.answer");
    let data = serde_json::to_value(&answer).expect("json")["data"].take();
    assert_eq!(data["answered_by"], "link:phone");
    assert_eq!(data["device"], "phone");
    assert_eq!(data["signature"], "3045");
    assert_eq!(data["signature_alg"], "ecdsa_p256_sha256");
    assert_eq!(data["note"], "not on a Friday");
    verify(&path).expect("verify");

    // An answer with nothing more writes nothing more: the event is the
    // one every earlier version wrote.
    let (path, _tools, _run, _result) = ask_run("ask_plain", ASK_ECHO, Scripted::says(true)).await;
    let answer = read(&path)
        .into_iter()
        .find(|event| type_of(event) == "policy.answer")
        .expect("a policy.answer");
    let data = serde_json::to_value(&answer).expect("json")["data"].take();
    assert_eq!(
        data,
        json!({"subject": data["subject"], "answered_by": "tester", "allow": true})
    );
}

#[tokio::test]
async fn an_ask_answered_no_fails_the_call_and_the_run_goes_on() {
    let (path, tools, mut run, result) = ask_run("ask_no", ASK_ECHO, Scripted::says(false)).await;

    let result = result.expect("tool call");
    assert!(result.is_error);
    assert_eq!(result.content, Payload::Inline(json!("denied by tester")));
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);

    // The agent sees a failed call and carries on.
    assert_eq!(run.state(), RunState::Running);
    run.complete(request("never mind"))
        .await
        .expect("next completion");
    drop(run);
    assert!(matches!(
        &read(&path)[10].body,
        EventType::PolicyAnswer { allow: false, .. }
    ));
}

#[tokio::test]
async fn an_unanswered_ask_halts_the_run() {
    let unanswered = Scripted::new(AskOutcome::Unanswered { waited_secs: 45 });
    let (path, tools, run, result) = ask_run("ask_timeout", ASK_ECHO, unanswered).await;

    let err = result.expect_err("must halt");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason == "ask unanswered after 45 s"),
        "{err}"
    );
    assert_eq!(run.state(), RunState::Halted);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
    drop(run);

    // Suspended, then halted, with no answer recorded.
    assert_eq!(
        tail(&path),
        [
            "tool.call",
            "policy.decision",
            "policy.ask",
            "run.state",
            "run.state"
        ]
    );
    assert_eq!(halt_of(&path).0, "ask unanswered after 45 s");
}

#[tokio::test]
async fn on_timeout_deny_turns_an_unanswered_ask_into_a_denial() {
    let policy = format!("{ASK_ECHO}on_timeout = \"deny\"\n");
    let unanswered = Scripted::new(AskOutcome::Unanswered { waited_secs: 45 });
    let (path, tools, run, result) = ask_run("ask_timeout_deny", &policy, unanswered).await;

    let result = result.expect("the run goes on");
    assert!(result.is_error);
    assert_eq!(result.content, Payload::Inline(json!("denied by timeout")));
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
    assert_eq!(run.state(), RunState::Running);
    drop(run);

    let EventType::PolicyAnswer {
        answered_by, allow, ..
    } = &read(&path)[10].body
    else {
        panic!("not a policy.answer")
    };
    assert_eq!((answered_by.as_str(), *allow), ("timeout", false));
}

#[tokio::test]
async fn default_ask_timeout_is_600_seconds() {
    let policy = "[[rule]]\nmatch = { tool = \"sandbox.echo\" }\naction = \"ask\"\n";
    let answerer = Scripted::says(true);
    let (_, _, _run, result) = ask_run("ask_default_timeout", policy, answerer.clone()).await;
    result.expect("tool call");
    assert_eq!(answerer.asked()[0].timeout_secs, 600);
}

/// A run with the echo tool, allow-all policy and the given kill switch and
/// answerer, one completion in.
async fn kill_run(
    test: &str,
    policy: Arc<dyn Policy>,
    answerer: Arc<dyn Answerer>,
    kill: KillSwitch,
) -> (PathBuf, Arc<EchoTools>, Run) {
    let path = trace_path(test);
    let tools = Arc::new(EchoTools::default());
    let config = RunConfig::new(RunId("run_test".into()), path.clone());
    let deps = RunDeps {
        model: Arc::new(script()),
        tools: tools.clone(),
        policy,
        sandbox: None,
        answerer,
        kill,
        clock: StepClock::new(),
        replay: None,
    };
    let mut run = Run::start(config, deps).await.expect("start");
    run.complete(request("say hi")).await.expect("completion");
    (path, tools, run)
}

#[tokio::test]
async fn tripped_kill_switch_halts_before_the_next_call() {
    let kill = KillSwitch::new();
    let (path, tools, mut run) = kill_run(
        "kill_trip",
        Arc::new(AllowAll),
        Arc::new(Unattended),
        kill.clone(),
    )
    .await;
    run.call_tool("call_1", "sandbox.echo", json!({}))
        .await
        .expect("before the kill");

    kill.trip("SIGINT");
    let err = run
        .call_tool("call_2", "sandbox.echo", json!({}))
        .await
        .expect_err("killed");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason == "kill switch: SIGINT"),
        "{err}"
    );
    assert_eq!(run.state(), RunState::Halted);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        run.complete(request("again")).await,
        Err(RunError::NotRunning(RunState::Halted))
    ));
    drop(run);

    // The refused call left nothing behind and the trace is whole.
    let (reason, before) = halt_of(&path);
    assert_eq!(
        (reason.as_str(), before.as_str()),
        ("kill switch: SIGINT", "budget.tick")
    );
    verify(&path).expect("verify");
}

#[tokio::test]
async fn halt_file_beside_the_trace_halts_the_run() {
    let (path, _, mut run) = kill_run(
        "kill_file",
        Arc::new(AllowAll),
        Arc::new(Unattended),
        KillSwitch::new(),
    )
    .await;
    let halt_file = path.with_extension("halt");
    fs::write(&halt_file, "").expect("write halt file");

    let err = run.complete(request("next")).await.expect_err("killed");
    let expected = format!("kill switch: halt file {}", halt_file.display());
    assert!(
        matches!(&err, RunError::Halted { reason } if *reason == expected),
        "{err}"
    );
    // The step did not advance: the model was never asked.
    assert_eq!(run.step(), 1);
    drop(run);
    assert_eq!(halt_of(&path).0, expected);
    verify(&path).expect("verify");
}

/// A tool that trips the kill switch while it runs.
struct TripsWhileRunning {
    kill: KillSwitch,
}

#[async_trait]
impl McpClient for TripsWhileRunning {
    async fn list_tools(&self) -> Result<Vec<ToolSpec>, McpError> {
        EchoTools::default().list_tools().await
    }

    async fn call(&self, call: &ToolCall) -> Result<ToolResult, McpError> {
        self.kill.trip("SIGINT");
        EchoTools::default().call(call).await
    }
}

#[tokio::test]
async fn a_call_in_flight_when_the_switch_trips_is_finished_and_recorded() {
    let path = trace_path("kill_in_flight");
    let kill = KillSwitch::new();
    let config = RunConfig::new(RunId("run_test".into()), path.clone());
    let deps = RunDeps {
        model: Arc::new(script()),
        tools: Arc::new(TripsWhileRunning { kill: kill.clone() }),
        policy: Arc::new(AllowAll),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill,
        clock: StepClock::new(),
        replay: None,
    };
    let mut run = Run::start(config, deps).await.expect("start");
    run.complete(request("say hi")).await.expect("completion");

    // The call that was running comes back whole.
    let result = run
        .call_tool("call_1", "sandbox.echo", json!({"say": "hi"}))
        .await
        .expect("in-flight call completes");
    assert!(!result.is_error);

    let err = run.complete(request("next")).await.expect_err("killed");
    assert!(matches!(err, RunError::Halted { .. }), "{err}");
    drop(run);

    let types: Vec<String> = read(&path).iter().skip(6).map(type_of).collect();
    assert_eq!(
        types,
        [
            "tool.call",
            "policy.decision",
            "tool.result",
            "budget.tick",
            // The step was complete, so it is checkpointed before the halt.
            "checkpoint",
            "run.state",
        ]
    );
    verify(&path).expect("verify");
}

/// Never answers, like a prompt nobody is typing at.
struct Silent;

#[async_trait]
impl Answerer for Silent {
    async fn answer(&self, _ask: &AskRequest) -> AskOutcome {
        std::future::pending().await
    }
}

#[tokio::test]
async fn kill_switch_stops_a_run_waiting_on_an_ask() {
    let kill = KillSwitch::new();
    let policy = Arc::new(RulePolicy::from_toml(ASK_ECHO).expect("policy"));
    let (path, tools, mut run) =
        kill_run("kill_during_ask", policy, Arc::new(Silent), kill.clone()).await;

    let tripper = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        kill.trip("SIGINT");
    });
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run.call_tool("call_1", "sandbox.echo", json!({})),
    )
    .await
    .expect("the ask must not wait forever")
    .expect_err("killed");
    tripper.await.expect("tripper");

    assert!(
        matches!(&err, RunError::Halted { reason } if reason == "kill switch: SIGINT"),
        "{err}"
    );
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
    drop(run);
    // Suspended, then halted, with no answer.
    assert_eq!(
        tail(&path),
        [
            "tool.call",
            "policy.decision",
            "policy.ask",
            "run.state",
            "run.state"
        ]
    );
    verify(&path).expect("verify");
}

#[tokio::test]
async fn a_priced_call_records_its_price_and_stop_reason() {
    let path = trace_path("price_and_stop_reason");
    let mut reply = Completion::text("done").with_usage(Usage {
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 1000,
        cache_write_tokens: 30,
    });
    reply.stop_reason = Some("end_turn".into());
    let mut run = start_with(
        &path,
        Arc::new(FakeAdapter::new([reply]).priced(0.25)),
        Arc::new(EchoTools::default()),
        Arc::new(AllowAll),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("go")).await.expect("completion");
    run.call_tool("call_1", "sandbox.echo", json!({}))
        .await
        .expect("tool call");
    drop(run);

    let events = read(&path);
    let EventType::ModelResponse(response) = &events[4].body else {
        panic!("not a model.response")
    };
    assert_eq!(response.stop_reason.as_deref(), Some("end_turn"));

    // The tick after the model call says what that call cost. Cached tokens
    // count toward the token budget.
    let EventType::BudgetTick { budget, price } = &events[5].body else {
        panic!("not a budget.tick")
    };
    let price = price.as_ref().expect("price");
    assert_eq!((price.usd, price.table.as_str()), (0.25, "fake"));
    assert_eq!((budget.usd_used, budget.tokens_used), (0.25, 1150));

    // A tool call costs nothing and its tick has no price.
    let EventType::BudgetTick { budget, price } = &events[9].body else {
        panic!("not a budget.tick")
    };
    assert_eq!((price.as_ref(), budget.usd_used), (None, 0.25));
}

/// A sandbox that only snapshots: `snap-1`, `snap-2`, and so on, or the
/// given error every time.
struct Snapshots {
    taken: AtomicU64,
    fail: Option<fn() -> tether_sandbox::SandboxError>,
}

impl Snapshots {
    fn working() -> Arc<Self> {
        Arc::new(Self {
            taken: AtomicU64::new(0),
            fail: None,
        })
    }

    fn failing(fail: fn() -> tether_sandbox::SandboxError) -> Arc<Self> {
        Arc::new(Self {
            taken: AtomicU64::new(0),
            fail: Some(fail),
        })
    }
}

#[async_trait]
impl tether_sandbox::Sandbox for Snapshots {
    fn backend(&self) -> &'static str {
        "test"
    }

    async fn start(
        &self,
        _spec: &tether_sandbox::SandboxSpec,
    ) -> tether_sandbox::Result<tether_sandbox::Handle> {
        Ok(tether_sandbox::Handle("h".into()))
    }

    async fn exec(
        &self,
        _h: &tether_sandbox::Handle,
        _cmd: tether_sandbox::Exec,
    ) -> tether_sandbox::Result<tether_sandbox::ExecResult> {
        Err(tether_sandbox::SandboxError::Unsupported("exec"))
    }

    async fn read(
        &self,
        _h: &tether_sandbox::Handle,
        _path: &Path,
    ) -> tether_sandbox::Result<Vec<u8>> {
        Err(tether_sandbox::SandboxError::Unsupported("read"))
    }

    async fn write(
        &self,
        _h: &tether_sandbox::Handle,
        _path: &Path,
        _data: Vec<u8>,
    ) -> tether_sandbox::Result<()> {
        Err(tether_sandbox::SandboxError::Unsupported("write"))
    }

    async fn snapshot(
        &self,
        _h: &tether_sandbox::Handle,
    ) -> tether_sandbox::Result<tether_sandbox::SnapshotId> {
        let taken = self.taken.fetch_add(1, Ordering::SeqCst) + 1;
        match self.fail {
            Some(fail) => Err(fail()),
            None => Ok(tether_sandbox::SnapshotId(format!("snap-{taken}"))),
        }
    }

    async fn stop(&self, _h: tether_sandbox::Handle) -> tether_sandbox::Result<()> {
        Ok(())
    }
}

/// Run four model calls with a checkpoint every `every` steps and return
/// the trace's events.
async fn four_steps(test: &str, every: u64, sandbox: Option<Arc<Snapshots>>) -> Vec<Event> {
    let path = trace_path(test);
    let replies = ["a", "b", "c", "d"].map(Completion::text);
    let deps = RunDeps {
        model: Arc::new(FakeAdapter::new(replies)),
        tools: Arc::new(EchoTools::default()),
        policy: Arc::new(AllowAll),
        sandbox: sandbox.map(|sandbox| SandboxRef {
            sandbox,
            handle: tether_sandbox::Handle("h".into()),
        }),
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
        replay: None,
    };
    let config = RunConfig {
        checkpoint_every: every,
        ..RunConfig::new(RunId("run_test".into()), &path)
    };
    let mut run = Run::start(config, deps).await.expect("start");
    for turn in 0..4 {
        run.complete(request(&format!("turn {turn}")))
            .await
            .expect("completion");
    }
    run.finish(json!("ok")).await.expect("finish");
    verify(&path).expect("verify");
    read(&path)
}

/// Each checkpoint as (step in the event, step on the envelope, snapshot).
fn checkpoints(events: &[Event]) -> Vec<(u64, u64, Option<String>)> {
    events
        .iter()
        .filter_map(|event| match &event.body {
            EventType::Checkpoint { step, snapshot } => Some((*step, event.step, snapshot.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn each_completed_step_is_checkpointed_with_a_sandbox_snapshot() {
    let sandbox = Snapshots::working();
    let events = four_steps("checkpoint_each", 1, Some(sandbox.clone())).await;

    // Steps 1 to 3 are checkpointed as the next one begins. The last step
    // has no next one: a finished run needs no checkpoint.
    assert_eq!(
        checkpoints(&events),
        [
            (1, 1, Some("snap-1".into())),
            (2, 2, Some("snap-2".into())),
            (3, 3, Some("snap-3".into())),
        ]
    );
    assert_eq!(sandbox.taken.load(Ordering::SeqCst), 3);

    // A checkpoint closes its step: the next event opens the next one.
    for (at, event) in events.iter().enumerate() {
        if matches!(event.body, EventType::Checkpoint { .. }) {
            assert_eq!(type_of(&events[at - 1]), "budget.tick");
            assert_eq!(type_of(&events[at + 1]), "model.request");
            assert_eq!(events[at + 1].step, event.step + 1);
        }
    }

    let EventType::RunCreated(created) = &events[0].body else {
        panic!("not run.created")
    };
    assert_eq!(created["sandbox"], json!({"backend": "test"}));
}

#[tokio::test]
async fn a_backend_that_cannot_snapshot_leaves_the_field_null() {
    let unsupported = Snapshots::failing(|| tether_sandbox::SandboxError::Unsupported("snapshot"));
    let events = four_steps("checkpoint_unsupported", 1, Some(unsupported)).await;
    assert_eq!(
        checkpoints(&events),
        [(1, 1, None), (2, 2, None), (3, 3, None)]
    );

    // A snapshot that fails for another reason does not stop the run either.
    let broken =
        Snapshots::failing(|| tether_sandbox::SandboxError::Other("docker is down".into()));
    let events = four_steps("checkpoint_broken", 1, Some(broken)).await;
    assert_eq!(checkpoints(&events).len(), 3);
    assert!(checkpoints(&events)
        .iter()
        .all(|(_, _, snapshot)| snapshot.is_none()));

    // No sandbox at all: checkpoints still, and run.created says so.
    let events = four_steps("checkpoint_no_sandbox", 1, None).await;
    assert_eq!(checkpoints(&events).len(), 3);
    let EventType::RunCreated(created) = &events[0].body else {
        panic!("not run.created")
    };
    assert!(created["sandbox"].is_null());
}

#[tokio::test]
async fn checkpoints_come_every_n_steps_and_zero_turns_them_off() {
    let sandbox = Snapshots::working();
    let events = four_steps("checkpoint_every_2", 2, Some(sandbox.clone())).await;
    assert_eq!(checkpoints(&events), [(2, 2, Some("snap-1".into()))]);
    // No snapshot is taken for a step that is not checkpointed.
    assert_eq!(sandbox.taken.load(Ordering::SeqCst), 1);

    let events = four_steps("checkpoint_every_3", 3, None).await;
    assert_eq!(checkpoints(&events), [(3, 3, None)]);

    let sandbox = Snapshots::working();
    let events = four_steps("checkpoint_off", 0, Some(sandbox.clone())).await;
    assert_eq!(checkpoints(&events), []);
    assert_eq!(sandbox.taken.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_run_halted_between_steps_keeps_the_step_it_finished() {
    let path = trace_path("checkpoint_before_halt");
    let mut run = start(
        &path,
        Arc::new(EchoTools::default()),
        budget("max_tokens = 15"),
    )
    .await
    .expect("start");
    // The first completion spends the whole token budget.
    run.complete(request("one"))
        .await
        .expect("first completion");
    run.complete(request("two")).await.expect_err("over budget");
    drop(run);

    // Step 1 was done, so it is checkpointed, and then the run halts.
    let (reason, before) = halt_of(&path);
    assert!(
        reason.starts_with("budget exceeded: max_tokens"),
        "{reason}"
    );
    assert_eq!(before, "checkpoint");
    assert_eq!(checkpoints(&read(&path)), [(1, 1, None)]);
}

const AGENT_TOOLS: &str = r#"
[[rule]]
name = "reads"
match = { tool = "agent.Read" }
action = "allow"

[[rule]]
name = "no-shell"
match = { server = "agent" }
action = "deny"
reason = "no shell here"
"#;

#[tokio::test]
async fn a_tool_the_agent_runs_itself_is_decided_first_and_its_result_recorded_after() {
    let path = trace_path("agent_tools");
    let tools = Arc::new(EchoTools::default());
    let policy = Arc::new(RulePolicy::from_toml(AGENT_TOOLS).expect("policy"));
    let mut run = start(&path, tools.clone(), policy).await.expect("start");
    run.complete(request("read it")).await.expect("complete");

    // Allowed: nothing is run here, and there is no result yet.
    let allowed = run
        .agent_tool_call("toolu_1", "Read", json!({"file_path": "notes.txt"}))
        .await
        .expect("ask");
    assert_eq!(allowed, AgentCall::Allowed);
    // Denied: the agent is told why, and the failure is the recorded result.
    let denied = run
        .agent_tool_call("toolu_2", "Bash", json!({"command": "rm -rf ."}))
        .await
        .expect("ask");
    let AgentCall::Denied(refusal) = denied else {
        panic!("expected a denial, got {denied:?}");
    };
    assert!(refusal.is_error);
    assert_eq!(
        refusal.content,
        Payload::Inline(json!("denied by policy: no shell here"))
    );

    // The agent goes on to its next request while its tool is still running.
    run.complete(request("and then")).await.expect("complete");
    assert_eq!(run.step(), 2);
    let reported = run
        .agent_tool_result("toolu_1", json!("hello\n"), false)
        .await
        .expect("report");
    assert!(!reported.is_error);
    assert!(reported.duration_ms > 0);
    assert_eq!(tools.calls.load(Ordering::SeqCst), 0);

    // A result nobody is waiting for is refused and records nothing.
    for id in ["toolu_1", "toolu_2", "toolu_9"] {
        let err = run.agent_tool_result(id, json!("again"), false).await;
        assert!(matches!(err, Err(RunError::NoSuchCall(_))), "{id}: {err:?}");
    }
    run.finish(json!("ok")).await.expect("finish");

    verify(&path).expect("verify");
    let events = read(&path);
    let EventType::RunCreated(created) = &events[0].body else {
        panic!("expected run.created");
    };
    assert!(created.get("model_only").is_none());

    let call = |id: &str| {
        let found = events.iter().find(|event| match &event.body {
            EventType::ToolCall(call) => call.id == id,
            _ => false,
        });
        found.expect("tool.call")
    };
    let read_call = call("toolu_1");
    let EventType::ToolCall(recorded) = &read_call.body else {
        unreachable!()
    };
    assert_eq!(recorded.server, "agent");
    assert_eq!(recorded.name, "Read");
    assert!(recorded.external);
    assert_eq!(read_call.step, 1);

    // What answers the call that ran: its decision at once, and its result
    // and tick after the next step had begun, still in the call's own step.
    let answers: Vec<&Event> = events
        .iter()
        .filter(|event| event.parent == Some(read_call.seq))
        .collect();
    let kinds: Vec<String> = answers.iter().map(|event| type_of(event)).collect();
    assert_eq!(kinds, ["policy.decision", "tool.result", "budget.tick"]);
    assert!(matches!(
        &answers[0].body,
        EventType::PolicyDecision { rule: Some(rule), decision: Decision::Allow, .. } if rule == "reads"
    ));
    assert_eq!(answers[0].seq, read_call.seq + 1);
    let second_request = events
        .iter()
        .filter(|event| matches!(event.body, EventType::ModelRequest(_)))
        .nth(1)
        .expect("second request");
    assert!(answers[1].seq > second_request.seq);
    assert_eq!(answers[1].step, 1);
    assert_eq!(answers[2].step, 1);
    assert!(matches!(
        &answers[1].body,
        EventType::ToolResult(result) if result.content == Payload::Inline(json!("hello\n"))
    ));
    // Only the call that ran counts against the tool budget.
    assert!(matches!(
        &answers[2].body,
        EventType::BudgetTick { budget, .. } if budget.tool_calls_used == 1
    ));

    // The denied call has all four of its events together.
    let bash_call = call("toolu_2");
    let after: Vec<String> = events[bash_call.seq as usize..bash_call.seq as usize + 4]
        .iter()
        .map(type_of)
        .collect();
    assert_eq!(
        after,
        ["tool.call", "policy.decision", "tool.result", "budget.tick"]
    );
    assert!(matches!(
        &events[bash_call.seq as usize + 1].body,
        EventType::PolicyDecision { rule: Some(rule), decision: Decision::Deny { .. }, .. } if rule == "no-shell"
    ));
}

#[tokio::test]
async fn a_model_only_run_says_so_in_run_created() {
    let path = trace_path("model_only");
    let config = RunConfig {
        model_only: true,
        ..RunConfig::new(RunId("run_test".into()), path.clone())
    };
    let deps = RunDeps {
        model: Arc::new(script()),
        tools: Arc::new(EchoTools::default()),
        policy: Arc::new(AllowAll),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
        replay: None,
    };
    let run = Run::start(config, deps).await.expect("start");
    run.finish(json!(null)).await.expect("finish");
    let EventType::RunCreated(created) = &read(&path)[0].body else {
        panic!("expected run.created");
    };
    assert_eq!(created["model_only"], true);
}

/// Says yes, and notes what was in the trace when it was told to expect
/// the ask.
struct Early {
    path: PathBuf,
    /// The subject it was told to expect, and whether the trace already
    /// held a `policy.ask` at that moment.
    expected: std::sync::Mutex<Vec<(u64, bool)>>,
}

#[async_trait]
impl Answerer for Early {
    fn expect(&self, ask: &AskRequest) {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let recorded = text.contains(r#""type":"policy.ask""#);
        self.expected
            .lock()
            .expect("lock")
            .push((ask.subject, recorded));
    }

    async fn answer(&self, ask: &AskRequest) -> AskOutcome {
        let expected = self.expected.lock().expect("lock").clone();
        assert_eq!(expected.len(), 1, "expect comes first, once");
        assert_eq!(expected[0].0, ask.subject);
        AskOutcome::Answered {
            allow: true,
            answered_by: "tester".into(),
            detail: AnswerDetail::default(),
        }
    }
}

#[tokio::test]
async fn the_answerer_is_told_of_an_ask_before_the_ask_is_in_the_trace() {
    // Whoever answers from outside reads the trace to learn of an ask. If
    // the answerer heard of it only afterwards, an answer could arrive
    // with nobody yet there to take it.
    let path = trace_path("expect_before_ask");
    let answerer = Arc::new(Early {
        path: path.clone(),
        expected: std::sync::Mutex::default(),
    });
    let config = RunConfig::new(RunId("run_test".into()), path.clone());
    let deps = RunDeps {
        model: Arc::new(script()),
        tools: Arc::new(EchoTools::default()),
        policy: Arc::new(RulePolicy::from_toml(ASK_ECHO).expect("policy")),
        sandbox: None,
        answerer: answerer.clone(),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
        replay: None,
    };
    let mut run = Run::start(config, deps).await.expect("start");
    run.complete(request("say hi")).await.expect("completion");
    run.call_tool("call_1", "sandbox.echo", json!({"say": "hi"}))
        .await
        .expect("allowed");

    let expected = answerer.expected.lock().expect("lock").clone();
    assert_eq!(expected.len(), 1);
    assert!(!expected[0].1, "the ask was already in the trace");
    let text = std::fs::read_to_string(&path).expect("trace");
    assert!(text.contains(r#""type":"policy.ask""#), "and it is now");
}

#[tokio::test]
async fn a_released_run_has_let_go_of_its_trace() {
    // A resume opens the trace for writing straight after the halted run
    // is put down. A trace has one writer, so it must be free by then,
    // every time and not only usually.
    for round in 0..25 {
        let path = trace_path(&format!("release_{round}"));
        let mut run = start(&path, Arc::new(EchoTools::default()), Arc::new(AllowAll))
            .await
            .expect("start");
        run.complete(request("say hi")).await.expect("completion");
        run.halt_as_recorded("stopped", false).await.expect("halt");
        run.release().await;
        tether_trace::TraceWriter::open_append(&path).expect("the trace is free");
        verify(&path).expect("and whole");
    }
}

// ---------- budget amends ----------

fn amend_of(field: &str, to: f64) -> tether_core::Amend {
    tether_core::Amend::new(field, to, "operator".into(), AnswerDetail::default()).expect("amend")
}

/// Post an amend and apply it between two calls, as whoever holds the run
/// does when no call is in flight.
async fn amend_now(run: &mut Run, amend: tether_core::Amend) -> tether_core::Amended {
    let told = run.amends().post(amend);
    run.apply_posted().await.expect("apply");
    told.await.expect("the outcome")
}

/// The events of the last amend in the trace: its `tool.call` and everything
/// that answers it.
fn amend_events(path: &Path) -> Vec<Event> {
    let events = read(path);
    let call = events
        .iter()
        .rev()
        .find(|e| matches!(&e.body, EventType::ToolCall(call) if call.server == "tether"))
        .expect("an amend in the trace")
        .seq;
    events
        .into_iter()
        .filter(|e| e.seq == call || e.parent == Some(call))
        .collect()
}

fn three_priced_calls() -> Arc<FakeAdapter> {
    let texts = ["a", "b", "c"].map(Completion::text);
    Arc::new(FakeAdapter::new(texts).priced(0.5))
}

#[tokio::test]
async fn a_raised_dollar_limit_lets_the_run_past_the_old_one() {
    let path = trace_path("amend_raise_usd");
    let model = three_priced_calls();
    let mut run = start_with(
        &path,
        model.clone(),
        Arc::new(EchoTools::default()),
        budget("max_usd = 1.0"),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one")).await.expect("first");
    run.complete(request("two")).await.expect("second");

    // A dollar spent of a dollar: the next call would halt the run.
    let amend = tether_core::Amend::new(
        "max_usd",
        5.0,
        "link:phone-1".into(),
        AnswerDetail {
            device: Some("phone-1".into()),
            signature: Some("3045ab".into()),
            signature_alg: Some("ecdsa_p256_sha256".into()),
            note: Some("one more pass".into()),
        },
    )
    .expect("amend");
    let amended = amend_now(&mut run, amend).await;
    assert!(amended.allowed, "{amended:?}");
    assert_eq!(amended.rule.as_deref(), Some("all"));

    run.complete(request("three"))
        .await
        .expect("past the old limit");
    assert_eq!(model.remaining(), 0);
    run.finish(json!("ok")).await.expect("finish");

    let events = amend_events(&path);
    assert_eq!(
        events.iter().map(type_of).collect::<Vec<_>>(),
        [
            "tool.call",
            "policy.decision",
            "budget.amend",
            "tool.result",
            "budget.tick"
        ]
    );
    assert_eq!(events[0].seq, amended.seq);
    let EventType::ToolCall(call) = &events[0].body else {
        panic!("{:?}", events[0])
    };
    assert_eq!(
        (call.server.as_str(), call.name.as_str()),
        ("tether", "budget.amend")
    );
    assert_eq!(call.arguments, json!({"field": "max_usd", "to": 5.0}));
    assert!(!call.external);
    let line = serde_json::to_value(&events[2]).expect("json");
    assert_eq!(
        line["data"],
        json!({
            "field": "max_usd", "from": 1.0, "to": 5.0, "by": "link:phone-1",
            "device": "phone-1", "signature": "3045ab",
            "signature_alg": "ecdsa_p256_sha256", "note": "one more pass",
        })
    );
    // The tick shows the new limit at once, and no tool call was counted.
    let EventType::BudgetTick { budget, .. } = &events[4].body else {
        panic!("{:?}", events[4])
    };
    assert_eq!(budget.usd_limit, Some(5.0));
    assert_eq!(budget.tool_calls_used, 0);
    // It belongs to the step it landed in and starts none.
    assert!(events.iter().all(|e| e.step == 2));
    verify(&path).expect("verify");
}

#[tokio::test]
async fn a_limit_lowered_below_what_is_used_halts_the_run_at_its_next_call() {
    let path = trace_path("amend_lower_tool_calls");
    let tools = Arc::new(EchoTools::default());
    let mut run = start(&path, tools.clone(), budget("max_tool_calls = 10"))
        .await
        .expect("start");
    run.complete(request("go")).await.expect("completion");
    for id in ["call_1", "call_2", "call_3"] {
        run.call_tool(id, "sandbox.echo", json!({}))
            .await
            .expect("within budget");
    }

    let amended = amend_now(&mut run, amend_of("max_tool_calls", 2.0)).await;
    assert!(amended.allowed);
    let err = run
        .call_tool("call_4", "sandbox.echo", json!({}))
        .await
        .expect_err("over the new limit");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason == "budget exceeded: max_tool_calls (3 of 2)"),
        "{err}"
    );
    assert_eq!(tools.calls.load(Ordering::SeqCst), 3);
    drop(run);
    let (reason, before) = halt_of(&path);
    assert!(reason.contains("max_tool_calls"), "{reason}");
    assert_eq!(before, "budget.tick");
    let line = serde_json::to_value(&amend_events(&path)[2]).expect("json");
    assert_eq!(
        line["data"],
        json!({"field": "max_tool_calls", "from": 10, "to": 2, "by": "operator"})
    );
}

const NO_AMENDS: &str = r#"
[budget]
max_usd = 1.0

[[rule]]
name = "no-amends"
match = { tool = "tether.budget.amend" }
action = "deny"
reason = "this run keeps its budget"

[[rule]]
name = "all"
action = "allow"
"#;

#[tokio::test]
async fn a_denied_amend_is_recorded_with_who_asked_and_changes_nothing() {
    let path = trace_path("amend_denied");
    let model = three_priced_calls();
    let policy = Arc::new(RulePolicy::from_toml(NO_AMENDS).expect("policy"));
    let mut run = start_with(
        &path,
        model.clone(),
        Arc::new(EchoTools::default()),
        policy,
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one")).await.expect("first");
    run.complete(request("two")).await.expect("second");

    let mut amend = amend_of("max_usd", 40.0);
    amend.by = "link:phone-1".into();
    let amended = amend_now(&mut run, amend).await;
    assert!(!amended.allowed);
    assert_eq!(amended.rule.as_deref(), Some("no-amends"));
    assert_eq!(amended.reason, "this run keeps its budget");

    // The run halts where it would have.
    let err = run.complete(request("three")).await.expect_err("halted");
    assert!(
        matches!(&err, RunError::Halted { reason } if reason.contains("max_usd (1 of 1)")),
        "{err}"
    );
    assert_eq!(model.remaining(), 1);
    drop(run);

    let events = amend_events(&path);
    assert_eq!(
        events.iter().map(type_of).collect::<Vec<_>>(),
        ["tool.call", "policy.decision", "tool.result", "budget.tick"]
    );
    let EventType::PolicyDecision { decision, rule, .. } = &events[1].body else {
        panic!("{:?}", events[1])
    };
    assert!(matches!(decision, Decision::Deny { .. }));
    assert_eq!(rule.as_deref(), Some("no-amends"));
    let EventType::ToolResult(result) = &events[2].body else {
        panic!("{:?}", events[2])
    };
    assert!(result.is_error);
    assert_eq!(
        result.content,
        Payload::Inline(json!(
            "denied by rule no-amends: amend of max_usd to 40.0 by link:phone-1"
        ))
    );
    let EventType::BudgetTick { budget, .. } = &events[3].body else {
        panic!("{:?}", events[3])
    };
    assert_eq!(budget.usd_limit, Some(1.0));
}

#[tokio::test]
async fn a_rule_that_asks_about_an_amend_refuses_it_and_the_run_is_not_suspended() {
    let path = trace_path("amend_ask_unsupported");
    let policy = r#"
[[rule]]
name = "check-amends"
match = { server = "tether" }
action = "ask"

[[rule]]
name = "all"
action = "allow"
"#;
    let policy = Arc::new(RulePolicy::from_toml(policy).expect("policy"));
    let answerer = Scripted::says(true);
    let (_, _, mut run) = kill_run(
        "amend_ask_unsupported",
        policy,
        answerer.clone(),
        KillSwitch::new(),
    )
    .await;

    let amended = amend_now(&mut run, amend_of("max_tokens", 5000.0)).await;
    assert!(!amended.allowed);
    assert!(
        amended.reason.starts_with("ask_unsupported: "),
        "{}",
        amended.reason
    );
    assert!(
        amended.reason.contains("check-amends"),
        "{}",
        amended.reason
    );
    // Nobody was asked, and the agent carries on.
    assert!(answerer.asked().is_empty());
    assert_eq!(run.state(), RunState::Running);
    run.call_tool("call_1", "sandbox.echo", json!({}))
        .await
        .expect("the run goes on");
    drop(run);

    let events = read(&path);
    let asked = |name: &str| events.iter().filter(|e| type_of(e) == name).count();
    assert_eq!(asked("policy.ask"), 0);
    assert_eq!(asked("budget.amend"), 0);
    let denied = events.iter().find_map(|e| match &e.body {
        EventType::ToolResult(ToolResult {
            content: Payload::Inline(text),
            is_error: true,
            ..
        }) => text.as_str().map(str::to_owned),
        _ => None,
    });
    assert_eq!(
        denied.as_deref(),
        Some("denied by rule check-amends (ask_unsupported): amend of max_tokens to 5000 by operator")
    );
}

#[tokio::test]
async fn with_no_rule_an_amend_is_allowed_where_the_agents_call_would_ask() {
    let path = trace_path("amend_no_rule");
    let policy = Arc::new(RulePolicy::from_toml("").expect("policy"));
    let mut run = start(&path, Arc::new(EchoTools::default()), policy)
        .await
        .expect("start");
    let amended = amend_now(&mut run, amend_of("max_wall_secs", 900.0)).await;
    assert!(amended.allowed);
    assert_eq!(amended.rule, None);
    drop(run);
    let line = serde_json::to_value(&amend_events(&path)[2]).expect("json");
    assert_eq!(
        line["data"],
        json!({"field": "max_wall_secs", "from": null, "to": 900, "by": "operator"})
    );
}

/// Says yes, a little later.
struct Slow;

#[async_trait]
impl Answerer for Slow {
    async fn answer(&self, _ask: &AskRequest) -> AskOutcome {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        AskOutcome::Answered {
            allow: true,
            answered_by: "tester".into(),
            detail: AnswerDetail::default(),
        }
    }
}

#[tokio::test]
async fn an_amend_lands_while_the_run_waits_on_an_ask() {
    let policy = Arc::new(RulePolicy::from_toml(ASK_ECHO).expect("policy"));
    let (path, _, mut run) = kill_run(
        "amend_during_ask",
        policy,
        Arc::new(Slow),
        KillSwitch::new(),
    )
    .await;
    let amends = run.amends();

    let poster = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        amends.post(amend_of("max_tool_calls", 7.0)).await
    });
    run.call_tool("call_1", "sandbox.echo", json!({}))
        .await
        .expect("answered yes");
    let amended = poster.await.expect("poster").expect("the outcome");
    assert!(amended.allowed);
    drop(run);

    // Inside the wait: after the run was suspended, before the answer.
    assert_eq!(
        tail(&path),
        [
            "tool.call",
            "policy.decision",
            "policy.ask",
            "run.state",
            "tool.call",
            "policy.decision",
            "budget.amend",
            "tool.result",
            "budget.tick",
            "policy.answer",
            "run.state",
            "tool.result",
            "budget.tick"
        ]
    );
    // Each result answers its own call.
    let events = read(&path);
    let results: Vec<_> = events
        .iter()
        .filter(|e| type_of(e) == "tool.result")
        .map(|e| e.parent.expect("a parent"))
        .collect();
    assert_eq!(results, [amended.seq, 6]);
    verify(&path).expect("verify");
}

#[tokio::test]
async fn an_amend_for_a_run_that_is_over_is_not_applied_and_whoever_waits_is_told() {
    let path = trace_path("amend_after_halt");
    let mut run = start(
        &path,
        Arc::new(EchoTools::default()),
        budget("max_tool_calls = 1"),
    )
    .await
    .expect("start");
    run.complete(request("go")).await.expect("completion");
    run.call_tool("call_1", "sandbox.echo", json!({}))
        .await
        .expect("within budget");
    // Posted and left: the next call applies it at its boundary, before
    // the budget is looked at, so the call is not refused.
    let waiting = run.amends().post(amend_of("max_tool_calls", 5.0));
    run.call_tool("call_2", "sandbox.echo", json!({}))
        .await
        .expect("the amend came first");
    assert!(waiting.await.expect("the outcome").allowed);

    let amended = amend_now(&mut run, amend_of("max_tool_calls", 1.0)).await;
    assert!(amended.allowed);
    run.call_tool("call_3", "sandbox.echo", json!({}))
        .await
        .expect_err("halted");
    let late = run.amends().post(amend_of("max_tool_calls", 50.0));
    run.apply_posted().await.expect("nothing to do");
    assert!(late.await.is_err(), "an amend was applied to a halted run");
    let before = read(&path).len();
    drop(run);
    assert_eq!(read(&path).len(), before);
}

#[test]
fn an_amend_names_a_real_limit_and_a_value_it_can_have() {
    let amend = |field: &str, to: f64| {
        tether_core::Amend::new(field, to, "operator".into(), AnswerDetail::default())
    };
    assert_eq!(
        amend("max_usd", 40.0).expect("dollars").to.to_string(),
        "40.0"
    );
    assert_eq!(
        amend("max_tokens", 9000.0).expect("a count").to.to_string(),
        "9000"
    );
    let unknown = amend("max_cats", 3.0).expect_err("no such budget");
    assert!(unknown.contains("max_tool_calls"), "{unknown}");
    assert!(amend("max_tool_calls", 1.5).is_err());
    assert!(amend("max_usd", -1.0).is_err());
}

/// Carry the run at `path` on, under `policy` if one is given, make one
/// model call and let go of it. Returns the limits its budget then has, as
/// that call's tick records them.
async fn limits_after_resume(path: &Path, policy: Option<&str>) -> (Option<u64>, Option<u64>) {
    use tether_core::resume::{open, Prepared, ResumeWith};
    let opened = open(path).expect("open");
    let prepared = Prepared::new(&opened.recording, policy.map(str::to_owned)).expect("prepare");
    assert_eq!(prepared.policy_changed(), policy.is_some());
    let with = ResumeWith {
        model: Arc::new(FakeAdapter::new([Completion::text("carrying on")])),
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
    };
    let mut resumed = prepared.start(path, with).await.expect("resume");
    resumed
        .run
        .complete(request("carry on"))
        .await
        .expect("completion");
    resumed.run.release().await;
    let events = read(path);
    let tick = events.iter().rev().find_map(|event| match &event.body {
        EventType::BudgetTick { budget, .. } => Some(*budget),
        _ => None,
    });
    let tick = tick.expect("a tick");
    (tick.tool_calls_limit, tick.tokens_limit)
}

#[tokio::test]
async fn a_resume_reads_amends_back_from_the_trace_and_a_changed_policy_replaces_them() {
    let path = trace_path("amend_resume");
    let policy = |limits: &str| {
        format!("[budget]\n{limits}\n\n[[rule]]\nname = \"all\"\naction = \"allow\"\n")
    };
    let texts = ["a", "b"].map(Completion::text);
    let mut run = start_with(
        &path,
        Arc::new(FakeAdapter::new(texts)),
        Arc::new(EchoTools::default()),
        Arc::new(RulePolicy::from_toml(&policy("max_tool_calls = 1")).expect("policy")),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one")).await.expect("first");
    // Two amends of one limit, the later of which holds, and one of another.
    for (field, to) in [
        ("max_tool_calls", 3.0),
        ("max_tool_calls", 5.0),
        ("max_tokens", 9000.0),
    ] {
        assert!(amend_now(&mut run, amend_of(field, to)).await.allowed);
    }
    run.complete(request("two")).await.expect("second");
    // The run is left as a crash leaves it: nothing in memory survives.
    run.release().await;

    // Under the policy it had, the amends still hold: they are in the trace.
    assert_eq!(
        limits_after_resume(&path, None).await,
        (Some(5), Some(9000))
    );
    // A policy given on the resume brings its own limits, all of them: the
    // amended limit is the file's, and the one the file leaves out is gone.
    let given = policy("max_tool_calls = 2");
    assert_eq!(
        limits_after_resume(&path, Some(&given)).await,
        (Some(2), None)
    );
    // And they stay gone on the resume after that, under the same policy.
    assert_eq!(limits_after_resume(&path, None).await, (Some(2), None));
    verify(&path).expect("verify");
}

// ---------- steering notes ----------

fn note_of(text: &str) -> tether_core::Note {
    tether_core::Note::new(text.into(), "operator".into(), AnswerDetail::default()).expect("note")
}

/// Post a note and have it recorded between two calls, as whoever holds
/// the run does when no call is in flight.
async fn post_now(run: &mut Run, note: tether_core::Note) -> tether_core::Posted {
    let told = run.steers().post(note);
    run.apply_posted().await.expect("apply");
    told.await.expect("the outcome")
}

/// Each posting in the trace: its `tool.call` and everything that answers it.
fn postings(path: &Path) -> Vec<Vec<Event>> {
    let events = read(path);
    events
        .iter()
        .filter(|e| matches!(&e.body, EventType::ToolCall(call) if call.server == "tether" && call.name == "steer"))
        .map(|call| {
            events
                .iter()
                .filter(|e| e.seq == call.seq || e.parent == Some(call.seq))
                .cloned()
                .collect()
        })
        .collect()
}

fn readings(path: &Path) -> Vec<Vec<String>> {
    read(path)
        .into_iter()
        .filter_map(|e| match e.body {
            EventType::SteerRead { ids } => Some(ids),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn two_notes_are_handed_over_in_one_reading_and_only_once() {
    let path = trace_path("steer_two_notes");
    let mut run = start_with(
        &path,
        three_priced_calls(),
        Arc::new(EchoTools::default()),
        budget("max_tool_calls = 1"),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one")).await.expect("first");
    // An agent may ask on every turn. With nothing posted it gets nothing.
    assert!(run.take_steers().await.expect("take").is_empty());

    let first = post_now(&mut run, note_of("skip the migration")).await;
    let mut signed = note_of("use the staging key");
    signed.by = "link:phone-1".into();
    signed.detail = AnswerDetail {
        device: Some("phone-1".into()),
        signature: Some("3045ab".into()),
        signature_alg: Some("ecdsa_p256_sha256".into()),
        note: None,
    };
    let second = post_now(&mut run, signed).await;
    assert!(first.allowed && second.allowed);
    assert!(first.reason.is_empty());
    // Ids come from the run's clock and a count, and are the calls' ids.
    assert!(
        first.id.starts_with("steer-") && first.id.ends_with("-1"),
        "{}",
        first.id
    );
    assert!(second.id.ends_with("-2"), "{}", second.id);

    let taken = run.take_steers().await.expect("take");
    assert_eq!(
        taken
            .iter()
            .map(|n| (n.id.as_str(), n.text.as_str(), n.by.as_str()))
            .collect::<Vec<_>>(),
        [
            (first.id.as_str(), "skip the migration", "operator"),
            (second.id.as_str(), "use the staging key", "link:phone-1"),
        ]
    );
    // Handed over once.
    assert!(run.take_steers().await.expect("take").is_empty());
    run.complete(request("two")).await.expect("second");
    run.finish(json!("done")).await.expect("finish");

    let posted = postings(&path);
    assert_eq!(posted.len(), 2);
    for group in &posted {
        assert_eq!(
            group.iter().map(type_of).collect::<Vec<_>>(),
            ["tool.call", "policy.decision", "steer.note", "tool.result"]
        );
        // On the step the run was on, and opening none.
        assert!(group.iter().all(|e| e.step == 1));
    }
    let EventType::ToolCall(call) = &posted[1][0].body else {
        panic!("{:?}", posted[1][0])
    };
    assert_eq!(call.id, second.id);
    assert_eq!(call.arguments, json!({"text": "use the staging key"}));
    assert!(!call.external);
    assert_eq!(posted[1][0].seq, second.seq);
    assert_eq!(
        posted[1][2].body,
        EventType::SteerNote {
            id: second.id.clone(),
            text: "use the staging key".into(),
            by: "link:phone-1".into(),
            device: Some("phone-1".into()),
            signature: Some("3045ab".into()),
            signature_alg: Some("ecdsa_p256_sha256".into()),
        }
    );
    let EventType::ToolResult(result) = &posted[1][3].body else {
        panic!("{:?}", posted[1][3])
    };
    assert!(!result.is_error);
    assert_eq!(
        result.content,
        Payload::Inline(json!(format!("note {} posted by link:phone-1", second.id)))
    );

    // One reading, of both, and none for the takes that found nothing.
    assert_eq!(readings(&path), [vec![first.id, second.id]]);
    // A note is no tool call of the agent's: none was counted.
    let events = read(&path);
    let used = events.iter().rev().find_map(|e| match &e.body {
        EventType::BudgetTick { budget, .. } => Some(budget.tool_calls_used),
        _ => None,
    });
    assert_eq!(used, Some(0));
    verify(&path).expect("verify");
}

const NO_NOTES: &str = r#"
[[rule]]
name = "no-notes"
match = { tool = "tether.steer" }
action = "deny"
reason = "this run takes no notes"

[[rule]]
name = "all"
action = "allow"
"#;

#[tokio::test]
async fn a_denied_note_is_recorded_with_its_text_and_the_agent_gets_nothing() {
    let path = trace_path("steer_denied");
    let mut run = start_with(
        &path,
        three_priced_calls(),
        Arc::new(EchoTools::default()),
        Arc::new(RulePolicy::from_toml(NO_NOTES).expect("policy")),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one")).await.expect("first");
    let mut note = note_of("drop the table");
    note.by = "link:phone-1".into();
    let posted = post_now(&mut run, note).await;
    assert!(!posted.allowed);
    assert_eq!(posted.rule.as_deref(), Some("no-notes"));
    assert_eq!(posted.reason, "this run takes no notes");
    assert!(run.take_steers().await.expect("take").is_empty());
    run.finish(json!("done")).await.expect("finish");

    let posted = postings(&path);
    assert_eq!(
        posted[0].iter().map(type_of).collect::<Vec<_>>(),
        ["tool.call", "policy.decision", "tool.result"]
    );
    // What was refused is still in the trace, on the call.
    let EventType::ToolCall(call) = &posted[0][0].body else {
        panic!("{:?}", posted[0][0])
    };
    assert_eq!(call.arguments, json!({"text": "drop the table"}));
    let EventType::PolicyDecision { decision, rule, .. } = &posted[0][1].body else {
        panic!("{:?}", posted[0][1])
    };
    assert!(matches!(decision, Decision::Deny { .. }));
    assert_eq!(rule.as_deref(), Some("no-notes"));
    let EventType::ToolResult(result) = &posted[0][2].body else {
        panic!("{:?}", posted[0][2])
    };
    assert!(result.is_error);
    assert_eq!(
        result.content,
        Payload::Inline(json!("denied by rule no-notes: note by link:phone-1"))
    );
    assert!(readings(&path).is_empty());
}

#[tokio::test]
async fn a_rule_that_asks_about_a_note_refuses_it() {
    let path = trace_path("steer_ask_unsupported");
    let policy = r#"
[[rule]]
name = "ask-notes"
match = { server = "tether" }
action = "ask"
"#;
    let mut run = start_with(
        &path,
        three_priced_calls(),
        Arc::new(EchoTools::default()),
        Arc::new(RulePolicy::from_toml(policy).expect("policy")),
        StepClock::new(),
    )
    .await
    .expect("start");
    let posted = post_now(&mut run, note_of("anything")).await;
    assert!(!posted.allowed);
    assert!(
        posted.reason.starts_with("ask_unsupported: "),
        "{}",
        posted.reason
    );
    assert_eq!(run.state(), RunState::Running);
    drop(run);
    let posted = postings(&path);
    assert_eq!(
        posted[0].iter().map(type_of).collect::<Vec<_>>(),
        ["tool.call", "policy.decision", "tool.result"]
    );
    let EventType::ToolResult(result) = &posted[0][2].body else {
        panic!("{:?}", posted[0][2])
    };
    assert_eq!(
        result.content,
        Payload::Inline(json!(
            "denied by rule ask-notes (ask_unsupported): note by operator"
        ))
    );
}

#[test]
fn a_note_says_something_and_is_at_most_4096_bytes() {
    let new =
        |text: String| tether_core::Note::new(text, "operator".into(), AnswerDetail::default());
    assert!(new(String::new()).is_err());
    assert!(new("  \n".into()).is_err());
    assert!(new("a".repeat(4096)).is_ok());
    let long = new("a".repeat(4097)).expect_err("too long");
    assert!(long.contains("4096") && long.contains("4097"), "{long}");
    // Bytes, not characters.
    assert!(new("é".repeat(2049)).is_err());
}

#[tokio::test]
async fn a_note_posted_and_left_is_recorded_by_the_reading_that_follows() {
    let path = trace_path("steer_posted_and_left");
    let mut run = start(&path, Arc::new(EchoTools::default()), Arc::new(AllowAll))
        .await
        .expect("start");
    run.complete(request("one")).await.expect("first");
    // Nobody applies it: the agent's own next call is the boundary.
    let told = run.steers().post(note_of("look at the logs first"));
    let taken = run.take_steers().await.expect("take");
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].text, "look at the logs first");
    assert_eq!(told.await.expect("the outcome").id, taken[0].id);

    run.finish(json!("done")).await.expect("finish");
    let events = read(&path);
    let kinds: Vec<_> = events.iter().map(type_of).collect();
    let note = kinds.iter().position(|k| k == "steer.note").expect("note");
    let reading = kinds.iter().position(|k| k == "steer.read").expect("read");
    assert!(note < reading);
}

async fn resumed(path: &Path) -> Run {
    use tether_core::resume::{open, Prepared, ResumeWith};
    let opened = open(path).expect("open");
    let prepared = Prepared::new(&opened.recording, None).expect("prepare");
    let with = ResumeWith {
        model: Arc::new(FakeAdapter::new([Completion::text("carrying on")])),
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
    };
    prepared.start(path, with).await.expect("resume").run
}

#[tokio::test]
async fn a_resume_reads_the_notes_nobody_read_back_from_the_trace() {
    let path = trace_path("steer_resume");
    let texts = ["a", "b"].map(Completion::text);
    let mut run = start_with(
        &path,
        Arc::new(FakeAdapter::new(texts)),
        Arc::new(EchoTools::default()),
        Arc::new(
            RulePolicy::from_toml("[[rule]]\nname = \"all\"\naction = \"allow\"\n")
                .expect("policy"),
        ),
        StepClock::new(),
    )
    .await
    .expect("start");
    run.complete(request("one")).await.expect("first");
    let read_before = post_now(&mut run, note_of("already read")).await;
    assert_eq!(run.take_steers().await.expect("take").len(), 1);
    run.complete(request("two")).await.expect("second");
    // Posted after the last checkpoint, so in the stretch a resume goes
    // back over, and never read.
    let unread = post_now(&mut run, note_of("still waiting")).await;
    // The run is left as a crash leaves it: nothing in memory survives.
    run.release().await;

    let mut run = resumed(&path).await;
    let taken = run.take_steers().await.expect("take");
    assert_eq!(
        taken
            .iter()
            .map(|n| (n.id.as_str(), n.text.as_str()))
            .collect::<Vec<_>>(),
        [(unread.id.as_str(), "still waiting")]
    );
    // A note posted now gets an id none before it has.
    let third = post_now(&mut run, note_of("a third")).await;
    assert!(third.id.ends_with("-3"), "{}", third.id);
    assert_ne!(third.id, read_before.id);
    run.release().await;

    // And on the resume after that, only the one nobody has read.
    let mut run = resumed(&path).await;
    let taken = run.take_steers().await.expect("take");
    assert_eq!(
        taken.iter().map(|n| n.id.clone()).collect::<Vec<_>>(),
        [third.id]
    );
    assert!(run.take_steers().await.expect("take").is_empty());
    run.release().await;
    verify(&path).expect("verify");
}

#[tokio::test]
async fn a_steerable_run_says_so_in_run_created_and_no_other_does() {
    let created = |path: &Path| match &read(path)[0].body {
        EventType::RunCreated(data) => data.clone(),
        other => panic!("{other:?}"),
    };
    let path = trace_path("steerable_created");
    let deps = || RunDeps {
        model: Arc::new(script()),
        tools: Arc::new(EchoTools::default()),
        policy: Arc::new(AllowAll),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
        replay: None,
    };
    let config = RunConfig {
        steerable: true,
        ..RunConfig::new(RunId("run_test".into()), path.clone())
    };
    drop(Run::start(config, deps()).await.expect("start"));
    assert_eq!(created(&path)["steerable"], json!(true));

    let plain = trace_path("steerable_not_created");
    let config = RunConfig::new(RunId("run_test".into()), plain.clone());
    drop(Run::start(config, deps()).await.expect("start"));
    assert!(created(&plain).get("steerable").is_none());
}

// ---------- forks ----------

fn allow_all_with(limits: &str) -> String {
    format!("[budget]\n{limits}\n\n[[rule]]\nname = \"all\"\naction = \"allow\"\n")
}

/// Fork the run at `parent` after `step`, under `policy` if one is given,
/// and let go of the fork at once. Returns the fork's trace.
async fn fork_of(
    parent: &Path,
    child: &str,
    step: u64,
    policy: Option<&str>,
) -> Result<PathBuf, String> {
    use tether_core::fork::{child_trace, Prepared};
    use tether_core::resume::ResumeWith;
    let recording = tether_core::Recording::load(parent).expect("load");
    let prepared =
        Prepared::new(&recording, step, policy.map(str::to_owned)).map_err(|e| e.to_string())?;
    assert_eq!(prepared.policy_changed(), policy.is_some());
    assert_eq!(prepared.parent().step, step);
    let run = RunId(child.to_owned());
    let trace = child_trace(parent, &run);
    let with = ResumeWith {
        model: Arc::new(FakeAdapter::new([])),
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
    };
    let forked = prepared
        .start(&trace, run, with)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(forked.step, step);
    forked.run.release().await;
    Ok(trace)
}

#[tokio::test]
async fn a_fork_starts_with_its_parents_spend_and_amends_and_a_policy_of_its_own_replaces_them() {
    let dir = trace_path("fork_budget");
    let parent = dir.with_file_name("run_p.jsonl");
    let spent = Usage {
        input_tokens: 10,
        output_tokens: 5,
        ..Usage::default()
    };
    let replies = [
        Completion::text("a").with_usage(spent),
        Completion::text("b").with_usage(spent),
        Completion::text("c"),
    ];
    let config = RunConfig::new(RunId("run_p".into()), &parent);
    let deps = RunDeps {
        model: Arc::new(FakeAdapter::new(replies)),
        tools: Arc::new(EchoTools::default()),
        policy: Arc::new(
            RulePolicy::from_toml(&allow_all_with("max_tool_calls = 1")).expect("policy"),
        ),
        sandbox: None,
        answerer: Arc::new(Unattended),
        kill: KillSwitch::new(),
        clock: StepClock::new(),
        replay: None,
    };
    let mut run = Run::start(config, deps).await.expect("start");
    run.complete(request("one")).await.expect("first");
    // Amended in step 1: two amends of one limit, and one of another.
    for (field, to) in [
        ("max_tool_calls", 3.0),
        ("max_tool_calls", 5.0),
        ("max_tokens", 9000.0),
    ] {
        assert!(amend_now(&mut run, amend_of(field, to)).await.allowed);
    }
    run.complete(request("two")).await.expect("second");
    run.complete(request("three")).await.expect("third");
    run.release().await;
    let before = fs::read(&parent).expect("read parent");

    // What a fork opens with: `run.created` naming the parent, the marker,
    // the tick with what the parent had used, and a checkpoint.
    let opening = |trace: &Path| {
        let events = read(trace);
        let types: Vec<String> = events.iter().take(4).map(type_of).collect();
        assert_eq!(
            types,
            ["run.created", "run.state", "budget.tick", "checkpoint"]
        );
        assert!(matches!(
            &events[1].body,
            EventType::RunStateChanged { state: RunState::Running, reason, .. } if reason == "forked"
        ));
        let parent = tether_trace::fork::parent_of(&events[0]).expect("a parent");
        let EventType::BudgetTick { budget, price } = &events[2].body else {
            panic!("not a tick: {:?}", events[2]);
        };
        assert!(price.is_none());
        assert_eq!(events[2].parent, Some(0));
        assert!(events.iter().all(|event| event.step == parent.step));
        (parent, *budget)
    };

    // Under the parent's policy the amends made by then hold, and the fork
    // has used what the parent had by the end of the step it keeps.
    let after_1 = fork_of(&parent, "run_c1", 1, None).await.expect("fork");
    let (named, budget) = opening(&after_1);
    assert_eq!((named.run_id.as_str(), named.step), ("run_p", 1));
    let kept = &read(&parent)[named.seq as usize];
    assert_eq!(kept.hash, named.hash);
    assert!(matches!(kept.body, EventType::Checkpoint { step: 1, .. }));
    assert_eq!(
        (budget.tool_calls_limit, budget.tokens_limit),
        (Some(5), Some(9000))
    );
    assert_eq!(budget.tokens_used, 15);
    verify(&after_1).expect("the fork verifies");

    let after_2 = fork_of(&parent, "run_c2", 2, None).await.expect("fork");
    let (named, budget) = opening(&after_2);
    assert_eq!(named.step, 2);
    assert_eq!(budget.tokens_used, 30);
    assert_eq!(budget.tokens_limit, Some(9000));

    // A policy of the fork's own brings its own limits, all four: the
    // amended one is the file's, and the one the file leaves out is gone.
    let given = allow_all_with("max_tool_calls = 2");
    let own = fork_of(&parent, "run_c3", 2, Some(&given))
        .await
        .expect("fork");
    let (_, budget) = opening(&own);
    assert_eq!(
        (budget.tool_calls_limit, budget.tokens_limit),
        (Some(2), None)
    );
    assert_eq!(
        budget.tokens_used, 30,
        "what was used is the parent's still"
    );

    // The step the parent is still in is not forked at, nor one it has not.
    let under_way = fork_of(&parent, "run_c4", 3, None)
        .await
        .expect_err("still in step 3");
    assert!(under_way.contains("step 3 is not over"), "{under_way}");
    let none = fork_of(&parent, "run_c5", 4, None)
        .await
        .expect_err("no step 4");
    assert!(none.contains("steps are 1 to 3"), "{none}");
    assert!(!parent.with_file_name("run_c4.jsonl").exists());

    // A fork's id is new, and its trace is never written over.
    let taken = fork_of(&parent, "run_c1", 1, None)
        .await
        .expect_err("run_c1 is there");
    assert!(taken.contains("never written over"), "{taken}");

    // The parent was only read.
    assert_eq!(fs::read(&parent).expect("read parent"), before);

    // A trace that is not named for its run has no name to be found by.
    let renamed = parent.with_file_name("elsewhere.jsonl");
    fs::copy(&parent, &renamed).expect("copy");
    let unnamed = fork_of(&renamed, "run_c6", 1, None)
        .await
        .expect_err("not named for its run");
    assert!(unnamed.contains("name the trace run_p.jsonl"), "{unnamed}");
}
