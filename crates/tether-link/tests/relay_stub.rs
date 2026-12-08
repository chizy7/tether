//! A relay for tests: `relay.proto` routing and nothing else.
//!
//! It keeps no accounts, sends no real pushes and stores nothing. It does
//! what the link needs a relay to do: hand out an offer, start a pairing
//! when a phone joins it, route `Envelope`s between the two sides stamped
//! with who sent them, drop one for a peer that is not connected, and keep
//! the `Notify`s it was given so a test can read them.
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
    notifies: Vec<Notify>,
    unpaired: Vec<(String, String)>,
    counter: u64,
    /// Say on stderr what happens, for a person running it by hand.
    verbose: bool,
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

/// A relay listening on a loopback port.
#[derive(Clone)]
pub struct Relay {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Relay {
    /// On a loopback port of the system's choosing, saying nothing.
    pub async fn start() -> Self {
        Self::start_on("127.0.0.1:0", None, false)
            .await
            .expect("bind")
    }

    /// Listening on `listen`. `url` is the address put in every offer, for
    /// when a phone reaches this machine by another name than the one
    /// listened on; without it, it is `ws://` and the address bound.
    pub async fn start_on(
        listen: &str,
        url: Option<String>,
        verbose: bool,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind(listen).await?;
        let url = match url {
            Some(url) => url,
            None => format!("ws://{}", listener.local_addr()?),
        };
        let relay = Self {
            url: url.clone(),
            state: Arc::new(Mutex::new(State {
                verbose,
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
            // A link that has been given a token must show it.
            let expected = state.link_tokens.get(&hello.device_id);
            if expected.is_some_and(|expected| *expected != hello.token) {
                reply(error(
                    relay_error::Code::Unauthorized,
                    "that is not this link's token",
                ));
                continue;
            }
            state.say(|| {
                let kind = hello.kind().as_str_name().to_lowercase();
                format!("{kind} {} connected", hello.device_id)
            });
            state.kinds.insert(hello.device_id.clone(), hello.kind());
            state.online.insert(hello.device_id.clone(), out.clone());
            let peers = state.peers(&hello.device_id);
            reply(relay_frame::Kind::HelloAck(RelayHelloAck {
                protocol_version: tether_link::relay::PROTOCOL_VERSION.to_owned(),
                peers: peers
                    .iter()
                    .map(|peer| PeerState {
                        device_id: peer.clone(),
                        online: state.online.contains_key(peer),
                    })
                    .collect(),
            }));
            for peer in peers {
                let here = PeerState {
                    device_id: hello.device_id.clone(),
                    online: true,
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
                if !state.routed(&device, &envelope.to_device) {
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
                if let Some(pair) = state.pair_of(&device, &unpair.peer_device_id) {
                    state.paired.remove(&pair);
                    state.pairing.remove(&pair);
                }
                state.say(|| format!("{device} unpaired {}", unpair.peer_device_id));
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
                };
                state.send(&peer, 0, relay_frame::Kind::Peer(gone));
            }
        }
    }
}
