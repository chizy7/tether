//! The end-to-end check: the `raw-loop` example agent, run under Tether,
//! leaves a trace that verifies and shows its real tool calls.
#![cfg(unix)]

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::json;
use tether_core::SystemClock;
use tether_trace::{verify, TraceReader};
use tether_types::{EventType, Payload};

#[allow(dead_code)]
#[path = "../../../examples/raw-loop/main.rs"]
mod raw_loop;

#[tokio::test]
async fn wrapped_agent_leaves_a_full_trace() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("raw_loop");
    let _ = std::fs::remove_dir_all(&dir);

    let trace = raw_loop::demo(&dir, Arc::new(SystemClock))
        .await
        .expect("demo");

    // The sandboxed tools really ran.
    let written = std::fs::read_to_string(dir.join("workspace/hello.txt")).expect("hello.txt");
    assert_eq!(written, "hello from a wrapped agent\n");

    // 2 setup + 3 model calls of 4 events + 2 tool calls of 4 events
    // + a checkpoint after each of the first two steps + 2 closing.
    let report = verify(&trace).expect("verify");
    assert_eq!(report.events, 26);

    let results: Vec<_> = TraceReader::open(&trace)
        .expect("open")
        .filter_map(|event| match event.expect("read").body {
            EventType::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| !r.is_error));
    assert_eq!(
        results[1].content,
        Payload::Inline(json!({
            "exit_code": 0,
            "stdout": "hello from a wrapped agent\n",
            "stderr": "",
        }))
    );
}

#[tokio::test]
async fn the_agent_is_handed_a_note_posted_to_it_and_decides_where_it_goes() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("raw_loop_steered");
    let _ = std::fs::remove_dir_all(&dir);

    let trace = raw_loop::demo_steered(&dir, Arc::new(SystemClock), "Keep the greeting short.")
        .await
        .expect("demo");
    verify(&trace).expect("verify");
    let events: Vec<_> = TraceReader::open(&trace)
        .expect("open")
        .map(|event| event.expect("read"))
        .collect();
    let EventType::RunCreated(created) = &events[0].body else {
        panic!("{:?}", events[0])
    };
    assert_eq!(created["steerable"], json!(true));

    // Posted, then read, before the first model request.
    let at = |wanted: fn(&EventType) -> bool| {
        events
            .iter()
            .position(|event| wanted(&event.body))
            .expect("the event")
    };
    let note = at(|body| matches!(body, EventType::SteerNote { .. }));
    let reading = at(|body| matches!(body, EventType::SteerRead { .. }));
    let request = at(|body| matches!(body, EventType::ModelRequest(_)));
    assert!(note < reading && reading < request);
    let EventType::SteerNote { id, text, by, .. } = &events[note].body else {
        unreachable!()
    };
    assert_eq!(
        (text.as_str(), by.as_str()),
        ("Keep the greeting short.", "operator")
    );
    assert_eq!(
        events[reading].body,
        EventType::SteerRead {
            ids: vec![id.clone()]
        }
    );

    // Tether put the note in no request. The agent did: its first request
    // has three messages where the run without a note has two.
    let EventType::ModelRequest(first) = &events[request].body else {
        unreachable!()
    };
    assert_eq!(first.messages.len(), 3);
    // The one note, read once: the trace of the plain run and four events
    // for the posting and one for the reading.
    assert_eq!(events.len(), 26 + 5);
}
