//! The whole path: a daemon, a relay, `tether-link` and a phone.
//!
//! The daemon serves in this process with no idle period, as `tetherd
//! --idle-secs 0` does. The relay is the stub in `relay_stub.rs`. The link
//! is the real binary, started as a person would start it: `tether-link
//! pair`, with the digits typed into its standard input, then `tether-link
//! serve`. The phone is the stub in `phone_stub.rs`.

#[path = "phone_stub.rs"]
mod phone_stub;
#[path = "relay_stub.rs"]
mod relay_stub;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use phone_stub::Phone;
use relay_stub::{Options, Relay};
use serde_json::{json, Value};
use tether_link::relay::{relay_frame, PushKind};
use tether_link::remote::{
    ask, error, marker, push, request, response, Ask, GetRun, GetStep, GetSteps, ListAsks,
    ListRuns, RunStateKind, RunSummary, SigningAlg, StepKind, Tail, WatchRuns,
};
use tether_link::signing::{answer_bytes, DeviceKey};
use tetherd::proto::tether_client::TetherClient;
use tetherd::proto::{CreateRunRequest, ModelRequest, Run, ToolCall, ToolCallRequest, ToolResult};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::task::JoinHandle;
use tonic::transport::Channel;
use tonic::{Response, Status};

const PHONE: &str = "phone-1";

/// The agent writes a note, then asks twice to remove it, then stops. The
/// second ask is for a resumed run, which does its step again.
const SCRIPT: &str = r#"{
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "notes.txt", "content": "from the sdk\n"}}],
    [{"type": "text", "text": "I will tidy up."},
     {"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "text", "text": "Left it alone."}]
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

/// A project with a daemon, a relay, and where the link keeps its files.
struct World {
    project: tempfile::TempDir,
    config: tempfile::TempDir,
    relay: Relay,
    client: TetherClient<Channel>,
    _daemon: JoinHandle<anyhow::Result<()>>,
}

impl World {
    async fn start(policy: &str) -> Self {
        let project = tempfile::tempdir().expect("tempdir");
        let config = tempfile::tempdir().expect("tempdir");
        let state = project.path().join(".tether");
        std::fs::create_dir_all(&state).expect("mkdir");
        std::fs::write(project.path().join("script.json"), SCRIPT).expect("script");
        std::fs::write(project.path().join("tether.toml"), policy).expect("policy");

        // No idle period: the daemon stays for the link, run or no run.
        let socket = state.join("tetherd.sock");
        let daemon = tokio::spawn({
            let socket = socket.clone();
            async move { tetherd::serve(&socket, Duration::ZERO).await }
        });
        let mut client = None;
        for _ in 0..200 {
            if let Ok(channel) = tetherd::channel(&socket).await {
                client = Some(TetherClient::new(channel));
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Self {
            project,
            config,
            relay: Relay::start().await,
            client: client.expect("a daemon"),
            _daemon: daemon,
        }
    }

    fn link(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tether-link"));
        command
            .arg("--config-dir")
            .arg(self.config.path())
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        command
    }

    /// `tether-link pair`: the phone scans what it prints, and `typed` is
    /// given the digits the phone shows and returns what the person types.
    async fn pair(
        &self,
        phone: &mut Phone,
        typed: impl FnOnce(&str) -> String,
    ) -> std::process::ExitStatus {
        let mut child = self
            .link(&["pair", "--relay", &self.relay.url])
            .spawn()
            .expect("tether-link pair");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let offer = loop {
            let line = lines.next_line().await.expect("read").expect("an offer");
            if line.starts_with("tether://pair#") {
                break line;
            }
        };
        let digits = phone.scan(&offer).await;
        assert_eq!(digits.len(), 6);
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(format!("{}\n", typed(&digits)).as_bytes())
            .await
            .expect("type the digits");
        tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await
            .expect("pair ends")
            .expect("wait")
    }

    /// `tether-link serve`, once it has reached the relay.
    async fn serve(&self) -> (Child, tokio::io::Lines<BufReader<ChildStdout>>) {
        let project = self.project.path().to_string_lossy().into_owned();
        let mut child = self
            .link(&["serve", "--project", &project])
            .spawn()
            .expect("tether-link serve");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
                .await
                .expect("serve says something")
                .expect("read")
                .expect("serve is running");
            if line.contains("connected to the relay") {
                break;
            }
        }
        (child, lines)
    }

    fn path(&self, name: &str) -> String {
        self.project
            .path()
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    async fn create_run(&mut self) -> Run {
        let request = CreateRunRequest {
            policy_path: self.path("tether.toml"),
            provider: "fake".into(),
            script_path: self.path("script.json"),
            dir: self.path(".tether"),
            ..CreateRunRequest::default()
        };
        self.client
            .create_run(request)
            .await
            .expect("create")
            .into_inner()
    }

    /// One model call of the agent's.
    async fn complete(&mut self, run: &Run, history: &Value) -> tetherd::proto::ModelResponse {
        let request = ModelRequest {
            run_id: run.run_id.clone(),
            model: "fake-1".into(),
            messages_json: history.to_string(),
            tools: run.tools.iter().map(|tool| tool.name.clone()).collect(),
            params_json: String::new(),
        };
        self.client
            .complete(tetherd::for_run(request, &run.token))
            .await
            .expect("complete")
            .into_inner()
    }

    /// One tool call of the agent's, in the background: it waits on an ask.
    fn call(&self, run: &Run, call: &ToolCall) -> JoinHandle<Result<Response<ToolResult>, Status>> {
        let mut client = self.client.clone();
        let request = ToolCallRequest {
            run_id: run.run_id.clone(),
            call: Some(call.clone()),
        };
        let token = run.token.clone();
        tokio::spawn(async move { client.call_tool(tetherd::for_run(request, &token)).await })
    }

    /// The agent up to its `rm`, which the policy asks about. Returns the
    /// run and the call that is waiting.
    async fn run_to_the_ask(&mut self) -> (Run, JoinHandle<Result<Response<ToolResult>, Status>>) {
        let run = self.create_run().await;
        let mut history =
            vec![json!({"role": "user", "content": [{"type": "text", "text": "Tidy up."}]})];
        let first = self.complete(&run, &json!(history)).await;
        history.push(serde_json::from_str(&first.message_json).expect("message"));
        self.call(&run, &first.tool_calls[0])
            .await
            .expect("join")
            .expect("the write is allowed");
        history.push(json!({"role": "tool", "content": [
            {"type": "tool_result", "id": "call_1", "content": {"bytes": 13}}
        ]}));
        let second = self.complete(&run, &json!(history)).await;
        let waiting = self.call(&run, &second.tool_calls[0]);
        (run, waiting)
    }
}

fn events(trace: &str) -> Vec<Value> {
    std::fs::read_to_string(trace)
        .expect("read trace")
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["type"] == kind)
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The P-256 public key of the vectors file, which is the phone stub's.
fn vectors_public_key() -> Vec<u8> {
    let path = format!(
        "{}/../../proto/remote-vectors.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let file: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("vectors")).expect("json");
    let text = file["keys"]["ECDSA_P256_SHA256"]["public_key"]
        .as_str()
        .expect("key");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

/// A paired phone in a session, watching, with a run stopped at its ask.
struct AtAnAsk {
    world: World,
    phone: Phone,
    run: Run,
    waiting: JoinHandle<Result<Response<ToolResult>, Status>>,
    ask: Ask,
    _serve: Child,
}

async fn at_an_ask() -> AtAnAsk {
    at_an_ask_as(tether_link::remote::PROTOCOL_VERSION).await
}

/// As [`at_an_ask`], with a phone that says it speaks `protocol_version`.
async fn at_an_ask_as(protocol_version: &str) -> AtAnAsk {
    let mut world = World::start(POLICY).await;
    let mut phone = Phone::new(PHONE);
    phone.protocol_version = protocol_version.to_owned();
    let status = world.pair(&mut phone, |digits| digits.to_owned()).await;
    assert!(status.success(), "pairing with the right digits");
    assert!(phone.pair_result().await.accepted);
    phone.disconnect().await;

    let (serve, _) = world.serve().await;
    phone.open_session(&world.relay.url).await;
    let watching = phone
        .request(request::Kind::WatchRuns(WatchRuns::default()))
        .await;
    assert!(matches!(watching, response::Kind::Empty(_)), "{watching:?}");

    let (run, waiting) = world.run_to_the_ask().await;
    let run_id = run.run_id.clone();
    let ask = phone
        .push_where(|push| match push {
            push::Kind::Ask(ask) if ask.run_id == run_id => Some(ask.clone()),
            _ => None,
        })
        .await;
    AtAnAsk {
        world,
        phone,
        run,
        waiting,
        ask,
        _serve: serve,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_pairs_by_typing_the_code_watches_a_run_and_answers_its_ask() {
    let mut world = World::start(POLICY).await;
    let mut phone = Phone::new(PHONE);

    // ---- pair: the phone scans, the person types the phone's digits ----
    let status = world.pair(&mut phone, |digits| digits.to_owned()).await;
    assert!(status.success());
    let result = phone.pair_result().await;
    assert!(result.accepted, "{}", result.reason);
    assert!(world.relay.is_paired(&phone.link_id, PHONE));
    let store = tether_link::store::Store::open(world.config.path()).expect("store");
    let devices = store.devices().expect("devices");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, PHONE);
    assert_eq!(devices[0].name, "Test phone");
    assert_eq!(devices[0].alg(), SigningAlg::EcdsaP256Sha256);
    assert_eq!(devices[0].signing_public_key, vectors_public_key());
    let identity = store.identity().expect("read").expect("an identity");
    assert_eq!(identity.device_id, phone.link_id);
    assert_eq!(identity.relay_url, world.relay.url);
    assert!(
        identity.link_token.starts_with("link-token"),
        "the relay's token is kept"
    );
    phone.disconnect().await;

    // ---- serve, and a session ----
    let (_serve, _) = world.serve().await;
    let hello = phone.open_session(&world.relay.url).await;
    assert_eq!(
        hello.protocol_version,
        tether_link::remote::PROTOCOL_VERSION
    );
    assert_eq!(hello.projects.len(), 1);
    let project = &hello.projects[0];
    let dir_name = world
        .project
        .path()
        .file_name()
        .expect("name")
        .to_string_lossy();
    assert_eq!(project.name, dir_name);
    assert!((hello.server_time_unix - unix_now()).abs() < 60);

    let watching = phone
        .request(request::Kind::WatchRuns(WatchRuns::default()))
        .await;
    assert!(matches!(watching, response::Kind::Empty(_)));
    match phone
        .request(request::Kind::ListRuns(ListRuns::default()))
        .await
    {
        response::Kind::RunList(list) => assert!(list.runs.is_empty()),
        other => panic!("{other:?}"),
    }

    // ---- a run appears, and is tailed ----
    let (run, waiting) = world.run_to_the_ask().await;
    let run_id = run.run_id.clone();
    let seen = phone
        .push_where(|push| match push {
            push::Kind::Run(summary) if summary.run_id == run_id => Some(summary.clone()),
            _ => None,
        })
        .await;
    assert_eq!(seen.project_id, project.id);
    assert_eq!(seen.agent, "main");

    // The ask reaches the phone unasked, with a nonce to answer with.
    let asked = phone
        .push_where(|push| match push {
            push::Kind::Ask(ask) if ask.run_id == run_id => Some(ask.clone()),
            _ => None,
        })
        .await;
    assert_eq!(asked.status(), ask::Status::Open);
    assert_eq!(
        (asked.tool.as_str(), asked.server.as_str()),
        ("exec", "sandbox")
    );
    assert_eq!(asked.rule, "no-rm");
    assert_eq!(asked.on_timeout, "halt");
    assert_eq!(asked.nonce.len(), 16);
    let arguments: Value = serde_json::from_str(&asked.args_json).expect("arguments");
    assert_eq!(arguments, json!({"argv": ["rm", "notes.txt"]}));
    let blast = asked.blast.clone().expect("a blast radius");
    assert_eq!(blast.touches, ["notes.txt"]);
    assert!(blast.estimate);

    let tail = phone
        .request(request::Kind::Tail(Tail {
            run_id: run_id.clone(),
            from_seq: 0,
            max_steps: 0,
        }))
        .await;
    let response::Kind::TailAck(tail) = tail else {
        panic!("{tail:?}");
    };
    assert_eq!(tail.first_step, 1);
    assert_eq!(tail.steps.len(), 2);
    assert_eq!(tail.steps[0].title, "Edit notes.txt");
    assert_eq!(tail.steps[1].title, "Run rm notes.txt");
    assert_eq!(tail.steps[1].kind(), StepKind::Run);
    assert_eq!(tail.steps[1].also().collect::<Vec<_>>(), [StepKind::Ask]);
    assert_eq!(tail.steps[1].detail, "I will tidy up.");
    // The tail brings the run's waiting ask again, with a newer nonce.
    let again = phone
        .push_where(|push| match push {
            push::Kind::Ask(ask) => Some(ask.clone()),
            _ => None,
        })
        .await;
    assert_eq!(again.subject_seq, asked.subject_seq);
    assert_ne!(again.nonce, asked.nonce);

    // And the list of asks has it, newer still.
    let listed = phone
        .request(request::Kind::ListAsks(ListAsks::default()))
        .await;
    let response::Kind::Asks(listed) = listed else {
        panic!("{listed:?}");
    };
    assert_eq!(listed.asks.len(), 1);
    let current = &listed.asks[0];
    assert_ne!(current.nonce, again.nonce);

    // ---- the answer: signed with the P-256 test key ----
    // An older delivery's nonce no longer verifies: the newest wins.
    let stale = phone.answer(
        &run_id,
        asked.subject_seq,
        false,
        "keep the notes",
        &asked.nonce,
    );
    match phone.request(request::Kind::Answer(stale)).await {
        response::Kind::Error(e) => assert_eq!(e.code(), error::Code::Unauthorized),
        other => panic!("{other:?}"),
    }
    let answer = phone.answer(
        &run_id,
        asked.subject_seq,
        false,
        "keep the notes",
        &current.nonce,
    );
    let answered = phone.request(request::Kind::Answer(answer.clone())).await;
    assert!(matches!(answered, response::Kind::Empty(_)), "{answered:?}");

    // The agent's call comes back refused, with who and why.
    let result = waiting
        .await
        .expect("join")
        .expect("the call returns")
        .into_inner();
    assert!(result.is_error);
    assert!(
        result
            .content_json
            .contains("denied by link:phone-1: keep the notes"),
        "{}",
        result.content_json
    );

    // ---- the trace says which device, and can prove it ----
    let events = events(&run.trace_path);
    let answers = of_type(&events, "policy.answer");
    assert_eq!(answers.len(), 1);
    assert_eq!(
        answers[0]["data"],
        json!({
            "subject": asked.subject_seq,
            "answered_by": "link:phone-1",
            "allow": false,
            "device": PHONE,
            "signature": hex(&answer.signature),
            "signature_alg": "ecdsa_p256_sha256",
            "note": "keep the notes",
        })
    );
    // From the event alone and the device's public key: the nonce is not in
    // the trace, so the answer is rebuilt with the one the phone used.
    let key = vectors_public_key();
    let key = DeviceKey {
        alg: SigningAlg::EcdsaP256Sha256,
        public_key: &key,
    };
    assert_eq!(
        key.verify(&answer_bytes(&answer), &answer.signature),
        Ok(())
    );

    // The phone is told the ask is answered, and by whom.
    let done = phone
        .push_where(|push| match push {
            push::Kind::Ask(ask) if ask.status() == ask::Status::Answered => Some(ask.clone()),
            _ => None,
        })
        .await;
    assert_eq!(done.answered_by, "link:phone-1");
    assert!(done.nonce.is_empty(), "nothing left to answer with");

    // The step's detail has the call, the decision and the refusal. The
    // link follows the trace a little behind the daemon, so the refusal,
    // which is written after the answer, may be a moment in coming.
    let asked_at = tokio::time::Instant::now();
    let detail = loop {
        let detail = phone
            .request(request::Kind::GetStep(GetStep {
                run_id: run_id.clone(),
                step: 2,
            }))
            .await;
        let response::Kind::Step(detail) = detail else {
            panic!("{detail:?}");
        };
        let refused = detail.tools.first().is_some_and(|tool| tool.is_error);
        if refused || asked_at.elapsed() > Duration::from_secs(5) {
            break detail;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(detail.model_text, "I will tidy up.");
    assert_eq!(detail.tools.len(), 1);
    assert_eq!(detail.tools[0].decision, "ask");
    assert!(detail.tools[0].is_error);
    assert_eq!(detail.summary.expect("summary").denied, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ask_that_ran_out_is_answered_by_resuming_the_run() {
    // One second to answer, then the run halts.
    let policy = format!("[budget]\nask_timeout_secs = 1\n{POLICY}");
    let mut world = World::start(&policy).await;
    let mut phone = Phone::new(PHONE);
    assert!(world
        .pair(&mut phone, |digits| digits.to_owned())
        .await
        .success());
    assert!(phone.pair_result().await.accepted);
    phone.disconnect().await;
    let (_serve, _) = world.serve().await;
    phone.open_session(&world.relay.url).await;
    phone
        .request(request::Kind::WatchRuns(WatchRuns::default()))
        .await;

    let (run, waiting) = world.run_to_the_ask().await;
    let run_id = run.run_id.clone();
    // Nobody answers.
    let halted = waiting.await.expect("join").expect_err("nobody answered");
    assert!(halted.message().contains("ask unanswered"), "{halted}");

    // The phone sees the run halt: the summary first, then the ask.
    let summary = phone
        .push_where(|push| match push {
            push::Kind::Run(run) if run.state() == RunStateKind::Halted => Some(run.clone()),
            _ => None,
        })
        .await;
    assert!(summary.resumable);
    assert_eq!(summary.pending_asks, 1);

    // The phone is told the ask ran out, and is still given a nonce for it.
    let expired = phone
        .push_where(|push| match push {
            push::Kind::Ask(ask) if ask.status() == ask::Status::Expired => Some(ask.clone()),
            _ => None,
        })
        .await;
    assert_eq!(expired.run_id, run_id);
    assert_eq!(expired.nonce.len(), 16);
    // It stays listed, expired, on the halted run.
    let listed = phone
        .request(request::Kind::ListAsks(ListAsks::default()))
        .await;
    let response::Kind::Asks(listed) = listed else {
        panic!("{listed:?}");
    };
    assert_eq!(listed.asks.len(), 1);
    let current = listed.asks[0].clone();
    assert_eq!(current.status(), ask::Status::Expired);

    // An answer alone is too late, and says what to do instead.
    let late = phone.answer(
        &run_id,
        current.subject_seq,
        false,
        "keep the notes",
        &current.nonce,
    );
    match phone.request(request::Kind::Answer(late.clone())).await {
        response::Kind::Error(e) => assert_eq!(e.code(), error::Code::Expired, "{}", e.message),
        other => panic!("{other:?}"),
    }

    // Resume, carrying the answer.
    let before = events(&run.trace_path).len();
    let resume = phone.resume(&run_id, Some(late.clone()), unix_now());
    let resumed = phone.request(request::Kind::Resume(resume.clone())).await;
    let response::Kind::Resumed(resumed) = resumed else {
        panic!("{resumed:?}");
    };
    assert_eq!(resumed.run_id, run_id);
    assert_eq!(resumed.state(), RunStateKind::Running);
    assert_eq!(resumed.state_reason, "resumed");

    // The run continues to its end without its agent.
    let events = loop {
        let events = events(&run.trace_path);
        if events
            .last()
            .is_some_and(|last| last["type"] == "run.finished")
        {
            break events;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let after = &events[before..];
    assert_eq!(after[0]["type"], "run.state");
    assert_eq!(
        after[0]["data"],
        json!({"state": "running", "reason": "resumed"})
    );
    let answers = of_type(after, "policy.answer");
    assert_eq!(answers.len(), 1);
    let data = &answers[0]["data"];
    assert_eq!(data["answered_by"], "link:phone-1");
    assert_eq!(data["device"], PHONE);
    assert_eq!(data["allow"], false);
    assert_eq!(data["note"], "keep the notes");
    assert_eq!(data["signature"], hex(&late.signature));
    assert_eq!(data["signature_alg"], "ecdsa_p256_sha256");
    assert_eq!(
        events.last().expect("last")["data"]["outcome"],
        "Left it alone."
    );

    // The phone sees it finish.
    phone
        .push_where(|push| match push {
            push::Kind::Run(run) if run.state() == RunStateKind::Finished => Some(()),
            _ => None,
        })
        .await;

    // The same resume again is a replay; a new one finds nothing halted.
    match phone.request(request::Kind::Resume(resume)).await {
        response::Kind::Error(e) => assert_eq!(e.code(), error::Code::Unauthorized),
        other => panic!("{other:?}"),
    }
    let fresh = phone.resume(&run_id, None, unix_now());
    match phone.request(request::Kind::Resume(fresh)).await {
        response::Kind::Error(e) => assert_eq!(e.code(), error::Code::NotHalted, "{}", e.message),
        other => panic!("{other:?}"),
    }
    // And a resume stamped an hour ago is refused whatever it says.
    let old = phone.resume(&run_id, None, unix_now() - 3600);
    match phone.request(request::Kind::Resume(old)).await {
        response::Kind::Error(e) => assert_eq!(e.code(), error::Code::Unauthorized),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_answer_is_unauthorized_and_changes_nothing() {
    let AtAnAsk {
        world: _world,
        mut phone,
        run,
        waiting,
        ask,
        _serve,
    } = at_an_ask().await;

    let answer = phone.answer(&run.run_id, ask.subject_seq, true, "", &ask.nonce);
    let first = phone.request(request::Kind::Answer(answer.clone())).await;
    assert!(matches!(first, response::Kind::Empty(_)), "{first:?}");
    waiting.await.expect("join").expect("the call was allowed");
    let before = events(&run.trace_path);
    assert_eq!(of_type(&before, "policy.answer").len(), 1);

    // The very same bytes again.
    match phone.request(request::Kind::Answer(answer.clone())).await {
        response::Kind::Error(e) => {
            assert_eq!(e.code(), error::Code::Unauthorized);
            // The phone is not told why: that is in the link's log.
            assert_eq!(e.message, "answer refused");
        }
        other => panic!("{other:?}"),
    }
    // The same answer turned into a deny: the signature no longer holds,
    // and the nonce is spent besides.
    let mut flipped = answer.clone();
    flipped.allow = false;
    match phone.request(request::Kind::Answer(flipped)).await {
        response::Kind::Error(e) => assert_eq!(e.code(), error::Code::Unauthorized),
        other => panic!("{other:?}"),
    }
    // An answer signed for a device this session is not.
    let mut other_device = answer.clone();
    other_device.device_id = "phone-2".into();
    match phone.request(request::Kind::Answer(other_device)).await {
        response::Kind::Error(e) => assert_eq!(e.code(), error::Code::Unauthorized),
        other => panic!("{other:?}"),
    }

    let after = events(&run.trace_path);
    assert_eq!(
        of_type(&after, "policy.answer").len(),
        1,
        "one answer, the first"
    );
    assert_eq!(of_type(&after, "policy.answer")[0]["data"]["allow"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wrong_digits_pair_nothing() {
    let world = World::start(POLICY).await;
    let mut phone = Phone::new(PHONE);
    // One digit off.
    let status = world
        .pair(&mut phone, |digits| {
            let last = digits.as_bytes()[5];
            let other = if last == b'9' {
                '0'
            } else {
                (last + 1) as char
            };
            format!("{}{other}", &digits[..5])
        })
        .await;
    assert!(!status.success(), "pair fails");
    let result = phone.pair_result().await;
    assert!(!result.accepted);
    assert_eq!(result.reason, "the code did not match");

    let store = tether_link::store::Store::open(world.config.path()).expect("store");
    assert!(store.devices().expect("devices").is_empty());
    assert!(!world.relay.is_paired(&phone.link_id, PHONE));
    // With nobody paired there is nothing to serve.
    let serve = world
        .link(&["serve"])
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("serve");
    assert!(!serve.status.success());
    assert!(String::from_utf8_lossy(&serve.stderr).contains("tether-link pair"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_is_away_gets_a_sealed_push_and_a_revoked_one_is_dropped() {
    let mut world = World::start(POLICY).await;
    let mut phone = Phone::new(PHONE);
    assert!(world
        .pair(&mut phone, |digits| digits.to_owned())
        .await
        .success());
    assert!(phone.pair_result().await.accepted);
    phone.disconnect().await;
    let (_serve, _) = world.serve().await;

    // The phone is not connected when the ask is raised.
    let (run, _waiting) = world.run_to_the_ask().await;
    let notify = loop {
        let asks: Vec<_> = world
            .relay
            .notifies()
            .into_iter()
            .filter(|notify| notify.kind() == PushKind::Ask)
            .collect();
        if let Some(notify) = asks.into_iter().next() {
            break notify;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(notify.to_device, PHONE);
    // What the relay holds says which kind and which collapse key, and
    // nothing of the run's content.
    assert!(notify.collapse_key.starts_with(&run.run_id));
    for word in ["rm", "notes.txt", "exec"] {
        assert!(
            !notify
                .sealed
                .windows(word.len())
                .any(|window| window == word.as_bytes()),
            "{word} is readable by the relay"
        );
    }
    // The phone opens it with its push key.
    let opened = tether_link::push::open(&phone.push_private, PushKind::Ask, &notify.sealed)
        .expect("the phone opens its push");
    assert_eq!(opened.counter, 1);
    assert!((opened.sent_at_unix - unix_now()).abs() < 60);
    match opened.kind {
        Some(tether_link::remote::sealed_push::Kind::Ask(ask)) => {
            assert_eq!(ask.run_id, run.run_id);
            assert_eq!(ask.tool, "exec");
        }
        other => panic!("{other:?}"),
    }

    // It comes back, and finds the ask waiting with a nonce.
    phone.open_session(&world.relay.url).await;
    let listed = phone
        .request(request::Kind::ListAsks(ListAsks::default()))
        .await;
    let response::Kind::Asks(listed) = listed else {
        panic!("{listed:?}");
    };
    assert_eq!(listed.asks.len(), 1);
    assert_eq!(listed.asks[0].status(), ask::Status::Open);

    // Revoked from another terminal while `serve` runs.
    let revoke = world
        .link(&["devices", "revoke", PHONE])
        .output()
        .await
        .expect("revoke");
    assert!(revoke.status.success());
    let link_id = phone.link_id.clone();
    for _ in 0..200 {
        if world
            .relay
            .unpaired()
            .contains(&(link_id.clone(), PHONE.to_owned()))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        world
            .relay
            .unpaired()
            .contains(&(link_id, PHONE.to_owned())),
        "serve tells the relay to stop routing to a revoked device"
    );
    // The relay passes it on to the phone, which is connected: the link is
    // gone for it, not merely offline.
    let told = loop {
        if let relay_frame::Kind::Peer(peer) = phone.told_by_relay().await {
            break peer;
        }
    };
    assert_eq!(told.device_id, phone.link_id);
    assert!(told.unpaired);
    assert!(!told.online);
    let listing = world.link(&["devices"]).output().await.expect("devices");
    assert!(String::from_utf8_lossy(&listing.stdout).contains("No device is paired"));
}

impl World {
    /// What `tether-link devices` prints.
    async fn devices(&self) -> String {
        let listing = self.link(&["devices"]).output().await.expect("devices");
        assert!(listing.status.success());
        String::from_utf8_lossy(&listing.stdout).into_owned()
    }

    /// Waits for `tether-link devices` to list the phone as unpaired.
    async fn listed_as_unpaired(&self) -> String {
        for _ in 0..200 {
            let listing = self.devices().await;
            if listing.contains("  unpaired 20") {
                return listing;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("never listed as unpaired: {}", self.devices().await);
    }

    /// The phone's record in `devices.json`.
    fn record(&self) -> Value {
        let text =
            std::fs::read_to_string(self.config.path().join("devices.json")).expect("devices.json");
        let file: Value = serde_json::from_str(&text).expect("JSON");
        file["devices"]
            .as_array()
            .expect("devices")
            .iter()
            .find(|device| device["device_id"] == PHONE)
            .expect("the phone's record")
            .clone()
    }

    /// A phone paired through this world's relay, and not connected.
    async fn paired_phone(&self) -> Phone {
        let mut phone = Phone::new(PHONE);
        let status = self.pair(&mut phone, |digits| digits.to_owned()).await;
        assert!(status.success());
        assert!(phone.pair_result().await.accepted);
        phone.disconnect().await;
        phone
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_the_relay_limits_is_ended_and_the_next_one_works() {
    let world = World::start(POLICY).await;
    let mut phone = world.paired_phone().await;
    let (_serve, _) = world.serve().await;
    phone.open_session(&world.relay.url).await;
    let list = || request::Kind::ListRuns(ListRuns::default());
    let listed = phone.request(list()).await;
    assert!(matches!(listed, response::Kind::RunList(_)), "{listed:?}");

    // The relay drops the link's next envelope, the answer to this, and
    // says `RATE_LIMITED`. Noise counts messages, so the session is over.
    world.relay.limit_next_envelope(&phone.link_id);
    phone.ask(list()).await;
    assert!(phone.hears_nothing_for(Duration::from_secs(1)).await);
    // The link knows it: it does not answer in a session that would not
    // open, and waits for the phone to start another.
    phone.ask(list()).await;
    assert!(phone.hears_nothing_for(Duration::from_secs(1)).await);

    phone.open_session(&world.relay.url).await;
    let listed = phone.request(list()).await;
    assert!(matches!(listed, response::Kind::RunList(_)), "{listed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_unpairs_is_marked_and_its_record_is_kept() {
    let mut world = World::start(POLICY).await;
    let mut phone = world.paired_phone().await;
    let before = world.record();
    let (_serve, mut lines) = world.serve().await;
    phone.open_session(&world.relay.url).await;

    // From the phone's side this time. The relay tells the link at once.
    phone.unpair().await;
    let listing = world.listed_as_unpaired().await;
    assert!(listing.contains(PHONE), "{listing}");
    assert!(listing.contains("pair it again"), "{listing}");
    // The person at the terminal is told.
    let said = loop {
        let line = tokio::time::timeout(Duration::from_secs(20), lines.next_line())
            .await
            .expect("serve says so")
            .expect("read")
            .expect("serve is running");
        if line.contains("no longer paired") {
            break line;
        }
    };
    assert!(said.contains(PHONE), "{said}");

    // Nothing was deleted: the record, keys and all, is what it was.
    assert_eq!(world.record(), before);
    assert_eq!(before["static_public_key"].as_str().map(str::len), Some(64));

    // And no push is sent to it: an ask is raised, and the relay is asked
    // for nothing.
    let (_run, _waiting) = world.run_to_the_ask().await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(world.relay.notifies().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_push_the_relay_refuses_as_not_paired_marks_the_device() {
    let mut world = World::start(POLICY).await;
    let phone = world.paired_phone().await;
    let (_serve, _) = world.serve().await;
    assert!(!world.devices().await.contains("unpaired"));

    // The relay loses the pairing and tells nobody. The link finds out
    // when its next push for the phone is refused.
    world.relay.forget(&phone.link_id, PHONE);
    let (_run, _waiting) = world.run_to_the_ask().await;
    world.listed_as_unpaired().await;
    assert!(world.relay.notifies().is_empty(), "refused, so not kept");
    assert_eq!(world.record()["device_id"], PHONE);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_the_relay_does_not_list_at_hello_is_marked() {
    let world = World::start(POLICY).await;
    let _phone = world.paired_phone().await;

    // Another relay, which has never heard of the pairing: what a relay
    // that was unpaired while the link was away answers hello with.
    let other = Relay::start().await;
    let project = world.project.path().to_string_lossy().into_owned();
    let _serve = world
        .link(&["serve", "--project", &project, "--relay", &other.url])
        .spawn()
        .expect("tether-link serve");
    world.listed_as_unpaired().await;
    assert_eq!(world.record()["device_id"], PHONE);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mark_comes_off_when_the_relay_lists_the_device_again() {
    let world = World::start(POLICY).await;
    let mut phone = world.paired_phone().await;
    let before = world.record();

    // Marked, by a relay that does not list the phone at hello: a relay
    // that has lost the pairing for a while looks like this.
    let other = Relay::start().await;
    let project = world.project.path().to_string_lossy().into_owned();
    let mut away = world
        .link(&["serve", "--project", &project, "--relay", &other.url])
        .spawn()
        .expect("tether-link serve");
    world.listed_as_unpaired().await;
    away.kill().await.expect("stop serve");

    // The relay the pairing was made through lists it. The mark is gone,
    // the record is the one from pairing, and the person is told.
    let (_serve, mut lines) = world.serve().await;
    let said = loop {
        let line = tokio::time::timeout(Duration::from_secs(20), lines.next_line())
            .await
            .expect("serve says so")
            .expect("read")
            .expect("serve is running");
        if line.contains("paired at the relay again") {
            break line;
        }
    };
    assert!(said.contains(PHONE), "{said}");
    let listing = world.devices().await;
    assert!(listing.contains(PHONE), "{listing}");
    assert!(!listing.contains("unpaired"), "{listing}");
    assert_eq!(world.record(), before);

    // And the session works: a handshake against the stored keys, hello,
    // and a request answered.
    phone.open_session(&world.relay.url).await;
    let listed = phone
        .request(request::Kind::ListRuns(ListRuns::default()))
        .await;
    assert!(matches!(listed, response::Kind::RunList(_)), "{listed:?}");
}

/// A relay that says it speaks `version`.
async fn relay_of_version(version: &str, check_version: bool) -> Relay {
    let options = Options {
        version: version.to_owned(),
        check_version,
        ..Options::default()
    };
    Relay::start_with(options).await.expect("bind")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_of_another_major_version_is_left_with_a_word_to_update() {
    let world = World::start(POLICY).await;
    let _phone = world.paired_phone().await;
    let project = world.project.path().to_string_lossy().into_owned();

    // One that refuses the link, and one that lets it in and says what it
    // speaks: the link's own check. Either way `serve` stops and does not
    // try again, since trying again changes nothing.
    for check_version in [true, false] {
        let relay = relay_of_version("1.0.0", check_version).await;
        let serve = world
            .link(&["serve", "--project", &project, "--relay", &relay.url])
            .stderr(Stdio::piped())
            .output();
        let output = tokio::time::timeout(Duration::from_secs(30), serve)
            .await
            .expect("serve ends")
            .expect("serve");
        assert!(!output.status.success(), "check_version {check_version}");
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("update tether-link"), "{said}");
        assert!(said.contains("1.0.0"), "{said}");
        assert!(
            said.contains(tether_link::relay::PROTOCOL_VERSION),
            "{said}"
        );

        let pair = world
            .link(&["pair", "--relay", &relay.url])
            .stderr(Stdio::piped())
            .output()
            .await
            .expect("pair");
        assert!(!pair.status.success());
        let said = String::from_utf8_lossy(&pair.stderr);
        assert!(said.contains("update tether-link"), "{said}");
    }
    // Nothing was taken from the phone over it.
    assert!(!world.devices().await.contains("unpaired"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_of_another_minor_version_is_served() {
    // Only the first number is compared: a relay ahead or behind in the
    // others is the same protocol.
    let world = World::start(POLICY).await;
    for version in ["0.9.0", "0.1.1"] {
        let relay = relay_of_version(version, true).await;
        let mut phone = Phone::new(PHONE);
        let mut child = world
            .link(&["pair", "--relay", &relay.url])
            .spawn()
            .expect("tether-link pair");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let offer = loop {
            let line = lines.next_line().await.expect("read").expect("an offer");
            if line.starts_with("tether://pair#") {
                break line;
            }
        };
        // It got as far as an offer, and the phone as far as the digits.
        assert_eq!(phone.scan(&offer).await.len(), 6, "{version}");
        child.kill().await.expect("stop");
    }
}

/// The path is only ever used through `World`.
#[allow(dead_code)]
fn unused(_: &Path) -> PathBuf {
    PathBuf::new()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_is_listed_to_the_phone_with_the_run_and_the_step_it_came_from() {
    // Nothing asks: the run and its fork both go to their ends.
    let policy = "[[rule]]\nname = \"anything\"\naction = \"allow\"\n";
    let mut world = World::start(policy).await;
    let mut phone = Phone::new(PHONE);
    let status = world.pair(&mut phone, |digits| digits.to_owned()).await;
    assert!(status.success(), "pairing with the right digits");
    assert!(phone.pair_result().await.accepted);
    phone.disconnect().await;
    let (_serve, _) = world.serve().await;
    phone.open_session(&world.relay.url).await;

    // The parent: a write, the `rm`, and done. Two of the four replies.
    let run = world.create_run().await;
    let mut history =
        vec![json!({"role": "user", "content": [{"type": "text", "text": "Tidy up."}]})];
    for id in ["call_1", "call_2"] {
        let reply = world.complete(&run, &json!(history)).await;
        history.push(serde_json::from_str(&reply.message_json).expect("message"));
        world
            .call(&run, &reply.tool_calls[0])
            .await
            .expect("join")
            .expect("allowed");
        history.push(json!({"role": "tool", "content": [
            {"type": "tool_result", "id": id, "content": {"ok": true}}
        ]}));
    }
    let finish = tetherd::proto::FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: json!("Done.").to_string(),
    };
    world
        .client
        .finish(tetherd::for_run(finish, &run.token))
        .await
        .expect("finish");

    // Forked after step 1, by the operator. The daemon carries the fork on
    // with the two replies that are left.
    let operator = std::fs::read_to_string(
        world
            .project
            .path()
            .join(".tether")
            .join(tetherd::OPERATOR_FILE),
    )
    .expect("the operator credential");
    let fork = tetherd::proto::ForkRequest {
        run_id: run.run_id.clone(),
        step: 1,
        ..Default::default()
    };
    let child = world
        .client
        .fork(tetherd::as_operator(fork, &operator))
        .await
        .expect("fork")
        .into_inner();

    // The phone's list has both, and says of the fork where it came from.
    let mut listed = None;
    for _ in 0..200 {
        let runs = match phone
            .request(request::Kind::ListRuns(ListRuns::default()))
            .await
        {
            response::Kind::RunList(list) => list.runs,
            other => panic!("{other:?}"),
        };
        let fork = runs.iter().find(|summary| summary.run_id == child.run_id);
        if let Some(fork) = fork.filter(|fork| fork.state() == RunStateKind::Finished) {
            listed = Some((fork.clone(), runs.clone()));
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (fork, runs) = listed.expect("the fork is listed, finished");
    assert_eq!(fork.parent_run_id, run.run_id);
    assert_eq!(fork.parent_step, 1);
    let parent = runs
        .iter()
        .find(|summary| summary.run_id == run.run_id)
        .expect("the parent is listed");
    assert_eq!((parent.parent_run_id.as_str(), parent.parent_step), ("", 0));
}

// ---------- steering: remote.proto 0.3 ----------

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_from_a_0_2_phone_still_works() {
    // A phone built against remote.proto 0.2.1 says so in its Hello and
    // sends only what 0.2.1 had. The link is 0.3 and serves it as before.
    let AtAnAsk {
        world: _world,
        mut phone,
        run,
        waiting,
        ask,
        _serve,
    } = at_an_ask_as("0.2.1").await;
    assert_ne!(tether_link::remote::PROTOCOL_VERSION, "0.2.1");

    let answer = phone.answer(&run.run_id, ask.subject_seq, true, "", &ask.nonce);
    let answered = phone.request(request::Kind::Answer(answer.clone())).await;
    assert!(matches!(answered, response::Kind::Empty(_)), "{answered:?}");
    waiting.await.expect("join").expect("the call was allowed");
    let events = events(&run.trace_path);
    let recorded = of_type(&events, "policy.answer");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["data"]["allow"], true);
    assert_eq!(recorded[0]["data"]["device"], PHONE);
    assert_eq!(recorded[0]["data"]["signature"], hex(&answer.signature));
}

/// The run as the phone is told of it, once `ready` holds of it.
async fn run_when(
    phone: &mut Phone,
    run_id: &str,
    ready: impl Fn(&RunSummary) -> bool,
) -> RunSummary {
    let mut last = None;
    for _ in 0..200 {
        let get = GetRun {
            run_id: run_id.to_owned(),
        };
        if let response::Kind::Run(run) = phone.request(request::Kind::GetRun(get)).await {
            if ready(&run) {
                return run;
            }
            last = Some(run);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{run_id} never got there; last {last:?}");
}

/// Checks that `signature`, as a trace has it in hex, is the P-256 test
/// key's over `signed_bytes`: the device's, and of that request.
fn assert_signed(recorded: &Value, signed_bytes: &[u8]) {
    assert_eq!(recorded["device"], PHONE);
    assert_eq!(recorded["by"], format!("link:{PHONE}"));
    assert_eq!(recorded["signature_alg"], "ecdsa_p256_sha256");
    let text = recorded["signature"].as_str().expect("a signature");
    let signature: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect();
    let public = vectors_public_key();
    let key = DeviceKey {
        alg: SigningAlg::EcdsaP256Sha256,
        public_key: &public,
    };
    assert_eq!(key.verify(signed_bytes, &signature), Ok(()));
}

fn refused(answer: response::Kind, code: error::Code) -> String {
    match answer {
        response::Kind::Error(e) => {
            assert_eq!(e.code(), code, "{}", e.message);
            e.message
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_steers_amends_and_forks_and_the_trace_says_which_device() {
    // Nothing asks, and a dollar to spend.
    let policy = "[budget]\nmax_usd = 1.0\n\n[[rule]]\nname = \"anything\"\naction = \"allow\"\n";
    let mut world = World::start(policy).await;
    let mut phone = Phone::new(PHONE);
    let status = world.pair(&mut phone, |digits| digits.to_owned()).await;
    assert!(status.success(), "pairing with the right digits");
    assert!(phone.pair_result().await.accepted);
    phone.disconnect().await;
    let (_serve, _) = world.serve().await;
    let hello = phone.open_session(&world.relay.url).await;
    assert_eq!(hello.protocol_version, "0.5.0");

    // An agent that reads its notes, one step in.
    let request = CreateRunRequest {
        policy_path: world.path("tether.toml"),
        provider: "fake".into(),
        script_path: world.path("script.json"),
        dir: world.path(".tether"),
        steerable: true,
        ..CreateRunRequest::default()
    };
    let run = world
        .client
        .create_run(request)
        .await
        .expect("create")
        .into_inner();
    let mut history =
        vec![json!({"role": "user", "content": [{"type": "text", "text": "Tidy up."}]})];
    let first = world.complete(&run, &json!(history)).await;
    history.push(serde_json::from_str(&first.message_json).expect("message"));
    world
        .call(&run, &first.tool_calls[0])
        .await
        .expect("join")
        .expect("allowed");
    history.push(json!({"role": "tool", "content": [
        {"type": "tool_result", "id": "call_1", "content": {"ok": true}}
    ]}));
    let listed = run_when(&mut phone, &run.run_id, |run| run.steerable).await;
    // Its first step is not over until the agent comes back for the next.
    assert!(!listed.forkable, "still in its first step");
    assert_eq!(listed.budget.expect("a budget").usd_limit_micros, 1_000_000);

    // ---- a note, which the agent then reads ----
    let steer = phone.steer(&run.run_id, "leave notes.txt where it is", unix_now());
    let posted = match phone.request(request::Kind::Steer(steer.clone())).await {
        response::Kind::Steered(result) => result,
        other => panic!("{other:?}"),
    };
    assert!(posted.posted, "{posted:?}");
    assert!(!posted.note_id.is_empty());
    // The very same bytes again: refused, and the phone is not told why.
    let again = phone.request(request::Kind::Steer(steer.clone())).await;
    assert_eq!(refused(again, error::Code::Unauthorized), "steer refused");
    // And changed after it was signed.
    let mut edited = phone.steer(&run.run_id, "leave it", unix_now());
    edited.text = "delete everything".into();
    let forged = phone.request(request::Kind::Steer(edited)).await;
    refused(forged, error::Code::Unauthorized);

    let taken = world
        .client
        .take_steers(tetherd::for_run(
            tetherd::proto::RunRef {
                run_id: run.run_id.clone(),
            },
            &run.token,
        ))
        .await
        .expect("take")
        .into_inner();
    assert_eq!(taken.notes.len(), 1, "one note: the replays posted none");
    assert_eq!(taken.notes[0].text, "leave notes.txt where it is");
    assert_eq!(taken.notes[0].by, format!("link:{PHONE}"));
    assert_eq!(taken.notes[0].id, posted.note_id);

    // ---- the budget, raised from one dollar to two ----
    let amend = phone.amend(
        &run.run_id,
        "max_usd",
        2_000_000,
        "one more pass",
        unix_now(),
    );
    let amended = match phone
        .request(request::Kind::AmendBudget(amend.clone()))
        .await
    {
        response::Kind::Amended(result) => result,
        other => panic!("{other:?}"),
    };
    assert!(amended.amended, "{amended:?}");
    // A limit there is not, and a limit of nothing.
    let no_field = phone.amend(&run.run_id, "max_cats", 3, "", unix_now());
    let no_field = phone.request(request::Kind::AmendBudget(no_field)).await;
    refused(no_field, error::Code::FailedPrecondition);
    let zero = phone.amend(&run.run_id, "max_usd", 0, "", unix_now());
    let zero = phone.request(request::Kind::AmendBudget(zero)).await;
    refused(zero, error::Code::FailedPrecondition);

    let trace = events(&run.trace_path);
    let notes = of_type(&trace, "steer.note");
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["data"]["text"], "leave notes.txt where it is");
    assert_signed(
        &notes[0]["data"],
        &tether_link::signing::steer_bytes(&steer),
    );
    let read = of_type(&trace, "steer.read");
    assert_eq!(read[0]["data"]["ids"], json!([posted.note_id]));
    let amends = of_type(&trace, "budget.amend");
    assert_eq!(amends.len(), 1);
    assert_eq!(amends[0]["data"]["field"], "max_usd");
    assert_eq!(amends[0]["data"]["from"], 1.0);
    assert_eq!(amends[0]["data"]["to"], 2.0);
    assert_eq!(amends[0]["data"]["note"], "one more pass");
    assert_signed(
        &amends[0]["data"],
        &tether_link::signing::amend_bytes(&amend),
    );
    let raised = run_when(&mut phone, &run.run_id, |run| {
        run.budget
            .is_some_and(|budget| budget.usd_limit_micros == 2_000_000)
    })
    .await;
    assert!(raised.steerable);

    // ---- the agent goes on to its end ----
    let second = world.complete(&run, &json!(history)).await;
    world
        .call(&run, &second.tool_calls[0])
        .await
        .expect("join")
        .expect("allowed");
    let finish = tetherd::proto::FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: json!("Done.").to_string(),
    };
    world
        .client
        .finish(tetherd::for_run(finish, &run.token))
        .await
        .expect("finish");
    let over = run_when(&mut phone, &run.run_id, |run| {
        run.state() == RunStateKind::Finished
    })
    .await;
    assert!(!over.steerable, "nobody is reading");
    assert!(over.forkable);
    // A note to a run that is over is refused for what it is, not as a
    // forgery: the daemon's words reach the phone.
    let late = phone.steer(&run.run_id, "too late", unix_now());
    let late = phone.request(request::Kind::Steer(late)).await;
    let why = refused(late, error::Code::FailedPrecondition);
    assert!(why.contains("not running"), "{why}");

    // ---- a fork after step 1 ----
    let unsaid = phone.fork(&run.run_id, 1, "", unix_now());
    let unsaid = phone.request(request::Kind::Fork(unsaid)).await;
    let why = refused(unsaid, error::Code::FailedPrecondition);
    assert!(why.contains("says why"), "{why}");
    let no_step = phone.fork(&run.run_id, 9, "from nowhere", unix_now());
    let no_step = phone.request(request::Kind::Fork(no_step)).await;
    refused(no_step, error::Code::FailedPrecondition);

    let fork = phone.fork(&run.run_id, 1, "what if it had not been told", unix_now());
    let child = match phone.request(request::Kind::Fork(fork.clone())).await {
        response::Kind::Forked(child) => child,
        other => panic!("{other:?}"),
    };
    assert_ne!(child.run_id, run.run_id);
    assert_eq!(child.parent_run_id, run.run_id);
    assert_eq!(child.parent_step, 1);
    assert_eq!(child.project_id, over.project_id);
    let replayed = phone.request(request::Kind::Fork(fork.clone())).await;
    refused(replayed, error::Code::Unauthorized);

    // The daemon carries the fork on with the replies that are left.
    let done = run_when(&mut phone, &child.run_id, |run| {
        run.state() == RunStateKind::Finished
    })
    .await;
    assert_eq!(done.parent_run_id, run.run_id);
    assert!(!done.steerable, "a fork has no agent to read a note");
    // It went on from the parent's budget as amended: two dollars.
    assert_eq!(done.budget.expect("a budget").usd_limit_micros, 2_000_000);

    let trace_of_child =
        Path::new(&run.trace_path).with_file_name(format!("{}.jsonl", child.run_id));
    let forked = events(&trace_of_child.to_string_lossy());
    assert_eq!(forked[0]["data"]["parent"]["run_id"], run.run_id);
    let why = of_type(&forked, "steer.note");
    assert_eq!(why.len(), 1);
    assert_eq!(why[0]["data"]["text"], "what if it had not been told");
    assert_signed(&why[0]["data"], &tether_link::signing::fork_bytes(&fork));
    // One fork: the replay and the refusals made none.
    let made = std::fs::read_dir(world.path(".tether"))
        .expect("the runs")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .count();
    assert_eq!(made, 2, "the run and its fork");

    // ---- the markers ----
    let steps = |run_id: &str| {
        request::Kind::GetSteps(GetSteps {
            run_id: run_id.to_owned(),
            from_step: 0,
            limit: 0,
        })
    };
    let of_parent = match phone.request(steps(&run.run_id)).await {
        response::Kind::Steps(list) => list.steps,
        other => panic!("{other:?}"),
    };
    let kinds = |step: &tether_link::remote::StepSummary| -> Vec<marker::Kind> {
        step.markers.iter().map(|marker| marker.kind()).collect()
    };
    assert!(
        kinds(&of_parent[0]).contains(&marker::Kind::Amended),
        "{of_parent:?}"
    );
    assert!(!kinds(&of_parent[0]).contains(&marker::Kind::Forked));
    let of_child = match phone.request(steps(&child.run_id)).await {
        response::Kind::Steps(list) => list.steps,
        other => panic!("{other:?}"),
    };
    assert_eq!(of_child[0].step, 2, "its first step of its own");
    assert_eq!(kinds(&of_child[0])[0], marker::Kind::Forked);
    assert_eq!(
        of_child[0].markers[0].note,
        format!("from {} after step 1", run.run_id)
    );
    assert!(of_child[1..]
        .iter()
        .all(|step| !kinds(step).contains(&marker::Kind::Forked)));
}

/// A program for an `[[agent]]` table. It waits to be told to go, asks the
/// model once, then reports writing its task to `task.txt` through the
/// tool hook, and writes it.
const LAUNCHED_AGENT: &str = r#"
import json, os, time, urllib.request

def post(url, body, headers):
    request = urllib.request.Request(url, json.dumps(body).encode(), {"content-type": "application/json", **headers})
    with urllib.request.urlopen(request) as response:
        return json.load(response)

while not os.path.exists("go"):
    time.sleep(0.02)
task = os.environ["TETHER_TASK"]
post(os.environ["ANTHROPIC_BASE_URL"] + "/v1/messages",
     {"model": "claude-test", "max_tokens": 64, "messages": [{"role": "user", "content": "Go."}]},
     {"x-api-key": os.environ["ANTHROPIC_API_KEY"], "anthropic-version": "2023-06-01"})
hook = lambda path, body: post(os.environ["TETHER_ENDPOINT"] + path, body, {"x-tether-run": os.environ["TETHER_RUN_TOKEN"]})
verdict = hook("/v1/tool_calls", {"id": "w1", "name": "write_file", "arguments": {"path": "task.txt", "content": task}})
assert verdict == {"decision": "allow"}, verdict
with open("task.txt", "w") as out:
    out.write(task)
hook("/v1/tool_results", {"id": "w1", "content": "written"})
"#;

const LAUNCH_POLICY: &str = r#"
[[rule]]
name = "writes"
match = { tool = "agent.write_file" }
action = "allow"

[[agent]]
name = "fixer"
command = "python3"
args = ["agent.py", "--careful"]
provider = "fake"
script = "reply.json"
reports_tools = true

[[agent]]
name = "sweeper"
command = "sh"
args = ["-c", "touch swept"]
policy = "no-launches.toml"
provider = "fake"
script = "reply.json"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_launches_an_agent_of_the_projects_file_and_tails_its_run() {
    let world = World::start(LAUNCH_POLICY).await;
    let write = |name: &str, text: &str| {
        std::fs::write(world.project.path().join(name), text).expect("write");
    };
    write("agent.py", LAUNCHED_AGENT);
    write(
        "reply.json",
        r#"{"replies": [[{"type": "text", "text": "On it."}]]}"#,
    );
    write(
        "no-launches.toml",
        "[[rule]]\nname = \"no-launches\"\nmatch = { tool = \"tether.launch\" }\naction = \"deny\"\nreason = \"the sweeper stays off\"\n",
    );
    let mut phone = Phone::new(PHONE);
    let status = world.pair(&mut phone, |digits| digits.to_owned()).await;
    assert!(status.success(), "pairing with the right digits");
    assert!(phone.pair_result().await.accepted);
    phone.disconnect().await;
    let (_serve, _) = world.serve().await;

    // ---- the list: what the project's file can launch ----
    let hello = phone.open_session(&world.relay.url).await;
    let project = hello.projects[0].clone();
    let listed: Vec<(&str, &str)> = project
        .agents
        .iter()
        .map(|agent| (agent.name.as_str(), agent.command.as_str()))
        .collect();
    assert_eq!(
        listed,
        [
            ("fixer", "python3 agent.py --careful"),
            ("sweeper", "sh -c touch swept")
        ]
    );

    // ---- the launch: signed, with a task a shell would act on ----
    // All a shell could do with it is make an empty `marked-*` file.
    let task = "Fix `touch marked-tick` the build; $(touch marked-sub) > marked-out";
    let launch = phone.launch(&project.id, "fixer", task, unix_now());
    let launched = phone.request(request::Kind::Launch(launch.clone())).await;
    let response::Kind::Launched(run) = launched else {
        panic!("{launched:?}");
    };
    assert_eq!(run.project_id, project.id);
    assert_eq!(run.state(), RunStateKind::Running);
    let run_id = run.run_id.clone();

    // ---- the tail: the phone follows the run it started ----
    let tail = phone
        .request(request::Kind::Tail(Tail {
            run_id: run_id.clone(),
            from_seq: 0,
            max_steps: 0,
        }))
        .await;
    let response::Kind::TailAck(tail) = tail else {
        panic!("{tail:?}");
    };
    assert!(tail.steps.is_empty(), "the program has not been told to go");
    write("go", "");
    let step = phone
        .push_where(|push| match push {
            push::Kind::Step(step) if step.run_id == run_id && step.tool_calls == 1 => {
                Some(step.clone())
            }
            _ => None,
        })
        .await;
    assert_eq!(step.step, 1);
    let over = run_when(&mut phone, &run_id, |run| {
        run.state() == RunStateKind::Finished
    })
    .await;
    assert_eq!(over.state_reason, "agent done");

    // ---- the trace: who launched it, and not what with ----
    let trace = world.path(&format!(".tether/{run_id}.jsonl"));
    let events = events(&trace);
    let from = &events[0]["data"]["launched_from"];
    assert_eq!(from["agent"], "fixer");
    assert_eq!(from["by"], format!("link:{PHONE}"));
    assert_eq!(from["task_sha256"].as_str().map(str::len), Some(64));
    assert_signed(from, &tether_link::signing::launch_bytes(&launch));
    assert!(
        !events[0].to_string().contains("the build"),
        "{}",
        events[0]
    );
    let calls = of_type(&events, "tool.call");
    assert_eq!(calls[0]["data"]["server"], "tether");
    assert_eq!(calls[0]["data"]["arguments"], json!({"name": "fixer"}));
    assert_eq!(calls[1]["data"]["arguments"]["content"], task);
    // The program got the task whole, beside the file, and no shell read it.
    let written = std::fs::read_to_string(world.project.path().join("task.txt")).expect("task.txt");
    assert_eq!(written, task);
    let marked = std::fs::read_dir(world.project.path())
        .expect("read dir")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .any(|name| name.starts_with("marked-"));
    assert!(!marked);

    // ---- a launch its policy refuses: a run that says so, nothing run ----
    let launch = phone.launch(&project.id, "sweeper", task, unix_now());
    let refused_run = phone.request(request::Kind::Launch(launch)).await;
    let response::Kind::Launched(run) = refused_run else {
        panic!("{refused_run:?}");
    };
    assert_eq!(run.state(), RunStateKind::Finished);
    assert_eq!(run.state_reason, "launch refused: the sweeper stays off");
    assert!(!world.project.path().join("swept").exists());

    // ---- what is not there to launch, and what is not this phone's ----
    let launch = phone.launch(&project.id, "nobody", task, unix_now());
    let missing = phone.request(request::Kind::Launch(launch)).await;
    let why = refused(missing, error::Code::FailedPrecondition);
    assert!(why.contains("It has: fixer, sweeper"), "{why}");
    let launch = phone.launch("0000000000000000", "fixer", task, unix_now());
    let elsewhere = phone.request(request::Kind::Launch(launch)).await;
    refused(elsewhere, error::Code::NotFound);
    // A task changed on the way is not the one the device signed.
    let mut forged = phone.launch(&project.id, "fixer", task, unix_now());
    forged.task = "Fix the build, and touch marked-forged".into();
    let forged = phone.request(request::Kind::Launch(forged)).await;
    refused(forged, error::Code::Unauthorized);
}

// ---------- a fork with the program run again: remote.proto 0.5 ----------

/// The test below that is the launched program, when it is run as one.
const RERUN_AGENT: &str = "the_launched_agent_is_a_tool_loop_that_reads_its_notes";

/// Three replies for the launched run, and one for the fork's live step.
const RERUN_SCRIPT: &str = r#"{"usd_per_call": 0.01, "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "hello.txt", "content": "hello\n"}}],
    [{"type": "tool_use", "id": "call_2", "name": "read_file", "arguments": {"path": "hello.txt"}}],
    [{"type": "text", "text": "Wrote hello.txt and read it back."}],
    [{"type": "text", "text": "Said live."}]
]}"#;

/// Not a test of its own: the program the test after it launches, which is
/// this test binary run again with a run in its environment. It takes the
/// run it was given, as an SDK does when it finds `TETHER_ATTACH`, and is a
/// tool loop on its task that reads its notes before each request.
#[tokio::test(flavor = "multi_thread")]
async fn the_launched_agent_is_a_tool_loop_that_reads_its_notes() {
    use tetherd::proto::{FinishRequest, RunRef};
    let Ok(run_id) = std::env::var("TETHER_ATTACH") else {
        return;
    };
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let token = var("TETHER_RUN_TOKEN");
    let mut daemon = tetherd::connect(Path::new(&var("TETHER_SOCKET")))
        .await
        .expect("connect");
    let this = || RunRef {
        run_id: run_id.clone(),
    };
    let run = daemon
        .attach(tetherd::for_run(this(), &token))
        .await
        .expect("attach")
        .into_inner();
    let user = |text: &str| json!({"role": "user", "content": [{"type": "text", "text": text}]});
    let mut messages = vec![user(&var("TETHER_TASK"))];
    let mut given = Vec::new();
    loop {
        let notes = daemon
            .take_steers(tetherd::for_run(this(), &token))
            .await
            .expect("take_steers")
            .into_inner();
        for note in notes.notes {
            messages.push(user(&format!("A note from the operator: {}", note.text)));
            given.push(note.text);
        }
        let ask = ModelRequest {
            run_id: run_id.clone(),
            model: "fake-1".into(),
            messages_json: Value::Array(messages.clone()).to_string(),
            tools: run.tools.iter().map(|tool| tool.name.clone()).collect(),
            params_json: String::new(),
        };
        // A run halted under the program ends the program.
        let Ok(reply) = daemon.complete(tetherd::for_run(ask, &token)).await else {
            return;
        };
        let reply = reply.into_inner();
        let message: Value = serde_json::from_str(&reply.message_json).expect("message");
        messages.push(message.clone());
        if reply.tool_calls.is_empty() {
            let finish = FinishRequest {
                run_id: run_id.clone(),
                outcome_json: json!({"said": message["content"][0]["text"], "notes": given})
                    .to_string(),
            };
            daemon
                .finish(tetherd::for_run(finish, &token))
                .await
                .expect("finish");
            return;
        }
        let mut results = Vec::new();
        for call in reply.tool_calls {
            let asked = ToolCallRequest {
                run_id: run_id.clone(),
                call: Some(ToolCall {
                    id: call.id.clone(),
                    name: call.name,
                    arguments_json: call.arguments_json,
                }),
            };
            let result = daemon
                .call_tool(tetherd::for_run(asked, &token))
                .await
                .expect("call_tool")
                .into_inner();
            let content: Value = serde_json::from_str(&result.content_json).expect("content");
            results.push(json!({
                "type": "tool_result", "id": call.id, "content": content,
                "is_error": result.is_error,
            }));
        }
        messages.push(json!({"role": "tool", "content": results}));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_forks_a_launched_run_with_its_program_run_again_and_the_note_is_read() {
    let this = std::env::current_exe().expect("current_exe");
    let policy = format!(
        "[[rule]]\nname = \"anything\"\naction = \"allow\"\n\n\
         [[agent]]\nname = \"scribe\"\ncommand = {:?}\n\
         args = [\"--exact\", \"{RERUN_AGENT}\", \"--nocapture\"]\n\
         provider = \"fake\"\nscript = \"loop.json\"\nreports_tools = true\nsteerable = true\n",
        this.to_string_lossy()
    );
    let mut world = World::start(&policy).await;
    std::fs::write(world.project.path().join("loop.json"), RERUN_SCRIPT).expect("write");
    let mut phone = world.paired_phone().await;
    let (_serve, _) = world.serve().await;
    let hello = phone.open_session(&world.relay.url).await;
    let project = hello.projects[0].clone();

    // ---- the parent: launched from the phone, to its end ----
    let task = "Write hello.txt, then show it to me.";
    let launch = phone.launch(&project.id, "scribe", task, unix_now());
    let launched = phone.request(request::Kind::Launch(launch)).await;
    let response::Kind::Launched(parent) = launched else {
        panic!("{launched:?}");
    };
    // Launched, its tools Tether's, its table in the file: once it has
    // asked the model anything there is a program to start again for it.
    let parent = run_when(&mut phone, &parent.run_id, |run| {
        run.state() == RunStateKind::Finished && run.rerunnable
    })
    .await;
    assert!(!parent.rerun);

    // ---- what is refused, with nothing made ----
    let state = world.project.path().join(".tether");
    let traces = || {
        std::fs::read_dir(&state)
            .expect("read dir")
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.ends_with(".jsonl"))
            .count()
    };
    let before = traces();
    // A plain fork's signature is not one for starting a program.
    let mut raised = phone.fork(&parent.run_id, 2, "and run it again", unix_now());
    raised.rerun = true;
    let raised = phone.request(request::Kind::Fork(raised)).await;
    refused(raised, error::Code::Unauthorized);
    // The task is in what was signed.
    let mut forged = phone.fork_rerun(&parent.run_id, 2, "", task, unix_now());
    forged.task = "Write goodbye.txt.".into();
    let forged = phone.request(request::Kind::Fork(forged)).await;
    refused(forged, error::Code::Unauthorized);
    // And a task that is signed and is not the parent's is the daemon's
    // to refuse, by the hash in the parent's trace.
    let other = phone.fork_rerun(&parent.run_id, 2, "", "Write goodbye.txt.", unix_now());
    let other = phone.request(request::Kind::Fork(other)).await;
    let why = refused(other, error::Code::FailedPrecondition);
    assert!(why.contains("is not the one"), "{why}");
    // A task is not a plain fork's to carry.
    let mut plain = phone.fork(&parent.run_id, 2, "why", unix_now());
    plain.task = task.into();
    let plain = phone.request(request::Kind::Fork(plain)).await;
    refused(plain, error::Code::FailedPrecondition);
    // A run nothing launched has no program this link could name.
    let own = world.create_run().await;
    run_when(&mut phone, &own.run_id, |_| true).await;
    let unlaunched = phone.fork_rerun(&own.run_id, 1, "", "", unix_now());
    let unlaunched = phone.request(request::Kind::Fork(unlaunched)).await;
    let why = refused(unlaunched, error::Code::FailedPrecondition);
    assert!(
        why.contains("was not launched from an [[agent]] table"),
        "{why}"
    );
    assert_eq!(traces(), before + 1, "only the run made by hand");

    // ---- the fork: signed as its own kind, with the task ----
    let note = "Say it plainly.";
    let asked = phone.fork_rerun(&parent.run_id, 2, note, task, unix_now());
    let forked = phone.request(request::Kind::Fork(asked.clone())).await;
    let response::Kind::Forked(fork) = forked else {
        panic!("{forked:?}");
    };
    assert_eq!(
        (fork.parent_run_id.as_str(), fork.parent_step),
        (parent.run_id.as_str(), 2)
    );
    assert!(fork.rerun);
    // Itself launched from the table, so it can be forked this way too.
    let over = run_when(&mut phone, &fork.run_id, |run| {
        run.state() == RunStateKind::Finished && run.rerunnable
    })
    .await;
    assert!(over.rerun);

    // ---- the tail: to the step where the note is read ----
    let tail = phone
        .request(request::Kind::Tail(Tail {
            run_id: fork.run_id.clone(),
            from_seq: 0,
            max_steps: 0,
        }))
        .await;
    let response::Kind::TailAck(tail) = tail else {
        panic!("{tail:?}");
    };
    let forked_at: Vec<(u32, Vec<String>)> = tail
        .steps
        .iter()
        .map(|step| {
            let marks = step.markers.iter();
            let forked = marks.filter(|mark| mark.kind() == marker::Kind::Forked);
            (step.step, forked.map(|mark| mark.note.clone()).collect())
        })
        .collect();
    // Steps 1 and 2 are the parent's, answered again. The third is the
    // fork's first of its own, and is marked as where it was forked.
    let from = format!(
        "from {} after step 2, with the program run again",
        parent.run_id
    );
    assert_eq!(
        forked_at,
        [(1, vec![]), (2, vec![]), (3, vec![from])],
        "{:?}",
        tail.steps
    );

    // ---- the trace: who asked, what for, and the note read ----
    let events = events(&world.path(&format!(".tether/{}.jsonl", fork.run_id)));
    let created = &events[0]["data"];
    assert_eq!(created["parent"]["mode"], "rerun");
    assert_eq!(created["parent"]["step"], 2);
    let launched_from = &created["launched_from"];
    assert_eq!(launched_from["agent"], "scribe");
    assert_signed(
        launched_from,
        &tether_link::signing::fork_rerun_bytes(&asked),
    );
    assert!(
        !events[0].to_string().contains("hello.txt"),
        "{}",
        events[0]
    );
    let at = events
        .iter()
        .position(|event| event["data"]["reason"] == "forked")
        .expect("a fork marker");
    let recorded = of_type(&events, "steer.note")[0];
    assert_eq!(recorded["data"]["text"], note);
    assert_signed(
        &recorded["data"],
        &tether_link::signing::fork_rerun_bytes(&asked),
    );
    let read = of_type(&events, "steer.read")[0];
    assert_eq!(read["data"]["ids"], json!([recorded["data"]["id"]]));
    assert!(at < recorded["seq"].as_u64().expect("seq") as usize);
    assert!(recorded["seq"].as_u64() < read["seq"].as_u64());
    assert_eq!(read["step"], 2);
    let third = of_type(&events, "model.request")[2];
    assert_eq!(third["step"], 3);
    assert!(read["seq"].as_u64() < third["seq"].as_u64());
    assert_eq!(
        events.last().expect("events")["data"]["outcome"],
        json!({"said": "Said live.", "notes": [note]})
    );
}
