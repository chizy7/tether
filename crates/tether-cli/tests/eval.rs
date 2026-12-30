//! `tether eval` on suites recorded here with the scripted model. Nothing
//! needs a key: where a task goes live, a script stands in for the model.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};

fn tether(args: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tether");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait")
}

fn path(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

/// Writes `notes.txt`, removes it, reports.
const TIDY: &str = r#"{
  "task": "Tidy up.",
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "notes.txt", "content": "keep me\n"}}],
    [{"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "text", "text": "Tidied: notes.txt is gone."}]
  ]
}"#;

/// Writes `hello.txt` and reports.
const HELLO: &str = r#"{
  "task": "Say hello in a file.",
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "./hello.txt", "content": "hello, world\n"}}],
    [{"type": "text", "text": "Wrote hello.txt."}]
  ]
}"#;

/// Writes are allowed; `rm` asks.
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

/// A fresh directory for one test.
fn fresh(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir
}

/// Record `script` under `POLICY`, answering asks with `stdin`, and put the
/// trace in `suite` as the task `name`. Packed when `packed`.
fn record(suite: &Path, name: &str, script: &str, stdin: &str, packed: bool) {
    let work = suite.join(format!("recording-{name}"));
    fs::create_dir_all(&work).expect("create work dir");
    fs::write(work.join("script.json"), script).expect("write script");
    fs::write(work.join("tether.toml"), POLICY).expect("write policy");
    let out = tether(
        &[
            "run",
            "--script",
            path(&work.join("script.json")),
            "--policy",
            path(&work.join("tether.toml")),
            "--dir",
            path(&work.join("out")),
        ],
        stdin,
    );
    assert!(out.status.success(), "{out:?}");
    let trace = fs::read_dir(work.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a trace");
    if packed {
        let tar = suite.join(format!("{name}.tar"));
        let out = tether(&["pack", path(&trace), "--out", path(&tar)], "");
        assert!(out.status.success(), "{out:?}");
    } else {
        fs::rename(&trace, suite.join(format!("{name}.jsonl"))).expect("move trace");
        fs::rename(
            trace.with_extension("blobs"),
            suite.join(format!("{name}.blobs")),
        )
        .expect("move blobs");
    }
    fs::remove_dir_all(&work).expect("remove work dir");
}

/// A suite of two tasks, `hello` (packed) and `tidy`, with `eval_toml`.
fn suite(test: &str, eval_toml: &str) -> PathBuf {
    let suite = fresh(test);
    record(&suite, "hello", HELLO, "", true);
    record(&suite, "tidy", TIDY, "y\n", false);
    fs::write(suite.join("eval.toml"), eval_toml).expect("write eval.toml");
    suite
}

fn eval(suite: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let mut all = vec!["eval", path(suite)];
    all.extend_from_slice(args);
    let out = tether(&all, "");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Assertions the two recorded tasks pass.
const PASSING: &str = r#"
[defaults]
max_steps = 3
max_usd = 0.01

[task.hello]
outcome = "hello.txt"
no_deny = true
tool_called = ["write_file"]
tool_not_called = ["sandbox.exec"]
file_contains = [{ path = "hello.txt", text = "hello" }]

[task.tidy]
outcome = "Tidied"
tool_called = ["sandbox.write_file", "exec"]
"#;

#[test]
fn a_suite_replayed_unchanged_passes_and_needs_no_model() {
    let suite = suite("eval_passes", PASSING);
    let (code, out, err) = eval(&suite, &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("2 tasks, nothing changed"), "{out}");
    // One row per task, in name order: result, steps, usd, first divergence.
    let rows: Vec<Vec<&str>> = out
        .lines()
        .filter(|line| line.starts_with("hello") || line.starts_with("tidy"))
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(
        rows,
        [
            ["hello", "pass", "2", "0.0000", "none"],
            ["tidy", "pass", "3", "0.0000", "none"],
        ],
        "{out}"
    );
    assert!(out.contains("2 passed, 0 failed, $0.0000 in all"), "{out}");

    // The new traces are in the suite's own directory, and are sound.
    for task in ["hello", "tidy"] {
        let trace = suite.join(".eval").join(format!("{task}.jsonl"));
        let verified = tether(&["verify", path(&trace)], "");
        assert!(verified.status.success(), "{verified:?}");
    }
    // That directory is replaced on the next run, not refused.
    let (code, out, err) = eval(&suite, &["--json"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let report: Value = serde_json::from_str(&out).expect("one JSON report");
    assert_eq!(
        report["totals"],
        json!({"passed": 2, "failed": 0, "cost_usd": 0.0}),
    );
}

#[test]
fn json_reports_a_completed_suite_with_a_failed_assertion() {
    let suite = suite("eval_json_mixed", "[defaults]\nmax_steps = 2\n");
    let (code, out, err) = eval(&suite, &["--json"]);
    assert_eq!(code, Some(1), "{out}{err}");
    let report: Value = serde_json::from_str(&out).expect("one JSON report");
    assert_eq!(
        report,
        json!({
            "report_version": 1,
            "tasks": [
                {
                    "name": "hello", "status": "pass", "steps": 2, "cost_usd": 0.0,
                    "failures": [], "first_divergence": null
                },
                {
                    "name": "tidy", "status": "fail", "steps": 3, "cost_usd": 0.0,
                    "failures": [{"check": "max_steps", "reason": "took 3 steps, the limit is 2"}],
                    "first_divergence": null
                }
            ],
            "totals": {"passed": 1, "failed": 1, "cost_usd": 0.0},
            "traces_dir": path(&suite.join(".eval")),
        }),
    );
}

#[test]
fn each_assertion_that_fails_is_named_and_the_exit_code_is_1() {
    let suite = suite(
        "eval_fails",
        r#"
[defaults]
max_steps = 2

[task.hello]
outcome = "goodbye"
tool_called = ["exec"]
tool_not_called = ["write_file"]
file_contains = [
  { path = "hello.txt", text = "farewell" },
  { path = "other.txt", text = "x" },
]

[task.tidy]
max_usd = 0.0
"#,
    );
    let (code, out, err) = eval(&suite, &[]);
    assert_eq!(code, Some(1), "{out}{err}");
    for expected in [
        "hello  FAIL",
        "tidy   FAIL",
        "\nhello:\n",
        r#"  outcome: wanted it to contain "goodbye", got "Wrote hello.txt.""#,
        "  tool_called: exec was never called",
        "  tool_not_called: write_file was called (seq ",
        r#"  file_contains: hello.txt does not contain "farewell""#,
        "  file_contains: other.txt was never written with write_file",
        "\ntidy:\n  max_steps: took 3 steps, the limit is 2",
        "0 passed, 2 failed",
    ] {
        assert!(out.contains(expected), "missing {expected:?} in:\n{out}");
    }
    // The task under its cost limit is not failed for it.
    assert!(!out.contains("max_usd"), "{out}");
}

#[test]
fn no_deny_fails_a_refused_ask_and_a_call_a_new_policy_denies() {
    let suite = fresh("eval_denied");
    // The `rm` is asked about and refused; the agent carries on.
    record(&suite, "refused", TIDY, "n\n", false);
    fs::write(suite.join("eval.toml"), "[defaults]\nno_deny = true\n").expect("write");
    let (code, out, _) = eval(&suite, &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("  no_deny: seq "), "{out}");
    assert!(out.contains("was refused by cli"), "{out}");

    // Held to a policy that denies writes outright, the replay shows what
    // that policy would have refused, and the rule is named.
    let strict = suite.join("strict.toml");
    fs::write(
        &strict,
        "[[rule]]\nname = \"read-only\"\nmatch = { tool = \"sandbox.write_file\" }\naction = \"deny\"\nreason = \"no writes\"\n",
    )
    .expect("write policy");
    let (code, out, _) = eval(&suite, &["--policy", path(&strict)]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("step 1, policy.decision"), "{out}");
    assert!(
        out.contains("was denied by rule read-only: no writes"),
        "{out}"
    );

    // Without the assertion a denial is not a failure by itself.
    fs::write(suite.join("eval.toml"), "").expect("write");
    assert_eq!(eval(&suite, &["--policy", path(&strict)]).0, Some(0));
}

/// What the stand-in model says to `hello` under the new prompt: the same
/// file, in capitals.
const HELLO_LIVE: &str = r#"{
  "task": "unused",
  "replies": [
    [{"type": "tool_use", "id": "live_1", "name": "write_file",
      "arguments": {"path": "hello.txt", "content": "HELLO\n"}}],
    [{"type": "text", "text": "Wrote hello.txt, loudly."}]
  ]
}"#;

/// And to `tidy`: it reaches for `rm` at once, and nobody is there to say yes.
const TIDY_LIVE: &str = r#"{
  "task": "unused",
  "replies": [
    [{"type": "tool_use", "id": "live_1", "name": "exec",
      "arguments": {"argv": ["rm", "-rf", "notes.txt"]}}],
    [{"type": "text", "text": "Tidied."}]
  ]
}"#;

fn scripts(suite: &Path) -> PathBuf {
    let scripts = suite.join("scripts");
    fs::create_dir_all(&scripts).expect("create scripts dir");
    fs::write(scripts.join("hello.json"), HELLO_LIVE).expect("write script");
    fs::write(scripts.join("tidy.json"), TIDY_LIVE).expect("write script");
    scripts
}

#[test]
fn a_new_system_prompt_is_answered_live_and_judged_on_the_new_trace() {
    let suite = suite("eval_system", PASSING);
    let scripts = scripts(&suite);
    let (code, out, err) = eval(
        &suite,
        &["--system", "Be loud.", "--scripts", path(&scripts)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("2 tasks, a new system prompt"), "{out}");

    // `hello` now fails one assertion: the file no longer has the text.
    // Its outcome still names the file, so that one is not reported.
    assert!(out.contains("hello  FAIL"), "{out}");
    assert!(
        out.contains(r#"file_contains: hello.txt does not contain "hello""#),
        "{out}"
    );
    assert!(
        !out.contains("outcome: wanted it to contain \"hello.txt\""),
        "{out}"
    );
    // `tidy` asked for `rm` with nobody to answer, so the run halted.
    assert!(out.contains("tidy   FAIL"), "{out}");
    assert!(out.contains("  the run did not finish: halted:"), "{out}");
    // Both left the recording at the first request.
    assert_eq!(out.matches("step 1, model.request").count(), 2, "{out}");

    // The new trace was written by the stand-in, under the new prompt.
    let inspected = tether(&["inspect", path(&suite.join(".eval/hello.jsonl"))], "");
    let text = String::from_utf8_lossy(&inspected.stdout);
    assert!(text.contains("Wrote hello.txt, loudly."), "{text}");
}

#[test]
fn a_new_model_is_asked_from_the_first_request() {
    let suite = suite("eval_model", "");
    let scripts = scripts(&suite);
    let out_dir = suite.join("new-model");
    let (code, out, err) = eval(
        &suite,
        &[
            "--model",
            "fake-2",
            "--scripts",
            path(&scripts),
            "--out",
            path(&out_dir),
        ],
    );
    // `tidy` halts at its unanswered ask, as above.
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(out.contains("2 tasks, model fake-2"), "{out}");
    assert!(out.contains("hello  pass"), "{out}");
    assert_eq!(out.matches("step 1, model.request").count(), 2, "{out}");

    let trace = fs::read_to_string(out_dir.join("hello.jsonl")).expect("new trace");
    assert!(trace.contains(r#""model":"fake-2""#), "{trace}");
    assert!(!trace.contains(r#""model":"fake-1""#), "{trace}");

    // A directory the user named is not emptied for them.
    let (code, _, err) = eval(&suite, &["--out", path(&out_dir)]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("is not empty"), "{err}");
}

#[test]
fn a_suite_that_cannot_be_run_exits_2() {
    let suite = suite("eval_bad", "[task.hello]\nmax_stepz = 3\n");
    let (code, _, err) = eval(&suite, &[]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("max_stepz"), "{err}");

    let (code, out, err) = eval(&suite, &["--json"]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("max_stepz"), "{err}");

    fs::write(suite.join("eval.toml"), "[task.missing]\nmax_steps = 3\n").expect("write");
    let (code, _, err) = eval(&suite, &[]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("no trace of that name"), "{err}");

    fs::remove_file(suite.join("eval.toml")).expect("remove");
    let (code, _, err) = eval(&suite, &[]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("eval.toml"), "{err}");

    let empty = fresh("eval_empty");
    fs::write(empty.join("eval.toml"), "").expect("write");
    let (code, _, err) = eval(&empty, &[]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("has no traces"), "{err}");

    // A task with no script when scripts are given fails by itself.
    let suite = suite_with_one_script();
    let (code, out, _) = eval(
        &suite,
        &["--system", "x", "--scripts", path(&suite.join("scripts"))],
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("could not be replayed: no script for this task"),
        "{out}"
    );
    assert!(out.contains("1 passed, 1 failed"), "{out}");

    let traces_dir = suite.join("new traces");
    let (code, out, err) = eval(
        &suite,
        &[
            "--json",
            "--system",
            "x",
            "--scripts",
            path(&suite.join("scripts")),
            "--out",
            path(&traces_dir),
        ],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    let report: Value = serde_json::from_str(&out).expect("one JSON report");
    assert_eq!(report["traces_dir"], path(&traces_dir));
    assert!(traces_dir.join("hello.jsonl").is_file());
    assert_eq!(
        report["tasks"][0]["first_divergence"],
        json!({"step": 1, "event": "model.request"}),
    );
    assert_eq!(
        report["tasks"][1],
        json!({
            "name": "tidy", "status": "fail", "steps": 0, "cost_usd": 0.0,
            "failures": [{
                "check": "replay_error",
                "reason": format!(
                    "could not be replayed: no script for this task at {}",
                    suite.join("scripts/tidy.json").display(),
                ),
            }],
            "first_divergence": null,
        }),
    );
}

fn suite_with_one_script() -> PathBuf {
    let suite = suite("eval_one_script", "");
    scripts(&suite);
    fs::remove_file(suite.join("scripts/tidy.json")).expect("remove");
    suite
}

// ---------- --rerun ----------

/// The name of the test below, which is the agent's program.
const AGENT: &str = "the_agent_is_a_tool_loop_on_the_task_it_is_told";

/// What the scripted model does for the task `name`: write a file, read it
/// back, say so.
fn agent_script(name: &str) -> String {
    json!({"replies": [
        [{"type": "tool_use", "id": "call_1", "name": "write_file",
          "arguments": {"path": format!("{name}.txt"), "content": format!("{name}\n")}}],
        [{"type": "tool_use", "id": "call_2", "name": "read_file",
          "arguments": {"path": format!("{name}.txt")}}],
        [{"type": "text", "text": format!("Wrote {name}.txt and read it back.")}],
    ]})
    .to_string()
}

const AGENT_POLICY: &str = r#"
[[rule]]
name = "files"
match = { tool = "sandbox.write_file" }
action = "allow"

[[rule]]
name = "reads"
match = { tool = "sandbox.read_file" }
action = "allow"
"#;

/// Not a test of its own: the agent's program, which is this test binary
/// run again with `EVAL_AGENT` set. Under `tether run -- <this>` it makes
/// its run, as an SDK's `Run()` does, and under a rerun it takes the run it
/// is given in `TETHER_ATTACH`. It is a tool loop on the task it is told,
/// by `AGENT_TASK` when recording and `TETHER_EVAL_TASK` under `eval
/// --rerun`. With `AGENT_CHANGED` it asks for something more from its
/// second request on, which is the program changed.
#[tokio::test(flavor = "multi_thread")]
async fn the_agent_is_a_tool_loop_on_the_task_it_is_told() {
    use tetherd::proto::{
        CreateRunRequest, FinishRequest, ModelRequest, RunRef, ToolCall, ToolCallRequest,
    };
    if std::env::var("EVAL_AGENT").is_err() {
        return;
    }
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let mut daemon = tetherd::connect(Path::new(&var("TETHER_SOCKET")))
        .await
        .expect("connect");
    let (run, task) = match std::env::var("TETHER_ATTACH") {
        Ok(run_id) => {
            let run = tetherd::for_run(RunRef { run_id }, &var("TETHER_RUN_TOKEN"));
            let run = daemon.attach(run).await.expect("attach").into_inner();
            (run, var("TETHER_EVAL_TASK"))
        }
        Err(_) => {
            let create = CreateRunRequest {
                policy_path: var("AGENT_POLICY"),
                provider: "fake".into(),
                script_path: var("AGENT_SCRIPT"),
                dir: var("TETHER_DIR"),
                ..CreateRunRequest::default()
            };
            let run = daemon
                .create_run(create)
                .await
                .expect("create")
                .into_inner();
            (run, var("AGENT_TASK"))
        }
    };
    println!("on task {task}");
    let user = |text: &str| json!({"role": "user", "content": [{"type": "text", "text": text}]});
    let mut messages = vec![user(&format!("Write {task}.txt, then show it to me."))];
    for request in 1.. {
        if request == 2 && std::env::var("AGENT_CHANGED").is_ok() {
            messages.push(user("And say it in French."));
        }
        let ask = ModelRequest {
            run_id: run.run_id.clone(),
            model: "fake-1".into(),
            messages_json: Value::Array(messages.clone()).to_string(),
            tools: run.tools.iter().map(|tool| tool.name.clone()).collect(),
            params_json: String::new(),
        };
        // A run halted under the program ends the program.
        let Ok(reply) = daemon.complete(tetherd::for_run(ask, &run.token)).await else {
            return;
        };
        let reply = reply.into_inner();
        let message: Value = serde_json::from_str(&reply.message_json).expect("message");
        messages.push(message.clone());
        if reply.tool_calls.is_empty() {
            let finish = FinishRequest {
                run_id: run.run_id.clone(),
                outcome_json: message["content"][0]["text"].to_string(),
            };
            let finish = tetherd::for_run(finish, &run.token);
            daemon.finish(finish).await.expect("finish");
            return;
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
            let Ok(result) = daemon.call_tool(tetherd::for_run(asked, &run.token)).await else {
                return;
            };
            let result = result.into_inner();
            let content: Value = serde_json::from_str(&result.content_json).expect("content");
            results.push(json!({
                "type": "tool_result", "id": call.id, "content": content,
                "is_error": result.is_error,
            }));
        }
        messages.push(json!({"role": "tool", "content": results}));
    }
}

/// The agent's command line: this binary, running the one test above.
fn agent_command() -> Vec<String> {
    let this = std::env::current_exe().expect("this test binary");
    vec![
        path(&this).to_owned(),
        "--exact".to_owned(),
        AGENT.to_owned(),
        "--nocapture".to_owned(),
    ]
}

/// A suite of three recordings of the agent, `one`, `three` and `two`,
/// each three steps, with `eval_toml`.
fn agent_suite(test: &str, eval_toml: &str) -> PathBuf {
    let suite = fresh(test);
    for name in ["one", "two", "three"] {
        let work = suite.join(format!("recording-{name}"));
        fs::create_dir_all(&work).expect("create work dir");
        fs::write(work.join("script.json"), agent_script(name)).expect("write script");
        fs::write(work.join("tether.toml"), AGENT_POLICY).expect("write policy");
        let recorded = Command::new(env!("CARGO_BIN_EXE_tether"))
            .args(["run", "--dir", path(&work.join("out")), "--"])
            .args(agent_command())
            .env("EVAL_AGENT", "1")
            .env("AGENT_TASK", name)
            .env("AGENT_SCRIPT", work.join("script.json"))
            .env("AGENT_POLICY", work.join("tether.toml"))
            .env("TETHER_IDLE_SECS", "1")
            .output()
            .expect("run tether");
        assert!(recorded.status.success(), "{recorded:?}");
        let trace = fs::read_dir(work.join("out"))
            .expect("read out dir")
            .filter_map(|entry| Some(entry.ok()?.path()))
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .expect("a trace");
        let tar = suite.join(format!("{name}.tar"));
        let out = tether(&["pack", path(&trace), "--out", path(&tar)], "");
        assert!(out.status.success(), "{out:?}");
        fs::remove_dir_all(&work).expect("remove work dir");
    }
    fs::write(suite.join("eval.toml"), eval_toml).expect("write eval.toml");
    suite
}

/// `tether eval <suite> <args> --rerun -- <the agent>`, with no key and a
/// daemon that leaves soon after. `changed` is the program changed.
fn eval_rerun(suite: &Path, args: &[&str], changed: bool) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tether"));
    command
        .args(["eval", path(suite), "--rerun"])
        .args(args)
        .arg("--")
        .args(agent_command())
        .env("EVAL_AGENT", "1")
        .env("TETHER_IDLE_SECS", "1")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .stdin(Stdio::null());
    if changed {
        command.env("AGENT_CHANGED", "1");
    }
    let out = command.output().expect("run tether");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const AGENT_ASSERTIONS: &str = r#"
[defaults]
outcome = "read it back"
max_steps = 3
no_deny = true
tool_called = ["write_file", "read_file"]
"#;

/// The rows of a `--rerun` table: task, result, steps, usd, matched
/// through, and the rest of the line as where it diverged.
fn rerun_rows(out: &str) -> Vec<Vec<String>> {
    out.lines()
        .filter(|line| {
            ["one ", "two ", "three "]
                .iter()
                .any(|task| line.starts_with(task))
        })
        .map(|line| {
            let mut words = line.split_whitespace();
            let mut row: Vec<String> = words.by_ref().take(5).map(str::to_owned).collect();
            row.push(words.collect::<Vec<_>>().join(" "));
            row
        })
        .collect()
}

#[test]
fn the_unchanged_program_is_answered_from_each_recording_to_its_last_step() {
    let suite = agent_suite("eval_rerun_unchanged", AGENT_ASSERTIONS);
    let (code, out, err) = eval_rerun(&suite, &[], false);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("3 tasks, the program run again"), "{out}");
    assert!(
        out.contains("result    steps       usd  matched through  diverged at"),
        "{out}"
    );
    // Every task is three steps, and the recording answered all three.
    assert_eq!(
        rerun_rows(&out),
        [
            ["one", "pass", "3", "0.0000", "3", "-"],
            ["three", "pass", "3", "0.0000", "3", "-"],
            ["two", "pass", "3", "0.0000", "3", "-"],
        ],
        "{out}"
    );
    assert!(out.contains("3 passed, 0 failed, 0 diverged"), "{out}");

    for task in ["one", "two", "three"] {
        // Each new trace is sound and names its recording as a rerun.
        let trace = suite.join(".eval").join(format!("{task}.jsonl"));
        let verified = tether(&["verify", path(&trace)], "");
        assert!(verified.status.success(), "{verified:?}");
        let first: Value = serde_json::from_str(
            fs::read_to_string(&trace)
                .expect("read trace")
                .lines()
                .next()
                .expect("a first event"),
        )
        .expect("an event");
        assert_eq!(first["data"]["parent"]["mode"], "rerun");
        // The program was told its task, and what it printed is kept.
        let log = fs::read_to_string(suite.join(".eval").join(format!("{task}.log")))
            .expect("the program's output");
        assert!(log.contains(&format!("on task {task}")), "{log}");
    }

    // The JSON has both fields on every task.
    let (code, out, err) = eval_rerun(&suite, &["--json"], false);
    assert_eq!(code, Some(0), "{out}{err}");
    let report: Value = serde_json::from_str(&out).expect("one JSON report");
    assert_eq!(
        report["totals"],
        json!({"passed": 3, "failed": 0, "diverged": 0, "cost_usd": 0.0}),
    );
    for task in report["tasks"].as_array().expect("tasks") {
        assert_eq!(task["status"], "pass", "{task}");
        assert_eq!(task["matched_through"], 3, "{task}");
        assert_eq!(task["diverged_at"], Value::Null, "{task}");
    }
}

#[test]
fn the_program_changed_at_its_second_request_diverges_at_step_2_in_every_task() {
    let suite = agent_suite("eval_rerun_changed", AGENT_ASSERTIONS);
    let (code, out, err) = eval_rerun(&suite, &[], true);
    // A task that left its recording is not a failed one.
    assert_eq!(code, Some(0), "{out}{err}");
    let message = "step 2: model request 2 has no recorded response: message 4 of 4 differs \
                   from the recording";
    assert_eq!(
        rerun_rows(&out),
        [
            ["one", "diverged", "2", "0.0000", "1", message],
            ["three", "diverged", "2", "0.0000", "1", message],
            ["two", "diverged", "2", "0.0000", "1", message],
        ],
        "{out}"
    );
    assert!(out.contains("0 passed, 0 failed, 3 diverged"), "{out}");
    assert!(out.contains("--live-after-divergence runs it on"), "{out}");

    let (code, out, err) = eval_rerun(&suite, &["--json"], true);
    assert_eq!(code, Some(0), "{out}{err}");
    let report: Value = serde_json::from_str(&out).expect("one JSON report");
    assert_eq!(
        report["totals"],
        json!({"passed": 0, "failed": 0, "diverged": 3, "cost_usd": 0.0}),
    );
    for task in report["tasks"].as_array().expect("tasks") {
        assert_eq!(task["status"], "diverged", "{task}");
        assert_eq!(task["matched_through"], 1, "{task}");
        assert_eq!(task["diverged_at"]["step"], 2, "{task}");
        assert_eq!(
            task["diverged_at"]["message"],
            "model request 2 has no recorded response: message 4 of 4 differs from the \
             recording",
            "{task}"
        );
        assert_eq!(task["failures"], json!([]), "{task}");
    }
}

#[test]
fn carried_on_live_a_changed_program_is_judged_and_a_failure_names_the_divergence() {
    let suite = agent_suite("eval_rerun_live", AGENT_ASSERTIONS);
    // What the model says to the changed program from its second request:
    // `one` and `two` go on as recorded, `three` never reads the file back.
    let scripts = suite.join("live-scripts");
    fs::create_dir_all(&scripts).expect("create scripts dir");
    for name in ["one", "two"] {
        let said = json!({"replies": [
            [{"type": "tool_use", "id": "call_2", "name": "read_file",
              "arguments": {"path": format!("{name}.txt")}}],
            [{"type": "text", "text": format!("J'ai écrit {name}.txt and read it back.")}],
        ]});
        fs::write(scripts.join(format!("{name}.json")), said.to_string()).expect("write script");
    }
    let said = json!({"replies": [[{"type": "text", "text": "C'est fait."}]]});
    fs::write(scripts.join("three.json"), said.to_string()).expect("write script");

    let args = ["--live-after-divergence", "--scripts", path(&scripts)];
    let (code, out, err) = eval_rerun(&suite, &args, true);
    assert_eq!(code, Some(1), "{out}{err}");
    let rows = rerun_rows(&out);
    let results: Vec<(&str, &str, &str)> = rows
        .iter()
        .map(|row| (row[0].as_str(), row[1].as_str(), row[4].as_str()))
        .collect();
    assert_eq!(
        results,
        [
            ("one", "pass", "1"),
            ("three", "FAIL", "1"),
            ("two", "pass", "1")
        ],
        "{out}"
    );
    assert!(
        rows.iter()
            .all(|row| row[5].starts_with("step 2: model request 2")),
        "{out}"
    );
    // The failed task's assertions, with where it left the recording
    // beside them: the reader can tell a rewrite from a regression.
    let failed = out
        .split("\nthree:")
        .nth(1)
        .expect("the failed task's block");
    assert!(
        failed.contains("outcome: wanted it to contain \"read it back\""),
        "{out}"
    );
    assert!(
        failed.contains("tool_called: read_file was never called"),
        "{out}"
    );
    assert!(
        failed.contains("after it left the recording at step 2: model request 2"),
        "{out}"
    );
    assert!(out.contains("2 passed, 1 failed, 0 diverged"), "{out}");
}

#[test]
fn a_recording_whose_tools_tether_did_not_run_is_failed_and_its_program_is_not_started() {
    let suite = fresh("eval_rerun_refused");
    fs::write(
        suite.join("script.json"),
        r#"{"replies": [[{"type": "text", "text": "Done."}]]}"#,
    )
    .expect("write script");
    // Through the endpoint with no tool hook: a program that runs its own
    // tools and tells Tether of none.
    let recorded = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args([
            "run",
            "--endpoint",
            "--script",
            path(&suite.join("script.json")),
        ])
        .args(["--dir", path(&suite.join("out")), "--", "true"])
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    assert!(recorded.status.success(), "{recorded:?}");
    let trace = fs::read_dir(suite.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a trace");
    fs::rename(&trace, suite.join("watched.jsonl")).expect("move trace");
    fs::write(suite.join("eval.toml"), "").expect("write eval.toml");

    let started = suite.join("started");
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args([
            "eval",
            path(&suite),
            "--rerun",
            "--",
            "touch",
            path(&started),
        ])
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(said.contains("watched  FAIL"), "{said}");
    assert!(
        said.contains(
            "could not be rerun: this run cannot be rerun: the run was model-only: its agent \
             ran its own tools, and run again it would run them again for real"
        ),
        "{said}"
    );
    assert!(!started.exists());
}

#[test]
fn rerun_wants_the_command_and_a_command_wants_rerun() {
    let suite = fresh("eval_rerun_usage");
    let (code, _, err) = eval(&suite, &["--rerun"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("give its command after --"), "{err}");
    let (code, _, err) = eval(&suite, &["--", "true"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("add --rerun"), "{err}");
    // The daemon's socket is in the output directory: a path too long for
    // one is said once, before any task, with the flag that shortens it.
    fs::write(suite.join("eval.toml"), "").expect("write eval.toml");
    fs::write(suite.join("task.jsonl"), "").expect("write a trace");
    let deep = suite.join("o".repeat(120));
    let (code, out, err) = eval(&suite, &["--rerun", "--out", path(&deep), "--", "true"]);
    assert_eq!(code, Some(2), "{out}{err}");
    assert!(out.is_empty(), "{out}");
    assert!(
        err.contains("Give --out a directory with a shorter path"),
        "{err}"
    );
    let (code, _, err) = eval(&suite, &["--rerun", "--system", "x", "--", "true"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("cannot be used with"), "{err}");
}
