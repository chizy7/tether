//! `tether eval <suite>`: replay a suite of recorded tasks and check each
//! new trace against assertions.
//!
//! A suite is a directory of recorded traces and an `eval.toml`. Each trace
//! is a task, named by its file. A task is replayed, under a changed system
//! prompt or model if one is given, and then judged by what its new trace
//! says and nothing else: no workspace is looked at and no model is asked
//! whether the answer is good.
//!
//! With `--rerun` a task is not replayed: the agent's program is started
//! again and answered from the task's recording, as `tether rerun` does it,
//! so what is under test is the program as it is today.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use tether_trace::{diff, effective, TraceReader};
use tether_types::{Decision, Event, EventType, RunState};

use crate::{clip, pack, replay, rerun};

pub struct Options {
    pub suite: PathBuf,
    pub json: bool,
    pub system: Option<String>,
    pub model: Option<String>,
    pub policy: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub scripts: Option<PathBuf>,
    /// As `tether replay --trust-recorded-servers`, for every task.
    pub trust_recorded_servers: bool,
    /// Run the agent's program again on each task, in place of a replay.
    pub rerun: Option<Rerun>,
}

/// `--rerun`: the program, and what a task that leaves its recording does.
pub struct Rerun {
    pub command: Vec<String>,
    /// Carry on live after a divergence.
    pub live: bool,
}

/// What the program is told the task is: the name of its trace file.
pub const TASK_VAR: &str = "TETHER_EVAL_TASK";

/// The assertions on one task. Every field is optional; one left out is
/// not checked.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assertions {
    /// Text the run's outcome must contain.
    outcome: Option<String>,
    /// The most steps the run may take.
    max_steps: Option<u64>,
    /// The most the run may cost, in dollars.
    max_usd: Option<f64>,
    /// No call may be denied, by a rule or by a no to an ask.
    no_deny: Option<bool>,
    /// Tools that must each be called at least once.
    tool_called: Option<Vec<String>>,
    /// Tools that must never be called.
    tool_not_called: Option<Vec<String>>,
    /// Files in the sandbox and text each must contain, going by the last
    /// `write_file` call to the path.
    file_contains: Option<Vec<FileContains>>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileContains {
    path: String,
    text: String,
}

impl Assertions {
    /// These assertions, with `defaults` for each one not set here.
    fn over(self, defaults: &Assertions) -> Assertions {
        Assertions {
            outcome: self.outcome.or_else(|| defaults.outcome.clone()),
            max_steps: self.max_steps.or(defaults.max_steps),
            max_usd: self.max_usd.or(defaults.max_usd),
            no_deny: self.no_deny.or(defaults.no_deny),
            tool_called: self.tool_called.or_else(|| defaults.tool_called.clone()),
            tool_not_called: self
                .tool_not_called
                .or_else(|| defaults.tool_not_called.clone()),
            file_contains: self
                .file_contains
                .or_else(|| defaults.file_contains.clone()),
        }
    }
}

/// `eval.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// Assertions for every task.
    #[serde(default)]
    defaults: Assertions,
    /// Assertions for one task, by the name of its trace file.
    #[serde(default)]
    task: BTreeMap<String, Assertions>,
}

/// What a trace says about how its run went.
#[derive(Debug, Default, PartialEq)]
struct Summary {
    steps: u64,
    usd: f64,
    failures: Vec<Failure>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Failure {
    check: &'static str,
    reason: String,
}

impl Failure {
    fn new(check: &'static str, reason: impl Into<String>) -> Self {
        Self {
            check,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.check {
            "run_incomplete" | "replay_stopped" | "replay_error" | "rerun_error" => {
                f.write_str(&self.reason)
            }
            check => write!(f, "{check}: {}", self.reason),
        }
    }
}

/// A path as the sandbox tools would see it, for comparing two spellings.
fn tidy(path: &str) -> &str {
    path.strip_prefix("./").unwrap_or(path)
}

/// True when `wanted` names the tool of `call`, bare or with its server.
fn names(wanted: &str, call: &tether_types::ToolCall) -> bool {
    wanted == call.name
        || wanted
            .split_once('.')
            .is_some_and(|(server, name)| server == call.server && name == call.name)
}

/// Check `events`, the trace of one run, against `asserted`.
fn check(events: &[&Event], asserted: &Assertions) -> Summary {
    let mut summary = Summary::default();
    let mut state = None;
    let mut outcome = None;
    let mut denials = Vec::new();
    let mut calls: Vec<(u64, &tether_types::ToolCall)> = Vec::new();
    // `write_file` calls by `seq`, and whether each one worked.
    let mut written: BTreeMap<String, String> = BTreeMap::new();
    let mut failed_calls: BTreeSet<String> = BTreeSet::new();

    // What the operator asked of the run, a budget amend for one, is
    // recorded as a call and is nothing the agent did: it is no tool the
    // agent called, and a refusal of it is no refusal of the agent.
    let operators: BTreeSet<u64> = events
        .iter()
        .filter(|event| {
            matches!(&event.body, EventType::ToolCall(call) if call.server == tether_types::TETHER_SERVER)
        })
        .map(|event| event.seq)
        .collect();
    for event in events {
        summary.steps = summary.steps.max(event.step);
        if operators.contains(&event.seq) {
            continue;
        }
        match &event.body {
            EventType::PolicyDecision { subject, .. } if operators.contains(subject) => {}
            EventType::ToolResult(_)
                if event.parent.is_some_and(|seq| operators.contains(&seq)) => {}
            EventType::RunStateChanged {
                state: now, reason, ..
            } => state = Some((*now, reason)),
            EventType::RunFinished(data) => outcome = Some(&data["outcome"]),
            EventType::BudgetTick { budget, .. } => summary.usd = budget.usd_used,
            EventType::PolicyDecision {
                subject,
                rule,
                decision: Decision::Deny { reason },
                ..
            } => denials.push(match rule {
                Some(rule) => format!("seq {subject} was denied by rule {rule}: {reason}"),
                None => format!("seq {subject} was denied: {reason}"),
            }),
            EventType::PolicyAnswer {
                subject,
                allow: false,
                answered_by,
                ..
            } => denials.push(format!("seq {subject} was refused by {answered_by}")),
            EventType::ToolCall(call) => calls.push((event.seq, call)),
            EventType::ToolResult(result) if result.is_error => {
                failed_calls.insert(result.id.clone());
            }
            _ => {}
        }
    }
    for (_, call) in &calls {
        let path = call.arguments["path"].as_str();
        let content = call.arguments["content"].as_str();
        if let ("write_file", Some(path), Some(content), false) = (
            call.name.as_str(),
            path,
            content,
            failed_calls.contains(&call.id),
        ) {
            written.insert(tidy(path).to_owned(), content.to_owned());
        }
    }

    let failures = &mut summary.failures;
    // A run that did not finish fails whatever else is asserted.
    match state {
        Some((RunState::Finished, _)) => {}
        Some((state, reason)) => failures.push(Failure::new(
            "run_incomplete",
            format!(
                "the run did not finish: {}: {reason}",
                format!("{state:?}").to_lowercase()
            ),
        )),
        None => failures.push(Failure::new(
            "run_incomplete",
            "the run did not finish: the trace has no run state",
        )),
    }
    if let Some(wanted) = &asserted.outcome {
        let got = match outcome {
            Some(serde_json::Value::String(text)) => Some(text.clone()),
            Some(other) => Some(other.to_string()),
            None => None,
        };
        match got {
            Some(got) if got.contains(wanted.as_str()) => {}
            Some(got) => failures.push(Failure::new(
                "outcome",
                format!("wanted it to contain {wanted:?}, got {:?}", clip(&got)),
            )),
            None => failures.push(Failure::new(
                "outcome",
                format!("wanted it to contain {wanted:?}, and the run has none"),
            )),
        }
    }
    if let Some(most) = asserted.max_steps {
        if summary.steps > most {
            failures.push(Failure::new(
                "max_steps",
                format!("took {} steps, the limit is {most}", summary.steps),
            ));
        }
    }
    if let Some(most) = asserted.max_usd {
        if summary.usd > most {
            failures.push(Failure::new(
                "max_usd",
                format!("cost ${:.4}, the limit is ${most:.4}", summary.usd),
            ));
        }
    }
    if asserted.no_deny == Some(true) {
        failures.extend(denials.into_iter().map(|why| Failure::new("no_deny", why)));
    }
    for wanted in asserted.tool_called.iter().flatten() {
        if !calls.iter().any(|(_, call)| names(wanted, call)) {
            failures.push(Failure::new(
                "tool_called",
                format!("{wanted} was never called"),
            ));
        }
    }
    for unwanted in asserted.tool_not_called.iter().flatten() {
        if let Some((seq, _)) = calls.iter().find(|(_, call)| names(unwanted, call)) {
            failures.push(Failure::new(
                "tool_not_called",
                format!("{unwanted} was called (seq {seq})"),
            ));
        }
    }
    for file in asserted.file_contains.iter().flatten() {
        match written.get(tidy(&file.path)) {
            Some(content) if content.contains(&file.text) => {}
            Some(_) => failures.push(Failure::new(
                "file_contains",
                format!("{} does not contain {:?}", file.path, file.text),
            )),
            None => failures.push(Failure::new(
                "file_contains",
                format!("{} was never written with write_file", file.path),
            )),
        }
    }
    summary
}

/// The suite's tasks: each trace in the directory, by name, in name order.
fn tasks(suite: &Path) -> anyhow::Result<BTreeMap<String, PathBuf>> {
    let mut found = BTreeMap::new();
    let entries =
        std::fs::read_dir(suite).with_context(|| format!("reading {}", suite.display()))?;
    for entry in entries {
        let path = entry?.path();
        let is_trace = path.extension().is_some_and(|ext| ext == "jsonl");
        if !path.is_file() || !(is_trace || tether_trace::pack::is_packed(&path)) {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if let Some(other) = found.insert(name.to_owned(), path.clone()) {
            bail!(
                "two traces are named {name}: {} and {}",
                other.display(),
                path.display()
            );
        }
    }
    if found.is_empty() {
        bail!("{} has no traces (.jsonl or packed .tar)", suite.display());
    }
    Ok(found)
}

fn read(path: &str) -> anyhow::Result<Vec<Event>> {
    TraceReader::open(path)
        .with_context(|| format!("opening {path}"))?
        .collect::<Result<_, _>>()
        .with_context(|| format!("reading {path}"))
}

/// One task result, used by the table and JSON report.
struct Row {
    task: String,
    summary: Summary,
    first_divergence: Option<FirstDivergence>,
    /// With `--rerun`: how far the recording answered the program.
    rerun: Option<Reran>,
}

impl Row {
    /// `pass`, `fail`, or `diverged` for a task that was stopped where its
    /// program left the recording: its run is half a run, and what is
    /// asserted of a whole one was not checked.
    fn status(&self) -> &'static str {
        match &self.rerun {
            Some(reran) if reran.stopped => "diverged",
            _ if self.summary.failures.is_empty() => "pass",
            _ => "fail",
        }
    }

    /// A row for a task that could not be run at all.
    fn error(task: &str, check: &'static str, reason: String) -> Self {
        Row {
            task: task.to_owned(),
            summary: Summary {
                failures: vec![Failure::new(check, reason)],
                ..Summary::default()
            },
            first_divergence: None,
            rerun: None,
        }
    }
}

/// How far a recording answered the program run again on it.
struct Reran {
    /// The last step answered from the recording whole.
    matched_through: u64,
    diverged_at: Option<DivergedAt>,
    /// Whether the run was stopped at the divergence.
    stopped: bool,
}

/// Where a program left its recording, and what it asked there.
#[derive(Serialize)]
struct DivergedAt {
    step: u64,
    message: String,
}

impl fmt::Display for DivergedAt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "step {}: {}", self.step, self.message)
    }
}

#[derive(Serialize)]
struct FirstDivergence {
    step: u64,
    event: &'static str,
}

/// Run the agent's program again on one task and judge its new trace.
async fn rerun_task(
    name: &str,
    trace: &Path,
    out: &Path,
    options: &Options,
    again: &Rerun,
    asserted: &Assertions,
) -> anyhow::Result<Row> {
    let script = match &options.scripts {
        Some(dir) => Some(dir.join(format!("{name}.json"))).filter(|script| script.is_file()),
        None => None,
    };
    let done = rerun::ran(&rerun::Options {
        run: trace.to_string_lossy().into_owned(),
        policy: options.policy.clone(),
        live: again.live,
        out: Some(out.join(format!("{name}.jsonl"))),
        script,
        trust_recorded_servers: options.trust_recorded_servers,
        dir: out.to_owned(),
        command: again.command.clone(),
        fork: None,
        env: vec![(TASK_VAR.to_owned(), name.to_owned())],
        output: Some(out.join(format!("{name}.log"))),
    })
    .await?;
    if done.report.requests == 0 {
        bail!(
            "the program made no request through the run: --rerun is for a program that \
             makes its run with the SDK's Run(), which attaches to the one it is given"
        );
    }
    let recorded = pack::open(&trace.to_string_lossy())?;
    let (old, new) = (read(recorded.path())?, read(&done.trace)?);
    let mut summary = check(&effective(&new), asserted);
    let report = done.report;
    let reran = Reran {
        matched_through: report.matched_through,
        diverged_at: report.diverged.map(|message| DivergedAt {
            step: report.diverged_at.unwrap_or(report.matched_through + 1),
            message,
        }),
        stopped: report.stopped,
    };
    if reran.stopped {
        // Half a run: nothing asserted of a whole one is said of it.
        summary.failures.clear();
    }
    let first_divergence = diff(&old, &new).first().map(|first| FirstDivergence {
        step: first.step,
        event: first.what.name(),
    });
    Ok(Row {
        task: name.to_owned(),
        summary,
        first_divergence,
        rerun: Some(reran),
    })
}

/// Replay one task and judge its new trace.
async fn run_task(
    name: &str,
    trace: &Path,
    out: &Path,
    options: &Options,
    asserted: &Assertions,
) -> anyhow::Result<Row> {
    let script = match &options.scripts {
        Some(dir) => {
            let script = dir.join(format!("{name}.json"));
            if !script.is_file() {
                bail!("no script for this task at {}", script.display());
            }
            Some(script)
        }
        None => None,
    };
    let replayed = replay::run(&replay::Options {
        run: trace.to_owned(),
        out: Some(out.join(format!("{name}.jsonl"))),
        policy: options.policy.clone(),
        system: options.system.clone(),
        model: options.model.clone(),
        // Only a change that needs a model's answer goes live. A plain
        // replay needs no credentials.
        live: options.system.is_some() || options.model.is_some(),
        script,
        attended: false,
        trust_recorded_servers: options.trust_recorded_servers,
    })
    .await?;

    let recorded = pack::open(&trace.to_string_lossy())?;
    let (old, new) = (
        read(recorded.path())?,
        read(&replayed.out.to_string_lossy())?,
    );
    let mut summary = check(&effective(&new), asserted);
    if let Some(error) = replayed.stopped {
        // A halt is already in the trace as the run's last state. Anything
        // else that stopped the run is said here, in its own words.
        let unfinished = |failure: &Failure| failure.check == "run_incomplete";
        if !summary.failures.iter().any(unfinished) {
            summary.failures.insert(
                0,
                Failure::new("replay_stopped", format!("the run stopped: {error}")),
            );
        }
    }
    let first_divergence = diff(&old, &new).first().map(|first| FirstDivergence {
        step: first.step,
        event: first.what.name(),
    });
    Ok(Row {
        task: name.to_owned(),
        summary,
        first_divergence,
        rerun: None,
    })
}

/// An empty directory for the new traces. The default one is this command's
/// own and is replaced; one the user named is never emptied for them.
fn out_dir(options: &Options) -> anyhow::Result<PathBuf> {
    match &options.out {
        Some(out) => {
            if out.exists() && std::fs::read_dir(out)?.next().is_some() {
                bail!(
                    "{} is not empty; give --out a new or empty directory",
                    out.display()
                );
            }
            std::fs::create_dir_all(out)?;
            Ok(out.clone())
        }
        None => {
            let out = options.suite.join(".eval");
            if out.exists() {
                std::fs::remove_dir_all(&out)
                    .with_context(|| format!("clearing {}", out.display()))?;
            }
            std::fs::create_dir_all(&out)?;
            Ok(out)
        }
    }
}

/// Run the suite and report its results. `Ok(true)` when every task passed.
pub async fn eval(options: Options) -> anyhow::Result<bool> {
    let config_path = options.suite.join("eval.toml");
    let text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let mut config: Config =
        toml::from_str(&text).with_context(|| format!("parsing {}", config_path.display()))?;
    let tasks = tasks(&options.suite)?;
    if let Some(unknown) = config.task.keys().find(|name| !tasks.contains_key(*name)) {
        bail!(
            "{} has assertions for {unknown}, and the suite has no trace of that name",
            config_path.display()
        );
    }
    let out = out_dir(&options)?;
    if options.rerun.is_some() {
        // The daemon the programs talk to serves from the output
        // directory, on a socket whose path the system limits. Said once,
        // here, and not by every task.
        let socket = out.canonicalize()?.join("tetherd.sock");
        let length = socket.as_os_str().len();
        if length > tetherd::MAX_SOCKET_PATH {
            bail!(
                "--rerun serves the programs from a socket in the output directory, and its \
                 path is {length} bytes where the system allows {}: {}\n\
                 Give --out a directory with a shorter path.",
                tetherd::MAX_SOCKET_PATH,
                socket.display()
            );
        }
    }

    // One Ctrl-C ends the whole suite, not just the task under way.
    tokio::spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\ninterrupted");
            std::process::exit(130);
        }
    });

    let width = tasks.keys().map(String::len).max().unwrap_or(4).max(4);
    // Not locked: tasks run between the rows.
    let mut stdout = io::stdout();
    if !options.json {
        let changed = match (&options.system, &options.model) {
            _ if options.rerun.is_some() => "the program run again".to_owned(),
            (Some(_), Some(model)) => format!("a new system prompt and model {model}"),
            (Some(_), None) => "a new system prompt".to_owned(),
            (None, Some(model)) => format!("model {model}"),
            (None, None) => "nothing changed".to_owned(),
        };
        writeln!(
            stdout,
            "{}: {} tasks, {changed}\n",
            options.suite.display(),
            tasks.len()
        )?;
        if options.rerun.is_some() {
            writeln!(
                stdout,
                "{:<width$}  result    steps       usd  matched through  diverged at",
                "task"
            )?;
        } else {
            writeln!(
                stdout,
                "{:<width$}  result  steps       usd  first divergence",
                "task"
            )?;
        }
    }

    let mut rows = Vec::new();
    for (name, trace) in &tasks {
        let asserted = config
            .task
            .remove(name)
            .unwrap_or_default()
            .over(&config.defaults);
        let row = match &options.rerun {
            Some(again) => rerun_task(name, trace, &out, &options, again, &asserted)
                .await
                // A task that could not be rerun fails; the rest go on.
                .unwrap_or_else(|e| {
                    Row::error(name, "rerun_error", format!("could not be rerun: {e:#}"))
                }),
            None => run_task(name, trace, &out, &options, &asserted)
                .await
                // A task that could not be replayed at all fails; the rest go on.
                .unwrap_or_else(|e| {
                    Row::error(
                        name,
                        "replay_error",
                        format!("could not be replayed: {e:#}"),
                    )
                }),
        };
        if !options.json {
            let errored = |row: &Row| {
                let errors = ["replay_error", "rerun_error"];
                row.summary
                    .failures
                    .iter()
                    .any(|f| errors.contains(&f.check))
            };
            if options.rerun.is_some() {
                let (through, at) = match &row.rerun {
                    Some(reran) => (
                        reran.matched_through.to_string(),
                        match &reran.diverged_at {
                            Some(at) => at.to_string(),
                            None => "-".to_owned(),
                        },
                    ),
                    None => ("-".to_owned(), "-".to_owned()),
                };
                writeln!(
                    stdout,
                    "{:<width$}  {:<8}  {:>5}  {:>8.4}  {through:>15}  {at}",
                    row.task,
                    match row.status() {
                        "fail" => "FAIL",
                        other => other,
                    },
                    row.summary.steps,
                    row.summary.usd,
                )?;
            } else {
                let divergence = match &row.first_divergence {
                    Some(first) => format!("step {}, {}", first.step, first.event),
                    None if errored(&row) => "-".to_owned(),
                    None => "none".to_owned(),
                };
                writeln!(
                    stdout,
                    "{:<width$}  {:<6}  {:>5}  {:>8.4}  {divergence}",
                    row.task,
                    if row.status() == "pass" {
                        "pass"
                    } else {
                        "FAIL"
                    },
                    row.summary.steps,
                    row.summary.usd,
                )?;
            }
            // Rows appear as tasks finish; a live suite takes minutes.
            stdout.flush()?;
        }
        rows.push(row);
    }

    let failed: Vec<_> = rows.iter().filter(|row| row.status() == "fail").collect();
    let diverged = rows.iter().filter(|row| row.status() == "diverged").count();
    let passed = rows.len() - failed.len() - diverged;
    let cost_usd = rows.iter().map(|row| row.summary.usd).sum::<f64>();
    if options.json {
        let tasks: Vec<_> = rows
            .iter()
            .map(|row| {
                let mut task = serde_json::json!({
                    "name": row.task,
                    "status": row.status(),
                    "steps": row.summary.steps,
                    "cost_usd": row.summary.usd,
                    "failures": row.summary.failures,
                    "first_divergence": row.first_divergence,
                });
                if options.rerun.is_some() {
                    let reran = row.rerun.as_ref();
                    task["matched_through"] =
                        serde_json::json!(reran.map(|reran| reran.matched_through));
                    task["diverged_at"] =
                        serde_json::json!(reran.and_then(|reran| reran.diverged_at.as_ref()));
                }
                task
            })
            .collect();
        let mut report = serde_json::json!({
            "report_version": 1,
            "tasks": tasks,
            "totals": { "passed": passed, "failed": failed.len(), "cost_usd": cost_usd },
            "traces_dir": out.to_string_lossy(),
        });
        if options.rerun.is_some() {
            report["totals"]["diverged"] = serde_json::json!(diverged);
        }
        writeln!(stdout, "{report}")?;
        stdout.flush()?;
    } else {
        for row in &failed {
            writeln!(stdout, "\n{}:", row.task)?;
            for failure in &row.summary.failures {
                writeln!(stdout, "  {failure}")?;
            }
            // A failure after the program left its recording may be the
            // change it was given, and not a regression: say where it left.
            if let Some(at) = row.rerun.as_ref().and_then(|r| r.diverged_at.as_ref()) {
                writeln!(stdout, "  after it left the recording at {at}")?;
            }
        }
        if options.rerun.is_some() {
            writeln!(
                stdout,
                "\n{passed} passed, {} failed, {diverged} diverged, ${cost_usd:.4} in all",
                failed.len()
            )?;
            if diverged > 0 {
                writeln!(
                    stdout,
                    "a diverged task was stopped where its program left the recording, and \
                     its assertions were not checked; --live-after-divergence runs it on"
                )?;
            }
        } else {
            writeln!(
                stdout,
                "\n{passed} passed, {} failed, ${cost_usd:.4} in all",
                failed.len()
            )?;
        }
        writeln!(stdout, "new traces: {}", out.display())?;
    }
    Ok(failed.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    fn event(seq: u64, parent: Option<u64>, kind: &str, data: Value) -> Event {
        let mut event = json!({
            "v": 0, "run": "run_test", "seq": seq, "ts": "2026-12-01T10:00:00Z", "step": 1,
            "agent": "main", "hash": "blake3:00", "type": kind, "data": data,
        });
        if let Some(parent) = parent {
            event["parent"] = json!(parent);
        }
        serde_json::from_value(event).expect("an event")
    }

    #[test]
    fn a_budget_amend_is_no_tool_the_agent_called_and_its_refusal_no_deny_of_the_agent() {
        let budget = json!({
            "tokens_used": 0, "tokens_limit": null, "usd_used": 0.0, "usd_limit": null,
            "wall_secs_used": 0, "wall_secs_limit": null,
            "tool_calls_used": 0, "tool_calls_limit": null,
        });
        let events = [
            event(
                0,
                None,
                "tool.call",
                json!({
                    "id": "amend-1", "name": "budget.amend", "server": "tether",
                    "arguments": {"field": "max_usd", "to": 5.0}, "external": false,
                }),
            ),
            event(
                1,
                Some(0),
                "policy.decision",
                json!({
                    "subject": 0, "rule": "no-amends", "budget": budget,
                    "decision": {"outcome": "deny", "reason": "this run keeps its budget"},
                }),
            ),
            event(
                2,
                Some(0),
                "tool.result",
                json!({"id": "amend-1", "content": "x", "is_error": true, "duration_ms": 0}),
            ),
            event(
                3,
                None,
                "run.state",
                json!({"state": "finished", "reason": "agent done"}),
            ),
        ];
        let events: Vec<&Event> = events.iter().collect();

        let fine = Assertions {
            no_deny: Some(true),
            tool_not_called: Some(vec!["budget.amend".into(), "tether.budget.amend".into()]),
            ..Assertions::default()
        };
        assert_eq!(check(&events, &fine).failures, []);

        let wanted = Assertions {
            tool_called: Some(vec!["tether.budget.amend".into()]),
            ..Assertions::default()
        };
        let failures = check(&events, &wanted).failures;
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].check, "tool_called");
    }
}
