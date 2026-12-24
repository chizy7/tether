//! Notes for the agent from the person operating its run.
//!
//! A note is a channel and never an injection: Tether puts it in no model
//! request. It is handed to the run through [`Steers`] and recorded at the
//! run's next event boundary as a `tool.call` on the `tether` server, the
//! `policy.decision` on that call, a `steer.note` if policy allowed it, and
//! a `tool.result`. From there it waits until the agent asks for its notes
//! with [`crate::Run::take_steers`], which hands over every note not yet
//! handed over and records which in one `steer.read`.

use crate::ask::AnswerDetail;
use crate::queue::Queue;

/// The most a note's text may be, in bytes of UTF-8.
pub const MAX_NOTE_BYTES: usize = 4096;

/// One note to post, and who is posting it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub text: String,
    /// Who is posting: `operator`, or `link:<device>`.
    pub by: String,
    /// The device and its signature, if a paired device posted it.
    /// Recorded as given. Its `note` is not used: the text is the note.
    pub detail: AnswerDetail,
}

impl Note {
    /// A note saying `text`, or why there is no such note: it says
    /// nothing, or it is longer than [`MAX_NOTE_BYTES`].
    pub fn new(text: String, by: String, detail: AnswerDetail) -> Result<Self, String> {
        if text.trim().is_empty() {
            return Err("a note with nothing in it is no note".to_owned());
        }
        if text.len() > MAX_NOTE_BYTES {
            return Err(format!(
                "a note is at most {MAX_NOTE_BYTES} bytes, and this one is {}",
                text.len()
            ));
        }
        Ok(Self { text, by, detail })
    }
}

/// How a posting came out. Either way it is in the trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posted {
    /// The note's id, which is the id of the `tool.call` that records it.
    pub id: String,
    /// `seq` of that `tool.call`.
    pub seq: u64,
    pub allowed: bool,
    /// The rule that decided; `None` when no rule matched.
    pub rule: Option<String>,
    /// Why not, for a note that was refused. Empty for one allowed.
    pub reason: String,
}

/// A note as the agent is handed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steer {
    pub id: String,
    pub text: String,
    /// Who posted it: `operator`, or `link:<device>`.
    pub by: String,
}

/// The notes waiting to be recorded on a run. Cheap to clone; every clone
/// is the same queue.
pub type Steers = Queue<Note, Posted>;
