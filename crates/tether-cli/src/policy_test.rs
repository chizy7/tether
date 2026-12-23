//! `tether policy test <run>`: what a policy would have decided about every
//! tool call in a recording, beside what was decided when it was made.
//!
//! Nothing runs. The trace is read, each recorded `tool.call` is put to the
//! policy as the run loop would have put it, and the two decisions are set
//! side by side: one row per call, and exit status 1 if any decision
//! changed. This is the one-screen answer to "which decision flipped".
//!
//! Only rules are tried. A `[budget]` or an `[[mcp_server]]` in the policy
//! changes what a run can do, not what a rule says about a call that was
//! made. And only the calls the recording has can be tried: after a call
//! whose decision changes, the agent might have gone another way.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use serde_json::{json, Value};
use tether_policy::rules::qualified_name;
use tether_policy::{Policy, RulePolicy, RunCtx};
use tether_trace::TraceReader;
use tether_types::{BudgetSnapshot, Decision, Event, EventType, ToolCall};

use crate::run::read_policy;
use crate::{clip, printable};

pub struct Options {
    /// A `<run>.jsonl` or a packed `<run>.tar`.
    pub run: String,
    /// The policy to try. Without one, the policy recorded in the trace.
    pub policy: Option<PathBuf>,
    pub json: bool,
}

/// One side of a row: a decision and the rule that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    /// `allow`, `deny` or `ask`.
    pub outcome: &'static str,
    /// The rule that matched, if one did.
    pub rule: Option<String>,
    /// The reason of a deny, or the prompt of an ask.
    pub detail: Option<String>,
}

impl Decided {
    fn new(decision: &Decision, rule: Option<String>) -> Self {
        let (outcome, detail) = match decision {
            Decision::Allow => ("allow", None),
            Decision::Deny { reason } => ("deny", Some(reason.clone())),
            Decision::Ask { prompt } => ("ask", Some(prompt.clone())),
        };
        Self {
            outcome,
            rule,
            detail,
        }
    }

    fn json(&self) -> Value {
        json!({"outcome": self.outcome, "rule": self.rule, "detail": self.detail})
    }
}

/// One recorded tool call, and the two decisions about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// `seq` and `step` of the `tool.call`.
    pub seq: u64,
    pub step: u64,
    /// The name a rule sees: `<server>.<tool>`.
    pub tool: String,
    pub arguments: Value,
    /// What was decided when the call was made. `None` for a call whose
    /// decision never reached the trace, in a run that crashed there.
    pub recorded: Option<Decided>,
    /// For a recorded `ask`: whether the answer was yes, and who gave it.
    /// `None` when nobody answered.
    pub answer: Option<(bool, String)>,
    pub new: Decided,
}

impl Row {
    /// Whether the policy decides this call differently from the recording.
    /// A different rule reaching the same outcome is not a change.
    pub fn changed(&self) -> bool {
        self.recorded
            .as_ref()
            .is_some_and(|recorded| recorded.outcome != self.new.outcome)
    }

    /// The recorded side in a few words, with how an ask came out.
    fn recorded_label(&self) -> String {
        let Some(recorded) = &self.recorded else {
            return "none".into();
        };
        match (recorded.outcome, &self.answer) {
            ("ask", Some((true, by))) => format!("ask: yes ({by})"),
            ("ask", Some((false, by))) => format!("ask: no ({by})"),
            ("ask", None) => "ask: unanswered".into(),
            (outcome, _) => outcome.to_owned(),
        }
    }
}

/// Put every tool call in `events` to `policy`. A pure function of the two:
/// it reads no file and no clock.
///
/// Each call is decided with what the run loop had in hand when it was made:
/// its step, its agent, and the budget recorded on its decision. A call to a
/// tool nothing listed was refused by the run loop before any policy saw
/// it, and is refused here the same way.
pub fn evaluate(events: &[&Event], policy: &dyn Policy) -> Vec<Row> {
    evaluate_with(events, |_| Some(policy))
}

/// The same, with the policy to put each call to chosen by the `seq` of
/// the call: a run that was resumed under another policy was held to more
/// than one. A call with no policy to put it to keeps its recorded decision.
pub fn evaluate_with<'a>(
    events: &[&Event],
    policy_for: impl Fn(u64) -> Option<&'a dyn Policy>,
) -> Vec<Row> {
    let mut decisions: HashMap<u64, (&Decision, &Option<String>, BudgetSnapshot)> = HashMap::new();
    let mut answers: HashMap<u64, (bool, String)> = HashMap::new();
    for event in events {
        match &event.body {
            EventType::PolicyDecision {
                subject,
                rule,
                decision,
                budget,
            } => {
                decisions.insert(*subject, (decision, rule, *budget));
            }
            EventType::PolicyAnswer {
                subject,
                answered_by,
                allow,
                ..
            } => {
                answers.insert(*subject, (*allow, answered_by.clone()));
            }
            _ => {}
        }
    }

    let mut rows = Vec::new();
    for event in events {
        let EventType::ToolCall(call) = &event.body else {
            continue;
        };
        let recorded = decisions.get(&event.seq);
        let policy = policy_for(event.seq);
        let new = if call.server.is_empty() {
            unknown(call)
        } else if let (None, Some((decision, rule, _))) = (policy, recorded) {
            Decided::new(decision, (*rule).clone())
        } else if let Some(policy) = policy {
            let ctx = RunCtx {
                step: event.step,
                agent: event.agent.clone(),
                budget: recorded.map(|recorded| recorded.2).unwrap_or_default(),
            };
            let mut verdict = policy.decide(call, &ctx);
            if call.server == tether_types::TETHER_SERVER {
                // As the run takes it: nobody is asked about an amend.
                verdict = verdict.for_operator().0;
            }
            Decided::new(&verdict.decision, verdict.rule)
        } else {
            continue;
        };
        rows.push(Row {
            seq: event.seq,
            step: event.step,
            tool: qualified_name(call),
            arguments: call.arguments.clone(),
            recorded: recorded.map(|(decision, rule, _)| Decided::new(decision, (*rule).clone())),
            answer: answers.get(&event.seq).cloned(),
            new,
        });
    }
    rows
}

/// The run loop's own refusal of a tool that was never listed.
fn unknown(call: &ToolCall) -> Decided {
    Decided {
        outcome: "deny",
        rule: None,
        detail: Some(format!("unknown tool {:?}", call.name)),
    }
}

/// Read the trace and the policy, and print the rows. `Ok(true)` when no
/// decision changed.
pub fn test(options: &Options) -> anyhow::Result<bool> {
    let opened = crate::pack::open(&options.run)?;
    let events: Vec<Event> = TraceReader::open(opened.path())
        .and_then(|reader| reader.collect::<Result<_, _>>())
        .with_context(|| format!("reading {}", options.run))?;
    let Some(EventType::RunCreated(created)) = events.first().map(|event| &event.body) else {
        bail!("{} does not start with run.created", options.run);
    };

    // What a resume abandoned is not part of the run as it went.
    let effective = tether_trace::effective(&events);
    let rows = match &options.policy {
        Some(path) => evaluate(&effective, &read_policy(path)?),
        // The trace's own: each call under the policy in force when it was
        // made, which a resume may have changed along the way.
        None => {
            let mut recorded = Vec::new();
            for (from, text) in tether_trace::resumed::policies(&events) {
                let policy = RulePolicy::from_toml(text)
                    .with_context(|| format!("the policy recorded at event {from}"))?;
                recorded.push((from, policy));
            }
            if recorded.is_empty() {
                bail!(
                    "{} has no policy file recorded in it; give one with --policy",
                    options.run
                );
            }
            evaluate_with(&effective, |seq| {
                let in_force = recorded.iter().rev().find(|(from, _)| *from <= seq);
                in_force.map(|(_, policy)| policy as &dyn Policy)
            })
        }
    };
    let changed = rows.iter().filter(|row| row.changed()).count();

    let mut out = io::stdout().lock();
    if options.json {
        let calls: Vec<Value> = rows
            .iter()
            .map(|row| {
                let answer = row.answer.as_ref();
                json!({
                    "seq": row.seq,
                    "step": row.step,
                    "tool": row.tool,
                    "arguments": row.arguments,
                    "recorded": row.recorded.as_ref().map(Decided::json),
                    "answer": answer.map(|(allow, by)| json!({"allow": allow, "answered_by": by})),
                    "new": row.new.json(),
                    "changed": row.changed(),
                })
            })
            .collect();
        let report = json!({
            "report_version": 1,
            "trace": options.run,
            "policy": options.policy.as_deref().map(Path::to_string_lossy),
            "calls": calls,
            "totals": {"calls": rows.len(), "changed": changed},
        });
        writeln!(out, "{report}")?;
    } else {
        print_table(&mut out, options, &rows, created)?;
    }
    out.flush()?;
    Ok(changed == 0)
}

fn print_table(
    out: &mut impl Write,
    options: &Options,
    rows: &[Row],
    created: &Value,
) -> io::Result<()> {
    let against = match &options.policy {
        Some(path) => path.display().to_string(),
        None => "the policy recorded in it".into(),
    };
    writeln!(out, "{} under {against}", options.run)?;
    if rows.is_empty() {
        let why = if created["model_only"] == true {
            ": a model-only run, whose agent ran its own tools and reported none"
        } else {
            ""
        };
        return writeln!(out, "\nno tool calls in this trace{why}");
    }

    let rule = |rule: &Option<String>| printable(rule.as_deref().unwrap_or("-"));
    let cells: Vec<[String; 7]> = rows
        .iter()
        .map(|row| {
            let recorded_rule = row.recorded.as_ref().map_or("-".into(), |r| rule(&r.rule));
            [
                row.step.to_string(),
                row.seq.to_string(),
                printable(&row.tool),
                printable(&row.recorded_label()),
                recorded_rule,
                row.new.outcome.to_owned(),
                rule(&row.new.rule),
            ]
        })
        .collect();
    let heads = ["step", "seq", "tool", "recorded", "rule", "new", "rule"];
    let width = |column: usize| {
        let widest = cells.iter().map(|row| row[column].chars().count()).max();
        widest.unwrap_or(0).max(heads[column].len())
    };
    let widths: Vec<usize> = (0..heads.len()).map(width).collect();
    let line = |cells: &[&str], mark: &str| {
        let mut line = String::new();
        for (column, cell) in cells.iter().enumerate() {
            // Numbers to the right, words to the left.
            if column < 2 {
                line.push_str(&format!("{cell:>w$}  ", w = widths[column]));
            } else {
                line.push_str(&format!("{cell:<w$}  ", w = widths[column]));
            }
        }
        line.push_str(mark);
        line.trim_end().to_owned()
    };

    writeln!(out, "\n{}", line(&heads, ""))?;
    let indent = " ".repeat(widths[0] + widths[1] + 4);
    for (row, cells) in rows.iter().zip(&cells) {
        let cells: Vec<&str> = cells.iter().map(String::as_str).collect();
        let mark = if row.changed() { "changed" } else { "" };
        writeln!(out, "{}", line(&cells, mark))?;
        if row.changed() {
            // Which call it was, and what the policy says about it now.
            let arguments = printable(&clip(&row.arguments.to_string()));
            writeln!(out, "{indent}{arguments}")?;
            if let Some(detail) = &row.new.detail {
                let detail = printable(&clip(detail));
                writeln!(out, "{indent}{}: {detail}", row.new.outcome)?;
            }
        }
    }

    let changed = rows.iter().filter(|row| row.changed()).count();
    if changed == 0 {
        writeln!(out, "\nno decision changes, in {} tool calls", rows.len())
    } else {
        writeln!(
            out,
            "\n{changed} of {} decisions changed\n\
             Calls after the first change are the ones the recorded run made; \
             under this policy the agent might have made others.",
            rows.len()
        )
    }
}
