//! Reading a trace that is a fork of another.
//!
//! A fork is a run that starts where another run was at the end of a
//! chosen step. Its trace is a trace like any other, numbered from 0 with
//! its own hash chain, and it holds only what the fork did. What came
//! before is the parent's, and the fork carries it by reference: its
//! `run.created` names the parent run, the `seq` of the last event it
//! keeps, and the parent's chain hash at that `seq`.
//!
//! ```text
//! run_1.jsonl   seq 0 ..= 19 ........ 34        the parent, whole
//! run_2.jsonl   run.created { parent: { run_id: "run_1", step: 2,
//!                                       seq: 19, hash: "blake3:..." } }
//!               run.state running "forked", ...
//! ```
//!
//! The parent's trace is looked for beside the fork's, as
//! `<run_id>.jsonl`. Because the hash is inside the fork's first event,
//! the fork's own chain covers it: a parent that was changed anywhere up
//! to `seq` no longer has that hash there, and the fork does not verify.
//! A parent may itself be a fork; the references are followed to the run
//! that is none.

use std::path::{Path, PathBuf};

use tether_types::{Event, EventType, ForkParent};

use crate::{BlobStore, Result, TraceError, TraceReader};

/// The reason on the `run.state` that starts a fork.
pub const FORKED: &str = "forked";

/// How many parents deep a fork may be. A reference cannot loop, since a
/// trace would have to hold a hash of itself, so this only bounds the work
/// a made-up trace can ask for.
const MAX_DEPTH: usize = 64;

/// What a `run.created` has as its `parent`, whatever its `mode`.
fn named_by(created: &Event) -> Option<ForkParent> {
    match &created.body {
        EventType::RunCreated(data) => serde_json::from_value(data.get("parent")?.clone()).ok(),
        _ => None,
    }
}

/// The parent a `run.created` names, if the run is a fork: a `parent` with
/// no `mode`, whose events the run carries by reference. A `parent` with a
/// `mode` names no events of this run's, and is not one.
pub fn parent_of(created: &Event) -> Option<ForkParent> {
    named_by(created).filter(ForkParent::by_reference)
}

/// The recording a `run.created` names, if the run is a rerun: a `parent`
/// whose `mode` is `rerun`. Such a trace is complete on its own, and the
/// recording is never opened to read it.
pub fn rerun_of(created: &Event) -> Option<ForkParent> {
    named_by(created).filter(|parent| parent.mode.as_deref() == Some(tether_types::RERUN))
}

/// Whether `run_id` can be the name of a trace beside another: a plain
/// name, and never a path to somewhere else.
pub fn is_plain_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Where the trace of `parent` is, for the fork at `child`: beside it.
pub fn parent_trace(child: &Path, parent: &ForkParent) -> Result<PathBuf> {
    if !is_plain_run_id(&parent.run_id) {
        return Err(TraceError::Malformed {
            line: 1,
            reason: format!("the parent run id {:?} is not a plain name", parent.run_id),
        });
    }
    Ok(child.with_file_name(format!("{}.jsonl", parent.run_id)))
}

/// One ancestor's part of a fork's history: the events the fork keeps of
/// it, which are the first `parent.seq + 1` of its trace.
#[derive(Debug, Clone)]
pub struct Inherited {
    /// The ancestor's trace.
    pub trace: PathBuf,
    /// The reference that names it.
    pub parent: ForkParent,
    pub events: Vec<Event>,
}

/// The events of the trace at `trace` that `parent` refers to, checked:
/// the chain to `seq`, and that the hash there is the one named.
fn referred(trace: &Path, parent: &ForkParent) -> Result<Vec<Event>> {
    let missing = || TraceError::ParentMissing {
        run: parent.run_id.clone(),
        path: trace.to_owned(),
    };
    let reader = match TraceReader::open(trace) {
        Ok(reader) => reader,
        Err(TraceError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
        Err(e) => return Err(e),
    };
    let differs = |found: String| TraceError::ParentDiffers {
        run: parent.run_id.clone(),
        seq: parent.seq,
        expected: parent.hash.clone(),
        found,
    };
    let mut events = Vec::new();
    for event in reader {
        let event = match event {
            Ok(event) => event,
            // A parent that no longer chains is a parent that was changed.
            Err(TraceError::ChainBroken { found, .. }) => return Err(differs(found)),
            Err(e) => return Err(e),
        };
        let last = event.seq == parent.seq;
        events.push(event);
        if last {
            break;
        }
    }
    match events.last() {
        Some(last) if last.seq == parent.seq => {
            if last.hash != parent.hash || last.run.0 != parent.run_id {
                return Err(differs(last.hash.clone()));
            }
        }
        _ => return Err(differs("nothing: the trace ends before it".to_owned())),
    }
    Ok(events)
}

/// A trace with everything it carries by reference read in.
#[derive(Debug, Clone)]
pub struct History {
    /// What the run keeps of each ancestor, the oldest first. Empty for a
    /// run that is not a fork.
    pub inherited: Vec<Inherited>,
    /// The events in the trace itself.
    pub own: Vec<Event>,
}

/// Read and verify the trace at `path`, and every parent it refers to up
/// to the `seq` it refers to.
pub fn history(path: impl AsRef<Path>) -> Result<History> {
    let path = path.as_ref();
    let own: Vec<Event> = TraceReader::open(path)?.collect::<Result<_>>()?;
    let inherited = ancestors(path, own.first())?;
    Ok(History { inherited, own })
}

/// What the trace at `path`, whose first event is `created`, keeps of each
/// of its ancestors, the oldest first.
pub fn ancestors(path: &Path, created: Option<&Event>) -> Result<Vec<Inherited>> {
    let mut inherited = Vec::new();
    let mut child = path.to_owned();
    let mut next = created.and_then(parent_of);
    while let Some(parent) = next {
        if inherited.len() == MAX_DEPTH {
            return Err(TraceError::Malformed {
                line: 1,
                reason: format!("it is a fork more than {MAX_DEPTH} parents deep"),
            });
        }
        let trace = parent_trace(&child, &parent)?;
        let events = referred(&trace, &parent)?;
        next = events.first().and_then(parent_of);
        child.clone_from(&trace);
        inherited.push(Inherited {
            trace,
            parent,
            events,
        });
    }
    inherited.reverse();
    Ok(inherited)
}

/// `event` as it is numbered in a joined history: `by` further on.
fn shifted(event: &Event, by: u64) -> Event {
    let mut event = event.clone();
    event.seq += by;
    event.parent = event.parent.map(|seq| seq + by);
    match &mut event.body {
        EventType::PolicyDecision { subject, .. }
        | EventType::PolicyAsk { subject, .. }
        | EventType::PolicyAnswer { subject, .. } => *subject += by,
        _ => {}
    }
    event
}

impl History {
    /// The parent this run was forked from, if it is a fork.
    pub fn parent(&self) -> Option<&ForkParent> {
        self.inherited.last().map(|nearest| &nearest.parent)
    }

    /// How many events the run carries by reference: the `seq`, in
    /// [`History::joined`], of the first event of its own.
    pub fn carried(&self) -> u64 {
        self.inherited
            .iter()
            .map(|part| part.events.len() as u64)
            .sum()
    }

    /// The whole run as one list: what it keeps of each ancestor, then its
    /// own events. Every trace numbers its events from 0, so here they are
    /// numbered again, densely from 0 across the join, and each `seq` an
    /// event holds of another (`parent`, and the `subject` of a decision,
    /// an ask and an answer) is moved with it. The result reads like the
    /// trace of one run, which is what the fork is. It has a `run.created`
    /// wherever a fork began, and its hashes are the ones each event was
    /// written with: they chain within a trace and not across the join.
    pub fn joined(&self) -> Vec<Event> {
        let mut events = Vec::with_capacity(self.carried() as usize + self.own.len());
        let parts = self
            .inherited
            .iter()
            .map(|part| part.events.as_slice())
            .chain(std::iter::once(self.own.as_slice()));
        for part in parts {
            let by = events.len() as u64;
            events.extend(part.iter().map(|event| shifted(event, by)));
        }
        events
    }

    /// The blob stores the run's events refer to, its own first and then
    /// each ancestor's from the nearest: `own` is the store beside the
    /// trace itself.
    pub fn stores(&self, own: BlobStore) -> Vec<BlobStore> {
        let mut stores = vec![own];
        stores.extend(
            self.inherited
                .iter()
                .rev()
                .map(|part| BlobStore::for_trace(&part.trace)),
        );
        stores
    }
}

/// A `seq` of a joined history, as the trace that holds the event numbers
/// it: the events before `carried` are an ancestor's.
pub fn own_seq(joined: u64, carried: u64) -> Option<u64> {
    joined.checked_sub(carried)
}
