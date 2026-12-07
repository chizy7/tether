//! Pairing a phone with the link.
//!
//! 1. The link asks the relay for an offer and shows a QR code holding a
//!    `remote.PairOffer`: the relay's address, the link's device id and
//!    Noise static key, the offer token and the host name.
//! 2. The phone scans it and joins the offer at the relay.
//! 3. Phone and link run the Noise handshake over `Envelope`s. The phone's
//!    `PairRequest` is the payload of the third message, so it arrives
//!    encrypted and bound to the key the phone just proved it holds.
//! 4. Both derive six digits from the handshake hash. The phone shows them
//!    and the person types them into the terminal. There is no yes or no
//!    to press: digits that do not match end the pairing.
//! 5. On a match the link tells the relay, keeps the device's three public
//!    keys, and sends the phone `PairResult`.
//!
//! The QR code is what stops someone in the middle: the phone will only
//! finish a handshake with the static key printed in it. The digits are
//! what stops the wrong phone: one that photographed the code from across
//! the room cannot make the person at the terminal type its digits.

use std::time::Duration;

use anyhow::{bail, Context};
use base64::Engine as _;
use prost::Message as _;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::relay::{client_frame, relay_frame, AcceptPair, CreateOffer, Envelope, RelayFrame};
use crate::relay_client::RelayClient;
use crate::remote::{
    frame, push, Frame, Packet, PairOffer, PairRequest, PairResult, Push, SigningAlg,
};
use crate::session::{pairing_code, Handshake, Transport};
use crate::signing::DeviceKey;
use crate::store::{alg_name, Device, Store};

/// What the QR code's text starts with; the rest is the `PairOffer`,
/// base64url with no padding.
pub const OFFER_PREFIX: &str = "tether://pair#";

/// How long the link waits for a phone to scan and the person to type: the
/// life of an offer token.
pub const OFFER_SECS: u64 = 10 * 60;

/// The terminal's part in a pairing, so a test can stand in for the person.
pub trait Terminal {
    /// Show the offer. `text` is what the QR code holds.
    fn show_offer(&mut self, text: &str);
    /// A phone has shaken hands and is showing its digits: ask for them.
    fn ask_code(
        &mut self,
        device_name: &str,
    ) -> impl std::future::Future<Output = anyhow::Result<String>> + Send;
}

/// The text a QR code holds for `offer`.
pub fn offer_text(offer: &PairOffer) -> String {
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(offer.encode_to_vec());
    format!("{OFFER_PREFIX}{encoded}")
}

/// The offer in a QR code's text.
pub fn parse_offer(text: &str) -> anyhow::Result<PairOffer> {
    let encoded = text
        .trim()
        .strip_prefix(OFFER_PREFIX)
        .with_context(|| format!("a pairing code starts with {OFFER_PREFIX}"))?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .context("the pairing code is not base64url")?;
    PairOffer::decode(bytes.as_slice()).context("the pairing code is not an offer")
}

/// `text` as a QR code drawn with half-height blocks, for a terminal.
pub fn qr(text: &str) -> anyhow::Result<String> {
    let code = qrcode::QrCode::new(text.as_bytes())
        .map_err(|e| anyhow::anyhow!("cannot draw the QR code: {e}"))?;
    Ok(code
        .render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .build())
}

/// The name of this machine, as the phone will show it.
pub fn host_name() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "this machine".to_owned())
}

/// Checks a `PairRequest` against what the handshake and the relay said,
/// and turns it into the device to keep.
fn device_from(
    request: &PairRequest,
    offer_token: &str,
    peer_device_id: &str,
    remote_static: &[u8],
) -> anyhow::Result<Device> {
    if request.offer_token != offer_token {
        bail!("the phone answered another offer");
    }
    if request.device_id != peer_device_id {
        bail!(
            "the phone calls itself {} and the relay calls it {peer_device_id}",
            request.device_id
        );
    }
    if request.device_static_pubkey != remote_static {
        bail!("the phone's static key is not the one it shook hands with");
    }
    let alg = request.signing_alg();
    let name = alg_name(alg).context("the phone named no signing algorithm this link knows")?;
    // A key that cannot be read now would refuse every answer later.
    let key = DeviceKey {
        alg,
        public_key: &request.device_signing_pubkey,
    };
    if let Err(crate::signing::SigningError::BadPublicKey(kind)) = key.verify(b"", &[]) {
        bail!("the phone's signing key is not a valid {kind} key");
    }
    if request.device_push_pubkey.len() != 32 {
        bail!("the phone's push key is not an X25519 key");
    }
    if alg == SigningAlg::Unknown {
        bail!("the phone named no signing algorithm");
    }
    Ok(Device {
        device_id: request.device_id.clone(),
        name: request.device_name.clone(),
        platform: request.platform.clone(),
        static_public_key: request.device_static_pubkey.clone(),
        signing_alg: name.to_owned(),
        signing_public_key: request.device_signing_pubkey.clone(),
        push_public_key: request.device_push_pubkey.clone(),
        paired_at: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_default(),
    })
}

/// The next `Envelope` from `peer`. Frames from anyone else are dropped:
/// during a pairing the link is talking to one phone.
async fn envelope_from(relay: &mut RelayClient, peer: &str) -> anyhow::Result<Packet> {
    loop {
        let frame = relay
            .recv()
            .await?
            .context("the relay closed the connection")?;
        match frame.kind {
            Some(relay_frame::Kind::Envelope(envelope)) if envelope.from_device == peer => {
                return Packet::decode(envelope.ciphertext.as_slice())
                    .context("the phone sent what is not a Packet");
            }
            Some(relay_frame::Kind::Error(error)) => {
                bail!("the relay said no: {}", error.message)
            }
            _ => continue,
        }
    }
}

async fn send_packet(relay: &mut RelayClient, peer: &str, packet: &Packet) -> anyhow::Result<u64> {
    relay
        .send(client_frame::Kind::Envelope(Envelope {
            to_device: peer.to_owned(),
            ciphertext: packet.encode_to_vec(),
            from_device: String::new(),
        }))
        .await
}

async fn send_result(
    relay: &mut RelayClient,
    transport: &mut Transport,
    peer: &str,
    accepted: bool,
    reason: &str,
) -> anyhow::Result<()> {
    let frame = Frame {
        id: 0,
        body: Some(frame::Body::Push(Push {
            kind: Some(push::Kind::Pair(PairResult {
                accepted,
                reason: reason.to_owned(),
            })),
        })),
    };
    send_packet(relay, peer, &transport.seal(&frame)?).await?;
    Ok(())
}

/// Pairs one phone. `relay_url` is the relay to use; without one, the one
/// this link last paired through. Returns the device that was added.
pub async fn pair(
    store: &Store,
    relay_url: Option<&str>,
    terminal: &mut impl Terminal,
) -> anyhow::Result<Device> {
    // The relay takes one connection for a link.
    let _lock = store.lock()?;
    let mut identity = store.identity_or_new()?;
    let relay_url = match relay_url {
        Some(url) => url.to_owned(),
        None if !identity.relay_url.is_empty() => identity.relay_url.clone(),
        None => bail!("which relay? Give its address with --relay; there is none on record yet"),
    };
    if identity.relay_url != relay_url && !identity.link_token.is_empty() {
        // Another relay never issued this token.
        identity.link_token = String::new();
    }
    let (mut relay, _) = RelayClient::connect(&relay_url, &identity).await?;

    let host_name = host_name();
    let id = relay
        .send(client_frame::Kind::CreateOffer(CreateOffer {
            host_name: host_name.clone(),
        }))
        .await?;
    let offer = match relay.answer_to(id, |_| {}).await? {
        relay_frame::Kind::Offer(offer) => offer,
        _ => bail!("the relay answered the offer request with something else"),
    };
    terminal.show_offer(&offer_text(&PairOffer {
        // The relay may know its public address better than the link does.
        relay_url: if offer.relay_url.is_empty() {
            relay_url.clone()
        } else {
            offer.relay_url.clone()
        },
        link_device_id: identity.device_id.clone(),
        link_static_pubkey: identity.static_public_key.clone(),
        offer_token: offer.offer_token.clone(),
        host_name,
    }));

    let shake = async {
        // A phone joined the offer.
        let peer = loop {
            let frame: RelayFrame = relay
                .recv()
                .await?
                .context("the relay closed the connection")?;
            match frame.kind {
                Some(relay_frame::Kind::PairStarted(started)) => break started.peer_device_id,
                Some(relay_frame::Kind::Error(error)) => {
                    bail!("the relay said no: {}", error.message)
                }
                _ => continue,
            }
        };

        let mut handshake = Handshake::responder(&identity.static_private_key)?;
        let first = envelope_from(&mut relay, &peer).await?;
        handshake.read(&first.handshake)?;
        let second = Packet {
            handshake: handshake.write(&[])?,
            transport: Vec::new(),
        };
        send_packet(&mut relay, &peer, &second).await?;
        let third = envelope_from(&mut relay, &peer).await?;
        let payload = handshake.read(&third.handshake)?;
        let remote_static = handshake
            .remote_static()
            .context("the phone showed no static key")?;
        let request =
            PairRequest::decode(payload.as_slice()).context("the phone sent no pair request")?;
        let device = device_from(&request, &offer.offer_token, &peer, &remote_static)?;
        let (transport, hash) = handshake.finish()?;
        anyhow::Ok((peer, device, transport, pairing_code(&hash)))
    };
    let (peer, device, mut transport, code) =
        tokio::time::timeout(Duration::from_secs(OFFER_SECS), shake)
            .await
            .context("no phone scanned the code in ten minutes; the offer has run out")??;

    let typed = terminal.ask_code(&device.name).await?;
    let typed: String = typed.chars().filter(char::is_ascii_digit).collect();
    if typed != code {
        send_result(
            &mut relay,
            &mut transport,
            &peer,
            false,
            "the code did not match",
        )
        .await?;
        bail!(
            "those are not the digits the phone is showing; nothing was paired. Run `tether-link \
             pair` again for a new code"
        );
    }

    let id = relay
        .send(client_frame::Kind::AcceptPair(AcceptPair {
            peer_device_id: peer.clone(),
        }))
        .await?;
    let paired = tokio::time::timeout(Duration::from_secs(30), relay.answer_to(id, |_| {}))
        .await
        .context("the relay did not confirm the pairing")??;
    let relay_frame::Kind::Paired(paired) = paired else {
        bail!("the relay answered the pairing with something else");
    };
    if !paired.link_token.is_empty() {
        identity.link_token = paired.link_token;
    }
    identity.relay_url = relay_url;
    store.save_identity(&identity)?;
    store.add_device(device.clone())?;
    send_result(&mut relay, &mut transport, &peer, true, "").await?;
    Ok(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> (PairRequest, Vec<u8>) {
        let static_key = vec![7u8; 32];
        let signing = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let request = PairRequest {
            offer_token: "offer-1".into(),
            device_id: "phone-1".into(),
            device_static_pubkey: static_key.clone(),
            signing_alg: SigningAlg::Ed25519 as i32,
            device_signing_pubkey: signing.verifying_key().to_bytes().to_vec(),
            device_push_pubkey: vec![3u8; 32],
            device_name: "A phone".into(),
            platform: "ios".into(),
        };
        (request, static_key)
    }

    #[test]
    fn an_offer_survives_the_trip_through_a_qr_codes_text() {
        let offer = PairOffer {
            relay_url: "wss://relay.example/v1".into(),
            link_device_id: "link_abc".into(),
            link_static_pubkey: vec![1; 32],
            offer_token: "offer-1".into(),
            host_name: "studio".into(),
        };
        let text = offer_text(&offer);
        assert!(text.starts_with("tether://pair#"));
        assert!(!text.contains('='), "no padding");
        assert_eq!(parse_offer(&format!("  {text}\n")).expect("parse"), offer);
        assert!(parse_offer("https://example.com").is_err());
        assert!(parse_offer("tether://pair#***").is_err());

        let drawn = qr(&text).expect("qr");
        assert!(drawn.lines().count() > 10);
    }

    #[test]
    fn a_pair_request_becomes_a_device_when_everything_agrees() {
        let (request, static_key) = request();
        let device = device_from(&request, "offer-1", "phone-1", &static_key).expect("device");
        assert_eq!(device.device_id, "phone-1");
        assert_eq!(device.signing_alg, "ed25519");
        assert_eq!(device.alg(), SigningAlg::Ed25519);
        assert_eq!(device.static_public_key, static_key);
    }

    #[test]
    fn a_pair_request_that_disagrees_with_the_handshake_or_the_relay_is_refused() {
        let (request, static_key) = request();
        let refused = |request: &PairRequest, token: &str, peer: &str, key: &[u8]| {
            device_from(request, token, peer, key)
                .expect_err("refused")
                .to_string()
        };
        assert!(refused(&request, "offer-2", "phone-1", &static_key).contains("another offer"));
        assert!(refused(&request, "offer-1", "phone-2", &static_key).contains("the relay calls it"));
        // The key in the request is not the key that shook hands: someone
        // is passing on another phone's request.
        assert!(refused(&request, "offer-1", "phone-1", &[8u8; 32]).contains("static key"));

        let mut no_alg = request.clone();
        no_alg.signing_alg = 0;
        assert!(refused(&no_alg, "offer-1", "phone-1", &static_key).contains("algorithm"));
        let mut bad_key = request.clone();
        bad_key.device_signing_pubkey = vec![1, 2, 3];
        assert!(refused(&bad_key, "offer-1", "phone-1", &static_key).contains("signing key"));
        let mut bad_push = request.clone();
        bad_push.device_push_pubkey = vec![1; 31];
        assert!(refused(&bad_push, "offer-1", "phone-1", &static_key).contains("push key"));
    }

    #[test]
    fn a_p256_key_is_checked_as_a_point_on_the_curve() {
        let (mut request, static_key) = request();
        request.signing_alg = SigningAlg::EcdsaP256Sha256 as i32;
        // 65 bytes that start like SEC1 and are no point.
        request.device_signing_pubkey = std::iter::once(4).chain([0xff; 64]).collect();
        assert!(device_from(&request, "offer-1", "phone-1", &static_key).is_err());
    }
}
