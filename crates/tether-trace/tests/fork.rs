//! A fork's trace carries its parent's events by reference: reading it,
//! verifying it and packing it all follow the reference.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;
use tether_trace::fork::{history, FORKED};
use tether_trace::pack::{pack, unpack};
use tether_trace::{verify, NewEvent, TraceError, TraceReader, TraceWriter};
use tether_types::{
    BudgetSnapshot, Decision, Event, EventType, ForkParent, ModelRequest, RunId, RunState, ToolCall,
};
use time::OffsetDateTime;

fn dir(test: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir
}

fn new(step: u64, parent: Option<u64>, body: EventType) -> NewEvent {
    NewEvent {
        ts: OffsetDateTime::UNIX_EPOCH,
        step,
        agent: "main".into(),
        parent,
        body,
    }
}

fn running(reason: &str) -> EventType {
    EventType::RunStateChanged {
        state: RunState::Running,
        reason: reason.into(),
        policy: None,
    }
}

/// One step: a request whose message is a blob, a tool call and the
/// decision on it. Returns the last event written.
fn step(w: &mut TraceWriter, step: u64, said: &str) -> Event {
    let message = w
        .blobs()
        .put(format!(r#"{{"role":"user","content":"{said}"}}"#).as_bytes())
        .expect("put");
    w.append(new(
        step,
        None,
        EventType::ModelRequest(ModelRequest {
            provider: "fake".into(),
            model: "fake-1".into(),
            messages: vec![message],
            tools: vec![],
            params: json!({}),
        }),
    ))
    .expect("append");
    let call = w
        .append(new(
            step,
            None,
            EventType::ToolCall(ToolCall {
                id: format!("call_{step}"),
                name: "exec".into(),
                server: "sandbox".into(),
                arguments: json!({"argv": ["ls"]}),
                external: false,
            }),
        ))
        .expect("append");
    w.append(new(
        step,
        Some(call.seq),
        EventType::PolicyDecision {
            subject: call.seq,
            rule: None,
            decision: Decision::Allow,
            budget: BudgetSnapshot::default(),
        },
    ))
    .expect("append")
}

/// A run of three steps in `dir`, and the last event of each step.
fn parent(dir: &Path, run: &str) -> (PathBuf, Vec<Event>) {
    let path = dir.join(format!("{run}.jsonl"));
    let mut w = TraceWriter::create(&path, RunId(run.into())).expect("create");
    w.append(new(
        0,
        None,
        EventType::RunCreated(json!({"agent": "main"})),
    ))
    .expect("append");
    w.append(new(0, None, running("start"))).expect("append");
    let ends = (1..=3)
        .map(|n| step(&mut w, n, &format!("step {n}")))
        .collect();
    (path, ends)
}

/// A fork in `dir` of the run that `end` is an event of, keeping it up to
/// `end`, with one step of its own.
fn fork(dir: &Path, run: &str, end: &Event) -> PathBuf {
    let path = dir.join(format!("{run}.jsonl"));
    let mut w = TraceWriter::create(&path, RunId(run.into())).expect("create");
    let parent = ForkParent {
        run_id: end.run.0.clone(),
        step: end.step,
        seq: end.seq,
        hash: end.hash.clone(),
        mode: None,
    };
    w.append(new(
        end.step,
        None,
        EventType::RunCreated(json!({"agent": "main", "parent": parent})),
    ))
    .expect("append");
    w.append(new(end.step, None, running(FORKED)))
        .expect("append");
    step(&mut w, end.step + 1, &format!("{run} goes its own way"));
    path
}

#[test]
fn a_fork_reads_as_what_it_keeps_of_its_parent_and_then_its_own_events() {
    let dir = dir("fork_history");
    let (_, ends) = parent(&dir, "run_1");
    let child = fork(&dir, "run_2", &ends[1]);

    let history = history(&child).expect("history");

    // Steps 1 and 2 of the parent, and nothing of its step 3.
    assert_eq!(history.carried(), ends[1].seq + 1);
    assert_eq!(history.parent().map(|p| p.step), Some(2));
    assert_eq!(history.own.len(), 5);
    let joined = history.joined();
    assert_eq!(joined.len() as u64, history.carried() + 5);
    for (at, event) in joined.iter().enumerate() {
        assert_eq!(event.seq, at as u64, "numbered densely across the join");
    }
    let steps: Vec<u64> = joined
        .iter()
        .filter(|e| matches!(e.body, EventType::ModelRequest(_)))
        .map(|e| e.step)
        .collect();
    assert_eq!(steps, [1, 2, 3]);
    // The fork's own decision still names the fork's own call.
    let (decision, subject) = joined
        .iter()
        .rev()
        .find_map(|e| match &e.body {
            EventType::PolicyDecision { subject, .. } => Some((e, *subject)),
            _ => None,
        })
        .expect("a decision");
    assert_eq!(decision.parent, Some(subject));
    assert!(matches!(
        &joined[subject as usize].body,
        EventType::ToolCall(call) if call.id == "call_3"
    ));
    assert_eq!(joined[subject as usize].run.0, "run_2");
    // A run that is no fork reads as itself.
    let plain = tether_trace::fork::history(dir.join("run_1.jsonl")).expect("history");
    assert_eq!((plain.carried(), plain.inherited.len()), (0, 0));
}

#[test]
fn verify_of_a_fork_passes_and_then_fails_after_one_byte_of_the_parent_is_changed() {
    let dir = dir("fork_verify");
    let (parent_path, ends) = parent(&dir, "run_1");
    let child = fork(&dir, "run_2", &ends[1]);

    let report = verify(&child).expect("a sound fork verifies");
    assert_eq!(report.events, 5);
    assert_eq!(report.inherited, ends[1].seq + 1);
    // One message of its own, and the two of the steps it keeps.
    assert_eq!(report.blobs, 3);

    // One byte, in an event the fork keeps.
    let original = fs::read(&parent_path).expect("read");
    let mut changed = original.clone();
    let at = original
        .windows(4)
        .position(|w| w == b"\"ls\"")
        .expect("the first call's argument");
    changed[at + 1] = b'x';
    fs::write(&parent_path, &changed).expect("write");

    let result = verify(&child);
    assert!(
        matches!(&result, Err(TraceError::ParentDiffers { run, seq, .. })
            if run == "run_1" && *seq == ends[1].seq),
        "{result:?}"
    );
    // And a reader that wants the whole run is told the same.
    assert!(matches!(
        history(&child),
        Err(TraceError::ParentDiffers { .. })
    ));

    fs::write(&parent_path, &original).expect("restore");
    verify(&child).expect("sound again");
}

#[test]
fn what_the_parent_did_after_the_fork_point_is_not_the_forks_business() {
    let dir = dir("fork_parent_goes_on");
    let (parent_path, ends) = parent(&dir, "run_1");
    let child = fork(&dir, "run_2", &ends[0]);
    let before = verify(&child).expect("verify");

    // The parent's last line goes: a change after what the fork keeps.
    let text = fs::read_to_string(&parent_path).expect("read");
    let lines: Vec<&str> = text.lines().collect();
    fs::write(&parent_path, lines[..lines.len() - 1].join("\n") + "\n").expect("write");

    assert_eq!(verify(&child).expect("verify"), before);
}

#[test]
fn a_fork_whose_parent_is_missing_or_lacks_a_blob_does_not_verify() {
    let dir = dir("fork_parent_missing");
    let (parent_path, ends) = parent(&dir, "run_1");
    let child = fork(&dir, "run_2", &ends[1]);

    // A blob of a step the fork keeps.
    let store = parent_path.with_extension("blobs");
    let kept = TraceReader::open(&parent_path)
        .expect("open")
        .filter_map(Result::ok)
        .find_map(|e| match e.body {
            EventType::ModelRequest(request) => request.messages.first().cloned(),
            _ => None,
        })
        .expect("a message");
    let hex = kept.trim_start_matches("blake3:");
    let blob = store.join("blake3").join(&hex[..2]).join(hex);
    let bytes = fs::read(&blob).expect("read blob");
    fs::remove_file(&blob).expect("remove blob");
    assert!(matches!(verify(&child), Err(TraceError::MissingBlob(hash)) if hash == kept));
    fs::write(&blob, bytes).expect("restore blob");
    verify(&child).expect("sound again");

    fs::remove_file(&parent_path).expect("remove parent");
    let result = verify(&child);
    assert!(
        matches!(&result, Err(TraceError::ParentMissing { run, .. }) if run == "run_1"),
        "{result:?}"
    );
}

#[test]
fn a_parent_named_by_a_path_is_not_followed() {
    let dir = dir("fork_parent_path");
    let (_, ends) = parent(&dir, "run_1");
    let mut end = ends[1].clone();
    end.run = RunId("../fork_parent_path/run_1".into());
    let child = fork(&dir, "run_2", &end);

    let result = verify(&child);

    assert!(
        matches!(&result, Err(TraceError::Malformed { reason, .. }) if reason.contains("plain name")),
        "{result:?}"
    );
}

#[test]
fn the_pack_of_a_fork_stands_alone() {
    let dir = dir("fork_pack");
    let (parent_path, ends) = parent(&dir, "run_1");
    let child = fork(&dir, "run_2", &ends[1]);
    let tar = dir.join("run_2.tar");

    let report = pack(&child, &tar).expect("pack");
    assert_eq!(report, verify(&child).expect("verify"));

    // Into an empty directory, with no parent anywhere near.
    let empty = dir.join("elsewhere");
    let unpacked = unpack(&tar, &empty).expect("unpack");
    assert_eq!(unpacked, empty.join("run_2.jsonl"));
    assert_eq!(verify(&unpacked).expect("verify there"), report);
    // The parent came along up to the event the fork names, and no further.
    let came: Vec<Event> = TraceReader::open(empty.join("run_1.jsonl"))
        .expect("open")
        .collect::<Result<_, _>>()
        .expect("a sound prefix");
    assert_eq!(came.last().map(|e| e.seq), Some(ends[1].seq));
    assert_eq!(came.last().map(|e| &e.hash), Some(&ends[1].hash));
    let whole = fs::read(&parent_path).expect("read");
    let part = fs::read(empty.join("run_1.jsonl")).expect("read");
    assert!(whole.starts_with(&part) && part.len() < whole.len());
    // With only the blobs those events name: step 3's message stayed.
    let blobs = |root: &Path| {
        let mut count = 0;
        for shard in fs::read_dir(root.join("blake3")).expect("store") {
            count += fs::read_dir(shard.expect("shard").path())
                .expect("shard")
                .count();
        }
        count
    };
    assert_eq!(blobs(&parent_path.with_extension("blobs")), 3);
    assert_eq!(blobs(&empty.join("run_1.blobs")), 2);

    // Packing it twice gives the same bytes.
    let again = dir.join("again.tar");
    pack(&child, &again).expect("pack");
    assert_eq!(
        fs::read(&tar).expect("read"),
        fs::read(&again).expect("read")
    );
}

#[test]
fn a_fork_unpacked_beside_its_parent_uses_the_parent_that_is_there() {
    let dir = dir("fork_unpack_beside");
    let (parent_path, ends) = parent(&dir, "run_1");
    let child = fork(&dir, "run_2", &ends[1]);
    let tar = dir.join("run_2.tar");
    pack(&child, &tar).expect("pack");
    let whole = fs::read(&parent_path).expect("read");

    // The fork goes, the parent stays, and the fork comes back.
    fs::remove_file(&child).expect("remove");
    fs::remove_dir_all(child.with_extension("blobs")).expect("remove");
    let unpacked = unpack(&tar, &dir).expect("unpack");

    assert_eq!(unpacked, child);
    verify(&child).expect("verify");
    assert_eq!(fs::read(&parent_path).expect("read"), whole, "not replaced");

    // Beside a parent that is not the one it was made from, it is refused
    // and nothing of it is left.
    fs::remove_file(&child).expect("remove");
    fs::remove_dir_all(child.with_extension("blobs")).expect("remove");
    let mut other = whole.clone();
    let at = whole
        .windows(4)
        .position(|w| w == b"\"ls\"")
        .expect("an argument");
    other[at + 1] = b'x';
    fs::write(&parent_path, &other).expect("write");
    assert!(matches!(
        unpack(&tar, &dir),
        Err(TraceError::ParentDiffers { .. })
    ));
    assert!(!child.exists() && !child.with_extension("blobs").exists());
    assert_eq!(fs::read(&parent_path).expect("read"), other, "left alone");
}

#[test]
fn a_fork_of_a_fork_follows_both_references() {
    let dir = dir("fork_of_fork");
    let (_, ends) = parent(&dir, "run_1");
    let child = fork(&dir, "run_2", &ends[0]);
    let own_end = TraceReader::open(&child)
        .expect("open")
        .filter_map(Result::ok)
        .last()
        .expect("events");
    let grandchild = fork(&dir, "run_3", &own_end);

    let history = history(&grandchild).expect("history");
    let runs: Vec<&str> = history
        .inherited
        .iter()
        .map(|part| part.parent.run_id.as_str())
        .collect();
    assert_eq!(runs, ["run_1", "run_2"], "the oldest first");
    let joined = history.joined();
    let steps: Vec<(u64, &str)> = joined
        .iter()
        .filter(|e| matches!(e.body, EventType::ModelRequest(_)))
        .map(|e| (e.step, e.run.0.as_str()))
        .collect();
    assert_eq!(steps, [(1, "run_1"), (2, "run_2"), (3, "run_3")]);

    let report = verify(&grandchild).expect("verify");
    assert_eq!(report.inherited, history.carried());

    let tar = dir.join("run_3.tar");
    pack(&grandchild, &tar).expect("pack");
    let empty = dir.join("elsewhere");
    let unpacked = unpack(&tar, &empty).expect("unpack");
    assert_eq!(verify(&unpacked).expect("verify there"), report);

    // Beside a run_2 that is some other run, it is refused whole.
    let stray = dir.join("stray");
    fs::create_dir_all(&stray).expect("dir");
    let (_, stray_ends) = parent(&stray, "run_9");
    fork(&stray, "run_2", &stray_ends[0]);
    let result = unpack(&tar, &stray);
    assert!(
        matches!(result, Err(TraceError::ParentDiffers { .. })),
        "{result:?}"
    );
    assert!(!stray.join("run_3.jsonl").exists() && !stray.join("run_1.jsonl").exists());
}

#[test]
fn a_rerun_names_its_recording_and_carries_none_of_it() {
    // `parent` with `mode: "rerun"` names the recording the run was
    // answered from. The trace holds every event of the run, so it reads
    // and verifies alone, with the recording gone.
    let dir = dir("rerun_alone");
    let path = dir.join("run_2.jsonl");
    let mut w = TraceWriter::create(&path, RunId("run_2".into())).expect("create");
    let recording = ForkParent {
        run_id: "run_1".into(),
        step: 3,
        seq: 40,
        hash: "blake3:ab".into(),
        mode: Some(tether_types::RERUN.into()),
    };
    w.append(new(
        0,
        None,
        EventType::RunCreated(json!({"agent": "main", "parent": recording})),
    ))
    .expect("append");
    w.append(new(0, None, running("start"))).expect("append");
    step(&mut w, 1, "step 1");
    drop(w);
    assert!(!dir.join("run_1.jsonl").exists());

    let history = history(&path).expect("history");

    assert_eq!((history.carried(), history.inherited.len()), (0, 0));
    assert!(history.parent().is_none());
    assert_eq!(history.joined().len(), history.own.len());
    let created = &history.own[0];
    assert!(tether_trace::fork::parent_of(created).is_none());
    assert_eq!(tether_trace::fork::rerun_of(created), Some(recording));
    let report = verify(&path).expect("a rerun verifies alone");
    assert_eq!(report.events, history.own.len() as u64);
}
