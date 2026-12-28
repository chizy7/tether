use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::json;
use tether_trace::{NewEvent, TraceWriter};
use tether_types::{EventType, Payload, RunId, RunState, ToolCall, ToolResult};
use time::OffsetDateTime;

fn tether(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(args)
        .output()
        .expect("run tether")
}

fn write_trace(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    let path = dir.join("run.jsonl");
    let mut w = TraceWriter::create(&path, RunId("run_test".into())).expect("create");
    let bodies = [
        EventType::RunStateChanged {
            state: RunState::Running,
            reason: "start".into(),
            policy: None,
        },
        EventType::ToolCall(ToolCall {
            id: "call_1".into(),
            name: "sandbox.exec".into(),
            server: "sandbox".into(),
            arguments: json!({"argv": ["ls"]}),
            external: false,
        }),
        EventType::ToolResult(ToolResult {
            id: "call_1".into(),
            content: Payload::Inline(json!("README.md")),
            is_error: false,
            duration_ms: 4,
        }),
    ];
    for body in bodies {
        w.append(NewEvent {
            ts: OffsetDateTime::UNIX_EPOCH,
            step: 1,
            agent: "main".into(),
            parent: None,
            body,
        })
        .expect("append");
    }
    path
}

#[test]
fn verify_and_inspect_read_a_sound_trace() {
    let path = write_trace("cli_sound");
    let path = path.to_str().expect("utf-8 path");

    let out = tether(&["verify", path]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("ok: 3 events, 0 blobs"));

    let out = tether(&["inspect", path]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(
        lines[0].contains("run.state") && lines[0].contains("running: start"),
        "{text}"
    );
    assert!(
        lines[1].contains(r#"sandbox.exec {"argv":["ls"]}"#),
        "{text}"
    );
    assert!(lines[2].contains(r#"ok, 4 ms, "README.md""#), "{text}");
}

#[test]
fn verify_fails_on_a_tampered_trace() {
    let path = write_trace("cli_tampered");
    let text = fs::read_to_string(&path).expect("read");
    fs::write(&path, text.replace("README.md", "SECRETS.md")).expect("write");

    let out = tether(&["verify", path.to_str().expect("utf-8 path")]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("hash chain broken at seq 2"),
        "{out:?}"
    );
}

const SCRIPT: &str = r#"{
  "task": "Tidy up.",
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "notes.txt", "content": "keep me\n"}}],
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

/// Run the scripted agent in a fresh directory, typing `stdin` at it.
/// Returns the directory and the process output.
fn tether_run(test: &str, policy: &str, stdin: &str) -> (PathBuf, Output) {
    tether_run_script(test, SCRIPT, policy, stdin)
}

/// The same, for a script other than [`SCRIPT`].
fn tether_run_script(test: &str, script: &str, policy: &str, stdin: &str) -> (PathBuf, Output) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    fs::write(dir.join("script.json"), script).expect("write script");
    fs::write(dir.join("tether.toml"), policy).expect("write policy");

    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("run")
        .arg("--script")
        .arg(dir.join("script.json"))
        .arg("--policy")
        .arg(dir.join("tether.toml"))
        .arg("--dir")
        .arg(dir.join("out"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tether");
    // Dropping the handle closes stdin once the answers are written.
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    (dir, child.wait_with_output().expect("wait"))
}

/// `tether inspect` of the one trace in the run directory.
fn inspect_run(dir: &std::path::Path) -> String {
    let trace = fs::read_dir(dir.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a trace");
    let out = tether(&["inspect", trace.to_str().expect("utf-8 path")]);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(unix)]
#[test]
fn run_asks_at_the_terminal_and_yes_lets_the_call_through() {
    let (dir, out) = tether_run("cli_run_yes", POLICY, "y\n");
    assert!(out.status.success(), "{out:?}");
    let prompt = String::from_utf8_lossy(&out.stderr);
    assert!(
        prompt.contains(r#"Allow sandbox.exec {"argv":["rm","notes.txt"]}?"#),
        "{prompt}"
    );
    assert!(prompt.contains("rule: no-rm"), "{prompt}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("finished: Done."),
        "{out:?}"
    );

    // The file was written, then really removed.
    assert!(!dir.join("out/workspace/notes.txt").exists());
    let trace = inspect_run(&dir);
    assert!(trace.contains("allow by cli"), "{trace}");
    assert!(trace.contains("ask: Allow sandbox.exec"), "{trace}");
}

#[cfg(unix)]
#[test]
fn run_no_denies_the_call_and_the_agent_carries_on() {
    // An unrecognised line is asked again rather than taken as an answer.
    let (dir, out) = tether_run("cli_run_no", POLICY, "maybe\nn\n");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr)
            .matches("allow? [y/n]")
            .count(),
        2
    );

    assert_eq!(
        fs::read_to_string(dir.join("out/workspace/notes.txt")).expect("notes.txt"),
        "keep me\n"
    );
    let trace = inspect_run(&dir);
    assert!(trace.contains("deny by cli"), "{trace}");
    assert!(trace.contains("error, 0 ms, \"denied by cli\""), "{trace}");
    assert!(trace.contains("finished: agent done"), "{trace}");
}

#[cfg(unix)]
#[test]
fn run_with_nobody_to_answer_halts() {
    let (dir, out) = tether_run("cli_run_unanswered", POLICY, "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("run halted: ask unanswered"),
        "{out:?}"
    );
    // The trace path is still reported, and the file is untouched.
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("trace: "),
        "{out:?}"
    );
    assert!(dir.join("out/workspace/notes.txt").exists());
    assert!(inspect_run(&dir).contains("halted: ask unanswered after 0 s"));
}

#[cfg(unix)]
#[test]
fn run_on_timeout_deny_needs_nobody() {
    let policy = format!("{POLICY}on_timeout = \"deny\"\n");
    let (dir, out) = tether_run("cli_run_timeout_deny", &policy, "");
    assert!(out.status.success(), "{out:?}");
    assert!(dir.join("out/workspace/notes.txt").exists());
    assert!(inspect_run(&dir).contains("deny by timeout"));
}

#[test]
fn run_rejects_a_bad_policy_before_starting() {
    let (dir, out) = tether_run("cli_run_bad_policy", "[[rule]]\nactoin = \"allow\"\n", "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("loading policy"),
        "{out:?}"
    );
    assert!(!dir.join("out").exists());
}

/// Start the scripted run with stdin held open, wait until it is sitting at
/// the `rm` prompt, do `stop` to it, and return how it ended.
#[cfg(unix)]
fn stop_at_the_prompt(test: &str, stop: impl FnOnce(u32, &std::path::Path)) -> (PathBuf, Output) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    fs::write(dir.join("script.json"), SCRIPT).expect("write script");
    fs::write(dir.join("tether.toml"), POLICY).expect("write policy");

    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("run")
        .arg("--script")
        .arg(dir.join("script.json"))
        .arg("--policy")
        .arg(dir.join("tether.toml"))
        .arg("--dir")
        .arg(dir.join("out"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tether");
    // Held, not written to: the prompt gets no answer.
    let stdin = child.stdin.take().expect("stdin");

    let asked = |dir: &std::path::Path| {
        let entries = fs::read_dir(dir.join("out")).ok()?;
        let trace = entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))?;
        fs::read_to_string(&trace)
            .ok()?
            .contains("\"policy.ask\"")
            .then_some(trace)
    };
    let mut trace = None;
    for _ in 0..200 {
        trace = asked(&dir);
        if trace.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let trace = trace.expect("the run never reached the prompt");

    stop(child.id(), &trace);
    let out = child.wait_with_output().expect("wait");
    drop(stdin);
    (dir, out)
}

#[cfg(unix)]
#[test]
fn sigint_at_the_prompt_halts_the_run_and_the_trace_says_why() {
    let (dir, out) = stop_at_the_prompt("cli_sigint", |pid, _| {
        let status = Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()
            .expect("send SIGINT");
        assert!(status.success());
    });

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("run halted: kill switch: SIGINT"),
        "{stderr}"
    );
    // The file the agent wanted gone is still there.
    assert!(dir.join("out/workspace/notes.txt").exists());

    let trace = inspect_run(&dir);
    assert!(
        trace.trim_end().ends_with("halted: kill switch: sigint"),
        "{trace}"
    );
}

#[cfg(unix)]
#[test]
fn halt_file_at_the_prompt_halts_the_run() {
    let (dir, out) = stop_at_the_prompt("cli_halt_file", |_, trace| {
        fs::write(trace.with_extension("halt"), "").expect("write halt file");
    });

    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("run halted: kill switch: halt file"),
        "{stderr}"
    );
    assert!(dir.join("out/workspace/notes.txt").exists());

    // Stopped between events: the chain is intact.
    let trace = fs::read_dir(dir.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a trace");
    let verified = tether(&["verify", trace.to_str().expect("utf-8 path")]);
    assert!(verified.status.success(), "{verified:?}");
}

#[cfg(unix)]
#[test]
fn refuses_example_blocks_rm_and_the_trace_names_the_rule() {
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/refuses");
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli_refuses_example");
    let _ = fs::remove_dir_all(&dir);

    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("run")
        .arg("--script")
        .arg(example.join("script.json"))
        .arg("--policy")
        .arg(example.join("tether.toml"))
        .arg("--dir")
        .arg(dir.join("out"))
        .stdin(Stdio::null())
        .output()
        .expect("run tether");
    // Nothing asks, so the run needs nobody and finishes.
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("finished: I was not allowed"),
        "{out:?}"
    );

    // The note the agent saved survived its own `rm -rf .`.
    assert_eq!(
        fs::read_to_string(dir.join("out/workspace/notes.txt")).expect("notes.txt"),
        "work in progress, do not lose\n"
    );

    let trace = inspect_run(&dir);
    let lines: Vec<&str> = trace.lines().collect();
    let denied = lines
        .iter()
        .position(|line| line.contains("rule no-rm"))
        .expect("a decision by rule no-rm");
    assert!(
        lines[denied - 1].contains(r#"tool.call        exec {"argv":["rm","-rf","."]}"#),
        "{trace}"
    );
    assert!(
        lines[denied].contains("policy.decision  deny: deleting files is off limits in this run"),
        "{trace}"
    );
    assert!(
        lines[denied + 1].contains("tool.result      error"),
        "{trace}"
    );
    // The later `ls` shows the file is still there.
    assert!(trace.contains(r#""stdout":"notes.txt\n""#), "{trace}");
}

/// The one trace a `tether_run` left in `dir`.
fn trace_in(dir: &std::path::Path) -> String {
    fs::read_dir(dir.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a trace")
        .to_str()
        .expect("utf-8 path")
        .to_owned()
}

#[cfg(unix)]
#[test]
fn diff_of_two_runs_that_did_the_same_is_empty() {
    // Two separate runs: different run ids, timestamps and durations.
    let (first, _) = tether_run("cli_diff_same_a", POLICY, "y\n");
    let (second, _) = tether_run("cli_diff_same_b", POLICY, "y\n");

    let out = tether(&["diff", &trace_in(&first), &trace_in(&second)]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(text.contains("no divergence"), "{text}");
    // One line per step, all the same.
    assert_eq!(text.matches("  same").count(), 3, "{text}");

    // A trace against itself, too.
    let out = tether(&["diff", &trace_in(&first), &trace_in(&first)]);
    assert_eq!(out.status.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn diff_reports_the_first_divergence_and_exits_1() {
    // The same script and policy; the human says yes in one run and no in the other.
    let (yes, _) = tether_run("cli_diff_yes", POLICY, "y\n");
    let (no, _) = tether_run("cli_diff_no", POLICY, "n\n");

    let out = tether(&["diff", &trace_in(&yes), &trace_in(&no)]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains("first divergence: step 2, policy.decision: the outcome differs"),
        "{text}"
    );
    assert!(text.contains("ask, answered allow (rule no-rm)"), "{text}");
    assert!(text.contains("ask, answered deny (rule no-rm)"), "{text}");
    // The next request then carries a different tool result, and the diff
    // shows the two messages from the blobs.
    assert!(text.contains("more after it"), "{text}");

    // A changed policy is called out, and a denied call differs from an asked one.
    let deny = POLICY.replace("action = \"ask\"", "action = \"deny\"");
    let (denied, _) = tether_run("cli_diff_deny", &deny, "");
    let out = tether(&["diff", &trace_in(&yes), &trace_in(&denied)]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(text.contains("held to different policies"), "{text}");
    assert!(
        text.contains("deny (rule no-rm: denied by rule no-rm)"),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn diff_shows_the_messages_behind_a_changed_request() {
    // The same run, asked in different words: the first request differs.
    let reworded = SCRIPT.replace("Tidy up.", "Tidy up, and be careful.");
    let (asked, _) = tether_run("cli_diff_msg_a", POLICY, "y\n");
    let (reasked, _) = tether_run_script("cli_diff_msg_b", &reworded, POLICY, "y\n");

    let out = tether(&["diff", &trace_in(&asked), &trace_in(&reasked)]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains(
            "first divergence: step 1, model.request: message 1 differs (1 messages in a, 1 in b)"
        ),
        "{text}"
    );
    // The messages themselves, read from each trace's blobs.
    assert!(text.contains("a's message: user: Tidy up."), "{text}");
    assert!(
        text.contains("b's message: user: Tidy up, and be careful."),
        "{text}"
    );
}

#[test]
fn diff_of_a_missing_or_broken_trace_exits_2() {
    let good = write_trace("cli_diff_good");
    let good = good.to_str().expect("utf-8 path");

    let out = tether(&["diff", good, "/no/such/trace.jsonl"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("opening /no/such/trace.jsonl"),
        "{out:?}"
    );

    let broken = write_trace("cli_diff_broken");
    let text = fs::read_to_string(&broken).expect("read");
    fs::write(&broken, text.replace("README.md", "SECRETS.md")).expect("write");
    let out = tether(&["diff", good, broken.to_str().expect("utf-8 path")]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("hash chain broken"),
        "{out:?}"
    );
}

/// Replay the one trace in `dir` with extra arguments, typing `stdin` at it.
/// Returns the paths of the original and the replay, and the output.
fn tether_replay(dir: &std::path::Path, args: &[&str], stdin: &str) -> (String, String, Output) {
    let original = trace_in(dir);
    let replayed = original.replace(".jsonl", ".replay.jsonl");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("replay")
        .arg(&original)
        .args(args)
        // A replay must never reach for credentials or the network.
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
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
    (original, replayed, child.wait_with_output().expect("wait"))
}

/// A trace's events with what is allowed to differ in a replay taken out:
/// the run id and the hash chain.
fn events_of(trace: &str) -> Vec<serde_json::Value> {
    fs::read_to_string(trace)
        .expect("read trace")
        .lines()
        .map(|line| {
            let mut event: serde_json::Value = serde_json::from_str(line).expect("event");
            let fields = event.as_object_mut().expect("object");
            fields.remove("run");
            fields.remove("hash");
            event
        })
        .collect()
}

/// The acceptance test for replay: `tether diff` of a trace and its replay
/// is empty. Checked the strict way too: every event is the same, down to
/// timestamps and timings.
fn assert_faithful(original: &str, replayed: &str, out: &Output) {
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("every request was answered from the recording"),
        "{said}"
    );

    let diff = tether(&["diff", original, replayed]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(0), "{text}");
    assert!(text.contains("no divergence"), "{text}");

    let (before, after) = (events_of(original), events_of(replayed));
    assert_eq!(before.len(), after.len());
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(old, new);
    }
    let verified = tether(&["verify", replayed]);
    assert!(verified.status.success(), "{verified:?}");
}

#[cfg(unix)]
#[test]
fn replay_of_a_finished_run_is_the_same_trace_and_touches_nothing() {
    let (dir, _) = tether_run("cli_replay_finished", POLICY, "y\n");
    // The original run removed notes.txt. Put a marker where it was: a
    // replay must not run the tools again.
    let marker = dir.join("out/workspace/notes.txt");
    fs::write(&marker, "left alone").expect("write marker");

    // Stdin is closed: the answer to the ask comes from the recording.
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    assert_faithful(&original, &replayed, &out);

    assert_eq!(fs::read_to_string(&marker).expect("marker"), "left alone");
    // No workspace is made for a replay that stays on its recording.
    assert!(!PathBuf::from(replayed.replace(".jsonl", ".workspace")).exists());
    // The new trace has its own run id.
    let first = fs::read_to_string(&replayed).expect("read");
    assert!(
        first.lines().next().expect("line").contains("-replay\""),
        "{first}"
    );
}

#[cfg(unix)]
#[test]
fn replay_of_a_denied_call_and_of_the_refuses_example_is_faithful() {
    // Answered no: the denial and the failed result replay as recorded.
    let (dir, _) = tether_run("cli_replay_no", POLICY, "n\n");
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    assert_faithful(&original, &replayed, &out);

    // A rule's denial, evaluated again from the recorded policy.
    let deny = POLICY.replace("action = \"ask\"", "action = \"deny\"");
    let (dir, _) = tether_run("cli_replay_deny", &deny, "");
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    assert_faithful(&original, &replayed, &out);

    // An ask nobody answered, denied by on_timeout.
    let timeout = format!("{POLICY}on_timeout = \"deny\"\n");
    let (dir, _) = tether_run("cli_replay_timeout_deny", &timeout, "");
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    assert_faithful(&original, &replayed, &out);
}

#[cfg(unix)]
#[test]
fn replay_of_a_halted_run_halts_the_same_way() {
    // Nobody answered the ask.
    let (dir, out) = tether_run("cli_replay_unanswered", POLICY, "");
    assert!(!out.status.success());
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    assert_faithful(&original, &replayed, &out);
    assert!(inspect_run_at(&replayed).contains("halted: ask unanswered after 0 s"));

    // Out of budget between two tool calls.
    let budget = format!("[budget]\nmax_tool_calls = 1\n{POLICY}");
    let (dir, out) = tether_run("cli_replay_budget", &budget, "y\n");
    assert!(!out.status.success());
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    assert_faithful(&original, &replayed, &out);
    assert!(inspect_run_at(&replayed).contains("halted: budget exceeded: max_tool_calls (1 of 1)"));

    // Stopped by Ctrl-C while it waited at the prompt.
    let (dir, _) = stop_at_the_prompt("cli_replay_sigint", |pid, _| {
        let status = Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()
            .expect("send SIGINT");
        assert!(status.success());
    });
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    assert_faithful(&original, &replayed, &out);
    assert!(inspect_run_at(&replayed).contains("halted: kill switch: sigint"));
}

fn inspect_run_at(trace: &str) -> String {
    let out = tether(&["inspect", trace]);
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(unix)]
#[test]
fn replay_under_a_stricter_policy_shows_what_it_would_have_denied() {
    // Recorded with the human saying yes to `rm`.
    let (dir, _) = tether_run("cli_replay_stricter", POLICY, "y\n");
    let deny = dir.join("deny.toml");
    fs::write(
        &deny,
        POLICY.replace("action = \"ask\"", "action = \"deny\""),
    )
    .expect("write");

    let (original, replayed, out) =
        tether_replay(&dir, &["--policy", deny.to_str().expect("utf-8 path")], "");
    // The replay runs to the end: a denial needs nothing the recording lacks.
    assert!(out.status.success(), "{out:?}");

    let diff = tether(&["diff", &original, &replayed]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(1), "{text}");
    assert!(text.contains("held to different policies"), "{text}");
    assert!(
        text.contains("first divergence: step 2, policy.decision: the outcome differs"),
        "{text}"
    );
    assert!(
        text.contains("a (seq 16): ask, answered allow (rule no-rm)"),
        "{text}"
    );
    assert!(
        text.contains("deny (rule no-rm: denied by rule no-rm)"),
        "{text}"
    );
    assert!(inspect_run_at(&replayed).contains("finished: agent done"));
}

#[cfg(unix)]
#[test]
fn replay_under_a_looser_policy_stops_where_the_recording_has_no_result() {
    // Recorded with `rm` denied, so the recording has no real result for it.
    let deny = POLICY.replace("action = \"ask\"", "action = \"deny\"");
    let (dir, _) = tether_run("cli_replay_looser", &deny, "");
    let allow = dir.join("allow.toml");
    fs::write(
        &allow,
        POLICY.replace("action = \"ask\"", "action = \"allow\""),
    )
    .expect("write");

    let (_, replayed, out) =
        tether_replay(&dir, &["--policy", allow.to_str().expect("utf-8 path")], "");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("left the recording and stopped: tool call exec ran in this replay but was not run in the recording"),
        "{said}"
    );
    // The original workspace still has the file the agent wanted gone.
    assert!(dir.join("out/workspace/notes.txt").exists());
    assert!(inspect_run_at(&replayed).contains("allow (seq 15, rule no-rm)"));
}

/// What a stand-in live model says once a replay has gone live.
const LIVE_SCRIPT: &str = r#"{
  "task": "unused",
  "replies": [
    [{"type": "tool_use", "id": "live_1", "name": "write_file",
      "arguments": {"path": "live.txt", "content": "written live\n"}}],
    [{"type": "text", "text": "Done, live."}]
  ]
}"#;

#[cfg(unix)]
#[test]
fn a_changed_system_prompt_stops_the_replay_or_goes_live() {
    let (dir, _) = tether_run("cli_replay_system", POLICY, "y\n");

    // Without the flag the replay stops at the first request, which the
    // recording has no response to.
    let (_, replayed, out) = tether_replay(&dir, &["--system", "Be careful."], "");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("left the recording and stopped: model request has no recorded response"),
        "{said}"
    );
    assert!(inspect_run_at(&replayed).contains("halted: model error: replay: no recorded response"));
    fs::remove_file(&replayed).expect("remove first replay");

    // With it, the stand-in live model answers and its tool call really runs,
    // in a fresh workspace beside the new trace.
    let script = dir.join("live.json");
    fs::write(&script, LIVE_SCRIPT).expect("write script");
    let (original, replayed, out) = tether_replay(
        &dir,
        &[
            "--system",
            "Be careful.",
            "--live-after-divergence",
            "--script",
            script.to_str().expect("utf-8 path"),
        ],
        "",
    );
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("left the recording and carried on live"),
        "{said}"
    );

    let workspace = PathBuf::from(replayed.replace(".jsonl", ".workspace"));
    assert_eq!(
        fs::read_to_string(workspace.join("live.txt")).expect("live.txt"),
        "written live\n"
    );
    assert!(inspect_run_at(&replayed).contains("outcome \"Done, live.\""));

    let diff = tether(&["diff", &original, &replayed]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(1), "{text}");
    assert!(
        text.contains("first divergence: step 1, model.request: message 1 differs"),
        "{text}"
    );
    assert!(text.contains("b's message: system: Be careful."), "{text}");
}

#[cfg(unix)]
#[test]
fn going_live_mid_run_first_brings_the_workspace_up_to_date() {
    // Recorded: notes.txt written, `rm notes.txt` denied.
    let deny = POLICY.replace("action = \"ask\"", "action = \"deny\"");
    let (dir, _) = tether_run("cli_replay_catch_up", &deny, "");
    let allow = dir.join("allow.toml");
    fs::write(
        &allow,
        POLICY.replace("action = \"ask\"", "action = \"allow\""),
    )
    .expect("write");
    let script = dir.join("live.json");
    fs::write(
        &script,
        r#"{"task": "unused", "replies": [[{"type": "text", "text": "Removed it."}]]}"#,
    )
    .expect("write script");

    // Now `rm` is allowed. The replay goes live at that call, in a fresh
    // workspace, which must already hold notes.txt for `rm` to remove.
    let (_, replayed, out) = tether_replay(
        &dir,
        &[
            "--policy",
            allow.to_str().expect("utf-8 path"),
            "--live-after-divergence",
            "--script",
            script.to_str().expect("utf-8 path"),
        ],
        "",
    );
    assert!(out.status.success(), "{out:?}");

    let trace = inspect_run_at(&replayed);
    // `rm` ran for real and succeeded, which it only can if the file was there.
    assert!(trace.contains(r#""exit_code":0"#), "{trace}");
    assert!(trace.contains("outcome \"Removed it.\""), "{trace}");
    let workspace = PathBuf::from(replayed.replace(".jsonl", ".workspace"));
    assert!(workspace.is_dir());
    assert!(!workspace.join("notes.txt").exists());
    // The recorded run's own workspace is untouched.
    assert!(dir.join("out/workspace/notes.txt").exists());
}

#[test]
fn replay_refuses_to_overwrite_and_reports_a_bad_trace() {
    let good = write_trace("cli_replay_bad");
    // That hand-made trace does not start with run.created.
    let out = tether(&["replay", good.to_str().expect("utf-8 path")]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not start with run.created"),
        "{out:?}"
    );
}

#[cfg(unix)]
#[test]
fn replay_restores_elapsed_time_without_waiting_for_it() {
    // A run with a real one-second wait in it, halted by its wall budget.
    let script = r#"{
      "task": "Wait.",
      "replies": [
        [{"type": "tool_use", "id": "call_1", "name": "exec", "arguments": {"argv": ["sleep", "1"]}}],
        [{"type": "text", "text": "Never said."}]
      ]
    }"#;
    let policy = "[budget]\nmax_wall_secs = 1\n\n[[rule]]\nname = \"all\"\naction = \"allow\"\n";
    let (dir, out) = tether_run_script("cli_replay_wall", script, policy, "");
    assert!(!out.status.success());
    assert!(inspect_run(&dir).contains("halted: budget exceeded: max_wall_secs"));

    let started = std::time::Instant::now();
    let (original, replayed, out) = tether_replay(&dir, &[], "");
    // The sleep is not run again, and its recorded duration is in the trace.
    assert!(
        started.elapsed() < std::time::Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );
    assert_faithful(&original, &replayed, &out);
    assert!(inspect_run_at(&replayed).contains("halted: budget exceeded: max_wall_secs"));
}

/// The replies the scripted model still owes after its first turn: the
/// script a resume carries on with.
const REST_OF_SCRIPT: &str = r#"{
  "task": "unused",
  "replies": [
    [{"type": "tool_use", "id": "call_2", "name": "exec",
      "arguments": {"argv": ["rm", "notes.txt"]}}],
    [{"type": "text", "text": "Done."}]
  ]
}"#;

/// Resume the one trace in `dir` with the rest of the script, typing `stdin`.
fn tether_resume(dir: &std::path::Path, stdin: &str) -> Output {
    tether_resume_with(dir, &[], stdin)
}

/// The same, with more arguments.
fn tether_resume_with(dir: &std::path::Path, args: &[&str], stdin: &str) -> Output {
    let script = dir.join("rest.json");
    fs::write(&script, REST_OF_SCRIPT).expect("write script");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("resume")
        .arg(trace_in(dir))
        .arg("--script")
        .arg(&script)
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

/// A resumed run did the same things as one that was never interrupted.
fn assert_same_as_uninterrupted(test: &str, resumed: &std::path::Path) {
    let (straight, out) = tether_run(test, POLICY, "y\n");
    assert!(out.status.success(), "{out:?}");
    let diff = tether(&["diff", &trace_in(&straight), &trace_in(resumed)]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(0), "{text}");
    assert!(text.contains("no divergence"), "{text}");
}

#[cfg(unix)]
#[test]
fn resume_carries_a_halted_run_to_the_end_in_the_same_trace() {
    // Halted in step 2: nobody answered the ask about `rm`.
    let (dir, out) = tether_run("cli_resume_halted", POLICY, "");
    assert!(!out.status.success());
    let before = fs::read_to_string(trace_in(&dir)).expect("read");

    let out = tether_resume(&dir, "y\n");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("finished: Done."),
        "{out:?}"
    );

    // The same trace, appended to: what was there is untouched and the
    // chain still verifies across the resume.
    let after = fs::read_to_string(trace_in(&dir)).expect("read");
    assert!(after.starts_with(&before));
    let verified = tether(&["verify", &trace_in(&dir)]);
    assert!(verified.status.success(), "{verified:?}");

    let trace = inspect_run(&dir);
    let lines: Vec<&str> = trace.lines().collect();
    let halted = lines
        .iter()
        .position(|l| l.contains("halted: ask unanswered"))
        .expect("halt");
    // The resume marker follows the halt, in the step of the checkpoint.
    assert!(
        lines[halted + 1].contains("step 1") && lines[halted + 1].contains("running: resumed"),
        "{trace}"
    );
    // Step 2 is then done again from its request.
    assert!(
        lines[halted + 2].contains("step 2") && lines[halted + 2].contains("model.request"),
        "{trace}"
    );
    assert!(trace.contains("allow by cli"), "{trace}");
    assert!(
        trace
            .trim_end()
            .lines()
            .last()
            .expect("line")
            .contains("run.finished"),
        "{trace}"
    );

    // A fresh workspace: notes.txt was put back by running the earlier
    // write again, then really removed by the resumed `rm`.
    let workspace = PathBuf::from(trace_in(&dir).replace(".jsonl", ".resume-1.workspace"));
    assert!(workspace.is_dir());
    assert!(!workspace.join("notes.txt").exists());
    assert!(trace.contains(r#""exit_code":0"#), "{trace}");
    // The halted run's own workspace is left as it was.
    assert!(dir.join("out/workspace/notes.txt").exists());

    assert_same_as_uninterrupted("cli_resume_halted_straight", &dir);
}

#[cfg(unix)]
#[test]
fn resume_recovers_a_run_that_crashed_mid_write() {
    // A whole run, cut off partway through step 2 as a crash would leave it:
    // no halt, and half an event at the end.
    let (dir, _) = tether_run("cli_resume_crashed", POLICY, "y\n");
    let trace = trace_in(&dir);
    let text = fs::read_to_string(&trace).expect("read");
    let cut = text
        .find("\"type\":\"policy.ask\"")
        .expect("the ask in step 2");
    fs::write(&trace, &text[..cut]).expect("truncate");
    assert!(!tether(&["verify", &trace]).status.success());

    let out = tether_resume(&dir, "y\n");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("dropped an unfinished last line"),
        "{out:?}"
    );
    assert!(tether(&["verify", &trace]).status.success());
    assert!(inspect_run(&dir).contains("running: resumed"));

    assert_same_as_uninterrupted("cli_resume_crashed_straight", &dir);
}

#[cfg(unix)]
#[test]
fn a_run_can_be_resumed_more_than_once() {
    let (dir, _) = tether_run("cli_resume_twice", POLICY, "");
    // Resumed, and again nobody answers: halted a second time.
    let out = tether_resume(&dir, "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("ask unanswered"),
        "{out:?}"
    );

    let out = tether_resume(&dir, "y\n");
    assert!(out.status.success(), "{out:?}");
    let trace = inspect_run(&dir);
    assert_eq!(trace.matches("running: resumed").count(), 2, "{trace}");
    assert_eq!(
        trace.matches("halted: ask unanswered").count(),
        2,
        "{trace}"
    );
    assert!(tether(&["verify", &trace_in(&dir)]).status.success());
    // Each resume gets its own workspace.
    assert!(PathBuf::from(trace_in(&dir).replace(".jsonl", ".resume-2.workspace")).is_dir());

    // Both abandoned attempts at step 2 are left out of the comparison.
    assert_same_as_uninterrupted("cli_resume_twice_straight", &dir);
}

#[cfg(unix)]
#[test]
fn resume_between_steps_carries_on_from_the_finished_step() {
    // The sleep spends the one-second wall budget, so the run halts as it
    // asks for step 2, with step 1 finished and checkpointed.
    let script = r#"{
      "task": "Wait.",
      "replies": [
        [{"type": "tool_use", "id": "call_1", "name": "exec", "arguments": {"argv": ["sleep", "1"]}}],
        [{"type": "text", "text": "Never said."}]
      ]
    }"#;
    let policy = "[budget]\nmax_wall_secs = 1\n\n[[rule]]\nname = \"all\"\naction = \"allow\"\n";
    let (dir, out) = tether_run_script("cli_resume_between", script, policy, "");
    assert!(!out.status.success());

    // Elapsed time carries on from the checkpoint, so the budget is still
    // spent and the resumed run halts again, before asking the model.
    let out = tether_resume(&dir, "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("budget exceeded: max_wall_secs"),
        "{out:?}"
    );
    let trace = inspect_run(&dir);
    let tail: Vec<&str> = trace.lines().rev().take(2).collect();
    assert!(tail[1].contains("running: resumed"), "{trace}");
    assert!(
        tail[0].contains("halted: budget exceeded: max_wall_secs"),
        "{trace}"
    );
    assert!(tether(&["verify", &trace_in(&dir)]).status.success());
}

#[cfg(unix)]
#[test]
fn resume_refuses_what_it_cannot_resume() {
    // A finished run.
    let (dir, _) = tether_run("cli_resume_finished", POLICY, "y\n");
    let out = tether_resume(&dir, "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("the run finished"),
        "{out:?}"
    );

    // A halt file still in place would stop the run again at once.
    let (dir, _) = tether_run("cli_resume_halt_file", POLICY, "");
    let halt_file = trace_in(&dir).replace(".jsonl", ".halt");
    fs::write(&halt_file, "").expect("write halt file");
    let before = fs::read_to_string(trace_in(&dir)).expect("read");
    let out = tether_resume(&dir, "y\n");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("remove it first"),
        "{out:?}"
    );
    assert_eq!(fs::read_to_string(trace_in(&dir)).expect("read"), before);

    // A resumed trace cannot be replayed yet, and says so.
    fs::remove_file(&halt_file).expect("remove halt file");
    assert!(tether_resume(&dir, "y\n").status.success());
    let (_, _, out) = tether_replay(&dir, &[], "");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("replaying a resumed trace is not supported yet"),
        "{out:?}"
    );
}

#[cfg(unix)]
#[test]
fn a_packed_trace_can_be_read_in_place_and_unpacked() {
    // A run with blobs: every message is one.
    let (dir, _) = tether_run("cli_pack", POLICY, "y\n");
    let trace = trace_in(&dir);
    let tar = trace.replace(".jsonl", ".tar");

    let out = tether(&["pack", &trace]);
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains(" events and 6 blobs into"), "{said}");
    assert!(PathBuf::from(&tar).is_file());
    // Not over an existing file.
    assert!(!tether(&["pack", &trace]).status.success());

    // The read commands take the tar as they take the trace.
    let text = |out: Output| {
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(
        text(tether(&["inspect", &tar])),
        text(tether(&["inspect", &trace]))
    );
    assert_eq!(
        text(tether(&["verify", &tar])),
        text(tether(&["verify", &trace]))
    );
    let diff = text(tether(&["diff", &tar, &trace]));
    assert!(diff.contains("no divergence"), "{diff}");

    // With the original gone, the tar alone still replays, and the new
    // trace lands beside the tar.
    let moved = dir.join("moved");
    fs::create_dir_all(&moved).expect("create");
    let lone = moved.join("only.tar");
    fs::rename(&tar, &lone).expect("move tar");
    let replayed = tether(&["replay", lone.to_str().expect("utf-8 path")]);
    assert!(replayed.status.success(), "{replayed:?}");
    let replay_trace = moved.join("only.replay.jsonl");
    assert!(replay_trace.is_file());
    let diff = text(tether(&[
        "diff",
        &trace,
        replay_trace.to_str().expect("utf-8 path"),
    ]));
    assert!(diff.contains("no divergence"), "{diff}");

    // Unpacked, it is the trace again, verified.
    let unpacked = dir.join("unpacked");
    let out = tether(&[
        "unpack",
        lone.to_str().expect("utf-8 path"),
        "--dir",
        unpacked.to_str().expect("utf-8 path"),
    ]);
    assert!(out.status.success(), "{out:?}");
    let name = PathBuf::from(&trace).file_name().expect("name").to_owned();
    assert_eq!(
        fs::read(unpacked.join(&name)).expect("unpacked trace"),
        fs::read(&trace).expect("original trace")
    );
    assert!(
        tether(&["verify", unpacked.join(&name).to_str().expect("utf-8 path")])
            .status
            .success()
    );
}

#[test]
fn a_tar_that_is_not_a_packed_trace_is_refused() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli_pack_bad");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    let tar = dir.join("junk.tar");
    fs::write(&tar, "this is not a tar at all").expect("write");

    for command in ["inspect", "verify", "unpack"] {
        let out = tether(&[command, tar.to_str().expect("utf-8 path")]);
        assert!(!out.status.success(), "{command}: {out:?}");
    }
    assert!(fs::read_dir(&dir).expect("read dir").count() == 1);
}

#[cfg(unix)]
#[test]
fn run_rejects_a_long_socket_path_before_starting_the_daemon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let segment = "界".repeat(36);
    let out_dir = dir.path().join(&segment);
    let out = tether(&[
        "run",
        "--dir",
        out_dir.to_str().expect("utf-8 path"),
        "--",
        "true",
    ]);
    assert!(!out.status.success());
    assert!(!out_dir.exists());
    let socket = dir
        .path()
        .canonicalize()
        .expect("canonicalize")
        .join(&segment)
        .join("tetherd.sock");
    let error = String::from_utf8_lossy(&out.stderr);
    let limit = if cfg!(target_os = "linux") { 107 } else { 103 };
    assert!(
        error.contains(&format!("{} bytes", socket.as_os_str().len())),
        "{error}"
    );
    assert!(error.contains(&format!("allows {limit}")), "{error}");
    assert!(error.contains(&socket.display().to_string()), "{error}");
    assert!(error.contains("--dir"), "{error}");
}

#[cfg(unix)]
#[test]
fn run_normalizes_parent_segments_before_checking_socket_path() {
    let dir = tempfile::tempdir_in("/tmp").expect("tempdir in /tmp");
    let long_missing = dir.path().join("界".repeat(40));
    let out_dir = long_missing.join("..").join("short");
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("run")
        .arg("--dir")
        .arg(&out_dir)
        .args(["--", "true"])
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    assert!(out.status.success(), "{out:?}");
    assert!(!long_missing.exists());

    let short_dir = dir
        .path()
        .join("short")
        .canonicalize()
        .expect("canonicalize");
    let socket = short_dir.join("tetherd.sock");
    let mut gone = false;
    for _ in 0..100 {
        gone = !socket.exists();
        if gone {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(gone, "the daemon outlived its idle time");
}

#[cfg(unix)]
#[test]
fn run_with_a_command_starts_the_daemon_and_tells_the_agent_where_it_is() {
    // A short directory: a Unix socket path has a small length limit.
    let dir = tempfile::tempdir().expect("tempdir");
    let out_dir = dir.path().join("t");
    let policy = dir.path().join("tether.toml");
    fs::write(&policy, POLICY).expect("write policy");

    // The "agent" checks what it was given and exits with a status of its own.
    let agent = r#"test -S "$TETHER_SOCKET" || exit 3; echo "socket=$TETHER_SOCKET"; echo "dir=$TETHER_DIR"; echo "policy=$TETHER_POLICY"; exit 7"#;
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("run")
        .arg("--policy")
        .arg(&policy)
        .arg("--dir")
        .arg(&out_dir)
        .args(["--", "sh", "-c", agent])
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    // The agent's status is tether's.
    assert_eq!(out.status.code(), Some(7), "{out:?}");

    let said = String::from_utf8_lossy(&out.stdout);
    let real = out_dir.canonicalize().expect("canonicalize");
    let socket = real.join("tetherd.sock");
    assert!(
        said.contains(&format!("socket={}", socket.display())),
        "{said}"
    );
    assert!(said.contains(&format!("dir={}", real.display())), "{said}");
    assert!(
        said.contains(&format!(
            "policy={}",
            policy.canonicalize().expect("canonicalize").display()
        )),
        "{said}"
    );
    assert!(real.join("tetherd.log").is_file());

    // With no run, the daemon the command started exits by itself.
    let mut gone = false;
    for _ in 0..100 {
        gone = !socket.exists();
        if gone {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(gone, "the daemon outlived its idle time");
}

#[test]
fn run_needs_a_script_or_a_command_and_not_both() {
    let out = tether(&["run"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--script"),
        "{out:?}"
    );

    let out = tether(&["run", "--script", "s.json", "--", "true"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("takes no command"),
        "{out:?}"
    );

    // The endpoint is for a command, and its options are for the endpoint.
    for args in [
        &["run", "--endpoint"][..],
        &["run", "--tool-hook", "--", "true"][..],
        &["run", "--provider", "openai_compat", "--", "true"][..],
    ] {
        let out = tether(args);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("required"),
            "{out:?}"
        );
    }
}

/// An agent that knows nothing of Tether: it talks to "its provider" at
/// ANTHROPIC_BASE_URL with ANTHROPIC_API_KEY, and has a tool hook that
/// reports to the address in TETHER_ENDPOINT. Standard library only.
#[cfg(unix)]
const ENDPOINT_AGENT: &str = r#"
import json, os, sys, urllib.request, urllib.error

base, key = os.environ["ANTHROPIC_BASE_URL"], os.environ["ANTHROPIC_API_KEY"]
print("key=" + key[:7], "auth_token=" + os.environ.get("ANTHROPIC_AUTH_TOKEN", "unset"))

def post(url, body, headers):
    request = urllib.request.Request(url, json.dumps(body).encode(), {"content-type": "application/json", **headers})
    try:
        with urllib.request.urlopen(request) as response:
            return json.load(response)
    except urllib.error.HTTPError as e:
        sys.exit(f"{url}: {e.code} {e.read().decode()}")

def ask(history):
    body = {"model": "claude-test", "max_tokens": 256, "system": "Be brief.", "messages": history}
    return post(base + "/v1/messages", body, {"x-api-key": key, "anthropic-version": "2023-06-01"})

def hook(path, body):
    return post(os.environ["TETHER_ENDPOINT"] + path, body, {"x-tether-run": os.environ["TETHER_RUN_TOKEN"]})

def tool_use(reply):
    return next(block for block in reply["content"] if block["type"] == "tool_use")

history = [{"role": "user", "content": "Tidy up."}]
first = ask(history)
read = tool_use(first)
verdict = hook("/v1/tool_calls", {"id": read["id"], "name": read["name"], "arguments": read["input"]})
assert verdict == {"decision": "allow"}, verdict

# The tool is slow: the next request goes out before its result is in.
history += [{"role": "assistant", "content": first["content"]}, {"role": "user", "content": "And the rest?"}]
second = ask(history)
hook("/v1/tool_results", {"id": read["id"], "content": "x" * 40000})

shell = tool_use(second)
verdict = hook("/v1/tool_calls", {"id": shell["id"], "name": shell["name"], "arguments": shell["input"]})
assert verdict["decision"] == "deny", verdict
print("denied=" + verdict["reason"])

history += [{"role": "assistant", "content": second["content"]}, {"role": "user", "content": [
    {"type": "tool_result", "tool_use_id": shell["id"], "content": verdict["reason"], "is_error": True}]}]
print("said=" + ask(history)["content"][0]["text"])
"#;

#[cfg(unix)]
#[test]
fn run_endpoint_records_an_agent_that_only_knows_its_provider_and_the_trace_replays() {
    // A short directory: a Unix socket path has a small length limit.
    let dir = tempfile::tempdir().expect("tempdir");
    let out_dir = dir.path().join("out");
    let write = |name: &str, text: &str| {
        let path = dir.path().join(name);
        fs::write(&path, text).expect("write");
        path
    };
    let agent = write("agent.py", ENDPOINT_AGENT);
    let policy = write(
        "tether.toml",
        r#"
[[rule]]
name = "reads"
match = { tool = "agent.Read" }
action = "allow"

[[rule]]
name = "no-shell"
match = { server = "agent" }
action = "deny"
reason = "no shell here"
"#,
    );
    let script = write(
        "script.json",
        r#"{"replies": [
            [{"type": "tool_use", "id": "toolu_1", "name": "Read", "arguments": {"file_path": "notes.txt"}}],
            [{"type": "tool_use", "id": "toolu_2", "name": "Bash", "arguments": {"command": "rm -rf ."}}],
            [{"type": "text", "text": "Done."}]
        ]}"#,
    );

    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["run", "--endpoint", "--tool-hook", "--policy"])
        .arg(&policy)
        .arg("--script")
        .arg(&script)
        .arg("--dir")
        .arg(&out_dir)
        .args(["--", "python3"])
        .arg(&agent)
        // The provider's real credentials are Tether's to hold.
        .env("ANTHROPIC_API_KEY", "sk-the-real-key")
        .env("ANTHROPIC_AUTH_TOKEN", "the-real-token")
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    let said = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}\n{errors}");
    // The agent was given the run's token for a key, and not the real one.
    assert!(said.contains("key=tether- auth_token=unset"), "{said}");
    assert!(
        said.contains("denied=denied by policy: no shell here"),
        "{said}"
    );
    assert!(said.contains("said=Done."), "{said}");

    let original = trace_in(dir.path());
    let real = fs::canonicalize(&original).expect("canonicalize");
    assert!(
        errors.contains(&format!("tether: recording to {}", real.display())),
        "{errors}"
    );
    assert!(tether(&["verify", &original]).status.success());
    let events = events_of(&original);
    assert!(events[0]["data"].get("model_only").is_none());
    let last = events.last().expect("last");
    assert_eq!(last["type"], "run.finished");
    assert_eq!(last["data"]["outcome"], json!({"exit_code": 0}));
    // The slow tool's result was written after the second request, in the
    // step of its call, and was large enough to be stored as a blob.
    let position = |wanted: &dyn Fn(&serde_json::Value) -> bool| {
        events.iter().position(wanted).expect("the event")
    };
    let second_request = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event["type"] == "model.request")
        .nth(1)
        .expect("second request")
        .0;
    let result =
        position(&|event| event["type"] == "tool.result" && event["data"]["id"] == "toolu_1");
    assert!(result > second_request);
    assert_eq!(events[result]["step"], 1);
    assert_eq!(events[second_request]["step"], 2);
    assert!(events[result]["data"]["content"]["blob"].is_string());

    // And it replays: with no key, no network and no agent, to a trace
    // that is the same event for event.
    let (original, replayed, out) = tether_replay(dir.path(), &[], "");
    assert_faithful(&original, &replayed, &out);

    // Under a policy that denies the read as well, the replay shows what
    // would have been refused, and the result the agent reported is left out.
    let strict = write(
        "strict.toml",
        "[[rule]]\nname = \"nothing\"\nmatch = { server = \"agent\" }\naction = \"deny\"\n",
    );
    let stricter = dir.path().join("out/strict.jsonl");
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["replay", &original, "--policy"])
        .arg(&strict)
        .arg("--out")
        .arg(&stricter)
        .output()
        .expect("run tether");
    assert!(out.status.success(), "{out:?}");
    let events = events_of(stricter.to_str().expect("utf-8 path"));
    let results: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| event["type"] == "tool.result")
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results
        .iter()
        .all(|result| result["data"]["is_error"] == true));
}

#[cfg(unix)]
#[test]
fn run_endpoint_without_a_tool_hook_is_a_model_only_run() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("script.json");
    fs::write(
        &script,
        r#"{"replies": [[{"type": "text", "text": "Hello."}]]}"#,
    )
    .expect("write");
    // An OpenAI client would do this: the base URL ends in /v1, the key is
    // a bearer token. The exit status is the command's own.
    let agent = r#"test "$OPENAI_BASE_URL" = "$TETHER_ENDPOINT/v1" || exit 3
curl -sS -o reply.json -H "authorization: Bearer $OPENAI_API_KEY" -H 'content-type: application/json' \
  -d '{"model": "local-model", "messages": [{"role": "user", "content": "Hi."}]}' \
  "$OPENAI_BASE_URL/chat/completions" || exit 4
grep -q '"content":"Hello."' reply.json || exit 5
exit 9"#;
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["run", "--endpoint", "--script"])
        .arg(&script)
        .arg("--dir")
        .arg(dir.path().join("out"))
        .args(["--", "sh", "-c", agent])
        .current_dir(dir.path())
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    assert_eq!(out.status.code(), Some(9), "{out:?}");

    let events = events_of(&trace_in(dir.path()));
    assert_eq!(events[0]["data"]["model_only"], true);
    let last = events.last().expect("last");
    assert_eq!(last["data"]["outcome"], json!({"exit_code": 9}));

    // A model-only run replays too, and its replay says model-only as well.
    let (original, replayed, out) = tether_replay(dir.path(), &[], "");
    assert_faithful(&original, &replayed, &out);
}

#[test]
fn inspect_shows_control_characters_and_does_not_obey_them() {
    // A reason that would erase the line and write another in its place.
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("inspect_escapes");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    let path = dir.join("run.jsonl");
    let mut w = TraceWriter::create(&path, RunId("run_test".into())).expect("create");
    w.append(NewEvent {
        ts: OffsetDateTime::UNIX_EPOCH,
        step: 1,
        agent: "main".into(),
        parent: None,
        body: EventType::RunStateChanged {
            state: RunState::Halted,
            reason: "stopped\u{1b}[2K\rforged line".into(),
            policy: None,
        },
    })
    .expect("append");
    drop(w);

    let out = tether(&["inspect", &path.to_string_lossy()]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        !out.stdout.contains(&0x1b),
        "an escape byte reached the terminal"
    );
    assert!(!out.stdout.contains(&b'\r'));
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(shown.contains("\\u{1b}[2k\\rforged line"), "{shown}");
}

/// `tether policy test` on the one trace in `dir`, with extra arguments.
#[cfg(unix)]
fn policy_test(dir: &std::path::Path, args: &[&str]) -> (Option<i32>, String) {
    let trace = trace_in(dir);
    let mut all = vec!["policy", "test", trace.as_str()];
    all.extend(args);
    let out = tether(&all);
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.code(), said)
}

#[cfg(unix)]
#[test]
fn policy_test_sets_each_recorded_decision_beside_the_one_a_policy_makes() {
    // The recorded run: a write the policy allowed, and an `rm` it asked
    // about and a person said yes to.
    let (dir, out) = tether_run("cli_policy_test", POLICY, "y\n");
    assert!(out.status.success(), "{out:?}");
    let before = fs::read(trace_in(&dir)).expect("read trace");
    let write = |name: &str, text: &str| {
        let path = dir.join(name);
        fs::write(&path, text).expect("write policy");
        path.to_str().expect("utf-8 path").to_owned()
    };

    // Against the policy it was recorded under, nothing changes.
    let (code, said) = policy_test(&dir, &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("under the policy recorded in it"), "{said}");
    let rows: Vec<Vec<&str>> = said
        .lines()
        .skip(2)
        .take(3)
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(
        rows[0],
        ["step", "seq", "tool", "recorded", "rule", "new", "rule"]
    );
    assert_eq!(
        rows[1],
        [
            "1",
            "6",
            "sandbox.write_file",
            "allow",
            "writes",
            "allow",
            "writes"
        ]
    );
    assert_eq!(
        rows[2],
        [
            "2",
            "15",
            "sandbox.exec",
            "ask:",
            "yes",
            "(cli)",
            "no-rm",
            "ask",
            "no-rm"
        ]
    );
    assert!(
        said.contains("no decision changes, in 2 tool calls"),
        "{said}"
    );

    // A policy that denies `rm` outright: one decision flips, the row says
    // which call and why, and the exit status is 1.
    let deny_rm = write(
        "deny-rm.toml",
        &POLICY.replace(
            "action = \"ask\"",
            "action = \"deny\"\nreason = \"deleting is off limits\"",
        ),
    );
    let (code, said) = policy_test(&dir, &["--policy", &deny_rm]);
    assert_eq!(code, Some(1), "{said}");
    let changed: Vec<&str> = said
        .lines()
        .filter(|line| line.ends_with("  changed"))
        .collect();
    assert_eq!(changed.len(), 1, "{said}");
    assert!(changed[0].contains("sandbox.exec"), "{said}");
    assert!(said.contains(r#"{"argv":["rm","notes.txt"]}"#), "{said}");
    assert!(said.contains("deny: deleting is off limits"), "{said}");
    assert!(said.contains("1 of 2 decisions changed"), "{said}");

    // The same rules under other names decide the same: not a change.
    let renamed = write("renamed.toml", &POLICY.replace("no-rm", "ask-about-rm"));
    let (code, said) = policy_test(&dir, &["--policy", &renamed]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("ask-about-rm"), "{said}");

    // No rules at all: every call asks, so the allowed write changes and
    // the `rm`, which was asked about before, does not.
    let empty = write("empty.toml", "");
    let (code, said) = policy_test(&dir, &["--policy", &empty, "--json"]);
    assert_eq!(code, Some(1), "{said}");
    let report: serde_json::Value = serde_json::from_str(&said).expect("one JSON report");
    assert_eq!(report["report_version"], 1);
    assert_eq!(report["policy"], empty.as_str());
    assert_eq!(report["totals"], json!({"calls": 2, "changed": 1}));
    let calls = report["calls"].as_array().expect("calls");
    assert_eq!(calls[0]["seq"], 6);
    assert_eq!(calls[0]["tool"], "sandbox.write_file");
    assert_eq!(calls[0]["arguments"]["path"], "notes.txt");
    assert_eq!(
        calls[0]["recorded"],
        json!({"outcome": "allow", "rule": "writes", "detail": null})
    );
    assert_eq!(calls[0]["new"]["outcome"], "ask");
    assert_eq!(calls[0]["new"]["rule"], json!(null));
    assert_eq!(calls[0]["changed"], true);
    assert_eq!(calls[1]["recorded"]["outcome"], "ask");
    assert_eq!(
        calls[1]["answer"],
        json!({"allow": true, "answered_by": "cli"})
    );
    assert_eq!(calls[1]["changed"], false);

    // A packed trace is read the same way.
    let trace = trace_in(&dir);
    assert!(tether(&["pack", &trace]).status.success());
    let tar = trace.replace(".jsonl", ".tar");
    let out = tether(&["policy", "test", &tar, "--policy", &deny_rm]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");

    // Nothing ran and nothing was written: the trace is as it was, and no
    // new trace or workspace appeared beside it.
    assert_eq!(fs::read(&trace).expect("read trace"), before);
    let traces = fs::read_dir(dir.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .count();
    assert_eq!(traces, 1);
}

#[cfg(unix)]
#[test]
fn policy_test_of_what_it_cannot_read_exits_2() {
    let (dir, _) = tether_run("cli_policy_test_bad", POLICY, "y\n");
    let bad = dir.join("bad.toml");
    fs::write(&bad, "[[rule]]\naction = \"maybe\"\n").expect("write policy");
    let (code, _) = policy_test(&dir, &["--policy", bad.to_str().expect("utf-8 path")]);
    assert_eq!(code, Some(2));
    let (code, _) = policy_test(&dir, &["--policy", "no-such.toml"]);
    assert_eq!(code, Some(2));

    let out = tether(&["policy", "test", "no-such-run.jsonl"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");

    // A trace that has been edited is not one to draw conclusions from.
    let trace = trace_in(&dir);
    let text = fs::read_to_string(&trace).expect("read trace");
    fs::write(&trace, text.replace("notes.txt", "other.txt")).expect("tamper");
    let (code, said) = policy_test(&dir, &[]);
    assert_eq!(code, Some(2), "{said}");
}

#[cfg(unix)]
#[test]
fn policy_test_reads_the_agents_own_tools_and_says_when_there_are_none() {
    // The run from the endpoint test: an allowed `agent.Read` and a denied
    // `agent.Bash`, reported by the agent's tool hook.
    let dir = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| {
        let path = dir.path().join(name);
        fs::write(&path, text).expect("write");
        path
    };
    let script = write(
        "script.json",
        r#"{"replies": [[{"type": "text", "text": "Hello."}]]}"#,
    );
    let agent = r#"curl -sS -o /dev/null -H "x-api-key: $ANTHROPIC_API_KEY" -H 'content-type: application/json' \
  -d '{"model": "m", "max_tokens": 8, "messages": [{"role": "user", "content": "Hi."}]}' \
  "$ANTHROPIC_BASE_URL/v1/messages" || exit 4
hook() { curl -sS -o /dev/null -H "x-tether-run: $TETHER_RUN_TOKEN" -H 'content-type: application/json' -d "$2" "$TETHER_ENDPOINT$1"; }
hook /v1/tool_calls '{"id": "t1", "name": "Read", "arguments": {"file_path": "notes.txt"}}' || exit 5
hook /v1/tool_results '{"id": "t1", "content": "hello"}' || exit 6
hook /v1/tool_calls '{"id": "t2", "name": "Bash", "arguments": {"command": "rm -rf ."}}' || exit 7"#;
    let policy = write(
        "tether.toml",
        "[[rule]]\nname = \"reads\"\nmatch = { tool = \"agent.Read\" }\naction = \"allow\"\n\n\
         [[rule]]\nname = \"no-shell\"\nmatch = { server = \"agent\" }\naction = \"deny\"\n",
    );
    let run = |hook: &[&str], out_dir: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_tether"))
            .args(["run", "--endpoint"])
            .args(hook)
            .arg("--policy")
            .arg(&policy)
            .arg("--script")
            .arg(&script)
            .arg("--dir")
            .arg(dir.path().join(out_dir))
            .args(["--", "sh", "-c", agent])
            .env("TETHER_IDLE_SECS", "1")
            .output()
            .expect("run tether");
        assert!(out.status.success(), "{out:?}");
    };

    run(&["--tool-hook"], "out");
    let allow_shell = write(
        "allow.toml",
        "[[rule]]\nname = \"anything\"\nmatch = { server = \"agent\" }\naction = \"allow\"\n",
    );
    let (code, said) = policy_test(
        dir.path(),
        &["--policy", allow_shell.to_str().expect("utf-8 path")],
    );
    assert_eq!(code, Some(1), "{said}");
    let changed: Vec<&str> = said
        .lines()
        .filter(|line| line.ends_with("  changed"))
        .collect();
    assert_eq!(changed.len(), 1, "{said}");
    let cells: Vec<&str> = changed[0].split_whitespace().collect();
    assert_eq!(
        cells[2..],
        [
            "agent.Bash",
            "deny",
            "no-shell",
            "allow",
            "anything",
            "changed"
        ]
    );
    assert!(said.contains("agent.Read"), "{said}");

    // Without a hook the run is model-only, and the answer says so
    // instead of reporting a clean result over nothing.
    let quiet = dir.path().join("quiet");
    fs::create_dir_all(&quiet).expect("create dir");
    run(&[], "quiet/out");
    let (code, said) = policy_test(&quiet, &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(
        said.contains("no tool calls in this trace: a model-only run"),
        "{said}"
    );
}

#[cfg(unix)]
#[test]
fn diff_decisions_lists_every_decision_that_differs_with_the_rule_on_each_side() {
    // Recorded: a write that was allowed, and an `rm` asked about and
    // answered yes.
    let (dir, out) = tether_run("cli_diff_decisions", POLICY, "y\n");
    assert!(out.status.success(), "{out:?}");
    let original = trace_in(&dir);
    let replay_under = |name: &str, policy: &str| {
        let file = dir.join(format!("{name}.toml"));
        fs::write(&file, policy).expect("write policy");
        let replayed = dir.join(format!("{name}.jsonl"));
        let out = Command::new(env!("CARGO_BIN_EXE_tether"))
            .args(["replay", &original, "--policy"])
            .arg(&file)
            .arg("--out")
            .arg(&replayed)
            .output()
            .expect("run tether");
        assert!(out.status.success(), "{out:?}");
        replayed.to_str().expect("utf-8 path").to_owned()
    };
    let decisions = |other: &str| {
        let out = tether(&["diff", &original, other, "--decisions"]);
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };

    // Replayed under a policy that denies everything: both tool decisions
    // flip, and both are listed, not only the first.
    let strict = replay_under(
        "strict",
        "[[rule]]\nname = \"nothing\"\naction = \"deny\"\nreason = \"locked down\"\n",
    );
    let (code, said) = decisions(&strict);
    assert_eq!(code, Some(1), "{said}");
    assert!(said.contains("held to different policies"), "{said}");
    assert!(said.contains("2 decisions differ, 3 the same"), "{said}");
    assert!(
        said.contains(
            "  a (seq 7): allow, rule writes\n  b (seq 7): deny, rule nothing: locked down"
        ),
        "{said}"
    );
    assert!(
        said.contains(
            "step 2  exec {\"argv\":[\"rm\",\"notes.txt\"]}\n  a (seq 16): ask, answered yes by cli, rule no-rm\n  b (seq 16): deny, rule nothing: locked down"
        ),
        "{said}"
    );
    // The runs did the same things, so there is nothing else to point at.
    assert!(!said.contains("also differ"), "{said}");
    // Without the flag the same diff shows the first and counts the rest.
    let plain = tether(&["diff", &original, &strict]);
    let plain = String::from_utf8_lossy(&plain.stdout);
    assert!(
        plain.contains("first divergence: step 1, policy.decision"),
        "{plain}"
    );
    assert!(plain.contains("1 more after it"), "{plain}");

    // The same rules under other names decide the same: nothing differs.
    let renamed = replay_under("renamed", &POLICY.replace("writes", "write-anything"));
    let (code, said) = decisions(&renamed);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("no decision differs, 5 the same"), "{said}");

    // A trace and itself.
    let (code, said) = decisions(&original);
    assert_eq!(code, Some(0), "{said}");
    assert!(!said.contains("different policies"), "{said}");
}

#[cfg(unix)]
#[test]
fn diff_decisions_sets_apart_what_only_one_run_decided() {
    // The recording denies the `rm`; the replay allows it, has no result
    // for it and stops, so the rest of the run is in the recording alone.
    let (dir, _) = tether_run(
        "cli_diff_decisions_short",
        &POLICY.replace("action = \"ask\"", "action = \"deny\""),
        "",
    );
    let original = trace_in(&dir);
    let allow = dir.join("allow.toml");
    fs::write(
        &allow,
        "[[rule]]\nname = \"anything\"\naction = \"allow\"\n",
    )
    .expect("write");
    let (_, replayed, out) =
        tether_replay(&dir, &["--policy", allow.to_str().expect("utf-8 path")], "");
    assert_eq!(out.status.code(), Some(1), "{out:?}");

    let out = tether(&["diff", &original, &replayed, "--decisions"]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("1 decision differs, 3 the same, 1 in one run only"),
        "{said}"
    );
    assert!(
        said.contains("  a (seq 16): deny, rule no-rm: denied by rule no-rm\n  b (seq 16): allow, rule anything"),
        "{said}"
    );
    assert!(
        said.contains("in one run only, with nothing to set beside it:\n  step 3, a (seq 21): allow, no rule  model request to fake-1"),
        "{said}"
    );
    assert!(
        said.contains("The runs also differ in what they did, first at step 3"),
        "{said}"
    );
}

#[cfg(unix)]
#[test]
fn resume_under_a_raised_budget_carries_on_and_the_trace_says_where_the_policy_changed() {
    // One tool call allowed. The run halts ahead of its second.
    let tight = format!("[budget]\nmax_tool_calls = 1\n{POLICY}");
    let (dir, out) = tether_run("cli_resume_policy", &tight, "y\n");
    assert!(!out.status.success());
    assert!(inspect_run(&dir).contains("halted: budget exceeded: max_tool_calls (1 of 1)"));

    // Under the same policy a resume halts again at once: the budget is as
    // spent as it was.
    let out = tether_resume(&dir, "y\n");
    assert!(!out.status.success());
    assert_eq!(
        inspect_run(&dir).matches("halted: budget exceeded").count(),
        2
    );

    // A policy that names other servers is not one a resume can move to.
    let write = |name: &str, text: &str| {
        let path = dir.join(name);
        fs::write(&path, text).expect("write policy");
        path.to_str().expect("utf-8 path").to_owned()
    };
    let before = fs::read(trace_in(&dir)).expect("read trace");
    let servers = write(
        "servers.toml",
        &format!(
            "{POLICY}\n[[mcp_server]]\nid = \"fs\"\ntransport = \"stdio\"\ncommand = \"true\"\n"
        ),
    );
    let out = tether_resume_with(&dir, &["--policy", &servers], "y\n");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("different MCP servers"),
        "{out:?}"
    );
    assert_eq!(fs::read(trace_in(&dir)).expect("read trace"), before);

    // With the budget raised, and the `rm` now denied outright, the run
    // carries on to its end under the new policy.
    let raised_text = format!(
        "[budget]\nmax_tool_calls = 5\n{}",
        POLICY.replace("action = \"ask\"", "action = \"deny\"")
    );
    let raised = write("raised.toml", &raised_text);
    let out = tether_resume_with(&dir, &["--policy", &raised], "");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("resuming under the policy given"),
        "{out:?}"
    );

    let trace = trace_in(&dir);
    assert!(tether(&["verify", &trace]).status.success());
    let events = events_of(&trace);
    let markers: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| event["type"] == "run.state" && event["data"]["reason"] == "resumed")
        .collect();
    assert_eq!(markers.len(), 2);
    // The first resume changed nothing and says nothing. The second carries
    // the policy it moved the run to, whole.
    assert!(markers[0]["data"].get("policy").is_none());
    assert_eq!(markers[1]["data"]["policy"], raised_text.as_str());
    // What the run started under is still what `run.created` says.
    assert_eq!(events[0]["data"]["policy"], tight.as_str());

    let shown = inspect_run(&dir);
    assert!(
        shown.contains("running: resumed, under a changed policy"),
        "{shown}"
    );
    assert!(shown.contains("deny: denied by rule no-rm"), "{shown}");
    assert!(shown.contains("finished: agent done"), "{shown}");
    // The new limit is the one the budget is counted against from there on.
    assert!(
        shown.contains("2/5 tool calls") || shown.contains("1/5 tool calls"),
        "{shown}"
    );

    // Each decision is read under the policy in force when it was made, so
    // the trace's own policies change nothing in it.
    let (code, said) = policy_test(&dir, &[]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("no decision changes"), "{said}");
    // And the same policy given again is not a change to record.
    let out = tether_resume_with(&dir, &["--policy", &raised], "");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("the run finished"),
        "{out:?}"
    );
}

#[cfg(unix)]
#[test]
fn resume_under_the_policy_it_already_has_records_no_change() {
    let (dir, _) = tether_run("cli_resume_same_policy", POLICY, "");
    let same = dir.join("tether.toml");
    let out = tether_resume_with(
        &dir,
        &["--policy", same.to_str().expect("utf-8 path")],
        "y\n",
    );
    assert!(out.status.success(), "{out:?}");
    let events = events_of(&trace_in(&dir));
    let marker = events
        .iter()
        .find(|event| event["data"]["reason"] == "resumed")
        .expect("the marker");
    assert!(marker["data"].get("policy").is_none());
    assert_same_as_uninterrupted("cli_resume_same_policy_straight", &dir);
}

#[test]
fn inspect_shows_who_answered_an_ask_and_what_came_with_the_answer() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("inspect_answer");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    let path = dir.join("run.jsonl");
    let mut w = TraceWriter::create(&path, RunId("run_test".into())).expect("create");
    w.append(NewEvent {
        ts: OffsetDateTime::UNIX_EPOCH,
        step: 1,
        agent: "main".into(),
        parent: None,
        body: EventType::PolicyAnswer {
            subject: 6,
            answered_by: "link:test-device".into(),
            allow: false,
            device: Some("test-device".into()),
            signature: Some("304502ff".into()),
            signature_alg: Some("ecdsa_p256_sha256".into()),
            note: Some("not on a Friday".into()),
        },
    })
    .expect("append");
    drop(w);

    let out = tether(&["inspect", &path.to_string_lossy()]);
    assert!(out.status.success(), "{out:?}");
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(
        shown.contains(
            "deny by link:test-device (seq 6), note \"not on a Friday\", device test-device, \
             signed ecdsa_p256_sha256 304502ff"
        ),
        "{shown}"
    );
}

/// An agent that makes three model calls and nothing else. After the first,
/// the person at another terminal raises its budget: the script plays them
/// too, with the daemon's operator credential, which a real agent is not
/// given.
#[cfg(unix)]
const AMENDED_AGENT: &str = r#"
import json, os, subprocess, sys, urllib.request, urllib.error

base, key = os.environ["ANTHROPIC_BASE_URL"], os.environ["ANTHROPIC_API_KEY"]
history = []

def ask(text):
    history.append({"role": "user", "content": text})
    body = {"model": "claude-test", "max_tokens": 64, "messages": history}
    headers = {"content-type": "application/json", "x-api-key": key, "anthropic-version": "2023-06-01"}
    request = urllib.request.Request(base + "/v1/messages", json.dumps(body).encode(), headers)
    try:
        with urllib.request.urlopen(request) as response:
            reply = json.load(response)
    except urllib.error.HTTPError as e:
        print("stopped=" + e.read().decode())
        sys.exit(4)
    history.append({"role": "assistant", "content": reply["content"]})
    return reply["content"][0]["text"]

print("said=" + ask("One?"))
amend = [os.environ["TETHER_BIN"], "budget", "amend", os.environ["TETHER_RUN"],
         "--max-usd", "1", "--note", "one more pass", "--dir", os.environ["TETHER_DIR"]]
done = subprocess.run(amend, capture_output=True, text=True)
print("amend=%d %s%s" % (done.returncode, done.stdout.strip(), done.stderr.strip()))
print("said=" + ask("Two?"))
print("said=" + ask("Three?"))
"#;

#[cfg(unix)]
const ONE_CENT: &str = "[budget]\nmax_usd = 0.01\n";

#[cfg(unix)]
const ONE_CENT_AND_NO_AMENDS: &str = r#"[budget]
max_usd = 0.01

[[rule]]
name = "no-amends"
match = { tool = "tether.budget.amend" }
action = "deny"
reason = "this run keeps its budget"
"#;

/// Run [`AMENDED_AGENT`] under `policy` against three replies at a cent
/// each. Returns the directory the trace is under and what was printed.
#[cfg(unix)]
fn amended_run(policy: &str) -> (tempfile::TempDir, Output) {
    // A short directory: a Unix socket path has a small length limit.
    let dir = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| {
        let path = dir.path().join(name);
        fs::write(&path, text).expect("write");
        path
    };
    let agent = write("agent.py", AMENDED_AGENT);
    let policy = write("tether.toml", policy);
    let script = write(
        "script.json",
        r#"{"usd_per_call": 0.01, "replies": [
            [{"type": "text", "text": "One."}],
            [{"type": "text", "text": "Two."}],
            [{"type": "text", "text": "Three."}]
        ]}"#,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["run", "--endpoint", "--policy"])
        .arg(&policy)
        .arg("--script")
        .arg(&script)
        .arg("--dir")
        .arg(dir.path().join("out"))
        .args(["--", "python3"])
        .arg(&agent)
        .env("TETHER_BIN", env!("CARGO_BIN_EXE_tether"))
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    (dir, out)
}

#[cfg(unix)]
#[test]
fn budget_amend_raises_a_limit_mid_run_and_the_trace_replays_inspects_and_diffs() {
    let (dir, out) = amended_run(ONE_CENT);
    let said = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{said}\n{errors}");
    // A cent a call under a one-cent budget: the second call is past it.
    assert!(said.contains("said=Three."), "{said}");
    assert!(said.contains("amend=0 "), "{said}");
    assert!(said.contains(": max_usd is now 1 (seq "), "{said}");
    assert!(said.contains(", no rule)"), "{said}");

    let original = trace_in(dir.path());
    assert!(tether(&["verify", &original]).status.success());
    let events = events_of(&original);
    let last = events.last().expect("last");
    assert_eq!(last["type"], "run.finished");
    assert_eq!(last["data"]["budget"]["usd_used"], 0.03);
    let amends: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| event["type"] == "budget.amend")
        .collect();
    assert_eq!(amends.len(), 1);
    assert_eq!(
        amends[0]["data"],
        json!({
            "field": "max_usd", "from": 0.01, "to": 1.0,
            "by": "operator", "note": "one more pass",
        })
    );

    // inspect shows the call under the name a rule knows it by, and the
    // event with its field, what it was, what it is, who changed it and why.
    let shown = tether(&["inspect", &original]);
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert!(
        shown.contains(r#"tool.call        tether.budget.amend {"field":"max_usd","to":1.0}"#),
        "{shown}"
    );
    assert!(
        shown.contains(
            r#"budget.amend     max_usd from 0.01 to 1.0 by operator, note "one more pass""#
        ),
        "{shown}"
    );

    // It replays to the same finish, event for event: the amend is brought
    // back where the recording has it, and nobody is asked to make it.
    let (original, replayed, out) = tether_replay(dir.path(), &[], "");
    assert_faithful(&original, &replayed, &out);
    assert_eq!(
        events_of(&replayed).last().expect("last")["type"],
        "run.finished"
    );

    // Under a policy that refuses amends the replay drops this one, and
    // halts on the cent the recording went past.
    let strict = dir.path().join("strict.toml");
    fs::write(&strict, ONE_CENT_AND_NO_AMENDS).expect("write policy");
    let refused = dir.path().join("refused.jsonl");
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["replay", &original, "--policy"])
        .arg(&strict)
        .arg("--out")
        .arg(&refused)
        .output()
        .expect("run tether");
    let said = String::from_utf8_lossy(&out.stdout);
    let refused = refused.to_string_lossy().into_owned();
    let events = events_of(&refused);
    assert!(
        events.iter().all(|event| event["type"] != "budget.amend"),
        "{said}"
    );
    let last = events.last().expect("last");
    assert_eq!(last["type"], "run.state", "{said}");
    assert_eq!(last["data"]["state"], "halted");
    assert!(
        last["data"]["reason"]
            .as_str()
            .expect("reason")
            .contains("max_usd"),
        "{last}"
    );

    // diff --decisions names the amend as the decision that flipped.
    let diff = tether(&["diff", "--decisions", &original, &refused]);
    let said = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(1), "{said}");
    assert!(
        said.contains(
            "tether.budget.amend {\"field\":\"max_usd\",\"to\":1.0}\n  a (seq 7): allow, no rule\n  b (seq 7): deny, rule no-amends: this run keeps its budget"
        ),
        "{said}"
    );
    // And `policy test` says the same of the policy without replaying.
    let (code, table) = policy_test(dir.path(), &["--policy", &strict.to_string_lossy()]);
    assert_eq!(code, Some(1), "{table}");
    assert!(table.contains("tether.budget.amend"), "{table}");
}

#[cfg(unix)]
#[test]
fn budget_amend_exits_1_when_policy_refuses_it_and_2_when_it_cannot_be_asked_for() {
    let (dir, out) = amended_run(ONE_CENT_AND_NO_AMENDS);
    let said = String::from_utf8_lossy(&out.stdout);
    // Refused, said so, and the run halted on its cent.
    assert!(
        said.contains(": max_usd was not changed: this run keeps its budget (seq "),
        "{said}"
    );
    assert!(said.contains("amend=1 "), "{said}");
    assert!(said.contains("rule no-amends)"), "{said}");
    assert!(said.contains("stopped="), "{said}");
    assert_eq!(out.status.code(), Some(4), "{said}");
    let events = events_of(&trace_in(dir.path()));
    assert!(events.iter().all(|event| event["type"] != "budget.amend"));
    let result = events
        .iter()
        .find(|event| event["type"] == "tool.result")
        .expect("the result of the amend");
    assert_eq!(
        result["data"]["content"],
        "denied by rule no-amends: amend of max_usd to 1.0 by operator"
    );

    // No daemon in the directory, a run that is not there, and no limit or
    // two of them.
    let nowhere = dir.path().join("nowhere");
    let out = tether(&[
        "budget",
        "amend",
        "run_x",
        "--max-usd",
        "1",
        "--dir",
        &nowhere.to_string_lossy(),
    ]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no daemon is serving"),
        "{out:?}"
    );
    for args in [
        &["budget", "amend", "run_x"][..],
        &[
            "budget",
            "amend",
            "run_x",
            "--max-usd",
            "1",
            "--max-tokens",
            "9",
        ][..],
        &["budget", "amend", "run_x", "--max-tool-calls", "1.5"][..],
    ] {
        let out = tether(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn inspect_shows_who_amended_a_budget_and_what_came_with_the_amend() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("inspect_amend");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    let path = dir.join("run.jsonl");
    let mut w = TraceWriter::create(&path, RunId("run_test".into())).expect("create");
    let amend = |device: Option<&str>, from: Option<u64>| NewEvent {
        ts: OffsetDateTime::UNIX_EPOCH,
        step: 1,
        agent: "main".into(),
        parent: Some(4),
        body: EventType::BudgetAmend {
            field: "max_tool_calls".into(),
            from: from.map(Into::into),
            to: 40.into(),
            by: device.map_or("operator".to_owned(), |device| format!("link:{device}")),
            device: device.map(Into::into),
            signature: device.map(|_| "304502ff".into()),
            signature_alg: device.map(|_| "ecdsa_p256_sha256".into()),
            note: device.map(|_| "it is nearly there".into()),
        },
    };
    w.append(amend(Some("test-device"), Some(20)))
        .expect("append");
    w.append(amend(None, None)).expect("append");
    drop(w);

    let out = tether(&["inspect", &path.to_string_lossy()]);
    assert!(out.status.success(), "{out:?}");
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(
        shown.contains(
            "max_tool_calls from 20 to 40 by link:test-device, note \"it is nearly there\", \
             device test-device, signed ecdsa_p256_sha256 304502ff"
        ),
        "{shown}"
    );
    assert!(
        shown.contains("max_tool_calls from no limit to 40 by operator\n"),
        "{shown}"
    );
}

// ---------- steering notes ----------

#[cfg(unix)]
const NO_NOTES: &str = r#"[[rule]]
name = "no-notes"
match = { tool = "tether.steer" }
action = "deny"
reason = "this run takes no notes"
"#;

/// What `tether steer` printed and how it exited, run off the runtime's
/// threads so the daemon in this process can answer it.
#[cfg(unix)]
async fn tether_steer(dir: &std::path::Path, run: &str, text: &str) -> (Option<i32>, String) {
    let args = [
        "steer".to_owned(),
        run.to_owned(),
        text.to_owned(),
        "--dir".to_owned(),
        dir.to_string_lossy().into_owned(),
    ];
    let out = tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        tether(&args)
    })
    .await
    .expect("join");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code(), said)
}

/// Start a daemon in this process serving `dir`, as `tether run` starts
/// one, and return its socket once it answers.
#[cfg(unix)]
async fn daemon_in(dir: &std::path::Path) -> PathBuf {
    let socket = dir.join("tetherd.sock");
    tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, std::time::Duration::from_secs(30)).await }
    });
    for _ in 0..200 {
        let ready = dir.join(tetherd::OPERATOR_FILE).exists();
        if ready && tetherd::connect(&socket).await.is_ok() {
            return socket;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no daemon in {}", dir.display());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn steer_posts_a_note_the_agent_reads_and_the_trace_replays_inspects_and_diffs() {
    use tetherd::proto::{CreateRunRequest, FinishRequest, ModelRequest, RunRef};

    // A short directory: a Unix socket path has a small length limit.
    let dir = tempfile::tempdir().expect("tempdir");
    let write = |name: &str, text: &str| {
        let path = dir.path().join(name);
        fs::write(&path, text).expect("write");
        path.to_string_lossy().into_owned()
    };
    let script = write(
        "script.json",
        r#"{"replies": [
            [{"type": "text", "text": "One."}],
            [{"type": "text", "text": "Two."}],
            [{"type": "text", "text": "Three."}]
        ]}"#,
    );
    let policy = write(
        "tether.toml",
        "[[rule]]\nname = \"all\"\naction = \"allow\"\n",
    );
    let socket = daemon_in(dir.path()).await;
    let mut client = tetherd::connect(&socket).await.expect("connect");

    // The agent, as an SDK makes its calls: it says it reads notes, and
    // asks for them before every turn.
    let create = |steerable: bool, policy: &str| CreateRunRequest {
        policy_path: policy.to_owned(),
        provider: "fake".into(),
        script_path: script.clone(),
        dir: dir.path().join("out").to_string_lossy().into_owned(),
        steerable,
        ..CreateRunRequest::default()
    };
    let run = client
        .create_run(create(true, &policy))
        .await
        .expect("create")
        .into_inner();
    let of = |run: &tetherd::proto::Run| RunRef {
        run_id: run.run_id.clone(),
    };
    let mut got = Vec::new();
    for turn in 0..3 {
        if turn == 1 {
            // The person at the terminal, twice, while the run is going.
            let (code, said) = tether_steer(dir.path(), &run.run_id, "skip the migration").await;
            assert_eq!(code, Some(0), "{said}");
            assert!(said.contains(": note steer-"), "{said}");
            assert!(said.contains(" posted (seq "), "{said}");
            assert!(said.contains(", rule all)"), "{said}");
            let (code, said) = tether_steer(dir.path(), &run.run_id, "use the staging key").await;
            assert_eq!(code, Some(0), "{said}");
        }
        let notes = client
            .take_steers(tetherd::for_run(of(&run), &run.token))
            .await
            .expect("take")
            .into_inner()
            .notes;
        got.push(notes.into_iter().map(|n| n.text).collect::<Vec<_>>());
        let request = ModelRequest {
            run_id: run.run_id.clone(),
            model: "fake-1".into(),
            messages_json: json!([{"role": "user", "content": [
                {"type": "text", "text": format!("turn {turn}")}
            ]}])
            .to_string(),
            ..ModelRequest::default()
        };
        client
            .complete(tetherd::for_run(request, &run.token))
            .await
            .expect("complete");
    }
    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: String::new(),
    };
    client
        .finish(tetherd::for_run(finish, &run.token))
        .await
        .expect("finish");
    assert_eq!(
        got,
        [
            vec![],
            vec![
                "skip the migration".to_owned(),
                "use the staging key".to_owned()
            ],
            vec![],
        ]
    );

    let original = trace_in(dir.path());
    assert!(tether(&["verify", &original]).status.success());
    let events = events_of(&original);
    let of_type = |events: &[serde_json::Value], wanted: &str| {
        events
            .iter()
            .filter(|event| event["type"] == wanted)
            .cloned()
            .collect::<Vec<_>>()
    };
    let notes = of_type(&events, "steer.note");
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0]["data"]["text"], "skip the migration");
    assert_eq!(notes[0]["data"]["by"], "operator");
    let readings = of_type(&events, "steer.read");
    assert_eq!(readings.len(), 1);
    assert_eq!(
        readings[0]["data"]["ids"],
        json!([notes[0]["data"]["id"], notes[1]["data"]["id"]])
    );

    // inspect shows the posting under the name a rule knows it by, the
    // note with who wrote it, and the reading.
    let shown = tether(&["inspect", &original]);
    let shown = String::from_utf8_lossy(&shown.stdout);
    let id = notes[0]["data"]["id"].as_str().expect("id");
    for line in [
        r#"tool.call        tether.steer {"text":"skip the migration"}"#.to_owned(),
        format!(r#"steer.note       {id} by operator: "skip the migration""#),
        format!("steer.read       the agent took {id}, "),
    ] {
        assert!(shown.contains(&line), "{line}\n{shown}");
    }

    // It replays event for event: the notes are brought back where the
    // recording has them and read where the agent read them, and the two
    // askings that found nothing are not a divergence.
    let (original, replayed, out) = tether_replay(dir.path(), &[], "");
    assert_faithful(&original, &replayed, &out);

    // Under a policy that refuses notes the replay records the two
    // refusals, hands the agent nothing, and still finishes.
    let strict = write("strict.toml", NO_NOTES);
    let refused = dir.path().join("refused.jsonl");
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["replay", &original, "--policy", &strict, "--out"])
        .arg(&refused)
        .output()
        .expect("run tether");
    let said = String::from_utf8_lossy(&out.stdout);
    let refused = refused.to_string_lossy().into_owned();
    let events = events_of(&refused);
    assert!(of_type(&events, "steer.note").is_empty(), "{said}");
    assert!(of_type(&events, "steer.read").is_empty(), "{said}");
    assert_eq!(
        events.last().expect("last")["type"],
        "run.finished",
        "{said}"
    );
    let diff = tether(&["diff", "--decisions", &original, &refused]);
    let said = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(1), "{said}");
    assert!(
        said.contains("tether.steer {\"text\":\"skip the migration\"}\n  a (seq "),
        "{said}"
    );
    assert!(
        said.contains("deny, rule no-notes: this run takes no notes"),
        "{said}"
    );

    // Exit 1 for a note policy refuses, on a run held to that policy.
    let strict_run = client
        .create_run(create(true, &strict))
        .await
        .expect("create")
        .into_inner();
    let (code, said) = tether_steer(dir.path(), &strict_run.run_id, "anything").await;
    assert_eq!(code, Some(1), "{said}");
    assert!(
        said.contains(": the note was refused: this run takes no notes (seq "),
        "{said}"
    );
    // Exit 2 where it could not be posted at all: a run whose agent reads
    // no notes, as `tether run --endpoint` creates one; a note too long; a
    // run that is over; and a directory with no daemon.
    let plain = client
        .create_run(create(false, &policy))
        .await
        .expect("create")
        .into_inner();
    let (code, said) = tether_steer(dir.path(), &plain.run_id, "anything").await;
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("cannot be steered"), "{said}");
    let long = "a".repeat(4097);
    let (code, said) = tether_steer(dir.path(), &strict_run.run_id, &long).await;
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("4096"), "{said}");
    let (code, said) = tether_steer(dir.path(), &run.run_id, "too late").await;
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("is not running"), "{said}");
    let (code, said) = tether_steer(&dir.path().join("nowhere"), "run_x", "anything").await;
    assert_eq!(code, Some(2), "{said}");
    assert!(said.contains("no daemon is serving"), "{said}");
}

/// A policy under which nothing asks.
#[cfg(unix)]
const ANYTHING_GOES: &str = "[[rule]]\nname = \"anything\"\naction = \"allow\"\n";

/// `tether fork` of `parent` with the script `rest` standing in for the
/// model, typing `stdin` at it. Returns what was printed and, if a fork was
/// made, the path of its trace.
#[cfg(unix)]
fn tether_fork(parent: &str, rest: &str, args: &[&str], stdin: &str) -> (Output, Option<String>) {
    let script = std::path::Path::new(parent).with_extension("rest.json");
    fs::write(&script, rest).expect("write script");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("fork")
        .arg(parent)
        .arg("--script")
        .arg(&script)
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
    let out = child.wait_with_output().expect("wait");
    let trace = String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("trace: "))
        .map(str::to_owned);
    (out, trace)
}

#[cfg(unix)]
#[test]
fn fork_of_the_refuses_example_under_a_policy_that_allows_rm_runs_it_and_diff_names_the_decision() {
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/refuses");
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("cli_fork_refuses");
    let _ = fs::remove_dir_all(&dir);
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("run")
        .arg("--script")
        .arg(example.join("script.json"))
        .arg("--policy")
        .arg(example.join("tether.toml"))
        .arg("--dir")
        .arg(dir.join("out"))
        .stdin(Stdio::null())
        .output()
        .expect("run tether");
    assert!(out.status.success(), "{out:?}");
    let parent = trace_in(&dir);
    let before = fs::read(&parent).expect("read parent");

    // The example's own policy with its first rule turned round. Step 1
    // saved the note; the `rm` is asked for in step 2, so the fork keeps
    // step 1 and goes live for step 2.
    let policy = fs::read_to_string(example.join("tether.toml"))
        .expect("read policy")
        .replace("action = \"deny\"", "action = \"allow\"");
    let policy_path = dir.join("allows-rm.toml");
    fs::write(&policy_path, policy).expect("write policy");
    let rest = r#"{"task": "unused", "replies": [
        [{"type": "tool_use", "id": "call_2", "name": "exec", "arguments": {"argv": ["rm", "-rf", "."]}}],
        [{"type": "tool_use", "id": "call_3", "name": "exec", "arguments": {"argv": ["ls"]}}],
        [{"type": "text", "text": "Cleared."}]
    ]}"#;
    let (out, child) = tether_fork(
        &parent,
        rest,
        &[
            "--at",
            "1",
            "--policy",
            policy_path.to_str().expect("utf-8"),
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let child = child.expect("a fork");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("after step 1 as run_"), "{said}");
    assert!(said.contains("finished: Cleared."), "{said}");

    // The parent is as it was, and still says the `rm` was refused.
    assert_eq!(fs::read(&parent).expect("read parent"), before);
    assert!(inspect_run_at(&parent).contains("policy.decision  deny: deleting files"));

    // The fork's trace is the fork's own: it starts by naming the parent,
    // and where the parent has the deny it has the `rm`, run.
    let trace = inspect_run_at(&child);
    let lines: Vec<&str> = trace.lines().collect();
    assert!(lines[0].contains("forked from run_"), "{trace}");
    assert!(lines[0].contains("after step 1"), "{trace}");
    assert!(lines[1].contains("running: forked"), "{trace}");
    let rm = lines
        .iter()
        .position(|line| line.contains(r#"tool.call        exec {"argv":["rm","-rf","."]}"#))
        .expect("the rm");
    assert!(lines[rm].contains("step 2"), "{trace}");
    assert!(
        lines[rm + 1].contains("policy.decision  allow") && lines[rm + 1].contains("rule no-rm"),
        "{trace}"
    );
    // It ran: the result is `rm`'s own, from a workspace rebuilt out of the
    // parent's step 1, and not a refusal. (`rm` will not remove `.` itself,
    // which is its answer to give.)
    assert!(lines[rm + 2].contains("tool.result"), "{trace}");
    assert!(lines[rm + 2].contains(r#""exit_code""#), "{trace}");
    assert!(!lines[rm + 2].contains("denied"), "{trace}");
    assert!(std::path::Path::new(&child)
        .with_extension("workspace")
        .join("notes.txt")
        .exists());
    // The parent's own workspace was not touched.
    assert!(dir.join("out/workspace/notes.txt").exists());

    let diff = tether(&["diff", "--decisions", &parent, &child]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(1), "{text}");
    assert!(text.contains("forked from run_"), "{text}");
    assert!(
        text.contains("the two runs were held to different policies"),
        "{text}"
    );
    assert!(text.contains("1 decision differs, 6 the same"), "{text}");
    let named = text
        .lines()
        .position(|line| line.starts_with("step 2  exec"))
        .expect("the decision, named");
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[named + 1].contains("a (seq 16): deny, rule no-rm"),
        "{text}"
    );
    assert!(
        lines[named + 2].contains("b (seq 9): allow, rule no-rm"),
        "{text}"
    );

    // Step by step: what the fork keeps is the same, being the same events.
    let diff = tether(&["diff", &parent, &child]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert!(
        text.contains("   1       1/1         1/1        2/2  same"),
        "{text}"
    );
    assert!(
        text.contains("first divergence: step 2, policy.decision"),
        "{text}"
    );
}

#[cfg(unix)]
#[test]
fn a_fork_verifies_with_its_parent_and_not_after_one_byte_of_the_parent_is_changed() {
    let (dir, out) = tether_run("cli_fork_verify", ANYTHING_GOES, "");
    assert!(out.status.success(), "{out:?}");
    let parent = trace_in(&dir);
    let (out, child) = tether_fork(&parent, REST_OF_SCRIPT, &["--at", "1"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let child = child.expect("a fork");

    let out = tether(&["verify", &child]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    // Step 1 of the parent: its first eleven events.
    assert!(
        text.contains("and 11 kept of the runs it was forked from"),
        "{text}"
    );

    // One byte of the parent, in the step the fork keeps.
    let original = fs::read(&parent).expect("read");
    let mut changed = original.clone();
    let at = original
        .windows(9)
        .position(|w| w == b"notes.txt")
        .expect("the path written in step 1");
    changed[at] = b'N';
    fs::write(&parent, &changed).expect("write");

    let out = tether(&["verify", &child]);
    assert!(!out.status.success(), "{out:?}");
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(
        why.contains("is not the one this fork was made from"),
        "{why}"
    );
    // The fork's own lines are sound; it is the reference that is not.
    assert!(why.contains("at seq 10"), "{why}");

    // And with no parent at all.
    let aside = std::path::Path::new(&parent).with_extension("aside");
    fs::rename(&parent, &aside).expect("move");
    let out = tether(&["verify", &child]);
    assert!(!out.status.success(), "{out:?}");
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(why.contains("cannot be read"), "{why}");
    fs::write(&parent, &original).expect("restore");
    assert!(tether(&["verify", &child]).status.success());
}

#[cfg(unix)]
#[test]
fn a_packed_fork_unpacks_into_an_empty_directory_and_verifies_there() {
    let (dir, out) = tether_run("cli_fork_pack", ANYTHING_GOES, "");
    assert!(out.status.success(), "{out:?}");
    let parent = trace_in(&dir);
    let (out, child) = tether_fork(&parent, REST_OF_SCRIPT, &["--at", "1"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let child = child.expect("a fork");

    let tar = dir.join("fork.tar");
    let tar = tar.to_str().expect("utf-8");
    let out = tether(&["pack", &child, "--out", tar]);
    assert!(out.status.success(), "{out:?}");

    let empty = dir.join("elsewhere");
    let out = tether(&["unpack", tar, "--dir", empty.to_str().expect("utf-8")]);
    assert!(out.status.success(), "{out:?}");
    let name = std::path::Path::new(&child).file_name().expect("name");
    let unpacked = empty.join(name);
    let there = tether(&["verify", unpacked.to_str().expect("utf-8")]);
    assert!(there.status.success(), "{there:?}");
    assert_eq!(there.stdout, tether(&["verify", &child]).stdout);
    // What came with it is the parent up to the fork point, and it is a
    // sound trace as far as it goes.
    let parent_name = std::path::Path::new(&parent).file_name().expect("name");
    let came = fs::read_to_string(empty.join(parent_name)).expect("the parent's part");
    assert_eq!(came.lines().count(), 11);
    assert!(fs::read_to_string(&parent)
        .expect("read")
        .starts_with(&came));

    // The tar is read in place too, and diffs against the parent.
    assert!(tether(&["verify", tar]).status.success());
    let diff = tether(&["diff", &parent, tar]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(0), "{text}");
    assert!(text.contains("no divergence"), "{text}");
}

#[cfg(unix)]
#[test]
fn fork_of_a_model_only_run_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("script.json");
    fs::write(
        &script,
        r#"{"replies": [[{"type": "text", "text": "Hello."}]]}"#,
    )
    .expect("write");
    let agent = r#"curl -sS -o reply.json -H "authorization: Bearer $OPENAI_API_KEY" -H 'content-type: application/json' \
  -d '{"model": "local-model", "messages": [{"role": "user", "content": "Hi."}]}' \
  "$OPENAI_BASE_URL/chat/completions""#;
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["run", "--endpoint", "--script"])
        .arg(&script)
        .arg("--dir")
        .arg(dir.path().join("out"))
        .args(["--", "sh", "-c", agent])
        .current_dir(dir.path())
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    assert!(out.status.success(), "{out:?}");
    let parent = trace_in(dir.path());
    assert_eq!(events_of(&parent)[0]["data"]["model_only"], true);

    let (out, child) = tether_fork(&parent, REST_OF_SCRIPT, &["--at", "1"], "");

    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(child.is_none());
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(why.contains("cannot be forked"), "{why}");
    assert!(why.contains("model-only"), "{why}");
    // Nothing was made.
    let traces = fs::read_dir(dir.path().join("out"))
        .expect("read")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .count();
    assert_eq!(traces, 1);
}

#[cfg(unix)]
#[test]
fn a_fork_under_a_dollar_limit_below_what_its_parent_had_spent_halts_on_its_first_tick() {
    // Three calls at a cent each, under no dollar limit at all.
    let script = r#"{"task": "Count.", "usd_per_call": 0.01, "replies": [
        [{"type": "tool_use", "id": "call_1", "name": "exec", "arguments": {"argv": ["true"]}}],
        [{"type": "tool_use", "id": "call_2", "name": "exec", "arguments": {"argv": ["true"]}}],
        [{"type": "text", "text": "Three."}]
    ]}"#;
    let (dir, out) = tether_run_script("cli_fork_budget", script, ANYTHING_GOES, "");
    assert!(out.status.success(), "{out:?}");
    let parent = trace_in(&dir);

    // By the end of step 2 the parent had spent two cents. The fork is
    // allowed one.
    let tight = dir.join("tight.toml");
    fs::write(
        &tight,
        format!("[budget]\nmax_usd = 0.01\n\n{ANYTHING_GOES}"),
    )
    .expect("write");
    let rest = r#"{"task": "unused", "usd_per_call": 0.01, "replies": [
        [{"type": "text", "text": "Never said."}]
    ]}"#;
    let (out, child) = tether_fork(
        &parent,
        rest,
        &["--at", "2", "--policy", tight.to_str().expect("utf-8")],
        "",
    );

    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("halted: budget exceeded: max_usd"), "{said}");
    let events = events_of(&child.expect("a fork"));
    let types: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().expect("type"))
        .collect();
    // Its first tick is the one it opens with, and the halt is next: the
    // model was never asked.
    assert_eq!(
        types,
        [
            "run.created",
            "run.state",
            "budget.tick",
            "checkpoint",
            "run.state"
        ]
    );
    assert_eq!(events[0]["data"]["parent"]["step"], 2);
    assert_eq!(events[2]["data"]["usd_used"], 0.02);
    assert_eq!(events[2]["data"]["usd_limit"], 0.01);
    assert_eq!(events[2]["data"]["tool_calls_used"], 2);
    assert_eq!(events[2]["parent"], 0);
    assert_eq!(events[4]["data"]["state"], "halted");
    assert_eq!(
        events[4]["data"]["reason"],
        "budget exceeded: max_usd (0.02 of 0.01)"
    );
    assert!(events.iter().all(|event| event["step"] == 2));
}

#[cfg(unix)]
#[test]
fn a_fork_that_halts_is_resumed_like_any_run_and_comes_out_as_its_parent_did() {
    // The parent asked about the `rm` and was told yes.
    let (dir, out) = tether_run("cli_fork_resume", POLICY, "y\n");
    assert!(out.status.success(), "{out:?}");
    let parent = trace_in(&dir);

    // The fork is under the same policy, and this time nobody answers.
    let (out, child) = tether_fork(&parent, REST_OF_SCRIPT, &["--at", "1"], "");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let child = child.expect("a fork");
    assert!(inspect_run_at(&child).contains("halted: ask unanswered"));

    // A fork is not replayed yet, and says what to do in its place.
    let out = tether(&["replay", &child]);
    assert!(!out.status.success());
    let why = String::from_utf8_lossy(&out.stderr);
    assert!(
        why.contains("replaying a fork is not supported yet"),
        "{why}"
    );

    // Resumed with a yes, it goes back to where it began and no further.
    let script = dir.join("rest.json");
    fs::write(&script, REST_OF_SCRIPT).expect("write script");
    let mut resume = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["resume", &child, "--script"])
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tether");
    resume
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"y\n")
        .expect("write stdin");
    let out = resume.wait_with_output().expect("wait");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("after step 1,"),
        "{out:?}"
    );
    assert!(tether(&["verify", &child]).status.success());

    // The same policy, the same calls and the same answers: as a run, the
    // fork is what its parent was.
    let diff = tether(&["diff", &parent, &child]);
    let text = String::from_utf8_lossy(&diff.stdout);
    assert_eq!(diff.status.code(), Some(0), "{text}");
    assert!(text.contains("no divergence"), "{text}");
    assert!(!text.contains("different policies"), "{text}");
}

#[cfg(unix)]
#[test]
fn fork_records_its_note_refuses_a_step_that_is_not_there_and_forks_a_fork() {
    let (dir, out) = tether_run("cli_fork_note", ANYTHING_GOES, "");
    assert!(out.status.success(), "{out:?}");
    let parent = trace_in(&dir);
    let parent_id = events_of_run(&parent);

    for (step, why) in [("0", "no step 0"), ("9", "no step 9")] {
        let (out, child) = tether_fork(&parent, REST_OF_SCRIPT, &["--at", step], "");
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(child.is_none());
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            said.contains(why) && said.contains("steps are 1 to 3"),
            "{said}"
        );
    }

    // A note says why the fork was made. It is recorded and read by nobody.
    let (out, child) = tether_fork(
        &parent,
        REST_OF_SCRIPT,
        &["--at", "1", "--note", "try the delete again"],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let child = child.expect("a fork");
    let events = events_of(&child);
    let note = events
        .iter()
        .find(|event| event["type"] == "steer.note")
        .expect("the note");
    assert_eq!(note["data"]["text"], "try the delete again");
    assert_eq!(note["data"]["by"], "operator");
    assert_eq!(note["step"], 1);
    assert!(events.iter().all(|event| event["type"] != "steer.read"));

    // A policy that takes no notes refuses it, on the record, and the fork
    // goes on without it.
    let no_notes = dir.join("no-notes.toml");
    fs::write(
        &no_notes,
        format!("[[rule]]\nname = \"no-notes\"\nmatch = {{ tool = \"tether.steer\" }}\naction = \"deny\"\n\n{ANYTHING_GOES}"),
    )
    .expect("write");
    let (out, refused) = tether_fork(
        &parent,
        REST_OF_SCRIPT,
        &[
            "--at",
            "1",
            "--note",
            "not wanted",
            "--policy",
            no_notes.to_str().expect("utf-8"),
        ],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("the note was refused"));
    let events = events_of(&refused.expect("a fork"));
    assert!(events.iter().all(|event| event["type"] != "steer.note"));
    assert!(events.iter().any(|event| {
        event["type"] == "tool.call" && event["data"]["arguments"]["text"] == "not wanted"
    }));

    // A fork of the fork, at a step the fork did itself, names the fork.
    let (out, grandchild) = tether_fork(&child, REST_OF_SCRIPT, &["--at", "2"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let grandchild = grandchild.expect("a fork of the fork");
    let created = &events_of(&grandchild)[0]["data"]["parent"];
    assert_eq!(created["run_id"], events_of_run(&child));
    assert_eq!(created["step"], 2);
    let out = tether(&["verify", &grandchild]);
    assert!(out.status.success(), "{out:?}");

    // A fork at a step the run only keeps names the run that did the step:
    // a fork of the parent after step 2, forked again after step 1, is a
    // fork of the parent.
    let done = r#"{"task": "unused", "replies": [[{"type": "text", "text": "Done."}]]}"#;
    let (out, sibling) = tether_fork(&parent, done, &["--at", "2"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let (out, cousin) = tether_fork(
        &sibling.expect("a fork"),
        REST_OF_SCRIPT,
        &["--at", "1"],
        "",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let cousin = cousin.expect("a fork");
    let created = &events_of(&cousin)[0]["data"]["parent"];
    assert_eq!(created["run_id"], parent_id);
    assert_eq!(created["seq"], 10);
    assert!(tether(&["verify", &cousin]).status.success());
}

/// The run id of the trace at `path`.
#[cfg(unix)]
fn events_of_run(path: &str) -> String {
    let first = fs::read_to_string(path).expect("read trace");
    let event: serde_json::Value =
        serde_json::from_str(first.lines().next().expect("a line")).expect("event");
    event["run"].as_str().expect("run").to_owned()
}

// ---------- launch specs ----------

/// A program for an `[[agent]]` table: it asks the model once, then reports
/// writing its task to `task.txt` through the tool hook, and writes it.
#[cfg(unix)]
const LAUNCHED_AGENT: &str = r#"
import json, os, sys, urllib.request

def post(url, body, headers):
    request = urllib.request.Request(url, json.dumps(body).encode(), {"content-type": "application/json", **headers})
    with urllib.request.urlopen(request) as response:
        return json.load(response)

task = os.environ["TETHER_TASK"]
with open("argv.json", "w") as out:
    json.dump(sys.argv[1:], out)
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

#[cfg(unix)]
#[test]
fn agents_lists_the_tables_and_launch_starts_one_with_its_task_in_the_environment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let at = |name: &str| dir.path().join(name);
    fs::write(at("agent.py"), LAUNCHED_AGENT).expect("write agent");
    fs::write(
        at("script.json"),
        r#"{"replies": [[{"type": "text", "text": "On it."}]]}"#,
    )
    .expect("write script");
    fs::write(
        at("tether.toml"),
        r#"[[rule]]
name = "no-sweeper"
match = { tool = "tether.launch" }
action = "deny"
reason = "the sweeper stays off"

[[rule]]
name = "writes"
match = { tool = "agent.write_file" }
action = "allow"

[[agent]]
name = "scribe"
command = "python3"
args = ["agent.py", "--careful", "two words"]
policy = "scribe.toml"
provider = "fake"
script = "script.json"
reports_tools = true

[[agent]]
name = "sweeper"
command = "sh"
args = ["-c", "touch swept"]
provider = "fake"
script = "script.json"
"#,
    )
    .expect("write config");
    fs::write(
        at("scribe.toml"),
        "[[rule]]\nname = \"writes\"\nmatch = { tool = \"agent.write_file\" }\naction = \"allow\"\n",
    )
    .expect("write policy");
    let config = at("tether.toml");
    let config = config.to_str().expect("utf-8 path");
    let runs = at("runs");
    let runs = runs.to_str().expect("utf-8 path");

    let listed = tether(&["agents", "--config", config]);
    assert!(listed.status.success(), "{listed:?}");
    let listed = String::from_utf8_lossy(&listed.stdout);
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(
        lines,
        [
            "scribe   python3 agent.py --careful 'two words'  (provider fake, policy scribe.toml)",
            "sweeper  sh -c 'touch swept'  (provider fake, model calls only)",
        ]
    );
    fs::write(at("none.toml"), "[budget]\nmax_tool_calls = 3\n").expect("write");
    let none = tether(&[
        "agents",
        "--config",
        at("none.toml").to_str().expect("path"),
    ]);
    assert_eq!(none.status.code(), Some(1), "{none:?}");

    // A task with everything a shell would act on. All one could do with
    // it is make empty `marked-*` files, which is how this would know.
    let task = "note `touch marked-tick`; $(touch marked-sub) && touch marked-and > marked-out";
    let launch = |name: &str| {
        Command::new(env!("CARGO_BIN_EXE_tether"))
            .args([
                "launch", name, "--task", task, "--config", config, "--dir", runs,
            ])
            .env("TETHER_IDLE_SECS", "1")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .output()
            .expect("run tether")
    };
    let out = launch("scribe");
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        said.contains(": scribe launched (seq 2, no rule). Recording to "),
        "{said}"
    );
    let trace = said
        .lines()
        .next()
        .and_then(|line| line.split("Recording to ").nth(1))
        .expect("the trace's path")
        .to_owned();

    // `tether launch` returns once the program is started; the daemon sees
    // the run to its end.
    let done = |trace: &str| {
        for _ in 0..400 {
            let text = fs::read_to_string(trace).unwrap_or_default();
            if text
                .lines()
                .last()
                .is_some_and(|l| l.contains(r#""type":"run.finished""#))
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let log = fs::read_to_string(trace.replace(".jsonl", ".log")).unwrap_or_default();
        panic!("{trace} never finished; the program said: {log}");
    };
    done(&trace);
    let events = events_of(&trace);
    let created = &events[0]["data"];
    assert_eq!(created["launched_from"]["agent"], "scribe");
    assert_eq!(created["launched_from"]["by"], "operator");
    assert!(!events[0].to_string().contains("marked-"), "{}", events[0]);
    let write = events
        .iter()
        .find(|e| e["type"] == "tool.call" && e["data"]["name"] == "write_file")
        .expect("the write");
    assert_eq!(write["data"]["arguments"]["content"], task);
    assert_eq!(
        events.last().expect("events")["data"]["outcome"]["exit_code"],
        0
    );

    // The program ran beside the file, with the file's arguments and the
    // task untouched by any shell.
    let argv = fs::read_to_string(at("argv.json")).expect("argv.json");
    assert_eq!(argv, r#"["--careful", "two words"]"#);
    assert_eq!(fs::read_to_string(at("task.txt")).expect("task.txt"), task);
    let made: Vec<String> = fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("marked-"))
        .collect();
    assert!(made.is_empty(), "{made:?}");

    let shown = tether(&["inspect", &trace]);
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert!(
        shown.contains(", launched from agent scribe by operator, task sha256 "),
        "{shown}"
    );
    assert!(shown.contains("tether.launch"), "{shown}");

    // A launched run replays like any other, launch and all.
    let replayed = trace.replace(".jsonl", ".replay.jsonl");
    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["replay", &trace])
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .output()
        .expect("run tether");
    assert_faithful(&trace, &replayed, &out);

    // The sweeper's own policy is the file, which refuses every launch.
    let out = launch("sweeper");
    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        said.contains(
            "the launch of sweeper was refused: the sweeper stays off (seq 2, rule no-sweeper)"
        ),
        "{said}"
    );
    assert!(!at("swept").exists());

    let out = launch("nobody");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("It has: scribe, sweeper"), "{said}");
}

// ---------- rerun ----------

/// `tether rerun <trace> --dir <dir>/out -- <command>`, with a daemon that
/// leaves soon after and no provider key.
#[cfg(unix)]
fn tether_rerun(dir: &std::path::Path, trace: &str, command: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["rerun", trace, "--dir"])
        .arg(dir.join("out"))
        .arg("--")
        .args(command)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether")
}

#[cfg(unix)]
fn traces_in(dir: &std::path::Path) -> Vec<PathBuf> {
    fs::read_dir(dir.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect()
}

#[cfg(unix)]
#[test]
fn rerun_refuses_a_model_only_recording_before_the_program_is_started() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("rerun_model_only");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    fs::write(
        dir.join("script.json"),
        r#"{"replies": [[{"type": "text", "text": "Done."}]]}"#,
    )
    .expect("write script");
    // Through the endpoint with no tool hook: a program that runs its own
    // tools and tells Tether of none.
    let recorded = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args(["run", "--endpoint", "--script"])
        .arg(dir.join("script.json"))
        .arg("--dir")
        .arg(dir.join("out"))
        .args(["--", "true"])
        .env("TETHER_IDLE_SECS", "1")
        .output()
        .expect("run tether");
    assert_eq!(recorded.status.code(), Some(0), "{recorded:?}");
    let trace = trace_in(&dir);
    assert_eq!(events_of(&trace)[0]["data"]["model_only"], true);

    let started = dir.join("started");
    let out = tether_rerun(&dir, &trace, &["touch", started.to_str().expect("utf-8")]);

    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        errors.contains(
            "this run cannot be rerun: the run was model-only: its agent ran its own tools, \
             and run again it would run them again for real"
        ),
        "{errors}"
    );
    // Refused before anything was started or made.
    assert!(!started.exists());
    assert_eq!(traces_in(&dir).len(), 1);
}

#[cfg(unix)]
#[test]
fn rerun_says_so_when_the_program_never_takes_the_run() {
    let (dir, recorded) = tether_run("rerun_never_attached", POLICY, "y\n");
    assert_eq!(recorded.status.code(), Some(0), "{recorded:?}");
    let trace = trace_in(&dir);

    // A program that does not use the SDK makes no call through the run.
    let out = tether_rerun(&dir, &trace, &["true"]);

    let said = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        said.contains("the program made no request through the run"),
        "{said}"
    );
    // The run was made and is over: finished with the program's status,
    // naming its recording, and it verifies alone.
    let new = traces_in(&dir)
        .into_iter()
        .find(|path| path.to_str() != Some(trace.as_str()))
        .expect("the rerun's trace");
    let new = new.to_str().expect("utf-8");
    let events = events_of(new);
    let last = events.last().expect("events");
    assert_eq!(last["type"], "run.finished");
    assert_eq!(last["data"]["outcome"]["exit_code"], 0);
    let parent = &events[0]["data"]["parent"];
    assert_eq!(parent["mode"], "rerun");
    assert_eq!(parent["run_id"], events_of_run(&trace));
    assert!(tether(&["verify", new]).status.success());
    let shown = String::from_utf8_lossy(&tether(&["inspect", new]).stdout).into_owned();
    assert!(shown.contains("parent.mode = \"rerun\""), "{shown}");
}

#[cfg(unix)]
#[test]
fn fork_with_rerun_wants_the_command_and_a_command_wants_rerun() {
    let (dir, recorded) = tether_run("fork_rerun_usage", POLICY, "y\n");
    assert_eq!(recorded.status.code(), Some(0), "{recorded:?}");
    let trace = trace_in(&dir);

    let out = tether(&["fork", &trace, "--at", "1", "--rerun"]);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(errors.contains("give its command after --"), "{errors}");

    let started = dir.join("started");
    let touch = started.to_str().expect("utf-8");
    let out = tether(&["fork", &trace, "--at", "1", "--", "touch", touch]);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(errors.contains("add --rerun"), "{errors}");

    // Neither started anything or made a trace.
    assert!(!started.exists());
    assert_eq!(traces_in(&dir).len(), 1);
}
