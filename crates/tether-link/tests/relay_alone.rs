//! What the test relay does with no link in it: a client's protocol
//! version, a phone's token, an unpair of a stranger and an envelope that
//! is too large. `relay.proto`, "Versions", "Tokens", "Unpairing" and
//! "Sizes". It is the behaviour the app is built against, so it is pinned
//! here.

#[path = "relay_stub.rs"]
mod relay_stub;

use futures_util::{SinkExt as _, StreamExt as _};
use prost::Message as _;
use relay_stub::Relay;
use tether_link::relay::{
    client_frame, major, relay_error, relay_frame, AcceptPair, ClientFrame, CreateOffer,
    DeviceKind, Envelope, JoinOffer, RelayFrame, RelayHello, Unpair, PROTOCOL_VERSION,
};
use tether_link::session::MAX_PACKET;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// A phone's token: 32 bytes as base64url, 43 characters.
const TOKEN: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const OTHER_TOKEN: &str = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

/// One connection to the relay, frame by frame.
struct Client {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl Client {
    /// Connects and says hello. The answer, and the client if it was let in.
    async fn hello(
        relay: &Relay,
        kind: DeviceKind,
        device_id: &str,
        token: &str,
    ) -> (relay_frame::Kind, Option<Self>) {
        let (socket, _) = tokio_tungstenite::connect_async(&relay.url)
            .await
            .expect("connect");
        let mut client = Self { socket, next_id: 1 };
        let answer = client
            .say(client_frame::Kind::Hello(RelayHello {
                protocol_version: PROTOCOL_VERSION.to_owned(),
                kind: kind as i32,
                device_id: device_id.to_owned(),
                token: token.to_owned(),
            }))
            .await;
        let let_in = matches!(answer, relay_frame::Kind::HelloAck(_));
        if !let_in {
            assert!(client.next().await.is_none(), "refused and not closed");
        }
        (answer, let_in.then_some(client))
    }

    async fn connected(relay: &Relay, kind: DeviceKind, device_id: &str, token: &str) -> Self {
        let (answer, client) = Self::hello(relay, kind, device_id, token).await;
        client.unwrap_or_else(|| panic!("{device_id} was refused: {answer:?}"))
    }

    /// The next frame, or `None` once the relay has closed the connection
    /// or said nothing for half a second.
    async fn next(&mut self) -> Option<RelayFrame> {
        let wait = std::time::Duration::from_millis(500);
        match tokio::time::timeout(wait, self.socket.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => {
                Some(RelayFrame::decode(bytes.as_ref()).expect("a RelayFrame"))
            }
            _ => None,
        }
    }

    /// Sends a frame and returns the relay's answer to it, passing over
    /// what the relay says of its own accord meanwhile.
    async fn say(&mut self, kind: client_frame::Kind) -> relay_frame::Kind {
        let id = self.next_id;
        self.next_id += 1;
        let frame = ClientFrame {
            id,
            kind: Some(kind),
        };
        self.socket
            .send(Message::Binary(frame.encode_to_vec().into()))
            .await
            .expect("send");
        loop {
            let answer = self.next().await.expect("an answer");
            if answer.id == id {
                return answer.kind.expect("a kind");
            }
        }
    }
}

/// A link and a phone, connected, with the phone joined to the link's
/// offer and nothing accepted yet.
async fn joined(relay: &Relay, link_id: &str, phone_id: &str, token: &str) -> (Client, Client) {
    let mut link = Client::connected(relay, DeviceKind::Link, link_id, "").await;
    let mut phone = Client::connected(relay, DeviceKind::Phone, phone_id, token).await;
    let offer = link
        .say(client_frame::Kind::CreateOffer(CreateOffer {
            host_name: "a host".into(),
        }))
        .await;
    let relay_frame::Kind::Offer(offer) = offer else {
        panic!("no offer: {offer:?}");
    };
    let started = phone
        .say(client_frame::Kind::JoinOffer(JoinOffer {
            offer_token: offer.offer_token,
        }))
        .await;
    assert!(matches!(started, relay_frame::Kind::PairStarted(_)));
    (link, phone)
}

async fn accept(link: &mut Client, phone_id: &str) {
    let paired = link
        .say(client_frame::Kind::AcceptPair(AcceptPair {
            peer_device_id: phone_id.to_owned(),
        }))
        .await;
    assert!(matches!(paired, relay_frame::Kind::Paired(_)), "{paired:?}");
}

fn unauthorized(answer: &relay_frame::Kind) -> bool {
    matches!(answer, relay_frame::Kind::Error(error)
        if error.code() == relay_error::Code::Unauthorized)
}

#[tokio::test]
async fn a_phone_that_shows_no_token_is_refused() {
    let relay = Relay::start().await;
    for token in ["", "short", &"A".repeat(129)] {
        let (answer, client) = Client::hello(&relay, DeviceKind::Phone, "phone-1", token).await;
        assert!(unauthorized(&answer), "{token:?}: {answer:?}");
        assert!(client.is_none());
    }
    // A link has none before its first pairing, and is let in.
    Client::connected(&relay, DeviceKind::Link, "link-1", "").await;
}

#[tokio::test]
async fn a_pairing_claims_a_phones_id_for_its_token_until_its_last_pairing_is_gone() {
    let relay = Relay::start().await;
    let (mut link, phone) = joined(&relay, "link-1", "phone-1", TOKEN).await;
    // Joining an offer claims nothing.
    assert!(!relay.is_claimed("phone-1"));
    accept(&mut link, "phone-1").await;
    assert!(relay.is_claimed("phone-1"));

    // Knowing the device id is not enough any more.
    let (answer, _) = Client::hello(&relay, DeviceKind::Phone, "phone-1", OTHER_TOKEN).await;
    assert!(unauthorized(&answer), "{answer:?}");
    // The phone itself is let in again, and is still paired.
    let (answer, again) = Client::hello(&relay, DeviceKind::Phone, "phone-1", TOKEN).await;
    let relay_frame::Kind::HelloAck(ack) = answer else {
        panic!("the phone was refused: {answer:?}");
    };
    assert_eq!(ack.peers.len(), 1);
    drop(again);

    // A second pairing, with another link, and the first one removed: the
    // id is still claimed.
    let mut other = Client::connected(&relay, DeviceKind::Link, "link-2", "").await;
    let offer = other
        .say(client_frame::Kind::CreateOffer(CreateOffer::default()))
        .await;
    let relay_frame::Kind::Offer(offer) = offer else {
        panic!("no offer: {offer:?}");
    };
    let mut phone_again = Client::connected(&relay, DeviceKind::Phone, "phone-1", TOKEN).await;
    phone_again
        .say(client_frame::Kind::JoinOffer(JoinOffer {
            offer_token: offer.offer_token,
        }))
        .await;
    accept(&mut other, "phone-1").await;
    let unpair = |peer: &str| {
        client_frame::Kind::Unpair(Unpair {
            peer_device_id: peer.to_owned(),
        })
    };
    assert!(matches!(
        link.say(unpair("phone-1")).await,
        relay_frame::Kind::Empty(_)
    ));
    assert!(relay.is_claimed("phone-1"));

    // The last one removed: the id is anyone's again.
    assert!(matches!(
        other.say(unpair("phone-1")).await,
        relay_frame::Kind::Empty(_)
    ));
    assert!(!relay.is_claimed("phone-1"));
    Client::connected(&relay, DeviceKind::Phone, "phone-1", OTHER_TOKEN).await;
    drop(phone);
}

#[tokio::test]
async fn an_unpair_of_a_stranger_is_answered_empty_and_nobody_is_told() {
    let relay = Relay::start().await;
    let (mut link, _phone) = joined(&relay, "link-1", "phone-1", TOKEN).await;
    accept(&mut link, "phone-1").await;
    let mut stranger = Client::connected(&relay, DeviceKind::Phone, "phone-2", OTHER_TOKEN).await;
    // Everything the link was sent so far is read.
    while link.next().await.is_some() {}

    let answer = stranger
        .say(client_frame::Kind::Unpair(Unpair {
            peer_device_id: "link-1".into(),
        }))
        .await;
    assert!(matches!(answer, relay_frame::Kind::Empty(_)), "{answer:?}");
    // The same for a device the relay has never seen.
    let answer = stranger
        .say(client_frame::Kind::Unpair(Unpair {
            peer_device_id: "nobody".into(),
        }))
        .await;
    assert!(matches!(answer, relay_frame::Kind::Empty(_)), "{answer:?}");

    assert!(link.next().await.is_none(), "the link was told something");
    assert!(relay.is_paired("link-1", "phone-1"));
    assert!(relay.is_claimed("phone-1"));
}

/// Says hello as a phone of `version` and returns the answer, and whether
/// the relay then closed the connection.
async fn hello(relay: &Relay, version: &str) -> (relay_frame::Kind, bool) {
    let (mut socket, _) = tokio_tungstenite::connect_async(&relay.url)
        .await
        .expect("connect");
    let frame = ClientFrame {
        id: 7,
        kind: Some(client_frame::Kind::Hello(RelayHello {
            protocol_version: version.to_owned(),
            kind: DeviceKind::Phone as i32,
            device_id: "phone-1".into(),
            token: TOKEN.to_owned(),
        })),
    };
    socket
        .send(Message::Binary(frame.encode_to_vec().into()))
        .await
        .expect("send");
    let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
        panic!("no answer to hello");
    };
    let answer = RelayFrame::decode(bytes.as_ref()).expect("a RelayFrame");
    assert_eq!(answer.id, 7);
    let wait = std::time::Duration::from_millis(500);
    let closed = match tokio::time::timeout(wait, socket.next()).await {
        Ok(None | Some(Err(_)) | Some(Ok(Message::Close(_)))) => true,
        Ok(Some(Ok(_))) | Err(_) => false,
    };
    (answer.kind.expect("a kind"), closed)
}

#[test]
fn the_first_number_of_a_version_is_what_is_compared() {
    assert_eq!(major("0.2.0"), Some("0"));
    assert_eq!(major("0.9.7"), major(PROTOCOL_VERSION));
    assert_eq!(major("12.0.1"), Some("12"));
    assert_ne!(major("1.0.0"), major(PROTOCOL_VERSION));
    for unreadable in ["", ".1", "v1.0", "one"] {
        assert_eq!(major(unreadable), None, "{unreadable:?}");
    }
}

#[tokio::test]
async fn a_client_of_the_same_first_number_is_let_in_whatever_the_rest() {
    let relay = Relay::start().await;
    for version in [PROTOCOL_VERSION, "0.1.1", "0.9.7", "0"] {
        let (answer, closed) = hello(&relay, version).await;
        let relay_frame::Kind::HelloAck(ack) = answer else {
            panic!("{version}: {answer:?}");
        };
        assert_eq!(ack.protocol_version, PROTOCOL_VERSION);
        assert!(!closed, "{version}");
    }
}

#[tokio::test]
async fn a_client_of_another_first_number_is_refused_and_told_what_is_served() {
    let relay = Relay::start().await;
    for version in ["1.0.0", "2.3.4", "", "soon"] {
        let (answer, closed) = hello(&relay, version).await;
        let relay_frame::Kind::Error(error) = answer else {
            panic!("{version:?}: {answer:?}");
        };
        assert_eq!(error.code(), relay_error::Code::UnsupportedVersion);
        assert_eq!(error.code, 6);
        // The message is all an older client has to show.
        assert!(
            error.message.contains(PROTOCOL_VERSION),
            "{}",
            error.message
        );
        assert!(closed, "{version:?}: the connection is closed");
        assert!(!relay.is_online("phone-1"));
    }
}

#[tokio::test]
async fn an_envelope_over_the_largest_packet_is_refused_and_the_connection_kept() {
    let relay = Relay::start().await;
    let (mut socket, _) = tokio_tungstenite::connect_async(&relay.url)
        .await
        .expect("connect");
    let mut say = async |id: u64, kind: client_frame::Kind| {
        let frame = ClientFrame {
            id,
            kind: Some(kind),
        };
        socket
            .send(Message::Binary(frame.encode_to_vec().into()))
            .await
            .expect("send");
        let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
            panic!("no answer to frame {id}");
        };
        let answer = RelayFrame::decode(bytes.as_ref()).expect("a RelayFrame");
        assert_eq!(answer.id, id);
        answer.kind.expect("a kind")
    };
    let hello = client_frame::Kind::Hello(RelayHello {
        protocol_version: PROTOCOL_VERSION.to_owned(),
        kind: DeviceKind::Phone as i32,
        device_id: "phone-1".into(),
        token: TOKEN.to_owned(),
    });
    assert!(matches!(
        say(1, hello).await,
        relay_frame::Kind::HelloAck(_)
    ));
    let envelope = |bytes: usize| {
        client_frame::Kind::Envelope(Envelope {
            to_device: "link-1".into(),
            ciphertext: vec![0u8; bytes],
            from_device: String::new(),
        })
    };

    // One byte over: refused for its size, whoever it was for.
    let relay_frame::Kind::Error(error) = say(2, envelope(MAX_PACKET + 1)).await else {
        panic!("an envelope over the limit was not refused");
    };
    assert_eq!(error.code(), relay_error::Code::Unknown);
    assert!(error.message.contains("1048915"), "{}", error.message);

    // The largest allowed is judged like any other: here, nobody is paired.
    // And the connection is still there to be told so.
    let relay_frame::Kind::Error(error) = say(3, envelope(MAX_PACKET)).await else {
        panic!("an envelope to a device that is not paired was not refused");
    };
    assert_eq!(error.code(), relay_error::Code::NotPaired);
}
