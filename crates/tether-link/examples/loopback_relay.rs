//! A relay to try the link and a phone app against on one machine.
//!
//! ```sh
//! cargo run -p tether-link --example loopback_relay
//! ```
//!
//! It is the relay the link's own tests use (`tests/relay_stub.rs`),
//! listening where you say. It speaks `relay.proto` and routes between a
//! paired link and phone, and that is all: no TLS, no accounts, nothing
//! kept when it stops, and no push ever leaves it. A `Notify` is printed
//! instead of sent. It is not a relay to run for anyone.
//!
//! With it running, in a project:
//!
//! ```sh
//! tether-link pair --relay ws://127.0.0.1:8787
//! TETHER_IDLE_SECS=0 tether run --policy tether.toml -- python agent.py
//! tether-link serve
//! ```
//!
//! An app in the iOS simulator reaches `127.0.0.1` as the Mac does. For a
//! phone on the same network, listen on every interface and give the
//! address the phone is to use, which goes in the QR code:
//!
//! ```sh
//! cargo run -p tether-link --example loopback_relay -- \
//!     --listen 0.0.0.0:8787 --url ws://192.168.1.20:8787
//! ```
//!
//! It does check a phone's token, as `relay.proto` says a relay does: a
//! phone is refused without one of 43 to 128 characters, and from its
//! first pairing to the end of its last its device id is let in only with
//! the token it paired with.
//!
//! To see what a client does with a relay of another protocol version,
//! `--protocol-version 1.0.0` makes it one: it refuses every client of
//! this version with `UNSUPPORTED_VERSION`. With `--no-version-check` as
//! well it lets them in and answers hello with that version, which is for
//! the client's own check of the answer.

#[path = "../tests/relay_stub.rs"]
mod relay_stub;

use clap::Parser;

#[derive(Parser)]
#[command(
    about = "A relay for trying tether-link and a phone app on one machine. For testing only."
)]
struct Args {
    /// The address to listen on.
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: String,
    /// The address a phone is to use, which goes in every pairing code.
    /// Default: `ws://` and the address listened on.
    #[arg(long)]
    url: Option<String>,
    /// The relay protocol version to say this relay speaks. A client whose
    /// version has another first number is refused with
    /// `UNSUPPORTED_VERSION`.
    #[arg(long, default_value = tether_link::relay::PROTOCOL_VERSION)]
    protocol_version: String,
    /// Let a client of any version in, as a relay that does not check
    /// would. With `--protocol-version`, for trying a client's own check
    /// of the version the relay answers hello with.
    #[arg(long)]
    no_version_check: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let options = relay_stub::Options {
        listen: args.listen.clone(),
        url: args.url,
        verbose: true,
        version: args.protocol_version.clone(),
        check_version: !args.no_version_check,
    };
    let relay = relay_stub::Relay::start_with(options)
        .await
        .map_err(|e| anyhow::anyhow!("cannot listen on {}: {e}", args.listen))?;
    eprintln!(
        "relay: listening, for testing only. Phones are told {}",
        relay.url
    );
    eprintln!(
        "relay: speaking relay protocol {}{}",
        args.protocol_version,
        if args.no_version_check {
            ", and letting any version in"
        } else {
            ""
        }
    );
    eprintln!("relay: pair with  tether-link pair --relay {}", relay.url);
    eprintln!("relay: nothing is kept: stop this and every pairing made through it is gone");
    tokio::signal::ctrl_c().await?;
    Ok(())
}
