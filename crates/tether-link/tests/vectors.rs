//! `signing` against `proto/remote-vectors.json`: the same bytes, hashes
//! and signatures a second implementation (`scripts/remote_vectors.py`)
//! worked out, and the file the app's tests run against too.

use serde_json::Value;
use tether_link::remote::{AmendBudget, Answer, Fork, Halt, Launch, Resume, SigningAlg, Steer};
use tether_link::signing::{
    amend_bytes, answer_bytes, digest, fork_bytes, fork_rerun_bytes, halt_bytes, launch_bytes,
    resume_bytes, steer_bytes, verify_answer, verify_halt, verify_resume, verify_timed, DeviceKey,
    SigningError,
};

const ALGS: [(&str, SigningAlg); 2] = [
    ("ECDSA_P256_SHA256", SigningAlg::EcdsaP256Sha256),
    ("ED25519", SigningAlg::Ed25519),
];

fn file() -> Value {
    let path = format!(
        "{}/../../proto/remote-vectors.json",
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

fn public_key(file: &Value, alg: &str) -> Vec<u8> {
    bytes(&file["keys"][alg]["public_key"])
}

/// The vector called `name`.
fn vector<'a>(file: &'a Value, name: &str) -> &'a Value {
    file["vectors"]
        .as_array()
        .expect("vectors")
        .iter()
        .find(|vector| vector["name"] == name)
        .unwrap_or_else(|| panic!("no vector {name}"))
}

fn answer(fields: &Value) -> Answer {
    Answer {
        run_id: text(&fields["run_id"]),
        subject_seq: fields["subject_seq"].as_u64().expect("subject_seq"),
        allow: fields["allow"].as_bool().expect("allow"),
        note: text(&fields["note"]),
        device_id: text(&fields["device_id"]),
        nonce: bytes(&fields["nonce"]),
        signature: vec![],
    }
}

fn halt(fields: &Value) -> Halt {
    Halt {
        run_id: text(&fields["run_id"]),
        reason: text(&fields["reason"]),
        device_id: text(&fields["device_id"]),
        issued_at_unix: fields["issued_at_unix"].as_i64().expect("issued_at_unix"),
        nonce: bytes(&fields["nonce"]),
        signature: vec![],
    }
}

/// A `Resume` from a vector's fields. The vector gives the inner answer
/// only by its signature, which is all of it that is signed.
fn resume(fields: &Value) -> Resume {
    let inner = fields["answer_signature"].as_str().map(|signature| Answer {
        signature: unhex(signature),
        ..Answer::default()
    });
    Resume {
        run_id: text(&fields["run_id"]),
        answer: inner,
        device_id: text(&fields["device_id"]),
        issued_at_unix: fields["issued_at_unix"].as_i64().expect("issued_at_unix"),
        nonce: bytes(&fields["nonce"]),
        signature: vec![],
    }
}

fn issued_at(fields: &Value) -> i64 {
    fields["issued_at_unix"].as_i64().expect("issued_at_unix")
}

fn steer(fields: &Value) -> Steer {
    Steer {
        run_id: text(&fields["run_id"]),
        text: text(&fields["text"]),
        device_id: text(&fields["device_id"]),
        issued_at_unix: issued_at(fields),
        nonce: bytes(&fields["nonce"]),
        signature: vec![],
    }
}

fn amend(fields: &Value) -> AmendBudget {
    AmendBudget {
        run_id: text(&fields["run_id"]),
        field: text(&fields["field"]),
        to: fields["to"].as_i64().expect("to"),
        note: text(&fields["note"]),
        device_id: text(&fields["device_id"]),
        issued_at_unix: issued_at(fields),
        nonce: bytes(&fields["nonce"]),
        signature: vec![],
    }
}

fn fork(fields: &Value) -> Fork {
    Fork {
        run_id: text(&fields["run_id"]),
        step: u32::try_from(fields["step"].as_u64().expect("step")).expect("a step"),
        note: text(&fields["note"]),
        device_id: text(&fields["device_id"]),
        issued_at_unix: issued_at(fields),
        nonce: bytes(&fields["nonce"]),
        signature: vec![],
        // A vector with a task is one for a fork that runs the program.
        rerun: fields.get("task").is_some(),
        task: fields.get("task").map(text).unwrap_or_default(),
    }
}

fn launch(fields: &Value) -> Launch {
    Launch {
        project_id: text(&fields["project_id"]),
        name: text(&fields["name"]),
        task: text(&fields["task"]),
        device_id: text(&fields["device_id"]),
        issued_at_unix: issued_at(fields),
        nonce: bytes(&fields["nonce"]),
        signature: vec![],
    }
}

/// This crate's `SignedBytes` for a vector.
fn signed_bytes(vector: &Value) -> Vec<u8> {
    let fields = &vector["fields"];
    match vector["kind"].as_str().expect("kind") {
        "answer" => answer_bytes(&answer(fields)),
        "halt" => halt_bytes(&halt(fields)),
        "resume" => resume_bytes(&resume(fields)),
        "steer" => steer_bytes(&steer(fields)),
        "amend" => amend_bytes(&amend(fields)),
        "fork" => fork_bytes(&fork(fields)),
        "fork_rerun" => fork_rerun_bytes(&fork(fields)),
        "launch" => launch_bytes(&launch(fields)),
        other => panic!("a kind this test does not know: {other}"),
    }
}

#[test]
fn the_file_covers_every_kind_and_both_algorithms() {
    let file = file();
    let vectors = file["vectors"].as_array().expect("vectors");
    for kind in [
        "answer",
        "halt",
        "resume",
        "steer",
        "amend",
        "fork",
        "fork_rerun",
        "launch",
    ] {
        assert!(
            vectors.iter().any(|vector| vector["kind"] == kind),
            "{kind}"
        );
    }
    for vector in vectors {
        for (alg, _) in ALGS {
            assert!(
                vector["signatures"][alg].is_string(),
                "{} {alg}",
                vector["name"]
            );
        }
    }
}

#[test]
fn the_signed_bytes_and_their_hash_are_the_ones_in_the_file() {
    let file = file();
    for vector in file["vectors"].as_array().expect("vectors") {
        let name = &vector["name"];
        let ours = signed_bytes(vector);
        assert_eq!(hex(&ours), text(&vector["signed_bytes"]), "{name}");
        assert_eq!(hex(&digest(&ours)), text(&vector["sha256"]), "{name}");
    }
}

#[test]
fn every_signature_in_the_file_verifies_under_its_algorithm() {
    let file = file();
    for vector in file["vectors"].as_array().expect("vectors") {
        let ours = signed_bytes(vector);
        for (name, alg) in ALGS {
            let public_key = public_key(&file, name);
            let key = DeviceKey {
                alg,
                public_key: &public_key,
            };
            let signature = bytes(&vector["signatures"][name]);
            assert_eq!(
                key.verify(&ours, &signature),
                Ok(()),
                "{} {name}",
                vector["name"]
            );
        }
    }
}

#[test]
fn a_signature_does_not_verify_over_other_bytes_or_under_another_key() {
    let file = file();
    for vector in file["vectors"].as_array().expect("vectors") {
        let ours = signed_bytes(vector);
        for (name, alg) in ALGS {
            let public_key = public_key(&file, name);
            let key = DeviceKey {
                alg,
                public_key: &public_key,
            };
            let signature = bytes(&vector["signatures"][name]);

            // One bit of the message.
            let mut other = ours.clone();
            *other.last_mut().expect("bytes") ^= 1;
            assert_eq!(key.verify(&other, &signature), Err(SigningError::Mismatch));

            // One bit of the signature: no longer matching, or no longer
            // a signature at all.
            let mut bent = signature.clone();
            *bent.last_mut().expect("signature") ^= 1;
            assert!(matches!(
                key.verify(&ours, &bent),
                Err(SigningError::Mismatch | SigningError::Malformed(_))
            ));

            // The other algorithm's signature under this key.
            let (other_name, _) = ALGS.iter().find(|(n, _)| *n != name).expect("two");
            let theirs = bytes(&vector["signatures"][*other_name]);
            assert!(key.verify(&ours, &theirs).is_err());
        }
    }
}

#[test]
fn a_changed_field_breaks_the_signature() {
    let file = file();
    let vector = vector(&file, "answer_allow");
    for (name, alg) in ALGS {
        let public_key = public_key(&file, name);
        let key = DeviceKey {
            alg,
            public_key: &public_key,
        };
        let mut signed = answer(&vector["fields"]);
        signed.signature = bytes(&vector["signatures"][name]);
        assert_eq!(verify_answer(key, &signed), Ok(()));

        // An allow turned into a deny, another call, another run, another
        // device, a note added: each is a different message.
        let changes: [fn(&mut Answer); 5] = [
            |a| a.allow = !a.allow,
            |a| a.subject_seq += 1,
            |a| a.run_id.push('x'),
            |a| a.device_id.push('x'),
            |a| a.note.push('x'),
        ];
        for change in changes {
            let mut changed = signed.clone();
            change(&mut changed);
            assert_eq!(verify_answer(key, &changed), Err(SigningError::Mismatch));
        }
    }
}

#[test]
fn a_halt_verifies_and_a_later_time_on_it_does_not() {
    let file = file();
    let vector = vector(&file, "halt");
    for (name, alg) in ALGS {
        let public_key = public_key(&file, name);
        let key = DeviceKey {
            alg,
            public_key: &public_key,
        };
        let mut signed = halt(&vector["fields"]);
        signed.signature = bytes(&vector["signatures"][name]);
        assert_eq!(verify_halt(key, &signed), Ok(()));
        signed.issued_at_unix += 600;
        assert_eq!(verify_halt(key, &signed), Err(SigningError::Mismatch));
    }
}

#[test]
fn a_resume_with_an_answer_checks_the_answer_too() {
    let file = file();
    let pairs = [
        ("ECDSA_P256_SHA256", "resume_with_answer_ecdsa_p256_sha256"),
        ("ED25519", "resume_with_answer_ed25519"),
    ];
    for (name, vector_name) in pairs {
        let alg = ALGS.iter().find(|(n, _)| *n == name).expect("alg").1;
        let public_key = public_key(&file, name);
        let key = DeviceKey {
            alg,
            public_key: &public_key,
        };

        // The answer inside each resume vector is `answer_allow`, signed
        // with the same key.
        let inner_vector = vector(&file, "answer_allow");
        let mut inner = answer(&inner_vector["fields"]);
        inner.signature = bytes(&inner_vector["signatures"][name]);
        let outer = vector(&file, vector_name);
        assert_eq!(
            outer["fields"]["answer_signature"],
            inner_vector["signatures"][name]
        );

        let mut signed = resume(&outer["fields"]);
        signed.answer = Some(inner.clone());
        signed.signature = bytes(&outer["signatures"][name]);
        assert_eq!(verify_resume(key, &signed), Ok(()));

        // The same signature bytes around an answer that says something
        // else: the resume's own signature still holds, the answer's fails.
        let mut flipped = signed.clone();
        flipped.answer = Some(Answer {
            allow: false,
            ..inner.clone()
        });
        assert_eq!(verify_resume(key, &flipped), Err(SigningError::Mismatch));

        // Without its answer it is a different message.
        let mut bare = signed.clone();
        bare.answer = None;
        assert_eq!(verify_resume(key, &bare), Err(SigningError::Mismatch));
    }
}

#[test]
fn an_answer_for_another_run_cannot_ride_inside_a_resume() {
    let file = file();
    let name = "ED25519";
    let public_key = public_key(&file, name);
    let key = DeviceKey {
        alg: SigningAlg::Ed25519,
        public_key: &public_key,
    };
    let inner_vector = vector(&file, "answer_allow");
    let mut inner = answer(&inner_vector["fields"]);
    inner.signature = bytes(&inner_vector["signatures"][name]);
    assert_eq!(verify_answer(key, &inner), Ok(()));

    // A resume carrying that validly signed answer, relabelled for another
    // run. The resume's own signature covers only the answer's signature
    // bytes, which have not changed, so it still holds: it is the check
    // that the answer names the same run that refuses this.
    let outer = vector(&file, "resume_with_answer_ed25519");
    let mut signed = resume(&outer["fields"]);
    signed.signature = bytes(&outer["signatures"][name]);
    let mut other_run = inner.clone();
    other_run.run_id = "run_other".into();
    signed.answer = Some(other_run);
    assert_eq!(
        verify_resume(key, &signed),
        Err(SigningError::AnswerNotBound)
    );
}

#[test]
fn a_p256_signature_with_a_high_s_is_accepted() {
    // The Secure Enclave does not put `s` in the lower half, so a phone's
    // signature is as often high as low. The vectors are all low.
    let file = file();
    let vector = vector(&file, "halt");
    let public_key = public_key(&file, "ECDSA_P256_SHA256");
    let key = DeviceKey {
        alg: SigningAlg::EcdsaP256Sha256,
        public_key: &public_key,
    };
    let low = p256::ecdsa::Signature::from_der(&bytes(&vector["signatures"]["ECDSA_P256_SHA256"]))
        .expect("a DER signature");
    let (r, s) = (low.r(), low.s());
    let high = p256::ecdsa::Signature::from_scalars(*r, -*s).expect("a signature");
    assert_ne!(high, low);
    assert_eq!(high.normalize_s(), low, "s is in the upper half");

    let ours = signed_bytes(vector);
    assert_eq!(key.verify(&ours, high.to_der().as_bytes()), Ok(()));
}

#[test]
fn each_steering_request_verifies_as_signed_and_not_with_any_field_changed() {
    let file = file();
    for (alg_name, alg) in ALGS {
        let public = public_key(&file, alg_name);
        let key = DeviceKey {
            alg,
            public_key: &public,
        };
        let signature = |name: &str| bytes(&vector(&file, name)["signatures"][alg_name]);
        let fields = |name: &str| vector(&file, name)["fields"].clone();

        let mut note = steer(&fields("steer"));
        note.signature = signature("steer");
        assert_eq!(verify_timed(key, &note), Ok(()));
        note.text.push('!');
        assert_eq!(verify_timed(key, &note), Err(SigningError::Mismatch));

        // Forty dollars is not forty dollars and a millionth, nor is it
        // forty of anything else.
        let mut limit = amend(&fields("amend_max_usd"));
        limit.signature = signature("amend_max_usd");
        assert_eq!(verify_timed(key, &limit), Ok(()));
        limit.to += 1;
        assert_eq!(verify_timed(key, &limit), Err(SigningError::Mismatch));
        limit.to -= 1;
        limit.field = "max_tokens".into();
        assert_eq!(verify_timed(key, &limit), Err(SigningError::Mismatch));

        let mut child = fork(&fields("fork"));
        child.signature = signature("fork");
        assert_eq!(verify_timed(key, &child), Ok(()));
        child.step += 1;
        assert_eq!(verify_timed(key, &child), Err(SigningError::Mismatch));

        // A fork that runs the program again is signed as its own kind,
        // with the task in it.
        let mut again = fork(&fields("fork_rerun"));
        assert!(again.rerun);
        again.signature = signature("fork_rerun");
        assert_eq!(verify_timed(key, &again), Ok(()));
        again.task.push_str(" And the linter.");
        assert_eq!(verify_timed(key, &again), Err(SigningError::Mismatch));
        // Neither signature is the other's. A plain fork's does not hold
        // once `rerun` is set on it, with or without a task; and what a
        // link from before 0.5 reads of a rerun, a plain fork of the same
        // run, step and note, is not what was signed.
        let mut raised = fork(&fields("fork"));
        raised.signature = signature("fork");
        raised.rerun = true;
        assert_eq!(verify_timed(key, &raised), Err(SigningError::Mismatch));
        let mut lowered = fork(&fields("fork_rerun"));
        lowered.signature = signature("fork_rerun");
        lowered.rerun = false;
        lowered.task.clear();
        assert_eq!(verify_timed(key, &lowered), Err(SigningError::Mismatch));
        let mut bare = fork(&fields("fork_rerun_no_note_no_task"));
        bare.signature = signature("fork_rerun_no_note_no_task");
        assert_eq!(verify_timed(key, &bare), Ok(()));
        bare.rerun = false;
        assert_eq!(verify_timed(key, &bare), Err(SigningError::Mismatch));

        let mut start = launch(&fields("launch"));
        start.signature = signature("launch");
        assert_eq!(verify_timed(key, &start), Ok(()));
        start.task.push_str(" && rm -rf .");
        assert_eq!(verify_timed(key, &start), Err(SigningError::Mismatch));
        // A signature for one kind is none for another over the same run.
        note.text.pop();
        note.signature = signature("fork");
        assert_eq!(verify_timed(key, &note), Err(SigningError::Mismatch));
    }
}
