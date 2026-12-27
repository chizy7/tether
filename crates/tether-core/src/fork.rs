//! Forking a run: a new run that starts where another was at the end of a
//! step someone chose.
//!
//! A fork is a resume at a chosen step, under a new run id. It keeps the
//! parent's events up to the end of that step by reference (see
//! [`tether_trace::fork`]) and writes its own trace from there on. The
//! parent is only read: nothing here changes its trace.
//!
//! [`Prepared::new`] finds the place and settles the policy the fork is
//! held to, and [`Prepared::start`] rebuilds the sandbox, connects the
//! servers and creates the fork's trace. What comes back is a [`Run`] that
//! is running and [`ResumeNext`], which says what is asked first. As with a
//! resume, asking is not here: the core has no loop.
//!
//! [`Run`]: crate::Run
//! [`ResumeNext`]: crate::ResumeNext

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tether_policy::config::McpServerConfig;
use tether_policy::RulePolicy;
use tether_types::{ForkParent, RunId};

use crate::replay::{Recording, ReplayError, ResumePlan};
use crate::resume::{rebuild, refused, settle_policy, ResumeError, ResumeWith, Resumed};
use crate::run::{ResumeFrom, Run, RunConfig, RunDeps, RunError};
use crate::steer::{Note, Posted};

/// Where the trace of the fork `child` goes: beside the trace it was
/// forked from, which is where its parent is looked for.
pub fn child_trace(parent_trace: &Path, child: &RunId) -> PathBuf {
    parent_trace.with_file_name(format!("{}.jsonl", child.0))
}

/// A fork worked out and not yet begun: nothing has been started and
/// nothing written.
pub struct Prepared {
    plan: ResumePlan,
    parent: ForkParent,
    policy: RulePolicy,
    /// Whether the fork is held to a policy other than its parent's.
    changed: bool,
    checkpoint_every: u64,
    /// The parent's budget amends that still hold, when its policy does.
    amends: Vec<(tether_policy::budget::Field, serde_json::Number)>,
    /// The parent's notes nobody had read, and how many it had postings of.
    notes: Vec<crate::Steer>,
    steered: u64,
}

impl Prepared {
    /// Work out how a fork of `recording` at the end of `step` starts.
    ///
    /// The fork is held to the policy its parent was held to there, unless
    /// `policy` gives another as the text of its file. Under the parent's
    /// policy the budget amends made up to there still hold; a policy of
    /// the fork's own brings its own limits. Either way the fork starts
    /// with what the parent had used by then, so a limit below that halts
    /// it before its first call.
    pub fn new(
        recording: &Recording,
        step: u64,
        policy: Option<String>,
    ) -> Result<Self, ResumeError> {
        // Said as what it is: the trace may replay perfectly well.
        let not_here = |e| match e {
            ReplayError::Invalid(why) => {
                ResumeError::Refused(format!("this run cannot be forked there: {why}"))
            }
            other => other.into(),
        };
        let point = recording.fork_point(step).map_err(not_here)?;
        let kept = point.kept;
        let plan = kept.fork_plan(step).map_err(not_here)?;
        let (policy, changed) = settle_policy(kept.policy_toml(), policy)?;
        let amends = match changed {
            Some(_) => Vec::new(),
            None => kept.amends_in_force(),
        };
        Ok(Self {
            plan,
            parent: point.parent,
            policy,
            changed: changed.is_some(),
            checkpoint_every: recording.checkpoint_every(),
            amends,
            notes: kept.undelivered_notes(),
            steered: kept.notes_posted(),
        })
    }

    /// The reference the fork will carry: the run it is forked from, which
    /// for a step the run itself carries by reference is an ancestor.
    pub fn parent(&self) -> &ForkParent {
        &self.parent
    }

    /// Whether the fork is held to a policy other than its parent's.
    pub fn policy_changed(&self) -> bool {
        self.changed
    }

    /// The MCP servers the parent had and the fork will be given. Starting
    /// a stdio server is running a command, and these come out of a trace:
    /// the caller decides whether to trust them before [`Prepared::start`].
    pub fn servers(&self) -> &[McpServerConfig] {
        &self.policy.config().mcp_servers
    }

    /// Rebuild the sandbox, connect the servers, and create the fork's
    /// trace at `trace` under the id `run`. `trace` is beside the parent's:
    /// see [`child_trace`].
    ///
    /// The sandbox is a fresh workspace, `<fork>.workspace`, brought to
    /// where the parent's was at the end of the step by running again the
    /// calls made before it. Calls to an external server acted outside the
    /// sandbox and are not made a second time: the fork has their recorded
    /// results, as a replay does.
    pub async fn start(
        self,
        trace: &Path,
        run: RunId,
        with: ResumeWith,
    ) -> Result<Resumed, ResumeError> {
        if trace.exists() {
            return Err(refused(
                trace.display(),
                "it is there already, and a trace is never written over",
            ));
        }
        let Self {
            plan,
            parent,
            policy,
            changed: _,
            checkpoint_every,
            amends,
            notes,
            steered,
        } = self;
        let workspace = trace.with_extension("workspace");
        let (tools, sandbox) = rebuild(&policy, &plan.earlier_calls, &workspace).await?;
        let config = RunConfig {
            checkpoint_every,
            ..RunConfig::new(run, trace)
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
            policy: None,
            amends,
            notes,
            steered,
        };
        let run = Run::fork(config, deps, from, parent).await?;
        Ok(Resumed {
            run,
            next: plan.next,
            step: plan.step,
            workspace,
        })
    }
}

/// Post `note` on a fork that has just started and record it now, before
/// the fork's first call.
///
/// It goes through the fork's policy as any note does. Nothing will take
/// it: what carries a fork on is a plain loop and no agent, and a note is
/// put in no model request. It is in the trace as why the fork was made.
/// `None` if the run stopped before it could be recorded.
pub async fn note(run: &mut Run, note: Note) -> Result<Option<Posted>, RunError> {
    let posted = run.steers().post(note);
    run.apply_posted().await?;
    Ok(posted.await.ok())
}
