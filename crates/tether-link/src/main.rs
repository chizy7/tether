//! `tether-link`: pair a phone, then serve it.

use std::io::Write as _;
use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tether_link::pair::{self, Terminal};
use tether_link::serve::{serve, ServeOptions};
use tether_link::store::{default_dir, Store};

#[derive(Parser)]
#[command(
    name = "tether-link",
    version,
    about = "Watch and answer Tether runs from a paired phone.",
    long_about = "Watch and answer Tether runs from a paired phone.\n\n\
        The link runs beside the daemon and dials out to a relay, which passes \
        encrypted frames between it and the phone and reads none of them. A phone \
        can watch runs, answer the asks a policy raised, halt a run and resume a \
        halted one. It cannot change a policy, and nothing it sends becomes a \
        command line."
)]
struct Cli {
    /// Where the link keeps its identity and its paired devices. Default:
    /// `$TETHER_LINK_DIR`, else `~/.config/tether-link`.
    #[arg(long, global = true, value_name = "DIR")]
    config_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve paired phones until stopped. Run it in each project you want to
    /// reach, or name the projects.
    Serve {
        /// The relay's address, `ws://` or `wss://`. Default: the relay the
        /// link was paired through.
        #[arg(long, value_name = "URL")]
        relay: Option<String>,
        /// A project directory, the one holding `.tether`. Repeat for more.
        /// Default: the current directory.
        #[arg(long = "project", value_name = "DIR")]
        projects: Vec<PathBuf>,
    },
    /// Pair a phone: shows a QR code to scan, then asks for the six digits
    /// the phone shows. Stop `tether-link serve` first if it is running.
    Pair {
        /// The relay's address, `ws://` or `wss://`. Needed the first time.
        #[arg(long, value_name = "URL")]
        relay: Option<String>,
    },
    /// List the paired devices, or revoke one.
    Devices {
        #[command(subcommand)]
        cmd: Option<DevicesCmd>,
    },
}

#[derive(Subcommand)]
enum DevicesCmd {
    /// Unpair a device. A running `serve` drops it within a second.
    Revoke {
        /// The device's id, as `tether-link devices` lists it.
        device_id: String,
    },
}

/// The person at the terminal.
struct Stdio;

impl Terminal for Stdio {
    fn show_offer(&mut self, text: &str) {
        match pair::qr(text) {
            Ok(code) => println!("{code}"),
            Err(e) => eprintln!("tether-link: {e:#}"),
        }
        println!("Scan this with the Tether app, or paste this into it:\n");
        println!("{text}\n");
        println!("The code is good for ten minutes. Waiting for a phone...");
    }

    async fn ask_code(&mut self, device_name: &str) -> anyhow::Result<String> {
        print!("\"{device_name}\" is showing six digits. Type them here: ");
        std::io::stdout().flush()?;
        tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .context("cannot read the digits")?;
            anyhow::Ok(line)
        })
        .await?
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let dir = match cli.config_dir {
        Some(dir) => dir,
        None => default_dir()?,
    };
    let store = Store::open(dir)?;
    match cli.cmd {
        Cmd::Serve { relay, projects } => {
            let options = ServeOptions {
                relay_url: relay,
                projects,
                ..ServeOptions::default()
            };
            tokio::select! {
                result = serve(store, options, |line| println!("tether-link: {line}")) => result,
                _ = tokio::signal::ctrl_c() => Ok(()),
            }
        }
        Cmd::Pair { relay } => {
            let device = pair::pair(&store, relay.as_deref(), &mut Stdio).await?;
            println!(
                "Paired \"{}\" ({}). Start `tether-link serve` to let it in.",
                device.name, device.device_id
            );
            Ok(())
        }
        Cmd::Devices { cmd: None } => {
            let devices = store.devices()?;
            if devices.is_empty() {
                println!("No device is paired. `tether-link pair` pairs one.");
            }
            let unpaired = store.unpaired()?;
            for device in devices {
                // The relay said so; the record and its keys are kept.
                let gone = match unpaired.get(&device.device_id) {
                    Some(mark) => format!("  unpaired {}", mark.noticed_at),
                    None => String::new(),
                };
                println!(
                    "{}  {}  {}  {}  paired {}{gone}",
                    device.device_id,
                    device.name,
                    device.platform,
                    device.signing_alg,
                    device.paired_at
                );
            }
            if !unpaired.is_empty() {
                println!(
                    "\nA device marked unpaired is not paired at the relay and cannot reach \
                     this link. The mark comes off if the relay lists it again. Otherwise \
                     pair it again with `tether-link pair`, or remove it with \
                     `tether-link devices revoke <id>`."
                );
            }
            Ok(())
        }
        Cmd::Devices {
            cmd: Some(DevicesCmd::Revoke { device_id }),
        } => {
            if !store.revoke(&device_id)? {
                anyhow::bail!("no paired device has the id {device_id}");
            }
            println!("Revoked {device_id}. It can no longer reach this link.");
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(e) = run(Cli::parse()).await {
        eprintln!("tether-link: {e:#}");
        std::process::exit(1);
    }
}
