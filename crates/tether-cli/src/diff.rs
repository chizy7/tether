//! `tether diff <a> <b>`: where two traces diverge.

use std::io::{self, Write};
use std::path::Path;

use anyhow::Context;
use tether_trace::diff::{diff, Counts, DecisionSide, Divergence, Side, TraceDiff};
use tether_trace::fork::{history, History};
use tether_trace::BlobStore;
use tether_types::Event;

use crate::{clip, printable};

/// A trace read for a diff. A fork is compared as the whole run it is:
/// the steps it keeps of its parent, then its own.
struct Read {
    history: History,
    /// Every event of the run, numbered across the whole.
    events: Vec<Event>,
}

fn read(path: &str) -> anyhow::Result<Read> {
    let history = history(path).with_context(|| format!("opening {path}"))?;
    let events = history.joined();
    Ok(Read { history, events })
}

impl Read {
    fn run(&self) -> &str {
        self.history
            .own
            .first()
            .map_or("empty trace", |event| &event.run.0)
    }

    /// How the trace is named in the first lines of a diff.
    fn title(&self) -> String {
        let own = self.history.own.len();
        let rerun_of = self
            .history
            .own
            .first()
            .and_then(tether_trace::fork::rerun_of);
        match self.history.parent() {
            None => match rerun_of {
                Some(recording) => format!(
                    "{} ({own} events, a rerun answered from {})",
                    self.run(),
                    recording.run_id
                ),
                None => format!("{} ({own} events)", self.run()),
            },
            Some(parent) => format!(
                "{} ({own} events, forked from {} after step {})",
                self.run(),
                parent.run_id,
                parent.step
            ),
        }
    }

    /// Give `side` the `seq` its event has in the trace that holds it. An
    /// event the run keeps of an ancestor is said to be that run's.
    fn place(&self, side: &mut Option<Side>) {
        let Some(side) = side else {
            return;
        };
        let mut start = 0;
        for part in &self.history.inherited {
            let len = part.events.len() as u64;
            if side.seq < start + len {
                side.seq -= start;
                side.summary = format!("in {}: {}", part.parent.run_id, side.summary);
                return;
            }
            start += len;
        }
        side.seq -= start;
    }
}

/// `a/b` counts, or a dash for a trace with nothing in the step.
fn pair(a: Option<Counts>, b: Option<Counts>, pick: fn(&Counts) -> usize) -> String {
    let show = |counts: Option<Counts>| counts.map_or("-".to_owned(), |c| pick(&c).to_string());
    format!("{}/{}", show(a), show(b))
}

fn side(out: &mut impl Write, name: &str, side: &Option<Side>) -> io::Result<()> {
    match side {
        Some(side) => writeln!(out, "  {name} (seq {}): {}", side.seq, clip(&side.summary)),
        None => writeln!(out, "  {name}: nothing"),
    }
}

/// The message behind a hash, in one line: its role and the start of its
/// text. `None` when the blob is missing or is not a message.
fn message(trace: &str, hash: &str) -> Option<String> {
    let bytes = BlobStore::for_trace(Path::new(trace)).get(hash).ok()?;
    let message: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let role = message["role"].as_str()?;
    let said: Vec<String> = message["content"]
        .as_array()?
        .iter()
        .map(|block| match block["type"].as_str() {
            Some("text") => block["text"].as_str().unwrap_or_default().to_owned(),
            Some("tool_use") => format!("[calls {}]", block["name"].as_str().unwrap_or("?")),
            Some("tool_result") => format!("[result {}]", block["content"]),
            _ => "[provider block]".to_owned(),
        })
        .collect();
    Some(format!("{role}: {}", clip(&said.join(" "))))
}

fn first(out: &mut impl Write, a: &str, b: &str, first: &Divergence) -> io::Result<()> {
    writeln!(
        out,
        "\nfirst divergence: step {}, {}: {}",
        first.step,
        first.what.name(),
        first.detail
    )?;
    side(out, "a", &first.a)?;
    side(out, "b", &first.b)?;
    if let Some((in_a, in_b)) = &first.messages {
        let show = |trace: &str, hash: &Option<String>| match hash {
            Some(hash) => message(trace, hash).unwrap_or_else(|| hash.clone()),
            None => "no message here".to_owned(),
        };
        writeln!(out, "  a's message: {}", show(a, in_a))?;
        writeln!(out, "  b's message: {}", show(b, in_b))?;
    }
    Ok(())
}

/// A decision in a few words: what was decided, how an ask came out, and
/// the rule that decided, with the reason of a deny.
fn decided(decision: &DecisionSide) -> String {
    let mut line = decision.outcome.to_owned();
    match &decision.answer {
        Some((true, by)) => line.push_str(&format!(", answered yes by {by}")),
        Some((false, by)) => line.push_str(&format!(", answered no by {by}")),
        None if decision.outcome == "ask" => line.push_str(", not answered"),
        None => {}
    }
    match &decision.rule {
        Some(rule) => line.push_str(&format!(", rule {rule}")),
        None => line.push_str(", no rule"),
    }
    if let Some(reason) = &decision.reason {
        line.push_str(&format!(": {reason}"));
    }
    printable(&clip(&line))
}

fn decision_of(side: &Option<Side>) -> Option<(u64, &DecisionSide)> {
    let side = side.as_ref()?;
    Some((side.seq, side.decision.as_ref()?))
}

/// Every decision that differs, with the rule on each side, and then the
/// decisions only one of the runs made.
fn decisions(out: &mut impl Write, result: &TraceDiff) -> io::Result<()> {
    let about = |decision: &DecisionSide| printable(&clip(&decision.about));
    let mut differing = Vec::new();
    let mut one_sided = Vec::new();
    for divergence in result.decisions() {
        match (decision_of(&divergence.a), decision_of(&divergence.b)) {
            (Some(a), Some(b)) => differing.push((divergence.step, a, b)),
            (Some(a), None) => one_sided.push((divergence.step, "a", a)),
            (None, Some(b)) => one_sided.push((divergence.step, "b", b)),
            (None, None) => {}
        }
    }

    let mut counted = match differing.len() {
        0 => "no decision differs".to_owned(),
        1 => "1 decision differs".to_owned(),
        n => format!("{n} decisions differ"),
    };
    counted.push_str(&format!(", {} the same", result.decisions_same));
    if !one_sided.is_empty() {
        counted.push_str(&format!(", {} in one run only", one_sided.len()));
    }
    writeln!(out, "\n{counted}")?;

    for (step, (seq_a, a), (seq_b, b)) in &differing {
        if a.about == b.about {
            writeln!(out, "\nstep {step}  {}", about(a))?;
        } else {
            // Lined up by position, the two decisions are about different
            // calls: say so, and show both.
            writeln!(out, "\nstep {step}, about different calls")?;
            writeln!(out, "  a's call: {}", about(a))?;
            writeln!(out, "  b's call: {}", about(b))?;
        }
        writeln!(out, "  a (seq {seq_a}): {}", decided(a))?;
        writeln!(out, "  b (seq {seq_b}): {}", decided(b))?;
    }

    if !one_sided.is_empty() {
        writeln!(out, "\nin one run only, with nothing to set beside it:")?;
        for (step, name, (seq, decision)) in &one_sided {
            writeln!(
                out,
                "  step {step}, {name} (seq {seq}): {}  {}",
                decided(decision),
                about(decision)
            )?;
        }
    }

    // Decisions are lined up by position, like everything in a diff. Once
    // the runs do different things, the ones after are not the same calls.
    let elsewhere = result.divergences.iter().find(|divergence| {
        decision_of(&divergence.a).is_none() && decision_of(&divergence.b).is_none()
    });
    if let Some(other) = elsewhere {
        writeln!(
            out,
            "\nThe runs also differ in what they did, first at step {} ({}: {}). \
             From there on decisions are lined up by position and may not be about the same call; \
             `tether diff` without --decisions shows where.",
            other.step,
            other.what.name(),
            other.detail
        )?;
    }
    Ok(())
}

/// Print the diff. `Ok(true)` when the traces agree. With `only_decisions`,
/// what is printed is every decision that differs in place of the steps
/// and the first divergence.
pub fn diff_traces(a: &str, b: &str, only_decisions: bool) -> anyhow::Result<bool> {
    let (read_a, read_b) = (read(a)?, read(b)?);
    let mut result = diff(&read_a.events, &read_b.events);
    for divergence in &mut result.divergences {
        read_a.place(&mut divergence.a);
        read_b.place(&mut divergence.b);
    }

    let mut out = io::stdout().lock();
    writeln!(out, "a: {}", read_a.title())?;
    writeln!(out, "b: {}", read_b.title())?;
    if result.policy_differs {
        writeln!(out, "the two runs were held to different policies")?;
    }
    if only_decisions {
        decisions(&mut out, &result)?;
        return Ok(result.is_empty());
    }

    writeln!(out, "\nstep  requests  tool calls  decisions  (a/b)")?;
    for step in &result.steps {
        let verdict = match (step.a, step.b, step.divergences) {
            (Some(_), None, _) => "only in a".to_owned(),
            (None, Some(_), _) => "only in b".to_owned(),
            (_, _, 0) => "same".to_owned(),
            (_, _, 1) => "1 divergence".to_owned(),
            (_, _, n) => format!("{n} divergences"),
        };
        writeln!(
            out,
            "{:>4}  {:>8}  {:>10}  {:>9}  {verdict}",
            step.step,
            pair(step.a, step.b, |c| c.model_requests),
            pair(step.a, step.b, |c| c.tool_calls),
            pair(step.a, step.b, |c| c.decisions),
        )?;
    }

    match result.first() {
        None => writeln!(out, "\nno divergence")?,
        Some(divergence) => {
            first(&mut out, a, b, divergence)?;
            // A fork made by running the program again parts from its
            // parent at its fork marker, which is in the last step it
            // kept: what is live starts at the step after.
            for (name, read) in [("a", &read_a), ("b", &read_b)] {
                let marker = read.events.iter().skip(2).find(|event| {
                    tether_trace::resumed::is_fork(event) && event.step == divergence.step
                });
                if marker.is_some() {
                    writeln!(
                        out,
                        "  {name} was forked at the end of step {}: they part there, and step \
                         {} is its first live step",
                        divergence.step,
                        divergence.step + 1
                    )?;
                }
            }
            let more = result.divergences.len() - 1;
            if more > 0 {
                writeln!(out, "\n{more} more after it")?;
            }
        }
    }
    Ok(result.is_empty())
}
