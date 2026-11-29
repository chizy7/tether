//! `tether resume <run>`: carry on a halted or crashed run.
//!
//! The run goes back to its last checkpoint. The sandbox is rebuilt in a
//! fresh workspace by running again the tool calls that came before it, the
//! conversation is rebuilt from the trace's message blobs, and the step that
//! was under way is done again, live. As with replay, with no agent attached
//! this file is what asks: a plain tool loop.

use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context};
use serde_json::json;
use tether_core::tools;
use tether_core::{
    Recording, ResumeFrom, ResumeNext, Run, RunConfig, RunDeps, SandboxRef, SystemClock,
};
use tether_mcp::sandbox_server::{SandboxServer, SERVER};
use tether_mcp::McpClient;
use tether_policy::{KillSwitch, RulePolicy};
use tether_sandbox::process::ProcessSandbox;
use tether_sandbox::{Sandbox, SandboxSpec};
use tether_trace::writer::drop_partial_line;
use tether_types::RunId;

use crate::replay::{carry_on, live_model, Turn};
use crate::run::{trip_on_sigint, TerminalAnswerer};

pub async fn resume(
    run: &Path,
    policy: Option<&Path>,
    script: Option<&Path>,
    trust_recorded_servers: bool,
) -> anyhow::Result<()> {
    // A crash can leave half an event at the end. It was never written.
    if drop_partial_line(run).with_context(|| format!("opening {}", run.display()))? {
        eprintln!("dropped an unfinished last line from {}", run.display());
    }
    let halt_file = run.with_extension("halt");
    if halt_file.exists() {
        bail!(
            "{} exists and would halt the run again at once; remove it first",
            halt_file.display()
        );
    }
    let recording = Recording::load(run).with_context(|| format!("loading {}", run.display()))?;
    let plan = recording.resume_plan()?;

    // The run carries on under the policy it is held to, which is in the
    // trace, unless it is given another. A changed policy is written on the
    // resume marker, so the trace says from where the run was held to it.
    let in_force = recording.policy_toml();
    let given = match policy {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("reading policy {}", path.display()))?,
        ),
        None => None,
    };
    let changed = given.filter(|text| Some(text.as_str()) != in_force);
    let policy = match (&changed, in_force) {
        (Some(text), _) => RulePolicy::from_toml(text).context("loading the policy given")?,
        (None, Some(text)) => {
            RulePolicy::from_toml(text).context("the policy recorded in the trace")?
        }
        (None, None) => bail!(
            "the trace records no policy file, so tether cannot tell what the run was held to; \
             give one with --policy"
        ),
    };
    if changed.is_some() {
        // The tools a run has are listed once, in `run.created`. A policy
        // that named other servers would give it tools the trace never
        // listed, so the servers stay as they were.
        let before = match in_force.map(RulePolicy::from_toml) {
            Some(Ok(before)) => before.config().mcp_servers.clone(),
            _ => Vec::new(),
        };
        if policy.config().mcp_servers != before {
            bail!(
                "the policy given names different MCP servers from the one the run was held to. \
                 A resume can change rules and budgets, not the servers a run has"
            );
        }
        eprintln!("resuming under the policy given, in place of the one in the trace");
    }
    // Servers out of a policy file the user gave are theirs to start.
    let trust_recorded_servers = trust_recorded_servers || changed.is_some();
    let model = live_model(&recording, script)?;

    // A fresh workspace, brought to where the checkpoint left the old one by
    // running again the calls that came before it.
    let workspace = run.with_extension(format!("resume-{}.workspace", plan.resumes + 1));
    let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
    let spec = SandboxSpec {
        time_limit_secs: Some(60),
        ..SandboxSpec::new(&workspace)
    };
    let handle = sandbox.start(&spec).await?;
    // The run carries on with the servers it had: the ones its policy names.
    // That policy comes out of the trace, and starting a stdio server is
    // running a command, so it takes the user's say-so.
    let named = &policy.config().mcp_servers;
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
    let builtin: Arc<dyn McpClient> = Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
    let servers = tools::server_configs(&policy.config().mcp_servers);
    let tools: Arc<dyn McpClient> = Arc::new(
        tools::connect(Some((SERVER.to_owned(), builtin)), &servers)
            .await
            .context("connecting MCP servers")?,
    );
    // Calls to an external server acted outside the sandbox and are never
    // made a second time.
    for call in plan.earlier_calls.iter().filter(|call| !call.external) {
        // Its result is already in the trace; only its effect is wanted.
        let _ = tools.call(call).await;
    }

    let kill = KillSwitch::new();
    trip_on_sigint(&kill);
    let config = RunConfig {
        checkpoint_every: recording.checkpoint_every(),
        // Not used: a resumed run keeps the id in its trace.
        ..RunConfig::new(RunId(String::new()), run)
    };
    let deps = RunDeps {
        model,
        tools,
        policy: Arc::new(policy),
        sandbox: Some(SandboxRef { sandbox, handle }),
        answerer: Arc::new(TerminalAnswerer::default()),
        kill,
        clock: Arc::new(SystemClock),
        replay: None,
    };
    let from = ResumeFrom {
        step: plan.step,
        budget: plan.budget,
        policy: changed,
    };
    let mut resumed = Run::resume(config, deps, from).await?;
    println!(
        "resumed {} after step {}, workspace {}",
        run.display(),
        plan.step,
        workspace.display()
    );

    let turn = match plan.next {
        ResumeNext::Ask(request) => {
            let reply = resumed.complete(request.clone()).await?;
            Turn {
                request,
                reply,
                results: Vec::new(),
            }
        }
        ResumeNext::Continue {
            request,
            reply,
            results,
        } => Turn {
            request,
            reply: *reply,
            results,
        },
    };
    let answer = carry_on(&mut resumed, turn).await?;
    resumed.finish(json!(answer)).await?;
    println!("finished: {answer}");
    Ok(())
}
