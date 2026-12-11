//! The bridge between Tether and a phone.
//!
//! A phone app watches runs, answers asks and resumes halted runs through
//! this crate, which runs beside the daemon and reaches the phone through a
//! relay. The design is `docs/REMOTE.md`.
//!
//! So far this is the half with no network in it:
//!
//! - [`remote`] and [`relay`]: the message types of `proto/remote.proto`
//!   (phone to link, end-to-end encrypted) and `proto/relay.proto` (phone
//!   and link to the relay). The `.proto` files are the contract a phone app
//!   is built against, and each is the text of its block in
//!   `docs/REMOTE.md`.
//! - [`summarize`]: a trace as the phone sees it, one summary per step.
//! - [`blast`]: what a tool call would touch, for the person asked to
//!   approve it.
//! - [`signing`]: the bytes a phone signs and the check of its signature.
//!
//! Summaries, blast radii and markers are derived from the trace and never
//! written to it. They are hints for a person reading a small screen; the
//! policy decided the call, and the trace is the record.

pub mod asks;
pub mod blast;
mod classify;
pub mod daemon;
pub mod pair;
pub mod push;
pub mod relay_client;
pub mod serve;
pub mod session;
pub mod signing;
pub mod store;
pub mod summarize;

/// `proto/remote.proto`: what a phone and the link say to each other.
pub mod remote {
    include!(concat!(env!("OUT_DIR"), "/tether.remote.v1.rs"));

    /// The version of `remote.proto` this crate was built from, as sent in
    /// `Hello` and `HelloAck`.
    pub const PROTOCOL_VERSION: &str = "0.2.1";
}

/// `proto/relay.proto`: what a phone or the link says to the relay.
pub mod relay {
    include!(concat!(env!("OUT_DIR"), "/tether.relay.v1.rs"));

    /// The version of `relay.proto` this crate was built from, as sent in
    /// `RelayHello` and `RelayHelloAck`.
    pub const PROTOCOL_VERSION: &str = "0.2.0";

    /// The first number of a version, which is all that is ever compared:
    /// two versions with the same one are compatible, since a break is a
    /// new package. `None` for what is not a version.
    pub fn major(version: &str) -> Option<&str> {
        version
            .split('.')
            .next()
            .filter(|first| !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()))
    }
}
