//! The daemon driven over a real Unix socket, as an SDK would drive it.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tetherd::proto::amend_budget_result::Outcome;
use tetherd::proto::tether_client::TetherClient;
use tetherd::proto::{
    AmendBudgetRequest, AskAnswer, CreateRunRequest, EventsRequest, FinishRequest, ForkRequest,
    ListRunsRequest, ModelRequest, ResumeRequest, Run, RunRef, RunState, RunSummary, SteerRequest,
    ToolCall, ToolCallRequest, ToolResult,
};

use tokio::task::JoinHandle;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::{Code, Request, Status};

const SCRIPT: &str = r#"{
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "notes.txt", "content": "from the sdk\n"}}],
    [{"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "text", "text": "Done."}]
  ]
}"#;

const POLICY: &str = r#"
[[rule]]
name = "writes"
match = { tool = "sandbox.write_file" }
action = "allow"

[[rule]]
name = "no-rm"
match = { tool = "sandbox.exec", argv0 = "rm" }
action = "ask"
"#;

/// The secrets of the run a test is driving. Its client sends them with
/// every call, as an SDK does for the run it made.
#[derive(Clone, Default)]
struct Keys(Arc<Mutex<Option<(String, String)>>>);

impl Keys {
    /// From here on, send the tokens of `run`.
    fn hold(&self, run: &Run) {
        let keys = (run.token.clone(), run.answer_token.clone());
        *self.0.lock().expect("lock") = Some(keys);
    }
}

impl tonic::service::Interceptor for Keys {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        if let Some((token, answer_token)) = &*self.0.lock().expect("lock") {
            let headers = request.metadata_mut();
            headers.insert(tetherd::RUN_TOKEN, token.parse().expect("header"));
            headers.insert(tetherd::ANSWER_TOKEN, answer_token.parse().expect("header"));
        }
        Ok(request)
    }
}

type Client = TetherClient<InterceptedService<Channel, Keys>>;

/// A daemon serving in this process, and where its files are.
struct Served {
    dir: tempfile::TempDir,
    socket: PathBuf,
    daemon: JoinHandle<anyhow::Result<()>>,
    keys: Keys,
}

impl Served {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

async fn wait_for(socket: &Path, keys: &Keys) -> Client {
    for _ in 0..200 {
        if let Ok(channel) = tetherd::channel(socket).await {
            return TetherClient::with_interceptor(channel, keys.clone());
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no daemon on {}", socket.display());
}

async fn serve(idle: Duration) -> (Served, Client) {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    std::fs::write(dir.path().join("script.json"), SCRIPT).expect("write script");
    std::fs::write(dir.path().join("tether.toml"), POLICY).expect("write policy");
    let daemon = tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, idle).await }
    });
    let keys = Keys::default();
    let client = wait_for(&socket, &keys).await;
    (
        Served {
            dir,
            socket,
            daemon,
            keys,
        },
        client,
    )
}

fn create(served: &Served) -> CreateRunRequest {
    CreateRunRequest {
        policy_path: served.path("tether.toml").to_string_lossy().into_owned(),
        provider: "fake".into(),
        script_path: served.path("script.json").to_string_lossy().into_owned(),
        dir: served.path("runs").to_string_lossy().into_owned(),
        ..CreateRunRequest::default()
    }
}

fn ask(run: &Run, messages: Value) -> ModelRequest {
    ModelRequest {
        run_id: run.run_id.clone(),
        model: "fake-1".into(),
        messages_json: messages.to_string(),
        tools: run.tools.iter().map(|tool| tool.name.clone()).collect(),
        params_json: String::new(),
    }
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": text}]})
}

fn call(run: &Run, call: &ToolCall) -> ToolCallRequest {
    ToolCallRequest {
        run_id: run.run_id.clone(),
        call: Some(call.clone()),
    }
}

/// The types of the events in a trace file.
/// A request for a run's whole trace.
fn whole(run_id: &str) -> EventsRequest {
    EventsRequest {
        run_id: run_id.to_owned(),
        from_seq: 0,
    }
}

fn types(trace: &str) -> Vec<String> {
    std::fs::read_to_string(trace)
        .expect("read trace")
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).expect("event")["type"]
                .as_str()
                .expect("type")
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn an_agent_runs_end_to_end_over_the_socket_and_the_daemon_then_exits() {
    let (served, mut client) = serve(Duration::from_millis(400)).await;

    // The socket is this user's alone.
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&served.socket)
        .expect("stat")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    let names: Vec<&str> = run.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["exec", "read_file", "write_file", "list_dir"]);
    assert!(run.tools[0].input_schema_json.contains("argv"));

    // Tail the trace from another task while the agent works.
    let mut tail = client.clone();
    let run_ref = RunRef {
        run_id: run.run_id.clone(),
    };
    let events = tokio::spawn(async move {
        let mut stream = tail
            .events(whole(&run_ref.run_id))
            .await
            .expect("events")
            .into_inner();
        let mut seen = Vec::new();
        while let Some(event) = stream.message().await.expect("event") {
            seen.push(event);
        }
        seen
    });

    // The agent's loop, in the client: ask, run the tool, ask again.
    let mut history = vec![user("Tidy up.")];
    let first = client
        .complete(ask(&run, json!(history)))
        .await
        .expect("complete")
        .into_inner();
    assert_eq!(first.tool_calls.len(), 1);
    assert_eq!(first.tool_calls[0].name, "write_file");
    history.push(serde_json::from_str(&first.message_json).expect("message"));

    let written = client
        .call_tool(call(&run, &first.tool_calls[0]))
        .await
        .expect("call")
        .into_inner();
    assert_eq!((written.id.as_str(), written.is_error), ("call_1", false));
    assert_eq!(written.content_json, r#"{"bytes":13}"#);
    let workspace = served
        .path("runs")
        .join(format!("{}.workspace", run.run_id));
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).expect("notes"),
        "from the sdk\n"
    );

    // The second turn asks for `rm`, which the policy asks a human about.
    history.push(json!({"role": "tool", "content": [
        {"type": "tool_result", "id": "call_1", "content": {"bytes": 13}}
    ]}));
    let second = client
        .complete(ask(&run, json!(history)))
        .await
        .expect("complete")
        .into_inner();
    let rm = second.tool_calls[0].clone();
    let mut asker = client.clone();
    let request = call(&run, &rm);
    let pending = tokio::spawn(async move { asker.call_tool(request).await });

    // The call waits. Find the ask in the trace, then answer it.
    let mut subject = None;
    for _ in 0..200 {
        let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
        subject = text.lines().find_map(|line| {
            let event: Value = serde_json::from_str(line).ok()?;
            (event["type"] == "policy.ask").then(|| event["data"]["subject"].as_u64())?
        });
        if subject.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let subject = subject.expect("the ask in the trace");
    assert!(!pending.is_finished());
    // An answer about the wrong event is refused and the call keeps waiting.
    let wrong = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject + 100,
        allow: true,
        answered_by: String::new(),
        ..AskAnswer::default()
    };
    assert_eq!(
        client.answer(wrong).await.expect_err("no such ask").code(),
        Code::NotFound
    );
    let yes = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject,
        allow: true,
        answered_by: "tester".into(),
        ..AskAnswer::default()
    };
    client.answer(yes).await.expect("answer");

    let removed = pending.await.expect("join").expect("call").into_inner();
    assert!(!removed.is_error, "{}", removed.content_json);
    assert!(!workspace.join("notes.txt").exists());

    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: r#""Done.""#.into(),
    };
    client.finish(finish.clone()).await.expect("finish");
    // A finished run takes no more calls.
    let again = client.finish(finish).await.expect_err("already finished");
    assert_eq!(again.code(), Code::FailedPrecondition);

    // The trace is whole, and the event stream delivered all of it, in order.
    let report = tether_trace::verify(&run.trace_path).expect("verify");
    let seen = events.await.expect("join");
    assert_eq!(seen.len() as u64, report.events);
    let on_disk = std::fs::read_to_string(&run.trace_path).expect("read trace");
    let streamed: Vec<&str> = seen.iter().map(|event| event.json.as_str()).collect();
    assert_eq!(streamed, on_disk.lines().collect::<Vec<_>>());
    assert_eq!(seen[0].r#type, "run.created");
    assert_eq!(seen.last().expect("last").r#type, "run.finished");
    // Who answered is what the daemon knows, the holder of the answer
    // token, and not the name the caller gave itself.
    assert!(on_disk.contains(r#""answered_by":"operator""#));
    assert!(!on_disk.contains("tester"));

    // Its last run over and nothing listening, the daemon exits by itself
    // and takes its socket with it.
    drop(client);
    tokio::time::timeout(Duration::from_secs(10), served.daemon)
        .await
        .expect("the daemon must exit when idle")
        .expect("join")
        .expect("serve");
    assert!(!served.socket.exists());
}

#[tokio::test]
async fn an_ask_answered_no_fails_the_call_and_halt_stops_the_run() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    client
        .complete(ask(&run, json!([user("Tidy up.")])))
        .await
        .expect("complete");

    // Straight to the `rm`: asked about, and this time refused.
    let rm = ToolCall {
        id: "call_x".into(),
        name: "exec".into(),
        arguments_json: r#"{"argv": ["rm", "-rf", "."]}"#.into(),
    };
    let mut asker = client.clone();
    let request = call(&run, &rm);
    let pending = tokio::spawn(async move { asker.call_tool(request).await });
    let subject = loop {
        let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
        let found = text.lines().find_map(|line| {
            let event: Value = serde_json::from_str(line).ok()?;
            (event["type"] == "policy.ask").then(|| event["data"]["subject"].as_u64())?
        });
        if let Some(subject) = found {
            break subject;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let no = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject,
        allow: false,
        answered_by: String::new(),
        ..AskAnswer::default()
    };
    client.answer(no).await.expect("answer");
    let refused = pending.await.expect("join").expect("call").into_inner();
    assert!(refused.is_error);
    assert_eq!(refused.content_json, r#""denied by operator""#);

    // Halt, with no call in flight: the run halts now and takes nothing more.
    let run_ref = RunRef {
        run_id: run.run_id.clone(),
    };
    client.halt(run_ref.clone()).await.expect("halt");
    let after = client
        .complete(ask(&run, json!([user("More.")])))
        .await
        .expect_err("halted");
    assert_eq!(after.code(), Code::FailedPrecondition);
    assert!(after.message().contains("Halted"), "{}", after.message());
    assert_eq!(
        types(&run.trace_path).last().map(String::as_str),
        Some("run.state")
    );
    let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
    assert!(text.contains("kill switch: halt requested"));
    tether_trace::verify(&run.trace_path).expect("verify");

    // An event stream opened on a run that is over gets it all and ends.
    let mut stream = client
        .events(whole(&run_ref.run_id))
        .await
        .expect("events")
        .into_inner();
    let mut count = 0;
    while stream.message().await.expect("event").is_some() {
        count += 1;
    }
    assert_eq!(count, text.lines().count());
    served.daemon.abort();
}

#[tokio::test]
async fn bad_requests_are_refused_with_a_status_that_says_why() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;

    let nobody = RunRef {
        run_id: "run_nope".into(),
    };
    assert_eq!(
        client
            .halt(nobody.clone())
            .await
            .expect_err("no run")
            .code(),
        Code::NotFound
    );
    assert_eq!(
        client
            .events(whole(&nobody.run_id))
            .await
            .expect_err("no run")
            .code(),
        Code::NotFound
    );

    let docker = CreateRunRequest {
        sandbox: "docker".into(),
        ..create(&served)
    };
    assert_eq!(
        client.create_run(docker).await.expect_err("docker").code(),
        Code::Unimplemented
    );
    let provider = CreateRunRequest {
        provider: "llama".into(),
        ..create(&served)
    };
    assert_eq!(
        client
            .create_run(provider)
            .await
            .expect_err("provider")
            .code(),
        Code::Unimplemented
    );
    let policy = CreateRunRequest {
        policy_path: served.path("missing.toml").to_string_lossy().into_owned(),
        ..create(&served)
    };
    assert_eq!(
        client.create_run(policy).await.expect_err("policy").code(),
        Code::InvalidArgument
    );
    std::fs::write(served.path("bad.toml"), "[[rule]]\nactoin = \"allow\"\n").expect("write");
    let policy = CreateRunRequest {
        policy_path: served.path("bad.toml").to_string_lossy().into_owned(),
        ..create(&served)
    };
    assert_eq!(
        client.create_run(policy).await.expect_err("policy").code(),
        Code::InvalidArgument
    );
    // None of those left a run behind.
    assert!(
        !served.path("runs").exists()
            || std::fs::read_dir(served.path("runs"))
                .expect("read")
                .count()
                == 0
    );

    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    let garbled = ModelRequest {
        messages_json: "not json".into(),
        ..ask(&run, json!([]))
    };
    assert_eq!(
        client.complete(garbled).await.expect_err("json").code(),
        Code::InvalidArgument
    );
    let unknown = ModelRequest {
        tools: vec!["teleport".into()],
        ..ask(&run, json!([user("hi")]))
    };
    assert_eq!(
        client.complete(unknown).await.expect_err("tool").code(),
        Code::InvalidArgument
    );
    let missing = ToolCallRequest {
        run_id: run.run_id.clone(),
        call: None,
    };
    assert_eq!(
        client.call_tool(missing).await.expect_err("call").code(),
        Code::InvalidArgument
    );
    // Refused requests wrote nothing: the trace is still just the start.
    assert_eq!(types(&run.trace_path), ["run.created", "run.state"]);
    served.daemon.abort();
}

#[tokio::test]
async fn the_binary_starts_on_a_socket_exits_when_idle_and_yields_to_one_already_there() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    // A file that is not a socket is somebody's file: the daemon leaves it
    // where it is and does not start.
    let not_a_socket = dir.path().join("notes.txt");
    std::fs::write(&not_a_socket, "keep me").expect("a file");
    let refused = std::process::Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .arg("--socket")
        .arg(&not_a_socket)
        .args(["--idle-secs", "1"])
        .output()
        .expect("run tetherd");
    assert!(!refused.status.success());
    assert_eq!(
        std::fs::read_to_string(&not_a_socket).expect("still there"),
        "keep me"
    );

    // A leftover socket from a daemon that died is replaced.
    drop(std::os::unix::net::UnixListener::bind(&socket).expect("a stale socket"));
    assert!(socket.exists());

    let start = |idle: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_tetherd"))
            .arg("--socket")
            .arg(&socket)
            .args(["--idle-secs", idle])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn tetherd")
    };
    let mut first = start("1");
    let mut client = wait_for(&socket, &Keys::default()).await;
    assert_eq!(
        client
            .halt(RunRef { run_id: "x".into() })
            .await
            .expect_err("no run")
            .code(),
        Code::NotFound
    );

    // A second daemon on the same socket leaves the first to it.
    let mut second = start("30");
    let yielded = tokio::task::spawn_blocking(move || second.wait())
        .await
        .expect("join")
        .expect("wait");
    assert!(yielded.success());
    assert!(first.try_wait().expect("try_wait").is_none());

    // With no run, the first exits after its idle second.
    drop(client);
    let exited = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::task::spawn_blocking(move || first.wait()),
    )
    .await
    .expect("tetherd must exit when idle")
    .expect("join")
    .expect("wait");
    assert!(exited.success());
    assert!(!socket.exists());
}

#[tokio::test]
async fn a_run_whose_agent_goes_quiet_is_halted_and_the_daemon_can_leave() {
    let (served, mut client) = serve(Duration::from_millis(400)).await;
    // One second without a call is enough to call a run abandoned here.
    std::fs::write(
        served.path("tether.toml"),
        format!("[budget]\nidle_timeout_secs = 1\n{POLICY}"),
    )
    .expect("write policy");

    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    // The agent asks the model once, then is never heard from again: it
    // crashed, or was killed. No Finish, no Halt.
    client
        .complete(ask(&run, json!([user("go")])))
        .await
        .expect("complete");

    // The daemon notices, records why, and with nothing left in progress
    // goes away by itself.
    tokio::time::timeout(Duration::from_secs(20), served.daemon)
        .await
        .expect("the daemon never became idle")
        .expect("join")
        .expect("serve");

    let trace = std::fs::read_to_string(&run.trace_path).expect("read trace");
    let last: Value = serde_json::from_str(trace.lines().last().expect("events")).expect("event");
    assert_eq!(last["type"], "run.state");
    assert_eq!(last["data"]["state"], "halted");
    assert!(
        last["data"]["reason"]
            .as_str()
            .expect("reason")
            .contains("no call from the agent for 1 s"),
        "{last}"
    );
}

#[tokio::test]
async fn a_run_takes_calls_only_with_its_token_and_answers_only_with_its_answer_token() {
    let (served, mut owner) = serve(Duration::from_secs(30)).await;
    let run = owner
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    // Two secrets, each 128 bits, and not the same one.
    for secret in [&run.token, &run.answer_token] {
        assert!(
            secret.starts_with("tether-") && secret.len() == 39,
            "{secret}"
        );
    }
    assert_ne!(run.token, run.answer_token);
    let other = owner
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();

    // A stranger: it can reach the socket and knows the run's id, which is
    // easy to guess, and nothing more.
    let mut stranger = tetherd::connect(&served.socket).await.expect("connect");
    let run_ref = RunRef {
        run_id: run.run_id.clone(),
    };
    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: String::new(),
    };
    let rm = ToolCall {
        id: "call_x".into(),
        name: "exec".into(),
        arguments_json: r#"{"argv": ["rm", "notes.txt"]}"#.into(),
    };
    let refused = |status: Result<(), tonic::Status>, what: &str| {
        let status = status.expect_err(what);
        assert_eq!(status.code(), Code::Unauthenticated, "{what}: {status}");
    };
    let model = ask(&run, json!([user("Tidy up.")]));
    refused(stranger.complete(model.clone()).await.map(drop), "complete");
    refused(
        stranger.call_tool(call(&run, &rm)).await.map(drop),
        "call_tool",
    );
    refused(
        stranger.events(whole(&run_ref.run_id)).await.map(drop),
        "events",
    );
    refused(stranger.halt(run_ref.clone()).await.map(drop), "halt");
    refused(stranger.finish(finish.clone()).await.map(drop), "finish");
    // Another run's token is no better than none.
    let borrowed = tetherd::for_run(model.clone(), &other.token);
    refused(
        stranger.complete(borrowed).await.map(drop),
        "another run's token",
    );
    // Nothing a stranger tried reached the run.
    assert_eq!(types(&run.trace_path), ["run.created", "run.state"]);

    // The agent: it holds the run's token and makes the run's calls.
    let mut agent = stranger.clone();
    let turn = tetherd::for_run(model, &run.token);
    let first = agent.complete(turn).await.expect("complete").into_inner();
    agent
        .call_tool(tetherd::for_run(
            call(&run, &first.tool_calls[0]),
            &run.token,
        ))
        .await
        .expect("write");
    // Its second call is one the policy asks a person about.
    let mut asking = agent.clone();
    let asked = tetherd::for_run(call(&run, &rm), &run.token);
    let pending = tokio::spawn(async move { asking.call_tool(asked).await });
    let mut subject = None;
    for _ in 0..200 {
        let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
        subject = text.lines().find_map(|line| {
            let event: Value = serde_json::from_str(line).ok()?;
            (event["type"] == "policy.ask").then(|| event["data"]["subject"].as_u64())?
        });
        if subject.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let yes = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject.expect("the ask in the trace"),
        allow: true,
        answered_by: "a person, honest".into(),
        ..AskAnswer::default()
    };

    // It cannot answer that itself: not with no token, not with the run's
    // token under either name, and not with another run's answer token.
    refused(
        agent.answer(yes.clone()).await.map(drop),
        "an answer with no token",
    );
    let own = tetherd::for_run(yes.clone(), &run.token);
    refused(
        agent.answer(own).await.map(drop),
        "an answer with the run token",
    );
    let as_answer = tetherd::answering(yes.clone(), &run.token);
    refused(
        agent.answer(as_answer).await.map(drop),
        "the run token as an answer token",
    );
    let borrowed = tetherd::answering(yes.clone(), &other.answer_token);
    refused(
        agent.answer(borrowed).await.map(drop),
        "another run's answer token",
    );
    assert!(!pending.is_finished());

    // Whoever was given the answer token can, and the answer token does
    // nothing else: it makes no calls.
    let mut operator = stranger.clone();
    let with_answer_token = tetherd::for_run(run_ref.clone(), &run.answer_token);
    refused(
        operator.halt(with_answer_token).await.map(drop),
        "halt with the answer token",
    );
    operator
        .answer(tetherd::answering(yes, &run.answer_token))
        .await
        .expect("answer");
    let removed = pending.await.expect("join").expect("call").into_inner();
    assert!(!removed.is_error, "{}", removed.content_json);

    // The trace says who answered in the daemon's words, not the caller's.
    let trace = std::fs::read_to_string(&run.trace_path).expect("read trace");
    assert!(trace.contains(r#""answered_by":"operator""#), "{trace}");
    assert!(!trace.contains("honest"));
    served.daemon.abort();
}

#[tokio::test]
async fn the_socket_and_the_directories_the_daemon_makes_are_its_owners_alone() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| {
        let meta = std::fs::metadata(path).expect("stat");
        meta.permissions().mode() & 0o777
    };

    // A directory that is not there yet is made for this user only, and so
    // is each one above it that had to be made.
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("a/b");
    let socket = home.join("d.sock");
    let daemon = tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, Duration::from_secs(30)).await }
    });
    let keys = Keys::default();
    let mut client = wait_for(&socket, &keys).await;
    assert_eq!(mode(&socket), 0o600);
    assert_eq!(mode(&home), 0o700);
    assert_eq!(mode(&dir.path().join("a")), 0o700);
    // The socket was made somewhere private and given its name, and so was
    // the operator credential. Nothing of where either was made is left.
    let operator = home.join(tetherd::OPERATOR_FILE);
    for _ in 0..200 {
        if operator.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(mode(&operator), 0o600);
    let mut left: Vec<_> = std::fs::read_dir(&home)
        .expect("read dir")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["d.sock", tetherd::OPERATOR_FILE]);

    // Where the traces go is made the same way.
    std::fs::write(dir.path().join("script.json"), SCRIPT).expect("write script");
    let runs = dir.path().join("runs/here");
    let run = client
        .create_run(CreateRunRequest {
            provider: "fake".into(),
            script_path: dir
                .path()
                .join("script.json")
                .to_string_lossy()
                .into_owned(),
            dir: runs.to_string_lossy().into_owned(),
            ..CreateRunRequest::default()
        })
        .await
        .expect("create")
        .into_inner();
    assert_eq!(mode(&runs), 0o700);
    assert!(Path::new(&run.trace_path).starts_with(&runs));
    daemon.abort();

    // A directory that was there already is its owner's to decide: left as
    // it is.
    let open = dir.path().join("open");
    std::fs::create_dir(&open).expect("mkdir");
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let socket = open.join("d.sock");
    let daemon = tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, Duration::from_secs(30)).await }
    });
    wait_for(&socket, &keys).await;
    assert_eq!(mode(&open), 0o755);
    assert_eq!(mode(&socket), 0o600);
    daemon.abort();
}

/// The summary of `run` in what `ListRuns` returns now.
async fn listed(client: &mut Client, run: &Run) -> RunSummary {
    let list = client
        .list_runs(ListRunsRequest {})
        .await
        .expect("list")
        .into_inner();
    list.runs
        .into_iter()
        .find(|summary| summary.run_id == run.run_id)
        .unwrap_or_else(|| panic!("{} is not listed", run.run_id))
}

#[tokio::test]
async fn list_runs_has_the_runs_held_and_the_traces_left_by_a_daemon_before() {
    let (served, mut client) = serve(Duration::from_millis(400)).await;
    // In the daemon's own directory, where a later daemon looks.
    let here = CreateRunRequest {
        dir: served.dir.path().to_string_lossy().into_owned(),
        ..create(&served)
    };
    // Not a trace, though named like one: never listed.
    std::fs::write(served.path("notes.jsonl"), "{\"not\": \"an event\"}\n").expect("a file");

    let done = client
        .create_run(here.clone())
        .await
        .expect("create")
        .into_inner();
    let open = client.create_run(here).await.expect("create").into_inner();
    served.keys.hold(&done);
    let turn = client
        .complete(ask(&done, json!([user("go")])))
        .await
        .expect("complete")
        .into_inner();
    client
        .call_tool(call(&done, &turn.tool_calls[0]))
        .await
        .expect("call");
    let finish = FinishRequest {
        run_id: done.run_id.clone(),
        outcome_json: String::new(),
    };
    client.finish(finish).await.expect("finish");

    // Both, and nothing else, newest first. No token is needed to list.
    let list = client
        .list_runs(ListRunsRequest {})
        .await
        .expect("list")
        .into_inner();
    let ids: Vec<&str> = list.runs.iter().map(|run| run.run_id.as_str()).collect();
    assert_eq!(ids, [open.run_id.as_str(), done.run_id.as_str()]);

    let finished = listed(&mut client, &done).await;
    assert_eq!(finished.state(), RunState::Finished);
    assert_eq!(finished.state_reason, "agent done");
    assert!(!finished.live);
    assert_eq!(finished.trace_path, done.trace_path);
    assert_eq!(finished.agent, "main");
    assert_eq!(finished.provider, "fake");
    assert_eq!(finished.sandbox, "process");
    assert_eq!(finished.steps, 1);
    let lines = types(&done.trace_path).len() as u64;
    assert_eq!(finished.last_seq, lines - 1);
    // As times, not as text: a trace writes `.33Z` for 330 ms, and that
    // sorts after `.331Z`.
    let time = |text: &str| {
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|e| panic!("{text}: {e}"))
    };
    assert!(time(&finished.started_at) <= time(&finished.updated_at));
    let budget = finished.budget.expect("a budget");
    assert_eq!(budget.tool_calls_used, 1, "{budget:?}");
    assert_eq!(budget.tool_calls_limit, None);

    let running = listed(&mut client, &open).await;
    assert_eq!(running.state(), RunState::Running);
    assert_eq!(running.state_reason, "start");
    assert!(running.live);
    assert_eq!(running.budget, None);

    // Halt the other, and the daemon has nothing left and goes.
    served.keys.hold(&open);
    let halt = RunRef {
        run_id: open.run_id.clone(),
    };
    client.halt(halt).await.expect("halt");
    drop(client);
    tokio::time::timeout(Duration::from_secs(20), served.daemon)
        .await
        .expect("the daemon never became idle")
        .expect("join")
        .expect("serve");

    // A daemon that never held either run reads both from their traces.
    let socket = served.socket.clone();
    let later = tokio::spawn(async move { tetherd::serve(&socket, Duration::from_secs(30)).await });
    let mut client = wait_for(&served.socket, &Keys::default()).await;
    let finished = listed(&mut client, &done).await;
    assert_eq!(finished.state(), RunState::Finished);
    assert!(!finished.live);
    let halted = listed(&mut client, &open).await;
    assert_eq!(halted.state(), RunState::Halted);
    assert!(halted.state_reason.contains("halt requested"), "{halted:?}");
    assert!(!halted.live);
    later.abort();
}

#[tokio::test]
async fn events_from_a_seq_start_at_that_event() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    client
        .complete(ask(&run, json!([user("go")])))
        .await
        .expect("complete");

    // A tail picked up again where an earlier one stopped, while the run
    // is still going.
    const FROM: u64 = 3;
    let from = EventsRequest {
        run_id: run.run_id.clone(),
        from_seq: FROM,
    };
    let mut stream = client.events(from).await.expect("events").into_inner();
    let first = stream.message().await.expect("event").expect("an event");
    assert_eq!(first.seq, FROM);

    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: String::new(),
    };
    client.finish(finish).await.expect("finish");
    let mut seqs = vec![first.seq];
    while let Some(event) = stream.message().await.expect("event") {
        seqs.push(event.seq);
    }
    // Every event from there to the end, each once.
    let lines = types(&run.trace_path).len() as u64;
    assert!(lines > FROM + 1);
    assert_eq!(seqs, (FROM..lines).collect::<Vec<_>>());

    // Past the end of a run that is over: nothing, and the stream ends.
    let past = EventsRequest {
        run_id: run.run_id.clone(),
        from_seq: lines + 5,
    };
    let mut stream = client.events(past).await.expect("events").into_inner();
    assert!(stream.message().await.expect("end").is_none());
}

#[tokio::test]
async fn the_binary_with_an_idle_of_zero_stays_up_with_no_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    let start = |idle: &str| {
        std::process::Command::new(env!("CARGO_BIN_EXE_tetherd"))
            .arg("--socket")
            .arg(&socket)
            .args(["--idle-secs", idle])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn tetherd")
    };
    // A daemon given one second, as the measure: it is gone after it.
    let mut short = start("1");
    drop(wait_for(&socket, &Keys::default()).await);
    let started = std::time::Instant::now();
    let exited = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::task::spawn_blocking(move || short.wait().map(|status| (status, short))),
    )
    .await
    .expect("tetherd must exit when idle")
    .expect("join")
    .expect("wait");
    assert!(exited.0.success());
    let took = started.elapsed();

    // One given zero is still serving well after that, with no run at all.
    let mut forever = start("0");
    let mut client = wait_for(&socket, &Keys::default()).await;
    tokio::time::sleep(took + Duration::from_secs(2)).await;
    assert!(forever.try_wait().expect("try_wait").is_none());
    let list = client.list_runs(ListRunsRequest {}).await.expect("list");
    assert!(list.into_inner().runs.is_empty());
    forever.kill().expect("kill");
    forever.wait().expect("wait");
}

/// The seq the run's first `policy.ask` is about, once it is in the trace.
async fn asked(run: &Run) -> u64 {
    loop {
        let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
        let found = text.lines().find_map(|line| {
            let event: Value = serde_json::from_str(line).ok()?;
            (event["type"] == "policy.ask").then(|| event["data"]["subject"].as_u64())?
        });
        if let Some(subject) = found {
            return subject;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The `data` of the run's `policy.answer`.
fn answer_in(run: &Run) -> Value {
    let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("event"))
        .find(|event| event["type"] == "policy.answer")
        .expect("a policy.answer")["data"]
        .take()
}

/// Where the daemon wrote its operator credential, once it has: the file
/// appears a moment after the socket does.
async fn operator_file(served: &Served) -> PathBuf {
    let file = served.path(tetherd::OPERATOR_FILE);
    for _ in 0..200 {
        if file.exists() {
            return file;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no {}", file.display());
}

/// A run stopped at the ask about its `rm`, and the call that is waiting.
async fn run_at_an_ask(
    served: &Served,
    client: &mut Client,
) -> (
    Run,
    u64,
    JoinHandle<Result<tonic::Response<ToolResult>, Status>>,
) {
    let run = client
        .create_run(create(served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    client
        .complete(ask(&run, json!([user("Tidy up.")])))
        .await
        .expect("complete");
    let rm = ToolCall {
        id: "call_x".into(),
        name: "exec".into(),
        arguments_json: r#"{"argv": ["rm", "-rf", "."]}"#.into(),
    };
    let mut asker = client.clone();
    let request = call(&run, &rm);
    let pending = tokio::spawn(async move { asker.call_tool(request).await });
    let subject = asked(&run).await;
    (run, subject, pending)
}

#[tokio::test]
async fn the_operator_credential_answers_for_a_device_and_the_trace_says_which() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    // The credential is beside the socket, for its owner alone.
    let file = operator_file(&served).await;
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&file).expect("stat").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let operator = std::fs::read_to_string(&file).expect("the operator token");

    let (run, subject, pending) = run_at_an_ask(&served, &mut client).await;
    // What answers holds the credential and neither of the run's tokens.
    let mut link = wait_for(&served.socket, &Keys::default()).await;
    let answer = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject,
        allow: false,
        answered_by: "link:test-device".into(),
        note: "not on a Friday".into(),
        device: "test-device".into(),
        signature: vec![0x30, 0x45, 0x02, 0xff],
        signature_alg: "ecdsa_p256_sha256".into(),
    };

    // Not with a guess at the credential.
    let guess = tetherd::as_operator(answer.clone(), "tether-00000000000000000000000000000000");
    let refused = link.answer(guess).await.expect_err("not the operator");
    assert_eq!(refused.code(), Code::Unauthenticated);
    // And the operator answers as itself or as a device, never as the
    // terminal or as a timeout.
    for name in ["cli", "timeout", "link:"] {
        let posing = AskAnswer {
            answered_by: name.into(),
            ..answer.clone()
        };
        let refused = link
            .answer(tetherd::as_operator(posing, &operator))
            .await
            .expect_err("not a device");
        assert_eq!(refused.code(), Code::InvalidArgument, "{name}");
    }

    link.answer(tetherd::as_operator(answer, &operator))
        .await
        .expect("answer");
    let refused = pending.await.expect("join").expect("call").into_inner();
    assert!(refused.is_error);
    // The agent is told who said no and what they wrote.
    assert_eq!(
        refused.content_json,
        r#""denied by link:test-device: not on a Friday""#
    );
    assert_eq!(
        answer_in(&run),
        json!({
            "subject": subject,
            "answered_by": "link:test-device",
            "allow": false,
            "device": "test-device",
            "signature": "304502ff",
            "signature_alg": "ecdsa_p256_sha256",
            "note": "not on a Friday",
        })
    );

    // The credential also reads a run and stops it, with no token of the
    // run's: that is what watching is.
    let mut stream = link
        .events(tetherd::as_operator(whole(&run.run_id), &operator))
        .await
        .expect("events")
        .into_inner();
    let first = stream.message().await.expect("event").expect("an event");
    assert_eq!(first.r#type, "run.created");
    let halt = RunRef {
        run_id: run.run_id.clone(),
    };
    link.halt(tetherd::as_operator(halt, &operator))
        .await
        .expect("halt");
    let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
    assert!(text.contains("kill switch: halt requested"));
    // It makes no run's calls.
    let turn = tetherd::as_operator(ask(&run, json!([user("More.")])), &operator);
    let refused = link.complete(turn).await.expect_err("not the agent");
    assert_eq!(refused.code(), Code::Unauthenticated);

    // The daemon takes the credential with it.
    drop((client, link, stream));
    served.daemon.abort();
}

#[tokio::test]
async fn the_answer_token_cannot_answer_as_a_device() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    let (run, subject, pending) = run_at_an_ask(&served, &mut client).await;
    // The run's creator says it is a phone. It is not taken at its word,
    // but its note is its own to write.
    let answer = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject,
        allow: false,
        answered_by: "link:test-device".into(),
        note: "try the trash instead".into(),
        device: "test-device".into(),
        signature: vec![1, 2, 3],
        signature_alg: "ed25519".into(),
    };
    client.answer(answer).await.expect("answer");
    let refused = pending.await.expect("join").expect("call").into_inner();
    assert_eq!(
        refused.content_json,
        r#""denied by operator: try the trash instead""#
    );
    assert_eq!(
        answer_in(&run),
        json!({
            "subject": subject,
            "answered_by": "operator",
            "allow": false,
            "note": "try the trash instead",
        })
    );
}

#[tokio::test]
async fn the_operator_credential_is_gone_when_the_daemon_is() {
    let (served, client) = serve(Duration::from_millis(300)).await;
    let file = operator_file(&served).await;
    drop(client);
    tokio::time::timeout(Duration::from_secs(10), served.daemon)
        .await
        .expect("the daemon must exit when idle")
        .expect("join")
        .expect("serve");
    assert!(!file.exists());
}

/// As `SCRIPT`, with the `rm` asked for twice: once by the run that halts
/// on it, and again when the step is done over after the resume.
const RESUME_SCRIPT: &str = r#"{
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "notes.txt", "content": "from the sdk\n"}}],
    [{"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "text", "text": "Left it alone."}]
  ]
}"#;

#[tokio::test]
async fn resume_with_an_answer_carries_a_run_on_that_halted_on_an_ask_nobody_answered() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    std::fs::write(served.path("script.json"), RESUME_SCRIPT).expect("write script");
    // One second to answer, then the run halts.
    std::fs::write(
        served.path("tether.toml"),
        format!("[budget]\nask_timeout_secs = 1\n{POLICY}"),
    )
    .expect("write policy");
    let operator = std::fs::read_to_string(operator_file(&served).await).expect("the token");

    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    let resume = |answer: Option<AskAnswer>| ResumeRequest {
        run_id: run.run_id.clone(),
        answer,
    };
    // Not while it is running.
    let running = client
        .resume(tetherd::as_operator(resume(None), &operator))
        .await
        .expect_err("not halted");
    assert_eq!(running.code(), Code::FailedPrecondition);
    assert!(running.message().contains("is not halted"), "{running}");

    // The agent: one step done, then the `rm`, which nobody answers for.
    let mut history = vec![user("Tidy up.")];
    let first = client
        .complete(ask(&run, json!(history)))
        .await
        .expect("complete")
        .into_inner();
    history.push(serde_json::from_str(&first.message_json).expect("message"));
    client
        .call_tool(call(&run, &first.tool_calls[0]))
        .await
        .expect("call");
    history.push(json!({"role": "tool", "content": [
        {"type": "tool_result", "id": "call_1", "content": {"bytes": 13}}
    ]}));
    let second = client
        .complete(ask(&run, json!(history)))
        .await
        .expect("complete")
        .into_inner();
    let halted = client
        .call_tool(call(&run, &second.tool_calls[0]))
        .await
        .expect_err("nobody answered");
    assert_eq!(halted.code(), Code::FailedPrecondition);
    assert!(halted.message().contains("ask unanswered"), "{halted}");
    let subject = asked(&run).await;
    let before = types(&run.trace_path).len();

    // A deny from a paired device, with why.
    let deny = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject,
        allow: false,
        answered_by: "link:test-device".into(),
        note: "keep the notes".into(),
        device: "test-device".into(),
        signature: vec![0xab, 0xcd],
        signature_alg: "ed25519".into(),
    };
    // Resuming is the operator's: the run's own tokens do not do it.
    let refused = client
        .resume(resume(Some(deny.clone())))
        .await
        .expect_err("not the operator");
    assert_eq!(refused.code(), Code::Unauthenticated);
    // And an answer has to be to an ask the run is waiting on.
    let nothing = AskAnswer {
        subject_seq: 1,
        ..deny.clone()
    };
    let refused = client
        .resume(tetherd::as_operator(resume(Some(nothing)), &operator))
        .await
        .expect_err("no such ask");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert_eq!(types(&run.trace_path).len(), before, "nothing was written");

    let resumed = client
        .resume(tetherd::as_operator(resume(Some(deny)), &operator))
        .await
        .expect("resume")
        .into_inner();
    assert_eq!(resumed.run_id, run.run_id);
    assert_eq!(resumed.state(), RunState::Running);
    assert_eq!(resumed.state_reason, "resumed");
    assert!(resumed.live);

    // With no agent, the daemon carries the run on to its end.
    let events = loop {
        let text = std::fs::read_to_string(&run.trace_path).expect("read trace");
        let events: Vec<Value> = text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        if events
            .last()
            .is_some_and(|last| last["type"] == "run.finished")
        {
            break events;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let after = &events[before..];
    // The marker first.
    assert_eq!(after[0]["type"], "run.state");
    assert_eq!(
        after[0]["data"],
        json!({"state": "running", "reason": "resumed"})
    );
    // The step is done again, so the `rm` is asked about again under a new
    // seq, and that ask gets the answer.
    let answer = after
        .iter()
        .find(|event| event["type"] == "policy.answer")
        .expect("a policy.answer");
    let again = answer["data"]["subject"].as_u64().expect("subject");
    assert!(again > subject);
    assert_eq!(
        answer["data"],
        json!({
            "subject": again,
            "answered_by": "link:test-device",
            "allow": false,
            "device": "test-device",
            "signature": "abcd",
            "signature_alg": "ed25519",
            "note": "keep the notes",
        })
    );
    // The model is told who said no and why, and wraps up.
    let result = after
        .iter()
        .find(|event| event["type"] == "tool.result" && event["parent"] == again)
        .expect("the result of the call");
    assert_eq!(result["data"]["is_error"], true);
    assert_eq!(
        result["data"]["content"],
        "denied by link:test-device: keep the notes"
    );
    assert_eq!(
        events.last().expect("last")["data"]["outcome"],
        "Left it alone."
    );
    // The daemon writes `run.finished` and then lets the run go, so for a
    // moment after the trace says finished the run is still held.
    let mut finished = listed(&mut client, &run).await;
    for _ in 0..200 {
        if !finished.live {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        finished = listed(&mut client, &run).await;
    }
    assert_eq!(finished.state(), RunState::Finished);
    assert!(!finished.live);

    // A finished run is not resumed.
    let over = client
        .resume(tetherd::as_operator(resume(None), &operator))
        .await
        .expect_err("finished");
    assert_eq!(over.code(), Code::FailedPrecondition);
    let nobody = ResumeRequest {
        run_id: "../elsewhere".into(),
        answer: None,
    };
    let missing = client
        .resume(tetherd::as_operator(nobody, &operator))
        .await
        .expect_err("no run");
    assert_eq!(missing.code(), Code::NotFound);
}

// ---------- budget amends ----------

/// Three replies at a cent each.
const PRICED_SCRIPT: &str = r#"{
  "usd_per_call": 0.01,
  "replies": [
    [{"type": "text", "text": "One."}],
    [{"type": "text", "text": "Two."}],
    [{"type": "text", "text": "Three."}]
  ]
}"#;

const ONE_CENT: &str = "[budget]\nmax_usd = 0.01\n";

fn amend(run: &Run, field: &str, to: f64) -> AmendBudgetRequest {
    AmendBudgetRequest {
        run_id: run.run_id.clone(),
        field: field.into(),
        to,
        ..AmendBudgetRequest::default()
    }
}

fn events_in(trace: &str) -> Vec<Value> {
    std::fs::read_to_string(trace)
        .expect("read trace")
        .lines()
        .map(|line| serde_json::from_str(line).expect("event"))
        .collect()
}

/// A daemon with the priced script and `policy`, its operator credential,
/// and a run that has spent its one cent.
async fn run_at_its_limit(policy: &str) -> (Served, Client, String, Run) {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    std::fs::write(served.path("script.json"), PRICED_SCRIPT).expect("write script");
    std::fs::write(served.path("tether.toml"), policy).expect("write policy");
    let operator = std::fs::read_to_string(operator_file(&served).await).expect("the token");
    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    client
        .complete(ask(&run, json!([user("One?")])))
        .await
        .expect("the first call is within a cent");
    (served, client, operator, run)
}

#[tokio::test]
async fn the_operator_raises_a_dollar_limit_and_the_run_finishes_past_the_old_one() {
    let (served, mut client, operator, run) = run_at_its_limit(ONE_CENT).await;

    let request = AmendBudgetRequest {
        note: "one more pass".into(),
        ..amend(&run, "max_usd", 1.0)
    };
    let amended = client
        .amend_budget(tetherd::as_operator(request, &operator))
        .await
        .expect("amend")
        .into_inner();
    assert_eq!(amended.outcome(), Outcome::Allowed);
    assert_eq!(amended.rule, "");
    assert_eq!(amended.reason, "");

    // A cent is spent, of a cent: without the amend this call halts the run.
    for question in ["Two?", "Three?"] {
        client
            .complete(ask(&run, json!([user(question)])))
            .await
            .expect("past the old limit");
    }
    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: r#""done""#.into(),
    };
    client.finish(finish).await.expect("finish");

    let events = events_in(&run.trace_path);
    let last = events.last().expect("last");
    assert_eq!(last["type"], "run.finished");
    assert_eq!(last["data"]["budget"]["usd_used"], 0.03);
    assert_eq!(last["data"]["budget"]["usd_limit"], 1.0);
    // The amend is in the trace as the call policy decided on, with the
    // event under it, and the seq the caller was given is that call's.
    let at = events
        .iter()
        .position(|event| event["type"] == "budget.amend")
        .expect("a budget.amend");
    let call = &events[at - 2];
    assert_eq!(call["type"], "tool.call");
    assert_eq!(call["seq"], amended.seq);
    assert_eq!(call["data"]["server"], "tether");
    assert_eq!(call["data"]["name"], "budget.amend");
    assert_eq!(
        call["data"]["arguments"],
        json!({"field": "max_usd", "to": 1.0})
    );
    assert_eq!(events[at - 1]["type"], "policy.decision");
    assert_eq!(events[at - 1]["data"]["decision"]["outcome"], "allow");
    assert_eq!(events[at]["parent"], amended.seq);
    assert_eq!(
        events[at]["data"],
        json!({
            "field": "max_usd", "from": 0.01, "to": 1.0,
            "by": "operator", "note": "one more pass",
        })
    );
    assert_eq!(events[at + 1]["type"], "tool.result");
    assert_eq!(events[at + 2]["type"], "budget.tick");
    assert_eq!(events[at + 2]["data"]["tool_calls_used"], 0);
    assert_eq!(events[at + 2]["data"]["usd_limit"], 1.0);
    tether_trace::verify(&run.trace_path).expect("verify");
    served.daemon.abort();
}

#[tokio::test]
async fn a_run_cannot_amend_its_own_budget_with_any_token_it_was_given() {
    let (served, mut client, operator, run) = run_at_its_limit(ONE_CENT).await;
    let before = events_in(&run.trace_path).len();

    // With nothing but the run's answer token.
    let mut bare = tetherd::connect(&served.socket).await.expect("connect");
    let refused = bare
        .amend_budget(tetherd::answering(
            amend(&run, "max_usd", 1.0),
            &run.answer_token,
        ))
        .await
        .expect_err("the answer token is not the operator's");
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert!(
        refused.message().contains("cannot change its budget"),
        "{refused}"
    );
    // With the run's own token, and with both, as its creator holds them.
    let refused = bare
        .amend_budget(tetherd::for_run(amend(&run, "max_usd", 1.0), &run.token))
        .await
        .expect_err("the run token is not the operator's");
    assert_eq!(refused.code(), Code::PermissionDenied);
    let refused = client
        .amend_budget(amend(&run, "max_usd", 1.0))
        .await
        .expect_err("both of the run's tokens are not the operator's");
    assert_eq!(refused.code(), Code::PermissionDenied);
    // With no credential, and with one that is not the daemon's.
    let refused = bare
        .amend_budget(amend(&run, "max_usd", 1.0))
        .await
        .expect_err("no credential");
    assert_eq!(refused.code(), Code::Unauthenticated);
    let refused = bare
        .amend_budget(tetherd::as_operator(
            amend(&run, "max_usd", 1.0),
            &run.answer_token,
        ))
        .await
        .expect_err("the answer token offered as the operator's");
    assert_eq!(refused.code(), Code::Unauthenticated);

    // None of it reached the trace, and the run halts where it would have.
    assert_eq!(events_in(&run.trace_path).len(), before);
    let halted = client
        .complete(ask(&run, json!([user("Two?")])))
        .await
        .expect_err("a cent is spent");
    assert_eq!(halted.code(), Code::FailedPrecondition);
    assert!(halted.message().contains("max_usd"), "{halted}");

    // And a halted run is not amended, by the operator either.
    let late = bare
        .amend_budget(tetherd::as_operator(amend(&run, "max_usd", 1.0), &operator))
        .await
        .expect_err("halted");
    assert_eq!(late.code(), Code::FailedPrecondition);
    assert!(late.message().contains("tether resume --policy"), "{late}");
    assert!(events_in(&run.trace_path)
        .iter()
        .all(|event| event["type"] != "budget.amend" && event["data"]["server"] != "tether"));
    served.daemon.abort();
}

#[tokio::test]
async fn an_amend_policy_refuses_is_an_outcome_and_the_run_halts_at_its_first_limit() {
    let policy = format!(
        "{ONE_CENT}\n[[rule]]\nname = \"no-amends\"\nmatch = {{ tool = \"tether.budget.amend\" }}\n\
         action = \"deny\"\nreason = \"this run keeps its budget\"\n"
    );
    let (served, mut client, operator, run) = run_at_its_limit(&policy).await;

    let request = AmendBudgetRequest {
        device: "phone-1".into(),
        signature: vec![0xab, 0xcd],
        signature_alg: "ed25519".into(),
        ..amend(&run, "max_usd", 40.0)
    };
    let amended = client
        .amend_budget(tetherd::as_operator(request, &operator))
        .await
        .expect("a refusal is not an error")
        .into_inner();
    assert_eq!(amended.outcome(), Outcome::Denied);
    assert_eq!(amended.rule, "no-amends");
    assert_eq!(amended.reason, "this run keeps its budget");

    let halted = client
        .complete(ask(&run, json!([user("Two?")])))
        .await
        .expect_err("a cent is spent");
    assert!(halted.message().contains("max_usd"), "{halted}");

    let events = events_in(&run.trace_path);
    assert!(events.iter().all(|event| event["type"] != "budget.amend"));
    let decision = events
        .iter()
        .find(|event| event["type"] == "policy.decision" && event["data"]["subject"] == amended.seq)
        .expect("the decision about the amend");
    assert_eq!(decision["data"]["rule"], "no-amends");
    assert_eq!(decision["data"]["decision"]["outcome"], "deny");
    let result = events
        .iter()
        .find(|event| event["type"] == "tool.result" && event["parent"] == amended.seq)
        .expect("the result of the amend");
    assert_eq!(result["data"]["is_error"], true);
    assert_eq!(
        result["data"]["content"],
        "denied by rule no-amends: amend of max_usd to 40.0 by link:phone-1"
    );
    served.daemon.abort();
}

#[tokio::test]
async fn an_amend_is_refused_with_a_reason_when_it_names_no_limit_or_no_run() {
    let (served, mut client, operator, run) = run_at_its_limit(ONE_CENT).await;
    for (request, wanted) in [
        (amend(&run, "max_cats", 3.0), "max_tool_calls"),
        (amend(&run, "max_tool_calls", 1.5), "whole"),
        (amend(&run, "max_usd", -1.0), "max_usd"),
        (amend(&run, "max_usd", f64::NAN), "max_usd"),
    ] {
        let refused = client
            .amend_budget(tetherd::as_operator(request.clone(), &operator))
            .await
            .expect_err("not an amend");
        assert_eq!(refused.code(), Code::InvalidArgument, "{request:?}");
        assert!(refused.message().contains(wanted), "{refused}");
    }
    let nobody = AmendBudgetRequest {
        run_id: "run_nobody".into(),
        ..amend(&run, "max_usd", 1.0)
    };
    let missing = client
        .amend_budget(tetherd::as_operator(nobody, &operator))
        .await
        .expect_err("no run");
    assert_eq!(missing.code(), Code::NotFound);
    assert!(events_in(&run.trace_path)
        .iter()
        .all(|event| event["data"]["server"] != "tether"));
    served.daemon.abort();
}

#[tokio::test]
async fn an_amend_reaches_a_run_that_is_waiting_on_an_ask() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    let operator = std::fs::read_to_string(operator_file(&served).await).expect("the token");
    let (run, subject, pending) = run_at_an_ask(&served, &mut client).await;

    // The call that asked holds the run. The amend does not wait for it.
    let amended = tokio::time::timeout(
        Duration::from_secs(10),
        client.amend_budget(tetherd::as_operator(
            amend(&run, "max_tool_calls", 9.0),
            &operator,
        )),
    )
    .await
    .expect("the amend did not wait for the answer")
    .expect("amend")
    .into_inner();
    assert_eq!(amended.outcome(), Outcome::Allowed);
    assert!(amended.seq > subject);

    let yes = AskAnswer {
        run_id: run.run_id.clone(),
        subject_seq: subject,
        allow: true,
        ..AskAnswer::default()
    };
    client.answer(yes).await.expect("answer");
    pending.await.expect("join").expect("the call went through");

    let events = events_in(&run.trace_path);
    let seq_of = |wanted: &str| {
        events
            .iter()
            .find(|event| event["type"] == wanted)
            .expect("the event")["seq"]
            .as_u64()
            .expect("seq")
    };
    assert!(seq_of("policy.ask") < seq_of("budget.amend"));
    assert!(seq_of("budget.amend") < seq_of("policy.answer"));
    let amend = events
        .iter()
        .find(|event| event["type"] == "budget.amend")
        .expect("a budget.amend");
    assert_eq!(
        amend["data"],
        json!({"field": "max_tool_calls", "from": null, "to": 9, "by": "operator"})
    );
    tether_trace::verify(&run.trace_path).expect("verify");
    served.daemon.abort();
}

// ---------- steering notes ----------

fn note(run: &Run, text: &str) -> SteerRequest {
    SteerRequest {
        run_id: run.run_id.clone(),
        text: text.into(),
        ..SteerRequest::default()
    }
}

fn of(run: &Run) -> RunRef {
    RunRef {
        run_id: run.run_id.clone(),
    }
}

/// A daemon with `policy`, its operator credential, and a run one model
/// call in whose agent reads notes, or does not.
async fn run_to_steer(policy: &str, steerable: bool) -> (Served, Client, String, Run) {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    std::fs::write(served.path("script.json"), PRICED_SCRIPT).expect("write script");
    std::fs::write(served.path("tether.toml"), policy).expect("write policy");
    let operator = std::fs::read_to_string(operator_file(&served).await).expect("the token");
    let request = CreateRunRequest {
        steerable,
        ..create(&served)
    };
    let run = client
        .create_run(request)
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    client
        .complete(ask(&run, json!([user("One?")])))
        .await
        .expect("the first call");
    (served, client, operator, run)
}

fn of_type<'a>(events: &'a [Value], wanted: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["type"] == wanted).collect()
}

#[tokio::test]
async fn two_notes_posted_by_the_operator_are_taken_by_the_agent_in_one_reading() {
    use tetherd::proto::steer_result::Outcome as Posting;
    let (served, mut client, operator, run) = run_to_steer("", true).await;
    assert_eq!(events_in(&run.trace_path)[0]["data"]["steerable"], true);
    // The agent may ask on every turn, and gets nothing when nothing waits.
    let none = client
        .take_steers(of(&run))
        .await
        .expect("take")
        .into_inner();
    assert!(none.notes.is_empty());

    // The operator, on a connection of its own, as the terminal and the
    // link are.
    let mut bare = tetherd::connect(&served.socket).await.expect("connect");
    let first = bare
        .steer(tetherd::as_operator(
            note(&run, "skip the migration"),
            &operator,
        ))
        .await
        .expect("steer")
        .into_inner();
    let signed = SteerRequest {
        device: "phone-1".into(),
        signature: vec![0x30, 0x45],
        signature_alg: "ecdsa_p256_sha256".into(),
        ..note(&run, "use the staging key")
    };
    let second = bare
        .steer(tetherd::as_operator(signed, &operator))
        .await
        .expect("steer")
        .into_inner();
    for posted in [&first, &second] {
        assert_eq!(posted.outcome(), Posting::Posted);
        assert!(posted.id.starts_with("steer-"), "{}", posted.id);
        assert!(posted.rule.is_empty() && posted.reason.is_empty());
    }

    let taken = client
        .take_steers(of(&run))
        .await
        .expect("take")
        .into_inner();
    assert_eq!(
        taken
            .notes
            .iter()
            .map(|n| (n.id.as_str(), n.text.as_str(), n.by.as_str()))
            .collect::<Vec<_>>(),
        [
            (first.id.as_str(), "skip the migration", "operator"),
            (second.id.as_str(), "use the staging key", "link:phone-1"),
        ]
    );
    // Each is handed over once.
    let again = client
        .take_steers(of(&run))
        .await
        .expect("take")
        .into_inner();
    assert!(again.notes.is_empty());
    client
        .complete(ask(&run, json!([user("Two?")])))
        .await
        .expect("the run goes on");
    client
        .finish(FinishRequest {
            run_id: run.run_id.clone(),
            outcome_json: String::new(),
        })
        .await
        .expect("finish");

    let events = events_in(&run.trace_path);
    let notes = of_type(&events, "steer.note");
    assert_eq!(notes.len(), 2);
    assert_eq!(
        notes[0]["data"],
        json!({"id": first.id, "text": "skip the migration", "by": "operator"})
    );
    assert_eq!(
        notes[1]["data"],
        json!({
            "id": second.id, "text": "use the staging key", "by": "link:phone-1",
            "device": "phone-1", "signature": "3045", "signature_alg": "ecdsa_p256_sha256",
        })
    );
    // Each posting is a call on the `tether` server that policy decided.
    let call = &events[first.seq as usize];
    assert_eq!(call["type"], "tool.call");
    assert_eq!(
        (
            &call["data"]["server"],
            &call["data"]["name"],
            &call["data"]["id"]
        ),
        (&json!("tether"), &json!("steer"), &json!(first.id))
    );
    assert_eq!(
        call["data"]["arguments"],
        json!({"text": "skip the migration"})
    );
    assert_eq!(events[first.seq as usize + 1]["type"], "policy.decision");
    assert_eq!(
        events[first.seq as usize + 1]["data"]["decision"]["outcome"],
        "allow"
    );
    // One reading, of both; the two that found nothing left no event.
    let readings = of_type(&events, "steer.read");
    assert_eq!(readings.len(), 1);
    assert_eq!(readings[0]["data"], json!({"ids": [first.id, second.id]}));
    served.daemon.abort();
}

#[tokio::test]
async fn only_the_operator_posts_a_note_and_only_the_run_takes_its_own() {
    let (served, mut client, operator, run) = run_to_steer("", true).await;
    let before = events_in(&run.trace_path).len();
    let mut bare = tetherd::connect(&served.socket).await.expect("connect");

    // A run's tokens do not post it a note, alone or together.
    let refused = bare
        .steer(tetherd::for_run(
            note(&run, "more budget please"),
            &run.token,
        ))
        .await
        .expect_err("the run token is not the operator's");
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert!(
        refused.message().contains("cannot post it a note"),
        "{refused}"
    );
    let refused = bare
        .steer(tetherd::answering(note(&run, "x"), &run.answer_token))
        .await
        .expect_err("the answer token is not the operator's");
    assert_eq!(refused.code(), Code::PermissionDenied);
    let refused = client
        .steer(note(&run, "x"))
        .await
        .expect_err("both of the run's tokens are not the operator's");
    assert_eq!(refused.code(), Code::PermissionDenied);
    let refused = bare
        .steer(note(&run, "x"))
        .await
        .expect_err("no credential");
    assert_eq!(refused.code(), Code::Unauthenticated);

    // Taking is the run's own call: its token, and nothing in its place.
    bare.steer(tetherd::as_operator(note(&run, "for the agent"), &operator))
        .await
        .expect("steer");
    let refused = bare
        .take_steers(tetherd::as_operator(of(&run), &operator))
        .await
        .expect_err("the operator does not take a run's notes");
    assert_eq!(refused.code(), Code::Unauthenticated);
    let refused = bare
        .take_steers(tetherd::answering(of(&run), &run.answer_token))
        .await
        .expect_err("the answer token is for answers");
    assert_eq!(refused.code(), Code::Unauthenticated);
    let refused = bare.take_steers(of(&run)).await.expect_err("no credential");
    assert_eq!(refused.code(), Code::Unauthenticated);
    // The note is still there for the agent.
    let taken = bare
        .take_steers(tetherd::for_run(of(&run), &run.token))
        .await
        .expect("take")
        .into_inner();
    assert_eq!(taken.notes.len(), 1);
    assert_eq!(taken.notes[0].text, "for the agent");

    // A note says something, in at most 4096 bytes, to a run there is.
    for text in [String::new(), "a".repeat(4097)] {
        let refused = bare
            .steer(tetherd::as_operator(note(&run, &text), &operator))
            .await
            .expect_err("no such note");
        assert_eq!(refused.code(), Code::InvalidArgument, "{refused}");
    }
    let mut nowhere = note(&run, "x");
    nowhere.run_id = "run_0_0".into();
    let refused = bare
        .steer(tetherd::as_operator(nowhere, &operator))
        .await
        .expect_err("no such run");
    assert_eq!(refused.code(), Code::NotFound);
    // Only the one note that was posted reached the trace: its four
    // events and the reading.
    assert_eq!(events_in(&run.trace_path).len(), before + 5);
    served.daemon.abort();
}

#[tokio::test]
async fn a_run_whose_agent_reads_no_notes_refuses_them_before_policy_is_asked() {
    // Created as `tether run --endpoint` creates one: not steerable. The
    // rule would refuse the note, and is never reached.
    let policy = "[[rule]]\nname = \"no-notes\"\nmatch = { tool = \"tether.steer\" }\n\
                  action = \"deny\"\n";
    let (served, mut client, operator, run) = run_to_steer(policy, false).await;
    let before = events_in(&run.trace_path);
    assert!(before[0]["data"].get("steerable").is_none());

    let mut bare = tetherd::connect(&served.socket).await.expect("connect");
    let refused = bare
        .steer(tetherd::as_operator(note(&run, "hello"), &operator))
        .await
        .expect_err("not steerable");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(refused.message().contains("cannot be steered"), "{refused}");
    let refused = client
        .take_steers(of(&run))
        .await
        .expect_err("not steerable");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(refused.message().contains("steerable"), "{refused}");
    // No tool.call, no decision: nothing.
    assert_eq!(events_in(&run.trace_path), before);
    served.daemon.abort();
}

#[tokio::test]
async fn a_note_policy_refuses_is_an_outcome_and_the_agent_gets_nothing() {
    use tetherd::proto::steer_result::Outcome as Posting;
    let policy = "[[rule]]\nname = \"no-notes\"\nmatch = { tool = \"tether.steer\" }\n\
                  action = \"deny\"\nreason = \"this run takes no notes\"\n";
    let (served, mut client, operator, run) = run_to_steer(policy, true).await;
    let request = SteerRequest {
        device: "phone-1".into(),
        ..note(&run, "drop the table")
    };
    let mut bare = tetherd::connect(&served.socket).await.expect("connect");
    let posted = bare
        .steer(tetherd::as_operator(request, &operator))
        .await
        .expect("a refusal is an outcome, not an error")
        .into_inner();
    assert_eq!(posted.outcome(), Posting::Denied);
    assert_eq!(posted.rule, "no-notes");
    assert_eq!(posted.reason, "this run takes no notes");
    let taken = client
        .take_steers(of(&run))
        .await
        .expect("take")
        .into_inner();
    assert!(taken.notes.is_empty());

    let events = events_in(&run.trace_path);
    let at = posted.seq as usize;
    assert_eq!(
        events[at]["data"]["arguments"],
        json!({"text": "drop the table"})
    );
    assert_eq!(events[at + 1]["data"]["decision"]["outcome"], "deny");
    assert_eq!(events[at + 1]["data"]["rule"], "no-notes");
    assert_eq!(events[at + 2]["type"], "tool.result");
    assert_eq!(
        events[at + 2]["data"]["content"],
        "denied by rule no-notes: note by link:phone-1"
    );
    assert!(of_type(&events, "steer.note").is_empty());
    assert!(of_type(&events, "steer.read").is_empty());
    served.daemon.abort();
}

#[tokio::test]
async fn a_halted_run_and_one_the_daemon_carries_on_take_no_notes() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    std::fs::write(served.path("script.json"), RESUME_SCRIPT).expect("write script");
    // Three seconds to answer an ask, then the run halts.
    std::fs::write(
        served.path("tether.toml"),
        format!("[budget]\nask_timeout_secs = 3\n{POLICY}"),
    )
    .expect("write policy");
    let operator = std::fs::read_to_string(operator_file(&served).await).expect("the token");
    let request = CreateRunRequest {
        steerable: true,
        ..create(&served)
    };
    let run = client
        .create_run(request)
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);

    // The agent: one step done, then the `rm`, which nobody answers for.
    let mut history = vec![user("Tidy up.")];
    let first = client
        .complete(ask(&run, json!(history)))
        .await
        .expect("complete")
        .into_inner();
    history.push(serde_json::from_str(&first.message_json).expect("message"));
    client
        .call_tool(call(&run, &first.tool_calls[0]))
        .await
        .expect("call");
    history.push(json!({"role": "tool", "content": [
        {"type": "tool_result", "id": "call_1", "content": {"bytes": 13}}
    ]}));
    let second = client
        .complete(ask(&run, json!(history)))
        .await
        .expect("complete")
        .into_inner();
    client
        .call_tool(call(&run, &second.tool_calls[0]))
        .await
        .expect_err("nobody answered");

    let mut bare = tetherd::connect(&served.socket).await.expect("connect");
    let halted = bare
        .steer(tetherd::as_operator(note(&run, "too late"), &operator))
        .await
        .expect_err("halted");
    assert_eq!(halted.code(), Code::FailedPrecondition);
    assert!(halted.message().contains("is not running"), "{halted}");

    // Resumed, the daemon makes the run's calls with its plain loop, which
    // asks for no notes. The run is going again, waiting on its ask, and
    // is still not steered.
    let request = ResumeRequest {
        run_id: run.run_id.clone(),
        answer: None,
    };
    client
        .resume(tetherd::as_operator(request, &operator))
        .await
        .expect("resume");
    let carried = bare
        .steer(tetherd::as_operator(
            note(&run, "nobody would read this"),
            &operator,
        ))
        .await
        .expect_err("no agent");
    assert_eq!(carried.code(), Code::FailedPrecondition);
    assert!(
        carried.message().contains("carrying on after a resume"),
        "{carried}"
    );

    let events = events_in(&run.trace_path);
    assert!(events
        .iter()
        .all(|event| event["type"] != "steer.note" && event["data"]["server"] != "tether"));
    served.daemon.abort();
}

// ---------- forks ----------

/// What the agent is told, and then what the fork is: the last reply is
/// one the run itself never asks for.
const FORK_SCRIPT: &str = r#"{
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "notes.txt", "content": "from the sdk\n"}}],
    [{"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "text", "text": "Done."}],
    [{"type": "text", "text": "Went another way."}]
  ]
}"#;

#[tokio::test]
async fn fork_is_the_operators_and_the_daemon_carries_the_fork_on_to_its_end() {
    let (served, mut client) = serve(Duration::from_secs(30)).await;
    std::fs::write(served.path("script.json"), FORK_SCRIPT).expect("write script");
    std::fs::write(
        served.path("tether.toml"),
        "[[rule]]\nname = \"anything\"\naction = \"allow\"\n",
    )
    .expect("write policy");
    let operator = std::fs::read_to_string(operator_file(&served).await).expect("the token");

    // The parent, driven by its agent to the end: three steps.
    let run = client
        .create_run(create(&served))
        .await
        .expect("create")
        .into_inner();
    served.keys.hold(&run);
    let mut history = vec![user("Tidy up.")];
    for id in ["call_1", "call_2"] {
        let reply = client
            .complete(ask(&run, json!(history)))
            .await
            .expect("complete")
            .into_inner();
        history.push(serde_json::from_str(&reply.message_json).expect("message"));
        client
            .call_tool(call(&run, &reply.tool_calls[0]))
            .await
            .expect("call");
        history.push(json!({"role": "tool", "content": [
            {"type": "tool_result", "id": id, "content": {"ok": true}}
        ]}));
    }
    client
        .complete(ask(&run, json!(history)))
        .await
        .expect("complete");
    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: json!("Done.").to_string(),
    };
    client.finish(finish).await.expect("finish");
    let before = std::fs::read(&run.trace_path).expect("read parent");

    let fork = |step: u64| ForkRequest {
        run_id: run.run_id.clone(),
        step,
        note: "try it without the delete".into(),
        device: "test-device".into(),
        signature: vec![0xab, 0xcd],
        signature_alg: "ed25519".into(),
        ..ForkRequest::default()
    };
    // Forking is the operator's: a run's own tokens do not do it, and
    // neither does nobody.
    let refused = client.fork(fork(1)).await.expect_err("a run's token");
    assert_eq!(refused.code(), Code::PermissionDenied);
    let mut bare = tetherd::connect(&served.socket).await.expect("connect");
    let nobody = bare.fork(fork(1)).await.expect_err("no credential");
    assert_eq!(nobody.code(), Code::Unauthenticated);
    // A step the run does not have, and a run there is not.
    let no_step = bare
        .fork(tetherd::as_operator(fork(9), &operator))
        .await
        .expect_err("no step 9");
    assert_eq!(no_step.code(), Code::FailedPrecondition);
    assert!(no_step.message().contains("no step 9"), "{no_step}");
    let elsewhere = ForkRequest {
        run_id: "../elsewhere".into(),
        step: 1,
        ..ForkRequest::default()
    };
    let missing = bare
        .fork(tetherd::as_operator(elsewhere, &operator))
        .await
        .expect_err("no run");
    assert_eq!(missing.code(), Code::NotFound);
    assert_eq!(
        types(&run.trace_path).len(),
        before.iter().filter(|b| **b == b'\n').count()
    );

    // After step 1: the fork keeps the write and is asked what comes next.
    let child = bare
        .fork(tetherd::as_operator(fork(1), &operator))
        .await
        .expect("fork")
        .into_inner();
    assert_ne!(child.run_id, run.run_id);
    assert_eq!(child.parent_run_id, run.run_id);
    assert_eq!(child.parent_step, 1);
    assert!(child.live);
    assert_eq!(
        Path::new(&child.trace_path).parent(),
        Path::new(&run.trace_path).parent(),
        "beside its parent"
    );

    // The daemon carries it on with its plain loop, to the end.
    let listed_child = |runs: Vec<RunSummary>| {
        runs.into_iter()
            .find(|summary| summary.run_id == child.run_id)
            .expect("the fork is listed")
    };
    let mut summary = child.clone();
    for _ in 0..200 {
        let list = bare
            .list_runs(tetherd::as_operator(ListRunsRequest {}, &operator))
            .await
            .expect("list")
            .into_inner();
        summary = listed_child(list.runs);
        if !summary.live {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(summary.state(), RunState::Finished);
    assert_eq!(
        (summary.parent_run_id.as_str(), summary.parent_step),
        (run.run_id.as_str(), 1)
    );
    // And the parent is listed as no fork, and is as it was.
    let parent = listed(&mut client, &run).await;
    assert_eq!((parent.parent_run_id.as_str(), parent.parent_step), ("", 0));
    assert_eq!(std::fs::read(&run.trace_path).expect("read parent"), before);

    let events = events_in(&child.trace_path);
    assert_eq!(events[0]["type"], "run.created");
    assert_eq!(events[0]["data"]["parent"]["run_id"], run.run_id);
    assert_eq!(events[0]["data"]["parent"]["step"], 1);
    assert_eq!(events[1]["data"]["reason"], "forked");
    // Why it was made, and by which device, is on the note.
    let note = events
        .iter()
        .find(|event| event["type"] == "steer.note")
        .expect("the note");
    assert_eq!(note["data"]["text"], "try it without the delete");
    assert_eq!(note["data"]["by"], "link:test-device");
    assert_eq!(note["data"]["device"], "test-device");
    assert_eq!(note["data"]["signature"], "abcd");
    assert_eq!(note["data"]["signature_alg"], "ed25519");
    // The model was asked once, live, and its answer is the fork's outcome.
    let asked: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "model.request")
        .collect();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["step"], 2);
    assert_eq!(
        events.last().expect("last")["data"]["outcome"],
        "Went another way."
    );
    assert!(tether_trace::verify(&child.trace_path).is_ok());

    // Nobody reads a fork's notes: it cannot be steered.
    let steered = bare
        .steer(tetherd::as_operator(
            SteerRequest {
                run_id: child.run_id.clone(),
                text: "nobody would read this".into(),
                ..SteerRequest::default()
            },
            &operator,
        ))
        .await
        .expect_err("no agent");
    assert_eq!(steered.code(), Code::FailedPrecondition);

    // A run whose agent runs its own tools is not forked.
    let model_only = client
        .create_run(CreateRunRequest {
            model_only: true,
            ..create(&served)
        })
        .await
        .expect("create")
        .into_inner();
    let own_tools = ForkRequest {
        run_id: model_only.run_id.clone(),
        step: 1,
        ..ForkRequest::default()
    };
    let refused = bare
        .fork(tetherd::as_operator(own_tools, &operator))
        .await
        .expect_err("model-only");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(refused.message().contains("model-only"), "{refused}");
    served.daemon.abort();
}
