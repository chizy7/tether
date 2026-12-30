//! The bytes a phone signs, and the check of its signature.
//!
//! An `Answer`, a `Halt`, a `Resume` and the four steering requests
//! (`Steer`, `AmendBudget`, `Fork`, `Launch`) each carry a signature made by
//! the device's signing key. What is signed is not the protobuf encoding, which
//! two encoders may write differently, but `SignedBytes(kind, fields)` as
//! `docs/REMOTE.md` gives it. `proto/remote-vectors.json` holds the same
//! bytes worked out by a second implementation, and this module's tests and
//! the app's tests both run against that file.
//!
//! Verifying a signature is half of accepting a message. Whether its nonce
//! is the one issued, and whether its time is near enough, is the session's
//! business and not decided here.

use ed25519_dalek::Verifier as _;
use sha2::{Digest, Sha256};

use crate::remote::{AmendBudget, Answer, Fork, Halt, Launch, Resume, SigningAlg, Steer};

/// What every signed message starts with, before its kind.
pub const PREFIX: &str = "tether-remote-v1/";

/// Builds `SignedBytes`: the prefix, the kind, one zero byte, then fields.
struct Writer(Vec<u8>);

impl Writer {
    fn new(kind: &str) -> Self {
        let mut bytes = Vec::with_capacity(128);
        bytes.extend_from_slice(PREFIX.as_bytes());
        bytes.extend_from_slice(kind.as_bytes());
        bytes.push(0);
        Self(bytes)
    }

    /// A byte field: a 4-byte big-endian length, then the bytes. A field
    /// longer than the length can say cannot come out of a protobuf message,
    /// which is capped far below that; the length saturates and no signature
    /// over the result verifies against the real one.
    fn bytes(mut self, value: &[u8]) -> Self {
        let length = u32::try_from(value.len()).unwrap_or(u32::MAX);
        self.0.extend_from_slice(&length.to_be_bytes());
        self.0.extend_from_slice(value);
        self
    }

    fn string(self, value: &str) -> Self {
        self.bytes(value.as_bytes())
    }

    fn bool(mut self, value: bool) -> Self {
        self.0.push(u8::from(value));
        self
    }

    fn u64(mut self, value: u64) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    fn i64(mut self, value: i64) -> Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }
}

/// `SignedBytes("answer", ...)`: `run_id`, `subject_seq`, `allow`, `note`,
/// `device_id`, `nonce`.
pub fn answer_bytes(answer: &Answer) -> Vec<u8> {
    Writer::new("answer")
        .string(&answer.run_id)
        .u64(answer.subject_seq)
        .bool(answer.allow)
        .string(&answer.note)
        .string(&answer.device_id)
        .bytes(&answer.nonce)
        .0
}

/// `SignedBytes("halt", ...)`: `run_id`, `reason`, `device_id`,
/// `issued_at_unix`, `nonce`.
pub fn halt_bytes(halt: &Halt) -> Vec<u8> {
    Writer::new("halt")
        .string(&halt.run_id)
        .string(&halt.reason)
        .string(&halt.device_id)
        .i64(halt.issued_at_unix)
        .bytes(&halt.nonce)
        .0
}

/// `SignedBytes("resume", ...)`: `run_id`, `device_id`, `issued_at_unix`,
/// `nonce`, then one byte `1` and the inner `Answer.signature` as a byte
/// field when `answer` is set, else one byte `0`.
///
/// The inner answer is bound by its signature and not by its fields, so a
/// `Resume` with an answer is only as good as that answer's own signature:
/// check both, as [`verify_resume`] does.
pub fn resume_bytes(resume: &Resume) -> Vec<u8> {
    let writer = Writer::new("resume")
        .string(&resume.run_id)
        .string(&resume.device_id)
        .i64(resume.issued_at_unix)
        .bytes(&resume.nonce);
    match &resume.answer {
        Some(answer) => writer.bool(true).bytes(&answer.signature).0,
        None => writer.bool(false).0,
    }
}

/// `SignedBytes("steer", ...)`: `run_id`, `text`, `device_id`,
/// `issued_at_unix`, `nonce`.
pub fn steer_bytes(steer: &Steer) -> Vec<u8> {
    Writer::new("steer")
        .string(&steer.run_id)
        .string(&steer.text)
        .string(&steer.device_id)
        .i64(steer.issued_at_unix)
        .bytes(&steer.nonce)
        .0
}

/// `SignedBytes("amend", ...)`: `run_id`, `field`, `to`, `note`,
/// `device_id`, `issued_at_unix`, `nonce`.
pub fn amend_bytes(amend: &AmendBudget) -> Vec<u8> {
    Writer::new("amend")
        .string(&amend.run_id)
        .string(&amend.field)
        .i64(amend.to)
        .string(&amend.note)
        .string(&amend.device_id)
        .i64(amend.issued_at_unix)
        .bytes(&amend.nonce)
        .0
}

/// `SignedBytes("fork", ...)`: `run_id`, `step` as a 64-bit integer, `note`,
/// `device_id`, `issued_at_unix`, `nonce`.
pub fn fork_bytes(fork: &Fork) -> Vec<u8> {
    Writer::new("fork")
        .string(&fork.run_id)
        .u64(u64::from(fork.step))
        .string(&fork.note)
        .string(&fork.device_id)
        .i64(fork.issued_at_unix)
        .bytes(&fork.nonce)
        .0
}

/// `SignedBytes("fork_rerun", ...)`: `run_id`, `step` as a 64-bit integer,
/// `note`, `task`, `device_id`, `issued_at_unix`, `nonce`. What a `Fork`
/// with `rerun` is signed as: a kind of its own, so that the signature of a
/// plain fork is never one for starting a program, and with the task in
/// it, as a launch has.
pub fn fork_rerun_bytes(fork: &Fork) -> Vec<u8> {
    Writer::new("fork_rerun")
        .string(&fork.run_id)
        .u64(u64::from(fork.step))
        .string(&fork.note)
        .string(&fork.task)
        .string(&fork.device_id)
        .i64(fork.issued_at_unix)
        .bytes(&fork.nonce)
        .0
}

/// What a `Fork` is signed over: by its `rerun`, one kind or the other.
pub fn fork_signed_bytes(fork: &Fork) -> Vec<u8> {
    if fork.rerun {
        fork_rerun_bytes(fork)
    } else {
        fork_bytes(fork)
    }
}

/// `SignedBytes("launch", ...)`: `project_id`, `name`, `task`, `device_id`,
/// `issued_at_unix`, `nonce`.
pub fn launch_bytes(launch: &Launch) -> Vec<u8> {
    Writer::new("launch")
        .string(&launch.project_id)
        .string(&launch.name)
        .string(&launch.task)
        .string(&launch.device_id)
        .i64(launch.issued_at_unix)
        .bytes(&launch.nonce)
        .0
}

/// A request signed as `Halt` is: by the device it names, with the time it
/// was made and a nonce of its own. The session checks all three the same
/// way for each of them.
pub trait Timed {
    /// What the link's log calls it.
    const WHAT: &'static str;
    fn device_id(&self) -> &str;
    fn issued_at_unix(&self) -> i64;
    fn nonce(&self) -> &[u8];
    fn signature(&self) -> &[u8];
    fn signed_bytes(&self) -> Vec<u8>;
}

macro_rules! timed {
    ($message:ty, $what:literal, $bytes:path) => {
        impl Timed for $message {
            const WHAT: &'static str = $what;
            fn device_id(&self) -> &str {
                &self.device_id
            }
            fn issued_at_unix(&self) -> i64 {
                self.issued_at_unix
            }
            fn nonce(&self) -> &[u8] {
                &self.nonce
            }
            fn signature(&self) -> &[u8] {
                &self.signature
            }
            fn signed_bytes(&self) -> Vec<u8> {
                $bytes(self)
            }
        }
    };
}

timed!(Steer, "steer", steer_bytes);
timed!(AmendBudget, "amend", amend_bytes);
timed!(Fork, "fork", fork_signed_bytes);
timed!(Launch, "launch", launch_bytes);

/// Checks the signature on a `Steer`, an `AmendBudget`, a `Fork` or a
/// `Launch`.
pub fn verify_timed<T: Timed>(key: DeviceKey<'_>, message: &T) -> Result<(), SigningError> {
    key.verify(&message.signed_bytes(), message.signature())
}

/// The SHA-256 of `signed_bytes`: what the device's key signs.
pub fn digest(signed_bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(signed_bytes).into()
}

/// Why a signature was not accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SigningError {
    #[error("no signing algorithm: the device was paired without one, or with one this build does not know")]
    UnknownAlgorithm,
    #[error("the device's public key is not a valid {0} key")]
    BadPublicKey(&'static str),
    #[error("the signature is not a well-formed {0} signature")]
    Malformed(&'static str),
    #[error("the signature does not match")]
    Mismatch,
    #[error("the answer inside the resume is for another run or from another device")]
    AnswerNotBound,
}

/// A paired device's signing key, as `PairRequest` gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceKey<'a> {
    pub alg: SigningAlg,
    /// SEC1 uncompressed (65 bytes) for P-256; 32 bytes for Ed25519.
    pub public_key: &'a [u8],
}

impl DeviceKey<'_> {
    /// Checks `signature` over `signed_bytes`.
    ///
    /// For `ECDSA_P256_SHA256` the signature is DER and is ECDSA with
    /// SHA-256 over the bytes. A signature with a high `s` is accepted: the
    /// Secure Enclave does not normalise, and replay is stopped by the nonce
    /// and not by the signature being unique. For `ED25519` it is the 64
    /// bytes of a signature over the SHA-256 of the bytes.
    pub fn verify(&self, signed_bytes: &[u8], signature: &[u8]) -> Result<(), SigningError> {
        match self.alg {
            SigningAlg::EcdsaP256Sha256 => {
                let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(self.public_key)
                    .map_err(|_| SigningError::BadPublicKey("P-256"))?;
                let signature = p256::ecdsa::Signature::from_der(signature)
                    .map_err(|_| SigningError::Malformed("DER ECDSA"))?;
                key.verify(signed_bytes, &signature)
                    .map_err(|_| SigningError::Mismatch)
            }
            SigningAlg::Ed25519 => {
                let key: &[u8; 32] = self
                    .public_key
                    .try_into()
                    .map_err(|_| SigningError::BadPublicKey("Ed25519"))?;
                let key = ed25519_dalek::VerifyingKey::from_bytes(key)
                    .map_err(|_| SigningError::BadPublicKey("Ed25519"))?;
                let signature = ed25519_dalek::Signature::from_slice(signature)
                    .map_err(|_| SigningError::Malformed("Ed25519"))?;
                key.verify(&digest(signed_bytes), &signature)
                    .map_err(|_| SigningError::Mismatch)
            }
            SigningAlg::Unknown => Err(SigningError::UnknownAlgorithm),
        }
    }
}

/// Checks the signature on an `Answer`.
pub fn verify_answer(key: DeviceKey<'_>, answer: &Answer) -> Result<(), SigningError> {
    key.verify(&answer_bytes(answer), &answer.signature)
}

/// Checks the signature on a `Halt`.
pub fn verify_halt(key: DeviceKey<'_>, halt: &Halt) -> Result<(), SigningError> {
    key.verify(&halt_bytes(halt), &halt.signature)
}

/// Checks the signature on a `Resume` and, if it carries an answer, that
/// answer's own signature, and that the answer is for the same run and from
/// the same device. The resume's bytes hold only the answer's signature, so
/// without the last two checks an answer signed for one run could be sent
/// inside a resume of another.
pub fn verify_resume(key: DeviceKey<'_>, resume: &Resume) -> Result<(), SigningError> {
    key.verify(&resume_bytes(resume), &resume.signature)?;
    if let Some(answer) = &resume.answer {
        if answer.run_id != resume.run_id || answer.device_id != resume.device_id {
            return Err(SigningError::AnswerNotBound);
        }
        verify_answer(key, answer)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bytes_are_the_prefix_the_kind_a_zero_and_the_fields() {
        let bytes = answer_bytes(&Answer {
            run_id: "r".into(),
            subject_seq: 2,
            allow: true,
            note: String::new(),
            device_id: "d".into(),
            nonce: vec![0xaa, 0xbb],
            signature: vec![],
        });
        let mut expected = b"tether-remote-v1/answer\0".to_vec();
        expected.extend_from_slice(&[0, 0, 0, 1, b'r']);
        expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 2]);
        expected.push(1);
        expected.extend_from_slice(&[0, 0, 0, 0]);
        expected.extend_from_slice(&[0, 0, 0, 1, b'd']);
        expected.extend_from_slice(&[0, 0, 0, 2, 0xaa, 0xbb]);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn a_negative_time_is_twos_complement() {
        let bytes = halt_bytes(&Halt {
            issued_at_unix: -1,
            ..Halt::default()
        });
        // prefix, three empty strings, then the time.
        let at = "tether-remote-v1/halt\0".len() + 12;
        assert_eq!(bytes[at..at + 8], [0xff; 8]);
    }

    #[test]
    fn the_signature_is_not_part_of_what_is_signed() {
        let mut answer = Answer {
            run_id: "r".into(),
            ..Answer::default()
        };
        let before = answer_bytes(&answer);
        answer.signature = vec![1, 2, 3];
        assert_eq!(answer_bytes(&answer), before);
    }

    #[test]
    fn an_unknown_algorithm_verifies_nothing() {
        let key = DeviceKey {
            alg: SigningAlg::Unknown,
            public_key: &[],
        };
        assert_eq!(key.verify(b"x", b"y"), Err(SigningError::UnknownAlgorithm));
    }

    #[test]
    fn a_key_or_signature_of_the_wrong_shape_is_refused_and_does_not_panic() {
        for alg in [SigningAlg::EcdsaP256Sha256, SigningAlg::Ed25519] {
            let short = DeviceKey {
                alg,
                public_key: &[4, 1, 2],
            };
            assert!(matches!(
                short.verify(b"x", &[0; 64]),
                Err(SigningError::BadPublicKey(_))
            ));
        }
    }
}
