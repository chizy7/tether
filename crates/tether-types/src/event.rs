//! The trace event envelope.
//!
//! One run produces one JSONL file; every line is one [`Event`]. Events are
//! append-only, densely numbered by `seq`, and chained by `hash` so a
//! tampered or truncated trace fails verification.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Trace schema version written into every event. Frozen from v0.3 onward.
pub const SCHEMA_VERSION: u8 = 0;

/// Identifier of a run. Opaque to everything but `tether-core`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(pub String);

/// The run another run came from, in its `run.created` as `data.parent`.
///
/// On a fork, which has no `mode`, the run carries its parent's events up
/// to `seq` by reference and holds no copy of them. With `mode` set to
/// [`RERUN`] the run is a rerun: the agent's program run again and answered
/// from the recording this names. Its trace is complete on its own and
/// nothing is carried by reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkParent {
    /// The parent run. Its trace is `<run_id>.jsonl` beside the fork's.
    pub run_id: String,
    /// The last step the fork keeps.
    pub step: u64,
    /// `seq` of the last event of the parent's that the fork keeps.
    pub seq: u64,
    /// The parent's chain hash at `seq`, so the events up to it can be
    /// checked to be the ones the fork was made from.
    pub hash: String,
    /// How the run came from its parent. Absent on a fork. [`RERUN`] on a
    /// rerun, where `step`, `seq` and `hash` are the recording's last step,
    /// its last event and its chain hash there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// The `mode` of a [`ForkParent`] that names the recording of a rerun.
pub const RERUN: &str = "rerun";

impl ForkParent {
    /// Whether this names a run whose events are carried by reference: a
    /// fork's parent, and not the recording of a rerun.
    pub fn by_reference(&self) -> bool {
        self.mode.is_none()
    }
}

/// What a launched run was started from, in its `run.created` as
/// `data.launched_from`: the `[[agent]]` table it names, and who asked.
/// The task the program was given is not recorded, only its hash: the
/// program may hold it private, and what it does with it is in the trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchedFrom {
    /// The `name` of the `[[agent]]` table.
    pub agent: String,
    /// SHA-256 of the task's UTF-8 bytes, in lowercase hex. Of nothing,
    /// when no task was given.
    pub task_sha256: String,
    /// Who launched it: `operator`, or `link:<device>`.
    pub by: String,
    /// On a launch a paired device signed: the device's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The device's signature over the launch, in lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// What `signature` was made with: `ecdsa_p256_sha256` or `ed25519`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_alg: Option<String>,
}

/// The states a run can be in. Every transition is a `run.state` event.
///
/// See the state machine in `docs/ARCHITECTURE.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Created,
    Running,
    /// Waiting on a human answer to a `policy.ask`.
    Suspended,
    /// Stopped by budget, kill switch, error or ask timeout. Resumable.
    Halted,
    /// The agent returned. Terminal.
    Finished,
}

/// Event types. Anything not listed here is an `ext.*` event, carried as
/// [`EventType::Ext`] and ignored by replay and diff.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "data")]
pub enum EventType {
    #[serde(rename = "run.created")]
    RunCreated(serde_json::Value),
    #[serde(rename = "run.state")]
    RunStateChanged {
        state: RunState,
        reason: String,
        /// On the marker of a resume that changed the policy: the policy
        /// the run is held to from here on, as the full text of its file.
        /// Absent everywhere else, and on a resume under the same policy.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<String>,
    },
    #[serde(rename = "run.child")]
    RunChild { child: RunId },
    #[serde(rename = "run.finished")]
    RunFinished(serde_json::Value),

    #[serde(rename = "model.request")]
    ModelRequest(crate::model::ModelRequest),
    #[serde(rename = "model.response")]
    ModelResponse(crate::model::ModelResponse),

    #[serde(rename = "tool.call")]
    ToolCall(crate::tool::ToolCall),
    #[serde(rename = "tool.result")]
    ToolResult(crate::tool::ToolResult),

    #[serde(rename = "policy.decision")]
    PolicyDecision {
        /// `seq` of the event this decision is about.
        subject: u64,
        rule: Option<String>,
        decision: crate::policy::Decision,
        budget: crate::policy::BudgetSnapshot,
    },
    #[serde(rename = "policy.ask")]
    PolicyAsk { subject: u64, prompt: String },
    #[serde(rename = "policy.answer")]
    PolicyAnswer {
        subject: u64,
        answered_by: String,
        allow: bool,
        /// From 0.7, on an answer a paired device signed: the device's id.
        /// Absent on every other answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// The device's signature over the answer, in lowercase hex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// What `signature` was made with: `ecdsa_p256_sha256` or `ed25519`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature_alg: Option<String>,
        /// From 0.7: what the person answering wrote, if anything. On a no
        /// it is part of the reason the agent is given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },

    #[serde(rename = "sandbox.exec")]
    SandboxExec(serde_json::Value),
    #[serde(rename = "sandbox.exit")]
    SandboxExit(serde_json::Value),

    #[serde(rename = "budget.tick")]
    BudgetTick {
        #[serde(flatten)]
        budget: crate::policy::BudgetSnapshot,
        /// Cost of the model call this tick follows. Absent after a tool
        /// call, and when the adapter cannot price the model.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        price: Option<crate::policy::Price>,
    },

    /// From 0.8: a budget limit changed while the run was going, by the
    /// person operating it. Written only for an amend policy allowed, after
    /// the `tool.call` on the `tether` server and the `policy.decision` that
    /// let it through. The limit holds from this event on.
    #[serde(rename = "budget.amend")]
    BudgetAmend {
        /// The limit, by its `tether.toml` key: `max_tokens`, `max_usd`,
        /// `max_wall_secs` or `max_tool_calls`.
        field: String,
        /// The limit before. Null when there was none.
        from: Option<serde_json::Number>,
        /// The limit from here on.
        to: serde_json::Number,
        /// Who amended it: `operator`, or `link:<device>`.
        by: String,
        /// On an amend a paired device signed: the device's id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// The device's signature over the amend, in lowercase hex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// What `signature` was made with: `ecdsa_p256_sha256` or `ed25519`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature_alg: Option<String>,
        /// What the person amending wrote, if anything.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },

    /// From 0.8: a note posted to the run by the person operating it, for
    /// the agent to read when it next asks for its notes. Written only for
    /// a note policy allowed, after the `tool.call` on the `tether` server
    /// and the `policy.decision` that let it through. Tether puts it in no
    /// model request: the agent takes it, and `steer.read` records that.
    #[serde(rename = "steer.note")]
    SteerNote {
        /// The note's id, which is the id of its `tool.call`.
        id: String,
        /// What the person wrote. At most 4096 bytes.
        text: String,
        /// Who posted it: `operator`, or `link:<device>`.
        by: String,
        /// On a note a paired device signed: the device's id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// The device's signature over the note, in lowercase hex.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// What `signature` was made with: `ecdsa_p256_sha256` or `ed25519`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature_alg: Option<String>,
    },

    /// From 0.8: the agent took its notes. `ids` are the `steer.note`s it
    /// was handed, oldest first; a note is handed over once. Never written
    /// with no ids: an agent that asks and has none leaves no event.
    #[serde(rename = "steer.read")]
    SteerRead { ids: Vec<String> },

    #[serde(rename = "checkpoint")]
    Checkpoint { step: u64, snapshot: Option<String> },

    /// Clock reads, random seeds and environment lookups captured for replay.
    #[serde(rename = "nondeterminism")]
    Nondeterminism(serde_json::Value),

    /// Namespaced extension event. Replay and diff ignore it.
    #[serde(untagged)]
    Ext {
        r#type: String,
        data: serde_json::Value,
    },
}

/// One line of a trace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Schema version. Always [`SCHEMA_VERSION`] for events written by this build.
    pub v: u8,
    pub run: RunId,
    /// Dense, starts at 0, increments by exactly 1.
    pub seq: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub ts: OffsetDateTime,
    /// Agent turn this event belongs to.
    pub step: u64,
    /// Which agent emitted this, for multi-agent runs. Single-agent runs use `"main"`.
    pub agent: String,
    /// `seq` of the request this event answers, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
    /// `blake3:<hex>` over the canonical encoding of this event with `hash`
    /// set to the previous event's hash. The first event hashes over an empty
    /// previous hash.
    pub hash: String,
    #[serde(flatten)]
    pub body: EventType,
}
