//! Picking a halted or crashed run back up: everything short of asking.
//!
//! [`open`] repairs and loads the trace, [`Prepared::new`] settles the
//! policy the run carries on under, and [`Prepared::start`] rebuilds the
//! sandbox, connects the run's servers and writes the resume marker. What
//! comes back is a [`Run`] that is running again and [`ResumeNext`], which
//! says what its agent does first. Doing it is not here: the core has no
//! loop. `tether resume` and the daemon's `Resume` each bring the caller.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tether_mcp::sandbox_server::{SandboxServer, SERVER};
use tether_mcp::McpClient;
use tether_models::ModelAdapter;
use tether_policy::config::McpServerConfig;
use tether_policy::{KillSwitch, RulePolicy};
use tether_sandbox::process::ProcessSandbox;
use tether_sandbox::{Sandbox, SandboxSpec};
use tether_trace::writer::drop_partial_line;
use tether_types::RunId;

use crate::replay::{Recording, ReplayError, ResumeNext, ResumePlan};
use crate::run::{ResumeFrom, Run, RunConfig, RunDeps, RunError, SandboxRef};
use crate::{tools, Answerer, Clock};

/// Why a run was not resumed.
#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    /// The trace or what was asked does not allow it. The text says why and
    /// is for a person.
    #[error("{0}")]
    Refused(String),
    #[error(transparent)]
    Replay(#[from] ReplayError),
    #[error(transparent)]
    Run(#[from] RunError),
}

pub(crate) fn refused(what: impl std::fmt::Display, e: impl std::fmt::Display) -> ResumeError {
    ResumeError::Refused(format!("{what}: {e}"))
}

/// A trace ready to resume from, and whether an unfinished last line was
/// dropped from it on the way.
pub struct Opened {
    pub recording: Recording,
    pub dropped_partial_line: bool,
}

/// Repair and load the trace at `trace`.
///
/// A crash can leave half an event at the end. It was never written, and is
/// dropped. A halt file beside the trace would stop the run again at once,
/// so it is refused while one is there.
pub fn open(trace: &Path) -> Result<Opened, ResumeError> {
    let dropped_partial_line =
        drop_partial_line(trace).map_err(|e| refused(format!("opening {}", trace.display()), e))?;
    let halt_file = trace.with_extension("halt");
    if halt_file.exists() {
        return Err(ResumeError::Refused(format!(
            "{} exists and would halt the run again at once; remove it first",
            halt_file.display()
        )));
    }
    let recording =
        Recording::load(trace).map_err(|e| refused(format!("loading {}", trace.display()), e))?;
    Ok(Opened {
        recording,
        dropped_partial_line,
    })
}

/// A resume worked out and not yet begun: nothing has been started and
/// nothing written.
pub struct Prepared {
    pub plan: ResumePlan,
    policy: RulePolicy,
    /// The policy given, if it is not the one already in force. It goes on
    /// the resume marker.
    changed: Option<String>,
    checkpoint_every: u64,
    /// The budget amends that still hold, from the trace.
    amends: Vec<(tether_policy::budget::Field, serde_json::Number)>,
    /// The notes posted and not read, from the trace, and how many
    /// postings it has. A changed policy does not take a note back.
    notes: Vec<crate::Steer>,
    steered: u64,
}

/// What a resume is started with.
pub struct ResumeWith {
    pub model: Arc<dyn ModelAdapter>,
    pub answerer: Arc<dyn Answerer>,
    pub kill: KillSwitch,
    pub clock: Arc<dyn Clock>,
}

/// A run that is running again.
pub struct Resumed {
    pub run: Run,
    /// What its agent does first.
    pub next: ResumeNext,
    /// The step of the checkpoint it went back to.
    pub step: u64,
    /// The fresh workspace its sandbox was rebuilt in.
    pub workspace: PathBuf,
}

impl Prepared {
    /// Work out how `recording` resumes.
    ///
    /// The run carries on under the policy it is held to, which is in the
    /// trace, unless `policy` gives another as the text of its file. A
    /// changed policy is written on the resume marker, so the trace says
    /// from where the run was held to it.
    pub fn new(recording: &Recording, policy: Option<String>) -> Result<Self, ResumeError> {
        let plan = recording.resume_plan()?;
        let (policy, changed) = settle_policy(recording.policy_toml(), policy)?;
        // Under the policy the run was held to, the amends made since it
        // came in still hold, and the trace is where they are read from. A
        // changed policy brings its own limits, and they replace all four.
        let amends = match changed {
            Some(_) => Vec::new(),
            None => recording.amends_in_force(),
        };
        Ok(Self {
            plan,
            policy,
            changed,
            checkpoint_every: recording.checkpoint_every(),
            amends,
            notes: recording.undelivered_notes(),
            steered: recording.notes_posted(),
        })
    }

    /// Whether the run carries on under a policy other than the one it was
    /// held to.
    pub fn policy_changed(&self) -> bool {
        self.changed.is_some()
    }

    /// The MCP servers the run had and will be given again. Starting a
    /// stdio server is running a command, and these come out of the trace
    /// unless the policy was given: the caller decides whether to trust
    /// them before it calls [`Prepared::start`].
    pub fn servers(&self) -> &[McpServerConfig] {
        &self.policy.config().mcp_servers
    }

    /// Rebuild the sandbox, connect the servers, and mark the resume in the
    /// trace at `trace`.
    ///
    /// The sandbox is a fresh workspace, `<run>.resume-<n>.workspace`,
    /// brought to where the checkpoint left the old one by running again
    /// the calls that came before it. Calls to an external server acted
    /// outside the sandbox and are never made a second time.
    pub async fn start(self, trace: &Path, with: ResumeWith) -> Result<Resumed, ResumeError> {
        let Self {
            plan,
            policy,
            changed,
            checkpoint_every,
            amends,
            notes,
            steered,
        } = self;
        let workspace = trace.with_extension(format!("resume-{}.workspace", plan.resumes + 1));
        let (tools, sandbox) = rebuild(&policy, &plan.earlier_calls, &workspace).await?;

        let config = RunConfig {
            checkpoint_every,
            // Not used: a resumed run keeps the id in its trace.
            ..RunConfig::new(RunId(String::new()), trace)
        };
        let deps = RunDeps {
            model: with.model,
            tools,
            policy: Arc::new(policy),
            sandbox: Some(sandbox),
            answerer: with.answerer,
            kill: with.kill,
            clock: with.clock,
            replay: None,
        };
        let from = ResumeFrom {
            step: plan.step,
            budget: plan.budget,
            policy: changed,
            amends,
            notes,
            steered,
        };
        let run = Run::resume(config, deps, from).await?;
        Ok(Resumed {
            run,
            next: plan.next,
            step: plan.step,
            workspace,
        })
    }
}

/// A fresh sandbox in `workspace` with the servers `policy` names
/// connected, brought to where the run had left its old one by making
/// `earlier_calls` again. Calls to an external server acted outside the
/// sandbox and are never made a second time.
pub(crate) async fn rebuild(
    policy: &RulePolicy,
    earlier_calls: &[tether_types::ToolCall],
    workspace: &Path,
) -> Result<(Arc<dyn McpClient>, SandboxRef), ResumeError> {
    let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
    let spec = SandboxSpec {
        time_limit_secs: Some(60),
        ..SandboxSpec::new(workspace)
    };
    let handle = sandbox
        .start(&spec)
        .await
        .map_err(|e| refused("starting the sandbox", e))?;
    let builtin: Arc<dyn McpClient> = Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
    let servers = tools::server_configs(&policy.config().mcp_servers);
    let tools: Arc<dyn McpClient> = Arc::new(
        tools::connect(Some((SERVER.to_owned(), builtin)), &servers)
            .await
            .map_err(|e| refused("connecting MCP servers", e))?,
    );
    for call in earlier_calls.iter().filter(|call| !call.external) {
        // Its result is already in the trace; only its effect is wanted.
        let _ = tools.call(call).await;
    }
    Ok((tools, SandboxRef { sandbox, handle }))
}

/// The policy a run carries on under: the one `given` as the text of its
/// file, or the one `in_force` in its trace. The second value is the given
/// one if it is not the one already in force.
///
/// A given policy may change rules and budgets and not the servers a run
/// has: the tools a run has are listed once, in `run.created`.
pub(crate) fn settle_policy(
    in_force: Option<&str>,
    given: Option<String>,
) -> Result<(RulePolicy, Option<String>), ResumeError> {
    let changed = given.filter(|text| Some(text.as_str()) != in_force);
    let policy = match (&changed, in_force) {
        (Some(text), _) => {
            RulePolicy::from_toml(text).map_err(|e| refused("loading the policy given", e))?
        }
        (None, Some(text)) => RulePolicy::from_toml(text)
            .map_err(|e| refused("the policy recorded in the trace", e))?,
        (None, None) => {
            return Err(ResumeError::Refused(
                "the trace records no policy file, so tether cannot tell what the run was \
                 held to; give one with --policy"
                    .into(),
            ))
        }
    };
    if changed.is_some() {
        // A policy that named other servers would give the run tools the
        // trace never listed, so the servers stay as they were.
        let before = match in_force.map(RulePolicy::from_toml) {
            Some(Ok(before)) => before.config().mcp_servers.clone(),
            _ => Vec::new(),
        };
        if policy.config().mcp_servers != before {
            return Err(ResumeError::Refused(
                "the policy given names different MCP servers from the one the run was held \
                 to. It can change rules and budgets, not the servers a run has"
                    .into(),
            ));
        }
    }
    Ok((policy, changed))
}
