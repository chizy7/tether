//! `tether rerun <run> -- <command>`: run an agent's program again, and
//! answer it from a recording of an earlier run of it.
//!
//! `tether replay` makes the recorded requests again itself and never
//! starts the agent. This starts it. The daemon makes a run that is
//! answered from the recording (`Rerun`), and the command is started the
//! way a launched program is, with `TETHER_ATTACH`, so its first `Run()` is
//! that run. All of the answering is `tether_core::rerun`. What is here is
//! the asking for it, the starting of the command, and the report.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use tether_core::rerun::{self, Prepared};
use tether_core::Recording;
use tether_types::{EventType, RunState};
use tetherd::proto::{FinishRequest, RerunRequest, Run};

pub struct Options {
    /// The recording: a `<run>.jsonl`, or a packed trace.
    pub run: String,
    pub policy: Option<PathBuf>,
    /// Carry on against the live model and tools after a divergence.
    pub live: bool,
    pub out: Option<PathBuf>,
    /// Replies that stand in for the provider once the run is live.
    pub script: Option<PathBuf>,
    pub trust_recorded_servers: bool,
    /// Where the daemon is, and where the new trace goes without `--out`.
    pub dir: PathBuf,
    /// The agent's program and its arguments.
    pub command: Vec<String>,
    /// Fork the run at the end of a step: `tether fork --rerun`.
    pub fork: Option<Fork>,
}

/// Where a rerun is forked, and the note left there.
pub struct Fork {
    pub at: u64,
    pub note: Option<String>,
}

/// How a rerun came out, for the exit status.
pub enum Outcome {
    /// The program ran to its end, on the recording or on past it. Its
    /// exit status is this command's.
    Ran(i32),
    /// The program asked something the recording has no answer to, and the
    /// run was halted there.
    Diverged,
}

/// Ask the daemon on `socket` for the rerun, as the operator.
async fn ask(dir: &Path, socket: &Path, request: RerunRequest) -> anyhow::Result<Run> {
    let mut daemon = tetherd::connect(socket).await?;
    // A daemon started a moment ago answers on its socket just before it
    // has written its credential, and until it has, the file may be absent
    // or one a daemon before it left behind.
    let file = dir.join(tetherd::OPERATOR_FILE);
    let started = Instant::now();
    loop {
        let waited = started.elapsed() > Duration::from_secs(5);
        let operator = match std::fs::read_to_string(&file) {
            Ok(operator) => operator,
            Err(e) if waited => {
                return Err(e).with_context(|| {
                    format!("reading the operator credential {}", file.display())
                });
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
        };
        let asked = tetherd::as_operator(request.clone(), operator.trim());
        match daemon.rerun(asked).await {
            Ok(run) => return Ok(run.into_inner()),
            Err(status) if status.code() == tonic::Code::Unauthenticated && !waited => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(status) => bail!("{}", status.message()),
        }
    }
}

/// Rerun, wait for the program, and say what happened.
pub async fn rerun(options: Options) -> anyhow::Result<Outcome> {
    let Some((program, args)) = options.command.split_first() else {
        bail!(
            "give the agent's command after --, as in: tether rerun run.jsonl -- python agent.py"
        );
    };
    // A packed trace is read from a scratch copy, kept until this returns.
    let opened = crate::pack::open(&options.run)?;
    let recorded = Path::new(opened.path())
        .canonicalize()
        .with_context(|| format!("loading {}", options.run))?;
    let policy = match &options.policy {
        Some(path) => Some(
            std::fs::read_to_string(path)
                .with_context(|| format!("reading policy {}", path.display()))?,
        ),
        None => None,
    };

    // Everything that can refuse is asked here first, so a recording that
    // cannot be rerun is said to be so before a daemon or the program is
    // started for it.
    let load = || Recording::load(&recorded).with_context(|| format!("loading {}", options.run));
    let prepared = match &options.fork {
        None => Prepared::new(load()?, policy.clone(), options.live)?,
        Some(fork) => {
            let note = match &fork.note {
                Some(text) => Some(
                    tether_core::Note::new(text.clone(), "operator".to_owned(), Default::default())
                        .map_err(|why| anyhow::anyhow!("--note: {why}"))?,
                ),
                None => None,
            };
            Prepared::fork(load()?, fork.at, policy.clone(), note)?
        }
    };
    let trusted = options.trust_recorded_servers || prepared.policy_changed();
    for server in prepared.servers() {
        let what = crate::replay::describe_server(server);
        if trusted {
            eprintln!("if the run goes live, the trace's MCP server {what}");
        } else {
            eprintln!("not starting MCP server {what}");
        }
    }
    if !trusted && !prepared.servers().is_empty() {
        eprintln!("(--trust-recorded-servers starts the servers a trace names)");
    }
    let named = prepared.parent();
    drop(prepared);

    let text = |path: &Path| path.to_string_lossy().into_owned();
    let script = match &options.script {
        Some(script) => Some(
            script
                .canonicalize()
                .with_context(|| format!("script {}", script.display()))?,
        ),
        None => None,
    };
    let out = match &options.out {
        Some(out) => Some(std::path::absolute(out).with_context(|| format!("{}", out.display()))?),
        None => None,
    };
    let (dir, socket) = crate::run::daemon_up(&options.dir).await?;
    let request = RerunRequest {
        trace_path: text(&recorded),
        policy: policy.unwrap_or_default(),
        out_path: out.as_deref().map(text).unwrap_or_default(),
        dir: text(&dir),
        live_after_divergence: options.live,
        trust_recorded_servers: options.trust_recorded_servers,
        script_path: script.as_deref().map(text).unwrap_or_default(),
        at_step: options.fork.as_ref().map_or(0, |fork| fork.at),
        note: options
            .fork
            .as_ref()
            .and_then(|fork| fork.note.clone())
            .unwrap_or_default(),
    };
    let run = ask(&dir, &socket, request).await?;
    match &options.fork {
        None => eprintln!(
            "tether: rerunning {} as {}, recording to {}",
            named.run_id, run.run_id, run.trace_path
        ),
        Some(fork) => eprintln!(
            "tether: forking {} after step {} as {}, with the program run again, recording \
             to {}",
            named.run_id, fork.at, run.run_id, run.trace_path
        ),
    }

    // The program is given the run as a launched one is: the SDK that
    // finds TETHER_ATTACH takes this run and makes none of its own. It
    // keeps this terminal, and whatever key is in this environment, as
    // with `tether run -- <command>`.
    let status = tokio::process::Command::new(program)
        .args(args)
        .env("TETHER_SOCKET", &socket)
        .env("TETHER_DIR", &dir)
        .env("TETHER_RUN", &run.run_id)
        .env("TETHER_RUN_TOKEN", &run.token)
        .env("TETHER_TRACE", &run.trace_path)
        .env("TETHER_ATTACH", &run.run_id)
        .status()
        .await;
    let code = status
        .as_ref()
        .map_or(1, |status| status.code().unwrap_or(1));
    // The program is done, however it went, and so is the run. One the
    // program finished itself, or that halted on the way, is left as it
    // is: its trace already says how it ended.
    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: serde_json::json!({ "exit_code": code }).to_string(),
    };
    let mut daemon = tetherd::connect(&socket).await?;
    let _ = daemon.finish(tetherd::for_run(finish, &run.token)).await;
    status.with_context(|| format!("running {program}"))?;

    let new = Recording::load(&run.trace_path)
        .with_context(|| format!("reading the new trace {}", run.trace_path))?;
    let ended = new.events().iter().rev().find_map(|e| match &e.body {
        EventType::RunStateChanged { state, reason, .. } => Some((*state, reason.as_str())),
        _ => None,
    });
    // A fork is compared with what it kept: the recording to the end of
    // the step, past which nothing was to be answered from it.
    let basis = match &options.fork {
        None => load()?,
        Some(fork) => load()?.rerun_point(fork.at)?.kept,
    };
    let report = rerun::report(&basis, &new);
    if let Some(fork) = &options.fork {
        return Ok(forked(
            &options.run,
            &run.trace_path,
            fork,
            &new,
            &report,
            ended,
            code,
        ));
    }
    println!("reran {} to {}", options.run, run.trace_path);
    if report.requests == 0 {
        // Nothing came through the run: whatever the program did, it did
        // somewhere Tether was not.
        println!(
            "the program made no request through the run. `tether rerun` is for a program \
             that makes its run with the SDK's Run(), which attaches to this one"
        );
        return Ok(Outcome::Ran(code.max(1)));
    }
    let live = report.requests - report.matched;
    let from_recording = format!(
        "{} of {} model requests answered from the recording at no cost",
        report.matched, report.requests
    );
    match (&report.diverged, report.stopped) {
        (Some(why), true) => {
            println!("{from_recording}");
            println!("left the recording and stopped: {why}");
        }
        (Some(why), false) => {
            println!("{from_recording}, {live} live");
            println!("left the recording and carried on live: {why}");
        }
        (None, _) if live == 0 => {
            println!("every request was answered from the recording, at no cost");
        }
        (None, _) => {
            println!("{from_recording}, {live} live");
            println!(
                "the recording ended after step {} and the run went on live",
                report.matched_through
            );
        }
    }
    if let Some((RunState::Halted, reason)) = ended {
        if !report.stopped {
            println!("halted: {reason}");
        }
    }
    println!(
        "compare with: tether diff {} {}",
        options.run, run.trace_path
    );
    Ok(if report.stopped {
        Outcome::Diverged
    } else {
        Outcome::Ran(code)
    })
}

/// Say how a fork made by running the program again came out.
fn forked(
    parent: &str,
    trace: &str,
    fork: &Fork,
    new: &Recording,
    report: &rerun::Report,
    ended: Option<(RunState, &str)>,
    code: i32,
) -> Outcome {
    let at = fork.at;
    if report.requests == 0 {
        println!(
            "the program made no request through the run, so nothing was forked. `tether fork \
             --rerun` is for a program that makes its run with the SDK's Run(), which attaches \
             to this one"
        );
        return Outcome::Ran(code.max(1));
    }
    if report.stopped {
        let why = report
            .diverged
            .as_deref()
            .unwrap_or("it asked something else");
        println!(
            "not forked: the program did not get to the end of step {at} as the recording \
             has it, and the run was stopped where it left it: {why}"
        );
        println!("trace: {trace}");
        return Outcome::Diverged;
    }
    let made = new.events().iter().any(tether_trace::resumed::is_fork);
    if !made {
        // The program stopped asking before the recording had given all
        // it had up to the step.
        println!(
            "not forked: the program ended before the end of step {at}, after {} of its model \
             requests were answered from the recording",
            report.matched
        );
        println!("trace: {trace}");
        return Outcome::Ran(code.max(1));
    }
    println!("forked {parent} after step {at}, with the program run again");
    println!("trace: {trace}");
    println!(
        "steps 1 to {at} were answered from the recording at no cost ({} model requests), and \
         {} were made live",
        report.matched,
        report.requests - report.matched
    );
    if fork.note.is_some() {
        // The fork's own note is the one after its marker: a note before
        // it is the recorded run's, brought back.
        let after = new
            .events()
            .iter()
            .skip_while(|event| !tether_trace::resumed::is_fork(event));
        let (mut note, mut read) = (None, false);
        for event in after {
            match &event.body {
                EventType::SteerNote { id, .. } if note.is_none() => note = Some(id.clone()),
                EventType::SteerRead { ids } => read |= note.iter().any(|id| ids.contains(id)),
                _ => {}
            }
        }
        match (note, read) {
            (Some(id), true) => println!("note {id} recorded at the fork point and read"),
            (Some(id), false) => println!(
                "note {id} recorded at the fork point; the program did not ask for its notes \
                 after it"
            ),
            (None, _) => println!("the note was refused by the policy; see the trace"),
        }
    }
    if let Some((RunState::Halted, reason)) = ended {
        println!("halted: {reason}");
    }
    println!("compare with: tether diff {parent} {trace}");
    Outcome::Ran(code)
}
