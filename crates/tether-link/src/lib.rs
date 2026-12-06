//! The bridge between Tether and a phone.
//!
//! A phone app watches runs, answers asks and resumes halted runs through
//! this crate, which runs beside the daemon and reaches the phone through a
//! relay. The design is `docs/REMOTE.md`.
//!
//! So far this is the two protocols and nothing else: the message types of
//! `proto/remote.proto` (phone to link, end-to-end encrypted) and
//! `proto/relay.proto` (phone and link to the relay). The `.proto` files are
//! the contract a phone app is built against, and each is the text of its
//! block in `docs/REMOTE.md`.

/// `proto/remote.proto`: what a phone and the link say to each other.
pub mod remote {
    include!(concat!(env!("OUT_DIR"), "/tether.remote.v1.rs"));

    /// The version of `remote.proto` this crate was built from, as sent in
    /// `Hello` and `HelloAck`.
    pub const PROTOCOL_VERSION: &str = "0.2.0";
}

/// `proto/relay.proto`: what a phone or the link says to the relay.
pub mod relay {
    include!(concat!(env!("OUT_DIR"), "/tether.relay.v1.rs"));

    /// The version of `relay.proto` this crate was built from, as sent in
    /// `RelayHello` and `RelayHelloAck`.
    pub const PROTOCOL_VERSION: &str = "0.1.0";
}
