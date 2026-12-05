//! `tether resume <run>`: carry on a halted or crashed run.
//!
//! The run goes back to its last checkpoint. The sandbox is rebuilt in a
//! fresh workspace by running again the tool calls that came before it, the
//! conversation is rebuilt from the trace's message blobs, and the step that
//! was under way is done again, live. All of that is `tether_core::resume`,
//! which the daemon's `Resume` uses too. As with replay, with no agent
//! attached what asks is a plain tool loop.

use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context};
use serde_json::json;
use tether_core::resume::{self, Prepared, ResumeWith};
use tether_core::SystemClock;
use tether_policy::KillSwitch;
use tetherd::unattended::carry_on_resumed;

use crate::replay::live_model;
use crate::run::{trip_on_sigint, TerminalAnswerer};

pub async fn resume(
    run: &Path,
    policy: Option<&Path>,
    script: Option<&Path>,
    trust_recorded_servers: bool,
) -> anyhow::Result<()> {
    let opened = resume::open(run)?;
    if opened.dropped_partial_line {
        eprintln!("dropped an unfinished last line from {}", run.display());
    }
    let recording = opened.recording;
    let given = match policy {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("reading policy {}", path.display()))?,
        ),
        None => None,
    };
    let prepared = Prepared::new(&recording, given)?;
    if prepared.policy_changed() {
        eprintln!("resuming under the policy given, in place of the one in the trace");
    }
    // Servers out of a policy file the user gave are theirs to start.
    let trust_recorded_servers = trust_recorded_servers || prepared.policy_changed();
    let model = live_model(&recording, script)?;

    // The run carries on with the servers it had: the ones its policy names.
    // That policy comes out of the trace, and starting a stdio server is
    // running a command, so it takes the user's say-so.
    let named = prepared.servers();
    if !named.is_empty() {
        if !trust_recorded_servers {
            let list: Vec<String> = named.iter().map(crate::replay::describe_server).collect();
            bail!(
                "this run used MCP servers, and resuming it would start them again:\n  {}\n\
                 A trace is not trusted to start programs. If this trace is yours, resume it \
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

    let kill = KillSwitch::new();
    trip_on_sigint(&kill);
    let with = ResumeWith {
        model,
        answerer: Arc::new(TerminalAnswerer::default()),
        kill,
        clock: Arc::new(SystemClock),
    };
    let mut resumed = prepared.start(run, with).await?;
    println!(
        "resumed {} after step {}, workspace {}",
        run.display(),
        resumed.step,
        resumed.workspace.display()
    );

    let answer = carry_on_resumed(&mut resumed.run, resumed.next).await?;
    resumed.run.finish(json!(answer)).await?;
    println!("finished: {answer}");
    Ok(())
}
