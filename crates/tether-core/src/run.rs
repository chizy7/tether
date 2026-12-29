//! Run lifecycle and the state machine (`RunState`).
//!
//! A [`Run`] answers the two things an agent asks for: a model completion
//! ([`Run::complete`]) and a tool call ([`Run::call_tool`]). Each goes through
//! policy first and leaves its events in the trace in the order
//! `docs/TRACE_FORMAT.md` guarantees. How the agent loops is its own business.

use std::collections::HashMap;
use std::mem::discriminant;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tether_mcp::{McpClient, McpError, ToolSpec};
use tether_models::{Block, Completion, CompletionRequest, ModelAdapter, ModelError};
use tether_policy::budget::Field;
use tether_policy::{budget, KillSwitch, OnTimeout, Policy, RulePolicy, RunCtx, Verdict};
use tether_sandbox::{Handle, Sandbox, SandboxError};
use tether_trace::{NewEvent, TraceError, TraceWriter};
use tether_types::{
    BudgetSnapshot, Decision, Event, EventType, LaunchedFrom, ModelRequest, ModelResponse, Payload,
    Price, RunId, RunState, ToolCall, ToolResult, BUDGET_AMEND, LAUNCH, SCHEMA_VERSION, STEER,
    TETHER_SERVER,
};
use time::OffsetDateTime;

use crate::amend::{Amend, Amended, Amends};
use crate::ask::{About, AnswerDetail, Answerer, AskOutcome, AskRequest};
use crate::queue::Held;
use crate::replay::Timeline;
use crate::steer::{Note, Posted, Steer, Steers};
use crate::trace_task::TraceHandle;
use crate::Clock;

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("trace: {0}")]
    Trace(#[from] TraceError),
    #[error("model: {0}")]
    Model(#[from] ModelError),
    #[error("tools: {0}")]
    Tools(#[from] McpError),
    #[error("run halted: {reason}")]
    Halted { reason: String },
    #[error("run is {0:?}, not running")]
    NotRunning(RunState),
    /// A result was reported for a tool call that is not waiting for one.
    #[error("no tool call {0:?} is waiting for a result")]
    NoSuchCall(String),
    /// [`Run::launch`] on a run whose config has no `launched_from`.
    #[error("this run was not launched, so there is no launch to put to its policy")]
    NotLaunched,
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub run: RunId,
    /// Agent id written on every event. `"main"` for single-agent runs.
    pub agent: String,
    /// Path of the trace to create, `<run>.jsonl`. Must not exist.
    pub trace: PathBuf,
    /// Write a `checkpoint` after every this many steps. 0 writes none.
    pub checkpoint_every: u64,
    /// The agent runs its own tools and reports none of them, so the trace
    /// holds its model calls only. Written to `run.created` as
    /// `model_only: true`; left out of it otherwise.
    pub model_only: bool,
    /// The agent reads the notes posted to it, by asking for them with
    /// [`Run::take_steers`]. Written to `run.created` as `steerable: true`;
    /// left out of it otherwise.
    pub steerable: bool,
    /// What the run was launched from, if it was launched: the `[[agent]]`
    /// table and who asked. Written to `run.created` as `launched_from`;
    /// left out of it otherwise. [`Run::launch`] then puts the launch to
    /// the run's policy.
    pub launched_from: Option<LaunchedFrom>,
    /// The recording the run is answered from, if it is a rerun: the
    /// agent's program run again. Written to `run.created` as `parent`,
    /// with `mode` set to `rerun`; left out of it otherwise. It names the
    /// recording and carries none of its events.
    pub rerun_of: Option<tether_types::ForkParent>,
    /// The run is a fork made by running the agent's program again: once
    /// it has been given everything its recording has, it is forked there.
    /// See [`ForkAt`]. Only with a recording that ends at the fork point.
    pub fork: Option<ForkAt>,
    /// The caller chose the policy this run is held to, so a policy a
    /// recording has on a fork marker is recorded again and not taken up.
    pub policy_given: bool,
}

/// What happens where a rerun is forked: at the first of the program's
/// calls after the recording has given all it has.
///
/// Trace: a `run.state` of `running` with the reason `forked`, carrying
/// the policy's text if there is one, then a `budget.tick` with what has
/// been used against the limits now in force, then the note's events as
/// for any note. From there the run is live.
#[derive(Clone)]
pub struct ForkAt {
    /// The policy the run is held to from there, and the text of its
    /// file. `None` keeps the one it has, with the amends made under it.
    pub policy: Option<(Arc<dyn Policy>, String)>,
    /// A note for the agent, recorded at the fork point, so the first
    /// reading of its notes after it has this one.
    pub note: Option<Note>,
}

impl std::fmt::Debug for ForkAt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForkAt")
            .field("policy", &self.policy.as_ref().map(|(_, text)| text))
            .field("note", &self.note)
            .finish()
    }
}

impl RunConfig {
    /// A single-agent run with a checkpoint after every step.
    pub fn new(run: RunId, trace: impl Into<PathBuf>) -> Self {
        Self {
            run,
            agent: "main".into(),
            trace: trace.into(),
            checkpoint_every: 1,
            model_only: false,
            steerable: false,
            launched_from: None,
            rerun_of: None,
            fork: None,
            policy_given: false,
        }
    }
}

/// How putting a launch to the run's policy came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launched {
    /// `seq` of the `tool.call` that records it.
    pub seq: u64,
    pub allowed: bool,
    /// The rule that decided; `None` when none matched.
    pub rule: Option<String>,
    /// Why not, when it was refused.
    pub reason: String,
}

/// Where [`Run::resume`] picks a run up: the step of the checkpoint it goes
/// back to and what the run had used of its budgets by then.
#[derive(Debug, Clone, Default)]
pub struct ResumeFrom {
    pub step: u64,
    pub budget: BudgetSnapshot,
    /// The policy file the run is held to from here on, if it is not the
    /// one it was held to until now. Written on the resume marker, so the
    /// trace says which decisions were made under which policy. The caller
    /// gives the same policy as `deps.policy`.
    pub policy: Option<String>,
    /// The budget amends that still hold, oldest first, as the trace has
    /// them: each a limit and what it was amended to. They are put on top
    /// of the policy's limits. Empty under a changed policy, whose limits
    /// replace everything before it.
    pub amends: Vec<(Field, serde_json::Number)>,
    /// The notes posted and not yet read, oldest first, as the trace has
    /// them: every `steer.note` whose id no `steer.read` names.
    pub notes: Vec<Steer>,
    /// How many notes the trace has postings of, so the ids of the ones
    /// to come stay apart from theirs.
    pub steered: u64,
}

/// The sandbox a run's tools work in, for the things the run loop itself
/// needs from it: its name for `run.created` and a snapshot per checkpoint.
#[derive(Clone)]
pub struct SandboxRef {
    pub sandbox: Arc<dyn Sandbox>,
    pub handle: Handle,
}

/// Everything a run talks to, behind the traits that let replay swap it.
#[derive(Clone)]
pub struct RunDeps {
    pub model: Arc<dyn ModelAdapter>,
    pub tools: Arc<dyn McpClient>,
    pub policy: Arc<dyn Policy>,
    /// The sandbox behind `tools`, if there is one. Without it checkpoints
    /// carry no snapshot.
    pub sandbox: Option<SandboxRef>,
    /// Who answers a `policy.ask`. [`crate::Unattended`] if nobody can.
    pub answerer: Arc<dyn Answerer>,
    /// Stops the run from outside. `Run::start` also makes it watch the
    /// halt file, `<run>.halt` beside the trace.
    pub kill: KillSwitch,
    pub clock: Arc<dyn Clock>,
    /// The recording this run replays, if it is a replay. While the run
    /// keeps to it, timestamps and timings come from it and not the clock.
    pub replay: Option<Arc<Timeline>>,
}

/// The server a tool call is recorded under when the agent runs the tool
/// itself. Rules see such a call as `agent.<tool>`.
pub const AGENT_SERVER: &str = "agent";

/// How the reason starts on the `run.state` that halts a rerun whose
/// program asked something its recording has no answer to. What differed
/// follows it, after `": "`.
pub const DIVERGED: &str = "diverged";

/// How often a run waiting on an ask looks at the kill switch.
const KILL_POLL: Duration = Duration::from_millis(100);

/// What [`Run::agent_tool_call`] says to an agent about to run a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCall {
    /// Run it, then report with [`Run::agent_tool_result`].
    Allowed,
    /// Do not run it. This is the failed result recorded in its place,
    /// whose content says why.
    Denied(ToolResult),
}

/// A tool call the agent is running, between its decision and its result.
struct AgentCallWaiting {
    /// `seq` and `step` of the `tool.call`.
    seq: u64,
    step: u64,
    /// When the call was allowed, to time it.
    sent_ms: u64,
}

/// The result recorded for a call that did not run, or that failed to.
fn failed(call: &ToolCall, why: String) -> ToolResult {
    ToolResult {
        id: call.id.clone(),
        content: Payload::Inline(why.into()),
        is_error: true,
        duration_ms: 0,
    }
}

/// What a recording has the operator asking of the run.
enum Asked {
    Amend(Amend),
    Note(Note),
    Launch,
}

/// How an ask came out, when the run goes on.
enum Answer {
    Allow,
    /// `by` is who said no, with what they wrote after it if they wrote
    /// anything: `operator`, or `link:phone: not on a Friday`.
    Deny {
        by: String,
    },
}

pub struct Run {
    trace: TraceHandle,
    deps: RunDeps,
    agent: String,
    tools: Vec<ToolSpec>,
    state: RunState,
    step: u64,
    started_ms: u64,
    budget: BudgetSnapshot,
    checkpoint_every: u64,
    /// The last step a checkpoint was written for.
    checkpointed: u64,
    /// In a replay: how far into the recording this run has got.
    cursor: usize,
    /// In a replay: the timestamp last taken from the recording.
    recorded_ts: Option<OffsetDateTime>,
    /// Set once a replay has left its recording and the wall clock has been
    /// moved to carry on from the recorded elapsed time.
    rebased: bool,
    /// Whether the warning about a dollar limit on an unpriced model has
    /// been given.
    warned_unpriced: bool,
    /// Tool calls the agent is running itself, by call id. Each is a
    /// `tool.call` in the trace that has no `tool.result` yet.
    agent_calls: HashMap<String, AgentCallWaiting>,
    /// Budget amends waiting for the next event boundary.
    amends: Held<Amend, Amended>,
    /// How many amends this run has recorded, to tell their ids apart.
    amended: u64,
    /// Notes waiting for the next event boundary, to be recorded there.
    steers: Held<Note, Posted>,
    /// How many notes this run has recorded the posting of.
    steered: u64,
    /// Notes recorded and not yet read by the agent, oldest first.
    notes: Vec<Steer>,
    /// What the run was launched from, if it was launched.
    launched_from: Option<LaunchedFrom>,
    /// Why its policy refused the launch, if it did. The run then ends
    /// with this as its reason and not as an agent that was done.
    launch_refused: Option<String>,
    /// The fork still to be made, in a rerun that is one.
    fork: Option<ForkAt>,
    /// Whether a policy on a recorded fork marker is left alone.
    policy_given: bool,
}

impl Run {
    /// Create the trace, record `run.created` and move to `Running`.
    pub async fn start(config: RunConfig, deps: RunDeps) -> Result<Self, RunError> {
        let tools = deps.tools.list_tools().await?;
        let limits = deps.policy.limits();
        deps.kill.watch_file(config.trace.with_extension("halt"));
        let writer = TraceWriter::create(&config.trace, config.run)?;
        let mut run = Self {
            trace: TraceHandle::spawn(writer),
            started_ms: deps.clock.now_ms(),
            deps,
            agent: config.agent,
            tools,
            state: RunState::Created,
            step: 0,
            budget: limits.fresh(),
            checkpoint_every: config.checkpoint_every,
            checkpointed: 0,
            cursor: 0,
            recorded_ts: None,
            rebased: false,
            warned_unpriced: false,
            agent_calls: HashMap::new(),
            amends: Held(Amends::default()),
            amended: 0,
            steers: Held(Steers::default()),
            steered: 0,
            notes: Vec::new(),
            launched_from: config.launched_from,
            launch_refused: None,
            fork: config.fork,
            policy_given: config.policy_given,
        };
        let mut created = run.created(config.model_only, config.steerable);
        if let Some(recording) = &config.rerun_of {
            created["parent"] = json!(recording);
        }
        run.emit(None, EventType::RunCreated(created)).await?;
        run.transition(RunState::Running, "start").await?;
        Ok(run)
    }

    /// Pick a halted run back up at a checkpoint, appending to its trace.
    ///
    /// The trace at `config.trace` is verified and reopened; `config.run` is
    /// not used, the run keeps its id. The first event written is a
    /// `run.state` of `running` with the reason `resumed`. Nothing here
    /// restores the sandbox or the agent's history: the caller does both,
    /// from [`crate::Recording::resume_plan`], before and after this.
    pub async fn resume(
        config: RunConfig,
        deps: RunDeps,
        from: ResumeFrom,
    ) -> Result<Self, RunError> {
        let tools = deps.tools.list_tools().await?;
        // Limits are the policy's, with the amends that still hold on top;
        // what was used comes from the trace.
        let mut budget = deps.policy.limits().fresh();
        for (field, to) in &from.amends {
            field.set(&mut budget, to);
        }
        budget.tokens_used = from.budget.tokens_used;
        budget.usd_used = from.budget.usd_used;
        budget.wall_secs_used = from.budget.wall_secs_used;
        budget.tool_calls_used = from.budget.tool_calls_used;
        deps.kill.watch_file(config.trace.with_extension("halt"));
        let writer = TraceWriter::open_append(&config.trace)?;
        // Elapsed time carries on from the checkpoint. The time the run
        // spent halted is not counted.
        let started_ms = deps
            .clock
            .now_ms()
            .saturating_sub(budget.wall_secs_used * 1000);
        let mut run = Self {
            trace: TraceHandle::spawn(writer),
            started_ms,
            deps,
            agent: config.agent,
            tools,
            state: RunState::Halted,
            step: from.step,
            budget,
            checkpoint_every: config.checkpoint_every,
            checkpointed: from.step,
            cursor: 0,
            recorded_ts: None,
            rebased: false,
            warned_unpriced: false,
            agent_calls: HashMap::new(),
            amends: Held(Amends::default()),
            amended: 0,
            steers: Held(Steers::default()),
            steered: from.steered,
            notes: from.notes,
            launched_from: None,
            launch_refused: None,
            fork: None,
            policy_given: false,
        };
        let marker = EventType::RunStateChanged {
            state: RunState::Running,
            reason: tether_trace::resumed::RESUMED.to_owned(),
            policy: from.policy,
        };
        run.emit(None, marker).await?;
        run.state = RunState::Running;
        Ok(run)
    }

    /// Start a run that is a fork of another: a new trace that carries the
    /// parent's events up to `parent.seq` by reference and goes on from the
    /// end of `parent.step`.
    ///
    /// The trace at `config.trace` is created, under `config.run`. Its
    /// first events are `run.created` naming the parent, a `run.state` of
    /// `running` with the reason `forked`, a `budget.tick` with what the
    /// parent had used by then against this run's limits, and a
    /// `checkpoint`, so a resume of the fork never goes back past where it
    /// began. All four are in the step the fork keeps up to. As with
    /// [`Run::resume`], the sandbox and the agent's history are the
    /// caller's to restore.
    pub async fn fork(
        config: RunConfig,
        deps: RunDeps,
        from: ResumeFrom,
        parent: tether_types::ForkParent,
    ) -> Result<Self, RunError> {
        let tools = deps.tools.list_tools().await?;
        let mut budget = deps.policy.limits().fresh();
        for (field, to) in &from.amends {
            field.set(&mut budget, to);
        }
        budget.tokens_used = from.budget.tokens_used;
        budget.usd_used = from.budget.usd_used;
        budget.wall_secs_used = from.budget.wall_secs_used;
        budget.tool_calls_used = from.budget.tool_calls_used;
        deps.kill.watch_file(config.trace.with_extension("halt"));
        let writer = TraceWriter::create(&config.trace, config.run.clone())?;
        // Elapsed time carries on from where the parent was.
        let started_ms = deps
            .clock
            .now_ms()
            .saturating_sub(budget.wall_secs_used * 1000);
        let mut run = Self {
            trace: TraceHandle::spawn(writer),
            started_ms,
            deps,
            agent: config.agent.clone(),
            tools,
            state: RunState::Created,
            step: from.step,
            budget,
            checkpoint_every: config.checkpoint_every,
            // Behind, so the checkpoint below is due.
            checkpointed: 0,
            cursor: 0,
            recorded_ts: None,
            rebased: false,
            warned_unpriced: false,
            agent_calls: HashMap::new(),
            amends: Held(Amends::default()),
            amended: 0,
            steers: Held(Steers::default()),
            steered: from.steered,
            notes: from.notes,
            launched_from: None,
            launch_refused: None,
            fork: None,
            policy_given: false,
        };
        let mut created = run.created(config.model_only, config.steerable);
        created["parent"] = json!(parent);
        let created = run.emit(None, EventType::RunCreated(created)).await?;
        run.transition(RunState::Running, tether_trace::fork::FORKED)
            .await?;
        // The counters are in the fork's own trace from its start, so what
        // reads it alone knows what it began with.
        run.tick(created.seq, None).await?;
        run.checkpoint_now().await?;
        Ok(run)
    }

    pub fn state(&self) -> RunState {
        self.state
    }

    pub fn step(&self) -> u64 {
        self.step
    }

    /// The tools listed at run start, as recorded in `run.created`.
    pub fn tools(&self) -> &[ToolSpec] {
        &self.tools
    }

    /// Where to post a budget amend for this run. It is applied at the
    /// run's next event boundary; [`Run::apply_posted`] is that boundary
    /// for a run with no call in flight.
    pub fn amends(&self) -> Amends {
        self.amends.0.clone()
    }

    /// Where to post a note for this run's agent. It is recorded at the
    /// run's next event boundary, as an amend is, and waits from there for
    /// [`Run::take_steers`].
    pub fn steers(&self) -> Steers {
        self.steers.0.clone()
    }

    /// Apply the amends and record the notes that are waiting, now. For
    /// whoever holds the run between two of the agent's calls: a call in
    /// flight does it itself. Does nothing for a run that is neither
    /// running nor waiting on an ask.
    pub async fn apply_posted(&mut self) -> Result<(), RunError> {
        self.posted_due(false).await
    }

    /// Hand the agent its notes: every one posted and not handed over
    /// before, oldest first. Each is handed over once.
    ///
    /// Trace: one `steer.read` naming them, in the step the run is on, and
    /// nothing at all when there are none, so an agent may ask on every
    /// turn. What the agent does with a note is the agent's business;
    /// Tether puts it in no model request.
    pub async fn take_steers(&mut self) -> Result<Vec<Steer>, RunError> {
        self.ensure_running()?;
        self.fork_due().await?;
        // A note posted a moment ago is recorded first and handed over
        // with the rest. A replay records only the postings its recording
        // has before this reading, so the reading is the one recorded.
        self.posted_due(true).await?;
        self.ensure_running()?;
        if self.notes.is_empty() {
            // A replay whose recording has a reading here, of notes this
            // run does not have (a changed policy refused them), is past
            // that reading all the same.
            if let Some(timeline) = self.replaying() {
                let next = timeline.events.get(self.cursor);
                if matches!(next.map(|e| &e.body), Some(EventType::SteerRead { .. })) {
                    self.cursor += 1;
                }
            }
            return Ok(Vec::new());
        }
        let notes = std::mem::take(&mut self.notes);
        let ids = notes.iter().map(|note| note.id.clone()).collect();
        self.emit(None, EventType::SteerRead { ids }).await?;
        Ok(notes)
    }

    /// Answer a model request. Starts a new step.
    ///
    /// Trace: `model.request`, `policy.decision`, `model.response`,
    /// `budget.tick`, after a `checkpoint` for the step before if one is due.
    /// A denied call or a provider error halts the run, and so does a spent
    /// budget, before anything is asked of the model.
    pub async fn complete(&mut self, req: CompletionRequest) -> Result<Completion, RunError> {
        self.ensure_running()?;
        // The step before this request is complete. Checkpoint it first, so
        // a halt on the next two lines still leaves that step resumable.
        // An amend that was waiting comes before it, and a replay finds
        // one the recording has in this place.
        self.fork_due().await?;
        self.posted_due(true).await?;
        self.checkpoint().await?;
        self.check_kill().await?;
        self.posted_due(false).await?;
        self.check_budget().await?;
        self.step += 1;

        let mut messages = Vec::with_capacity(req.messages.len());
        for message in &req.messages {
            messages.push(self.put_json(message).await?);
        }
        let request = ModelRequest {
            provider: self.deps.model.id().to_owned(),
            model: req.model.clone(),
            messages,
            tools: req.tools.iter().map(|t| t.name.clone()).collect(),
            params: req.params.clone(),
        };
        let asked = self
            .emit(None, EventType::ModelRequest(request.clone()))
            .await?;

        let verdict = self.deps.policy.decide_model(&request, &self.ctx());
        self.record_decision(asked.seq, verdict.clone()).await?;
        match verdict.decision.clone() {
            Decision::Allow => {}
            Decision::Deny { reason } => {
                return Err(self.halt(format!("model call denied: {reason}")).await);
            }
            Decision::Ask { prompt } => {
                let about = About::Model {
                    messages: request.messages.clone(),
                };
                if let Answer::Deny { by } = self.ask(asked.seq, prompt, &verdict, about).await? {
                    return Err(self.halt(format!("model call denied by {by}")).await);
                }
            }
        }

        self.fork_missed(format!(
            "model request {} was made before the end of the step the run is forked at: the \
             recording has a tool call there, and it was not made",
            self.step
        ));
        let asked_model = req.model.clone();
        let sent_ms = self.deps.clock.now_ms();
        let completion = match self.deps.model.complete(req).await {
            Ok(completion) => completion,
            Err(e) => {
                // A program run again that asked what its recording has no
                // answer to: the request is in the trace, and the run stops
                // on it.
                if let Some(why) = self.stopped_by_divergence() {
                    return Err(self.halt(format!("{DIVERGED}: {why}")).await);
                }
                self.halt(format!("model error: {e}")).await;
                return Err(e.into());
            }
        };
        let latency_ms = self.deps.clock.now_ms().saturating_sub(sent_ms);

        // Cached tokens are tokens the model read or wrote too.
        let usage = completion.usage;
        self.budget.tokens_used = [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_tokens,
        ]
        .iter()
        .fold(self.budget.tokens_used, |total, n| total.saturating_add(*n));
        // Priced as the model that answered, which a provider-side fallback
        // can make different from the one asked for.
        let answered_by = completion.model.as_deref().unwrap_or(&asked_model);
        let price = self.deps.model.price(answered_by, &usage);
        if let Some(price) = &price {
            self.budget.usd_used += price.usd;
        } else if !self.warned_unpriced
            && self.deps.replay.is_none()
            && self.budget.usd_limit.is_some()
        {
            // A dollar limit on calls with no price never trips. Say so once,
            // for a live run: a replay has the recorded prices or none.
            self.warned_unpriced = true;
            tracing::warn!(
                model = answered_by,
                "max_usd is set but this model has no price, so its calls count as $0; \
                 give a price table with TETHER_PRICING or limit max_tokens instead"
            );
        }

        let message = self.put_json(&completion.message).await?;
        let raw = match &completion.raw {
            Some(raw) => Some(self.trace.put_blob(raw.clone()).await?),
            None => None,
        };
        let tool_calls = completion
            .message
            .content
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse {
                    id,
                    name,
                    arguments,
                } => Some(self.resolve(id, name, arguments.clone()).0),
                _ => None,
            })
            .collect();
        let response = ModelResponse {
            message,
            tool_calls,
            usage: completion.usage,
            stop_reason: completion.stop_reason.clone(),
            latency_ms,
            ttft_ms: completion.ttft_ms,
            stream: completion.stream,
            provider_request_id: completion.provider_request_id.clone(),
            raw,
        };
        self.emit(Some(asked.seq), EventType::ModelResponse(response))
            .await?;
        self.tick(asked.seq, price).await?;
        Ok(completion)
    }

    /// Answer a tool request within the current step.
    ///
    /// Trace: `tool.call`, `policy.decision`, `tool.result`, `budget.tick`. A
    /// denied call, an unknown tool and a failed dispatch all come back as an
    /// ordinary result with `is_error` set, so the agent sees a normal failed
    /// call, and so does an `ask` that is answered no. A spent budget halts
    /// the run before the call is recorded; an `ask` nobody answers halts it
    /// after.
    pub async fn call_tool(
        &mut self,
        id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<ToolResult, RunError> {
        let (call, known) = self.resolve(id, name, arguments);
        self.call_resolved(call, known).await
    }

    /// Ask whether the agent may run one of its own tools.
    ///
    /// For an agent whose tools Tether does not run: it asks here before it
    /// runs one and says how it came out with [`Run::agent_tool_result`].
    /// The call is recorded under the server [`AGENT_SERVER`] and marked
    /// `external`, and policy decides on it like any other.
    ///
    /// Trace: `tool.call`, `policy.decision`, and for a call that is denied
    /// the failed `tool.result` and its `budget.tick` as well, which is what
    /// [`AgentCall::Denied`] hands back. A call that is allowed has no
    /// result until the agent reports one. Nothing is held while its tool
    /// runs, so other calls can be made in the meantime and their events
    /// land between this call and its result.
    pub async fn agent_tool_call(
        &mut self,
        id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<AgentCall, RunError> {
        let call = ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            server: AGENT_SERVER.to_owned(),
            arguments,
            external: true,
        };
        let (asked, denied) = self.open_call(&call, true).await?;
        match denied {
            Some(why) => {
                let result = failed(&call, why);
                self.emit(Some(asked.seq), EventType::ToolResult(result.clone()))
                    .await?;
                self.tick(asked.seq, None).await?;
                Ok(AgentCall::Denied(result))
            }
            None => {
                self.budget.tool_calls_used += 1;
                let waiting = AgentCallWaiting {
                    seq: asked.seq,
                    step: asked.step,
                    sent_ms: self.deps.clock.now_ms(),
                };
                self.agent_calls.insert(call.id, waiting);
                Ok(AgentCall::Allowed)
            }
        }
    }

    /// Record how a tool the agent ran itself came out.
    ///
    /// Trace: `tool.result` and `budget.tick`, answering the `tool.call`
    /// that [`Run::agent_tool_call`] recorded for `id` and in that call's
    /// step, whatever the run has done since. An `id` with no call waiting
    /// is [`RunError::NoSuchCall`] and records nothing.
    pub async fn agent_tool_result(
        &mut self,
        id: &str,
        content: serde_json::Value,
        is_error: bool,
    ) -> Result<ToolResult, RunError> {
        self.ensure_running()?;
        let Some(waiting) = self.agent_calls.remove(id) else {
            return Err(RunError::NoSuchCall(id.to_owned()));
        };
        let result = ToolResult {
            id: id.to_owned(),
            content: Payload::Inline(content),
            is_error,
            duration_ms: self.deps.clock.now_ms().saturating_sub(waiting.sent_ms),
        };
        // The result belongs to the step its call was made in.
        let now = std::mem::replace(&mut self.step, waiting.step);
        let written = async {
            self.emit(Some(waiting.seq), EventType::ToolResult(result.clone()))
                .await?;
            self.tick(waiting.seq, None).await
        }
        .await;
        self.step = now;
        written?;
        Ok(result)
    }

    /// The start of every tool call: the checks, the `tool.call`, the
    /// decision, and the ask if policy asks. Returns the `tool.call` event
    /// and, for a call that may not run, why. `known` is false for a tool
    /// nothing listed.
    async fn open_call(
        &mut self,
        call: &ToolCall,
        known: bool,
    ) -> Result<(Event, Option<String>), RunError> {
        self.ensure_running()?;
        self.check_kill().await?;
        self.fork_due().await?;
        self.posted_due(false).await?;
        self.check_budget().await?;
        let asked = self.emit(None, EventType::ToolCall(call.clone())).await?;

        let verdict = if known {
            self.deps.policy.decide(call, &self.ctx())
        } else {
            Decision::Deny {
                reason: format!("unknown tool {:?}", call.name),
            }
            .into()
        };
        self.record_decision(asked.seq, verdict.clone()).await?;

        let denied = match verdict.decision.clone() {
            Decision::Allow => None,
            Decision::Deny { reason } => Some(format!("denied by policy: {reason}")),
            Decision::Ask { prompt } => {
                let about = About::Tool {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                };
                match self.ask(asked.seq, prompt, &verdict, about).await? {
                    Answer::Allow => None,
                    Answer::Deny { by } => Some(format!("denied by {by}")),
                }
            }
        };
        Ok((asked, denied))
    }

    /// The body of a tool call Tether runs, once it is known which server
    /// owns the tool.
    async fn call_resolved(&mut self, call: ToolCall, known: bool) -> Result<ToolResult, RunError> {
        let (asked, denied) = self.open_call(&call, known).await?;
        let result = match denied {
            Some(why) => failed(&call, why),
            None => {
                self.budget.tool_calls_used += 1;
                self.fork_missed(format!(
                    "tool call {} {} is not in the recording",
                    call.name, call.arguments
                ));
                let sent_ms = self.deps.clock.now_ms();
                let outcome = self.deps.tools.call(&call).await;
                if outcome.is_err() {
                    // As for a model request: the call is in the trace and
                    // the run stops on it.
                    if let Some(why) = self.stopped_by_divergence() {
                        return Err(self.halt(format!("{DIVERGED}: {why}")).await);
                    }
                }
                let duration_ms = self.deps.clock.now_ms().saturating_sub(sent_ms);
                let mut result =
                    outcome.unwrap_or_else(|e| failed(&call, format!("tool error: {e}")));
                result.duration_ms = duration_ms;
                result
            }
        };

        // The trace may hold a blob reference; the agent gets the content.
        self.emit(Some(asked.seq), EventType::ToolResult(result.clone()))
            .await?;
        self.tick(asked.seq, None).await?;
        Ok(result)
    }

    /// The agent is done. Records `run.finished` and flushes the trace.
    ///
    /// A run whose launch its policy refused is finished the same way, by
    /// whoever was to start the program and did not: its `run.state` says
    /// `launch refused` with the reason, since no agent was ever done.
    pub async fn finish(mut self, outcome: serde_json::Value) -> Result<(), RunError> {
        self.ensure_running()?;
        // What is still waiting is applied and recorded: whoever asked is
        // told how it came out, and a replay finds it here.
        self.fork_due().await?;
        self.posted_due(false).await?;
        self.ensure_running()?;
        self.amends.0.close();
        self.steers.0.close();
        let reason = match &self.launch_refused {
            Some(why) => format!("launch refused: {why}"),
            None => "agent done".to_owned(),
        };
        self.transition(RunState::Finished, &reason).await?;
        self.tick_wall();
        let finished = json!({
            "outcome": outcome,
            "steps": self.step,
            "budget": self.budget,
        });
        self.emit(None, EventType::RunFinished(finished)).await?;
        self.trace.sync().await?;
        // Child processes of stdio servers stop with the run.
        self.deps.tools.shutdown().await;
        Ok(())
    }

    /// What `run.created` says of this run.
    fn created(&self, model_only: bool, steerable: bool) -> serde_json::Value {
        let run = self;
        let mut created = json!({
            "agent": run.agent,
            "model": { "provider": run.deps.model.id() },
            "policy": run.deps.policy.snapshot(),
            "sandbox": run.deps.sandbox.as_ref().map(|s| json!({"backend": s.sandbox.backend()})),
            // Every server behind the tool list, with the protocol version
            // each negotiated. The built-in sandbox reports `builtin`.
            "mcp_servers": run.deps.tools.servers(),
            "tools": run.tools.iter().map(|t| json!({
                "name": t.name,
                "server": t.server,
                "description": t.description,
                "input_schema": t.input_schema,
                "external": t.external,
            })).collect::<Vec<_>>(),
            "schema_version": SCHEMA_VERSION,
        });
        // A trace from before 0.5 has no `mcp_servers`, and its replay must
        // not grow one: a replay is equal to its recording.
        if created["mcp_servers"].as_array().is_some_and(Vec::is_empty) {
            if let Some(fields) = created.as_object_mut() {
                fields.remove("mcp_servers");
            }
        }
        // Only said when it is so, for the same reason.
        if model_only {
            created["model_only"] = json!(true);
        }
        if steerable {
            created["steerable"] = json!(true);
        }
        if let Some(from) = &self.launched_from {
            created["launched_from"] = json!(from);
        }
        created
    }

    fn ensure_running(&self) -> Result<(), RunError> {
        match self.state {
            RunState::Running => Ok(()),
            other => Err(RunError::NotRunning(other)),
        }
    }

    fn ctx(&self) -> RunCtx {
        RunCtx {
            step: self.step,
            agent: self.agent.clone(),
            budget: self.budget,
        }
    }

    /// Fill in the owning server from the tool list recorded at run start.
    /// The flag is false when no such tool was listed.
    fn resolve(&self, id: &str, name: &str, arguments: serde_json::Value) -> (ToolCall, bool) {
        let spec = self.tools.iter().find(|t| t.name == name);
        let call = ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            server: spec.map(|t| t.server.clone()).unwrap_or_default(),
            arguments,
            external: spec.is_some_and(|t| t.external),
        };
        (call, spec.is_some())
    }

    /// The recording this run is still keeping to, if it is a replay that
    /// has not diverged.
    fn replaying(&self) -> Option<&Arc<Timeline>> {
        self.deps
            .replay
            .as_ref()
            .filter(|timeline| !timeline.state.left())
    }

    /// Why this run is to halt as diverged, if it is a rerun that left its
    /// recording by asking something else and was not told to go on live.
    fn stopped_by_divergence(&self) -> Option<String> {
        self.deps.replay.as_ref()?.state.stopped()
    }

    /// Bring `wall_secs_used` up to date.
    ///
    /// A replay takes it from the recording: the elapsed time on the next
    /// recorded budget, so a budget check sees what the original check saw.
    /// A recorded halt on `max_wall_secs` carries the figure in its reason.
    fn tick_wall(&mut self) {
        if let Some(timeline) = self.replaying() {
            let ahead = timeline.events.iter().skip(self.cursor).take(2);
            let recorded = ahead.filter_map(|event| recorded_wall(&event.body)).next();
            if let Some(wall) = recorded {
                self.budget.wall_secs_used = wall;
            }
            return;
        }
        let now = self.deps.clock.now_ms();
        if self.deps.replay.is_some() && !self.rebased {
            // Just diverged: carry on from the recorded elapsed time.
            self.started_ms = now.saturating_sub(self.budget.wall_secs_used.saturating_mul(1000));
            self.rebased = true;
        }
        self.budget.wall_secs_used = now.saturating_sub(self.started_ms) / 1000;
    }

    /// Halt the way a recording was halted from outside: by its kill switch,
    /// or by anything else a replay cannot bring about itself. `checkpoint`
    /// says whether the recording checkpointed the finished step first.
    pub async fn halt_as_recorded(
        &mut self,
        reason: &str,
        checkpoint: bool,
    ) -> Result<(), RunError> {
        // A run waiting on an ask can be halted too. That is where a run is
        // left when the caller that was waiting for the answer goes away.
        match self.state {
            RunState::Running | RunState::Suspended => {}
            other => return Err(RunError::NotRunning(other)),
        }
        // An amend the recording has before its halt, with no call after
        // it to bring it back.
        self.posted_due(true).await?;
        if checkpoint && self.state == RunState::Running {
            self.checkpoint().await?;
        }
        self.posted_due(false).await?;
        self.halt(reason.to_owned()).await;
        Ok(())
    }

    /// Let go of the trace, and return once it is free.
    ///
    /// Dropping a run frees its trace as well, a moment afterwards: the
    /// writer finishes on its own thread. Whoever is about to open the
    /// same trace for writing, as a resume does, waits here instead of
    /// finding it still held.
    pub async fn release(self) {
        let _ = self.trace.close().await;
    }

    /// Write a `checkpoint` for the step just completed, if one is due.
    ///
    /// The checkpoint is the trace up to this event; `snapshot` adds the
    /// sandbox's own state when the backend can capture it. A backend that
    /// cannot, or a snapshot that fails, leaves it null: resume then rebuilds
    /// the sandbox by replaying the trace's writes.
    async fn checkpoint(&mut self) -> Result<(), RunError> {
        let due = self.checkpoint_every > 0
            && self.step > self.checkpointed
            && self.step.is_multiple_of(self.checkpoint_every);
        if !due {
            return Ok(());
        }
        self.checkpoint_now().await
    }

    /// Write a `checkpoint` for the step the run is on, due or not.
    async fn checkpoint_now(&mut self) -> Result<(), RunError> {
        let snapshot = match &self.deps.sandbox {
            Some(at) => match at.sandbox.snapshot(&at.handle).await {
                Ok(id) => Some(id.0),
                Err(SandboxError::Unsupported(_)) => None,
                Err(e) => {
                    tracing::warn!(step = self.step, "sandbox snapshot failed: {e}");
                    None
                }
            },
            None => None,
        };
        let body = EventType::Checkpoint {
            step: self.step,
            snapshot,
        };
        self.emit(None, body).await?;
        self.checkpointed = self.step;
        // A checkpoint is where a run is picked up after a crash, the
        // machine's included, so it has to be on disk and not just written.
        self.trace.sync().await?;
        Ok(())
    }

    /// Fork the run here, if this is where it is forked. Called between
    /// two of the agent's calls, never inside one.
    ///
    /// Two runs have a fork point. A rerun made to be a fork
    /// ([`RunConfig::fork`]) has it where its recording has given all it
    /// has: what the operator asked of the recorded run there is recorded
    /// first, then the fork, and the run is live from that event on. And a
    /// replay or rerun of such a run's trace has it where the recording
    /// has the marker, which is written again as it was.
    async fn fork_due(&mut self) -> Result<(), RunError> {
        if !matches!(self.state, RunState::Running) {
            return Ok(());
        }
        let Some(timeline) = self.replaying().cloned() else {
            return Ok(());
        };
        // The marker a recording has before its next call.
        let recorded = timeline
            .events
            .iter()
            .skip(self.cursor)
            .take_while(|event| {
                !matches!(
                    event.body,
                    EventType::ModelRequest(_) | EventType::ToolCall(_)
                )
            })
            .find(|event| tether_trace::resumed::is_fork(event));
        if let Some(Event {
            body: EventType::RunStateChanged { policy, .. },
            ..
        }) = recorded
        {
            let taken = match (policy, self.policy_given) {
                (Some(text), false) => match RulePolicy::from_toml(text) {
                    Ok(rules) => Some(Arc::new(rules) as Arc<dyn Policy>),
                    Err(e) => {
                        let why = format!("the policy on the recorded fork marker: {e}");
                        return Err(self.halt(why).await);
                    }
                },
                _ => None,
            };
            return self.forked(taken, policy.clone()).await;
        }
        if self.fork.is_none() || !timeline.state.spent() {
            return Ok(());
        }
        // Every answer given is not yet the end of the step: a call the
        // recording has with no result, one its policy refused, is still
        // the program's to make, under the policy that refused it.
        let more = timeline
            .events
            .iter()
            .skip(self.cursor)
            .any(|event| match &event.body {
                EventType::ModelRequest(_) => true,
                EventType::ToolCall(call) => call.server != TETHER_SERVER,
                _ => false,
            });
        if more {
            return Ok(());
        }
        self.posted_due(true).await?;
        let Some(fork) = self.fork.take() else {
            return Ok(());
        };
        // Everything from here is this run's own, at the time it happens.
        timeline.state.end();
        let (rules, text) = fork.policy.unzip();
        self.forked(rules, text).await?;
        if let Some(note) = fork.note {
            self.steered += 1;
            let id = format!("steer-{}-{}", self.deps.clock.now_ms(), self.steered);
            self.post_note(note, id).await?;
        }
        Ok(())
    }

    /// A call is about to be answered with the fork still to be made. If
    /// the recording has no answers left for it, the program has left the
    /// recording short of the fork point, which is a divergence and never
    /// the recording's end: nothing is answered live before the fork.
    fn fork_missed(&self, why: String) {
        if self.fork.is_none() {
            return;
        }
        if let Some(timeline) = self.replaying() {
            if timeline.state.spent() {
                timeline.state.diverge(why);
            }
        }
    }

    /// Record the fork marker and its tick, and take up `rules` if the
    /// fork brings a policy: its limits, with what has been used so far
    /// against them, and none of the amends made under the one before.
    async fn forked(
        &mut self,
        rules: Option<Arc<dyn Policy>>,
        policy: Option<String>,
    ) -> Result<(), RunError> {
        let body = EventType::RunStateChanged {
            state: RunState::Running,
            reason: tether_trace::fork::FORKED.to_owned(),
            policy,
        };
        let marker = self.emit(None, body).await?;
        if let Some(rules) = rules {
            let mut budget = rules.limits().fresh();
            budget.tokens_used = self.budget.tokens_used;
            budget.usd_used = self.budget.usd_used;
            budget.wall_secs_used = self.budget.wall_secs_used;
            budget.tool_calls_used = self.budget.tool_calls_used;
            self.budget = budget;
            self.deps.policy = rules;
        }
        self.tick(marker.seq, None).await
    }

    /// Do what the operator has posted and is due at this event boundary:
    /// apply the budget amends, record the notes.
    ///
    /// A live run takes them from its queues. A replay that is keeping to
    /// its recording takes them from there: one is due where the recording
    /// has its `tool.call` next. `inside_call` is true while the run waits
    /// on an ask, where the events of the call under way are still to come
    /// and only one recorded right here is due.
    async fn posted_due(&mut self, inside_call: bool) -> Result<(), RunError> {
        if !matches!(self.state, RunState::Running | RunState::Suspended) {
            return Ok(());
        }
        if self.replaying().is_some() {
            while let Some((at, id, asked)) = self.recorded_posted(inside_call) {
                match asked {
                    Asked::Amend(amend) => {
                        self.amend(amend, id).await?;
                    }
                    Asked::Note(note) => {
                        self.post_note(note, id).await?;
                    }
                    Asked::Launch => {
                        self.launch_as(id).await?;
                    }
                }
                if self.cursor <= at {
                    // The recording was left behind while doing it.
                    break;
                }
            }
            return Ok(());
        }
        while let Some((amend, told)) = self.amends.0.next() {
            self.amended += 1;
            let id = format!("amend-{}-{}", self.deps.clock.now_ms(), self.amended);
            let amended = self.amend(amend, id).await?;
            // Nobody waiting is no reason not to have applied it.
            let _ = told.send(amended);
        }
        while let Some((note, told)) = self.steers.0.next() {
            self.steered += 1;
            let id = format!("steer-{}-{}", self.deps.clock.now_ms(), self.steered);
            let posted = self.post_note(note, id).await?;
            let _ = told.send(posted);
        }
        Ok(())
    }

    /// What a recording has the operator asking next, with where its
    /// `tool.call` is and the id it was recorded under. A replay uses that
    /// id again and makes none of its own.
    fn recorded_posted(&self, inside_call: bool) -> Option<(usize, String, Asked)> {
        let timeline = self.replaying()?;
        let mut ahead = timeline.events.iter().enumerate().skip(self.cursor);
        let starts_a_call = |event: &Event| {
            matches!(
                event.body,
                EventType::ModelRequest(_) | EventType::ToolCall(_)
            )
        };
        let (at, event) = if inside_call {
            ahead.next()?
        } else {
            ahead.find(|(_, event)| starts_a_call(event))?
        };
        let EventType::ToolCall(call) = &event.body else {
            return None;
        };
        if call.server != TETHER_SERVER {
            return None;
        }
        // Who asked is on the event an allow wrote, or for one that was
        // refused at the end of the reason its result gives.
        let its = timeline.events[at + 1..]
            .iter()
            .take_while(|later| !starts_a_call(later))
            .filter(|later| later.parent == Some(event.seq));
        let mut by = "operator".to_owned();
        let mut detail = AnswerDetail::default();
        for later in its {
            match &later.body {
                EventType::BudgetAmend {
                    by: recorded,
                    device,
                    signature,
                    signature_alg,
                    note,
                    ..
                } => {
                    by.clone_from(recorded);
                    detail = AnswerDetail {
                        device: device.clone(),
                        signature: signature.clone(),
                        signature_alg: signature_alg.clone(),
                        note: note.clone(),
                    };
                    break;
                }
                EventType::SteerNote {
                    by: recorded,
                    device,
                    signature,
                    signature_alg,
                    ..
                } => {
                    by.clone_from(recorded);
                    detail = AnswerDetail {
                        device: device.clone(),
                        signature: signature.clone(),
                        signature_alg: signature_alg.clone(),
                        note: None,
                    };
                    break;
                }
                EventType::ToolResult(ToolResult {
                    content: Payload::Inline(text),
                    is_error: true,
                    ..
                }) => {
                    if let Some((_, who)) = text.as_str().and_then(|text| text.rsplit_once(" by "))
                    {
                        who.clone_into(&mut by);
                    }
                }
                _ => {}
            }
        }
        let asked = match call.name.as_str() {
            BUDGET_AMEND => Asked::Amend(Amend {
                field: Field::parse(call.arguments["field"].as_str()?)?,
                to: call.arguments["to"].as_number()?.clone(),
                by,
                detail,
            }),
            STEER => Asked::Note(Note {
                text: call.arguments["text"].as_str()?.to_owned(),
                by,
                detail,
            }),
            // Who launched it is in `run.created`, which the replay has.
            LAUNCH if self.launched_from.is_some() => Asked::Launch,
            _ => return None,
        };
        Some((at, call.id.clone(), asked))
    }

    /// Put the launch this run was made by to its policy, before the
    /// program is started: `run.created` says the run was launched, and
    /// this is where the policy says whether it may be. The caller starts
    /// the program only if the answer is yes, and finishes the run if it
    /// is no, so a refused launch is a trace that says so and nothing else.
    ///
    /// Trace: `tool.call` on the `tether` server with the agent's name as
    /// its argument, `policy.decision`, `tool.result`. The task is in none
    /// of them. As with an amend, a rule that says `ask` refuses it.
    ///
    /// A rerun that is launched again makes the launch where its recording
    /// has it, under the recorded id, and it is decided again by the
    /// policy the run is held to there.
    pub async fn launch(&mut self) -> Result<Launched, RunError> {
        self.ensure_running()?;
        if let Some((_, id, Asked::Launch)) = self.recorded_posted(false) {
            return self.launch_as(id).await;
        }
        let id = format!("launch-{}", self.deps.clock.now_ms());
        self.launch_as(id).await
    }

    async fn launch_as(&mut self, id: String) -> Result<Launched, RunError> {
        let Some(from) = self.launched_from.clone() else {
            return Err(RunError::NotLaunched);
        };
        let call = ToolCall {
            id: id.clone(),
            name: LAUNCH.to_owned(),
            server: TETHER_SERVER.to_owned(),
            arguments: json!({ "name": from.agent }),
            external: false,
        };
        let asked = self.emit(None, EventType::ToolCall(call.clone())).await?;

        let (verdict, asking) = self.deps.policy.decide(&call, &self.ctx()).for_operator();
        self.record_decision(asked.seq, verdict.clone()).await?;

        let (result, reason) = match verdict.decision {
            Decision::Deny { reason } => {
                let by = match (&verdict.rule, asking) {
                    (Some(rule), true) => format!("denied by rule {rule} (ask_unsupported)"),
                    (Some(rule), false) => format!("denied by rule {rule}"),
                    (None, _) => "denied by policy".to_owned(),
                };
                (
                    failed(&call, format!("{by}: launch by {}", from.by)),
                    reason,
                )
            }
            // Never an ask by here.
            Decision::Allow | Decision::Ask { .. } => {
                let said = format!("{} launched by {}", from.agent, from.by);
                let result = ToolResult {
                    id,
                    content: Payload::Inline(said.into()),
                    is_error: false,
                    duration_ms: 0,
                };
                (result, String::new())
            }
        };
        let allowed = !result.is_error;
        if !allowed {
            self.launch_refused = Some(reason.clone());
        }
        self.emit(Some(asked.seq), EventType::ToolResult(result))
            .await?;
        Ok(Launched {
            seq: asked.seq,
            allowed,
            rule: verdict.rule,
            reason,
        })
    }

    /// Record one note and, if policy allows it, keep it for the agent.
    ///
    /// Trace: `tool.call` on the `tether` server with the text as its
    /// argument, `policy.decision`, `steer.note` when the decision is
    /// allow, `tool.result`. No `budget.tick`: nothing was spent and no
    /// limit moved. It is not one of the agent's tool calls and does not
    /// count as one. As with an amend, a rule that says `ask` refuses it.
    async fn post_note(&mut self, note: Note, id: String) -> Result<Posted, RunError> {
        let call = ToolCall {
            id: id.clone(),
            name: STEER.to_owned(),
            server: TETHER_SERVER.to_owned(),
            arguments: json!({ "text": note.text }),
            external: false,
        };
        let asked = self.emit(None, EventType::ToolCall(call.clone())).await?;

        let (verdict, asking) = self.deps.policy.decide(&call, &self.ctx()).for_operator();
        self.record_decision(asked.seq, verdict.clone()).await?;

        let (result, reason) = match verdict.decision {
            Decision::Deny { reason } => {
                let by = match (&verdict.rule, asking) {
                    (Some(rule), true) => format!("denied by rule {rule} (ask_unsupported)"),
                    (Some(rule), false) => format!("denied by rule {rule}"),
                    (None, _) => "denied by policy".to_owned(),
                };
                (failed(&call, format!("{by}: note by {}", note.by)), reason)
            }
            // Never an ask by here.
            Decision::Allow | Decision::Ask { .. } => {
                let body = EventType::SteerNote {
                    id: id.clone(),
                    text: note.text.clone(),
                    by: note.by.clone(),
                    device: note.detail.device,
                    signature: note.detail.signature,
                    signature_alg: note.detail.signature_alg,
                };
                self.emit(Some(asked.seq), body).await?;
                let result = ToolResult {
                    id: id.clone(),
                    content: Payload::Inline(format!("note {id} posted by {}", note.by).into()),
                    is_error: false,
                    duration_ms: 0,
                };
                self.notes.push(Steer {
                    id: id.clone(),
                    text: note.text,
                    by: note.by,
                });
                (result, String::new())
            }
        };
        let allowed = !result.is_error;
        self.emit(Some(asked.seq), EventType::ToolResult(result))
            .await?;
        Ok(Posted {
            id,
            seq: asked.seq,
            allowed,
            rule: verdict.rule,
            reason,
        })
    }

    /// Record one budget amend and, if policy allows it, make it the limit.
    ///
    /// Trace: `tool.call` on the `tether` server, `policy.decision`,
    /// `budget.amend` when the decision is allow, `tool.result`,
    /// `budget.tick`. It is not one of the agent's tool calls and does not
    /// count as one. An amend cannot wait to be asked about, so a rule
    /// that says `ask` refuses it, and the decision recorded is a deny
    /// whose reason starts `ask_unsupported`.
    async fn amend(&mut self, amend: Amend, id: String) -> Result<Amended, RunError> {
        let field = amend.field.name();
        let call = ToolCall {
            id,
            name: BUDGET_AMEND.to_owned(),
            server: TETHER_SERVER.to_owned(),
            arguments: json!({ "field": field, "to": amend.to }),
            external: false,
        };
        let asked = self.emit(None, EventType::ToolCall(call.clone())).await?;

        let (verdict, asking) = self.deps.policy.decide(&call, &self.ctx()).for_operator();
        self.record_decision(asked.seq, verdict.clone()).await?;

        let what = format!("amend of {field} to {} by {}", amend.to, amend.by);
        let (result, reason) = match verdict.decision {
            Decision::Deny { reason } => {
                let by = match (&verdict.rule, asking) {
                    (Some(rule), true) => format!("denied by rule {rule} (ask_unsupported)"),
                    (Some(rule), false) => format!("denied by rule {rule}"),
                    (None, _) => "denied by policy".to_owned(),
                };
                (failed(&call, format!("{by}: {what}")), reason)
            }
            // Never an ask by here.
            Decision::Allow | Decision::Ask { .. } => {
                let from = amend.field.limit(&self.budget);
                amend.field.set(&mut self.budget, &amend.to);
                let before = match &from {
                    Some(from) => format!("from {from}"),
                    None => "from no limit".to_owned(),
                };
                let body = EventType::BudgetAmend {
                    field: field.to_owned(),
                    from,
                    to: amend.to.clone(),
                    by: amend.by.clone(),
                    device: amend.detail.device,
                    signature: amend.detail.signature,
                    signature_alg: amend.detail.signature_alg,
                    // An empty note is no note.
                    note: amend.detail.note.filter(|note| !note.trim().is_empty()),
                };
                self.emit(Some(asked.seq), body).await?;
                let result = ToolResult {
                    id: call.id.clone(),
                    content: Payload::Inline(format!("{what}, {before}").into()),
                    is_error: false,
                    duration_ms: 0,
                };
                (result, String::new())
            }
        };
        let allowed = !result.is_error;
        self.emit(Some(asked.seq), EventType::ToolResult(result))
            .await?;
        self.tick(asked.seq, None).await?;
        Ok(Amended {
            seq: asked.seq,
            allowed,
            rule: verdict.rule,
            reason,
        })
    }

    /// Halt if the kill switch is tripped. Like the budget check this runs
    /// ahead of a call's first event: a call already in flight finishes and
    /// is recorded, and the run stops at the boundary after it.
    async fn check_kill(&mut self) -> Result<(), RunError> {
        match self.deps.kill.tripped() {
            Some(why) => Err(self.halt(format!("kill switch: {why}")).await),
            None => Ok(()),
        }
    }

    /// Halt if a budget is spent. Runs before every model and tool call,
    /// ahead of its first event, so a halted run ends on an event boundary
    /// and the refused call is not half recorded.
    async fn check_budget(&mut self) -> Result<(), RunError> {
        self.tick_wall();
        match budget::tripped(&self.budget) {
            Some(tripped) => Err(self.halt(format!("budget exceeded: {tripped}")).await),
            None => Ok(()),
        }
    }

    /// Record the budget after the call that `parent` asked for, with what
    /// the call cost if it was a priced model call.
    async fn tick(&mut self, parent: u64, price: Option<Price>) -> Result<(), RunError> {
        self.tick_wall();
        let body = EventType::BudgetTick {
            budget: self.budget,
            price,
        };
        self.emit(Some(parent), body).await?;
        Ok(())
    }

    async fn put_json<T: serde::Serialize>(&self, value: &T) -> Result<String, RunError> {
        let encoded = serde_json::to_vec(value).map_err(TraceError::from)?;
        Ok(self.trace.put_blob(encoded).await?)
    }

    async fn emit(&mut self, parent: Option<u64>, mut body: EventType) -> Result<Event, RunError> {
        // A replay writes each event with the time the recording gave its
        // counterpart, and with its recorded timings. The counterpart is the
        // next recorded event of the same kind within the same call: under a
        // changed policy a call can have more or fewer events than it had,
        // and the ones it still has line up. An event with no counterpart
        // takes the time of the one before it.
        let mut ts = None;
        if let Some(timeline) = self.replaying() {
            let ahead = timeline.events.iter().enumerate().skip(self.cursor);
            let mut found = None;
            for (at, old) in ahead {
                if discriminant(&old.body) == discriminant(&body) {
                    found = Some((at, old));
                    break;
                }
                // Do not look past the start of the next call.
                if matches!(
                    old.body,
                    EventType::ModelRequest(_) | EventType::ToolCall(_)
                ) {
                    break;
                }
            }
            if let Some((at, old)) = found {
                let (old_ts, wall) = (old.ts, restore(&mut body, &old.body));
                self.cursor = at + 1;
                self.recorded_ts = Some(old_ts);
                if let Some(wall) = wall {
                    self.budget.wall_secs_used = wall;
                }
            }
            ts = self.recorded_ts;
        }
        let ts = ts.unwrap_or_else(|| {
            let nanos = i128::from(self.deps.clock.now_ms()) * 1_000_000;
            OffsetDateTime::from_unix_timestamp_nanos(nanos).unwrap_or(OffsetDateTime::UNIX_EPOCH)
        });
        let event = NewEvent {
            ts,
            step: self.step,
            agent: self.agent.clone(),
            parent,
            body,
        };
        Ok(self.trace.append(event).await?)
    }

    async fn record_decision(&mut self, subject: u64, verdict: Verdict) -> Result<(), RunError> {
        self.tick_wall();
        let body = EventType::PolicyDecision {
            subject,
            rule: verdict.rule,
            decision: verdict.decision,
            budget: self.budget,
        };
        self.emit(Some(subject), body).await?;
        Ok(())
    }

    async fn transition(&mut self, state: RunState, reason: &str) -> Result<(), RunError> {
        let body = EventType::RunStateChanged {
            state,
            reason: reason.to_owned(),
            policy: None,
        };
        self.emit(None, body).await?;
        self.state = state;
        Ok(())
    }

    /// Move to `Halted` and return the error to hand back. If the trace
    /// itself cannot be written, that error wins.
    async fn halt(&mut self, reason: String) -> RunError {
        let outcome = match self.transition(RunState::Halted, &reason).await {
            Ok(()) => RunError::Halted { reason },
            Err(e) => e,
        };
        // Nothing more is applied to it: whoever waits on an amend is told.
        self.amends.0.close();
        // A halted run is waiting to be resumed: what it did must be on disk.
        let _ = self.trace.sync().await;
        self.deps.tools.shutdown().await;
        outcome
    }

    /// Record a `policy.ask`, suspend, and wait for the answerer.
    ///
    /// An answer is recorded as `policy.answer` and the run goes back to
    /// `Running`. The kill switch halts the run while it waits. With no
    /// answer the run halts too, unless the rule that asked
    /// set `on_timeout = "deny"`: then the timeout is recorded as a denial
    /// answered by `"timeout"` and the run goes on.
    async fn ask(
        &mut self,
        subject: u64,
        prompt: String,
        verdict: &Verdict,
        about: About,
    ) -> Result<Answer, RunError> {
        let request = AskRequest {
            subject,
            prompt: prompt.clone(),
            rule: verdict.rule.clone(),
            timeout_secs: self.deps.policy.ask_timeout_secs(),
            about: Some(about),
        };
        // Before the ask can be seen, so that an answer cannot arrive
        // ahead of whoever is to take it.
        self.deps.answerer.expect(&request);
        self.emit(Some(subject), EventType::PolicyAsk { subject, prompt })
            .await?;
        self.transition(RunState::Suspended, "policy.ask").await?;
        // A replay has the amends a recording took while it waited here.
        self.posted_due(true).await?;

        // A suspended run is between events, so the kill switch can stop it
        // here without waiting for the answer, and a budget amend lands.
        let answerer = self.deps.answerer.clone();
        let kill = self.deps.kill.clone();
        let outcome = {
            let answer = answerer.answer(&request);
            tokio::pin!(answer);
            loop {
                tokio::select! {
                    outcome = &mut answer => break Ok(outcome),
                    () = tokio::time::sleep(KILL_POLL) => {
                        if let Some(why) = kill.tripped() {
                            break Err(why);
                        }
                        self.posted_due(true).await?;
                    }
                }
            }
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(why) => return Err(self.halt(format!("kill switch: {why}")).await),
        };

        let (allow, answered_by, detail) = match outcome {
            AskOutcome::Answered {
                allow,
                answered_by,
                detail,
            } => (allow, answered_by, detail),
            AskOutcome::Unanswered { .. } if verdict.on_timeout == OnTimeout::Deny => {
                (false, "timeout".to_owned(), AnswerDetail::default())
            }
            AskOutcome::Unanswered { waited_secs } => {
                let reason = format!("ask unanswered after {waited_secs} s");
                return Err(self.halt(reason).await);
            }
        };
        // An empty note is no note.
        let note = detail.note.filter(|note| !note.trim().is_empty());
        let body = EventType::PolicyAnswer {
            subject,
            answered_by: answered_by.clone(),
            allow,
            device: detail.device,
            signature: detail.signature,
            signature_alg: detail.signature_alg,
            note: note.clone(),
        };
        self.emit(Some(subject), body).await?;
        let reason = if allow { "ask allowed" } else { "ask denied" };
        self.transition(RunState::Running, reason).await?;
        Ok(if allow {
            Answer::Allow
        } else {
            Answer::Deny {
                by: match note {
                    Some(note) => format!("{answered_by}: {note}"),
                    None => answered_by,
                },
            }
        })
    }
}

/// The elapsed wall time a recorded event carries, if it carries one.
fn recorded_wall(body: &EventType) -> Option<u64> {
    match body {
        EventType::PolicyDecision { budget, .. } | EventType::BudgetTick { budget, .. } => {
            Some(budget.wall_secs_used)
        }
        EventType::RunFinished(data) => data["budget"]["wall_secs_used"].as_u64(),
        // "budget exceeded: max_wall_secs (301 of 300)"
        EventType::RunStateChanged {
            state: RunState::Halted,
            reason,
            ..
        } => reason
            .strip_prefix("budget exceeded: max_wall_secs (")?
            .split(' ')
            .next()?
            .parse()
            .ok(),
        _ => None,
    }
}

/// Put the recorded values of everything that came from a clock or a
/// sandbox into `body`, an event of the same kind about to be written in the
/// same place. Returns the recorded elapsed wall time if the event has one.
fn restore(body: &mut EventType, old: &EventType) -> Option<u64> {
    match (body, old) {
        (EventType::ModelResponse(new), EventType::ModelResponse(old)) => {
            new.latency_ms = old.latency_ms;
        }
        (EventType::ToolResult(new), EventType::ToolResult(old)) => {
            new.duration_ms = old.duration_ms;
        }
        (
            EventType::PolicyDecision { budget: new, .. },
            EventType::PolicyDecision { budget: old, .. },
        )
        | (EventType::BudgetTick { budget: new, .. }, EventType::BudgetTick { budget: old, .. }) => {
            new.wall_secs_used = old.wall_secs_used;
        }
        (EventType::RunFinished(new), EventType::RunFinished(old)) => {
            if let Some(wall) = old["budget"]["wall_secs_used"].as_u64() {
                new["budget"]["wall_secs_used"] = json!(wall);
            }
        }
        (
            EventType::Checkpoint { snapshot: new, .. },
            EventType::Checkpoint { snapshot: old, .. },
        ) => {
            new.clone_from(old);
        }
        (EventType::RunCreated(new), EventType::RunCreated(old)) => {
            new["sandbox"] = old["sandbox"].clone();
        }
        _ => {}
    }
    recorded_wall(old)
}
