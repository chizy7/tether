//! Rerunning an agent: its own program started again, and answered from a
//! recording of an earlier run of it.
//!
//! `tether replay` reads the requests out of a trace and makes them again;
//! the program that made them is never started. A rerun starts it. The
//! program attaches to a run made here, and every model request and tool
//! call it makes is answered from the recording for as long as it asks what
//! it asked before. Nothing is asked of the provider and no tool runs, so
//! that part costs nothing. Then one of two things happens:
//!
//! - The recording ends: the program has been given everything in it and
//!   asks for more. From there the run is live, with the real model and
//!   real tools, in a fresh workspace brought to where the recording left
//!   its own.
//! - The program diverges: it asks something the recording has no answer
//!   to, with recorded answers still not given. The request is recorded and
//!   the run halts on it, with a reason that starts with
//!   [`DIVERGED`](crate::run::DIVERGED), unless the caller said to carry on
//!   live from there.
//!
//! The run has a trace of its own, complete in itself: the program's
//! requests are recorded as it makes them. Its `run.created` names the
//! recording as `parent` with `mode` set to `rerun`.
//!
//! A rerun is for runs whose tools Tether ran. A program that runs its own
//! tools would run them again for real while its model calls were answered
//! from the recording, so such a recording is refused by [`Prepared::new`],
//! before anything is started.
//!
//! [`Prepared::new`] refuses and settles the policy, and
//! [`Prepared::start`] makes the run. Starting the program and serving its
//! calls are the caller's: the core has no loop and starts nothing.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tether_mcp::sandbox_server::{SandboxServer, SERVER};
use tether_mcp::McpClient;
use tether_models::ModelAdapter;
use tether_policy::config::McpServerConfig;
use tether_policy::{KillSwitch, Policy, RulePolicy};
use tether_sandbox::process::ProcessSandbox;
use tether_sandbox::{Sandbox, SandboxSpec};
use tether_types::{EventType, ForkParent, LaunchedFrom, RunId, RunState, RERUN, TETHER_SERVER};

use crate::replay::{Driver, Live, Recording, ReplayState};
use crate::resume::{refused, settle_policy, ResumeError};
use crate::run::{ForkAt, Run, RunConfig, RunDeps, SandboxRef, DIVERGED};
use crate::steer::Note;
use crate::{tools, Answerer, Clock};

/// What a call to a tool of a server that was not started is told.
const WITHHELD: &str = "it is named by the policy recorded in the trace, and a trace is not \
                        trusted to start programs";

/// Why `recording` cannot be rerun, if it cannot.
///
/// These are about what the recording is, and are the same whatever is
/// asked: a rerun has no way round them.
pub fn refusal(recording: &Recording) -> Option<String> {
    if recording.model_only() {
        return Some(
            "the run was model-only: its agent ran its own tools, and run again it would run \
             them again for real while its model calls were answered from the recording"
                .into(),
        );
    }
    if recording.agent_ran_tools() {
        return Some(
            "the run's agent ran tools of its own (`tether run --endpoint`), and run again it \
             would run them again for real while its model calls were answered from the \
             recording"
                .into(),
        );
    }
    if recording.parent().is_some() {
        return Some(
            "it is a fork that keeps its parent by reference, and what carried it on was \
             Tether's own loop, so there is no program's run in it to go over again. Its \
             parent can be rerun"
                .into(),
        );
    }
    if recording.resumed() {
        return Some(
            "it was resumed, and what carried it on from there was Tether's own loop, not \
             the agent's program"
                .into(),
        );
    }
    let asked = recording
        .events()
        .iter()
        .any(|event| matches!(event.body, EventType::ModelRequest(_)));
    if !asked {
        return Some(
            "it has no model request, so there is nothing to answer a program from".into(),
        );
    }
    None
}

/// A rerun worked out and not yet begun: nothing has been started and
/// nothing written.
pub struct Prepared {
    recording: Recording,
    /// The rules the run is held to. `None` when the recording has no
    /// policy file and none was given: the decisions it recorded are then
    /// played back, and past its end every call asks.
    rules: Option<RulePolicy>,
    changed: bool,
    live_after_divergence: bool,
    /// The caller gave the policy the run is held to, the same text as
    /// the recording's or not. A policy on a fork marker in the recording
    /// is then never taken up: the caller's holds throughout.
    policy_given: bool,
    /// Set for a fork: where, and what happens there.
    fork: Option<Fork>,
    /// Set when the program is started for this run from the `[[agent]]`
    /// table the recorded run was launched from. See [`Prepared::launched`].
    launched_from: Option<LaunchedFrom>,
}

/// A rerun that is a fork: answered from its recording to the end of a
/// step, and forked there.
struct Fork {
    /// What `run.created` names: the recording, the step, and the event
    /// and chain hash the step ends on.
    parent: ForkParent,
    /// The policy the fork is held to from there, with its text, if it
    /// was given one other than the recording's.
    policy: Option<(RulePolicy, String)>,
    note: Option<Note>,
}

/// What a rerun is started with: what answers once it has left its
/// recording.
pub struct RerunWith {
    /// The model that answers then.
    pub model: Arc<dyn ModelAdapter>,
    /// Who is asked what the recording has no answer to.
    pub answerer: Arc<dyn Answerer>,
    pub clock: Arc<dyn Clock>,
    /// Start the MCP servers the policy names, if the run comes to need
    /// them. Off, a call to one of their tools is a failed call that says
    /// why. See [`Prepared::servers`].
    pub start_servers: bool,
}

/// A rerun that is running, waiting for its program.
pub struct Started {
    pub run: Run,
    /// Whether the run has left its recording, and why.
    pub state: Arc<ReplayState>,
    /// Stops the run. The run already watches it.
    pub kill: KillSwitch,
    /// Where its tools work once it is live. Empty until then.
    pub workspace: PathBuf,
}

impl Prepared {
    /// Work out how a rerun of `recording` starts, or why it cannot.
    ///
    /// The run is held to the policy in the recording, evaluated again as
    /// a replay evaluates it, unless `policy` gives another as the text of
    /// its file. `live_after_divergence` says what a divergence does: hand
    /// the run to the live model and tools, or halt it.
    pub fn new(
        recording: Recording,
        policy: Option<String>,
        live_after_divergence: bool,
    ) -> Result<Self, ResumeError> {
        if let Some(why) = refusal(&recording) {
            return Err(ResumeError::Refused(format!(
                "this run cannot be rerun: {why}"
            )));
        }
        let policy_given = policy.is_some();
        // The policy the recorded run started under: one it took up at a
        // fork marker is taken up there again.
        let (rules, changed) = match (recording.first_policy_toml(), policy) {
            (None, None) => (None, false),
            (in_force, given) => {
                let (rules, changed) = settle_policy(in_force, given)?;
                (Some(rules), changed.is_some())
            }
        };
        Ok(Self {
            recording,
            rules,
            changed,
            live_after_divergence,
            policy_given,
            fork: None,
            launched_from: None,
        })
    }

    /// Work out how a fork of `recording` at the end of `step` starts when
    /// the agent's program is to be run again, or why it cannot.
    ///
    /// The program is answered from the recording up to the end of `step`,
    /// held to the policy the recorded run was held to, so that part comes
    /// out as it was recorded. There the run is forked: it takes up
    /// `policy`, if one is given as the text of its file, `note` is
    /// recorded for the agent's next reading of its notes, and the program
    /// goes on against the live model and tools with what the recorded run
    /// had used by then counted against it. A program that asks something
    /// else before the end of `step` has not got to the fork point: the
    /// run halts there as diverged, and is never carried on live early.
    pub fn fork(
        recording: Recording,
        step: u64,
        policy: Option<String>,
        note: Option<Note>,
    ) -> Result<Self, ResumeError> {
        if let Some(why) = refusal(&recording) {
            return Err(ResumeError::Refused(format!(
                "this run cannot be rerun: {why}"
            )));
        }
        let point = recording.rerun_point(step).map_err(|e| match e {
            crate::replay::ReplayError::Invalid(why) => {
                ResumeError::Refused(format!("this run cannot be forked there: {why}"))
            }
            other => other.into(),
        })?;
        let kept = point.kept;
        if note.is_some() && !kept.steerable() {
            return Err(ResumeError::Refused(
                "the note would be read by nobody: the recorded run's program does not read \
                 notes (its run was not made steerable), and the same program is run again"
                    .into(),
            ));
        }
        let in_force = kept.policy_toml();
        let rules = match in_force {
            Some(_) => Some(settle_policy(in_force, None)?.0),
            None => None,
        };
        let given = match policy {
            Some(text) => match settle_policy(in_force, Some(text))? {
                (given, Some(text)) => Some((given, text)),
                (_, None) => None,
            },
            None => None,
        };
        Ok(Self {
            changed: given.is_some(),
            recording: kept,
            rules,
            live_after_divergence: false,
            // The fork's policy comes in at its own fork point.
            policy_given: false,
            fork: Some(Fork {
                parent: point.parent,
                policy: given,
                note,
            }),
            launched_from: None,
        })
    }

    /// Say that the program is started for this run from the `[[agent]]`
    /// table the recorded run was launched from, and by whom: `from` goes
    /// into the new run's `run.created`, with the hash of the task given
    /// this time. The run then makes the launch again where the recording
    /// has it, through its policy: call [`Run::launch`] before starting the
    /// program, and start it only if that allows it.
    ///
    /// Refused for a recording that was not launched, or was launched from
    /// another table: there is no launch in it to make again.
    pub fn launched(mut self, from: LaunchedFrom) -> Result<Self, ResumeError> {
        match self.recording.launched_from() {
            Some(recorded) if recorded.agent == from.agent => {}
            Some(recorded) => {
                return Err(ResumeError::Refused(format!(
                    "the recorded run was launched from [[agent]] {:?}, not {:?}",
                    recorded.agent, from.agent
                )));
            }
            None => {
                return Err(ResumeError::Refused(
                    "the recorded run was not launched from an [[agent]] table".into(),
                ));
            }
        }
        self.launched_from = Some(from);
        Ok(self)
    }

    /// The rules the run is held to once it is live: a fork's own policy
    /// if it has one, or the recording's.
    fn live_rules(&self) -> Option<&RulePolicy> {
        match &self.fork {
            Some(Fork {
                policy: Some((rules, _)),
                ..
            }) => Some(rules),
            _ => self.rules.as_ref(),
        }
    }

    /// Whether the run is held to a policy other than the recording's.
    pub fn policy_changed(&self) -> bool {
        self.changed
    }

    /// The MCP servers the recording had. They are started only if the run
    /// leaves its recording and calls one of their tools, and only with
    /// [`RerunWith::start_servers`]: starting a stdio server is running a
    /// command, and without a policy file of the caller's these come out
    /// of a trace.
    pub fn servers(&self) -> &[McpServerConfig] {
        self.live_rules()
            .map(|rules| rules.config().mcp_servers.as_slice())
            .unwrap_or_default()
    }

    /// How long the run may go without a call from its program before it
    /// is taken to be abandoned, if its policy says.
    pub fn idle_timeout(&self) -> Option<std::time::Duration> {
        self.live_rules()
            .and_then(|rules| rules.config().budget.idle_timeout())
    }

    /// Whether the recorded run's agent read the notes posted to it. The
    /// rerun is steerable if so: the same program is asking.
    pub fn steerable(&self) -> bool {
        self.recording.steerable()
    }

    /// What the rerun's `run.created` will name as its `parent`: the
    /// recording, its last step, its last event and its chain hash there.
    /// For a fork, the step it is forked at and the event that step ends
    /// on.
    pub fn parent(&self) -> ForkParent {
        if let Some(fork) = &self.fork {
            return fork.parent.clone();
        }
        // The trace's own numbering: the recording is no fork.
        let events = self.recording.events();
        let last = events.last();
        ForkParent {
            run_id: events.first().map(|e| e.run.0.clone()).unwrap_or_default(),
            step: events.iter().map(|e| e.step).max().unwrap_or(0),
            seq: last.map_or(0, |e| e.seq),
            hash: last.map(|e| e.hash.clone()).unwrap_or_default(),
            mode: Some(RERUN.to_owned()),
        }
    }

    /// Create the rerun's trace at `trace` under the id `run`, and the run
    /// that a program attaches to.
    ///
    /// Until the run leaves its recording nothing is started: no server is
    /// connected and no tool runs. The sandbox is a fresh workspace beside
    /// the new trace, `<trace>.workspace`, never the recorded run's. Before
    /// the first live tool call it is brought to where the recording left
    /// its own by running again the calls that were answered from it;
    /// calls to an external server are never made a second time.
    pub async fn start(
        self,
        trace: &Path,
        run: RunId,
        with: RerunWith,
    ) -> Result<Started, ResumeError> {
        if trace.exists() {
            return Err(refused(
                trace.display(),
                "it is there already, and a trace is never written over",
            ));
        }
        let parent = self.parent();
        let named: Vec<McpServerConfig> = self.servers().to_vec();
        let Self {
            recording,
            rules,
            changed: _,
            live_after_divergence,
            policy_given,
            fork,
            launched_from,
        } = self;

        let workspace = trace.with_extension("workspace");
        let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
        let spec = SandboxSpec {
            time_limit_secs: Some(600),
            ..SandboxSpec::new(&workspace)
        };
        let handle = sandbox
            .start(&spec)
            .await
            .map_err(|e| refused("starting the sandbox", e))?;
        let builtin: Arc<dyn McpClient> =
            Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
        let live_tools = if with.start_servers {
            tools::Lazy::new(
                Some((SERVER.to_owned(), builtin)),
                tools::server_configs(&named),
            )
        } else {
            tools::Lazy::new(Some((SERVER.to_owned(), builtin)), Vec::new())
                .withhold(named.iter().map(|s| s.id.clone()).collect(), WITHHELD)
        };
        let live = Live {
            model: Some(with.model),
            tools: Some(Arc::new(live_tools)),
            answerer: Some(with.answerer),
        };
        let driver = Driver::Attached {
            live_after_divergence,
            launched: launched_from.is_some(),
        };
        let parts = recording.parts_for(live, driver)?;
        let policy: Arc<dyn Policy> = match rules {
            Some(rules) => Arc::new(rules),
            None => parts.recorded_policy.clone(),
        };

        let config = RunConfig {
            checkpoint_every: recording.checkpoint_every(),
            steerable: recording.steerable(),
            rerun_of: Some(parent),
            launched_from,
            policy_given,
            fork: fork.map(|fork| ForkAt {
                policy: fork
                    .policy
                    .map(|(rules, text)| (Arc::new(rules) as Arc<dyn Policy>, text)),
                note: fork.note,
            }),
            ..RunConfig::new(run, trace)
        };
        let deps = RunDeps {
            model: parts.model.clone(),
            tools: parts.tools.clone(),
            policy,
            sandbox: Some(SandboxRef { sandbox, handle }),
            answerer: parts.answerer.clone(),
            kill: parts.kill.clone(),
            clock: with.clock,
            replay: Some(parts.timeline.clone()),
        };
        let run = Run::start(config, deps).await?;
        Ok(Started {
            run,
            state: parts.state,
            kill: parts.kill,
            workspace,
        })
    }
}

/// What a rerun did, read from its trace and its recording's.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    /// How many model requests the program made.
    pub requests: u64,
    /// How many of them were answered from the recording. They are the
    /// first this many: a run that has left its recording does not go back.
    pub matched: u64,
    /// The last step answered from the recording whole; 0 if none was.
    pub matched_through: u64,
    /// What the program asked that the recording had no answer to, if it
    /// diverged: which request or call, and what differs.
    pub diverged: Option<String>,
    /// The step it diverged in.
    pub diverged_at: Option<u64>,
    /// Whether the run was halted there, and not carried on live.
    pub stopped: bool,
}

/// One thing a run asked for: a model request or a tool call.
enum Asked<'a> {
    Model(&'a [String]),
    Tool(&'a str, &'a serde_json::Value),
}

/// What `events` asked for, in order, each with its step and whether it was
/// answered. The operator's own calls on the `tether` server are not the
/// agent's and are left out.
fn asked(events: &[tether_types::Event]) -> Vec<(u64, Asked<'_>, bool)> {
    let answered = |seq: u64| {
        events.iter().any(|later| {
            later.parent == Some(seq)
                && matches!(
                    later.body,
                    EventType::ModelResponse(_) | EventType::ToolResult(_)
                )
        })
    };
    events
        .iter()
        .filter_map(|event| match &event.body {
            EventType::ModelRequest(request) => Some((
                event.step,
                Asked::Model(&request.messages),
                answered(event.seq),
            )),
            EventType::ToolCall(call) if call.server != TETHER_SERVER => Some((
                event.step,
                Asked::Tool(&call.name, &call.arguments),
                answered(event.seq),
            )),
            _ => None,
        })
        .collect()
}

/// Compare the trace of a rerun with the recording it was answered from.
///
/// Both are read as they are and nothing else is consulted, so this says
/// the same of a pair of traces tomorrow as it does today. A request is
/// matched to the recording as the rerun matched it: to the first recorded
/// one, not yet matched, with the same messages (for a tool call, the same
/// name and arguments).
pub fn report(recording: &Recording, rerun: &Recording) -> Report {
    let recorded = asked(recording.events());
    let mut used = vec![false; recorded.len()];
    let mut report = Report::default();
    // The step the run left its recording in, once it has.
    let mut left_in = None;
    for (step, ask, _) in asked(rerun.events()) {
        let is_model = matches!(ask, Asked::Model(_));
        if is_model {
            report.requests += 1;
        }
        if left_in.is_some() {
            continue;
        }
        let waiting = |at: usize| !used[at] && recorded[at].2;
        let found = (0..recorded.len()).find(|at| {
            waiting(*at)
                && match (&ask, &recorded[*at].1) {
                    (Asked::Model(new), Asked::Model(old)) => new == old,
                    (Asked::Tool(name, args), Asked::Tool(old_name, old_args)) => {
                        name == old_name && args == old_args
                    }
                    _ => false,
                }
        });
        if let Some(at) = found {
            used[at] = true;
            if is_model {
                report.matched += 1;
            }
            continue;
        }
        left_in = Some(step);
        // Left with answers still to give is a divergence; left with none
        // is the recording's end.
        let Some(next) = (0..recorded.len()).find(|at| waiting(*at)) else {
            continue;
        };
        report.diverged_at = Some(step);
        report.diverged = Some(match (&ask, &recorded[next].1) {
            (Asked::Model(new), Asked::Model(old)) => {
                let at = new
                    .iter()
                    .zip(old.iter())
                    .position(|(new, old)| new != old)
                    .unwrap_or(new.len().min(old.len()));
                format!(
                    "model request {} has no recorded response: message {} of {} differs \
                     from the recording",
                    report.requests,
                    at + 1,
                    new.len()
                )
            }
            (Asked::Model(_), Asked::Tool(..)) => format!(
                "model request {} has no recorded response: the recording has a tool call \
                 before its next request, and it was not made",
                report.requests
            ),
            (Asked::Tool(name, args), _) => {
                format!("tool call {name} {args} is not in the recording")
            }
        });
    }
    // A step is matched whole when the run left its recording in a later
    // one, or never left it.
    let last_step = rerun.events().iter().map(|e| e.step).max().unwrap_or(0);
    report.matched_through = match left_in {
        Some(step) => step.saturating_sub(1),
        None => last_step,
    };
    // The halt is the run's own word for it, and names what the stand-ins
    // found, which for a tool call may say more than can be read back.
    let halted = rerun.events().iter().rev().find_map(|e| match &e.body {
        EventType::RunStateChanged {
            state: RunState::Halted,
            reason,
            ..
        } => Some(reason.as_str()),
        _ => None,
    });
    if let Some(why) = halted.and_then(|reason| reason.strip_prefix(DIVERGED)) {
        report.stopped = true;
        report.diverged = Some(why.trim_start_matches(": ").to_owned());
        if report.diverged_at.is_none() {
            report.diverged_at = Some(last_step);
            report.matched_through = last_step.saturating_sub(1);
        }
    }
    report
}
