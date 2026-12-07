//! A push the phone can open with no session.
//!
//! A notification is opened by the app's notification extension, possibly
//! days after the phone was last connected, so the Noise transport cannot
//! cover it. Each push is a `remote.SealedPush` sealed with HPKE (RFC 9180)
//! to the push key the device gave when it paired: DHKEM(X25519,
//! HKDF-SHA256), HKDF-SHA256, ChaCha20-Poly1305, base mode. The relay sees
//! the kind and a collapse key and nothing else.
//!
//! What goes in a push is enough to show a notification and nothing to act
//! on: no nonce, so answering always starts with a live session.

use hpke::aead::ChaCha20Poly1305;
use hpke::kdf::HkdfSha256;
use hpke::kem::X25519HkdfSha256;
use hpke::{Deserializable as _, Kem as _, OpModeS, Serializable as _};
use prost::Message as _;

use crate::relay::PushKind;
use crate::remote::SealedPush;

/// The HPKE `info` of every push.
pub const INFO: &[u8] = b"tether-remote-v1/push";

/// The length of the encapsulated key every sealed push starts with.
pub const ENCAPSULATED_KEY_BYTES: usize = 32;

type PublicKey = <X25519HkdfSha256 as hpke::Kem>::PublicKey;

/// Seals `push` to a device's push key. The result is the 32-byte
/// encapsulated key followed by the ciphertext and its tag, and goes in
/// `relay.Notify.sealed`. The associated data is one byte, the `PushKind`,
/// so the relay cannot pass a payload off as another kind.
pub fn seal(push_public_key: &[u8], kind: PushKind, push: &SealedPush) -> anyhow::Result<Vec<u8>> {
    let key = PublicKey::from_bytes(push_public_key)
        .map_err(|e| anyhow::anyhow!("the device's push key is not an X25519 key: {e}"))?;
    let (encapsulated, ciphertext) =
        hpke::single_shot_seal::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
            &OpModeS::Base,
            &key,
            INFO,
            &push.encode_to_vec(),
            &[aad(kind)],
        )
        .map_err(|e| anyhow::anyhow!("cannot seal a push: {e}"))?;
    let mut sealed = encapsulated.to_bytes().to_vec();
    debug_assert_eq!(sealed.len(), ENCAPSULATED_KEY_BYTES);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// The associated data for a kind: its number in one byte.
fn aad(kind: PushKind) -> u8 {
    // The enum has five values.
    kind as i32 as u8
}

/// A new push key pair, private then public. The link never makes one for
/// itself: this is for a test's phone, and for the app's tests to compare.
pub fn generate_key() -> (Vec<u8>, Vec<u8>) {
    let (private, public) = X25519HkdfSha256::gen_keypair();
    (private.to_bytes().to_vec(), public.to_bytes().to_vec())
}

/// Opens a sealed push as the phone does. For tests.
pub fn open(push_private_key: &[u8], kind: PushKind, sealed: &[u8]) -> anyhow::Result<SealedPush> {
    use hpke::OpModeR;
    type PrivateKey = <X25519HkdfSha256 as hpke::Kem>::PrivateKey;
    type EncappedKey = <X25519HkdfSha256 as hpke::Kem>::EncappedKey;

    if sealed.len() < ENCAPSULATED_KEY_BYTES {
        anyhow::bail!("a sealed push is at least {ENCAPSULATED_KEY_BYTES} bytes");
    }
    let (encapsulated, ciphertext) = sealed.split_at(ENCAPSULATED_KEY_BYTES);
    let key = PrivateKey::from_bytes(push_private_key)
        .map_err(|e| anyhow::anyhow!("not an X25519 private key: {e}"))?;
    let encapsulated = EncappedKey::from_bytes(encapsulated)
        .map_err(|e| anyhow::anyhow!("not an encapsulated key: {e}"))?;
    let plain = hpke::single_shot_open::<ChaCha20Poly1305, HkdfSha256, X25519HkdfSha256>(
        &OpModeR::Base,
        &key,
        &encapsulated,
        INFO,
        ciphertext,
        &[aad(kind)],
    )
    .map_err(|e| anyhow::anyhow!("cannot open the push: {e}"))?;
    Ok(SealedPush::decode(plain.as_slice())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{sealed_push, AskPush};

    fn ask() -> SealedPush {
        SealedPush {
            sent_at_unix: 1_796_600_000,
            counter: 4,
            kind: Some(sealed_push::Kind::Ask(AskPush {
                run_id: "run_1".into(),
                subject_seq: 6,
                tool: "exec".into(),
                title: "Run rm -rf".into(),
                expires_at: "2026-12-07T00:10:00Z".into(),
            })),
        }
    }

    #[test]
    fn the_device_opens_what_was_sealed_to_it() {
        let (private, public) = generate_key();
        let sealed = seal(&public, PushKind::Ask, &ask()).expect("seal");
        assert_eq!(open(&private, PushKind::Ask, &sealed).expect("open"), ask());
    }

    #[test]
    fn nothing_of_the_push_is_readable_in_what_the_relay_carries() {
        let (_, public) = generate_key();
        let sealed = seal(&public, PushKind::Ask, &ask()).expect("seal");
        for word in ["run_1", "exec", "Run rm -rf"] {
            assert!(
                !sealed
                    .windows(word.len())
                    .any(|window| window == word.as_bytes()),
                "{word} is in the clear"
            );
        }
        // Sealing twice gives different bytes: nothing links two pushes.
        assert_ne!(sealed, seal(&public, PushKind::Ask, &ask()).expect("seal"));
    }

    #[test]
    fn a_push_cannot_be_relabelled_altered_or_opened_by_another_device() {
        let (private, public) = generate_key();
        let sealed = seal(&public, PushKind::Ask, &ask()).expect("seal");
        assert!(
            open(&private, PushKind::Wake, &sealed).is_err(),
            "another kind"
        );

        let mut bent = sealed.clone();
        *bent.last_mut().expect("bytes") ^= 1;
        assert!(open(&private, PushKind::Ask, &bent).is_err());

        let (other, _) = generate_key();
        assert!(open(&other, PushKind::Ask, &sealed).is_err());
        assert!(open(&private, PushKind::Ask, &sealed[..10]).is_err());
    }

    #[test]
    fn a_push_key_of_the_wrong_length_is_refused() {
        assert!(seal(&[1, 2, 3], PushKind::Ask, &ask()).is_err());
    }
}
