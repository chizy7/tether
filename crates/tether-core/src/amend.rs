//! Changing a run's budget while it is going.
//!
//! An amend comes from the person operating the run, never from the agent.
//! It is handed to the run through [`Amends`] and applied at the run's next
//! event boundary, as a halt is: before its next call, or while it waits on
//! an ask. The run records it as a `tool.call` on the `tether` server, the
//! `policy.decision` on that call, a `budget.amend` if policy allowed it, a
//! `tool.result` and a `budget.tick`, and the limit holds from there on.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tether_policy::budget::Field;
use tokio::sync::oneshot;

use crate::ask::AnswerDetail;

/// One limit to change, and who is changing it.
#[derive(Debug, Clone, PartialEq)]
pub struct Amend {
    pub field: Field,
    /// The new limit, written as the policy file would write it.
    pub to: serde_json::Number,
    /// Who asked: `operator`, or `link:<device>`.
    pub by: String,
    /// The device and its signature, if a paired device asked, and what
    /// the person wrote. Recorded as given.
    pub detail: AnswerDetail,
}

impl Amend {
    /// An amend of the limit called `field` to `to`, or why there is no
    /// such amend: a name that is no limit, or a value the limit cannot
    /// have.
    pub fn new(field: &str, to: f64, by: String, detail: AnswerDetail) -> Result<Self, String> {
        let Some(field) = Field::parse(field) else {
            let known: Vec<_> = Field::ALL.iter().map(|field| field.name()).collect();
            return Err(format!(
                "{field:?} is not a budget: it is one of {}",
                known.join(", ")
            ));
        };
        Ok(Self {
            field,
            to: field.limit_from(to)?,
            by,
            detail,
        })
    }
}

/// How an amend came out. Either way it is in the trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Amended {
    /// `seq` of the `tool.call` that records the amend.
    pub seq: u64,
    pub allowed: bool,
    /// The rule that decided; `None` when no rule matched.
    pub rule: Option<String>,
    /// Why not, for an amend that was refused. Empty for one allowed.
    pub reason: String,
}

type Waiting = (Amend, oneshot::Sender<Amended>);

#[derive(Default)]
struct Inner {
    waiting: VecDeque<Waiting>,
    /// The run is over: nothing more will be applied.
    closed: bool,
}

/// The amends waiting for a run. Cheap to clone; every clone is the same
/// queue. Whoever holds one posts; the run takes them at its boundaries.
#[derive(Clone, Default)]
pub struct Amends {
    inner: Arc<Mutex<Inner>>,
}

impl Amends {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hand the run an amend. The receiver gets how it came out once the
    /// run has recorded it, and an error if the run ended first.
    pub fn post(&self, amend: Amend) -> oneshot::Receiver<Amended> {
        let (tx, rx) = oneshot::channel();
        let mut inner = self.lock();
        // Dropped at once for a run that is over, which the receiver sees.
        if !inner.closed {
            inner.waiting.push_back((amend, tx));
        }
        rx
    }

    pub(crate) fn next(&self) -> Option<Waiting> {
        self.lock().waiting.pop_front()
    }

    /// The run is over. Whoever is waiting is told, by their sender going.
    pub(crate) fn close(&self) {
        let mut inner = self.lock();
        inner.closed = true;
        inner.waiting.clear();
    }
}

/// A run's own hold on its queue, which closes it when the run goes.
pub(crate) struct Held(pub(crate) Amends);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.close();
    }
}
