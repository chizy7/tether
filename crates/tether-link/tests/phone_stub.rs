//! A phone for tests: what the app does, in as few lines as do it.
//!
//! It speaks `relay.proto` to the relay and `remote.proto` to the link, and
//! is written against the design page and the Noise, P-256 and HPKE
//! libraries directly, not against the link's own session code, so that the
//! two sides agreeing means something.
//!
//! Other test files take it in with `#[path = "phone_stub.rs"] mod`.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::time::Duration;

use base64::Engine as _;
use futures_util::{SinkExt as _, StreamExt as _};
use p256::ecdsa::signature::Signer as _;
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use tether_link::relay::{
    client_frame, relay_frame, ClientFrame, DeviceKind, Envelope, JoinOffer, RelayFrame,
    RelayHello, Unpair,
};
use tether_link::remote::{
    frame, push, request, response, AmendBudget, Answer, Fork, Frame, Halt, Hello, HelloAck,
    Launch, Packet, PairOffer, PairRequest, PairResult, Request, Resume, SigningAlg, Steer,
};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const NOISE: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
const PROLOGUE: &[u8] = b"tether-remote-v1/noise";
const WAIT: Duration = Duration::from_secs(20);

/// The P-256 test key of `proto/remote-vectors.json`: the bytes 01 to 20.
fn signing_key() -> p256::ecdsa::SigningKey {
    let scalar: Vec<u8> = (1u8..=32).collect();
    p256::ecdsa::SigningKey::from_slice(&scalar).expect("the test key")
}

pub struct Phone {
    pub device_id: String,
    /// What it shows the relay in every hello: its own, made once.
    pub token: String,
    pub link_id: String,
    /// The version of `remote.proto` it says it speaks. The link's own
    /// unless a test makes it an older phone.
    pub protocol_version: String,
    static_private: Vec<u8>,
    static_public: Vec<u8>,
    /// The link's static key, from the QR code. Every handshake is checked
    /// against it.
    link_static: Vec<u8>,
    pub push_private: Vec<u8>,
    push_public: Vec<u8>,
    socket: Option<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    transport: Option<snow::TransportState>,
    next_id: u64,
    /// Pushes that arrived while waiting for something else.
    pushes: VecDeque<push::Kind>,
    /// What the relay itself said, other than envelopes.
    pub relay_said: Vec<relay_frame::Kind>,
}

impl Phone {
    pub fn new(device_id: &str) -> Self {
        let keys = snow::Builder::new(NOISE.parse().expect("params"))
            .generate_keypair()
            .expect("keypair");
        let (push_private, push_public) = tether_link::push::generate_key();
        Self {
            device_id: device_id.to_owned(),
            token: new_token(),
            link_id: String::new(),
            protocol_version: tether_link::remote::PROTOCOL_VERSION.to_owned(),
            static_private: keys.private.to_vec(),
            static_public: keys.public.to_vec(),
            link_static: Vec::new(),
            push_private,
            push_public,
            socket: None,
            transport: None,
            next_id: 1,
            pushes: VecDeque::new(),
            relay_said: Vec::new(),
        }
    }

    // ---------- the relay ----------

    pub async fn connect(&mut self, relay_url: &str) {
        let (socket, _) = tokio_tungstenite::connect_async(relay_url)
            .await
            .expect("connect to the relay");
        self.socket = Some(socket);
        self.transport = None;
        self.send_relay(client_frame::Kind::Hello(RelayHello {
            protocol_version: tether_link::relay::PROTOCOL_VERSION.to_owned(),
            kind: DeviceKind::Phone as i32,
            device_id: self.device_id.clone(),
            token: self.token.clone(),
        }))
        .await;
        match self.recv_relay().await {
            relay_frame::Kind::HelloAck(_) => {}
            other => panic!("the relay answered hello with {other:?}"),
        }
    }

    /// Drops the connection, as a phone going out of range does.
    pub async fn disconnect(&mut self) {
        if let Some(mut socket) = self.socket.take() {
            let _ = socket.close(None).await;
        }
        self.transport = None;
    }

    async fn send_relay(&mut self, kind: client_frame::Kind) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let frame = ClientFrame {
            id,
            kind: Some(kind),
        };
        self.socket
            .as_mut()
            .expect("connected")
            .send(Message::Binary(frame.encode_to_vec().into()))
            .await
            .expect("send to the relay");
        id
    }

    async fn recv_relay(&mut self) -> relay_frame::Kind {
        let socket = self.socket.as_mut().expect("connected");
        loop {
            let message = tokio::time::timeout(WAIT, socket.next())
                .await
                .expect("the relay said nothing in time")
                .expect("the relay closed the connection")
                .expect("a message");
            if let Message::Binary(bytes) = message {
                let frame = RelayFrame::decode(bytes.as_ref()).expect("a RelayFrame");
                return frame.kind.expect("a kind");
            }
        }
    }

    /// Tells the relay this phone is no longer paired with the link.
    pub async fn unpair(&mut self) {
        let peer_device_id = self.link_id.clone();
        self.send_relay(client_frame::Kind::Unpair(Unpair { peer_device_id }))
            .await;
    }

    /// The next thing the relay itself says, other than an envelope.
    pub async fn told_by_relay(&mut self) -> relay_frame::Kind {
        loop {
            match self.recv_relay().await {
                relay_frame::Kind::Envelope(_) => {}
                other => return other,
            }
        }
    }

    /// The next packet from the link. What the relay says meanwhile is kept.
    async fn packet(&mut self) -> Packet {
        loop {
            match self.recv_relay().await {
                relay_frame::Kind::Envelope(envelope) => {
                    assert_eq!(envelope.from_device, self.link_id, "stamped by the relay");
                    return Packet::decode(envelope.ciphertext.as_slice()).expect("a Packet");
                }
                other => self.relay_said.push(other),
            }
        }
    }

    async fn send_packet(&mut self, packet: Packet) {
        let envelope = Envelope {
            to_device: self.link_id.clone(),
            ciphertext: packet.encode_to_vec(),
            // A lie the relay must not pass on.
            from_device: "someone-else".into(),
        };
        self.send_relay(client_frame::Kind::Envelope(envelope))
            .await;
    }

    // ---------- Noise ----------

    /// Runs the three handshake messages, with `payload` in the third, and
    /// returns the handshake hash.
    async fn handshake(&mut self, payload: &[u8]) -> Vec<u8> {
        let mut noise = snow::Builder::new(NOISE.parse().expect("params"))
            .local_private_key(&self.static_private)
            .expect("key")
            .prologue(PROLOGUE)
            .expect("prologue")
            .build_initiator()
            .expect("initiator");
        let mut buffer = vec![0u8; 65535];

        let n = noise.write_message(&[], &mut buffer).expect("message 1");
        self.send_packet(Packet {
            handshake: buffer[..n].to_vec(),
            transport: vec![],
        })
        .await;
        let second = self.packet().await;
        let mut scratch = vec![0u8; 65535];
        noise
            .read_message(&second.handshake, &mut scratch)
            .expect("message 2");
        // The key in the QR code, or this is not the link that was scanned.
        assert_eq!(
            noise.get_remote_static().expect("the link's static key"),
            self.link_static.as_slice(),
            "the link's static key is the one in the offer"
        );
        let n = noise
            .write_message(payload, &mut buffer)
            .expect("message 3");
        self.send_packet(Packet {
            handshake: buffer[..n].to_vec(),
            transport: vec![],
        })
        .await;
        let hash = noise.get_handshake_hash().to_vec();
        self.transport = Some(noise.into_transport_mode().expect("transport"));
        hash
    }

    async fn send_frame(&mut self, frame: Frame) {
        let plain = frame.encode_to_vec();
        let transport = self.transport.as_mut().expect("a session");
        let mut messages = Vec::new();
        for piece in plain.chunks(65535 - 16) {
            let mut message = vec![0u8; piece.len() + 16];
            let n = transport.write_message(piece, &mut message).expect("seal");
            message.truncate(n);
            messages.push(message);
        }
        self.send_packet(Packet {
            handshake: vec![],
            transport: messages,
        })
        .await;
    }

    async fn frame(&mut self) -> Frame {
        let packet = self.packet().await;
        let transport = self.transport.as_mut().expect("a session");
        let mut plain = Vec::new();
        let mut piece = vec![0u8; 65535];
        for message in &packet.transport {
            let n = transport.read_message(message, &mut piece).expect("open");
            plain.extend_from_slice(&piece[..n]);
        }
        Frame::decode(plain.as_slice()).expect("a Frame")
    }

    // ---------- pairing ----------

    /// Scans `text`, joins the offer and shakes hands. Returns the six
    /// digits the phone would now show.
    pub async fn scan(&mut self, text: &str) -> String {
        let encoded = text
            .trim()
            .strip_prefix("tether://pair#")
            .expect("a pairing code");
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .expect("base64url");
        let offer = PairOffer::decode(bytes.as_slice()).expect("a PairOffer");
        self.link_id = offer.link_device_id.clone();
        self.link_static = offer.link_static_pubkey.clone();

        self.connect(&offer.relay_url).await;
        self.send_relay(client_frame::Kind::JoinOffer(JoinOffer {
            offer_token: offer.offer_token.clone(),
        }))
        .await;
        match self.recv_relay().await {
            relay_frame::Kind::PairStarted(started) => {
                assert_eq!(started.peer_device_id, self.link_id);
            }
            other => panic!("the relay answered the join with {other:?}"),
        }

        let public = signing_key().verifying_key().to_sec1_point(false);
        let request = PairRequest {
            offer_token: offer.offer_token,
            device_id: self.device_id.clone(),
            device_static_pubkey: self.static_public.clone(),
            signing_alg: SigningAlg::EcdsaP256Sha256 as i32,
            device_signing_pubkey: public.as_bytes().to_vec(),
            device_push_pubkey: self.push_public.clone(),
            device_name: "Test phone".into(),
            platform: "ios".into(),
        };
        let hash = self.handshake(&request.encode_to_vec()).await;

        // The digits: SHA-256 of the label and the handshake hash, the
        // first four bytes as a number, modulo a million.
        let mut hasher = Sha256::new();
        hasher.update(b"tether-remote-v1/code");
        hasher.update(&hash);
        let digest = hasher.finalize();
        let number = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        format!("{:06}", number % 1_000_000)
    }

    /// What the link said about the pairing, once the digits were typed.
    pub async fn pair_result(&mut self) -> PairResult {
        let frame = self.frame().await;
        match frame.body {
            Some(frame::Body::Push(push)) => match push.kind {
                Some(push::Kind::Pair(result)) => result,
                other => panic!("expected the pair result, got {other:?}"),
            },
            other => panic!("expected the pair result, got {other:?}"),
        }
    }

    // ---------- a live session ----------

    /// Connects, shakes hands and says hello.
    pub async fn open_session(&mut self, relay_url: &str) -> HelloAck {
        self.connect(relay_url).await;
        self.handshake(&[]).await;
        let hello = request::Kind::Hello(Hello {
            protocol_version: self.protocol_version.clone(),
            device_id: self.device_id.clone(),
            app_version: "0.0.0-test".into(),
        });
        match self.request(hello).await {
            response::Kind::HelloAck(ack) => ack,
            other => panic!("the link answered hello with {other:?}"),
        }
    }

    /// Sends a request and does not wait for an answer.
    pub async fn ask(&mut self, kind: request::Kind) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_frame(Frame {
            id,
            body: Some(frame::Body::Request(Request { kind: Some(kind) })),
        })
        .await;
        id
    }

    /// True if no envelope comes from the link for `wait`.
    pub async fn hears_nothing_for(&mut self, wait: Duration) -> bool {
        let socket = self.socket.as_mut().expect("connected");
        let until = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(until, socket.next()).await {
                Err(_) => return true,
                Ok(Some(Ok(Message::Binary(bytes)))) => {
                    let frame = RelayFrame::decode(bytes.as_ref()).expect("a RelayFrame");
                    if matches!(frame.kind, Some(relay_frame::Kind::Envelope(_))) {
                        return false;
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(_) => panic!("the relay closed the connection"),
            }
        }
    }

    /// Sends a request and waits for its answer. Pushes that arrive first
    /// are kept for [`Phone::next_push`].
    pub async fn request(&mut self, kind: request::Kind) -> response::Kind {
        let id = self.ask(kind).await;
        loop {
            let frame = self.frame().await;
            match frame.body {
                Some(frame::Body::Response(response)) => {
                    assert_eq!(frame.id, id, "the answer echoes the request's id");
                    return response.kind.expect("a kind");
                }
                Some(frame::Body::Push(push)) => {
                    assert_eq!(frame.id, 0, "a push has id 0");
                    self.pushes.push_back(push.kind.expect("a kind"));
                }
                other => panic!("the link sent {other:?}"),
            }
        }
    }

    pub async fn next_push(&mut self) -> push::Kind {
        if let Some(push) = self.pushes.pop_front() {
            return push;
        }
        let frame = self.frame().await;
        match frame.body {
            Some(frame::Body::Push(push)) => push.kind.expect("a kind"),
            other => panic!("expected a push, got {other:?}"),
        }
    }

    /// Reads pushes until `wanted` picks one out, and returns what it made
    /// of it. The others are dropped.
    pub async fn push_where<T>(&mut self, mut wanted: impl FnMut(&push::Kind) -> Option<T>) -> T {
        loop {
            let push = self.next_push().await;
            if let Some(found) = wanted(&push) {
                return found;
            }
        }
    }

    // ---------- signing ----------

    fn sign(bytes: &[u8]) -> Vec<u8> {
        // ECDSA with SHA-256 over the signed bytes, DER.
        let signature: p256::ecdsa::Signature = signing_key().sign(bytes);
        signature.to_der().as_bytes().to_vec()
    }

    pub fn answer(
        &self,
        run_id: &str,
        subject_seq: u64,
        allow: bool,
        note: &str,
        nonce: &[u8],
    ) -> Answer {
        let mut answer = Answer {
            run_id: run_id.to_owned(),
            subject_seq,
            allow,
            note: note.to_owned(),
            device_id: self.device_id.clone(),
            nonce: nonce.to_vec(),
            signature: vec![],
        };
        answer.signature = Self::sign(&tether_link::signing::answer_bytes(&answer));
        answer
    }

    pub fn halt(&self, run_id: &str, reason: &str, issued_at_unix: i64) -> Halt {
        let mut halt = Halt {
            run_id: run_id.to_owned(),
            reason: reason.to_owned(),
            device_id: self.device_id.clone(),
            issued_at_unix,
            nonce: random_nonce(),
            signature: vec![],
        };
        halt.signature = Self::sign(&tether_link::signing::halt_bytes(&halt));
        halt
    }

    pub fn resume(&self, run_id: &str, answer: Option<Answer>, issued_at_unix: i64) -> Resume {
        let mut resume = Resume {
            run_id: run_id.to_owned(),
            answer,
            device_id: self.device_id.clone(),
            issued_at_unix,
            nonce: random_nonce(),
            signature: vec![],
        };
        resume.signature = Self::sign(&tether_link::signing::resume_bytes(&resume));
        resume
    }

    pub fn steer(&self, run_id: &str, text: &str, issued_at_unix: i64) -> Steer {
        let mut steer = Steer {
            run_id: run_id.to_owned(),
            text: text.to_owned(),
            device_id: self.device_id.clone(),
            issued_at_unix,
            nonce: random_nonce(),
            signature: vec![],
        };
        steer.signature = Self::sign(&tether_link::signing::steer_bytes(&steer));
        steer
    }

    pub fn amend(
        &self,
        run_id: &str,
        field: &str,
        to: i64,
        note: &str,
        issued_at_unix: i64,
    ) -> AmendBudget {
        let mut amend = AmendBudget {
            run_id: run_id.to_owned(),
            field: field.to_owned(),
            to,
            note: note.to_owned(),
            device_id: self.device_id.clone(),
            issued_at_unix,
            nonce: random_nonce(),
            signature: vec![],
        };
        amend.signature = Self::sign(&tether_link::signing::amend_bytes(&amend));
        amend
    }

    pub fn fork(&self, run_id: &str, step: u32, note: &str, issued_at_unix: i64) -> Fork {
        let mut fork = Fork {
            run_id: run_id.to_owned(),
            step,
            note: note.to_owned(),
            device_id: self.device_id.clone(),
            issued_at_unix,
            nonce: random_nonce(),
            signature: vec![],
            rerun: false,
            task: String::new(),
        };
        fork.signature = Self::sign(&tether_link::signing::fork_bytes(&fork));
        fork
    }

    /// A `Fork` that has the agent's program run again, signed as its own
    /// kind.
    pub fn fork_rerun(
        &self,
        run_id: &str,
        step: u32,
        note: &str,
        task: &str,
        issued_at_unix: i64,
    ) -> Fork {
        let mut fork = Fork {
            rerun: true,
            task: task.to_owned(),
            ..self.fork(run_id, step, note, issued_at_unix)
        };
        fork.signature = Self::sign(&tether_link::signing::fork_rerun_bytes(&fork));
        fork
    }

    pub fn launch(&self, project_id: &str, name: &str, task: &str, issued_at_unix: i64) -> Launch {
        let mut launch = Launch {
            project_id: project_id.to_owned(),
            name: name.to_owned(),
            task: task.to_owned(),
            device_id: self.device_id.clone(),
            issued_at_unix,
            nonce: random_nonce(),
            signature: vec![],
        };
        launch.signature = Self::sign(&tether_link::signing::launch_bytes(&launch));
        launch
    }
}

/// A phone's token for the relay: 32 random bytes, as base64url.
pub fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("randomness");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_nonce() -> Vec<u8> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).expect("randomness");
    nonce.to_vec()
}
