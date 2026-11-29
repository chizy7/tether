//! `tether ui`: the server behind the page, over real traces recorded here
//! with the scripted model.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};

use serde_json::Value;

fn path(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

/// Writes `notes.txt`, removes it, reports.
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

/// Record the scripted run in a fresh directory, answering asks with
/// `stdin`, and return the trace.
fn record(test: &str, stdin: &str) -> PathBuf {
    record_script(test, SCRIPT, stdin)
}

/// The same, for a script other than [`SCRIPT`].
fn record_script(test: &str, script: &str, stdin: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    fs::write(dir.join("script.json"), script).expect("write script");
    fs::write(dir.join("tether.toml"), POLICY).expect("write policy");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .args([
            "run",
            "--script",
            path(&dir.join("script.json")),
            "--policy",
            path(&dir.join("tether.toml")),
            "--dir",
            path(&dir.join("out")),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tether");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
        .expect("write stdin");
    child.wait().expect("wait");
    fs::read_dir(dir.join("out"))
        .expect("read out dir")
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("a trace")
}

/// A running `tether ui`, stopped when dropped.
struct Server {
    child: Child,
    address: String,
    /// Kept open: a server whose reader has gone away is writing to a
    /// closed pipe.
    _stdout: BufReader<ChildStdout>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve(traces: &[&Path]) -> Server {
    serve_with(traces, &[])
}

/// The same, with more arguments.
fn serve_with(traces: &[&Path], args: &[&str]) -> Server {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("ui")
        .args(traces)
        .args(args)
        .arg("--no-open")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tether ui");
    // The first line names the address it chose.
    let mut line = String::new();
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    stdout.read_line(&mut line).expect("read address");
    let address = line
        .split("http://")
        .nth(1)
        .unwrap_or_else(|| panic!("no address in {line:?}"))
        .trim()
        .trim_end_matches('/')
        .to_owned();
    assert!(address.starts_with("127.0.0.1:"), "{address}");
    Server {
        child,
        address,
        _stdout: stdout,
    }
}

/// One GET, by hand: the status, the header block and the body.
fn get_as(server: &Server, host: &str, target: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(&server.address).expect("connect");
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .expect("send");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read");
    let (head, body) = response.split_once("\r\n\r\n").expect("a response");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("a status");
    (status, head.to_lowercase(), body.to_owned())
}

fn get(server: &Server, target: &str) -> (u16, String, String) {
    get_as(server, &server.address, target)
}

fn json(server: &Server, target: &str) -> Value {
    let (status, _, body) = get(server, target);
    assert_eq!(status, 200, "{target}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{target}: {e}: {body}"))
}

#[test]
fn one_run_is_served_as_steps_events_and_stored_content() {
    let trace = record("ui_one", "y\n");
    let server = serve(&[&trace]);

    // The page, with a policy that lets only its own script and style run.
    let (status, head, page) = get(&server, "/");
    assert_eq!(status, 200);
    assert!(page.contains("<title>Tether trace</title>"), "{page}");
    assert!(!page.contains("__NONCE__"));
    let policy = head
        .lines()
        .find(|line| line.starts_with("content-security-policy:"))
        .expect("a content security policy");
    assert!(policy.contains("default-src 'none'"), "{policy}");
    let nonce = policy
        .split("script-src 'nonce-")
        .nth(1)
        .and_then(|rest| rest.split('\'').next())
        .expect("a nonce");
    assert!(page.contains(&format!("<script nonce=\"{nonce}\">")));
    assert!(!policy.contains("unsafe-inline"), "{policy}");
    // Nothing lets another site's page read a response.
    assert!(!head.contains("access-control-allow-origin"), "{head}");

    let runs = json(&server, "/api/runs");
    let run = &runs["a"];
    assert_eq!(runs.get("b"), None);
    assert_eq!(run["state"]["state"], "finished");
    assert_eq!(run["outcome"], "Done.");
    assert_eq!(run["damaged"], Value::Null);
    assert_eq!(run["budget"]["tool_calls_used"], 2);
    let steps: Vec<(u64, Value)> = run["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|step| (step["step"].as_u64().expect("step"), step["mark"].clone()))
        .collect();
    // The step that asked is marked.
    assert_eq!(
        steps,
        [
            (0, Value::Null),
            (1, Value::Null),
            (2, Value::from("ask")),
            (3, Value::Null)
        ]
    );

    // A step's events, each with the line `inspect` prints and the event whole.
    let events = json(&server, "/api/run/a/step/2");
    let events = events.as_array().expect("events");
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().expect("type"))
        .collect();
    assert!(
        kinds.contains(&"policy.ask") && kinds.contains(&"policy.answer"),
        "{kinds:?}"
    );
    let ask = events
        .iter()
        .find(|event| event["type"] == "policy.ask")
        .expect("ask");
    assert_eq!(ask["mark"], "ask");
    assert!(ask["summary"].as_str().expect("summary").contains("rm"));
    assert_eq!(ask["event"]["type"], "policy.ask");
    assert_eq!(ask["event"]["step"], 2);

    // A message, by the hash a request names it with.
    let first = json(&server, "/api/run/a/step/1");
    let hash = first[0]["event"]["data"]["messages"][0]
        .as_str()
        .expect("a message hash");
    let blob = json(&server, &format!("/api/run/a/blob/{hash}"));
    assert_eq!(blob["kind"], "json");
    assert_eq!(blob["value"]["role"], "user");
    assert_eq!(blob["value"]["content"][0]["text"], "Tidy up.");

    // What is not there is a 404, and nothing but a hash is looked up.
    for missing in [
        "/api/run/a/blob/blake3:0000000000000000000000000000000000000000000000000000000000000000",
        "/api/run/a/blob/..%2F..%2Ftether.toml",
        "/api/run/b/step/1",
        "/api/diff",
        "/nothing",
    ] {
        assert_eq!(get(&server, missing).0, 404, "{missing}");
    }
    assert_eq!(json(&server, "/api/run/a/step/99"), Value::Array(vec![]));
}

#[test]
fn only_requests_addressed_to_localhost_are_answered() {
    let trace = record("ui_host", "y\n");
    let server = serve(&[&trace]);
    let port = server.address.rsplit(':').next().expect("port");

    assert_eq!(
        get_as(&server, &format!("localhost:{port}"), "/api/runs").0,
        200
    );
    // Another site's name pointed at this address: refused, page and data.
    for host in [
        "evil.example",
        &format!("evil.example:{port}"),
        "127.0.0.1:1",
    ] {
        for target in ["/", "/api/runs"] {
            let (status, _, body) = get_as(&server, host, target);
            assert_eq!(status, 403, "{host} {target}");
            assert!(!body.contains("run"), "{body}");
        }
    }
}

#[test]
fn two_runs_are_compared_and_a_damaged_trace_says_so() {
    let finished = record("ui_two_a", "y\n");
    // Nobody answers the ask here, so this run halts where the other went on.
    let halted = record("ui_two_b", "");
    // And a copy of the first with one event edited.
    let damaged = finished.with_file_name("damaged.jsonl");
    let text = fs::read_to_string(&finished).expect("read");
    fs::write(&damaged, text.replacen("keep me", "lose me", 1)).expect("write");

    let server = serve(&[&finished, &halted]);
    let runs = json(&server, "/api/runs");
    assert_eq!(runs["b"]["state"]["state"], "halted");
    let last = runs["b"]["steps"]
        .as_array()
        .expect("steps")
        .last()
        .expect("a step")
        .clone();
    assert_eq!(last["mark"], "halt");

    let diff = json(&server, "/api/diff");
    let first = &diff["divergences"][0];
    assert_eq!(first["step"], 2);
    assert_eq!(first["what"], "policy.decision");
    assert!(
        first["a"]["seq"].is_u64() && first["b"]["seq"].is_u64(),
        "{first}"
    );
    let steps = diff["steps"].as_array().expect("steps");
    assert_eq!(steps[0]["divergences"], 0);
    assert_eq!(steps[2]["b"], Value::Null);
    drop(server);

    let server = serve(&[&damaged]);
    let run = &json(&server, "/api/runs")["a"];
    assert!(
        run["damaged"].as_str().expect("why").contains("hash chain"),
        "{run}"
    );
    // What could be read is still served.
    assert_eq!(run["state"]["state"], "finished");
    assert!(!json(&server, "/api/run/a/step/1")
        .as_array()
        .expect("events")
        .is_empty());
}

#[test]
fn a_runs_decisions_are_listed_with_their_rules_and_the_policy_says_where_each_rule_is() {
    let trace = record("ui_decisions", "y\n");
    let server = serve(&[&trace]);

    let decisions = json(&server, "/api/run/a/decisions");
    let decisions = decisions.as_array().expect("decisions");
    // Three model calls and two tool calls, in order.
    let kinds: Vec<&str> = decisions
        .iter()
        .map(|decision| decision["kind"].as_str().expect("kind"))
        .collect();
    assert_eq!(kinds, ["model", "tool", "model", "tool", "model"]);

    let write = &decisions[1];
    assert_eq!(write["outcome"], "allow");
    assert_eq!(write["rule"], "writes");
    assert_eq!(write["step"], 1);
    assert_eq!(
        write["about"],
        r#"sandbox.write_file {"content":"keep me\n","path":"notes.txt"}"#
    );
    // The decision answers the call it names.
    assert_eq!(
        write["subject"].as_u64().expect("subject") + 1,
        write["seq"].as_u64().expect("seq")
    );
    let rm = &decisions[3];
    assert_eq!(rm["outcome"], "ask");
    assert_eq!(rm["rule"], "no-rm");
    assert_eq!(
        rm["answer"],
        serde_json::json!({"allow": true, "answered_by": "cli"})
    );
    assert!(rm["why"].as_str().expect("prompt").contains("rm"), "{rm}");
    // Rules match tools, so a model call has none.
    assert_eq!(decisions[0]["rule"], Value::Null);
    assert_eq!(decisions[0]["about"], "model request to fake-1");

    // The policy the run recorded, whole, and the lines of each rule in it.
    let policy = json(&server, "/api/run/a/policy");
    assert_eq!(policy["text"], POLICY);
    let lines: Vec<&str> = POLICY.lines().collect();
    let rules = policy["rules"].as_array().expect("rules");
    assert_eq!(rules.len(), 2);
    for (rule, name) in rules.iter().zip(["writes", "no-rm"]) {
        assert_eq!(rule["name"], name);
        let first = rule["first"].as_u64().expect("first") as usize;
        let last = rule["last"].as_u64().expect("last") as usize;
        assert_eq!(lines[first - 1], "[[rule]]");
        assert_eq!(lines[first], format!("name = \"{name}\""));
        // The rule ends on its last setting, not on the blank line after.
        assert!(
            lines[last - 1].starts_with("action = "),
            "{}",
            lines[last - 1]
        );
    }

    assert_eq!(get(&server, "/api/run/b/decisions").0, 404);
    assert_eq!(get(&server, "/api/run/b/policy").0, 404);
    // Nothing was asked for, so the page opens where it chooses to.
    assert_eq!(json(&server, "/api/runs")["a"].get("at"), None);
}

#[test]
fn at_opens_on_an_event_and_refuses_one_that_is_not_there() {
    let trace = record("ui_at", "y\n");
    let decisions = {
        let server = serve(&[&trace]);
        json(&server, "/api/run/a/decisions")
    };
    let rm = decisions[3]["seq"].as_u64().expect("seq").to_string();

    let server = serve_with(&[&trace], &["--at", &rm]);
    let at = &json(&server, "/api/runs")["a"]["at"];
    assert_eq!(at["seq"].to_string(), rm);
    assert_eq!(at["step"], 2);
    drop(server);

    let out = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("ui")
        .arg(&trace)
        .args(["--no-open", "--at", "9999"])
        .output()
        .expect("run tether ui");
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("has no event 9999"),
        "{out:?}"
    );
}

#[test]
fn the_comparison_carries_each_differing_decision_in_its_parts() {
    // One run where the ask was answered yes, one where it was answered no.
    let yes = record("ui_flip_a", "y\n");
    let no = record("ui_flip_b", "n\n");
    let server = serve(&[&yes, &no]);

    let diff = json(&server, "/api/diff");
    let flipped: Vec<&Value> = diff["divergences"]
        .as_array()
        .expect("divergences")
        .iter()
        .filter(|d| !d["a"]["decision"].is_null() && !d["b"]["decision"].is_null())
        .collect();
    assert_eq!(flipped.len(), 1, "{diff}");
    let (a, b) = (&flipped[0]["a"]["decision"], &flipped[0]["b"]["decision"]);
    assert_eq!(a["outcome"], "ask");
    assert_eq!(a["rule"], "no-rm");
    assert_eq!(a["answer"]["allow"], true);
    assert_eq!(b["answer"]["allow"], false);
    assert_eq!(a["about"], b["about"]);
    // The page finds the run's own decision by this seq.
    let seq = flipped[0]["a"]["seq"].clone();
    let mine = json(&server, "/api/run/a/decisions");
    assert!(mine
        .as_array()
        .expect("decisions")
        .iter()
        .any(|d| d["seq"] == seq));
    assert!(
        diff["decisions_same"].as_u64().expect("count") >= 3,
        "{diff}"
    );

    // The page has what it needs to show them: the tab and the rule text.
    let (_, _, page) = get(&server, "/");
    for needed in [
        "id=\"modes\"",
        "Decisions that differ",
        "Show it in the whole policy",
    ] {
        assert!(page.contains(needed), "{needed}");
    }
}

/// `tether ui <trace> --export` with more arguments: the status, what it
/// printed, and the data the file it wrote carries.
fn export(trace: &Path, out: &Path, args: &[&str]) -> (bool, String, String, Value) {
    let done = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("ui")
        .arg(trace)
        .arg("--export")
        .arg("--out")
        .arg(out)
        .args(args)
        .output()
        .expect("run tether ui --export");
    let said = String::from_utf8_lossy(&done.stdout).into_owned();
    let html = fs::read_to_string(out).unwrap_or_default();
    let data = html
        .split_once("<script type=\"application/json\" id=\"embedded\">")
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .map_or(Value::Null, |(data, _)| {
            serde_json::from_str(data).expect("the embedded data is JSON")
        });
    (done.status.success(), said, html, data)
}

fn kinds(data: &Value) -> Vec<&str> {
    let blobs = data["blobs"].as_object().expect("blobs");
    blobs
        .values()
        .map(|blob| blob["kind"].as_str().expect("kind"))
        .collect()
}

#[test]
fn export_writes_one_file_that_holds_the_page_and_everything_it_would_ask_for() {
    let trace = record("ui_export", "y\n");
    let dir = trace.parent().expect("dir");

    // With no --out, the file goes beside the trace, and is not replaced.
    let beside = trace.with_extension("html");
    let run = |trace: &Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_tether"))
            .arg("ui")
            .arg(trace)
            .arg("--export")
            .output()
            .expect("run tether ui --export");
        out.status.success()
    };
    assert!(run(&trace));
    assert!(beside.is_file());
    assert!(!run(&trace), "an existing file must not be replaced");

    let out = dir.join("whole.html");
    let (ok, said, html, data) = export(&trace, &out, &["--at", "16"]);
    assert!(ok, "{said}");
    assert!(fs::read_to_string(&beside).expect("read").len() > 1000);

    // One file: the page, with nothing to fetch and nothing to load.
    assert!(html.contains("<title>Tether trace</title>"));
    for left in ["__NONCE__", "__EXPORTED_HEAD__", "__EXPORTED_DATA__"] {
        assert!(!html.contains(left), "{left}");
    }
    assert!(!html.contains("src="), "the file must load nothing");
    // The policy a server would send in a header is in the file, and lets
    // only the page's own script and style run.
    let policy = html
        .split_once("http-equiv=\"Content-Security-Policy\" content=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .expect("a content security policy")
        .0;
    assert!(policy.starts_with("default-src 'none'"), "{policy}");
    let nonce = policy
        .split("script-src 'nonce-")
        .nth(1)
        .and_then(|rest| rest.split('\'').next())
        .expect("a nonce");
    assert!(html.contains(&format!("<script nonce=\"{nonce}\">")));
    assert!(html.contains(&format!("<style nonce=\"{nonce}\">")));

    // Every answer the page would have asked a server for.
    let paths = data["paths"].as_object().expect("paths");
    let run = &paths["/api/runs"]["a"];
    assert_eq!(run["state"]["state"], "finished");
    assert_eq!(run["at"], serde_json::json!({"seq": 16, "step": 2}));
    for step in run["steps"].as_array().expect("steps") {
        let events = &paths[&format!("/api/run/a/step/{}", step["step"])];
        assert_eq!(
            events.as_array().expect("events").len() as u64,
            step["events"]
        );
    }
    assert_eq!(
        paths["/api/run/a/decisions"]
            .as_array()
            .expect("decisions")
            .len(),
        5
    );
    assert_eq!(paths["/api/run/a/policy"]["text"], POLICY);
    assert!(!paths.contains_key("/api/diff"));

    // The trace is named by its file, not by where it is on this machine.
    assert_eq!(
        run["path"],
        trace.file_name().expect("name").to_str().expect("utf-8")
    );
    assert!(
        !html.contains(path(dir)),
        "the file must not hold a local path"
    );

    // The messages are in it, each under its hash.
    assert_eq!(data["redacted"], false);
    assert!(
        kinds(&data).iter().all(|kind| *kind == "json"),
        "{:?}",
        kinds(&data)
    );
    let first = &paths["/api/run/a/step/1"][0]["event"]["data"]["messages"][0];
    let message = &data["blobs"][first.as_str().expect("hash")];
    assert_eq!(message["value"]["content"][0]["text"], "Tidy up.");
    assert!(said.contains("--redact-messages"), "{said}");
}

#[test]
fn export_can_leave_the_messages_out_and_keeps_to_its_cap() {
    let trace = record("ui_export_less", "y\n");
    let dir = trace.parent().expect("dir");

    // Redacted: no message is in the file, in any form.
    let (ok, said, html, data) = export(&trace, &dir.join("redacted.html"), &["--redact-messages"]);
    assert!(ok, "{said}");
    assert_eq!(data["redacted"], true);
    assert!(!kinds(&data).is_empty());
    assert!(
        kinds(&data).iter().all(|kind| *kind == "redacted"),
        "{:?}",
        kinds(&data)
    );
    assert!(
        !html.contains("Tidy up."),
        "the prompt is still in the file"
    );
    assert!(!html.contains("Done."), "the reply is still in the file");
    // What a tool was asked to do is not a message, and the output says so.
    assert!(html.contains("keep me"));
    assert!(said.contains("were redacted"), "{said}");
    assert!(said.contains("Tool calls"), "{said}");

    // Capped: the smallest pieces go in until the cap, and each piece left
    // out says where it is beside the trace.
    let (ok, said, _, data) = export(&trace, &dir.join("capped.html"), &["--inline-cap", "200"]);
    assert!(ok, "{said}");
    let blobs = data["blobs"].as_object().expect("blobs");
    let size = |blob: &Value| blob["bytes"].as_u64().expect("bytes");
    let inside: Vec<u64> = blobs
        .values()
        .filter(|b| b["kind"] == "json")
        .map(size)
        .collect();
    let outside: Vec<&Value> = blobs.values().filter(|b| b["kind"] == "left_out").collect();
    assert!(!inside.is_empty() && !outside.is_empty(), "{blobs:?}");
    assert!(inside.iter().sum::<u64>() <= 200);
    let largest_inside = inside.iter().max().expect("one");
    for blob in &outside {
        assert!(size(blob) >= *largest_inside);
        let href = blob["href"].as_str().expect("where it is");
        assert!(href.contains(".blobs/blake3/"), "{href}");
        assert_eq!(
            fs::metadata(dir.join(href)).expect("the blob").len(),
            size(blob)
        );
    }
    assert!(said.contains("left out"), "{said}");

    // The options are for an export.
    let alone = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("ui")
        .arg(&trace)
        .args(["--no-open", "--redact-messages"])
        .output()
        .expect("run tether ui");
    assert!(!alone.status.success());
}

#[test]
fn export_of_two_runs_and_of_content_that_looks_like_markup() {
    // A tool is asked to write something that would end a script element.
    let hostile = r#"{
  "task": "Write it.",
  "replies": [
    [{"type": "tool_use", "id": "call_1", "name": "write_file",
      "arguments": {"path": "x.html", "content": "</script><script>window.pwned = 1</script><!-- & -->"}}],
    [{"type": "text", "text": "Done."}]
  ]
}"#;
    let a = record_script("ui_export_two_a", hostile, "");
    let b = record_script("ui_export_two_b", hostile, "");
    let out = a.parent().expect("dir").join("two.html");
    let done = Command::new(env!("CARGO_BIN_EXE_tether"))
        .arg("ui")
        .args([&a, &b])
        .arg("--export")
        .arg("--out")
        .arg(&out)
        .output()
        .expect("run tether ui --export");
    assert!(done.status.success(), "{done:?}");
    let html = fs::read_to_string(&out).expect("read");

    // Still two script elements and no more: the data and the page's own.
    assert_eq!(html.matches("</script>").count(), 2);
    assert_eq!(html.matches("<script").count(), 2);
    let data = html
        .split_once("id=\"embedded\">")
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .expect("the data")
        .0;
    assert!(!data.contains('<') && !data.contains('>') && !data.contains('&'));
    // And the content reads back as it was written.
    let data: Value = serde_json::from_str(data).expect("JSON");
    let paths = data["paths"].as_object().expect("paths");
    let call = paths["/api/run/a/step/1"]
        .as_array()
        .expect("events")
        .iter()
        .find(|event| event["type"] == "tool.call")
        .expect("the call");
    assert_eq!(
        call["event"]["data"]["arguments"]["content"],
        "</script><script>window.pwned = 1</script><!-- & -->"
    );
    // Both runs and their comparison are in the one file.
    assert!(paths.contains_key("/api/run/b/decisions"));
    assert!(paths["/api/diff"]["divergences"]
        .as_array()
        .expect("list")
        .is_empty());
}
