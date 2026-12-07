//! The generated types are the two `.proto` files, and the versions this
//! crate says it speaks are the ones those files name.

use prost::Message;
use tether_link::{relay, remote};

fn proto(name: &str) -> String {
    let path = format!("{}/../../proto/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

#[test]
fn the_versions_are_the_ones_the_proto_files_name() {
    let line = |version: &str| format!("// Protocol version {version}");
    assert!(proto("remote.proto").contains(&line(remote::PROTOCOL_VERSION)));
    assert!(proto("relay.proto").contains(&line(relay::PROTOCOL_VERSION)));
}

#[test]
fn a_signed_answer_survives_the_trip_inside_a_frame() {
    let answer = remote::Answer {
        run_id: "run_1796515200000_0".into(),
        subject_seq: 15,
        allow: false,
        note: "Not on main.".into(),
        device_id: "test-device".into(),
        nonce: (0u8..16).collect(),
        signature: vec![0x30, 0x44],
    };
    let frame = remote::Frame {
        id: 7,
        body: Some(remote::frame::Body::Request(remote::Request {
            kind: Some(remote::request::Kind::Answer(answer.clone())),
        })),
    };

    let back = remote::Frame::decode(frame.encode_to_vec().as_slice()).expect("decodes");

    assert_eq!(back, frame);
    let Some(remote::frame::Body::Request(request)) = back.body else {
        panic!("not a request");
    };
    assert_eq!(request.kind, Some(remote::request::Kind::Answer(answer)));
}

#[test]
fn the_relay_carries_a_frame_as_bytes_it_cannot_read() {
    // What the link hands the relay: ciphertext and who it is for.
    let envelope = relay::ClientFrame {
        id: 1,
        kind: Some(relay::client_frame::Kind::Envelope(relay::Envelope {
            to_device: "test-device".into(),
            ciphertext: vec![0xde, 0xad, 0xbe, 0xef],
            // Set by the relay on delivery, not by the sender.
            from_device: String::new(),
        })),
    };

    let back = relay::ClientFrame::decode(envelope.encode_to_vec().as_slice()).expect("decodes");

    assert_eq!(back, envelope);
}

#[test]
fn a_resume_may_carry_the_answer_to_the_ask_that_expired() {
    let resume = remote::Resume {
        run_id: "run_1796515200000_0".into(),
        answer: Some(remote::Answer {
            allow: true,
            ..Default::default()
        }),
        ..Default::default()
    };

    let back = remote::Resume::decode(resume.encode_to_vec().as_slice()).expect("decodes");

    assert!(back.answer.is_some_and(|answer| answer.allow));
    assert!(remote::Resume::default().answer.is_none());
}
