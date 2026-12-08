//! The link's connection to a relay over `wss://`.
//!
//! Every other test reaches the relay stub over plain `ws://`, and a real
//! relay is reached over TLS. Here the stub sits behind a TLS listener
//! with a certificate made for the test, and the link's own client
//! connects to it: once trusting that certificate, to show the whole path
//! works, and once as it ships, to show it refuses a relay whose
//! certificate no public authority signed.

#[path = "relay_stub.rs"]
mod relay_stub;

use std::sync::Arc;

use relay_stub::Relay;
use tether_link::relay::{client_frame, relay_frame, CreateOffer};
use tether_link::relay_client::RelayClient;
use tether_link::store::Store;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::Connector;

/// The relay stub behind TLS: its `wss://` address, and the certificate it
/// shows, which nothing trusts unless told to.
struct TlsRelay {
    url: String,
    certificate: CertificateDer<'static>,
    relay: Relay,
}

impl TlsRelay {
    async fn start() -> Self {
        let relay = Relay::start().await;
        let plain = relay
            .url
            .strip_prefix("ws://")
            .expect("the stub listens on ws://")
            .to_owned();

        let made = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])
            .expect("a certificate");
        let certificate = made.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()));
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.clone()], key)
            .expect("a server configuration");
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let plain = plain.clone();
                tokio::spawn(async move {
                    // TLS ends here; what is inside goes to the stub as it is.
                    let Ok(mut secure) = acceptor.accept(stream).await else {
                        return;
                    };
                    let Ok(mut inner) = TcpStream::connect(&plain).await else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut secure, &mut inner).await;
                });
            }
        });
        Self {
            url: format!("wss://localhost:{port}"),
            certificate,
            relay,
        }
    }

    /// TLS that trusts this relay's certificate and nothing else.
    fn trusting(&self) -> Connector {
        let mut roots = RootCertStore::empty();
        roots.add(self.certificate.clone()).expect("a root");
        let config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Connector::Rustls(Arc::new(config))
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("a directory");
    let store = Store::open(dir.path()).expect("a store");
    (dir, store)
}

#[tokio::test]
async fn the_link_says_hello_and_is_answered_over_wss() {
    let tls = TlsRelay::start().await;
    let (_dir, store) = store();
    let identity = store.identity_or_new().expect("an identity");

    let (mut client, ack) = RelayClient::connect_with(&tls.url, &identity, Some(tls.trusting()))
        .await
        .expect("hello over TLS");
    assert_eq!(ack.protocol_version, tether_link::relay::PROTOCOL_VERSION);
    assert!(tls.relay.is_online(&identity.device_id));

    // And a request after it, both ways through the same connection.
    let id = client
        .send(client_frame::Kind::CreateOffer(CreateOffer::default()))
        .await
        .expect("send");
    let answer = client.answer_to(id, |_| {}).await.expect("an answer");
    let relay_frame::Kind::Offer(offer) = answer else {
        panic!("{answer:?}");
    };
    assert!(!offer.offer_token.is_empty());
}

#[tokio::test]
async fn a_relay_whose_certificate_no_authority_signed_is_refused() {
    // The link as it ships: its own list of public authorities, in which a
    // certificate made a moment ago is not. This is also the path that
    // builds the link's TLS from nothing, so it shows that it can.
    let tls = TlsRelay::start().await;
    let (_dir, store) = store();
    let identity = store.identity_or_new().expect("an identity");

    let refused = match RelayClient::connect(&tls.url, &identity).await {
        Ok(_) => panic!("the link trusted a certificate it had no reason to"),
        Err(refused) => format!("{refused:#}"),
    };
    assert!(refused.contains(&tls.url), "{refused}");
    assert!(
        refused.to_lowercase().contains("certificate"),
        "refused for another reason: {refused}"
    );
    assert!(!tls.relay.is_online(&identity.device_id));
}

#[tokio::test]
async fn a_certificate_for_another_name_is_refused_even_when_trusted() {
    // The certificate is for `localhost`. Reached by address, the same
    // relay is not the one it names.
    let tls = TlsRelay::start().await;
    let (_dir, store) = store();
    let identity = store.identity_or_new().expect("an identity");
    let by_address = tls.url.replace("localhost", "127.0.0.1");

    let refused = RelayClient::connect_with(&by_address, &identity, Some(tls.trusting())).await;
    assert!(refused.is_err());
    assert!(!tls.relay.is_online(&identity.device_id));
}
