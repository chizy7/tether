//! What the test relay does with a client's protocol version and with an
//! envelope that is too large, with no link in it: `relay.proto`,
//! "Versions" and "Sizes". It is the behaviour the app is built against,
//! so it is pinned here.

#[path = "relay_stub.rs"]
mod relay_stub;

use futures_util::{SinkExt as _, StreamExt as _};
use prost::Message as _;
use relay_stub::Relay;
use tether_link::relay::{
    client_frame, major, relay_error, relay_frame, ClientFrame, DeviceKind, Envelope, RelayFrame,
    RelayHello, PROTOCOL_VERSION,
};
use tether_link::session::MAX_PACKET;
use tokio_tungstenite::tungstenite::Message;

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
            token: String::new(),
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
        token: String::new(),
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
