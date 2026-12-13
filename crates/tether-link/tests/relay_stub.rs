//! A relay for tests: `relay.proto` routing and nothing else.
//!
//! It keeps no accounts, sends no real pushes and stores nothing. It does
//! what the link needs a relay to do: hand out an offer, start a pairing
//! when a phone joins it, route `Envelope`s between the two sides stamped
//! with who sent them, drop one for a peer that is not connected, and keep
//! the `Notify`s it was given so a test can read them. It refuses a client
//! of another protocol version by the first number, and tells the other
//! side of an `Unpair` if it is connected.
//!
//! Other test files take it in with `#[path = "relay_stub.rs"] mod`, and
//! `examples/loopback_relay.rs` runs it for a person.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt as _, StreamExt as _};
use prost::Message as _;
use tether_link::relay::{
    client_frame, relay_error, relay_frame, ClientFrame, DeviceKind, Empty, Envelope, Notify,
    Offer, PairStarted, Paired, PeerState, RelayError, RelayFrame, RelayHelloAck,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

type Out = mpsc::UnboundedSender<RelayFrame>;

#[derive(Default)]
struct State {
    /// Who is connected, and the way to them.
    online: HashMap<String, Out>,
    kinds: HashMap<String, DeviceKind>,
    /// Offer token to the link that asked for it.
    offers: HashMap<String, String>,
    /// (link, phone) from `JoinOffer` until `AcceptPair`.
    pairing: HashSet<(String, String)>,
    paired: HashSet<(String, String)>,
    link_tokens: HashMap<String, String>,
    /// The token each connected device said hello with.
    shown: HashMap<String, String>,
    /// A phone's token, from its first pairing to the end of its last. A
    /// relay that keeps anything keeps a hash; this one keeps nothing.
    phone_tokens: HashMap<String, String>,
    /// Devices whose next `Envelope` is answered `RATE_LIMITED`.
    limited: HashSet<String>,
    notifies: Vec<Notify>,
    unpaired: Vec<(String, String)>,
    counter: u64,
    /// Say on stderr what happens, for a person running it by hand.
    verbose: bool,
    /// The protocol version this relay says it speaks.
    version: String,
    /// False for a relay that lets any version in, to try a client's own
    /// check of what the relay answers.
    check_version: bool,
}

impl State {
    /// The pair `a` and `b` make, link first, if they are a link and a phone.
    fn pair_of(&self, a: &str, b: &str) -> Option<(String, String)> {
        match (self.kinds.get(a)?, self.kinds.get(b)?) {
            (DeviceKind::Link, DeviceKind::Phone) => Some((a.to_owned(), b.to_owned())),
            (DeviceKind::Phone, DeviceKind::Link) => Some((b.to_owned(), a.to_owned())),
            _ => None,
        }
    }

    fn routed(&self, a: &str, b: &str) -> bool {
        self.pair_of(a, b)
            .is_some_and(|pair| self.paired.contains(&pair) || self.pairing.contains(&pair))
    }

    /// The devices paired with `device`.
    fn peers(&self, device: &str) -> Vec<String> {
        self.paired
            .iter()
            .filter_map(|(link, phone)| {
                if link == device {
                    Some(phone.clone())
                } else if phone == device {
                    Some(link.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    fn send(&self, to: &str, id: u64, kind: relay_frame::Kind) {
        if let Some(out) = self.online.get(to) {
            let _ = out.send(RelayFrame {
                id,
                kind: Some(kind),
            });
        }
    }

    /// Removes a pairing. A device left with none is unclaimed: its token
    /// is forgotten.
    fn unpair(&mut self, pair: &(String, String)) -> bool {
        let was_paired = self.paired.remove(pair);
        self.pairing.remove(pair);
        if was_paired {
            if self.peers(&pair.0).is_empty() {
                self.link_tokens.remove(&pair.0);
            }
            if self.peers(&pair.1).is_empty() {
                self.phone_tokens.remove(&pair.1);
            }
        }
        was_paired
    }

    fn token(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}-{}", self.counter)
    }

    fn say(&self, what: impl FnOnce() -> String) {
        if self.verbose {
            eprintln!("relay: {}", what());
        }
    }
}

fn error(code: relay_error::Code, message: &str) -> relay_frame::Kind {
    relay_frame::Kind::Error(RelayError {
        code: code as i32,
        message: message.to_owned(),
    })
}

/// How a relay is started.
pub struct Options {
    pub listen: String,
    /// The address put in every offer, for when a phone reaches this
    /// machine by another name than the one listened on; without it, it is
    /// `ws://` and the address bound.
    pub url: Option<String>,
    pub verbose: bool,
    /// The protocol version the relay says it speaks. A client whose
    /// version has another first number is refused.
    pub version: String,
    /// False to let a client of any version in.
    pub check_version: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:0".to_owned(),
            url: None,
            verbose: false,
            version: tether_link::relay::PROTOCOL_VERSION.to_owned(),
            check_version: true,
        }
    }
}

/// A relay listening on a loopback port.
#[derive(Clone)]
pub struct Relay {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Relay {
    /// On a loopback port of the system's choosing, saying nothing.
    pub async fn start() -> Self {
        Self::start_with(Options::default()).await.expect("bind")
    }

    pub async fn start_with(options: Options) -> std::io::Result<Self> {
        let listener = TcpListener::bind(&options.listen).await?;
        let url = match options.url {
            Some(url) => url,
            None => format!("ws://{}", listener.local_addr()?),
        };
        let relay = Self {
            url: url.clone(),
            state: Arc::new(Mutex::new(State {
                verbose: options.verbose,
                version: options.version,
                check_version: options.check_version,
                ..State::default()
            })),
        };
        let state = relay.state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, state.clone(), url.clone()));
            }
        });
        Ok(relay)
    }

    /// Every `Notify` the relay was given, oldest first.
    pub fn notifies(&self) -> Vec<Notify> {
        self.state.lock().expect("lock").notifies.clone()
    }

    pub fn is_paired(&self, link: &str, phone: &str) -> bool {
        let pair = (link.to_owned(), phone.to_owned());
        self.state.lock().expect("lock").paired.contains(&pair)
    }

    pub fn is_online(&self, device: &str) -> bool {
        self.state.lock().expect("lock").online.contains_key(device)
    }

    /// Every `Unpair` the relay was sent, as (from, peer).
    pub fn unpaired(&self) -> Vec<(String, String)> {
        self.state.lock().expect("lock").unpaired.clone()
    }

    /// Answers the next `Envelope` from `device` with `RATE_LIMITED`.
    pub fn limit_next_envelope(&self, device: &str) {
        let mut state = self.state.lock().expect("lock");
        state.limited.insert(device.to_owned());
    }

    /// True while a pairing has `phone`'s device id claimed for a token.
    pub fn is_claimed(&self, phone: &str) -> bool {
        let state = self.state.lock().expect("lock");
        state.phone_tokens.contains_key(phone)
    }

    /// Forgets a pairing and tells nobody, as a relay that lost it would.
    pub fn forget(&self, link: &str, phone: &str) {
        let pair = (link.to_owned(), phone.to_owned());
        self.state.lock().expect("lock").paired.remove(&pair);
    }
}

async fn serve(stream: tokio::net::TcpStream, state: Arc<Mutex<State>>, url: String) {
    let Ok(socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let (mut sink, mut source) = socket.split();
    let (out, mut outbox) = mpsc::unbounded_channel::<RelayFrame>();
    tokio::spawn(async move {
        while let Some(frame) = outbox.recv().await {
            if sink
                .send(Message::Binary(frame.encode_to_vec().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let mut me: Option<String> = None;
    while let Some(Ok(message)) = source.next().await {
        let Message::Binary(bytes) = message else {
            continue;
        };
        let Ok(frame) = ClientFrame::decode(bytes.as_ref()) else {
            continue;
        };
        let Some(kind) = frame.kind else { continue };
        let mut state = state.lock().expect("lock");
        let reply = |kind: relay_frame::Kind| {
            let _ = out.send(RelayFrame {
                id: frame.id,
                kind: Some(kind),
            });
        };

        let Some(device) = me.clone() else {
            // Nothing before hello.
            let client_frame::Kind::Hello(hello) = kind else {
                reply(error(relay_error::Code::Unauthorized, "say hello first"));
                continue;
            };
            // Only the first number is compared: within it, everything is
            // compatible. Refused, and the connection is closed.
            let major = tether_link::relay::major;
            if state.check_version && major(&hello.protocol_version) != major(&state.version) {
                let message = format!(
                    "this relay serves relay protocol {} (version {}), and the client said {:?}",
                    major(&state.version).map_or("?".to_owned(), |first| format!("{first}.x")),
                    state.version,
                    hello.protocol_version,
                );
                state.say(|| format!("refused {}: {message}", hello.device_id));
                reply(error(relay_error::Code::UnsupportedVersion, &message));
                break;
            }
            // A phone makes its own token, and always shows one.
            let is_phone = hello.kind() == DeviceKind::Phone;
            if is_phone && !(43..=128).contains(&hello.token.len()) {
                state.say(|| format!("refused {}: no token of a phone's", hello.device_id));
                reply(error(
                    relay_error::Code::Unauthorized,
                    "a phone's token is 43 to 128 characters",
                ));
                break;
            }
            // A device id that a pairing has claimed takes its token.
            let expected = if is_phone {
                state.phone_tokens.get(&hello.device_id)
            } else {
                state.link_tokens.get(&hello.device_id)
            };
            if expected.is_some_and(|expected| *expected != hello.token) {
                state.say(|| format!("refused {}: not its token", hello.device_id));
                reply(error(
                    relay_error::Code::Unauthorized,
                    "that is not this device's token",
                ));
                break;
            }
            state
                .shown
                .insert(hello.device_id.clone(), hello.token.clone());
            state.say(|| {
                let kind = hello.kind().as_str_name().to_lowercase();
                format!("{kind} {} connected", hello.device_id)
            });
            state.kinds.insert(hello.device_id.clone(), hello.kind());
            state.online.insert(hello.device_id.clone(), out.clone());
            let peers = state.peers(&hello.device_id);
            reply(relay_frame::Kind::HelloAck(RelayHelloAck {
                protocol_version: state.version.clone(),
                peers: peers
                    .iter()
                    .map(|peer| PeerState {
                        device_id: peer.clone(),
                        online: state.online.contains_key(peer),
                        unpaired: false,
                    })
                    .collect(),
            }));
            for peer in peers {
                let here = PeerState {
                    device_id: hello.device_id.clone(),
                    online: true,
                    unpaired: false,
                };
                state.send(&peer, 0, relay_frame::Kind::Peer(here));
            }
            me = Some(hello.device_id);
            continue;
        };

        match kind {
            client_frame::Kind::Hello(_) => {
                reply(error(relay_error::Code::Unknown, "hello was said"));
            }
            client_frame::Kind::CreateOffer(_) => {
                let token = state.token("offer");
                state.offers.insert(token.clone(), device.clone());
                state.say(|| format!("{device} asked for an offer"));
                reply(relay_frame::Kind::Offer(Offer {
                    offer_token: token,
                    relay_url: url.clone(),
                }));
            }
            client_frame::Kind::JoinOffer(join) => {
                // Single use.
                let Some(link) = state.offers.remove(&join.offer_token) else {
                    reply(error(relay_error::Code::OfferExpired, "no such offer"));
                    continue;
                };
                state.pairing.insert((link.clone(), device.clone()));
                state.say(|| format!("{device} joined the offer of {link}: pairing"));
                reply(relay_frame::Kind::PairStarted(PairStarted {
                    peer_device_id: link.clone(),
                }));
                let started = PairStarted {
                    peer_device_id: device.clone(),
                };
                state.send(&link, 0, relay_frame::Kind::PairStarted(started));
            }
            client_frame::Kind::AcceptPair(accept) => {
                let pair = (device.clone(), accept.peer_device_id.clone());
                if !state.pairing.remove(&pair) {
                    reply(error(
                        relay_error::Code::NotPaired,
                        "no pairing under way with that device",
                    ));
                    continue;
                }
                state.say(|| format!("{} and {} are paired", pair.0, pair.1));
                // The pairing claims the phone's id for the token it said
                // hello with, if nothing has yet.
                if let Some(token) = state.shown.get(&pair.1).cloned() {
                    state.phone_tokens.entry(pair.1.clone()).or_insert(token);
                }
                state.paired.insert(pair);
                // A token for the link, the first time only.
                let link_token = if state.link_tokens.contains_key(&device) {
                    String::new()
                } else {
                    let token = state.token("link-token");
                    state.link_tokens.insert(device.clone(), token.clone());
                    token
                };
                reply(relay_frame::Kind::Paired(Paired {
                    peer_device_id: accept.peer_device_id.clone(),
                    link_token,
                }));
                let paired = Paired {
                    peer_device_id: device.clone(),
                    link_token: String::new(),
                };
                state.send(&accept.peer_device_id, 0, relay_frame::Kind::Paired(paired));
            }
            client_frame::Kind::Envelope(envelope) => {
                let most = tether_link::session::MAX_PACKET;
                if state.limited.remove(&device) {
                    // Dropped, not kept, and the connection stays.
                    state.say(|| format!("limited {device}: dropped an envelope"));
                    reply(error(relay_error::Code::RateLimited, "too many envelopes"));
                } else if envelope.ciphertext.len() > most {
                    // Larger than any Packet a session makes: passed on to
                    // nobody, and the connection stays.
                    let bytes = envelope.ciphertext.len();
                    state.say(|| format!("refused an envelope of {bytes} bytes from {device}"));
                    let message = format!("ciphertext is {bytes} bytes and the most is {most}");
                    reply(error(relay_error::Code::Unknown, &message));
                } else if !state.routed(&device, &envelope.to_device) {
                    reply(error(
                        relay_error::Code::NotPaired,
                        "not paired with that device",
                    ));
                } else if !state.online.contains_key(&envelope.to_device) {
                    // No queue: dropped, and the sender is told.
                    state.say(|| {
                        let to = &envelope.to_device;
                        format!("dropped an envelope from {device}: {to} is not connected")
                    });
                    reply(error(
                        relay_error::Code::PeerOffline,
                        "that device is not connected",
                    ));
                } else {
                    let delivered = Envelope {
                        to_device: envelope.to_device.clone(),
                        ciphertext: envelope.ciphertext,
                        // Whatever the sender put here is not passed on.
                        from_device: device.clone(),
                    };
                    state.send(
                        &envelope.to_device,
                        0,
                        relay_frame::Kind::Envelope(delivered),
                    );
                }
            }
            client_frame::Kind::Notify(notify) => {
                if state.routed(&device, &notify.to_device) {
                    state.say(|| {
                        // In hex, to open by hand: this relay delivers none.
                        let sealed: String =
                            notify.sealed.iter().map(|b| format!("{b:02x}")).collect();
                        format!(
                            "a {} push for {}, not delivered. sealed: {sealed}",
                            notify.kind().as_str_name(),
                            notify.to_device,
                        )
                    });
                    state.notifies.push(notify);
                    reply(relay_frame::Kind::Empty(Empty {}));
                } else {
                    reply(error(
                        relay_error::Code::NotPaired,
                        "not paired with that device",
                    ));
                }
            }
            client_frame::Kind::Unpair(unpair) => {
                let peer = &unpair.peer_device_id;
                let mut was_paired = false;
                if let Some(pair) = state.pair_of(&device, peer) {
                    was_paired = state.unpair(&pair);
                }
                // The other side is told, once, if it is here. Nothing is
                // kept for one that is not: it finds this device missing
                // from `peers` at its next hello.
                let told = was_paired && state.online.contains_key(peer);
                if told {
                    let gone = PeerState {
                        device_id: device.clone(),
                        online: false,
                        unpaired: true,
                    };
                    state.send(peer, 0, relay_frame::Kind::Peer(gone));
                }
                state.say(|| {
                    let after = match (was_paired, told) {
                        (false, _) => "they were not paired",
                        (true, true) => "it was told",
                        (true, false) => "it is not connected and is not told",
                    };
                    format!("{device} unpaired {peer}: {after}")
                });
                state.unpaired.push((device.clone(), unpair.peer_device_id));
                reply(relay_frame::Kind::Empty(Empty {}));
            }
            client_frame::Kind::RegisterPush(_) | client_frame::Kind::LiveActivity(_) => {
                reply(relay_frame::Kind::Empty(Empty {}));
            }
        }
    }

    // Gone: its peers are told, unless a newer connection took its place.
    if let Some(device) = me {
        let mut state = state.lock().expect("lock");
        if state
            .online
            .get(&device)
            .is_some_and(|current| current.same_channel(&out))
        {
            state.online.remove(&device);
            state.say(|| format!("{device} disconnected"));
            for peer in state.peers(&device) {
                let gone = PeerState {
                    device_id: device.clone(),
                    online: false,
                    unpaired: false,
                };
                state.send(&peer, 0, relay_frame::Kind::Peer(gone));
            }
        }
    }
}
