//! The link's one connection out: a WebSocket to the relay.
//!
//! Each WebSocket message is one protobuf message of `relay.proto`,
//! `ClientFrame` going up and `RelayFrame` coming down. The relay routes
//! `Envelope`s between a paired phone and link and sends pushes; it never
//! holds a key to anything it carries.

use anyhow::{bail, Context};
use futures_util::{SinkExt as _, StreamExt as _};
use prost::Message as _;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::relay::{
    self, client_frame, relay_error, relay_frame, ClientFrame, DeviceKind, RelayFrame, RelayHello,
    RelayHelloAck,
};
use crate::store::Identity;

/// The relay and the link do not speak the same relay protocol: the relay
/// refused the link's version, or answered with one of another first
/// number. Trying again changes nothing; one of the two has to be updated.
#[derive(Debug)]
pub struct OtherVersion(pub String);

impl std::fmt::Display for OtherVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OtherVersion {}

/// A connection to the relay that has said hello.
pub struct RelayClient {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl RelayClient {
    /// Connects to `url` and says hello as the link. The answer lists the
    /// paired devices the relay knows and which are connected.
    ///
    /// A `wss://` relay is checked against the public certificate
    /// authorities built into the link, and not those of the machine.
    pub async fn connect(url: &str, identity: &Identity) -> anyhow::Result<(Self, RelayHelloAck)> {
        Self::connect_with(url, identity, None).await
    }

    /// [`RelayClient::connect`] with the TLS to use for `wss://` given.
    /// For the test of `wss://`, whose relay has a certificate no public
    /// authority signed.
    #[doc(hidden)]
    pub async fn connect_with(
        url: &str,
        identity: &Identity,
        tls: Option<tokio_tungstenite::Connector>,
    ) -> anyhow::Result<(Self, RelayHelloAck)> {
        if !(url.starts_with("ws://") || url.starts_with("wss://")) {
            bail!("the relay's address is a ws:// or wss:// URL, and this is not one: {url}");
        }
        let (socket, _) = tokio_tungstenite::connect_async_tls_with_config(url, None, false, tls)
            .await
            .with_context(|| format!("cannot reach the relay at {url}"))?;
        let mut client = Self { socket, next_id: 1 };
        let id = client
            .send(client_frame::Kind::Hello(RelayHello {
                protocol_version: relay::PROTOCOL_VERSION.to_owned(),
                kind: DeviceKind::Link as i32,
                device_id: identity.device_id.clone(),
                token: identity.link_token.clone(),
            }))
            .await?;
        loop {
            let frame = client
                .recv()
                .await?
                .context("the relay closed the connection before answering hello")?;
            if frame.id != id {
                continue;
            }
            return match frame.kind {
                Some(relay_frame::Kind::HelloAck(ack)) => {
                    // The relay may not check, so the link does.
                    if relay::major(&ack.protocol_version) != relay::major(relay::PROTOCOL_VERSION)
                    {
                        return Err(OtherVersion(format!(
                            "the relay at {url} speaks relay protocol {:?} and this link {}: \
                             update tether-link",
                            ack.protocol_version,
                            relay::PROTOCOL_VERSION
                        ))
                        .into());
                    }
                    Ok((client, ack))
                }
                Some(relay_frame::Kind::Error(error))
                    if error.code() == relay_error::Code::UnsupportedVersion =>
                {
                    Err(OtherVersion(format!(
                        "the relay at {url} does not serve this link's relay protocol, {}: \
                         update tether-link. The relay said: {}",
                        relay::PROTOCOL_VERSION,
                        error.message
                    ))
                    .into())
                }
                Some(relay_frame::Kind::Error(error)) => {
                    bail!("the relay refused this link: {}", error.message)
                }
                _ => bail!("the relay answered hello with something else"),
            };
        }
    }

    /// Sends one frame and returns the id it went with, which the relay's
    /// answer echoes.
    pub async fn send(&mut self, kind: client_frame::Kind) -> anyhow::Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let frame = ClientFrame {
            id,
            kind: Some(kind),
        };
        self.socket
            .send(Message::Binary(frame.encode_to_vec().into()))
            .await
            .context("the connection to the relay is gone")?;
        Ok(id)
    }

    /// The next frame from the relay, or `None` when it closed the
    /// connection. Safe to drop while waiting: nothing is lost.
    pub async fn recv(&mut self) -> anyhow::Result<Option<RelayFrame>> {
        loop {
            let Some(message) = self.socket.next().await else {
                return Ok(None);
            };
            match message.context("the connection to the relay failed")? {
                Message::Binary(bytes) => {
                    let frame = RelayFrame::decode(bytes.as_ref())
                        .context("the relay sent what is not a RelayFrame")?;
                    return Ok(Some(frame));
                }
                Message::Close(_) => return Ok(None),
                // Pings are answered by the library; text is not ours.
                _ => continue,
            }
        }
    }

    /// Waits for the relay's answer to the frame sent as `id`. Frames that
    /// are not the answer are handed to `other`.
    pub async fn answer_to(
        &mut self,
        id: u64,
        mut other: impl FnMut(RelayFrame),
    ) -> anyhow::Result<relay_frame::Kind> {
        loop {
            let frame = self
                .recv()
                .await?
                .context("the relay closed the connection")?;
            if frame.id != id {
                other(frame);
                continue;
            }
            return match frame.kind {
                Some(relay_frame::Kind::Error(error)) => {
                    bail!("the relay said no: {}", error.message)
                }
                Some(kind) => Ok(kind),
                None => bail!("the relay sent an empty frame"),
            };
        }
    }
}
