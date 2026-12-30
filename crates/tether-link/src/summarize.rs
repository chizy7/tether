//! A trace as the phone sees it: one summary per agent turn.
//!
//! Everything here is derived from trace events and is never written back.
//! The functions are pure: they take the events of a run and a way to look
//! up a blob, and do no I/O of their own. How each field is derived is in
//! `docs/REMOTE.md`, under "How a step summary is derived".
//!
//! A resumed run does the step that was under way again, so its trace holds
//! that step twice. Summaries are made from the run as it finally went
//! ([`tether_trace::effective`]): the abandoned stretch is left out.

use std::collections::BTreeMap;

use serde_json::Value;
use tether_trace::INLINE_LIMIT;
use tether_types::{
    BudgetSnapshot, Decision, Event, EventType, Payload, RunState, ToolCall, ToolResult,
    TETHER_SERVER,
};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::classify::{argv, bare_name, classify, path, Class};
use crate::remote::{
    marker, BudgetState, EventRef, Marker, StepDetail, StepKind, StepSummary, ToolCallView,
};

/// The longest a title is, in characters.
pub const TITLE_CHARS: usize = 80;

/// A path longer than this many characters is shown by its last two parts.
const PATH_CHARS: usize = 40;

/// The longest a tool result's preview is, in bytes.
pub const PREVIEW_BYTES: usize = 1024;

/// A step costing more than this many times the mean of the steps before
/// it is marked as a cost spike.
const SPIKE_FACTOR: i64 = 3;

/// How many steps the spend per minute is taken over.
const RATE_STEPS: usize = 5;

/// How to read a blob by its hash: the trace's blob store, in the link.
/// `None` when the blob is not there, which a summary survives.
pub type Blobs<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

/// The server a tool call is recorded under when the agent ran the tool
/// itself, as `tether-core` names it.
const AGENT_SERVER: &str = "agent";

/// A [`Blobs`] with nothing in it, for a caller that has no blob store.
/// Reasoning steps then have a stand-in for a title.
pub fn no_blobs(_hash: &str) -> Option<Vec<u8>> {
    None
}

/// Where a replay left its recording, when the trace is a replay that did.
/// A trace does not say this of itself; the caller knows it from the replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Divergence {
    pub step: u64,
    pub note: String,
}

/// One step of the run as it finally went.
struct Step<'a> {
    number: u64,
    events: Vec<&'a Event>,
}

/// A step's summary, with what the next step and the budget need from it.
struct Derived {
    summary: StepSummary,
    started: OffsetDateTime,
    ended: OffsetDateTime,
}

fn micros(usd: f64) -> i64 {
    // Saturates at the ends of i64, far past any budget.
    (usd * 1_000_000.0).round() as i64
}

fn rfc3339(ts: OffsetDateTime) -> String {
    ts.format(&Rfc3339).unwrap_or_default()
}

/// `text` cut to at most `max` characters, the last an ellipsis when cut.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn cut_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A path short enough for a title: whole, or its last two parts.
fn short_path(path: &str) -> String {
    if path.chars().count() <= PATH_CHARS {
        return path.to_owned();
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let tail = &parts[parts.len().saturating_sub(2)..];
    format!("…/{}", tail.join("/"))
}

/// The text of a model's reply, from its message blob: the text parts in
/// order, one per line. `None` when the blob is not a message with text.
fn reply_text(blob: &[u8]) -> Option<String> {
    let message: Value = serde_json::from_slice(blob).ok()?;
    let text = match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

fn first_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Whether `event` is the `tool.call` of something the operator asked of
/// the run, a budget amend or a steering note. It is recorded as a call so that policy
/// decides on it, and it is nothing the agent did.
fn is_operators(event: &Event) -> bool {
    matches!(&event.body, EventType::ToolCall(call) if call.server == TETHER_SERVER)
}

impl<'a> Step<'a> {
    /// The agent's tool calls. What the operator asked of the run is not
    /// among them: it is no tool call of the step, in its count, its kind
    /// or its title.
    fn calls(&self) -> impl Iterator<Item = (&'a Event, &'a ToolCall)> + '_ {
        self.events.iter().filter_map(|event| match &event.body {
            EventType::ToolCall(call) if call.server != TETHER_SERVER => Some((*event, call)),
            _ => None,
        })
    }

    /// Whether the event `seq` is something the operator asked of the run.
    fn operators(&self, seq: u64) -> bool {
        self.events
            .iter()
            .any(|event| event.seq == seq && is_operators(event))
    }

    /// The policy's decision about the event `seq`.
    fn decision(&self, seq: u64) -> Option<(&'a Option<String>, &'a Decision)> {
        self.events.iter().find_map(|event| match &event.body {
            EventType::PolicyDecision {
                subject,
                rule,
                decision,
                ..
            } if *subject == seq => Some((rule, decision)),
            _ => None,
        })
    }

    /// The result of the tool call at `seq`.
    fn result(&self, seq: u64, id: &str) -> Option<&'a ToolResult> {
        self.events.iter().find_map(|event| match &event.body {
            EventType::ToolResult(result) if event.parent == Some(seq) || result.id == id => {
                Some(result)
            }
            _ => None,
        })
    }

    /// The reason on the `run.state` that halted the run on this step.
    fn halted(&self) -> Option<&'a str> {
        self.events.iter().find_map(|event| match &event.body {
            EventType::RunStateChanged {
                state: RunState::Halted,
                reason,
                ..
            } => Some(reason.as_str()),
            _ => None,
        })
    }

    fn asks(&self) -> impl Iterator<Item = &'a str> + '_ {
        self.events.iter().filter_map(|event| match &event.body {
            EventType::PolicyAsk { prompt, .. } => Some(prompt.as_str()),
            _ => None,
        })
    }

    /// Every refusal on the step, each with its reason: a rule's deny, and
    /// a person's no to an ask.
    fn denials(&self) -> Vec<String> {
        self.events
            .iter()
            .filter_map(|event| match &event.body {
                // A refused amend is no refusal of the agent's step.
                EventType::PolicyDecision { subject, .. } if self.operators(*subject) => None,
                EventType::PolicyDecision {
                    decision: Decision::Deny { reason },
                    ..
                } => Some(reason.clone()),
                EventType::PolicyAnswer {
                    allow: false,
                    answered_by,
                    note,
                    ..
                } => Some(match note.as_deref() {
                    Some(note) if !note.is_empty() => format!("{answered_by} said no: {note}"),
                    _ => format!("{answered_by} said no"),
                }),
                _ => None,
            })
            .collect()
    }

    /// The hash of the first reply's message blob.
    fn reply(&self) -> Option<&'a str> {
        self.events.iter().find_map(|event| match &event.body {
            EventType::ModelResponse(response) => Some(response.message.as_str()),
            _ => None,
        })
    }

    /// The tick a fork begins with, if the run begins in this step and is
    /// a fork: the one that answers its `run.created`.
    fn opening_tick(&self) -> Option<&'a BudgetSnapshot> {
        let created = self
            .events
            .iter()
            .find(|event| matches!(event.body, EventType::RunCreated(_)))?;
        self.events.iter().find_map(|event| match &event.body {
            EventType::BudgetTick { budget, .. } if event.parent == Some(created.seq) => {
                Some(budget)
            }
            _ => None,
        })
    }

    fn last_tick(&self) -> Option<&'a BudgetSnapshot> {
        self.events
            .iter()
            .rev()
            .find_map(|event| match &event.body {
                EventType::BudgetTick { budget, .. } => Some(budget),
                _ => None,
            })
    }

    /// False for a step that is only the run's bookkeeping: `run.created`
    /// and the `run.state` that starts it are step 0 and are no turn. An
    /// amend makes no turn either: it is shown on the step it lands in.
    fn is_a_turn(&self) -> bool {
        self.halted().is_some()
            || self.events.iter().any(|event| match &event.body {
                EventType::ToolCall(call) => call.server != TETHER_SERVER,
                EventType::ToolResult(_) => !event.parent.is_some_and(|seq| self.operators(seq)),
                EventType::ModelRequest(_)
                | EventType::ModelResponse(_)
                | EventType::PolicyAsk { .. }
                | EventType::PolicyAnswer { .. } => true,
                _ => false,
            })
    }
}

/// The run's events by step, in order, as it finally went. Not every one
/// is a turn: see [`Step::is_a_turn`].
fn by_step(events: &[Event]) -> Vec<Step<'_>> {
    let mut by_number: BTreeMap<u64, Vec<&Event>> = BTreeMap::new();
    for event in tether_trace::effective(events) {
        by_number.entry(event.step).or_default().push(event);
    }
    by_number
        .into_iter()
        .map(|(number, events)| Step { number, events })
        .collect()
}

/// The run's steps in order, as it finally went.
fn steps(events: &[Event]) -> Vec<Step<'_>> {
    by_step(events)
        .into_iter()
        .filter(Step::is_a_turn)
        .collect()
}

fn kind_of(class: Class) -> StepKind {
    match class {
        Class::Read => StepKind::Read,
        Class::Edit => StepKind::Edit,
        Class::Run => StepKind::Run,
        Class::Tool => StepKind::Tool,
    }
}

/// The title of a step whose heaviest call is `call`.
fn tool_title(call: &ToolCall) -> String {
    let name = bare_name(call);
    let title = match classify(call) {
        Class::Run => {
            let words = argv(call);
            match words.as_slice() {
                [] => format!("Run {name}"),
                [command] => format!("Run {command}"),
                [command, argument, ..] => format!("Run {command} {argument}"),
            }
        }
        class => {
            let verb = match class {
                Class::Read => "Read",
                Class::Edit => "Edit",
                _ => name,
            };
            match path(call) {
                Some(path) => format!("{verb} {}", short_path(path)),
                None if verb == name => name.to_owned(),
                None => format!("{verb} with {name}"),
            }
        }
    };
    cut(&title, TITLE_CHARS)
}

fn marker(kind: marker::Kind, note: impl Into<String>) -> Marker {
    Marker {
        kind: kind as i32,
        note: note.into(),
        derived: true,
    }
}

/// Summarizes one step. `before` is the budget at the end of the step
/// before it, and `earlier` the cost of each step before it.
fn derive(
    step: &Step<'_>,
    before: &BudgetSnapshot,
    earlier: &[i64],
    blobs: Blobs<'_>,
    diverged: Option<&Divergence>,
) -> Derived {
    let calls: Vec<(&Event, &ToolCall)> = step.calls().collect();
    let asks: Vec<&str> = step.asks().collect();
    let denials = step.denials();
    let halted = step.halted();
    let reply = step
        .reply()
        .and_then(blobs)
        .and_then(|blob| reply_text(&blob));
    let said = reply.as_deref().map(first_line).unwrap_or("");

    // The heaviest call names the step; the other kinds follow it.
    let mut classes: Vec<Class> = calls.iter().map(|(_, call)| classify(call)).collect();
    classes.sort_unstable_by(|a, b| b.cmp(a));
    classes.dedup();
    let heaviest = classes.first().copied();
    let lead = heaviest.and_then(|class| {
        calls
            .iter()
            .map(|(_, call)| *call)
            .find(|call| classify(call) == class)
    });

    let mut also: Vec<StepKind> = classes.iter().skip(1).copied().map(kind_of).collect();
    let has_model = step.events.iter().any(|event| {
        matches!(
            event.body,
            EventType::ModelRequest(_) | EventType::ModelResponse(_)
        )
    });
    let kind = match heaviest {
        Some(class) => kind_of(class),
        None if has_model => StepKind::Reasoning,
        None if halted.is_some() => StepKind::Halt,
        None if !asks.is_empty() => StepKind::Ask,
        None => StepKind::Reasoning,
    };
    if !asks.is_empty() && kind != StepKind::Ask {
        also.push(StepKind::Ask);
    }
    if halted.is_some() && kind != StepKind::Halt {
        also.push(StepKind::Halt);
    }

    let title = match (lead, kind) {
        (Some(call), _) => tool_title(call),
        (None, StepKind::Halt) => "Halted".to_owned(),
        (None, StepKind::Ask) => "Asked".to_owned(),
        (None, _) if !said.is_empty() => cut(said, TITLE_CHARS),
        (None, _) if step.reply().is_some() => "Model reply".to_owned(),
        (None, _) => "Waiting for the model".to_owned(),
    };

    // What went wrong, if anything did; otherwise what the agent said as it
    // made the calls. A reasoning step's words are already its title.
    let detail = if let Some(reason) = denials.first() {
        format!("Denied: {reason}")
    } else if let Some(reason) = halted {
        format!("Halted: {reason}")
    } else if lead.is_some() {
        said.to_owned()
    } else {
        String::new()
    };

    let tick = step.last_tick().unwrap_or(before);
    let cumulative = micros(tick.usd_used);
    let cost = cumulative.saturating_sub(micros(before.usd_used)).max(0);
    let tokens = tick.tokens_used.saturating_sub(before.tokens_used);

    let mut markers = Vec::new();
    for prompt in &asks {
        markers.push(marker(marker::Kind::Asked, *prompt));
    }
    for reason in &denials {
        markers.push(marker(marker::Kind::Denied, reason.as_str()));
    }
    let spent: i64 = earlier.iter().sum();
    if let Ok(count) = i64::try_from(earlier.len()) {
        // cost > 3 * mean, without the division.
        if spent > 0 && cost.saturating_mul(count) > spent.saturating_mul(SPIKE_FACTOR) {
            let times = cost as f64 * count as f64 / spent as f64;
            markers.push(marker(
                marker::Kind::CostSpike,
                format!("{times:.1} times the mean step before it"),
            ));
        }
    }
    for event in &step.events {
        match &event.body {
            EventType::Checkpoint { snapshot, .. } => markers.push(marker(
                marker::Kind::Checkpoint,
                snapshot.as_deref().unwrap_or(""),
            )),
            // Only an amend that was allowed is an event at all.
            EventType::BudgetAmend {
                field,
                from,
                to,
                by,
                ..
            } => {
                let note = match from {
                    Some(from) => format!("{field} from {from} to {to}, by {by}"),
                    None => format!("{field} set to {to}, by {by}"),
                };
                markers.push(marker(marker::Kind::Amended, note));
            }
            _ => {}
        }
    }
    if let Some(divergence) = diverged.filter(|divergence| divergence.step == step.number) {
        markers.push(marker(marker::Kind::Diverged, divergence.note.as_str()));
    }

    // A step always has an event: it would not be a step otherwise.
    let (started, ended, first_seq, last_seq, run_id) =
        match (step.events.first(), step.events.last()) {
            (Some(first), Some(last)) => {
                (first.ts, last.ts, first.seq, last.seq, first.run.0.clone())
            }
            _ => (
                OffsetDateTime::UNIX_EPOCH,
                OffsetDateTime::UNIX_EPOCH,
                0,
                0,
                String::new(),
            ),
        };
    let duration_ms =
        u32::try_from((ended - started).whole_milliseconds().max(0)).unwrap_or(u32::MAX);

    let summary = StepSummary {
        run_id,
        step: u32::try_from(step.number).unwrap_or(u32::MAX),
        kind: kind as i32,
        also: also.into_iter().map(|kind| kind as i32).collect(),
        title,
        detail,
        tool_calls: u32::try_from(calls.len()).unwrap_or(u32::MAX),
        denied: u32::try_from(denials.len()).unwrap_or(u32::MAX),
        cost_usd_micros: cost,
        cumulative_usd_micros: cumulative,
        tokens,
        started_at: rfc3339(started),
        duration_ms,
        first_seq,
        last_seq,
        markers,
    };
    Derived {
        summary,
        started,
        ended,
    }
}

/// Every step, each with the budget at its end.
fn derive_all(
    events: &[Event],
    blobs: Blobs<'_>,
    diverged: Option<&Divergence>,
) -> Vec<(Derived, BudgetSnapshot)> {
    let mut before = BudgetSnapshot::default();
    let mut costs: Vec<i64> = Vec::new();
    let mut out = Vec::new();
    // Where a fork came from, until the first step of its own says so.
    let created = events
        .iter()
        .find(|event| matches!(event.body, EventType::RunCreated(_)));
    let mut forked = created
        .and_then(tether_trace::fork::parent_of)
        .map(|parent| format!("from {} after step {}", parent.run_id, parent.step));
    // A fork made by running the agent's program again holds the steps it
    // kept as its own, answered from its parent's trace. Its first step of
    // its own is the one after where its trace says it was forked. One
    // that left the recording before that was never forked, and has none.
    let mut live_after = None;
    if let Some(parent) = created.and_then(tether_trace::fork::rerun_of) {
        if let Some(at) = events.iter().find(|e| tether_trace::resumed::is_fork(e)) {
            forked = Some(format!(
                "from {} after step {}, with the program run again",
                parent.run_id, at.step
            ));
            live_after = Some(at.step);
        }
    }
    for step in by_step(events) {
        // A fork opens with a tick: what its parent had spent by the step
        // it keeps up to. That is where its own steps count from, so none
        // of them is charged with the parent's.
        if let Some(tick) = step.opening_tick() {
            before = *tick;
        }
        if !step.is_a_turn() {
            continue;
        }
        let mut derived = derive(&step, &before, &costs, blobs, diverged);
        let own = live_after.is_none_or(|kept| step.number > kept);
        if let Some(from) = forked.take_if(|_| own) {
            let markers = &mut derived.summary.markers;
            markers.insert(0, marker(marker::Kind::Forked, from));
        }
        if let Some(tick) = step.last_tick() {
            before = *tick;
        }
        costs.push(derived.summary.cost_usd_micros);
        out.push((derived, before));
    }
    out
}

/// The last state the run's trace gives it, as it finally went.
fn last_state(events: &[Event]) -> Option<RunState> {
    let kept = tether_trace::effective(events);
    kept.iter().rev().find_map(|event| match &event.body {
        EventType::RunStateChanged { state, .. } => Some(*state),
        _ => None,
    })
}

fn created_says(events: &[Event], key: &str) -> bool {
    events.iter().any(|event| match &event.body {
        EventType::RunCreated(data) => data[key] == true,
        _ => false,
    })
}

/// Whether the trace says a note posted now would have an agent to read
/// it: the run was created `steerable`, is going, and has not been resumed,
/// since a resumed run is carried on by Tether's own loop, which asks for
/// no notes. A fork is never created steerable, for the same reason. The
/// trace cannot say whether the daemon still holds the run; the caller
/// knows that.
pub fn steerable(events: &[Event]) -> bool {
    let resumed = events.iter().any(|event| {
        matches!(
            &event.body,
            EventType::RunStateChanged { state: RunState::Running, reason, .. }
                if reason == "resumed"
        )
    });
    let going = matches!(
        last_state(events),
        Some(RunState::Running | RunState::Suspended)
    );
    created_says(events, "steerable") && going && !resumed
}

/// Whether a fork could start from a step of this run. Never for a run
/// whose agent ran tools of its own, reported or not: nothing could carry
/// it on. Otherwise once a step is over, which a checkpoint says, or the
/// run itself is. A hint for the control; the daemon decides for the step
/// that is asked for.
pub fn forkable(events: &[Event]) -> bool {
    let own_tools = created_says(events, "model_only")
        || events.iter().any(
            |event| matches!(&event.body, EventType::ToolCall(call) if call.server == AGENT_SERVER),
        );
    if own_tools {
        return false;
    }
    let kept = tether_trace::effective(events);
    let a_step_is_over = kept
        .iter()
        .any(|event| matches!(event.body, EventType::Checkpoint { step, .. } if step >= 1));
    let answered = kept
        .iter()
        .any(|event| matches!(event.body, EventType::ModelResponse(_)));
    let over = matches!(
        last_state(events),
        Some(RunState::Halted | RunState::Finished)
    );
    a_step_is_over || (over && answered)
}

/// One summary per step of the run, in order. `events` is the whole trace
/// so far, in `seq` order. `diverged` is `None` for anything but a replay
/// that left its recording.
pub fn step_summaries(
    events: &[Event],
    blobs: Blobs<'_>,
    diverged: Option<&Divergence>,
) -> Vec<StepSummary> {
    derive_all(events, blobs, diverged)
        .into_iter()
        .map(|(derived, _)| derived.summary)
        .collect()
}

/// The name a trace gives an event's type.
fn type_name(body: &EventType) -> &str {
    match body {
        EventType::RunCreated(_) => "run.created",
        EventType::RunStateChanged { .. } => "run.state",
        EventType::RunChild { .. } => "run.child",
        EventType::RunFinished(_) => "run.finished",
        EventType::ModelRequest(_) => "model.request",
        EventType::ModelResponse(_) => "model.response",
        EventType::ToolCall(_) => "tool.call",
        EventType::ToolResult(_) => "tool.result",
        EventType::PolicyDecision { .. } => "policy.decision",
        EventType::PolicyAsk { .. } => "policy.ask",
        EventType::PolicyAnswer { .. } => "policy.answer",
        EventType::SandboxExec(_) => "sandbox.exec",
        EventType::SandboxExit(_) => "sandbox.exit",
        EventType::BudgetTick { .. } => "budget.tick",
        EventType::BudgetAmend { .. } => "budget.amend",
        EventType::SteerNote { .. } => "steer.note",
        EventType::SteerRead { .. } => "steer.read",
        EventType::Checkpoint { .. } => "checkpoint",
        EventType::Nondeterminism(_) => "nondeterminism",
        EventType::Ext { r#type, .. } => r#type,
    }
}

/// One line about an event, for the list under a step.
fn event_line(body: &EventType) -> String {
    let line = match body {
        EventType::RunStateChanged { state, reason, .. } => {
            let state = match state {
                RunState::Created => "created",
                RunState::Running => "running",
                RunState::Suspended => "suspended",
                RunState::Halted => "halted",
                RunState::Finished => "finished",
            };
            format!("{state}: {reason}")
        }
        EventType::ModelRequest(request) => {
            format!("{}, {} messages", request.model, request.messages.len())
        }
        EventType::ModelResponse(response) => {
            let usage = &response.usage;
            format!(
                "{} tool calls, {} tokens in, {} out",
                response.tool_calls.len(),
                usage.input_tokens,
                usage.output_tokens
            )
        }
        EventType::ToolCall(call) if call.server == TETHER_SERVER => {
            format!("{}.{} {}", call.server, call.name, call.arguments)
        }
        EventType::ToolCall(call) => format!("{} {}", call.name, call.arguments),
        EventType::BudgetAmend {
            field,
            from,
            to,
            by,
            note,
            ..
        } => {
            let from = match from {
                Some(from) => from.to_string(),
                None => "no limit".to_owned(),
            };
            match note.as_deref() {
                Some(note) if !note.is_empty() => {
                    format!("{field} from {from} to {to}, by {by}: {note}")
                }
                _ => format!("{field} from {from} to {to}, by {by}"),
            }
        }
        EventType::SteerNote { text, by, .. } => format!("by {by}: {text}"),
        EventType::SteerRead { ids } => format!("the agent took {}", ids.join(", ")),
        EventType::ToolResult(result) => {
            let outcome = if result.is_error { "error" } else { "ok" };
            format!("{outcome}, {} ms", result.duration_ms)
        }
        EventType::PolicyDecision { rule, decision, .. } => {
            let outcome = match decision {
                Decision::Allow => "allow".to_owned(),
                Decision::Deny { reason } => format!("deny: {reason}"),
                Decision::Ask { prompt } => format!("ask: {prompt}"),
            };
            match rule {
                Some(rule) => format!("{outcome} (rule {rule})"),
                None => outcome,
            }
        }
        EventType::PolicyAsk { prompt, .. } => prompt.clone(),
        EventType::PolicyAnswer {
            answered_by, allow, ..
        } => {
            let answer = if *allow { "allow" } else { "deny" };
            format!("{answer}, by {answered_by}")
        }
        EventType::BudgetTick { budget, .. } => {
            format!("${:.4}, {} tokens", budget.usd_used, budget.tokens_used)
        }
        EventType::Checkpoint { snapshot, .. } => snapshot.clone().unwrap_or_default(),
        _ => String::new(),
    };
    cut(&line, 160)
}

/// What the phone shows of one tool call.
fn tool_view(step: &Step<'_>, event: &Event, call: &ToolCall) -> ToolCallView {
    let arguments = call.arguments.to_string();
    // The trace keeps arguments in the event whatever their size. Over the
    // cap the phone gets the hash of their JSON and asks for it; the link
    // serves that from the event, there being no such blob in the store.
    let (args_json, args_blob) = if arguments.len() <= INLINE_LIMIT {
        (arguments, String::new())
    } else {
        (
            String::new(),
            tether_trace::blob::hash_bytes(arguments.as_bytes()),
        )
    };

    let (decision, rule, reason) = match step.decision(event.seq) {
        Some((rule, decision)) => {
            let (word, reason) = match decision {
                Decision::Allow => ("allow", String::new()),
                Decision::Deny { reason } => ("deny", reason.clone()),
                Decision::Ask { prompt } => ("ask", prompt.clone()),
            };
            (word.to_owned(), rule.clone().unwrap_or_default(), reason)
        }
        None => Default::default(),
    };

    let result = step.result(event.seq, &call.id);
    let (result_preview, result_blob) = match result.map(|result| &result.content) {
        Some(Payload::Blob { blob, .. }) => (String::new(), blob.clone()),
        Some(Payload::Inline(Value::String(text))) => {
            (cut_bytes(text, PREVIEW_BYTES).to_owned(), String::new())
        }
        Some(Payload::Inline(value)) => {
            let text = value.to_string();
            (cut_bytes(&text, PREVIEW_BYTES).to_owned(), String::new())
        }
        None => Default::default(),
    };

    ToolCallView {
        call_seq: event.seq,
        name: call.name.clone(),
        server: call.server.clone(),
        args_json,
        args_blob,
        decision,
        rule,
        reason,
        is_error: result.is_some_and(|result| result.is_error),
        result_preview,
        result_blob,
        duration_ms: result
            .map(|result| u32::try_from(result.duration_ms).unwrap_or(u32::MAX))
            .unwrap_or(0),
    }
}

/// Everything about one step: its summary, what the model said, each tool
/// call with its decision and result, and the events it is made of. `None`
/// when the run has no such step.
pub fn step_detail(
    events: &[Event],
    step: u32,
    blobs: Blobs<'_>,
    diverged: Option<&Divergence>,
) -> Option<StepDetail> {
    let summary = step_summaries(events, blobs, diverged)
        .into_iter()
        .find(|summary| summary.step == step)?;
    let steps = steps(events);
    let found = steps.iter().find(|s| s.number == u64::from(step))?;

    let reply_hash = found.reply();
    let text = reply_hash
        .and_then(blobs)
        .and_then(|blob| reply_text(&blob))
        .unwrap_or_default();
    let model_text = cut_bytes(&text, INLINE_LIMIT).to_owned();
    let model_text_blob = match reply_hash {
        Some(hash) if model_text.len() < text.len() => hash.to_owned(),
        _ => String::new(),
    };

    Some(StepDetail {
        summary: Some(summary),
        model_text,
        model_text_blob,
        tools: found
            .calls()
            .map(|(event, call)| tool_view(found, event, call))
            .collect(),
        events: found
            .events
            .iter()
            .map(|event| EventRef {
                seq: event.seq,
                r#type: type_name(&event.body).to_owned(),
                ts: rfc3339(event.ts),
                summary: event_line(&event.body),
            })
            .collect(),
    })
}

/// The run's budget now: the last `budget.tick`, with the spend per minute
/// over the last five steps and how long that leaves before the dollar cap.
/// `None` before the first tick.
pub fn budget_state(events: &[Event]) -> Option<BudgetState> {
    let all = derive_all(events, &no_blobs, None);
    let now = events.iter().rev().find_map(|event| match &event.body {
        EventType::BudgetTick { budget, .. } => Some(*budget),
        _ => None,
    })?;

    let mut state = BudgetState {
        tokens_used: now.tokens_used,
        tokens_limit: now.tokens_limit.unwrap_or(0),
        usd_used_micros: micros(now.usd_used),
        usd_limit_micros: now.usd_limit.map(micros).unwrap_or(0),
        wall_secs_used: now.wall_secs_used,
        wall_secs_limit: now.wall_secs_limit.unwrap_or(0),
        tool_calls_used: now.tool_calls_used,
        tool_calls_limit: now.tool_calls_limit.unwrap_or(0),
        usd_per_minute_micros: 0,
        secs_to_usd_cap: 0,
    };

    // The rate: what the last five steps cost, over the time they took.
    let window = &all[all.len().saturating_sub(RATE_STEPS)..];
    if let (true, Some((first, _)), Some((last, _))) =
        (window.len() >= 2, window.first(), window.last())
    {
        let spent: i64 = window
            .iter()
            .map(|(derived, _)| derived.summary.cost_usd_micros)
            .sum();
        let millis = (last.ended - first.started).whole_milliseconds();
        if spent > 0 && millis > 0 {
            let per_minute = i128::from(spent) * 60_000 / millis;
            state.usd_per_minute_micros = i64::try_from(per_minute).unwrap_or(i64::MAX);
            let left = state.usd_limit_micros - state.usd_used_micros;
            if state.usd_limit_micros > 0 && left > 0 && per_minute > 0 {
                let secs = i128::from(left) * 60 / per_minute;
                state.secs_to_usd_cap = u32::try_from(secs).unwrap_or(u32::MAX);
            }
        }
    }
    Some(state)
}
