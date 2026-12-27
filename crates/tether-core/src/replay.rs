//! Replay: answer a run from a recorded trace instead of the world.
//!
//! A [`Recording`] is a trace loaded for replay. From it come stand-ins for
//! everything a run asks of the outside: a model that returns the recorded
//! responses, tools that return the recorded results, an answerer that gives
//! the recorded answers, and the recorded timeline the run loop restores
//! timestamps and timings from. Policy is not replayed. It is evaluated again,
//! which is how a changed policy is tested against an old run.
//!
//! This module answers; it does not ask. Whatever drives the run, the original
//! agent or something re-issuing the recorded requests, is outside the core.
//!
//! A replay *diverges* the first time it is asked something the recording has
//! no answer for. From then on every stand-in hands over to its live
//! counterpart if it was given one, and fails if not.

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use serde_json::Value;
use tether_mcp::{McpClient, McpError, ToolSpec};
use tether_models::{
    Block, Completion, CompletionRequest, Message, ModelAdapter, ModelError, ToolDef,
};
use tether_policy::budget::Field;
use tether_policy::{KillSwitch, Limits, OnTimeout, Policy, RunCtx, Verdict};
use tether_trace::blob::hash_bytes;
use tether_trace::{BlobStore, TraceError};
use tether_types::{
    BudgetSnapshot, Decision, Event, EventType, ForkParent, ModelRequest, ModelResponse, Payload,
    Price, RunState, ToolCall, ToolResult, Usage, TETHER_SERVER,
};

use crate::ask::{AnswerDetail, Answerer, AskOutcome, AskRequest};

#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("trace: {0}")]
    Trace(#[from] TraceError),
    #[error("this trace cannot be replayed: {0}")]
    Invalid(String),
}

fn invalid(why: impl Into<String>) -> ReplayError {
    ReplayError::Invalid(why.into())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a replay has left its recording, and why. Shared by every
/// stand-in and the run loop, so the first of them to find a mismatch moves
/// all of them to live together.
#[derive(Debug, Default)]
pub struct ReplayState {
    diverged: AtomicBool,
    why: Mutex<Option<String>>,
}

impl ReplayState {
    pub fn diverged(&self) -> bool {
        self.diverged.load(Ordering::SeqCst)
    }

    /// Record a divergence. The first reason is the one kept.
    pub fn diverge(&self, why: impl Into<String>) {
        let mut slot = lock(&self.why);
        if slot.is_none() {
            *slot = Some(why.into());
        }
        self.diverged.store(true, Ordering::SeqCst);
    }

    /// Why the replay diverged, if it has.
    pub fn why(&self) -> Option<String> {
        lock(&self.why).clone()
    }
}

/// The recorded events a run restores its timeline from, in `RunDeps`.
pub struct Timeline {
    pub(crate) events: Vec<Event>,
    pub(crate) state: Arc<ReplayState>,
}

/// What stands in for the world when nothing is recorded: the live adapter,
/// tools and answerer a replay hands over to after it diverges. Leave a field
/// `None` and that kind of request fails after divergence instead.
#[derive(Default)]
pub struct Live {
    pub model: Option<Arc<dyn ModelAdapter>>,
    pub tools: Option<Arc<dyn McpClient>>,
    pub answerer: Option<Arc<dyn Answerer>>,
}

/// Everything a replayed run is built from. `policy` is the recorded
/// decisions played back; use it only when the trace has no policy file to
/// evaluate again.
pub struct ReplayParts {
    pub model: Arc<dyn ModelAdapter>,
    pub tools: Arc<dyn McpClient>,
    pub answerer: Arc<dyn Answerer>,
    pub recorded_policy: Arc<dyn Policy>,
    /// Trips where the recording was stopped by its kill switch.
    pub kill: KillSwitch,
    pub timeline: Arc<Timeline>,
    pub state: Arc<ReplayState>,
}

/// The blob stores a recording reads from: the one beside its trace and,
/// for a fork, the one beside each trace it carries events of. A blob is
/// looked for in each in turn.
#[derive(Clone)]
pub(crate) struct Stores(Vec<BlobStore>);

impl Stores {
    fn find<T>(
        &self,
        hash: &str,
        read: impl Fn(&BlobStore) -> Result<T, TraceError>,
    ) -> Result<T, TraceError> {
        let mut missing = TraceError::MissingBlob(hash.to_owned());
        for store in &self.0 {
            match read(store) {
                Err(e @ TraceError::MissingBlob(_)) => missing = e,
                found => return found,
            }
        }
        Err(missing)
    }

    fn get(&self, hash: &str) -> Result<Vec<u8>, TraceError> {
        self.find(hash, |store| store.get(hash))
    }

    fn check(&self, hash: &str) -> Result<u64, TraceError> {
        self.find(hash, |store| store.check(hash))
    }
}

/// One trace's stretch of a recording's events.
#[derive(Clone)]
struct Stretch {
    /// The run whose trace holds them.
    run: String,
    /// Where it starts in the recording's events.
    start: u64,
    /// The trace itself.
    trace: std::path::PathBuf,
}

/// A trace loaded for replay.
///
/// A fork is loaded as the run it is: the events it carries of each
/// ancestor, then its own, numbered as one list (see
/// [`tether_trace::fork::History::joined`]). Every `seq` this type takes
/// or gives is one of that list, which for a run that is no fork is the
/// trace's own.
pub struct Recording {
    events: Vec<Event>,
    blobs: Stores,
    /// The traces the events come from, in order. One, for a run that is
    /// no fork.
    stretches: Vec<Stretch>,
    /// The parent the run was forked from, if it is a fork.
    parent: Option<ForkParent>,
}

/// Where a run is forked: the reference its fork carries, and the part of
/// the run the fork keeps.
pub struct ForkPoint {
    pub parent: ForkParent,
    /// The run up to there, as a recording of its own.
    pub kept: Recording,
}

/// How the recorded run was halted, when it was.
fn halt_reason(events: &[Event]) -> Option<&str> {
    events.iter().rev().find_map(|event| match &event.body {
        EventType::RunStateChanged {
            state: RunState::Halted,
            reason,
            ..
        } => Some(reason.as_str()),
        _ => None,
    })
}

impl Recording {
    /// Read and verify a trace and, if it is a fork, what it carries of
    /// the runs it was forked from.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, ReplayError> {
        let path = path.as_ref();
        let history = tether_trace::fork::history(path)?;
        if !matches!(
            history.own.first().map(|e| &e.body),
            Some(EventType::RunCreated(_))
        ) {
            return Err(invalid("it does not start with run.created"));
        }
        let mut stretches = Vec::new();
        let mut start = 0;
        let parts = history
            .inherited
            .iter()
            .map(|part| (&part.events, part.trace.as_path()));
        for (events, trace) in parts.chain(std::iter::once((&history.own, path))) {
            stretches.push(Stretch {
                run: events.first().map(|e| e.run.0.clone()).unwrap_or_default(),
                start,
                trace: trace.to_owned(),
            });
            start += events.len() as u64;
        }
        Ok(Self {
            events: history.joined(),
            blobs: Stores(history.stores(BlobStore::for_trace(path))),
            stretches,
            parent: history.parent().cloned(),
        })
    }

    /// The run's events: for a fork, the ones it carries of its ancestors
    /// first, with every `seq` numbered across the whole.
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// The parent the run was forked from, if it is a fork.
    pub fn parent(&self) -> Option<&ForkParent> {
        self.parent.as_ref()
    }

    /// How many of [`Recording::events`] the run carries by reference: add
    /// it to a `seq` of the trace itself to get the `seq` used here. 0 for
    /// a run that is no fork.
    pub fn carried(&self) -> u64 {
        self.stretches.last().map_or(0, |own| own.start)
    }

    /// Where a fork that keeps the run up to the end of `step` starts.
    ///
    /// The end of a step is its last event, leaving out the `run.state`
    /// and `run.finished` that ended the run if the step is its last: a
    /// fork carries on from there, which a run that has ended does not.
    /// The reference names the trace that holds that event, which for a
    /// step this run itself carries by reference is an ancestor's.
    pub fn fork_point(&self, step: u64) -> Result<ForkPoint, ReplayError> {
        if self.model_only() {
            return Err(invalid(
                "the run was model-only: its agent ran its own tools, which a fork would have \
                 to run again and does not have",
            ));
        }
        let agents_own = self.events.iter().any(|event| {
            matches!(&event.body, EventType::ToolCall(call) if call.server == crate::AGENT_SERVER)
        });
        if agents_own {
            return Err(invalid(
                "the run's agent ran tools of its own, which a fork does not have",
            ));
        }
        let effective = tether_trace::effective(&self.events);
        let last_step = effective.iter().map(|e| e.step).max().unwrap_or(0);
        if step == 0 || step > last_step {
            return Err(invalid(format!(
                "it has no step {step} to fork at; its steps are 1 to {last_step}"
            )));
        }
        let ended = effective.iter().rev().find_map(|e| match &e.body {
            EventType::RunStateChanged { state, .. } => Some(*state),
            _ => None,
        });
        let under_way = matches!(
            ended,
            Some(RunState::Running | RunState::Suspended | RunState::Created) | None
        );
        if step == last_step && under_way {
            return Err(invalid(format!(
                "step {step} is not over: the run has not ended and is still in it. Fork at an \
                 earlier step, or once the run has halted or finished"
            )));
        }
        let end = effective.iter().rev().find(|e| {
            e.step == step
                && !matches!(
                    e.body,
                    EventType::RunCreated(_)
                        | EventType::RunStateChanged { .. }
                        | EventType::RunFinished(_)
                )
        });
        let Some(end) = end else {
            return Err(invalid(format!("step {step} has nothing in it")));
        };
        let answered = effective
            .iter()
            .any(|e| e.step == step && matches!(e.body, EventType::ModelResponse(_)));
        if !answered {
            return Err(invalid(format!(
                "step {step} has no answer from the model, so there is nothing after it to \
                 carry on from; fork at an earlier step"
            )));
        }
        let stretch = self
            .stretches
            .iter()
            .rev()
            .find(|stretch| stretch.start <= end.seq)
            .ok_or_else(|| invalid("its events belong to no trace"))?;
        // A fork finds its parent by name: `<run id>.jsonl`, beside it.
        let named = format!("{}.jsonl", stretch.run);
        let found = stretch.trace.file_name().and_then(|name| name.to_str());
        if found != Some(named.as_str()) || !tether_trace::fork::is_plain_run_id(&stretch.run) {
            return Err(invalid(format!(
                "{} holds the run {:?}, and a fork looks for its parent's trace under the \
                 run's id; name the trace {named} first",
                stretch.trace.display(),
                stretch.run
            )));
        }
        let parent = ForkParent {
            run_id: stretch.run.clone(),
            step,
            seq: end.seq - stretch.start,
            hash: end.hash.clone(),
        };
        let kept = Self {
            events: self.events[..=end.seq as usize].to_vec(),
            blobs: self.blobs.clone(),
            stretches: self
                .stretches
                .iter()
                .filter(|stretch| stretch.start <= end.seq)
                .cloned()
                .collect(),
            parent: self.parent.clone(),
        };
        Ok(ForkPoint { parent, kept })
    }

    /// The `run.created` of the run itself, which for a fork is the one
    /// in its own trace and comes after what it carries.
    fn created(&self) -> &Value {
        let own = self.carried() as usize;
        match self.events.get(own).map(|event| &event.body) {
            Some(EventType::RunCreated(data)) => data,
            _ => &Value::Null,
        }
    }

    /// The policy file the run is held to, if it has one: the one it
    /// started under, or the one its last resume changed it to.
    pub fn policy_toml(&self) -> Option<&str> {
        tether_trace::resumed::policy_in_force(&self.events)
    }

    /// The budget amends that hold under the policy in force, oldest first:
    /// every one recorded since that policy came in. One made in a stretch a
    /// resume went back over holds too, since it was the operator's doing
    /// and not part of the step that is done again.
    pub fn amends_in_force(&self) -> Vec<(Field, serde_json::Number)> {
        // A fork that kept its parent's policy records it again in its own
        // `run.created`, and that is no change of policy.
        let policies = tether_trace::resumed::policies(&self.events);
        let came_in = (0..policies.len())
            .rev()
            .find(|at| *at == 0 || policies[*at].1 != policies[*at - 1].1);
        let since = came_in.map_or(0, |at| policies[at].0);
        self.events
            .iter()
            .filter(|event| event.seq > since)
            .filter_map(|event| match &event.body {
                EventType::BudgetAmend { field, to, .. } => {
                    Some((Field::parse(field)?, to.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// The notes posted and not yet read, oldest first: every `steer.note`
    /// whose id no `steer.read` names, across the whole trace. A reading
    /// in a stretch a resume went back over counts: the agent had the note.
    pub fn undelivered_notes(&self) -> Vec<crate::Steer> {
        let read: HashSet<&str> = self
            .events
            .iter()
            .filter_map(|event| match &event.body {
                EventType::SteerRead { ids } => Some(ids.iter().map(String::as_str)),
                _ => None,
            })
            .flatten()
            .collect();
        self.events
            .iter()
            .filter_map(|event| match &event.body {
                EventType::SteerNote { id, text, by, .. } if !read.contains(id.as_str()) => {
                    Some(crate::Steer {
                        id: id.clone(),
                        text: text.clone(),
                        by: by.clone(),
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// How many notes the trace has postings of, refused ones included.
    pub fn notes_posted(&self) -> u64 {
        self.events
            .iter()
            .filter(|event| {
                matches!(&event.body, EventType::ToolCall(call)
                    if call.server == TETHER_SERVER && call.name == tether_types::STEER)
            })
            .count() as u64
    }

    /// What the run was launched from, if it was launched.
    pub fn launched_from(&self) -> Option<tether_types::LaunchedFrom> {
        serde_json::from_value(self.created()["launched_from"].clone()).ok()
    }

    /// Whether the run was created by an agent that reads its notes.
    pub fn steerable(&self) -> bool {
        self.created()["steerable"].as_bool().unwrap_or(false)
    }

    /// The tool list recorded at run start.
    pub fn tools(&self) -> Vec<ToolSpec> {
        let tools = self.created()["tools"].as_array();
        let text = |tool: &Value, name: &str| tool[name].as_str().unwrap_or_default().to_owned();
        tools
            .into_iter()
            .flatten()
            .map(|tool| ToolSpec {
                name: text(tool, "name"),
                server: text(tool, "server"),
                description: text(tool, "description"),
                input_schema: tool["input_schema"].clone(),
                external: tool["external"].as_bool().unwrap_or(false),
            })
            .collect()
    }

    /// The servers recorded at run start, replayed as they were so the
    /// replayed `run.created` matches without connecting to anything.
    pub fn servers(&self) -> Vec<tether_mcp::ServerInfo> {
        self.created()["mcp_servers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect()
    }

    /// Whether the run was model-only: its agent ran its own tools and
    /// reported none of them.
    pub fn model_only(&self) -> bool {
        self.created()["model_only"].as_bool().unwrap_or(false)
    }

    /// How often the run wrote checkpoints: the step of its first one, or 0
    /// if it wrote none.
    pub fn checkpoint_every(&self) -> u64 {
        self.events
            .iter()
            .find_map(|event| match event.body {
                EventType::Checkpoint { step, .. } => Some(step),
                _ => None,
            })
            .unwrap_or(0)
    }

    /// The reason on the run's final halt, if it ended halted.
    pub fn halted(&self) -> Option<&str> {
        match self.events.iter().rev().find_map(|e| match &e.body {
            EventType::RunStateChanged { state, .. } => Some(*state),
            _ => None,
        }) {
            Some(RunState::Halted) => halt_reason(&self.events),
            _ => None,
        }
    }

    fn message(&self, hash: &str) -> Result<Message, ReplayError> {
        message_from(&self.blobs, hash)
    }

    /// A recorded `model.request` as the request the agent made, with its
    /// messages read back from the blob store.
    pub fn completion_request(
        &self,
        request: &ModelRequest,
    ) -> Result<CompletionRequest, ReplayError> {
        let specs = self.tools();
        let tools = request
            .tools
            .iter()
            .map(|name| {
                let spec = specs.iter().find(|spec| spec.name == *name);
                ToolDef {
                    name: name.clone(),
                    description: spec.map(|s| s.description.clone()).unwrap_or_default(),
                    input_schema: spec.map_or(Value::Null, |s| s.input_schema.clone()),
                }
            })
            .collect();
        Ok(CompletionRequest {
            model: request.model.clone(),
            messages: request
                .messages
                .iter()
                .map(|hash| self.message(hash))
                .collect::<Result<_, _>>()?,
            tools,
            params: request.params.clone(),
        })
    }

    /// The event that answers `seq`, picked out by `pick`.
    fn answer_to<'a, T>(&'a self, seq: u64, pick: impl Fn(&'a Event) -> Option<T>) -> Option<T> {
        // `seq` is read from the trace. One past the end answers nothing.
        let after = usize::try_from(seq).ok()?.checked_add(1)?;
        self.events.get(after..)?.iter().find_map(pick)
    }

    /// A recorded `model.response` as the completion the agent got.
    fn completion(&self, response: &ModelResponse) -> Result<Completion, ReplayError> {
        completion_from(&self.blobs, response)
    }

    fn model_calls(&self) -> Result<Vec<ModelCall>, ReplayError> {
        let mut calls = Vec::new();
        for event in &self.events {
            let EventType::ModelRequest(request) = &event.body else {
                continue;
            };
            let response = self.answer_to(event.seq, |e| match &e.body {
                EventType::ModelResponse(r) if e.parent == Some(event.seq) => Some(r),
                _ => None,
            });
            let outcome = match response {
                Some(response) => Ok(response.clone()),
                // The provider failed and the run halted with its error.
                None => Err(halt_reason(&self.events)
                    .and_then(|reason| reason.strip_prefix("model error: "))
                    .unwrap_or("the recording has no response to this request")
                    .to_owned()),
            };
            let price = self.answer_to(event.seq, |e| match &e.body {
                EventType::BudgetTick { price, .. } if e.parent == Some(event.seq) => {
                    Some(price.clone())
                }
                _ => None,
            });
            calls.push(ModelCall {
                messages: request.messages.clone(),
                outcome,
                price: price.flatten(),
                used: false,
            });
        }
        Ok(calls)
    }

    /// For each recorded tool call: the decision about it and its answer.
    fn decision_on(&self, seq: u64) -> (Option<&Decision>, Option<&str>, Option<(bool, &str)>) {
        let decision = self.answer_to(seq, |e| match &e.body {
            EventType::PolicyDecision {
                subject,
                decision,
                rule,
                ..
            } if *subject == seq => Some((decision, rule.as_deref())),
            _ => None,
        });
        let answer = self.answer_to(seq, |e| match &e.body {
            EventType::PolicyAnswer {
                subject,
                allow,
                answered_by,
                ..
            } if *subject == seq => Some((*allow, answered_by.as_str())),
            _ => None,
        });
        (decision.map(|d| d.0), decision.and_then(|d| d.1), answer)
    }

    /// Whether the tool call recorded at `seq` ran: it was allowed, or
    /// asked about and answered yes.
    pub fn ran(&self, seq: u64) -> bool {
        let (decision, _, answer) = self.decision_on(seq);
        match decision {
            Some(Decision::Allow) => true,
            Some(Decision::Ask { .. }) => answer.is_some_and(|(allow, _)| allow),
            _ => false,
        }
    }

    /// A recorded result with its content in full, read back from the blob
    /// store if it had spilled there.
    pub fn whole(&self, result: &ToolResult) -> Result<ToolResult, ReplayError> {
        whole_result(&self.blobs, result)
    }

    /// Check, once each, that every blob a replay may be asked for is in
    /// the store and is what its hash says. A replay reads a blob when it
    /// hands the content back and not before, so without this a missing one
    /// would only show up part of the way through.
    fn check_blobs(&self) -> Result<(), ReplayError> {
        let mut seen = HashSet::new();
        for event in &self.events {
            let refs: Vec<&String> = match &event.body {
                EventType::ModelResponse(response) => std::iter::once(&response.message)
                    .chain(&response.raw)
                    .collect(),
                EventType::ToolResult(ToolResult {
                    content: Payload::Blob { blob, .. },
                    ..
                }) => vec![blob],
                _ => Vec::new(),
            };
            for hash in refs {
                if seen.insert(hash) {
                    self.blobs.check(hash)?;
                }
            }
        }
        Ok(())
    }

    fn tool_calls(&self) -> Result<Vec<ToolCallRecord>, ReplayError> {
        let mut calls = Vec::new();
        for event in &self.events {
            let EventType::ToolCall(call) = &event.body else {
                continue;
            };
            // What the operator asked of the run, recorded as a call so
            // policy could decide on it. No tool ran, and the agent never
            // made it: the run loop replays it, not the tools.
            if call.server == TETHER_SERVER {
                continue;
            }
            let result = self.answer_to(event.seq, |e| match &e.body {
                EventType::ToolResult(r) if e.parent == Some(event.seq) => Some(r),
                _ => None,
            });
            calls.push(ToolCallRecord {
                seq: event.seq,
                call: call.clone(),
                dispatched: self.ran(event.seq),
                result: result.cloned(),
                used: false,
            });
        }
        Ok(calls)
    }

    /// The stand-ins for a replay of this recording, handing over to `live`
    /// after a divergence.
    pub fn parts(&self, live: Live) -> Result<ReplayParts, ReplayError> {
        if self.events.iter().any(tether_trace::resumed::is_resume) {
            return Err(invalid(
                "it was resumed, and replaying a resumed trace is not supported yet",
            ));
        }
        if self.parent.is_some() {
            return Err(invalid(
                "it is a fork, and replaying a fork is not supported yet. Its parent can be \
                 replayed, and `tether diff` shows where the two part",
            ));
        }
        self.check_blobs()?;
        let state = Arc::new(ReplayState::default());
        let kill = KillSwitch::new();
        let provider = self.created()["model"]["provider"]
            .as_str()
            .unwrap_or("replay")
            .to_owned();

        // Answers in the order they were given. A denial "answered" by a
        // timeout was the run loop applying a rule to no answer at all.
        let answers = self
            .events
            .iter()
            .filter_map(|event| match &event.body {
                EventType::PolicyAnswer {
                    allow,
                    answered_by,
                    device,
                    signature,
                    signature_alg,
                    note,
                    ..
                } => Some((answered_by != "timeout").then(|| {
                    // All of it, so the replay's answer is the recording's:
                    // the note is in what the agent was told.
                    let detail = AnswerDetail {
                        device: device.clone(),
                        signature: signature.clone(),
                        signature_alg: signature_alg.clone(),
                        note: note.clone(),
                    };
                    (*allow, answered_by.clone(), detail)
                })),
                _ => None,
            })
            .collect();

        // Decisions the policy made, in order. One about an unknown tool was
        // the run loop's own and never reached the policy.
        let mut tool_verdicts = VecDeque::new();
        let mut model_verdicts = VecDeque::new();
        // Kept apart from the agent's: a decision about what the operator
        // asked for must never be handed to the agent's next tool call.
        let mut operator_verdicts = VecDeque::new();
        let mut limits = None;
        for event in &self.events {
            let EventType::PolicyDecision {
                subject,
                decision,
                rule,
                budget,
            } = &event.body
            else {
                continue;
            };
            limits.get_or_insert(Limits {
                max_tokens: budget.tokens_limit,
                max_usd: budget.usd_limit,
                max_wall_secs: budget.wall_secs_limit,
                max_tool_calls: budget.tool_calls_limit,
            });
            let timed_out = self
                .decision_on(*subject)
                .2
                .is_some_and(|(_, by)| by == "timeout");
            let verdict = Verdict {
                decision: decision.clone(),
                rule: rule.clone(),
                on_timeout: if timed_out {
                    OnTimeout::Deny
                } else {
                    OnTimeout::Halt
                },
            };
            match self.events.get(*subject as usize).map(|e| &e.body) {
                Some(EventType::ToolCall(call)) if call.server == TETHER_SERVER => {
                    operator_verdicts.push_back(verdict);
                }
                Some(EventType::ToolCall(call)) if !call.server.is_empty() => {
                    tool_verdicts.push_back(verdict);
                }
                Some(EventType::ModelRequest(_)) => model_verdicts.push_back(verdict),
                _ => {}
            }
        }

        Ok(ReplayParts {
            model: Arc::new(ReplayModel {
                provider,
                calls: Mutex::new(self.model_calls()?),
                blobs: self.blobs.clone(),
                served: Mutex::new(Served::Nothing),
                live: live.model,
                state: state.clone(),
            }),
            tools: Arc::new(ReplayTools {
                specs: self.tools(),
                servers: self.servers(),
                calls: Mutex::new(self.tool_calls()?),
                blobs: self.blobs.clone(),
                caught_up: AtomicBool::new(false),
                live: live.tools,
                state: state.clone(),
            }),
            answerer: Arc::new(ReplayAnswerer {
                answers: Mutex::new(answers),
                ending: self.halted().map(str::to_owned),
                kill: kill.clone(),
                live: live.answerer,
                state: state.clone(),
            }),
            recorded_policy: Arc::new(RecordedPolicy {
                tools: Mutex::new(tool_verdicts),
                models: Mutex::new(model_verdicts),
                operator: Mutex::new(operator_verdicts),
                limits: limits.unwrap_or_default(),
            }),
            kill,
            timeline: Arc::new(Timeline {
                events: self.events.clone(),
                state: state.clone(),
            }),
            state,
        })
    }
}

/// Where a halted run is picked back up, and with what.
pub struct ResumePlan {
    /// The step of the checkpoint the run goes back to; 0 for the start.
    pub step: u64,
    /// What the run had used of its budgets at that checkpoint.
    pub budget: BudgetSnapshot,
    pub next: ResumeNext,
    /// The tool calls that ran before the checkpoint, in order, without
    /// those marked `external`. Running them again in a fresh sandbox
    /// rebuilds what the sandbox held.
    pub earlier_calls: Vec<ToolCall>,
    /// How many times the run has been resumed before.
    pub resumes: u64,
}

/// What the agent does first after a resume.
pub enum ResumeNext {
    /// Make this request again: the one the run made after the checkpoint,
    /// whose step is being done over.
    Ask(CompletionRequest),
    /// The run halted between steps. Carry on from the last finished step:
    /// its request, the reply to it, and the results of its tool calls.
    Continue {
        request: CompletionRequest,
        reply: Box<Completion>,
        results: Vec<Block>,
    },
}

impl Recording {
    /// Work out how to resume this run from its last checkpoint.
    pub fn resume_plan(&self) -> Result<ResumePlan, ReplayError> {
        // What an earlier resume abandoned is not part of the run any more.
        let effective = tether_trace::effective(&self.events);
        let state = effective.iter().rev().find_map(|e| match &e.body {
            EventType::RunStateChanged { state, .. } => Some(*state),
            _ => None,
        });
        if state == Some(RunState::Finished) {
            return Err(invalid("the run finished, so there is nothing to resume"));
        }

        let checkpoint = effective.iter().rev().find_map(|e| match &e.body {
            EventType::Checkpoint { step, .. } => Some((*step, e.seq)),
            _ => None,
        });
        // With no checkpoint the run goes back to its start.
        let (step, upto) = checkpoint.unwrap_or((0, 1));
        self.plan_from(step, upto)
    }

    /// Work out how a fork that keeps all of this recording carries on:
    /// from its last event, which is the end of `step`. For the `kept`
    /// part of a [`ForkPoint`].
    pub fn fork_plan(&self, step: u64) -> Result<ResumePlan, ReplayError> {
        let upto = self.events.last().map_or(0, |event| event.seq);
        self.plan_from(step, upto)
    }

    /// How the run carries on from the event `upto`, the end of `step`.
    fn plan_from(&self, step: u64, upto: u64) -> Result<ResumePlan, ReplayError> {
        let effective = tether_trace::effective(&self.events);
        let standing = |seq: u64| effective.iter().any(|e| e.seq == seq);
        let before = || effective.iter().filter(move |e| e.seq <= upto);

        let budget = before()
            .rev()
            .find_map(|e| match &e.body {
                EventType::PolicyDecision { budget, .. } | EventType::BudgetTick { budget, .. } => {
                    Some(*budget)
                }
                _ => None,
            })
            .unwrap_or_default();

        let calls = self.tool_calls()?;
        let earlier_calls = calls
            .iter()
            .filter(|c| c.seq <= upto && standing(c.seq) && c.dispatched && !c.call.external)
            .map(|c| c.call.clone())
            .collect();

        let asked_after = effective.iter().find_map(|e| match &e.body {
            EventType::ModelRequest(request) if e.seq > upto => Some(request),
            _ => None,
        });
        let next = if let Some(request) = asked_after {
            ResumeNext::Ask(self.completion_request(request)?)
        } else {
            let last = before().rev().find_map(|e| match &e.body {
                EventType::ModelRequest(request) => Some((e.seq, request)),
                _ => None,
            });
            let Some((asked, request)) = last else {
                return Err(invalid(
                    "the run halted before it asked the model anything, so the trace does not say what it was for",
                ));
            };
            let response = self.answer_to(asked, |e| match &e.body {
                EventType::ModelResponse(r) if e.parent == Some(asked) => Some(r),
                _ => None,
            });
            let Some(response) = response else {
                return Err(invalid("its last finished step has no model response"));
            };
            ResumeNext::Continue {
                request: self.completion_request(request)?,
                reply: Box::new(self.completion(response)?),
                results: calls
                    .iter()
                    .filter(|c| c.seq > asked && c.seq <= upto && standing(c.seq))
                    .filter_map(|c| c.result.as_ref().map(|result| (c, result)))
                    .map(|(c, result)| {
                        let result = self.whole(result)?;
                        Ok(Block::ToolResult {
                            id: c.call.id.clone(),
                            content: serde_json::json!(result.content),
                            is_error: result.is_error,
                        })
                    })
                    .collect::<Result<_, ReplayError>>()?,
            }
        };

        Ok(ResumePlan {
            step,
            budget,
            next,
            earlier_calls,
            resumes: self
                .events
                .iter()
                .filter(|e| tether_trace::resumed::is_resume(e))
                .count() as u64,
        })
    }
}

/// A stored message, read back.
fn message_from(blobs: &Stores, hash: &str) -> Result<Message, ReplayError> {
    let bytes = blobs.get(hash)?;
    serde_json::from_slice(&bytes)
        .map_err(|e| invalid(format!("blob {hash} is not a message: {e}")))
}

/// A recorded `model.response` as the completion the agent got, with its
/// message and its raw body read from the store.
fn completion_from(blobs: &Stores, response: &ModelResponse) -> Result<Completion, ReplayError> {
    Ok(Completion {
        message: message_from(blobs, &response.message)?,
        model: None,
        stop_reason: response.stop_reason.clone(),
        usage: response.usage,
        ttft_ms: response.ttft_ms,
        stream: response.stream,
        provider_request_id: response.provider_request_id.clone(),
        raw: match &response.raw {
            Some(hash) => Some(blobs.get(hash)?),
            None => None,
        },
    })
}

/// A recorded result with its content in full.
fn whole_result(blobs: &Stores, result: &ToolResult) -> Result<ToolResult, ReplayError> {
    let content = match &result.content {
        Payload::Blob { blob, .. } => {
            let bytes = blobs.get(blob)?;
            let content = serde_json::from_slice(&bytes)
                .map_err(|e| invalid(format!("blob {blob} is not a tool result: {e}")))?;
            Payload::Inline(content)
        }
        inline => inline.clone(),
    };
    Ok(ToolResult {
        content,
        ..result.clone()
    })
}

/// A recorded model call. What it holds is the event, not the content: a
/// response's message and raw body stay in the blob store until the replay
/// hands that response back. A recording that held them would hold every
/// body at once, and one large body that many responses refer to as many
/// times over.
struct ModelCall {
    /// Hashes of the request's messages: what a request is matched on.
    messages: Vec<String>,
    /// The recorded response, or the provider's error.
    outcome: Result<ModelResponse, String>,
    price: Option<Price>,
    used: bool,
}

/// What the model stand-in served last, so it can price that call.
enum Served {
    Nothing,
    Recorded(Option<Price>),
    Live,
}

/// Returns recorded responses to requests whose messages hash to the
/// recorded ones. The first request that matches nothing is the divergence.
struct ReplayModel {
    provider: String,
    calls: Mutex<Vec<ModelCall>>,
    /// Where the recorded messages and bodies are read from, as needed.
    blobs: Stores,
    served: Mutex<Served>,
    live: Option<Arc<dyn ModelAdapter>>,
    state: Arc<ReplayState>,
}

#[async_trait]
impl ModelAdapter for ReplayModel {
    /// The recorded provider, so the replayed trace names the same one.
    fn id(&self) -> &str {
        &self.provider
    }

    async fn complete(&self, req: CompletionRequest) -> Result<Completion, ModelError> {
        // Hashed exactly as the run loop hashes a message into a blob.
        let hashes: Vec<String> = req
            .messages
            .iter()
            .map(|message| hash_bytes(&serde_json::to_vec(message).unwrap_or_default()))
            .collect();

        if !self.state.diverged() {
            let mut calls = lock(&self.calls);
            if let Some(call) = calls.iter_mut().find(|c| !c.used && c.messages == hashes) {
                call.used = true;
                *lock(&self.served) = Served::Recorded(call.price.clone());
                let recorded = call.outcome.clone().map_err(ModelError::Replayed)?;
                drop(calls);
                // Read now, for this one response, and handed on.
                return completion_from(&self.blobs, &recorded)
                    .map_err(|e| ModelError::Provider(format!("replay: {e}")));
            }
            // Name the first message the recording does not have next.
            let expected = calls
                .iter()
                .find(|c| !c.used)
                .map(|c| c.messages.as_slice());
            let at = expected.map_or(0, |expected| {
                hashes
                    .iter()
                    .zip(expected)
                    .position(|(new, old)| new != old)
                    .unwrap_or(hashes.len().min(expected.len()))
            });
            self.state.diverge(format!(
                "model request has no recorded response: message {} of {} differs from the recording",
                at + 1,
                hashes.len()
            ));
        }
        match &self.live {
            Some(live) => {
                *lock(&self.served) = Served::Live;
                live.complete(req).await
            }
            None => Err(ModelError::ReplayMiss(
                hashes.last().cloned().unwrap_or_default(),
            )),
        }
    }

    fn price(&self, model: &str, usage: &Usage) -> Option<Price> {
        match &*lock(&self.served) {
            Served::Recorded(price) => price.clone(),
            Served::Live => self.live.as_ref()?.price(model, usage),
            Served::Nothing => None,
        }
    }
}

struct ToolCallRecord {
    /// `seq` of the `tool.call`.
    seq: u64,
    call: ToolCall,
    /// Whether the call actually ran: allowed, or asked and answered yes.
    dispatched: bool,
    /// The result as the trace has it. One that spilled to a blob is still
    /// a reference here, and is read when the result is given back.
    result: Option<ToolResult>,
    used: bool,
}

/// Returns recorded results to calls with the recorded name and arguments.
/// A call the recording never ran has no result to give and is a divergence.
struct ReplayTools {
    specs: Vec<ToolSpec>,
    servers: Vec<tether_mcp::ServerInfo>,
    calls: Mutex<Vec<ToolCallRecord>>,
    blobs: Stores,
    caught_up: AtomicBool,
    live: Option<Arc<dyn McpClient>>,
    state: Arc<ReplayState>,
}

impl ReplayTools {
    /// Bring the live tools to where the recording had got to, by running
    /// again the calls that were replayed from the recording. Tools marked
    /// `external` act outside the sandbox and are never run again.
    async fn catch_up(&self, live: &Arc<dyn McpClient>) {
        if self.caught_up.swap(true, Ordering::SeqCst) {
            return;
        }
        let replayed: Vec<ToolCall> = lock(&self.calls)
            .iter()
            .filter(|c| c.used && c.dispatched && !c.call.external)
            .map(|c| c.call.clone())
            .collect();
        for call in replayed {
            // The result is already in the trace; only the effect is wanted.
            let _ = live.call(&call).await;
        }
    }
}

#[async_trait]
impl McpClient for ReplayTools {
    async fn list_tools(&self) -> Result<Vec<ToolSpec>, McpError> {
        Ok(self.specs.clone())
    }

    fn servers(&self) -> Vec<tether_mcp::ServerInfo> {
        self.servers.clone()
    }

    async fn shutdown(&self) {
        if let Some(live) = &self.live {
            live.shutdown().await;
        }
    }

    async fn call(&self, call: &ToolCall) -> Result<ToolResult, McpError> {
        if !self.state.diverged() {
            let mut calls = lock(&self.calls);
            let recorded = calls.iter_mut().find(|c| {
                !c.used && c.call.name == call.name && c.call.arguments == call.arguments
            });
            match recorded {
                Some(ToolCallRecord {
                    dispatched: true,
                    result: Some(result),
                    used,
                    ..
                }) => {
                    *used = true;
                    let recorded = result.clone();
                    drop(calls);
                    let whole = whole_result(&self.blobs, &recorded)
                        .map_err(|e| McpError::Other(format!("replay: {e}")))?;
                    return Ok(ToolResult {
                        id: call.id.clone(),
                        ..whole
                    });
                }
                Some(_) => self.state.diverge(format!(
                    "tool call {} ran in this replay but was not run in the recording",
                    call.name
                )),
                None => self.state.diverge(format!(
                    "tool call {} {} is not in the recording",
                    call.name, call.arguments
                )),
            }
        }
        match &self.live {
            Some(live) => {
                self.catch_up(live).await;
                live.call(call).await
            }
            None => Err(McpError::Other(format!(
                "replay has no recorded result for {} and no live tools to run it",
                call.name
            ))),
        }
    }
}

/// Gives each ask the answer the recording gave, in order.
struct ReplayAnswerer {
    /// `None` is an ask nobody answered that a rule then denied.
    answers: Mutex<VecDeque<Option<(bool, String, AnswerDetail)>>>,
    /// How the recording was halted, for the ask it never got an answer to.
    ending: Option<String>,
    kill: KillSwitch,
    live: Option<Arc<dyn Answerer>>,
    state: Arc<ReplayState>,
}

#[async_trait]
impl Answerer for ReplayAnswerer {
    async fn answer(&self, ask: &AskRequest) -> AskOutcome {
        if !self.state.diverged() {
            match lock(&self.answers).pop_front() {
                Some(Some((allow, answered_by, detail))) => {
                    return AskOutcome::Answered {
                        allow,
                        answered_by,
                        detail,
                    };
                }
                Some(None) => return AskOutcome::Unanswered { waited_secs: 0 },
                None => {}
            }
            // No answer was recorded: this is the ask the run ended on.
            let ending = self.ending.as_deref().unwrap_or_default();
            if let Some(waited) = ending
                .strip_prefix("ask unanswered after ")
                .and_then(|rest| rest.strip_suffix(" s"))
                .and_then(|secs| secs.parse().ok())
            {
                return AskOutcome::Unanswered {
                    waited_secs: waited,
                };
            }
            if let Some(why) = ending.strip_prefix("kill switch: ") {
                // The run was stopped while it waited. Stop this one the same
                // way: trip the switch and keep waiting until it is seen.
                self.kill.trip(why);
                return std::future::pending().await;
            }
            self.state
                .diverge("policy asked a question the recording has no answer to");
        }
        match &self.live {
            Some(live) => live.answer(ask).await,
            None => AskOutcome::Unanswered { waited_secs: 0 },
        }
    }
}

/// Plays back the decisions a run recorded, for a trace with no policy file
/// to evaluate again. Past the end of the recording it asks, like any policy
/// with no matching rule.
struct RecordedPolicy {
    tools: Mutex<VecDeque<Verdict>>,
    models: Mutex<VecDeque<Verdict>>,
    /// Decisions about calls on the `tether` server, such as an amend.
    operator: Mutex<VecDeque<Verdict>>,
    limits: Limits,
}

fn next(queue: &Mutex<VecDeque<Verdict>>, what: &str) -> Verdict {
    lock(queue).pop_front().unwrap_or_else(|| {
        Decision::Ask {
            prompt: format!("Allow {what}? The recording has no decision for it."),
        }
        .into()
    })
}

impl Policy for RecordedPolicy {
    fn decide(&self, call: &ToolCall, _ctx: &RunCtx) -> Verdict {
        if call.server == TETHER_SERVER {
            // Past the recording it is allowed, as with no rule.
            let recorded = lock(&self.operator).pop_front();
            return recorded.unwrap_or_else(|| Decision::Allow.into());
        }
        next(&self.tools, &call.name)
    }

    fn decide_model(&self, _req: &ModelRequest, _ctx: &RunCtx) -> Verdict {
        next(&self.models, "this model call")
    }

    fn limits(&self) -> Limits {
        self.limits
    }
}
