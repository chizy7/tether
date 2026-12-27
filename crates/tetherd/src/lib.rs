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
//! and removes its socket. With an idle period of zero it never does, and
//! stays until it is stopped.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use hyper_util::rt::TokioIo;
use tokio::net::{UnixListener, UnixStream};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Server, Uri};

mod endpoint;
mod service;
mod summary;
pub mod unattended;

/// The generated service and message types.
pub mod proto {
    tonic::include_proto!("tether.v1");
}

use proto::tether_client::TetherClient;
use proto::tether_server::TetherServer;

/// The metadata key a call about a run carries that run's token under.
pub const RUN_TOKEN: &str = "x-tether-run";

/// The metadata key `Answer` carries the run's answer token under.
pub const ANSWER_TOKEN: &str = "x-tether-answer";

/// The metadata key a call carries the operator credential under.
pub const OPERATOR_TOKEN: &str = "x-tether-operator";

/// The file the daemon writes the operator credential to, in its own
/// directory, beside its socket. Each daemon makes its own and removes it
/// when it exits. It is written just after the socket is bound, and a
/// daemon that was killed leaves its file behind until the next replaces
/// it, so a caller refused as unauthenticated reads the file again.
pub const OPERATOR_FILE: &str = "operator.token";

/// `message` as a call by the operator, carrying the credential read from
/// the daemon's [`OPERATOR_FILE`].
pub fn as_operator<T>(message: T, operator_token: &str) -> tonic::Request<T> {
    carrying(message, OPERATOR_TOKEN, operator_token.trim())
}

/// `message` as a call about a run, carrying that run's token.
pub fn for_run<T>(message: T, token: &str) -> tonic::Request<T> {
    carrying(message, RUN_TOKEN, token)
}

/// `message` as an answer to one of a run's asks, carrying that run's
/// answer token.
pub fn answering<T>(message: T, answer_token: &str) -> tonic::Request<T> {
    carrying(message, ANSWER_TOKEN, answer_token)
}

fn carrying<T>(message: T, key: &'static str, secret: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    // A secret that is not header text is not one the daemon made, and a
    // call without it is refused there.
    if let Ok(secret) = secret.parse() {
        request.metadata_mut().insert(key, secret);
    }
    request
}

/// Where the daemon listens when nothing says otherwise.
pub const DEFAULT_SOCKET: &str = ".tether/tetherd.sock";

/// Longest socket path in bytes. `sun_path` holds 104 bytes on macOS and
/// 108 on Linux, including the terminating NUL.
pub const MAX_SOCKET_PATH: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

/// How long the daemon stays up with nothing to do.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(10);

/// Create `dir`, and any directory above it that is missing, for this user
/// alone: mode 0700. The daemon's directory holds its socket and the traces
/// of its runs, and a trace holds whatever a tool read. A directory that is
/// already there is left as it is; it is its owner's to decide.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Write `secret` to `path` so that nobody but this user can read it at any
/// moment: made under another name with mode 0600, then given its name,
/// replacing what a daemon before this one left there.
fn write_private(path: &Path, secret: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut nonce = [0u8; 4];
    getrandom::fill(&mut nonce).map_err(|e| std::io::Error::other(e.to_string()))?;
    let nonce: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let making = path.with_extension(format!("token.{nonce}"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&making)
        .and_then(|mut file| writeln!(file, "{secret}"))
        .and_then(|()| std::fs::rename(&making, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&making);
    }
    written
}

/// Bind a Unix socket at `socket` that no other user can connect to at any
/// moment of its making.
///
/// A socket is created with the mode the umask gives it, and can only be
/// closed to others afterwards. So it is not made where it will be used: it
/// is bound inside a new directory only this user can enter, set to mode
/// 0600 there, and then given its name in place. The process umask is left
/// alone, since it belongs to every thread.
///
/// The name is given with a hard link, which fails if something has the
/// name already, where a rename would replace it. Two daemons started at
/// once for the same socket therefore cannot both come up.
fn bind_closed(socket: &Path) -> anyhow::Result<UnixListener> {
    let parent = match socket.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        Some(parent) => parent,
        None => Path::new("."),
    };
    let mut nonce = [0u8; 4];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let nonce: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    let private = parent.join(format!(".{nonce}"));
    let inside = private.join("s");
    // The system's limit on a socket path is short, and its own error for
    // going over it says nothing a person can act on. Both the name and the
    // place the socket is made have to fit.
    let length = socket.as_os_str().len().max(inside.as_os_str().len());
    if length > MAX_SOCKET_PATH {
        anyhow::bail!(
            "the socket path is {length} bytes and the system allows {MAX_SOCKET_PATH}: {}\n\
             Set TETHER_SOCKET (or the SDK's `socket` argument) to a shorter path, such as one under /tmp",
            socket.display()
        );
    }

    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&private)
        .with_context(|| format!("creating {}", private.display()))?;
    let made = (|| -> anyhow::Result<UnixListener> {
        let listener =
            UnixListener::bind(&inside).with_context(|| format!("binding {}", inside.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(0o600))?;
        }
        match std::fs::hard_link(&inside, socket) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(e).with_context(|| format!("binding {}", socket.display()));
            }
            // A filesystem that will not link a socket. A rename gives the
            // name as well, without the check that nothing has it.
            Err(_) => std::fs::rename(&inside, socket)
                .with_context(|| format!("binding {}", socket.display()))?,
        }
        Ok(listener)
    })();
    // The socket has its name, or there is none. Either way the place it
    // was made is done with.
    let _ = std::fs::remove_file(&inside);
    let _ = std::fs::remove_dir(&private);
    made
}

/// Serve on `socket` until the daemon has been idle for `idle`, with the
/// HTTP endpoint on any free port. See [`serve_on`].
pub async fn serve(socket: &Path, idle: Duration) -> anyhow::Result<()> {
    serve_on(socket, idle, 0).await
}

/// Serve on `socket` until the daemon has been idle for `idle`, with the
/// HTTP endpoint on `http_port` of the loopback address; 0 takes any free
/// port. Each run is told the address when it is created. An `idle` of zero
/// is no idle period: the daemon serves until it is stopped.
///
/// Returns at once, without error, if a daemon is already serving there. A
/// socket file nobody answers is a leftover and is replaced. The socket is
/// readable and writable by its owner only, from the moment it exists:
/// whoever can reach it can start runs as this user. Its directory is made
/// for its owner only as well, if it is not there yet. The HTTP endpoint is
/// open to this machine and answers only a request that carries a run's
/// token.
pub async fn serve_on(socket: &Path, idle: Duration, http_port: u16) -> anyhow::Result<()> {
    if let Some(dir) = socket.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        create_private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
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
    let listener = bind_closed(socket)?;

    tracing::info!("model endpoint on {endpoint}");
    let dir = match socket.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        Some(dir) => dir.to_path_buf(),
        None => std::path::PathBuf::from("."),
    };
    // After the socket is this daemon's, so a second daemon that yields to
    // the first never replaces the credential the first is checking.
    let operator = service::new_token().map_err(|e| anyhow::anyhow!("{}", e.message()))?;
    let operator_file = dir.join(OPERATOR_FILE);
    write_private(&operator_file, &operator)
        .with_context(|| format!("writing {}", operator_file.display()))?;
    let daemon = service::Daemon::new(Some(endpoint), socket.to_path_buf(), dir, operator);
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
    // It opened nothing but this daemon.
    let _ = std::fs::remove_file(&operator_file);
    served.context("serving")
}

/// Connect to the daemon on `socket`.
pub async fn connect(socket: &Path) -> anyhow::Result<TetherClient<Channel>> {
    Ok(TetherClient::new(channel(socket).await?))
}

/// A connection to the daemon on `socket`, for a client of the caller's
/// own making.
pub async fn channel(socket: &Path) -> anyhow::Result<Channel> {
    let path = socket.to_path_buf();
    // The address is never used: the connector below dials the socket.
    let channel = Endpoint::try_from("http://[::]:50051")?
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let path = path.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(path).await?)) }
        }))
        .await
        .with_context(|| format!("connecting to {}", socket.display()))?;
    Ok(channel)
}
