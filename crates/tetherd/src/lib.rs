//! `tetherd`: the daemon agents talk to. It holds the runs.
//!
//! One gRPC service on a Unix socket, defined in `proto/tether.proto`: an
//! agent in any language keeps its own loop and calls `Complete` and
//! `CallTool` in place of its provider SDK and its tool dispatch.
//!
//! And an HTTP endpoint on the loopback address, for an agent that cannot
//! be changed that far: it is given the daemon as its provider's base URL
//! and a run's token as its API key, and its model calls are recorded on
//! their way through. See [`endpoint`](crate::endpoint).
//!
//! The daemon is started on demand and stops by itself: once it has had no
//! run in progress and no event stream open for the idle period, it exits
//! and removes its socket.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use hyper_util::rt::TokioIo;
use tokio::net::{UnixListener, UnixStream};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Server, Uri};

mod endpoint;
mod service;

/// The generated service and message types.
pub mod proto {
    tonic::include_proto!("tether.v1");
}

use proto::tether_client::TetherClient;
use proto::tether_server::TetherServer;

/// Where the daemon listens when nothing says otherwise.
pub const DEFAULT_SOCKET: &str = ".tether/tetherd.sock";

/// How long the daemon stays up with nothing to do.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(10);

/// Serve on `socket` until the daemon has been idle for `idle`, with the
/// HTTP endpoint on any free port. See [`serve_on`].
pub async fn serve(socket: &Path, idle: Duration) -> anyhow::Result<()> {
    serve_on(socket, idle, 0).await
}

/// Serve on `socket` until the daemon has been idle for `idle`, with the
/// HTTP endpoint on `http_port` of the loopback address; 0 takes any free
/// port. Each run is told the address when it is created.
///
/// Returns at once, without error, if a daemon is already serving there. A
/// socket file nobody answers is a leftover and is replaced. The socket is
/// readable and writable by its owner only: whoever can reach it can run
/// tools as this user. The HTTP endpoint is open to this machine and
/// answers only a request that carries a run's token.
pub async fn serve_on(socket: &Path, idle: Duration, http_port: u16) -> anyhow::Result<()> {
    /// `sun_path` holds 104 bytes on macOS and 108 on Linux, with a NUL.
    const MAX_SOCKET_PATH: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

    if let Some(dir) = socket.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // The system's limit on a socket path is short, and its own error for
    // going over it says nothing a person can act on.
    let length = socket.as_os_str().len();
    if length > MAX_SOCKET_PATH {
        anyhow::bail!(
            "the socket path is {length} bytes and the system allows {MAX_SOCKET_PATH}: {}\n\
             Set TETHER_SOCKET (or the SDK's `socket` argument) to a shorter path, such as one under /tmp",
            socket.display()
        );
    }
    if let Ok(meta) = std::fs::symlink_metadata(socket) {
        // Only ever remove a socket. Anything else at this path is somebody's
        // file, there by mistake or by malice, and stays.
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if !meta.file_type().is_socket() {
                anyhow::bail!(
                    "{} exists and is not a socket; not replacing it",
                    socket.display()
                );
            }
        }
        let _ = meta;
        if UnixStream::connect(socket).await.is_ok() {
            tracing::info!("a daemon is already serving {}", socket.display());
            return Ok(());
        }
        std::fs::remove_file(socket)
            .with_context(|| format!("removing the stale socket {}", socket.display()))?;
    }
    // Never any address but the loopback one: a request here spends the
    // provider key this daemon holds.
    let http = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, http_port))
        .await
        .with_context(|| format!("binding the HTTP endpoint to 127.0.0.1:{http_port}"))?;
    let endpoint = format!("http://{}", http.local_addr()?);
    let bound = UnixListener::bind(socket);
    let listener = bound.with_context(|| format!("binding {}", socket.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    }

    tracing::info!("model endpoint on {endpoint}");
    let daemon = service::Daemon::new(Some(endpoint));
    let idle_for = daemon.idle_for(idle);
    let http = tokio::spawn({
        let router = endpoint::router(daemon.clone());
        async move {
            if let Err(e) = axum::serve(http, router).await {
                tracing::error!("the HTTP endpoint stopped: {e}");
            }
        }
    });
    let served = Server::builder()
        .add_service(TetherServer::new(daemon))
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), idle_for)
        .await;
    // The two stop together: a run cannot be created without the socket.
    http.abort();
    let _ = std::fs::remove_file(socket);
    served.context("serving")
}

/// Connect to the daemon on `socket`.
pub async fn connect(socket: &Path) -> anyhow::Result<TetherClient<Channel>> {
    let path = socket.to_path_buf();
    // The address is never used: the connector below dials the socket.
    let channel = Endpoint::try_from("http://[::]:50051")?
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let path = path.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(path).await?)) }
        }))
        .await
        .with_context(|| format!("connecting to {}", socket.display()))?;
    Ok(TetherClient::new(channel))
}
