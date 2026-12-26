//! `tether fork <run> --at <step>`: try the rest of a run another way.
//!
//! A fork is a new run that starts where `<run>` was at the end of a step.
//! It keeps the parent's events up to there by reference and writes its own
//! trace beside the parent's, so the parent is left as it is. From there it
//! is carried on as `tether resume` carries a run on: the live model, real
//! tools in a fresh workspace, and a plain tool loop doing the asking,
//! since the agent's program is not run again. All of that is
//! `tether_core::fork`, which the daemon's `Fork` uses too.

use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context};
use serde_json::json;
use tether_core::fork::{self, Prepared};
use tether_core::resume::ResumeWith;
use tether_core::{AnswerDetail, Clock, Note, Recording, RunError, SystemClock};
use tether_policy::KillSwitch;
use tether_types::RunId;
use tetherd::unattended::carry_on_resumed;

use crate::replay::live_model;
use crate::run::{trip_on_sigint, TerminalAnswerer};

pub struct Options<'a> {
    pub run: &'a Path,
    pub at: u64,
    pub policy: Option<&'a Path>,
    pub note: Option<String>,
    pub script: Option<&'a Path>,
    pub trust_recorded_servers: bool,
}

/// An id for the fork that no trace beside `parent` has yet.
fn new_run(parent: &Path, clock: &dyn Clock) -> RunId {
    let now = clock.now_ms();
    (0u64..)
        .map(|n| match n {
            0 => RunId(format!("run_{now}")),
            n => RunId(format!("run_{now}_{n}")),
        })
        .find(|run| !fork::child_trace(parent, run).exists())
        .unwrap_or_else(|| RunId(format!("run_{now}")))
}

/// Fork, carry the fork on to its end or its halt, and say where its trace
/// is. `Ok(false)` is a fork that was made and then halted.
pub async fn fork(options: Options<'_>) -> anyhow::Result<bool> {
    let Options {
        run: parent,
        at,
        policy,
        note,
        script,
        trust_recorded_servers,
    } = options;
    let recording =
        Recording::load(parent).with_context(|| format!("loading {}", parent.display()))?;
    let given = match policy {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("reading policy {}", path.display()))?,
        ),
        None => None,
    };
    let note = match note {
        Some(text) => Some(
            Note::new(text, "operator".to_owned(), AnswerDetail::default())
                .map_err(|why| anyhow::anyhow!("--note: {why}"))?,
        ),
        None => None,
    };
    let prepared = Prepared::new(&recording, at, given)?;
    // Servers out of a policy file the user gave are theirs to start.
    let trust_recorded_servers = trust_recorded_servers || prepared.policy_changed();
    let model = live_model(&recording, script)?;

    // The fork has the servers its parent had: the ones the policy names.
    // Without --policy that policy comes out of the trace, and starting a
    // stdio server is running a command, so it takes the user's say-so.
    let named = prepared.servers();
    if !named.is_empty() {
        if !trust_recorded_servers {
            let list: Vec<String> = named.iter().map(crate::replay::describe_server).collect();
            bail!(
                "this run used MCP servers, and a fork of it would start them again:\n  {}\n\
                 A trace is not trusted to start programs. If this trace is yours, fork it \
                 with --trust-recorded-servers",
                list.join("\n  ")
            );
        }
        for server in named {
            eprintln!(
                "the trace's MCP server {}",
                crate::replay::describe_server(server)
            );
        }
    }

    let clock = SystemClock;
    let child = new_run(parent, &clock);
    let trace = fork::child_trace(parent, &child);
    let from = prepared.parent().clone();
    let kill = KillSwitch::new();
    trip_on_sigint(&kill);
    let with = ResumeWith {
        model,
        answerer: Arc::new(TerminalAnswerer::default()),
        kill,
        clock: Arc::new(clock),
    };
    let mut forked = prepared.start(&trace, child.clone(), with).await?;
    println!(
        "forked {} after step {} as {}",
        from.run_id, from.step, child.0
    );
    println!("trace: {}", trace.display());
    println!("workspace: {}", forked.workspace.display());

    if let Some(note) = note {
        match fork::note(&mut forked.run, note).await? {
            Some(posted) if posted.allowed => println!("note {} recorded", posted.id),
            Some(posted) => println!("the note was refused: {}", posted.reason),
            None => {}
        }
    }
    match carry_on_resumed(&mut forked.run, forked.next).await {
        Ok(answer) => {
            forked.run.finish(json!(answer)).await?;
            println!("finished: {answer}");
            Ok(true)
        }
        // A halt is how a fork under a tighter policy is meant to end, and
        // it is in the trace.
        Err(RunError::Halted { reason }) => {
            println!("halted: {reason}");
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}
