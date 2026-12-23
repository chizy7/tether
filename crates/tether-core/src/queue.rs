//! What the person operating a run has asked of it and the run has not
//! yet done: a budget amend, a steering note.
//!
//! Each is handed to the run through a [`Queue`] and taken at the run's
//! next event boundary, as a halt is. Whoever posted is told how it came
//! out once the run has recorded it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::oneshot;

struct Inner<T, R> {
    waiting: VecDeque<(T, oneshot::Sender<R>)>,
    /// The run is over: nothing more will be taken.
    closed: bool,
}

/// Things of one kind waiting for a run. Cheap to clone; every clone is
/// the same queue. Whoever holds one posts; the run takes at its
/// boundaries.
pub struct Queue<T, R> {
    inner: Arc<Mutex<Inner<T, R>>>,
}

impl<T, R> Clone for Queue<T, R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T, R> Default for Queue<T, R> {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                waiting: VecDeque::new(),
                closed: false,
            })),
        }
    }
}

impl<T, R> Queue<T, R> {
    fn lock(&self) -> MutexGuard<'_, Inner<T, R>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hand the run one. The receiver gets how it came out once the run
    /// has recorded it, and an error if the run ended first.
    pub fn post(&self, item: T) -> oneshot::Receiver<R> {
        let (tx, rx) = oneshot::channel();
        let mut inner = self.lock();
        // Dropped at once for a run that is over, which the receiver sees.
        if !inner.closed {
            inner.waiting.push_back((item, tx));
        }
        rx
    }

    pub(crate) fn next(&self) -> Option<(T, oneshot::Sender<R>)> {
        self.lock().waiting.pop_front()
    }

    /// The run is over. Whoever is waiting is told, by their sender going.
    pub(crate) fn close(&self) {
        let mut inner = self.lock();
        inner.closed = true;
        inner.waiting.clear();
    }
}

/// A run's own hold on a queue, which closes it when the run goes.
pub(crate) struct Held<T, R>(pub(crate) Queue<T, R>);

impl<T, R> Drop for Held<T, R> {
    fn drop(&mut self) {
        self.0.close();
    }
}
