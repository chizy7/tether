//! `Launch`: the daemon starts a program an `[[agent]]` table names, as a
//! new run, once the run's policy has allowed it.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tetherd::proto::tether_client::TetherClient;
use tetherd::proto::{
    FinishRequest, LaunchRequest, LaunchResult, ModelRequest, RunRef, RunState, ToolCall,
    ToolCallRequest,
};
use tonic::transport::Channel;
use tonic::Code;

/// The test below that is the launched program, when it is run as one.
const AGENT: &str = "the_launched_agent_writes_its_task_through_the_run_it_was_given";

const SCRIPT: &str = r#"{"replies": [[{"type": "text", "text": "Writing it down."}]]}"#;

/// A task as a phone might send it, with everything a shell would act on.
/// All a shell could do with it is make empty files named `marked-*` where
/// the program runs, which is how the tests would know one had read it.
const TASK: &str = "fix `touch marked-tick` the build; $(touch marked-sub) && touch marked-and \
                    | tee 'marked-pipe' > marked-out\n--then \"stop\"";

/// What a shell that read [`TASK`] would leave behind.
const MARKS: [&str; 5] = [
    "marked-tick",
    "marked-sub",
    "marked-and",
    "marked-pipe",
    "marked-out",
];

struct Served {
    dir: tempfile::TempDir,
    client: TetherClient<Channel>,
    operator: String,
}

impl Served {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Launch `name` from `tether.toml` with `task`, as the operator.
    async fn launch(&mut self, name: &str, task: &str) -> Result<LaunchResult, tonic::Status> {
        let request = LaunchRequest {
            config_path: self.path("tether.toml").to_string_lossy().into_owned(),
            name: name.to_owned(),
            task: task.to_owned(),
            dir: self.path("runs").to_string_lossy().into_owned(),
            ..LaunchRequest::default()
        };
        let request = tetherd::as_operator(request, &self.operator);
        Ok(self.client.launch(request).await?.into_inner())
    }
}

/// A daemon serving in this process, with `config` as its `tether.toml`.
async fn serve(config: &str) -> Served {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("d.sock");
    std::fs::write(dir.path().join("script.json"), SCRIPT).expect("write script");
    std::fs::write(dir.path().join("tether.toml"), config).expect("write config");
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

/// The trace once it ends with `run.finished`.
async fn finished(trace: &str) -> Vec<Value> {
    for _ in 0..600 {
        let events = events(trace);
        if events
            .last()
            .is_some_and(|last| last["type"] == "run.finished")
        {
            return events;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let log = std::fs::read_to_string(Path::new(trace).with_extension("log"));
    panic!(
        "{trace} never finished: {:#?}\nthe program said: {log:?}",
        events(trace)
    );
}

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Not a test of its own: the program the launch test starts, which is this
/// test binary run again with the run in its environment. It does what an
/// SDK does when it finds `TETHER_ATTACH`: takes the run it was given, asks
/// the model, writes its task with the sandbox's `write_file`, finishes.
#[tokio::test]
async fn the_launched_agent_writes_its_task_through_the_run_it_was_given() {
    let Ok(run_id) = std::env::var("TETHER_ATTACH") else {
        return;
    };
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let token = var("TETHER_RUN_TOKEN");
    let mut daemon = tetherd::connect(Path::new(&var("TETHER_SOCKET")))
        .await
        .expect("connect");
    let run = RunRef {
        run_id: run_id.clone(),
    };
    let run = daemon
        .attach(tetherd::for_run(run, &token))
        .await
        .expect("attach")
        .into_inner();
    assert_eq!((&run.run_id, &run.token), (&run_id, &token));
    assert_eq!(
        run.answer_token, "",
        "an agent does not answer its own asks"
    );

    let ask = ModelRequest {
        run_id: run_id.clone(),
        model: "fake-1".into(),
        messages_json: json!([{"role": "user", "content": [{"type": "text", "text": "Go."}]}])
            .to_string(),
        tools: run.tools.iter().map(|tool| tool.name.clone()).collect(),
        params_json: String::new(),
    };
    daemon
        .complete(tetherd::for_run(ask, &token))
        .await
        .expect("complete");
    let write = ToolCallRequest {
        run_id: run_id.clone(),
        call: Some(ToolCall {
            id: "write_1".into(),
            name: "write_file".into(),
            arguments_json: json!({"path": "task.txt", "content": var("TETHER_TASK")}).to_string(),
        }),
    };
    let wrote = daemon
        .call_tool(tetherd::for_run(write, &token))
        .await
        .expect("call_tool")
        .into_inner();
    assert!(!wrote.is_error, "{wrote:?}");
    let finish = FinishRequest {
        run_id,
        outcome_json: json!("wrote the task down").to_string(),
    };
    daemon
        .finish(tetherd::for_run(finish, &token))
        .await
        .expect("finish");
}

/// An `[[agent]]` table whose program is this test binary as [`AGENT`].
fn this_binary_as_the_agent(name: &str) -> String {
    let this = std::env::current_exe().expect("current_exe");
    format!(
        "[[agent]]\nname = \"{name}\"\ncommand = {:?}\nargs = [\"--exact\", \"{AGENT}\", \"--nocapture\"]\n\
         provider = \"fake\"\nscript = \"script.json\"\nreports_tools = true\n",
        this.to_string_lossy()
    )
}

#[tokio::test]
async fn a_launch_starts_the_program_with_its_task_and_records_who_and_not_what() {
    let config = format!(
        "[[rule]]\nname = \"writes\"\nmatch = {{ tool = \"sandbox.write_file\" }}\naction = \"allow\"\n\n{}",
        this_binary_as_the_agent("scribe")
    );
    let mut served = serve(&config).await;
    let result = served.launch("scribe", TASK).await.expect("launch");
    assert!(result.launched, "{result:?}");
    assert_eq!((result.rule.as_str(), result.reason.as_str()), ("", ""));
    let run = result.run.expect("the run");
    assert!(run.live);
    assert!(
        !run.model_only,
        "the table says the program reports its tools"
    );
    assert_eq!(run.provider, "fake");

    let events = finished(&run.trace_path).await;
    let of = |kind: &str| -> Vec<&Value> { events.iter().filter(|e| e["type"] == kind).collect() };

    // `run.created` says what it was launched from and who asked. The task
    // is there as its hash and nowhere as its text.
    let created = &events[0];
    assert_eq!(created["type"], "run.created");
    assert_eq!(
        created["data"]["launched_from"],
        json!({"agent": "scribe", "task_sha256": sha256(TASK), "by": "operator"})
    );
    assert!(!created.to_string().contains("the build"), "{created}");

    // The launch went through the run's policy before anything else did.
    let launch = of("tool.call")[0];
    assert_eq!(launch["seq"], result.seq);
    assert_eq!(
        (&launch["data"]["server"], &launch["data"]["name"]),
        (&json!("tether"), &json!("launch"))
    );
    assert_eq!(launch["data"]["arguments"], json!({"name": "scribe"}));
    let decision = of("policy.decision")[0];
    assert_eq!(decision["parent"], result.seq);
    assert_eq!(decision["data"]["decision"]["outcome"], "allow");
    assert!(decision["data"]["rule"].is_null(), "{decision}");

    // The program got the task: it is what it wrote, through the sandbox.
    let write = of("tool.call")[1];
    assert_eq!(
        (&write["data"]["server"], &write["data"]["name"]),
        (&json!("sandbox"), &json!("write_file"))
    );
    assert_eq!(write["data"]["arguments"]["content"], TASK);
    let workspace = Path::new(&run.trace_path).with_extension("workspace");
    let written = std::fs::read_to_string(workspace.join("task.txt")).expect("task.txt");
    assert_eq!(written, TASK);
    // And the only place the task is in the trace is where the program put
    // it: nothing Tether wrote of its own accord has it.
    for event in &events {
        let own = event["seq"] != write["seq"];
        assert!(!own || !event.to_string().contains("the build"), "{event}");
    }

    assert_eq!(of("model.request").len(), 1);
    let last = events.last().expect("events");
    assert_eq!(last["data"]["outcome"], "wrote the task down");
    let ended = of("run.state");
    assert_eq!(ended.last().expect("state")["data"]["reason"], "agent done");
}

#[tokio::test]
async fn a_launch_that_policy_denies_is_recorded_and_starts_nothing() {
    // The program would leave a file behind if it were ever started.
    let config = r#"
[[rule]]
name = "no-launches"
match = { tool = "tether.launch" }
action = "deny"
reason = "nothing starts from here"

[[agent]]
name = "marker"
command = "sh"
args = ["-c", "touch started"]
provider = "fake"
script = "script.json"

[[agent]]
name = "asked"
command = "sh"
args = ["-c", "touch started"]
provider = "fake"
script = "script.json"
policy = "ask.toml"
"#;
    let mut served = serve(config).await;
    std::fs::write(
        served.path("ask.toml"),
        "[[rule]]\nname = \"ask-first\"\nmatch = { server = \"tether\" }\naction = \"ask\"\n",
    )
    .expect("write ask.toml");

    let result = served.launch("marker", TASK).await.expect("launch");
    assert!(!result.launched);
    assert_eq!(result.rule, "no-launches");
    assert_eq!(result.reason, "nothing starts from here");
    let run = result.run.expect("the run");
    assert_eq!(run.state, RunState::Finished as i32);
    assert!(!run.live);
    assert!(run.state_reason.starts_with("launch refused: "), "{run:?}");

    let events = events(&run.trace_path);
    let types: Vec<&str> = events.iter().filter_map(|e| e["type"].as_str()).collect();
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
    assert_eq!(events[0]["data"]["launched_from"]["agent"], "marker");
    assert_eq!(events[2]["data"]["arguments"], json!({"name": "marker"}));
    assert_eq!(events[3]["data"]["decision"]["outcome"], "deny");
    assert_eq!(events[3]["data"]["rule"], "no-launches");
    assert_eq!(events[4]["data"]["is_error"], true);
    assert_eq!(events[6]["data"]["outcome"], json!({"launched": false}));
    let whole = std::fs::read_to_string(&run.trace_path).expect("trace");
    assert!(
        !whole.contains("the build"),
        "the task is in a refused launch's trace"
    );

    // A rule that says ask refuses it too: nobody can be asked.
    let result = served.launch("asked", TASK).await.expect("launch");
    assert!(!result.launched);
    assert_eq!(result.rule, "ask-first");
    assert!(result.reason.starts_with("ask_unsupported"), "{result:?}");

    // Nothing was started, and nothing is left running to start it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!served.path("started").exists());
    assert!(!Path::new(&run.trace_path).with_extension("log").exists());
}

#[tokio::test]
async fn a_task_never_reaches_the_command_line() {
    // The program writes its arguments one to a line, and its task.
    let config = r#"
[[agent]]
name = "echo"
command = "sh"
args = ["-c", 'printf "%s\n" "$0" "$@" > argv.txt; printf %s "$TETHER_TASK" > task.txt', "agent", "--careful", "two words", "$(touch marked-args)"]
provider = "fake"
script = "script.json"
"#;
    let mut served = serve(config).await;
    let result = served.launch("echo", TASK).await.expect("launch");
    assert!(result.launched);
    let run = result.run.expect("the run");
    assert!(run.model_only);
    let events = finished(&run.trace_path).await;
    assert_eq!(
        events.last().expect("events")["data"]["outcome"],
        json!({"exit_code": 0})
    );

    // Byte for byte what the file has, each argument whole and none added.
    let argv = std::fs::read_to_string(served.path("argv.txt")).expect("argv.txt");
    assert_eq!(argv, "agent\n--careful\ntwo words\n$(touch marked-args)\n");
    // The task arrived whole, in the environment, and no shell read it.
    let task = std::fs::read_to_string(served.path("task.txt")).expect("task.txt");
    assert_eq!(task, TASK);
    for made in MARKS.iter().chain(&["marked-args"]) {
        assert!(!served.path(made).exists(), "{made} was made");
    }
}

#[tokio::test]
async fn a_launch_takes_the_operator_credential_and_a_table_that_is_there() {
    let mut served = serve(&this_binary_as_the_agent("scribe")).await;
    let config_path = served.path("tether.toml").to_string_lossy().into_owned();
    let request = |name: &str| LaunchRequest {
        config_path: config_path.clone(),
        name: name.to_owned(),
        ..LaunchRequest::default()
    };

    let bare = served.client.launch(request("scribe")).await;
    assert_eq!(bare.expect_err("refused").code(), Code::Unauthenticated);
    let with_a_run_token = tetherd::for_run(request("scribe"), "tether-0000");
    let refused = served.client.launch(with_a_run_token).await;
    let refused = refused.expect_err("refused");
    assert_eq!(refused.code(), Code::PermissionDenied);
    assert!(
        refused.message().contains("cannot launch an agent"),
        "{refused}"
    );

    // A task its program could not be given is refused before a run is made.
    let long = served.launch("scribe", &"x".repeat(32 * 1024 + 1)).await;
    assert_eq!(long.expect_err("too long").code(), Code::InvalidArgument);
    let nul = served.launch("scribe", "stop\0here").await;
    assert_eq!(nul.expect_err("a NUL").code(), Code::InvalidArgument);
    assert!(!served.path("runs").exists(), "a run was made");

    let missing = served.launch("scrib", "").await.expect_err("no such agent");
    assert_eq!(missing.code(), Code::FailedPrecondition);
    assert!(missing.message().contains("It has: scribe"), "{missing}");

    std::fs::write(
        served.path("tether.toml"),
        "[[agent]]\nname = \"gone\"\ncommand = \"./no-such-program\"\nprovider = \"fake\"\nscript = \"script.json\"\n",
    )
    .expect("rewrite");
    let unstartable = served.launch("gone", "").await.expect_err("cannot start");
    assert_eq!(unstartable.code(), Code::FailedPrecondition);
    assert!(
        unstartable.message().contains("could not be started"),
        "{unstartable}"
    );
    // The run made on the way is not left in progress.
    let runs = std::fs::read_dir(served.path("runs")).expect("runs");
    for trace in runs.filter_map(Result::ok).map(|entry| entry.path()) {
        if trace.extension().is_some_and(|ext| ext == "jsonl") {
            let events = events(&trace.to_string_lossy());
            assert_eq!(events.last().expect("events")["type"], "run.finished");
        }
    }
}
