//! A paired device's session with the link: the Noise handshake, the
//! encrypted transport, and whether a signed message is to be believed.
//!
//! The relay carries `remote.Packet`s and reads none of them. A session
//! starts with the three messages of `Noise_XX_25519_ChaChaPoly_SHA256`,
//! the phone first, each in `Packet.handshake`. After that every
//! `remote.Frame` goes as Noise transport messages in `Packet.transport`.
//! A Noise message holds at most 65535 bytes and a Frame can be larger, so
//! a Frame's bytes are cut into pieces, each sealed as one message, and
//! joined again on the other side.
//!
//! Noise counts messages, so a Packet that is lost breaks the session. The
//! relay drops what it cannot deliver; a session therefore lasts while both
//! sides stay connected, and a phone that reconnects starts a new one.
//!
//! The clock is an argument everywhere here, so the time rules can be
//! tested without waiting.

use std::collections::HashMap;

use anyhow::{bail, Context};
use prost::Message as _;
use sha2::{Digest, Sha256};

use crate::remote::{Answer, Frame, Halt, Packet, Resume};
use crate::signing::{self, SigningError};
use crate::store::{random, Device};

/// The Noise protocol a phone and the link speak.
pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_SHA256";

/// The Noise prologue: both sides must be speaking this protocol.
pub const PROLOGUE: &[u8] = b"tether-remote-v1/noise";

/// What the pairing code is derived under.
const CODE_LABEL: &[u8] = b"tether-remote-v1/code";

/// The most a Noise message holds, and the tag each one ends with.
const NOISE_MAX: usize = 65535;
const TAG: usize = 16;

/// The most plaintext in one transport message.
pub const CHUNK: usize = NOISE_MAX - TAG;

/// The largest Frame the link reads. Nothing a phone sends is near it; it
/// keeps a paired device from making the link hold arbitrary amounts.
pub const MAX_FRAME: usize = 1024 * 1024;

/// The largest `Packet` as protobuf, which is the most a relay passes on
/// in `Envelope.ciphertext`: a Frame of `MAX_FRAME` bytes cut into 16 full
/// pieces and one of 272 bytes, each with its tag, its field number and its
/// length. `docs/REMOTE.md`, "Sizes".
pub const MAX_PACKET: usize = 1_048_915;

/// A `Halt` or `Resume` further than this from the link's clock is refused.
pub const MAX_SKEW_SECS: i64 = 5 * 60;

/// How long a `Halt` or `Resume` nonce is remembered. Twice the skew, so a
/// message is refused as a replay for as long as its time could pass.
pub const REPLAY_SECS: i64 = 10 * 60;

/// The length of every nonce.
pub const NONCE_BYTES: usize = 16;

/// An X25519 key pair for Noise.
pub struct StaticKey {
    pub private: Vec<u8>,
    pub public: Vec<u8>,
}

fn builder() -> anyhow::Result<snow::Builder<'static>> {
    let params = NOISE_PARAMS
        .parse()
        .map_err(|e| anyhow::anyhow!("{NOISE_PARAMS}: {e}"))?;
    Ok(snow::Builder::new(params))
}

pub fn generate_static_key() -> anyhow::Result<StaticKey> {
    let pair = builder()?
        .generate_keypair()
        .map_err(|e| anyhow::anyhow!("cannot make a key: {e}"))?;
    Ok(StaticKey {
        private: pair.private.to_vec(),
        public: pair.public.to_vec(),
    })
}

/// The six digits both sides show after a pairing handshake: the first four
/// bytes of SHA-256 over the label and the handshake hash, as a big-endian
/// number, modulo a million.
pub fn pairing_code(handshake_hash: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(CODE_LABEL);
    hasher.update(handshake_hash);
    let digest = hasher.finalize();
    let number = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    format!("{:06}", number % 1_000_000)
}

/// The link's side of a handshake: the responder.
pub struct Handshake {
    state: snow::HandshakeState,
}

impl Handshake {
    /// A handshake answered with the link's static key.
    pub fn responder(static_private_key: &[u8]) -> anyhow::Result<Self> {
        let state = builder()?
            .local_private_key(static_private_key)
            .and_then(|builder| builder.prologue(PROLOGUE))
            .and_then(|builder| builder.build_responder())
            .map_err(|e| anyhow::anyhow!("cannot start a handshake: {e}"))?;
        Ok(Self { state })
    }

    /// A responder whose ephemeral key is given instead of made. Only for
    /// reproducing `proto/remote-session-vectors.json`: a handshake that
    /// reuses an ephemeral key protects nothing.
    #[doc(hidden)]
    pub fn responder_with_fixed_ephemeral(
        static_private_key: &[u8],
        ephemeral_private_key: &[u8],
    ) -> anyhow::Result<Self> {
        let state = builder()?
            .fixed_ephemeral_key_for_testing_only(ephemeral_private_key)
            .local_private_key(static_private_key)
            .and_then(|builder| builder.prologue(PROLOGUE))
            .and_then(|builder| builder.build_responder())
            .map_err(|e| anyhow::anyhow!("cannot start a handshake: {e}"))?;
        Ok(Self { state })
    }

    /// Reads the peer's next handshake message and returns its payload.
    pub fn read(&mut self, message: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut payload = vec![0u8; NOISE_MAX];
        let length = self
            .state
            .read_message(message, &mut payload)
            .map_err(|e| anyhow::anyhow!("bad handshake message: {e}"))?;
        payload.truncate(length);
        Ok(payload)
    }

    /// Writes this side's next handshake message, carrying `payload`.
    pub fn write(&mut self, payload: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut message = vec![0u8; NOISE_MAX];
        let length = self
            .state
            .write_message(payload, &mut message)
            .map_err(|e| anyhow::anyhow!("cannot write a handshake message: {e}"))?;
        message.truncate(length);
        Ok(message)
    }

    pub fn is_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    /// The peer's static public key, once message 3 has been read.
    pub fn remote_static(&self) -> Option<Vec<u8>> {
        self.state.get_remote_static().map(<[u8]>::to_vec)
    }

    /// The transport, and the handshake hash the pairing code comes from.
    pub fn finish(self) -> anyhow::Result<(Transport, Vec<u8>)> {
        let hash = self.state.get_handshake_hash().to_vec();
        let state = self
            .state
            .into_transport_mode()
            .map_err(|e| anyhow::anyhow!("the handshake is not finished: {e}"))?;
        Ok((Transport { state }, hash))
    }
}

/// An established session's two ciphers.
pub struct Transport {
    state: snow::TransportState,
}

impl Transport {
    /// Seals `frame` as a Packet for the peer.
    pub fn seal(&mut self, frame: &Frame) -> anyhow::Result<Packet> {
        let plain = frame.encode_to_vec();
        let mut transport = Vec::with_capacity(plain.len() / CHUNK + 1);
        // An empty Frame still goes as one message, so there is something
        // to authenticate.
        let mut pieces: Vec<&[u8]> = plain.chunks(CHUNK).collect();
        if pieces.is_empty() {
            pieces.push(&[]);
        }
        for piece in pieces {
            let mut message = vec![0u8; piece.len() + TAG];
            let length = self
                .state
                .write_message(piece, &mut message)
                .map_err(|e| anyhow::anyhow!("cannot seal a frame: {e}"))?;
            message.truncate(length);
            transport.push(message);
        }
        Ok(Packet {
            handshake: Vec::new(),
            transport,
        })
    }

    /// Opens a Packet from the peer. An error means the session is broken:
    /// a message was lost, repeated or not from the peer.
    pub fn open(&mut self, packet: &Packet) -> anyhow::Result<Frame> {
        if packet.transport.is_empty() {
            bail!("a packet with no transport messages in a live session");
        }
        let total: usize = packet.transport.iter().map(Vec::len).sum();
        if total > MAX_FRAME + packet.transport.len() * TAG {
            bail!("a frame of {total} bytes, over the {MAX_FRAME} byte cap");
        }
        let mut plain = Vec::with_capacity(total);
        let mut piece = vec![0u8; NOISE_MAX];
        for message in &packet.transport {
            let length = self
                .state
                .read_message(message, &mut piece)
                .map_err(|e| anyhow::anyhow!("cannot open a frame: {e}"))?;
            plain.extend_from_slice(&piece[..length]);
        }
        Frame::decode(plain.as_slice()).context("what was sealed is not a Frame")
    }
}

/// Why a signed message was refused. All of them reach the phone as
/// `UNAUTHORIZED`; the difference is for the link's log.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the message names device {named}, and this session is {session}")]
    WrongDevice { named: String, session: String },
    #[error("the nonce is not the one last issued to this device for that ask")]
    StaleNonce,
    #[error("the nonce is not {NONCE_BYTES} bytes")]
    BadNonce,
    #[error("issued {0} s from the link's clock, over the {MAX_SKEW_SECS} s allowed")]
    WrongTime(i64),
    #[error("this message was already received")]
    Replayed,
    #[error(transparent)]
    Signature(#[from] SigningError),
}

type AskKey = (String, String, u64);

/// The nonces the link has issued and seen. In memory only: a restart
/// forgets them, and the phone gets fresh ones with its next `ListAsks`.
#[derive(Default)]
pub struct Nonces {
    /// The newest nonce issued for (device, run, subject seq).
    asks: HashMap<AskKey, [u8; NONCE_BYTES]>,
    /// (device, nonce) of each `Halt` and `Resume` accepted, with when.
    seen: HashMap<(String, Vec<u8>), i64>,
}

impl Nonces {
    /// A fresh nonce for one delivery of an ask to one device. It replaces
    /// any issued before: the newest is the one that verifies.
    pub fn issue(
        &mut self,
        device_id: &str,
        run_id: &str,
        subject_seq: u64,
    ) -> anyhow::Result<[u8; NONCE_BYTES]> {
        let nonce = random::<NONCE_BYTES>()?;
        let key = (device_id.to_owned(), run_id.to_owned(), subject_seq);
        self.asks.insert(key, nonce);
        Ok(nonce)
    }

    fn is_current(&self, device_id: &str, run_id: &str, subject_seq: u64, nonce: &[u8]) -> bool {
        let key = (device_id.to_owned(), run_id.to_owned(), subject_seq);
        self.asks.get(&key).is_some_and(|issued| issued == nonce)
    }

    /// Spends the nonce a device answered with, so the same answer sent
    /// again is refused. Another device's nonce for the same ask stays: its
    /// answer is then told the ask is already answered, which is truer than
    /// telling it that it is not authorized.
    pub fn consume(&mut self, device_id: &str, run_id: &str, subject_seq: u64) {
        let key = (device_id.to_owned(), run_id.to_owned(), subject_seq);
        self.asks.remove(&key);
    }

    /// Forgets what was issued to a device, at the end of its session.
    pub fn forget_device(&mut self, device_id: &str) {
        self.asks.retain(|(device, _, _), _| device != device_id);
    }

    /// Checks the time and the nonce of a `Halt` or `Resume`, without
    /// recording it: that is [`Nonces::remember`], after its signature.
    fn check_fresh(
        &mut self,
        device_id: &str,
        nonce: &[u8],
        issued_at_unix: i64,
        now_unix: i64,
    ) -> Result<(), Refusal> {
        if nonce.len() != NONCE_BYTES {
            return Err(Refusal::BadNonce);
        }
        let skew = issued_at_unix.saturating_sub(now_unix);
        if skew.saturating_abs() > MAX_SKEW_SECS {
            return Err(Refusal::WrongTime(skew));
        }
        self.seen
            .retain(|_, seen_at| now_unix.saturating_sub(*seen_at) <= REPLAY_SECS);
        if self
            .seen
            .contains_key(&(device_id.to_owned(), nonce.to_vec()))
        {
            return Err(Refusal::Replayed);
        }
        Ok(())
    }

    fn remember(&mut self, device_id: &str, nonce: &[u8], now_unix: i64) {
        self.seen
            .insert((device_id.to_owned(), nonce.to_vec()), now_unix);
    }
}

fn same_device(device: &Device, named: &str) -> Result<(), Refusal> {
    if device.device_id == named {
        return Ok(());
    }
    Err(Refusal::WrongDevice {
        named: named.to_owned(),
        session: device.device_id.clone(),
    })
}

/// Whether `answer` is to be acted on: it names this session's device,
/// carries the nonce last issued to it for that ask, and is signed by its
/// key. The nonce is not spent here; spend it with [`Nonces::consume`] once
/// the daemon has taken the answer, so a failure there can be tried again.
pub fn check_answer(nonces: &Nonces, device: &Device, answer: &Answer) -> Result<(), Refusal> {
    same_device(device, &answer.device_id)?;
    if !nonces.is_current(
        &device.device_id,
        &answer.run_id,
        answer.subject_seq,
        &answer.nonce,
    ) {
        return Err(Refusal::StaleNonce);
    }
    signing::verify_answer(device.key(), answer)?;
    Ok(())
}

/// Whether `halt` is to be acted on. Accepting it records its nonce, so the
/// same message is refused from then on.
pub fn check_halt(
    nonces: &mut Nonces,
    device: &Device,
    halt: &Halt,
    now_unix: i64,
) -> Result<(), Refusal> {
    same_device(device, &halt.device_id)?;
    nonces.check_fresh(
        &device.device_id,
        &halt.nonce,
        halt.issued_at_unix,
        now_unix,
    )?;
    signing::verify_halt(device.key(), halt)?;
    nonces.remember(&device.device_id, &halt.nonce, now_unix);
    Ok(())
}

/// Whether a `Steer`, an `AmendBudget`, a `Fork` or a `Launch` is to be
/// acted on, by the rules for a `Halt`. Accepting it records its nonce, so
/// the same message is refused from then on.
pub fn check_timed<T: signing::Timed>(
    nonces: &mut Nonces,
    device: &Device,
    message: &T,
    now_unix: i64,
) -> Result<(), Refusal> {
    same_device(device, message.device_id())?;
    nonces.check_fresh(
        &device.device_id,
        message.nonce(),
        message.issued_at_unix(),
        now_unix,
    )?;
    signing::verify_timed(device.key(), message)?;
    nonces.remember(&device.device_id, message.nonce(), now_unix);
    Ok(())
}

/// Whether `resume` is to be acted on, and its inner answer with it.
pub fn check_resume(
    nonces: &mut Nonces,
    device: &Device,
    resume: &Resume,
    now_unix: i64,
) -> Result<(), Refusal> {
    same_device(device, &resume.device_id)?;
    nonces.check_fresh(
        &device.device_id,
        &resume.nonce,
        resume.issued_at_unix,
        now_unix,
    )?;
    if let Some(answer) = &resume.answer {
        // The nonce and the device of the answer; `verify_resume` then
        // checks both signatures and that the answer is for this run.
        same_device(device, &answer.device_id)?;
        if !nonces.is_current(
            &device.device_id,
            &answer.run_id,
            answer.subject_seq,
            &answer.nonce,
        ) {
            return Err(Refusal::StaleNonce);
        }
    }
    signing::verify_resume(device.key(), resume)?;
    nonces.remember(&device.device_id, &resume.nonce, now_unix);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{frame, request, GetBlob, Request};

    /// A phone's side of the handshake, straight from the Noise library.
    fn initiator(private: &[u8]) -> snow::HandshakeState {
        snow::Builder::new(NOISE_PARAMS.parse().expect("params"))
            .local_private_key(private)
            .expect("key")
            .prologue(PROLOGUE)
            .expect("prologue")
            .build_initiator()
            .expect("initiator")
    }

    /// Runs a handshake and returns both transports, both hashes and the
    /// payload the link read from message 3.
    fn shake(payload: &[u8]) -> (snow::TransportState, Transport, Vec<u8>, Vec<u8>, Vec<u8>) {
        let link = generate_static_key().expect("key");
        let phone = generate_static_key().expect("key");
        let mut theirs = initiator(&phone.private);
        let mut ours = Handshake::responder(&link.private).expect("responder");
        let mut buffer = vec![0u8; NOISE_MAX];

        let n = theirs.write_message(&[], &mut buffer).expect("1");
        ours.read(&buffer[..n]).expect("read 1");
        let second = ours.write(&[]).expect("2");
        let mut scratch = vec![0u8; NOISE_MAX];
        theirs.read_message(&second, &mut scratch).expect("read 2");
        let n = theirs.write_message(payload, &mut buffer).expect("3");
        let read = ours.read(&buffer[..n]).expect("read 3");

        assert!(ours.is_finished());
        assert_eq!(ours.remote_static().expect("static"), phone.public);
        assert_eq!(theirs.get_remote_static().expect("static"), link.public);
        let their_hash = theirs.get_handshake_hash().to_vec();
        let (transport, our_hash) = ours.finish().expect("finish");
        let theirs = theirs.into_transport_mode().expect("transport");
        (theirs, transport, their_hash, our_hash, read)
    }

    fn blob_request(hash: String) -> Frame {
        Frame {
            id: 7,
            body: Some(frame::Body::Request(Request {
                kind: Some(request::Kind::GetBlob(GetBlob {
                    hash,
                    offset: 0,
                    limit: 0,
                })),
            })),
        }
    }

    #[test]
    fn both_sides_of_a_handshake_get_the_same_code_and_the_payload_arrives() {
        let (_, _, their_hash, our_hash, read) = shake(b"a pair request");
        assert_eq!(read, b"a pair request");
        assert_eq!(their_hash, our_hash);
        let code = pairing_code(&our_hash);
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(code, pairing_code(&their_hash));
    }

    #[test]
    fn the_code_is_six_digits_even_when_the_number_is_small() {
        // Worked out apart from this code (Python's hashlib), so a change to
        // the derivation shows here: the app derives the same digits.
        assert_eq!(pairing_code(&[0u8; 32]), "245083");
        let mut small = [0u8; 32];
        small[0] = 5;
        small[1] = 0;
        assert_eq!(pairing_code(&small), "090176");
    }

    #[test]
    fn two_handshakes_do_not_share_a_code_by_construction() {
        let (_, _, _, first, _) = shake(&[]);
        let (_, _, _, second, _) = shake(&[]);
        assert_ne!(first, second);
    }

    #[test]
    fn a_frame_goes_both_ways() {
        let (mut phone, mut link, ..) = shake(&[]);
        let frame = blob_request("blake3:abc".into());
        let packet = link.seal(&frame).expect("seal");
        assert_eq!(packet.transport.len(), 1);
        assert!(packet.handshake.is_empty());
        let mut plain = vec![0u8; NOISE_MAX];
        let n = phone
            .read_message(&packet.transport[0], &mut plain)
            .expect("phone opens");
        assert_eq!(Frame::decode(&plain[..n]).expect("frame"), frame);

        let mut message = vec![0u8; NOISE_MAX];
        let n = phone
            .write_message(&frame.encode_to_vec(), &mut message)
            .expect("phone seals");
        let packet = Packet {
            handshake: vec![],
            transport: vec![message[..n].to_vec()],
        };
        assert_eq!(link.open(&packet).expect("open"), frame);
    }

    #[test]
    fn a_frame_larger_than_a_noise_message_is_cut_and_joined() {
        let (mut phone, mut link, ..) = shake(&[]);
        let frame = blob_request("x".repeat(200_000));
        let packet = link.seal(&frame).expect("seal");
        assert_eq!(
            packet.transport.len(),
            4,
            "200 KB in pieces of at most 65519"
        );
        assert!(packet.transport.iter().all(|m| m.len() <= NOISE_MAX));

        let mut joined = Vec::new();
        let mut plain = vec![0u8; NOISE_MAX];
        for message in &packet.transport {
            let n = phone.read_message(message, &mut plain).expect("piece");
            joined.extend_from_slice(&plain[..n]);
        }
        assert_eq!(Frame::decode(joined.as_slice()).expect("frame"), frame);
    }

    #[test]
    fn a_repeated_or_altered_packet_breaks_the_session() {
        let (mut phone, mut link, ..) = shake(&[]);
        let seal = |phone: &mut snow::TransportState| {
            let mut message = vec![0u8; NOISE_MAX];
            let frame = blob_request("blake3:abc".into());
            let n = phone
                .write_message(&frame.encode_to_vec(), &mut message)
                .expect("seal");
            Packet {
                handshake: vec![],
                transport: vec![message[..n].to_vec()],
            }
        };
        let packet = seal(&mut phone);
        link.open(&packet).expect("the first time");
        assert!(link.open(&packet).is_err(), "the relay cannot replay it");

        let mut bent = seal(&mut phone);
        bent.transport[0][3] ^= 1;
        assert!(link.open(&bent).is_err());
        assert!(link.open(&Packet::default()).is_err());
    }

    #[test]
    fn the_largest_frame_makes_the_largest_packet() {
        use crate::remote::{frame, response, Blob, Response};
        // A Frame that is exactly `MAX_FRAME` bytes as protobuf.
        let of = |bytes: usize| Frame {
            id: 7,
            body: Some(frame::Body::Response(Response {
                kind: Some(response::Kind::Blob(Blob {
                    data: vec![0xab; bytes],
                    ..Blob::default()
                })),
            })),
        };
        let around = of(MAX_FRAME).encoded_len() - MAX_FRAME;
        let largest = of(MAX_FRAME - around);
        assert_eq!(largest.encoded_len(), MAX_FRAME);

        let (mut phone, mut link, ..) = shake(&[]);
        let packet = link.seal(&largest).expect("seal");
        assert_eq!(packet.transport.len(), 17);
        assert_eq!(packet.transport[0].len(), NOISE_MAX);
        assert_eq!(packet.transport[16].len(), 272 + TAG);
        assert_eq!(packet.encoded_len(), MAX_PACKET);

        // The other side reads it, and one byte more is one byte over.
        let mut buffer = vec![0u8; NOISE_MAX];
        for message in &packet.transport {
            phone.read_message(message, &mut buffer).expect("opens");
        }
        let over = link.seal(&of(MAX_FRAME - around + 1)).expect("seal");
        assert_eq!(over.encoded_len(), MAX_PACKET + 1);
    }

    #[test]
    fn a_frame_over_the_cap_is_refused_before_it_is_opened() {
        let (_, mut link, ..) = shake(&[]);
        let packet = Packet {
            handshake: vec![],
            transport: vec![vec![0u8; NOISE_MAX]; 20],
        };
        let refused = link.open(&packet).expect_err("too large");
        assert!(refused.to_string().contains("cap"), "{refused}");
    }

    // ---------- signed messages ----------

    use ed25519_dalek::Signer as _;

    fn phone_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
    }

    fn device() -> Device {
        Device {
            device_id: "phone-1".into(),
            name: "A phone".into(),
            platform: "ios".into(),
            static_public_key: vec![0; 32],
            signing_alg: "ed25519".into(),
            signing_public_key: phone_key().verifying_key().to_bytes().to_vec(),
            push_public_key: vec![0; 32],
            paired_at: String::new(),
        }
    }

    fn sign(signed_bytes: &[u8]) -> Vec<u8> {
        phone_key()
            .sign(&signing::digest(signed_bytes))
            .to_bytes()
            .to_vec()
    }

    fn answer(nonce: &[u8]) -> Answer {
        let mut answer = Answer {
            run_id: "run_1".into(),
            subject_seq: 6,
            allow: true,
            note: String::new(),
            device_id: "phone-1".into(),
            nonce: nonce.to_vec(),
            signature: vec![],
        };
        answer.signature = sign(&signing::answer_bytes(&answer));
        answer
    }

    fn halt(issued_at_unix: i64, nonce: u8) -> Halt {
        let mut halt = Halt {
            run_id: "run_1".into(),
            reason: "stop".into(),
            device_id: "phone-1".into(),
            issued_at_unix,
            nonce: vec![nonce; NONCE_BYTES],
            signature: vec![],
        };
        halt.signature = sign(&signing::halt_bytes(&halt));
        halt
    }

    const NOW: i64 = 1_796_600_000;

    fn steer(issued_at_unix: i64, nonce: u8) -> crate::remote::Steer {
        let mut steer = crate::remote::Steer {
            run_id: "run_1".into(),
            text: "leave main alone".into(),
            device_id: "phone-1".into(),
            issued_at_unix,
            nonce: vec![nonce; NONCE_BYTES],
            signature: vec![],
        };
        steer.signature = sign(&signing::steer_bytes(&steer));
        steer
    }

    #[test]
    fn a_steering_request_is_taken_once_in_its_time_and_from_its_device() {
        let mut nonces = Nonces::default();
        let device = device();
        assert_eq!(
            check_timed(&mut nonces, &device, &steer(NOW, 1), NOW),
            Ok(())
        );
        // The same message again, and a new one with the nonce of the old.
        assert_eq!(
            check_timed(&mut nonces, &device, &steer(NOW, 1), NOW + 1),
            Err(Refusal::Replayed)
        );
        assert_eq!(
            check_timed(&mut nonces, &device, &steer(NOW + 30, 1), NOW + 30),
            Err(Refusal::Replayed)
        );
        // A nonce spent on a note is spent for a halt too: one cache.
        assert_eq!(
            check_halt(&mut nonces, &device, &halt(NOW, 1), NOW),
            Err(Refusal::Replayed)
        );
        let late = MAX_SKEW_SECS + 1;
        assert_eq!(
            check_timed(&mut nonces, &device, &steer(NOW - late, 2), NOW),
            Err(Refusal::WrongTime(-late))
        );
        let mut short = steer(NOW, 3);
        short.nonce.pop();
        assert_eq!(
            check_timed(&mut nonces, &device, &short, NOW),
            Err(Refusal::BadNonce)
        );
        // Changed after it was signed: refused, and its nonce is not spent,
        // so the note as signed still goes through.
        let mut edited = steer(NOW, 4);
        edited.text = "push to main".into();
        assert!(matches!(
            check_timed(&mut nonces, &device, &edited, NOW),
            Err(Refusal::Signature(_))
        ));
        assert_eq!(
            check_timed(&mut nonces, &device, &steer(NOW, 4), NOW),
            Ok(())
        );
        let mut other = steer(NOW, 5);
        other.device_id = "phone-2".into();
        assert!(matches!(
            check_timed(&mut nonces, &device, &other, NOW),
            Err(Refusal::WrongDevice { .. })
        ));
    }

    #[test]
    fn an_answer_needs_the_newest_nonce_issued_to_its_device() {
        let mut nonces = Nonces::default();
        let device = device();
        // Nothing issued yet.
        assert_eq!(
            check_answer(&nonces, &device, &answer(&[1; 16])),
            Err(Refusal::StaleNonce)
        );

        let first = nonces.issue("phone-1", "run_1", 6).expect("issue");
        let second = nonces.issue("phone-1", "run_1", 6).expect("issue");
        assert_ne!(first, second);
        assert_eq!(
            check_answer(&nonces, &device, &answer(&first)),
            Err(Refusal::StaleNonce),
            "an older delivery's nonce"
        );
        assert_eq!(check_answer(&nonces, &device, &answer(&second)), Ok(()));

        // A nonce issued to another device, or for another ask, is not it.
        let other = nonces.issue("phone-2", "run_1", 6).expect("issue");
        assert_eq!(
            check_answer(&nonces, &device, &answer(&other)),
            Err(Refusal::StaleNonce)
        );

        // Answered: this device's nonce for that ask is spent, so the same
        // answer sent again is refused. The other device's is not.
        nonces.consume("phone-1", "run_1", 6);
        assert_eq!(
            check_answer(&nonces, &device, &answer(&second)),
            Err(Refusal::StaleNonce)
        );
        assert!(nonces.is_current("phone-2", "run_1", 6, &other));
        nonces.forget_device("phone-2");
        assert!(!nonces.is_current("phone-2", "run_1", 6, &other));
    }

    #[test]
    fn an_answer_with_the_right_nonce_and_a_wrong_signature_or_name_is_refused() {
        let mut nonces = Nonces::default();
        let device = device();
        let nonce = nonces.issue("phone-1", "run_1", 6).expect("issue");

        let mut flipped = answer(&nonce);
        flipped.allow = false;
        assert_eq!(
            check_answer(&nonces, &device, &flipped),
            Err(Refusal::Signature(SigningError::Mismatch))
        );

        let mut named = answer(&nonce);
        named.device_id = "phone-2".into();
        assert!(matches!(
            check_answer(&nonces, &device, &named),
            Err(Refusal::WrongDevice { .. })
        ));
        // The nonce was not spent by the refusals.
        assert_eq!(check_answer(&nonces, &device, &answer(&nonce)), Ok(()));
    }

    #[test]
    fn a_halt_is_taken_once_and_only_near_the_links_clock() {
        let mut nonces = Nonces::default();
        let device = device();
        let message = halt(NOW - 30, 1);
        assert_eq!(check_halt(&mut nonces, &device, &message, NOW), Ok(()));
        assert_eq!(
            check_halt(&mut nonces, &device, &message, NOW + 1),
            Err(Refusal::Replayed)
        );

        // Five minutes either way is the edge.
        assert_eq!(
            check_halt(&mut nonces, &device, &halt(NOW - 300, 2), NOW),
            Ok(())
        );
        assert_eq!(
            check_halt(&mut nonces, &device, &halt(NOW + 300, 3), NOW),
            Ok(())
        );
        assert_eq!(
            check_halt(&mut nonces, &device, &halt(NOW - 301, 4), NOW),
            Err(Refusal::WrongTime(-301))
        );
        assert_eq!(
            check_halt(&mut nonces, &device, &halt(NOW + 301, 5), NOW),
            Err(Refusal::WrongTime(301))
        );
    }

    #[test]
    fn a_replay_is_refused_for_as_long_as_its_time_could_pass() {
        let mut nonces = Nonces::default();
        let device = device();
        // Stamped five minutes ahead and taken now: its time passes for
        // another ten minutes, and it is remembered for exactly that long.
        let message = halt(NOW + 300, 1);
        assert_eq!(check_halt(&mut nonces, &device, &message, NOW), Ok(()));
        assert_eq!(
            check_halt(&mut nonces, &device, &message, NOW + 600),
            Err(Refusal::Replayed)
        );
        // After that the cache has let it go, and the clock refuses it.
        assert_eq!(
            check_halt(&mut nonces, &device, &message, NOW + 601),
            Err(Refusal::WrongTime(-301))
        );
    }

    #[test]
    fn a_halt_that_fails_its_signature_does_not_use_up_its_nonce() {
        let mut nonces = Nonces::default();
        let device = device();
        let good = halt(NOW, 9);
        let mut forged = good.clone();
        forged.reason = "something else".into();
        assert_eq!(
            check_halt(&mut nonces, &device, &forged, NOW),
            Err(Refusal::Signature(SigningError::Mismatch))
        );
        // Someone who saw the nonce cannot burn it for the real sender.
        assert_eq!(check_halt(&mut nonces, &device, &good, NOW), Ok(()));

        let mut short = good.clone();
        short.nonce = vec![1; 8];
        assert_eq!(
            check_halt(&mut nonces, &device, &short, NOW),
            Err(Refusal::BadNonce)
        );
    }

    #[test]
    fn a_resume_checks_its_answers_nonce_as_well_as_its_own() {
        let mut nonces = Nonces::default();
        let device = device();
        let ask_nonce = nonces.issue("phone-1", "run_1", 6).expect("issue");
        let make = |inner: Option<Answer>, nonce: u8| {
            let mut resume = Resume {
                run_id: "run_1".into(),
                answer: inner,
                device_id: "phone-1".into(),
                issued_at_unix: NOW,
                nonce: vec![nonce; NONCE_BYTES],
                signature: vec![],
            };
            resume.signature = sign(&signing::resume_bytes(&resume));
            resume
        };

        // An inner answer signed over a nonce the link never issued.
        let stale = make(Some(answer(&[5; 16])), 1);
        assert_eq!(
            check_resume(&mut nonces, &device, &stale, NOW),
            Err(Refusal::StaleNonce)
        );

        let good = make(Some(answer(&ask_nonce)), 2);
        assert_eq!(check_resume(&mut nonces, &device, &good, NOW), Ok(()));
        assert_eq!(
            check_resume(&mut nonces, &device, &good, NOW),
            Err(Refusal::Replayed)
        );

        // With no answer it stands on its own nonce and time.
        assert_eq!(
            check_resume(&mut nonces, &device, &make(None, 3), NOW),
            Ok(())
        );
    }
}
