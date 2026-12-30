//! The link against `proto/remote-session-vectors.json`: the offer text,
//! the Noise handshake byte for byte, the pairing code, a Frame cut into
//! transport messages, and a sealed push. The file is written by a second
//! implementation (`scripts/remote_session_vectors.py`, which works Noise
//! and HPKE out from their specifications) and is what the app's tests run
//! against too.
//!
//! The link's side is this crate. The phone's side is the Noise library
//! used directly, with the phone's keys from the file.

use prost::Message as _;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tether_link::pair::{offer_text, parse_offer};
use tether_link::relay::PushKind;
use tether_link::remote::{
    ask, frame, push, request, response, sealed_push, Ask, Frame, Packet, PairOffer, PairRequest,
    RunStateKind, RunSummary, SealedPush, SigningAlg, StepKind,
};
use tether_link::session::{pairing_code, Handshake, Transport, CHUNK, NOISE_PARAMS, PROLOGUE};

fn file() -> Value {
    let path = format!(
        "{}/../../proto/remote-session-vectors.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).expect("the vectors file is JSON")
}

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex: {text}");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn text(value: &Value) -> String {
    value.as_str().expect("a string").to_owned()
}

fn bytes(value: &Value) -> Vec<u8> {
    unhex(value.as_str().expect("a hex string"))
}

fn list(value: &Value) -> &Vec<Value> {
    value.as_array().expect("a list")
}

fn private_key(file: &Value, name: &str) -> Vec<u8> {
    bytes(&file["keys"][name]["private_key"])
}

fn public_key(file: &Value, name: &str) -> Vec<u8> {
    bytes(&file["keys"][name]["public_key"])
}

fn sha256(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// The phone's side of a handshake, with the file's keys.
fn phone(file: &Value) -> snow::HandshakeState {
    let static_key = private_key(file, "phone_static");
    let ephemeral = private_key(file, "phone_ephemeral");
    snow::Builder::new(NOISE_PARAMS.parse().expect("params"))
        .fixed_ephemeral_key_for_testing_only(&ephemeral)
        .local_private_key(&static_key)
        .expect("key")
        .prologue(PROLOGUE)
        .expect("prologue")
        .build_initiator()
        .expect("initiator")
}

fn link(file: &Value) -> Handshake {
    Handshake::responder_with_fixed_ephemeral(
        &private_key(file, "link_static"),
        &private_key(file, "link_ephemeral"),
    )
    .expect("responder")
}

/// A handshake message alone in a Packet, as it crosses the relay.
fn handshake_packet(message: &[u8]) -> Vec<u8> {
    Packet {
        handshake: message.to_vec(),
        transport: vec![],
    }
    .encode_to_vec()
}

/// Runs the session's handshake, checking every message against the file,
/// and returns the phone's transport, the link's, and the payload the link
/// read from message 3.
fn shake(file: &Value, session: &Value) -> (snow::TransportState, Transport, Vec<u8>) {
    let name = &session["name"];
    let steps = list(&session["handshake"]);
    assert_eq!(steps.len(), 3, "{name}");
    let mut phone = phone(file);
    let mut link = link(file);
    let mut buffer = vec![0u8; 65535];
    let mut third = Vec::new();

    for (at, step) in steps.iter().enumerate() {
        let payload = bytes(&step["payload"]);
        let expected = bytes(&step["message"]);
        let from_phone = at != 1;
        assert_eq!(step["from"], if from_phone { "phone" } else { "link" });
        let sent = if from_phone {
            let n = phone.write_message(&payload, &mut buffer).expect("write");
            let sent = buffer[..n].to_vec();
            let read = link.read(&sent).expect("the link reads");
            assert_eq!(read, payload, "{name} message {}", at + 1);
            third = read;
            sent
        } else {
            let sent = link.write(&payload).expect("the link writes");
            let n = phone.read_message(&sent, &mut buffer).expect("read");
            assert_eq!(buffer[..n], payload[..]);
            sent
        };
        assert_eq!(hex(&sent), hex(&expected), "{name} message {}", at + 1);
        assert_eq!(
            hex(&handshake_packet(&sent)),
            text(&step["packet"]),
            "{name} packet {}",
            at + 1
        );
    }

    assert!(link.is_finished());
    assert_eq!(
        link.remote_static().expect("static"),
        public_key(file, "phone_static")
    );
    assert_eq!(
        phone.get_remote_static().expect("static"),
        public_key(file, "link_static")
    );
    let phone_hash = phone.get_handshake_hash().to_vec();
    let (transport, link_hash) = link.finish().expect("finish");
    assert_eq!(hex(&link_hash), text(&session["handshake_hash"]), "{name}");
    assert_eq!(phone_hash, link_hash);
    assert_eq!(
        pairing_code(&link_hash),
        text(&session["pairing_code"]),
        "{name}"
    );
    (
        phone.into_transport_mode().expect("transport"),
        transport,
        third,
    )
}

/// The Frame a transport entry is about, and its bytes. A Frame too long
/// to be in the file is made here, the way the entry describes.
fn entry_frame(entry: &Value) -> (Frame, Vec<u8>) {
    let plain = if entry["frame"].is_string() {
        bytes(&entry["frame"])
    } else {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        Frame {
            id: 7,
            body: Some(frame::Body::Response(tether_link::remote::Response {
                kind: Some(response::Kind::Blob(tether_link::remote::Blob {
                    hash: format!("blake3:{}", "ab".repeat(32)),
                    total_bytes: 70_000,
                    offset: 0,
                    data,
                    content_type: "application/octet-stream".into(),
                })),
            })),
        }
        .encode_to_vec()
    };
    assert_eq!(
        plain.len() as u64,
        entry["frame_bytes"].as_u64().expect("frame_bytes")
    );
    if entry["frame_sha256"].is_string() {
        assert_eq!(sha256(&plain), text(&entry["frame_sha256"]));
    }
    let frame = Frame::decode(plain.as_slice()).expect("a Frame");
    // What the file holds is what this crate would write for that Frame.
    assert_eq!(frame.encode_to_vec(), plain);
    (frame, plain)
}

/// Checks a Packet's transport messages against an entry, which gives
/// them whole or, for a long Frame, by length and hash.
fn assert_packet(entry: &Value, packet: &Packet, context: &str) {
    let encoded = packet.encode_to_vec();
    assert!(packet.handshake.is_empty());
    if entry["messages"].is_array() {
        let expected: Vec<String> = list(&entry["messages"]).iter().map(text).collect();
        let ours: Vec<String> = packet.transport.iter().map(|m| hex(m)).collect();
        assert_eq!(ours, expected, "{context}");
        assert_eq!(hex(&encoded), text(&entry["packet"]), "{context}");
    } else {
        let lengths: Vec<u64> = list(&entry["message_bytes"])
            .iter()
            .map(|n| n.as_u64().expect("a length"))
            .collect();
        let ours: Vec<u64> = packet.transport.iter().map(|m| m.len() as u64).collect();
        assert_eq!(ours, lengths, "{context}");
        let hashes: Vec<String> = list(&entry["messages_sha256"]).iter().map(text).collect();
        let ours: Vec<String> = packet.transport.iter().map(|m| sha256(m)).collect();
        assert_eq!(ours, hashes, "{context}");
        assert_eq!(sha256(&encoded), text(&entry["packet_sha256"]), "{context}");
    }
}

#[test]
fn the_offer_text_is_the_one_in_the_file() {
    let file = file();
    let offer = &file["offer"];
    let fields = &offer["fields"];
    let ours = PairOffer {
        relay_url: text(&fields["relay_url"]),
        link_device_id: text(&fields["link_device_id"]),
        link_static_pubkey: bytes(&fields["link_static_pubkey"]),
        offer_token: text(&fields["offer_token"]),
        host_name: text(&fields["host_name"]),
    };
    assert_eq!(hex(&ours.encode_to_vec()), text(&offer["pair_offer"]));
    assert_eq!(offer_text(&ours), text(&offer["text"]));
    assert_eq!(parse_offer(&text(&offer["text"])).expect("parse"), ours);
    assert_eq!(ours.link_static_pubkey, public_key(&file, "link_static"));
}

#[test]
fn the_pairing_codes_are_the_ones_in_the_file() {
    let file = file();
    let codes = list(&file["pairing_codes"]["vectors"]);
    assert!(codes.len() >= 4);
    for case in codes {
        assert_eq!(
            pairing_code(&bytes(&case["handshake_hash"])),
            text(&case["code"])
        );
    }
    // One that starts with a zero, so a number printed bare would be short.
    assert!(codes
        .iter()
        .any(|case| text(&case["code"]).starts_with('0')));
}

#[test]
fn the_file_names_the_protocol_this_crate_speaks() {
    let file = file();
    let noise = &file["noise"];
    assert_eq!(noise["protocol"], NOISE_PARAMS);
    assert_eq!(text(&noise["prologue"]).as_bytes(), PROLOGUE);
    assert_eq!(noise["chunk_bytes"], CHUNK as u64);
    assert_eq!(
        file["protocol_version"],
        tether_link::remote::PROTOCOL_VERSION
    );
    assert_eq!(
        text(&file["push"]["info"]).as_bytes(),
        tether_link::push::INFO
    );
}

#[test]
fn every_handshake_and_transport_message_is_the_one_in_the_file() {
    let file = file();
    let sessions = list(&file["noise"]["sessions"]);
    assert!(sessions.len() >= 2);
    for session in sessions {
        let name = &session["name"];
        let (mut phone, mut link, _) = shake(&file, session);
        let mut buffer = vec![0u8; 65535];
        for (at, entry) in list(&session["transport"]).iter().enumerate() {
            let context = format!("{name} transport {at}");
            let (frame, plain) = entry_frame(entry);
            if entry["from"] == "link" {
                let packet = link.seal(&frame).expect("seal");
                assert_packet(entry, &packet, &context);
                let mut joined = Vec::new();
                for message in &packet.transport {
                    let n = phone.read_message(message, &mut buffer).expect("open");
                    joined.extend_from_slice(&buffer[..n]);
                }
                assert_eq!(joined, plain, "{context}");
            } else {
                // The phone's side of the cut, done by hand.
                let mut pieces: Vec<&[u8]> = plain.chunks(CHUNK).collect();
                if pieces.is_empty() {
                    pieces.push(&[]);
                }
                let mut transport = Vec::new();
                for piece in pieces {
                    let n = phone.write_message(piece, &mut buffer).expect("seal");
                    transport.push(buffer[..n].to_vec());
                }
                let packet = Packet {
                    handshake: vec![],
                    transport,
                };
                assert_packet(entry, &packet, &context);
                assert_eq!(link.open(&packet).expect("open"), frame, "{context}");
            }
        }
    }
}

#[test]
fn the_sessions_cover_a_cut_frame_an_empty_one_and_both_directions() {
    let file = file();
    let entries: Vec<&Value> = list(&file["noise"]["sessions"])
        .iter()
        .flat_map(|session| list(&session["transport"]))
        .collect();
    let messages = |entry: &Value| {
        entry["messages"]
            .as_array()
            .or(entry["message_bytes"].as_array())
            .expect("messages")
            .len()
    };
    assert!(entries.iter().any(|e| messages(e) > 1), "a cut frame");
    assert!(
        entries.iter().any(|e| e["frame_bytes"] == 0),
        "an empty one"
    );
    for side in ["phone", "link"] {
        // Twice from each side, so each direction's counter moves.
        assert!(entries.iter().filter(|e| e["from"] == side).count() >= 2);
    }
}

#[test]
fn the_pairing_session_carries_the_pair_request_and_a_pair_result() {
    let file = file();
    let session = list(&file["noise"]["sessions"])
        .iter()
        .find(|session| session["name"] == "pairing")
        .expect("a pairing session");
    let (_, _, payload) = shake(&file, session);
    let request = PairRequest::decode(payload.as_slice()).expect("a PairRequest");
    let fields = &file["noise"]["pair_request"];
    assert_eq!(request.offer_token, text(&fields["offer_token"]));
    assert_eq!(
        request.offer_token,
        text(&file["offer"]["fields"]["offer_token"])
    );
    assert_eq!(request.device_id, text(&fields["device_id"]));
    assert_eq!(request.device_name, text(&fields["device_name"]));
    assert_eq!(request.platform, text(&fields["platform"]));
    assert_eq!(request.signing_alg(), SigningAlg::EcdsaP256Sha256);
    assert_eq!(fields["signing_alg"], "ECDSA_P256_SHA256");
    assert_eq!(
        request.device_static_pubkey,
        public_key(&file, "phone_static")
    );
    assert_eq!(
        request.device_push_pubkey,
        public_key(&file, "push_recipient")
    );
    assert_eq!(
        request.device_signing_pubkey,
        bytes(&fields["device_signing_pubkey"])
    );
    // Nothing in it the file does not say.
    assert_eq!(request.encode_to_vec(), payload);

    let (first, _) = entry_frame(&list(&session["transport"])[0]);
    assert_eq!(first.id, 0);
    let Some(frame::Body::Push(pushed)) = first.body else {
        panic!("the first Frame after a pairing handshake is a Push");
    };
    let Some(push::Kind::Pair(result)) = pushed.kind else {
        panic!("and the Push is a PairResult");
    };
    assert!(result.accepted);
}

#[test]
fn a_session_starts_with_hello() {
    let file = file();
    let session = list(&file["noise"]["sessions"])
        .iter()
        .find(|session| session["name"] == "session")
        .expect("a session");
    let (first, _) = entry_frame(&list(&session["transport"])[0]);
    let Some(frame::Body::Request(asked)) = first.body else {
        panic!("a Request");
    };
    let Some(request::Kind::Hello(hello)) = asked.kind else {
        panic!("Hello first");
    };
    // The recorded phone is a 0.2.1 one and stays so, so that the sealed
    // bytes of the sessions never change. A 0.3 link serves it: only the
    // first number is compared.
    assert_eq!(hello.protocol_version, "0.2.1");
    let major = |version: &str| version.split('.').next().map(str::to_owned);
    assert_eq!(
        major(&hello.protocol_version),
        major(tether_link::remote::PROTOCOL_VERSION)
    );
}

fn push_kind(name: &str) -> PushKind {
    PushKind::from_str_name(name).unwrap_or_else(|| panic!("no PushKind {name}"))
}

#[test]
fn the_sealed_pushes_open_with_the_recipient_key() {
    let file = file();
    let private = private_key(&file, "push_recipient");
    let vectors = list(&file["push"]["vectors"]);
    assert!(vectors.len() >= 2);
    for vector in vectors {
        let name = &vector["name"];
        let kind = push_kind(&text(&vector["push_kind"]));
        assert_eq!(bytes(&vector["aad"]), [kind as i32 as u8], "{name}");
        let sealed = bytes(&vector["sealed"]);
        // The encapsulated key first: here, the fixed ephemeral public key.
        assert_eq!(sealed[..32], public_key(&file, "push_ephemeral")[..]);

        let plain = bytes(&vector["sealed_push"]);
        let expected = SealedPush::decode(plain.as_slice()).expect("a SealedPush");
        assert_eq!(expected.encode_to_vec(), plain, "{name}");
        let opened = tether_link::push::open(&private, kind, &sealed).expect("open");
        assert_eq!(opened, expected, "{name}");

        // Under another kind, or with a bit changed, it does not open.
        let other = if kind == PushKind::Ask {
            PushKind::Wake
        } else {
            PushKind::Ask
        };
        assert!(tether_link::push::open(&private, other, &sealed).is_err());
        let mut bent = sealed.clone();
        *bent.last_mut().expect("bytes") ^= 1;
        assert!(tether_link::push::open(&private, kind, &bent).is_err());
    }
}

#[test]
fn the_ask_push_says_what_the_file_describes() {
    let file = file();
    let vector = list(&file["push"]["vectors"])
        .iter()
        .find(|vector| vector["name"] == "ask")
        .expect("an ask");
    let private = private_key(&file, "push_recipient");
    let opened =
        tether_link::push::open(&private, PushKind::Ask, &bytes(&vector["sealed"])).expect("open");
    assert_eq!(opened.counter, 4);
    let Some(sealed_push::Kind::Ask(ask)) = opened.kind else {
        panic!("an ask");
    };
    assert_eq!(ask.subject_seq, 15);
    assert_eq!(ask.tool, "sandbox.exec");
}

#[test]
fn what_the_link_seals_opens_the_same_way() {
    // The link's own sealing uses a new ephemeral key each time, so its
    // bytes cannot be in the file. It is the same construction: what it
    // seals to the file's recipient opens with the file's private key.
    let file = file();
    let vector = &list(&file["push"]["vectors"])[0];
    let push = SealedPush::decode(bytes(&vector["sealed_push"]).as_slice()).expect("push");
    let kind = push_kind(&text(&vector["push_kind"]));
    let sealed =
        tether_link::push::seal(&public_key(&file, "push_recipient"), kind, &push).expect("seal");
    assert_ne!(hex(&sealed), text(&vector["sealed"]));
    assert_eq!(sealed.len(), bytes(&vector["sealed"]).len());
    let opened = tether_link::push::open(&private_key(&file, "push_recipient"), kind, &sealed)
        .expect("open");
    assert_eq!(opened, push);
}

/// The forward-compat entry called `name`: its fields and its protobuf.
fn unknown_value(file: &Value, name: &str, message: &str) -> (Value, Vec<u8>) {
    let vector = list(&file["unknown_values"]["vectors"])
        .iter()
        .find(|vector| vector["name"] == name)
        .unwrap_or_else(|| panic!("no unknown-values entry {name}"));
    assert_eq!(vector["message"], message, "{name}");
    (vector["fields"].clone(), bytes(&vector["protobuf"]))
}

#[test]
fn a_run_summary_with_an_unknown_state_and_step_kind_is_read_and_kept() {
    // docs/REMOTE.md, "Unknown values": a newer link sends an enum value
    // this version does not have. It decodes, and the number is kept.
    let file = file();
    let (fields, plain) = unknown_value(&file, "run_summary", "remote.RunSummary");
    let run = RunSummary::decode(plain.as_slice()).expect("a RunSummary");

    assert_eq!(i64::from(run.state), fields["state"]);
    assert_eq!(run.state, 42);
    assert!(RunStateKind::try_from(run.state).is_err());
    let step = run.last_step.as_ref().expect("a last step");
    assert_eq!(i64::from(step.kind), fields["last_step"]["kind"]);
    assert_eq!(step.kind, 42);
    assert!(StepKind::try_from(step.kind).is_err());

    // Nothing else is lost to the values that are not known.
    assert_eq!(run.run_id, text(&fields["run_id"]));
    assert_eq!(run.agent, text(&fields["agent"]));
    assert_eq!(run.state_reason, text(&fields["state_reason"]));
    assert_eq!(u64::from(run.pending_asks), fields["pending_asks"]);
    assert_eq!(step.title, text(&fields["last_step"]["title"]));
    assert_eq!(step.cost_usd_micros, fields["last_step"]["cost_usd_micros"]);
    assert_eq!(step.first_seq, fields["last_step"]["first_seq"]);
    assert_eq!(step.last_seq, fields["last_step"]["last_seq"]);
    // Written again, it is the same bytes: 42 goes on as 42.
    assert_eq!(run.encode_to_vec(), plain);
}

#[test]
fn an_ask_with_an_unknown_status_is_read_and_kept() {
    let file = file();
    let (fields, plain) = unknown_value(&file, "ask", "remote.Ask");
    let ask = Ask::decode(plain.as_slice()).expect("an Ask");

    assert_eq!(i64::from(ask.status), fields["status"]);
    assert_eq!(ask.status, 42);
    assert!(ask::Status::try_from(ask.status).is_err());

    assert_eq!(ask.run_id, text(&fields["run_id"]));
    assert_eq!(ask.subject_seq, fields["subject_seq"]);
    assert_eq!(ask.prompt, text(&fields["prompt"]));
    assert_eq!(ask.args_json, text(&fields["args_json"]));
    assert_eq!(ask.on_timeout, text(&fields["on_timeout"]));
    assert_eq!(ask.nonce, bytes(&fields["nonce"]));
    assert_eq!(ask.encode_to_vec(), plain);
}

#[test]
fn a_sealed_push_of_an_unknown_kind_is_read_with_no_kind_set() {
    let file = file();
    let (fields, plain) = unknown_value(&file, "sealed_push", "remote.SealedPush");

    // The field really is one this version does not have: the bytes end
    // with its tag, its length and its content.
    let number = fields["unknown_field"].as_u64().expect("a field number");
    assert!(!(3..=6).contains(&number), "{number} is a kind");
    assert!(number < 16, "a one-byte tag");
    let content = bytes(&fields["unknown_field_bytes"]);
    let mut field = vec![(number as u8) << 3 | 2, content.len() as u8];
    field.extend_from_slice(&content);
    assert!(plain.ends_with(&field));

    let push = SealedPush::decode(plain.as_slice()).expect("a SealedPush");
    assert_eq!(push.kind, None);
    assert_eq!(push.sent_at_unix, fields["sent_at_unix"]);
    assert_eq!(push.counter, fields["counter"]);
    // Everything before the unknown field is what the link read.
    assert_eq!(push.encode_to_vec(), plain[..plain.len() - field.len()]);
}

#[test]
fn each_request_added_in_0_3_is_read_whole_and_its_signature_holds() {
    // The other direction of "Unknown values": a `Request` as a phone newer
    // than the link sends it. This link is 0.3 and reads all four; the
    // bytes are what a link from before 0.3 is tested against, which finds
    // no kind and says UNSUPPORTED.
    use tether_link::signing::{verify_timed, DeviceKey, Timed};
    let file = file();
    let signed: Value = serde_json::from_str(
        &std::fs::read_to_string(format!(
            "{}/../../proto/remote-vectors.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("remote-vectors.json"),
    )
    .expect("JSON");
    let public = bytes(&signed["keys"]["ECDSA_P256_SHA256"]["public_key"]);
    let key = DeviceKey {
        alg: SigningAlg::EcdsaP256Sha256,
        public_key: &public,
    };
    fn holds<T: Timed>(key: DeviceKey<'_>, message: &T, fields: &Value) {
        assert_eq!(message.device_id(), text(&fields["device_id"]));
        assert_eq!(message.issued_at_unix(), fields["issued_at_unix"]);
        assert_eq!(message.nonce(), bytes(&fields["nonce"]));
        assert_eq!(verify_timed(key, message), Ok(()), "{}", T::WHAT);
    }

    let mut seen = Vec::new();
    for name in [
        "request_steer",
        "request_amend",
        "request_fork",
        "request_launch",
    ] {
        let (fields, plain) = unknown_value(&file, name, "remote.Request");
        let request = tether_link::remote::Request::decode(plain.as_slice()).expect("a Request");
        // The field the kind is in is the one the entry names: the tag is
        // the first bytes, a varint of (field << 3 | 2).
        let vector = list(&file["unknown_values"]["vectors"])
            .iter()
            .find(|vector| vector["name"] == name)
            .expect("the entry");
        let field = vector["request_field"].as_u64().expect("request_field");
        assert_eq!(
            u64::from(plain[0] & 0x7f) | u64::from(plain[1]) << 7,
            field << 3 | 2
        );
        assert!((20..=23).contains(&field), "{field}");
        seen.push(field);

        match request.kind.as_ref().expect("a kind this link knows") {
            request::Kind::Steer(steer) => {
                assert_eq!((name, field), ("request_steer", 23));
                assert_eq!(steer.text, text(&fields["text"]));
                holds(key, steer, &fields);
            }
            request::Kind::AmendBudget(amend) => {
                assert_eq!((name, field), ("request_amend", 21));
                assert_eq!(amend.field, "max_usd");
                assert_eq!(amend.to, 40_000_000);
                holds(key, amend, &fields);
            }
            request::Kind::Fork(fork) => {
                assert_eq!((name, field), ("request_fork", 20));
                assert_eq!(u64::from(fork.step), fields["step"]);
                assert_eq!(fork.note, text(&fields["note"]));
                holds(key, fork, &fields);
            }
            request::Kind::Launch(launch) => {
                assert_eq!((name, field), ("request_launch", 22));
                assert_eq!(launch.task, text(&fields["task"]));
                holds(key, launch, &fields);
            }
            other => panic!("{name} is {other:?}"),
        }
        assert_eq!(request.encode_to_vec(), plain, "{name}");
    }
    seen.sort_unstable();
    assert_eq!(seen, [20, 21, 22, 23]);
}

#[test]
fn a_fork_with_rerun_is_read_whole_and_to_a_link_without_the_fields_is_not_signed() {
    // What 0.5.0 added to `Fork`, as a phone newer than the link sends it.
    use tether_link::signing::{verify_timed, DeviceKey, SigningError};
    let file = file();
    let signed: Value = serde_json::from_str(
        &std::fs::read_to_string(format!(
            "{}/../../proto/remote-vectors.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .expect("remote-vectors.json"),
    )
    .expect("JSON");
    let public = bytes(&signed["keys"]["ECDSA_P256_SHA256"]["public_key"]);
    let key = DeviceKey {
        alg: SigningAlg::EcdsaP256Sha256,
        public_key: &public,
    };
    let (fields, plain) = unknown_value(&file, "request_fork_rerun", "remote.Request");
    let request = tether_link::remote::Request::decode(plain.as_slice()).expect("a Request");
    let Some(request::Kind::Fork(fork)) = &request.kind else {
        panic!("{request:?}");
    };
    assert!(fork.rerun);
    assert_eq!(fork.task, text(&fields["task"]));
    assert_eq!(fork.note, text(&fields["note"]));
    assert_eq!(verify_timed(key, fork), Ok(()));
    assert_eq!(request.encode_to_vec(), plain);

    // A link from 0.3 or 0.4 has neither field, so what it reads is this:
    // a plain fork, whose signature it checks as one. It does not hold, so
    // that link refuses and makes no plain fork in the rerun's place.
    let older = tether_link::remote::Fork {
        rerun: false,
        task: String::new(),
        ..fork.clone()
    };
    assert_eq!(verify_timed(key, &older), Err(SigningError::Mismatch));
}
