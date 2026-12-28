use tether_types::*;
use time::OffsetDateTime;

#[test]
fn event_roundtrips_through_json() {
    let ev = Event {
        v: SCHEMA_VERSION,
        run: RunId("run_01TEST".into()),
        seq: 0,
        ts: OffsetDateTime::UNIX_EPOCH,
        step: 0,
        agent: "main".into(),
        parent: None,
        hash: "blake3:0000".into(),
        body: EventType::RunStateChanged {
            state: RunState::Running,
            reason: "start".into(),
            policy: None,
        },
    };
    let line = serde_json::to_string(&ev).expect("serialize");
    assert!(line.contains("\"type\":\"run.state\""), "{line}");
    let back: Event = serde_json::from_str(&line).expect("deserialize");
    assert_eq!(back, ev);
}

#[test]
fn unknown_event_type_is_ext() {
    let line = r#"{"v":0,"run":"r","seq":3,"ts":"1970-01-01T00:00:00Z","step":1,"agent":"main","hash":"blake3:00","type":"ext.custom","data":{"k":1}}"#;
    let ev: Event = serde_json::from_str(line).expect("deserialize");
    match ev.body {
        EventType::Ext { r#type, .. } => assert_eq!(r#type, "ext.custom"),
        other => panic!("expected Ext, got {other:?}"),
    }
}

#[test]
fn payload_blob_reference_roundtrips_as_blob() {
    let blob = Payload::Blob {
        blob: "blake3:ab".into(),
        bytes: 40_000,
    };
    let json = serde_json::to_string(&blob).expect("serialize");
    assert_eq!(json, r#"{"blob":"blake3:ab","bytes":40000}"#);
    let back: Payload = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, blob);

    let inline: Payload = serde_json::from_str(r#"{"stdout":"ok"}"#).expect("deserialize");
    assert_eq!(inline, Payload::Inline(serde_json::json!({"stdout": "ok"})));
}

#[test]
fn budget_tick_carries_an_optional_price_beside_the_snapshot() {
    // A tick written before prices existed still reads.
    let old = r#"{"v":0,"run":"r","seq":5,"ts":"1970-01-01T00:00:00Z","step":1,"agent":"main","parent":2,"hash":"blake3:00","type":"budget.tick","data":{"tokens_used":15,"tokens_limit":null,"usd_used":0.0,"usd_limit":5.0,"wall_secs_used":0,"wall_secs_limit":null,"tool_calls_used":1,"tool_calls_limit":20}}"#;
    let ev: Event = serde_json::from_str(old).expect("deserialize");
    let EventType::BudgetTick { budget, price } = &ev.body else {
        panic!("expected budget.tick, got {:?}", ev.body)
    };
    assert_eq!(
        (budget.tokens_used, budget.tool_calls_limit),
        (15, Some(20))
    );
    assert_eq!(*price, None);
    // And writes back byte for byte, with no `price` key.
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), old);

    let priced = Event {
        body: EventType::BudgetTick {
            budget: *budget,
            price: Some(Price {
                usd: 0.0125,
                table: "2026-11-03".into(),
            }),
        },
        ..ev
    };
    let line = serde_json::to_string(&priced).expect("serialize");
    assert!(
        line.ends_with(r#""tool_calls_limit":20,"price":{"usd":0.0125,"table":"2026-11-03"}}}"#),
        "{line}"
    );
    assert_eq!(
        serde_json::from_str::<Event>(&line).expect("deserialize"),
        priced
    );
}

#[test]
fn model_response_stop_reason_is_optional() {
    let without = r#"{"message":"blake3:aa","tool_calls":[],"usage":{"input_tokens":1,"output_tokens":2,"cache_read_tokens":0,"cache_write_tokens":0},"latency_ms":7,"stream":false,"provider_request_id":null,"raw":null}"#;
    let response: ModelResponse = serde_json::from_str(without).expect("deserialize");
    assert_eq!(response.stop_reason, None);
    assert_eq!(
        serde_json::to_string(&response).expect("serialize"),
        without
    );

    let with = without.replace(
        r#""latency_ms""#,
        r#""stop_reason":"tool_use","latency_ms""#,
    );
    let response: ModelResponse = serde_json::from_str(&with).expect("deserialize");
    assert_eq!(response.stop_reason.as_deref(), Some("tool_use"));
    assert_eq!(serde_json::to_string(&response).expect("serialize"), with);
}

#[test]
fn a_resume_marker_carries_a_changed_policy_and_nothing_else_does() {
    let state = |policy: Option<&str>| EventType::RunStateChanged {
        state: RunState::Running,
        reason: "resumed".into(),
        policy: policy.map(str::to_owned),
    };

    // With no change of policy the event is written as it always was, so
    // every trace made before the field existed reads and writes the same.
    let plain = serde_json::to_string(&state(None)).expect("serialize");
    assert_eq!(
        plain,
        r#"{"type":"run.state","data":{"state":"running","reason":"resumed"}}"#
    );
    let back: EventType = serde_json::from_str(&plain).expect("deserialize");
    assert_eq!(back, state(None));

    // With one, the policy file is in the event whole.
    let toml = "[budget]\nmax_tool_calls = 5\n";
    let changed = serde_json::to_string(&state(Some(toml))).expect("serialize");
    assert_eq!(
        changed,
        r#"{"type":"run.state","data":{"state":"running","reason":"resumed","policy":"[budget]\nmax_tool_calls = 5\n"}}"#
    );
    let back: EventType = serde_json::from_str(&changed).expect("deserialize");
    assert_eq!(back, state(Some(toml)));
}

#[test]
fn policy_answer_carries_an_optional_device_signature_and_note() {
    // An answer written before 0.7 still reads, and is written back as it was.
    let old = r#"{"v":0,"run":"r","seq":9,"ts":"1970-01-01T00:00:00Z","step":1,"agent":"main","parent":6,"hash":"blake3:00","type":"policy.answer","data":{"subject":6,"answered_by":"cli","allow":true}}"#;
    let ev: Event = serde_json::from_str(old).expect("deserialize");
    let EventType::PolicyAnswer {
        device,
        signature,
        signature_alg,
        note,
        ..
    } = &ev.body
    else {
        panic!("expected policy.answer, got {:?}", ev.body)
    };
    assert_eq!(
        (device, signature, signature_alg, note),
        (&None, &None, &None, &None)
    );
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), old);

    // One a paired device signed.
    let signed = r#"{"v":0,"run":"r","seq":9,"ts":"1970-01-01T00:00:00Z","step":1,"agent":"main","parent":6,"hash":"blake3:00","type":"policy.answer","data":{"subject":6,"answered_by":"link:phone","allow":false,"device":"phone","signature":"3045","signature_alg":"ecdsa_p256_sha256","note":"not on a Friday"}}"#;
    let ev: Event = serde_json::from_str(signed).expect("deserialize");
    assert_eq!(
        ev.body,
        EventType::PolicyAnswer {
            subject: 6,
            answered_by: "link:phone".into(),
            allow: false,
            device: Some("phone".into()),
            signature: Some("3045".into()),
            signature_alg: Some("ecdsa_p256_sha256".into()),
            note: Some("not on a Friday".into()),
        }
    );
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), signed);
}

#[test]
fn budget_amend_carries_the_limit_and_who_changed_it() {
    // From the terminal: the four fields every amend has, in this order,
    // and a count written whole.
    let plain = r#"{"v":0,"run":"r","seq":9,"ts":"1970-01-01T00:00:00Z","step":2,"agent":"main","parent":7,"hash":"blake3:00","type":"budget.amend","data":{"field":"max_tool_calls","from":null,"to":400,"by":"operator"}}"#;
    let ev: Event = serde_json::from_str(plain).expect("deserialize");
    let EventType::BudgetAmend {
        field,
        from,
        to,
        by,
        device,
        signature,
        signature_alg,
        note,
    } = &ev.body
    else {
        panic!("expected budget.amend, got {:?}", ev.body)
    };
    assert_eq!(
        (field.as_str(), by.as_str()),
        ("max_tool_calls", "operator")
    );
    assert_eq!(from, &None);
    assert_eq!(to.as_u64(), Some(400));
    assert!(device.is_none() && signature.is_none() && signature_alg.is_none() && note.is_none());
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), plain);

    // From a paired device, with a note: dollars keep their decimals.
    let signed = r#"{"v":0,"run":"r","seq":9,"ts":"1970-01-01T00:00:00Z","step":2,"agent":"main","parent":7,"hash":"blake3:00","type":"budget.amend","data":{"field":"max_usd","from":0.01,"to":1.0,"by":"link:phone-1","device":"phone-1","signature":"3045ab","signature_alg":"ecdsa_p256_sha256","note":"one more pass"}}"#;
    let ev: Event = serde_json::from_str(signed).expect("deserialize");
    let EventType::BudgetAmend {
        from, to, device, ..
    } = &ev.body
    else {
        panic!("expected budget.amend, got {:?}", ev.body)
    };
    assert_eq!(
        from.as_ref().and_then(serde_json::Number::as_f64),
        Some(0.01)
    );
    assert_eq!(to.as_f64(), Some(1.0));
    assert_eq!(device.as_deref(), Some("phone-1"));
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), signed);
}

#[test]
fn a_budget_amend_this_build_cannot_read_is_carried_as_an_extension() {
    // What a later release might write. It must not stop the trace being
    // read: the event is kept whole and left out of replay, as `ext.*` is.
    let later = r#"{"v":0,"run":"r","seq":9,"ts":"1970-01-01T00:00:00Z","step":2,"agent":"main","hash":"blake3:00","type":"budget.amend","data":{"field":"max_usd","to":null,"by":"operator"}}"#;
    let ev: Event = serde_json::from_str(later).expect("deserialize");
    match &ev.body {
        EventType::Ext { r#type, data } => {
            assert_eq!(r#type, "budget.amend");
            assert_eq!(data["by"], "operator");
        }
        other => panic!("expected Ext, got {other:?}"),
    }
}

#[test]
fn a_steering_note_and_its_reading_are_two_events() {
    // From the terminal: id, text and who, in this order, and nothing else.
    let plain = r#"{"v":0,"run":"r","seq":9,"ts":"1970-01-01T00:00:00Z","step":2,"agent":"main","parent":7,"hash":"blake3:00","type":"steer.note","data":{"id":"steer-1000-1","text":"skip the migration","by":"operator"}}"#;
    let ev: Event = serde_json::from_str(plain).expect("deserialize");
    let EventType::SteerNote {
        id,
        text,
        by,
        device,
        signature,
        signature_alg,
    } = &ev.body
    else {
        panic!("expected steer.note, got {:?}", ev.body)
    };
    assert_eq!(
        (id.as_str(), text.as_str(), by.as_str()),
        ("steer-1000-1", "skip the migration", "operator")
    );
    assert!(device.is_none() && signature.is_none() && signature_alg.is_none());
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), plain);

    // From a paired device: the three signed fields after the rest.
    let signed = r#"{"v":0,"run":"r","seq":9,"ts":"1970-01-01T00:00:00Z","step":2,"agent":"main","parent":7,"hash":"blake3:00","type":"steer.note","data":{"id":"steer-1000-2","text":"use the staging key","by":"link:phone-1","device":"phone-1","signature":"3045ab","signature_alg":"ecdsa_p256_sha256"}}"#;
    let ev: Event = serde_json::from_str(signed).expect("deserialize");
    let EventType::SteerNote { device, .. } = &ev.body else {
        panic!("expected steer.note, got {:?}", ev.body)
    };
    assert_eq!(device.as_deref(), Some("phone-1"));
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), signed);

    // The reading names the notes and repeats none of their text.
    let read = r#"{"v":0,"run":"r","seq":12,"ts":"1970-01-01T00:00:00Z","step":2,"agent":"main","hash":"blake3:00","type":"steer.read","data":{"ids":["steer-1000-1","steer-1000-2"]}}"#;
    let ev: Event = serde_json::from_str(read).expect("deserialize");
    let EventType::SteerRead { ids } = &ev.body else {
        panic!("expected steer.read, got {:?}", ev.body)
    };
    assert_eq!(ids, &["steer-1000-1", "steer-1000-2"]);
    assert_eq!(serde_json::to_string(&ev).expect("serialize"), read);
}

#[test]
fn a_fork_names_its_parent_inside_run_created() {
    // No new event type and nothing new in the envelope: the parent is a
    // field of `run.created`'s data, which a build that does not know it
    // reads past.
    let line = r#"{"v":0,"run":"run_2","seq":0,"ts":"1970-01-01T00:00:00Z","step":2,"agent":"main","hash":"blake3:00","type":"run.created","data":{"agent":"main","parent":{"hash":"blake3:ab","run_id":"run_1","seq":19,"step":2}}}"#;
    let event: Event = serde_json::from_str(line).expect("deserialize");
    let EventType::RunCreated(data) = &event.body else {
        panic!("not a run.created: {event:?}");
    };

    let parent: ForkParent = serde_json::from_value(data["parent"].clone()).expect("a parent");

    assert_eq!(
        parent,
        ForkParent {
            run_id: "run_1".into(),
            step: 2,
            seq: 19,
            hash: "blake3:ab".into(),
            mode: None,
        }
    );
    assert!(parent.by_reference());
    assert_eq!(serde_json::to_value(&parent).expect("json"), data["parent"]);
    assert_eq!(serde_json::to_string(&event).expect("serialize"), line);
}

#[test]
fn a_rerun_names_its_recording_as_a_parent_with_a_mode() {
    // No new event type and nothing new in the envelope: `mode` is one more
    // key inside the `parent` a fork already has. A fork has none, and
    // writes none, so every fork written before 0.9 reads and writes as it
    // did.
    let line = r#"{"v":0,"run":"run_2","seq":0,"ts":"1970-01-01T00:00:00Z","step":0,"agent":"main","hash":"blake3:00","type":"run.created","data":{"agent":"main","parent":{"hash":"blake3:ab","mode":"rerun","run_id":"run_1","seq":61,"step":5}}}"#;
    let event: Event = serde_json::from_str(line).expect("deserialize");
    let EventType::RunCreated(data) = &event.body else {
        panic!("not a run.created: {event:?}");
    };

    let parent: ForkParent = serde_json::from_value(data["parent"].clone()).expect("a parent");

    assert_eq!(
        parent,
        ForkParent {
            run_id: "run_1".into(),
            step: 5,
            seq: 61,
            hash: "blake3:ab".into(),
            mode: Some(tether_types::RERUN.into()),
        }
    );
    // It names a recording, and carries none of its events.
    assert!(!parent.by_reference());
    assert_eq!(serde_json::to_value(&parent).expect("json"), data["parent"]);
    assert_eq!(serde_json::to_string(&event).expect("serialize"), line);
}

#[test]
fn a_launched_run_says_what_it_was_launched_from_inside_run_created() {
    // No new event type and nothing new in the envelope: `launched_from` is
    // a field of `run.created`'s data, which a build that does not know it
    // reads past. It has the task's hash and never the task.
    let line = r#"{"v":0,"run":"run_3","seq":0,"ts":"1970-01-01T00:00:00Z","step":0,"agent":"main","hash":"blake3:00","type":"run.created","data":{"agent":"main","launched_from":{"agent":"fixer","by":"link:phone-1","device":"phone-1","signature":"3045","signature_alg":"ecdsa_p256_sha256","task_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}}}"#;
    let event: Event = serde_json::from_str(line).expect("deserialize");
    let EventType::RunCreated(data) = &event.body else {
        panic!("not a run.created: {event:?}");
    };

    let from: LaunchedFrom =
        serde_json::from_value(data["launched_from"].clone()).expect("launched_from");

    assert_eq!(
        from,
        LaunchedFrom {
            agent: "fixer".into(),
            task_sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            by: "link:phone-1".into(),
            device: Some("phone-1".into()),
            signature: Some("3045".into()),
            signature_alg: Some("ecdsa_p256_sha256".into()),
        }
    );
    assert_eq!(
        serde_json::to_value(&from).expect("json"),
        data["launched_from"]
    );
    assert_eq!(serde_json::to_string(&event).expect("serialize"), line);

    // Launched at the terminal: no device, so nothing about one is written.
    let operator = LaunchedFrom {
        by: "operator".into(),
        device: None,
        signature: None,
        signature_alg: None,
        ..from
    };
    assert_eq!(
        serde_json::to_string(&operator).expect("json"),
        r#"{"agent":"fixer","task_sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","by":"operator"}"#
    );
    // The call a launch is put to policy as.
    assert_eq!((TETHER_SERVER, LAUNCH), ("tether", "launch"));
}
