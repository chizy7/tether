//! `Rerun`: the daemon makes a run that an agent's program, started again,
//! is answered from a recording of. Here the test is the program: it takes
//! the run with `Attach`, as an SDK does when it finds `TETHER_ATTACH`, and
//! makes the calls a program would.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use tetherd::proto::tether_client::TetherClient;
use tetherd::proto::{
    AmendBudgetRequest, CreateRunRequest, FinishRequest, ModelRequest, RerunRequest, Run, RunRef,
    SteerRequest, ToolCall, ToolCallRequest,
};
use tonic::transport::Channel;
use tonic::{Code, Status};

const SCRIPT: &str = r#"{"usd_per_call": 0.01, "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "hello.txt", "content": "hello\n"}}],
    [{"type": "tool_use", "id": "call_2", "name": "read_file", "arguments": {"path": "hello.txt"}}],
    [{"type": "text", "text": "Wrote hello.txt and read it back."}]
]}"#;

/// What stands in for the provider once a rerun is live.
const REST: &str = r#"{"replies": [[{"type": "text", "text": "Said live."}]]}"#;

const POLICY: &str = "[[rule]]\nname = \"all\"\naction = \"allow\"\n";

struct Served {
    dir: tempfile::TempDir,
    client: TetherClient<Channel>,
    operator: String,
}

impl Served {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).to_string_lossy().into_owned()
    }

    /// Ask for a rerun of `trace`, as the operator.
    async fn rerun(&mut self, trace: &str, live: bool) -> Result<Run, Status> {
        let request = RerunRequest {
            trace_path: trace.to_owned(),
            dir: self.text("runs"),
            live_after_divergence: live,
            script_path: self.text("rest.json"),
            ..RerunRequest::default()
        };
        let request = tetherd::as_operator(request, &self.operator);
        Ok(self.client.rerun(request).await?.into_inner())
    }
}

/// A daemon serving in this process.
async fn serve() -> Served {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    std::fs::write(dir.path().join("script.json"), SCRIPT).expect("write script");
    std::fs::write(dir.path().join("rest.json"), REST).expect("write script");
    std::fs::write(dir.path().join("tether.toml"), POLICY).expect("write policy");
    tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, Duration::ZERO).await }
    });
    let operator_file = dir.path().join(tetherd::OPERATOR_FILE);
    for _ in 0..400 {
        if let (Ok(client), Ok(operator)) = (
            tetherd::connect(&socket).await,
            std::fs::read_to_string(&operator_file),
        ) {
            let operator = operator.trim().to_owned();
            return Served {
                dir,
                client,
                operator,
            };
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no daemon on {}", socket.display());
}

fn events(trace: &str) -> Vec<Value> {
    std::fs::read_to_string(trace)
        .expect("read trace")
        .lines()
        .map(|line| serde_json::from_str(line).expect("event"))
        .collect()
}

fn of_type<'a>(events: &'a [Value], wanted: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["type"] == wanted).collect()
}

/// The program: a tool loop over the run it is given. From the request
/// `changed_at` on it asks for something more, which is the one line of it
/// a test changes. Returns what the model said last.
async fn program(
    client: &mut TetherClient<Channel>,
    run: &Run,
    changed_at: Option<usize>,
) -> Result<String, Status> {
    let user = |text: &str| json!({"role": "user", "content": [{"type": "text", "text": text}]});
    let mut messages = vec![user("Write hello.txt, then show it to me.")];
    for request in 1.. {
        if changed_at == Some(request) {
            messages.push(user("And say it in French."));
        }
        let ask = ModelRequest {
            run_id: run.run_id.clone(),
            model: "fake-1".into(),
            messages_json: Value::Array(messages.clone()).to_string(),
            tools: run.tools.iter().map(|tool| tool.name.clone()).collect(),
            params_json: String::new(),
        };
        let reply = client
            .complete(tetherd::for_run(ask, &run.token))
            .await?
            .into_inner();
        let message: Value = serde_json::from_str(&reply.message_json).expect("message");
        messages.push(message.clone());
        if reply.tool_calls.is_empty() {
            let finish = FinishRequest {
                run_id: run.run_id.clone(),
                outcome_json: json!("done").to_string(),
            };
            client.finish(tetherd::for_run(finish, &run.token)).await?;
            return Ok(message["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned());
        }
        let mut results = Vec::new();
        for call in reply.tool_calls {
            let asked = ToolCallRequest {
                run_id: run.run_id.clone(),
                call: Some(ToolCall {
                    id: call.id.clone(),
                    name: call.name,
                    arguments_json: call.arguments_json,
                }),
            };
            let result = client
                .call_tool(tetherd::for_run(asked, &run.token))
                .await?
                .into_inner();
            let content: Value = serde_json::from_str(&result.content_json).expect("content");
            results.push(json!({
                "type": "tool_result", "id": call.id, "content": content,
                "is_error": result.is_error,
            }));
        }
        messages.push(json!({"role": "tool", "content": results}));
    }
    unreachable!("the loop ends by returning")
}

/// Record one run of the program and return its trace.
async fn record(served: &mut Served, model_only: bool) -> String {
    let create = CreateRunRequest {
        policy_path: served.text("tether.toml"),
        provider: "fake".into(),
        script_path: served.text("script.json"),
        dir: served.text("runs"),
        model_only,
        steerable: true,
        ..CreateRunRequest::default()
    };
    let run = served
        .client
        .create_run(create)
        .await
        .expect("create")
        .into_inner();
    if model_only {
        let finish = FinishRequest {
            run_id: run.run_id.clone(),
            outcome_json: json!("done").to_string(),
        };
        let finish = tetherd::for_run(finish, &run.token);
        served.client.finish(finish).await.expect("finish");
        return run.trace_path;
    }
    let said = program(&mut served.client, &run, None).await.expect("run");
    assert_eq!(said, "Wrote hello.txt and read it back.");
    run.trace_path
}

/// Take the run as the program a rerun starts would: with `Attach`.
async fn attach(served: &mut Served, made: &Run) -> Run {
    let run = RunRef {
        run_id: made.run_id.clone(),
    };
    served
        .client
        .attach(tetherd::for_run(run, &made.token))
        .await
        .expect("attach")
        .into_inner()
}

#[tokio::test]
async fn the_unchanged_program_is_answered_from_the_recording_through_the_daemon() {
    let mut served = serve().await;
    let recorded = record(&mut served, false).await;

    let made = served.rerun(&recorded, false).await.expect("rerun");
    let run = attach(&mut served, &made).await;
    let mut client = served.client.clone();
    let said = program(&mut client, &run, None).await.expect("the program");

    assert_eq!(said, "Wrote hello.txt and read it back.");
    let (before, after) = (events(&recorded), events(&run.trace_path));
    // Event for event the recording, but for the first, which names it.
    assert_eq!(before.len(), after.len());
    for (old, new) in before.iter().zip(&after).skip(1) {
        assert_eq!((&old["type"], &old["data"]), (&new["type"], &new["data"]));
        assert_eq!(old["ts"], new["ts"]);
    }
    let last = before.last().expect("events");
    assert_eq!(
        after[0]["data"]["parent"],
        json!({
            "run_id": before[0]["run"], "step": 3, "seq": last["seq"], "hash": last["hash"],
            "mode": "rerun",
        })
    );
    // The recorded prices, and none of the live model's: its one reply is
    // free and was never given.
    let spent = &after.last().expect("events")["data"]["budget"]["usd_used"];
    assert_eq!(spent.as_f64(), Some(0.03));
    // No tool ran: the workspace it would have run in is empty.
    let workspace = Path::new(&run.trace_path).with_extension("workspace");
    assert_eq!(std::fs::read_dir(workspace).expect("workspace").count(), 0);
}

#[tokio::test]
async fn a_changed_third_request_is_refused_and_the_run_is_halted_as_diverged() {
    let mut served = serve().await;
    let recorded = record(&mut served, false).await;

    let made = served.rerun(&recorded, false).await.expect("rerun");
    let run = attach(&mut served, &made).await;
    let mut client = served.client.clone();
    let stopped = program(&mut client, &run, Some(3)).await;

    let status = stopped.expect_err("the third request has no answer");
    let why = "diverged: model request 3 has no recorded response: message 6 of 6 differs from \
               the recording";
    assert!(status.message().contains(why), "{status:?}");
    let after = events(&run.trace_path);
    let last = after.last().expect("events");
    assert_eq!(
        (
            &last["type"],
            &last["data"]["state"],
            &last["data"]["reason"]
        ),
        (&json!("run.state"), &json!("halted"), &json!(why))
    );
    // The request that differs is in the trace, two events before the halt.
    let request = &after[after.len() - 3];
    assert_eq!(
        (&request["type"], &request["step"]),
        (&json!("model.request"), &json!(3))
    );
    assert_eq!(of_type(&after, "model.response").len(), 2);
}

#[tokio::test]
async fn with_live_after_divergence_the_changed_request_is_answered_live() {
    let mut served = serve().await;
    let recorded = record(&mut served, false).await;

    let made = served.rerun(&recorded, true).await.expect("rerun");
    let run = attach(&mut served, &made).await;
    let mut client = served.client.clone();
    let said = program(&mut client, &run, Some(3))
        .await
        .expect("the program");

    assert_eq!(said, "Said live.");
    let after = events(&run.trace_path);
    assert_eq!(after.last().expect("events")["type"], "run.finished");
    assert_eq!(of_type(&after, "model.response").len(), 3);
}

#[tokio::test]
async fn a_note_or_an_amend_is_refused_while_the_run_is_on_its_recording() {
    let mut served = serve().await;
    let recorded = record(&mut served, false).await;
    let made = served.rerun(&recorded, false).await.expect("rerun");

    let note = SteerRequest {
        run_id: made.run_id.clone(),
        text: "skip the tests".into(),
        ..SteerRequest::default()
    };
    let refused = served
        .client
        .steer(tetherd::as_operator(note, &served.operator))
        .await
        .expect_err("a note for a run on its recording");

    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(
        refused
            .message()
            .contains("still answered from its recording"),
        "{refused:?}"
    );
    let amend = AmendBudgetRequest {
        run_id: made.run_id.clone(),
        field: "max_usd".into(),
        to: 5.0,
        ..AmendBudgetRequest::default()
    };
    let refused = served
        .client
        .amend_budget(tetherd::as_operator(amend, &served.operator))
        .await
        .expect_err("an amend for a run on its recording");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(
        refused.message().contains("takes no budget amend"),
        "{refused:?}"
    );
    // Refused before policy: nothing of either is in the trace.
    assert!(of_type(&events(&made.trace_path), "tool.call").is_empty());
}

#[tokio::test]
async fn a_model_only_recording_is_refused_and_nothing_is_made() {
    let mut served = serve().await;
    let recorded = record(&mut served, true).await;
    let before = std::fs::read_dir(served.path("runs"))
        .expect("runs")
        .count();

    let refused = served
        .rerun(&recorded, false)
        .await
        .expect_err("a model-only run");

    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(
        refused
            .message()
            .starts_with("this run cannot be rerun: the run was model-only"),
        "{refused:?}"
    );
    // No trace and no workspace: it was refused before anything started.
    let after = std::fs::read_dir(served.path("runs"))
        .expect("runs")
        .count();
    assert_eq!(before, after);
}

#[tokio::test]
async fn a_rerun_is_the_operators_to_ask_for() {
    let mut served = serve().await;
    let recorded = record(&mut served, false).await;
    let request = RerunRequest {
        trace_path: recorded,
        ..RerunRequest::default()
    };

    let refused = served
        .client
        .rerun(request)
        .await
        .expect_err("no credential");

    assert_eq!(refused.code(), Code::Unauthenticated);
}

// ---------- a fork with the program run again ----------

#[tokio::test]
async fn with_a_step_the_run_is_forked_there_and_live_from_the_step_after() {
    let mut served = serve().await;
    let recorded = record(&mut served, false).await;
    let request = RerunRequest {
        trace_path: recorded.clone(),
        dir: served.text("runs"),
        script_path: served.text("rest.json"),
        at_step: 2,
        note: "Say it plainly.".into(),
        ..RerunRequest::default()
    };
    let request = tetherd::as_operator(request, &served.operator);
    let made = served
        .client
        .rerun(request)
        .await
        .expect("fork")
        .into_inner();
    let run = attach(&mut served, &made).await;

    // The same program: two steps from the recording, the third live.
    let said = program(&mut served.client, &run, None).await.expect("run");

    assert_eq!(said, "Said live.");
    let (before, after) = (events(&recorded), events(&made.trace_path));
    let parent = &after[0]["data"]["parent"];
    assert_eq!(parent["mode"], "rerun");
    assert_eq!(parent["step"], 2);
    assert_eq!(parent["run_id"], before[0]["run"]);
    let at = after
        .iter()
        .position(|event| event["data"]["reason"] == "forked")
        .expect("a fork marker");
    assert_eq!(after[at]["step"], 2);
    // The note is recorded at the fork point, by the operator.
    let (note,) = match of_type(&after, "steer.note")[..] {
        [note] => (note,),
        ref other => panic!("{other:?}"),
    };
    assert_eq!(note["data"]["text"], "Say it plainly.");
    assert_eq!(note["data"]["by"], "operator");
    assert_eq!(note["seq"], json!(at + 4));
    // Two responses are the recording's, and the third is the live one.
    let responses = of_type(&after, "model.response");
    assert_eq!(responses.len(), 3);
    assert_eq!(
        responses[1]["data"],
        of_type(&before, "model.response")[1]["data"]
    );
    assert!(responses[2]["seq"].as_u64() > note["seq"].as_u64());
}

#[tokio::test]
async fn a_fork_that_cannot_be_made_is_refused_and_nothing_is_made() {
    let mut served = serve().await;
    let recorded = record(&mut served, false).await;
    let forks = served.text("forks");
    let ask = |at_step: u64, note: &str| RerunRequest {
        trace_path: recorded.clone(),
        dir: forks.clone(),
        at_step,
        note: note.to_owned(),
        ..RerunRequest::default()
    };

    let no_step = tetherd::as_operator(ask(9, ""), &served.operator);
    let refused = served.client.rerun(no_step).await.expect_err("no step 9");
    assert_eq!(refused.code(), Code::FailedPrecondition);
    assert!(
        refused.message().contains("it has no step 9 to fork at"),
        "{refused:?}"
    );

    // A note belongs to a fork point.
    let no_fork = tetherd::as_operator(ask(0, "Read where?"), &served.operator);
    let refused = served
        .client
        .rerun(no_fork)
        .await
        .expect_err("a note alone");
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert!(refused.message().contains("give at_step"), "{refused:?}");

    assert!(!served.path("forks").exists());
}
