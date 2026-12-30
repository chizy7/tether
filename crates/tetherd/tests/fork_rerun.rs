//! `Fork` with `rerun`: the daemon forks a launched run by starting the
//! program of its `[[agent]]` table again. The program is this test binary
//! run as one of its own tests, as in `launch.rs`.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tetherd::proto::tether_client::TetherClient;
use tetherd::proto::{
    CreateRunRequest, FinishRequest, ForkRequest, LaunchRequest, ListRunsRequest, ModelRequest,
    RunRef, RunSummary, ToolCall, ToolCallRequest,
};
use tonic::transport::Channel;
use tonic::{Code, Status};

/// The test below that is the launched program, when it is run as one.
const AGENT: &str = "the_agent_is_a_tool_loop_that_reads_its_notes_each_turn";

/// Three replies for the launched run, and one more for whatever is asked
/// live after it: the fork's first live request.
const SCRIPT: &str = r#"{"usd_per_call": 0.01, "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "hello.txt", "content": "hello\n"}}],
    [{"type": "tool_use", "id": "call_2", "name": "read_file", "arguments": {"path": "hello.txt"}}],
    [{"type": "text", "text": "Wrote hello.txt and read it back."}],
    [{"type": "text", "text": "Said live."}]
]}"#;

const TASK: &str = "Write hello.txt, then show it to me.";

const NOTE: &str = "Say it plainly.";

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

    /// Launch `scribe` with [`TASK`] and return its summary once it is done.
    async fn launched(&mut self) -> RunSummary {
        let request = LaunchRequest {
            config_path: self.text("tether.toml"),
            name: "scribe".into(),
            task: TASK.into(),
            dir: self.text("runs"),
            ..LaunchRequest::default()
        };
        let request = tetherd::as_operator(request, &self.operator);
        let result = self.client.launch(request).await.expect("launch");
        let run = result.into_inner().run.expect("the run");
        let events = ended(&run.trace_path).await;
        assert_eq!(of_type(&events, "model.request").len(), 3);
        run
    }

    /// A fork of `run` after step 2 made by running its program again.
    fn fork(&self, run: &RunSummary) -> ForkRequest {
        ForkRequest {
            run_id: run.run_id.clone(),
            step: 2,
            rerun: true,
            task: TASK.into(),
            config_path: self.text("tether.toml"),
            ..ForkRequest::default()
        }
    }

    async fn ask(&mut self, request: ForkRequest) -> Result<RunSummary, Status> {
        let request = tetherd::as_operator(request, &self.operator);
        Ok(self.client.fork(request).await?.into_inner())
    }

    /// The traces in `runs`.
    fn traces(&self) -> usize {
        std::fs::read_dir(self.path("runs"))
            .expect("runs")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
            .count()
    }
}

/// `tether.toml`: everything allowed, and this test binary as `scribe`.
fn config() -> String {
    let this = std::env::current_exe().expect("current_exe");
    format!(
        "[[rule]]\nname = \"all\"\naction = \"allow\"\n\n\
         [[agent]]\nname = \"scribe\"\ncommand = {:?}\n\
         args = [\"--exact\", \"{AGENT}\", \"--nocapture\"]\n\
         provider = \"fake\"\nscript = \"script.json\"\nreports_tools = true\nsteerable = true\n",
        this.to_string_lossy()
    )
}

/// A daemon serving in this process, in a directory with `tether.toml`.
async fn serve() -> Served {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("runs").join("d.sock");
    std::fs::create_dir(dir.path().join("runs")).expect("runs");
    std::fs::write(dir.path().join("script.json"), SCRIPT).expect("write script");
    std::fs::write(dir.path().join("tether.toml"), config()).expect("write config");
    tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, Duration::ZERO).await }
    });
    let operator_file = dir.path().join("runs").join(tetherd::OPERATOR_FILE);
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

/// The trace once its run is over: finished, or halted.
async fn ended(trace: &str) -> Vec<Value> {
    for _ in 0..600 {
        let events = events(trace);
        let over = events.iter().rev().find(|e| e["type"] == "run.state");
        // A finished run's last event is its outcome, written after the
        // state: a trace read between the two is not yet whole.
        let closed = events.last().is_some_and(|e| e["type"] == "run.finished");
        if over.is_some_and(|state| {
            let state = &state["data"]["state"];
            (state == "finished" && closed) || state == "halted"
        }) {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let log = std::fs::read_to_string(Path::new(trace).with_extension("log"));
    panic!(
        "{trace} never ended: {:#?}\nthe program said: {log:?}",
        events(trace)
    );
}

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn listed(served: &mut Served, run_id: &str) -> RunSummary {
    let list = served.client.list_runs(ListRunsRequest {}).await;
    let runs = list.expect("list").into_inner().runs;
    runs.into_iter()
        .find(|summary| summary.run_id == run_id)
        .unwrap_or_else(|| panic!("{run_id} is not listed"))
}

/// Not a test of its own: the program the tests start, which is this test
/// binary run again with a run in its environment. It does what an SDK does
/// when it finds `TETHER_ATTACH`: takes the run it was given. Then it is a
/// tool loop on its task that reads its notes before each request, and it
/// finishes with the notes it was given.
#[tokio::test]
async fn the_agent_is_a_tool_loop_that_reads_its_notes_each_turn() {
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

#[tokio::test]
async fn a_launched_run_is_forked_by_starting_its_program_again_and_the_note_reaches_it() {
    let mut served = serve().await;
    let parent = served.launched().await;
    // Launched, and its tools were Tether's: there is a program to start.
    assert!(listed(&mut served, &parent.run_id).await.rerunnable);

    let request = ForkRequest {
        note: NOTE.into(),
        ..served.fork(&parent)
    };
    let fork = served.ask(request).await.expect("fork");
    assert!(fork.live);
    assert_eq!(
        (fork.parent_run_id.as_str(), fork.parent_step),
        (parent.run_id.as_str(), 2)
    );
    // Beside the parent's, as any fork's.
    assert_eq!(
        Path::new(&fork.trace_path).parent(),
        Path::new(&parent.trace_path).parent()
    );

    let (before, after) = (events(&parent.trace_path), ended(&fork.trace_path).await);
    // A run of the program of its own: a rerun of the parent to step 2,
    // launched from the same table, by whoever asked for the fork.
    let created = &after[0]["data"];
    assert_eq!(created["parent"]["mode"], "rerun");
    assert_eq!(created["parent"]["step"], 2);
    assert_eq!(created["parent"]["run_id"], parent.run_id);
    assert_eq!(
        created["launched_from"],
        json!({"agent": "scribe", "task_sha256": sha256(TASK), "by": "operator"})
    );
    assert!(!after[0].to_string().contains("hello.txt"), "{}", after[0]);
    // The launch went through the run's policy before anything else did.
    let launch = of_type(&after, "tool.call")[0];
    assert_eq!(
        (&launch["data"]["server"], &launch["data"]["name"]),
        (&json!("tether"), &json!("launch"))
    );
    assert_eq!(launch["seq"], 2);
    assert_eq!(after[3]["data"]["decision"]["outcome"], "allow");
    // And a new process of the table's command drove it: it left a log.
    assert!(Path::new(&fork.trace_path).with_extension("log").is_file());

    // Steps 1 and 2 are the parent's, answered from its trace.
    let responses = of_type(&after, "model.response");
    assert_eq!(responses.len(), 3);
    let parents = of_type(&before, "model.response");
    for (kept, recorded) in responses.iter().zip(&parents).take(2) {
        assert_eq!(kept["data"], recorded["data"]);
    }
    // Then the fork point, the note, and the program reading it.
    let at = after
        .iter()
        .position(|event| event["data"]["reason"] == "forked")
        .expect("a fork marker");
    assert_eq!(after[at]["step"], 2);
    let note = of_type(&after, "steer.note")[0];
    assert_eq!(note["data"]["text"], NOTE);
    assert_eq!(note["data"]["by"], "operator");
    let read = of_type(&after, "steer.read")[0];
    assert_eq!(read["data"]["ids"], json!([note["data"]["id"]]));
    assert!(at < note["seq"].as_u64().expect("seq") as usize);
    assert!(note["seq"].as_u64() < read["seq"].as_u64());
    // The third request is live and has the note in it.
    let third = of_type(&after, "model.request")[2];
    assert!(read["seq"].as_u64() < third["seq"].as_u64());
    // One message more than the parent's third had: the note.
    let messages = |request: &Value| request["data"]["messages"].as_array().map(Vec::len);
    let parents = of_type(&before, "model.request")[2];
    assert_eq!((messages(parents), messages(third)), (Some(5), Some(6)));
    let last = after.last().expect("events");
    assert_eq!(
        last["data"]["outcome"],
        json!({"said": "Said live.", "notes": [NOTE]})
    );

    // The parent is as it was, and the fork can be forked this way too.
    assert_eq!(events(&parent.trace_path), before);
    assert!(listed(&mut served, &fork.run_id).await.rerunnable);
}

#[tokio::test]
async fn a_task_that_is_not_the_parents_is_refused_and_none_at_all_diverges_at_once() {
    let mut served = serve().await;
    let parent = served.launched().await;
    let traces = served.traces();

    let wrong = ForkRequest {
        task: "Write goodbye.txt.".into(),
        ..served.fork(&parent)
    };
    let refused = served.ask(wrong).await.expect_err("another task");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused:?}");
    assert!(
        refused.message().contains("is not the one") && refused.message().contains(&sha256(TASK)),
        "{refused:?}"
    );
    // The task itself is not said back.
    assert!(!refused.message().contains("goodbye"), "{refused:?}");
    assert_eq!(served.traces(), traces, "nothing was made");

    // With no task the program is started with none. It then asks something
    // the parent's trace has no answer to, and the fork is halted there:
    // never carried on live before its step.
    let none = ForkRequest {
        task: String::new(),
        ..served.fork(&parent)
    };
    let fork = served.ask(none).await.expect("fork");
    let after = ended(&fork.trace_path).await;
    assert_eq!(after[0]["data"]["launched_from"]["task_sha256"], sha256(""));
    let state = of_type(&after, "run.state");
    let last = state.last().expect("state");
    assert_eq!(last["data"]["state"], "halted");
    assert!(
        last["data"]["reason"]
            .as_str()
            .expect("reason")
            .starts_with("diverged"),
        "{last}"
    );
    assert_eq!(last["step"], 1);
    assert!(of_type(&after, "model.response").is_empty());
    assert!(!after.iter().any(|e| e["data"]["reason"] == "forked"));
}

#[tokio::test]
async fn a_run_with_no_table_to_start_again_is_refused_and_says_which() {
    let mut served = serve().await;

    // A run an SDK made: nothing launched it, so there is no command.
    let create = CreateRunRequest {
        policy_path: served.text("tether.toml"),
        provider: "fake".into(),
        script_path: served.text("script.json"),
        dir: served.text("runs"),
        ..CreateRunRequest::default()
    };
    let made = served.client.create_run(create).await.expect("create");
    let made = made.into_inner();
    let ask = ModelRequest {
        run_id: made.run_id.clone(),
        model: "fake-1".into(),
        messages_json: json!([{"role": "user", "content": [{"type": "text", "text": TASK}]}])
            .to_string(),
        tools: Vec::new(),
        params_json: String::new(),
    };
    let ask = tetherd::for_run(ask, &made.token);
    served.client.complete(ask).await.expect("complete");
    let finish = FinishRequest {
        run_id: made.run_id.clone(),
        outcome_json: json!("done").to_string(),
    };
    let finish = tetherd::for_run(finish, &made.token);
    served.client.finish(finish).await.expect("finish");
    let own = listed(&mut served, &made.run_id).await;
    assert!(!own.rerunnable);
    let traces = served.traces();
    let request = ForkRequest {
        step: 1,
        task: String::new(),
        ..served.fork(&own)
    };
    let refused = served.ask(request).await.expect_err("not launched");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused:?}");
    assert!(
        refused
            .message()
            .contains("was not launched from an [[agent]] table")
            && refused.message().contains("--rerun -- <command>"),
        "{refused:?}"
    );

    // A launched run whose table has since been taken out of the file.
    let parent = served.launched().await;
    let traces = traces + 1;
    // Without the file, the daemon has nowhere to look for the table.
    let nowhere = ForkRequest {
        config_path: String::new(),
        ..served.fork(&parent)
    };
    let refused = served.ask(nowhere).await.expect_err("no file");
    assert_eq!(refused.code(), Code::InvalidArgument, "{refused:?}");
    std::fs::write(
        served.path("tether.toml"),
        "[[rule]]\nname = \"all\"\naction = \"allow\"\n",
    )
    .expect("write config");
    let request = served.fork(&parent);
    let refused = served.ask(request).await.expect_err("no table");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused:?}");
    assert!(
        refused.message().contains("[[agent]] \"scribe\"")
            && refused.message().contains("no table of that name"),
        "{refused:?}"
    );
    assert_eq!(served.traces(), traces, "nothing was made");

    // A task or a file is for a rerun, and a rerun is the operator's.
    let plain = ForkRequest {
        rerun: false,
        ..served.fork(&parent)
    };
    let refused = served.ask(plain).await.expect_err("a task and no rerun");
    assert_eq!(refused.code(), Code::InvalidArgument, "{refused:?}");
    let request = served.fork(&parent);
    let nobody = served
        .client
        .fork(request)
        .await
        .expect_err("no credential");
    assert_eq!(nobody.code(), Code::Unauthenticated, "{nobody:?}");
    assert_eq!(served.traces(), traces, "nothing was made");
}
