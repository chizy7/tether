//! The single writer task.
//!
//! One thread owns the `TraceWriter`. Everything that wants an event in the
//! trace sends it here, so events have one total order and the hash chain is
//! computed in one place. The thread flushes and exits when the last handle
//! is dropped, or when it is told to close.

use tether_trace::{NewEvent, TraceError, TraceWriter};
use tether_types::Event;
use tokio::sync::{mpsc, oneshot};

type Reply<T> = oneshot::Sender<Result<T, TraceError>>;

enum Cmd {
    Append(Box<NewEvent>, Reply<Event>),
    PutBlob(Vec<u8>, Reply<String>),
    Sync(Reply<()>),
    /// Flush, let go of the file, and only then reply.
    Close(Reply<()>),
}

#[derive(Debug, Clone)]
pub(crate) struct TraceHandle {
    tx: mpsc::Sender<Cmd>,
}

fn gone() -> TraceError {
    TraceError::Io(std::io::Error::other("trace writer task is gone"))
}

impl TraceHandle {
    pub(crate) fn spawn(mut writer: TraceWriter) -> Self {
        let (tx, mut rx) = mpsc::channel(64);
        std::thread::spawn(move || {
            let mut closing = None;
            // A failed send means the caller stopped waiting; nothing to do.
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    Cmd::Append(event, reply) => {
                        let _ = reply.send(writer.append(*event));
                    }
                    Cmd::PutBlob(data, reply) => {
                        let _ = reply.send(writer.blobs().put(&data));
                    }
                    Cmd::Sync(reply) => {
                        let _ = reply.send(writer.sync());
                    }
                    Cmd::Close(reply) => {
                        closing = Some(reply);
                        break;
                    }
                }
            }
            let synced = writer.sync();
            // The writer's lock on the trace goes with it. Whoever asked
            // for the close hears of it after that, not before.
            drop(writer);
            if let Some(reply) = closing {
                let _ = reply.send(synced);
            }
        });
        Self { tx }
    }

    async fn ask<T>(&self, cmd: impl FnOnce(Reply<T>) -> Cmd) -> Result<T, TraceError> {
        let (reply, answer) = oneshot::channel();
        self.tx.send(cmd(reply)).await.map_err(|_| gone())?;
        answer.await.map_err(|_| gone())?
    }

    pub(crate) async fn append(&self, event: NewEvent) -> Result<Event, TraceError> {
        self.ask(|reply| Cmd::Append(Box::new(event), reply)).await
    }

    pub(crate) async fn put_blob(&self, data: Vec<u8>) -> Result<String, TraceError> {
        self.ask(|reply| Cmd::PutBlob(data, reply)).await
    }

    pub(crate) async fn sync(&self) -> Result<(), TraceError> {
        self.ask(Cmd::Sync).await
    }

    /// Ends the writer. When this returns the trace is on disk and no
    /// longer held, so another writer can open it. Dropping the last
    /// handle ends the writer too, but some time later.
    pub(crate) async fn close(&self) -> Result<(), TraceError> {
        self.ask(Cmd::Close).await
    }
}
