//! Answering a `policy.ask`.
//!
//! When policy asks, the run suspends and hands the question to an
//! [`Answerer`]: the CLI prompt, later the SDK `Answer` RPC. The answerer owns
//! the waiting, including the timeout, so the core never touches a timer and
//! replay can substitute the recorded `policy.answer`.

use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskRequest {
    /// `seq` of the `tool.call` or `model.request` being asked about.
    pub subject: u64,
    pub prompt: String,
    /// The rule that asked; `None` when no rule matched and the default did.
    pub rule: Option<String>,
    /// How long to wait for an answer, from `ask_timeout_secs`.
    pub timeout_secs: u64,
    /// What is being asked about, for an answerer that must know an answer
    /// is for this call and no other: one that gives answers out of a
    /// recording. `None` from a caller that does not say.
    pub about: Option<About>,
}

/// The call an ask is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum About {
    /// A tool call, by its name and arguments.
    Tool {
        name: String,
        arguments: serde_json::Value,
    },
    /// A model request, by the hashes of its messages.
    Model { messages: Vec<String> },
}

/// What an answer may carry beyond yes or no. All of it is recorded in
/// `policy.answer` as it is given; the core reads none of it but the note.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnswerDetail {
    /// The paired device that signed the answer.
    pub device: Option<String>,
    /// Its signature, in lowercase hex.
    pub signature: Option<String>,
    /// What the signature was made with.
    pub signature_alg: Option<String>,
    /// What the person answering wrote. On a no, the agent is told it.
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskOutcome {
    Answered {
        allow: bool,
        /// Who answered, recorded in `policy.answer`. `"cli"` for the prompt.
        answered_by: String,
        detail: AnswerDetail,
    },
    /// Nobody answered. The run halts, or the call is denied if the rule
    /// that asked set `on_timeout = "deny"`.
    Unanswered { waited_secs: u64 },
}

#[async_trait]
pub trait Answerer: Send + Sync {
    /// Called just before the `policy.ask` for `ask` is recorded, and so
    /// before anyone reading the trace can know of it. An answerer that is
    /// answered from outside starts listening here: whoever sees the ask
    /// can then answer it at once. [`Answerer::answer`] follows, unless
    /// recording the ask failed.
    fn expect(&self, _ask: &AskRequest) {}

    async fn answer(&self, ask: &AskRequest) -> AskOutcome;
}

/// Nobody is attached to answer, so every ask goes unanswered at once.
#[derive(Debug, Clone, Copy, Default)]
pub struct Unattended;

#[async_trait]
impl Answerer for Unattended {
    async fn answer(&self, _ask: &AskRequest) -> AskOutcome {
        AskOutcome::Unanswered { waited_secs: 0 }
    }
}
