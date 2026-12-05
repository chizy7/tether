//! The `tetherd` binary. Everything it does is in the library.

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;

#[derive(Parser)]
#[command(
    name = "tetherd",
    version,
    about = "The Tether daemon: gRPC on a Unix socket, and a model endpoint over HTTP on the loopback address."
)]
struct Args {
    /// The Unix socket to listen on. Default: `$TETHER_SOCKET`, else
    /// `.tether/tetherd.sock`.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Exit after this many seconds with no run in progress and no event
    /// stream open. 0 never exits: the daemon stays until it is stopped.
    #[arg(long, default_value_t = tetherd::DEFAULT_IDLE.as_secs())]
    idle_secs: u64,
    /// The loopback port of the HTTP endpoint agents are pointed at in
    /// place of their provider. 0 takes any free port.
    #[arg(long, default_value_t = 0)]
    http_port: u16,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,rmcp=warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let socket = args
        .socket
        .or_else(|| std::env::var_os("TETHER_SOCKET").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(tetherd::DEFAULT_SOCKET));
    tetherd::serve_on(&socket, Duration::from_secs(args.idle_secs), args.http_port).await
}
