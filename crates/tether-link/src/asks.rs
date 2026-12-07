//! The questions a run's policy raised, read from its trace.
//!
//! Pure, like `summarize`: events in, asks out. An ask is open while its
//! run waits on it, answered once a `policy.answer` names it, and expired
//! when the run halted with it unanswered. An expired ask on a halted run
//! is still worth showing: resuming the run can carry its answer.
//!
//! A resumed run asks again under a new `seq`, and the ask it abandoned is
//! not in the run as it finally went, so it is not listed.

use serde_json::Value;
use tether_policy::{OnTimeout, PolicyConfig};
use tether_trace::INLINE_LIMIT;
use tether_types::{Event, EventType, RunState, ToolCall};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use crate::blast::blast_radius;
use crate::remote::{ask, Ask};

/// Who a `policy.answer` names when nobody answered and the rule said to
/// deny on timeout.
const TIMEOUT: &str = "timeout";

/// One ask of a run, before it is addressed to a device.
#[derive(Debug, Clone, PartialEq)]
pub struct Raised {
    pub run_id: String,
    pub subject_seq: u64,
    pub step: u64,
    pub prompt: String,
    /// The call asked about. `None` when the ask is about a model request.
    pub call: Option<ToolCall>,
    pub rule: String,
    pub raised_at: OffsetDateTime,
    pub expires_at: OffsetDateTime,
    pub on_timeout: OnTimeout,
    pub status: ask::Status,
    /// Who answered, once someone has.
    pub answered_by: String,
}

impl Raised {
    /// True while a person can still do something about it: answer it, or
    /// resume the run it halted with an answer.
    pub fn is_pending(&self) -> bool {
        self.status != ask::Status::Answered
    }

    /// The ask as one device is sent it, with the nonce issued for this
    /// delivery. `can_snapshot` is the run's.
    pub fn to_ask(&self, nonce: &[u8], can_snapshot: bool) -> Ask {
        let (tool, server, args_json, args_blob, blast) = match &self.call {
            Some(call) => {
                let arguments = call.arguments.to_string();
                let (json, blob) = if arguments.len() <= INLINE_LIMIT {
                    (arguments, String::new())
                } else {
                    (
                        String::new(),
                        tether_trace::blob::hash_bytes(arguments.as_bytes()),
                    )
                };
                (
                    call.name.clone(),
                    call.server.clone(),
                    json,
                    blob,
                    Some(blast_radius(call, can_snapshot)),
                )
            }
            None => Default::default(),
        };
        Ask {
            run_id: self.run_id.clone(),
            subject_seq: self.subject_seq,
            step: u32::try_from(self.step).unwrap_or(u32::MAX),
            prompt: self.prompt.clone(),
            tool,
            server,
            args_json,
            args_blob,
            rule: self.rule.clone(),
            raised_at: self.raised_at.format(&Rfc3339).unwrap_or_default(),
            expires_at: self.expires_at.format(&Rfc3339).unwrap_or_default(),
            on_timeout: match self.on_timeout {
                OnTimeout::Halt => "halt",
                OnTimeout::Deny => "deny",
            }
            .to_owned(),
            blast,
            status: self.status as i32,
            answered_by: self.answered_by.clone(),
            nonce: nonce.to_vec(),
        }
    }
}

/// Every ask of the run as it finally went, in the order raised, except
/// the ones a timeout turned into a deny: those calls were refused and
/// there is nothing left to answer.
pub fn asks(events: &[Event]) -> Vec<Raised> {
    let kept = tether_trace::effective(events);
    // The policy the run is held to now says how long an ask waits.
    let policy = tether_trace::resumed::policy_in_force(events)
        .and_then(|text| PolicyConfig::from_toml(text).ok())
        .unwrap_or_default();
    let wait = policy
        .budget
        .ask_timeout_secs
        .unwrap_or(tether_policy::DEFAULT_ASK_TIMEOUT_SECS);
    let wait = Duration::seconds(i64::try_from(wait).unwrap_or(i64::MAX));

    let halted = kept
        .iter()
        .rev()
        .find_map(|event| match &event.body {
            EventType::RunStateChanged { state, .. } => Some(*state == RunState::Halted),
            _ => None,
        })
        .unwrap_or(false);

    let mut out = Vec::new();
    for event in &kept {
        let EventType::PolicyAsk { subject, prompt } = &event.body else {
            continue;
        };
        let call = kept.iter().find_map(|other| match &other.body {
            EventType::ToolCall(call) if other.seq == *subject => Some(call.clone()),
            _ => None,
        });
        let rule = kept
            .iter()
            .find_map(|other| match &other.body {
                EventType::PolicyDecision {
                    subject: about,
                    rule,
                    ..
                } if about == subject => Some(rule.clone().unwrap_or_default()),
                _ => None,
            })
            .unwrap_or_default();
        let answer = kept.iter().find_map(|other| match &other.body {
            EventType::PolicyAnswer {
                subject: about,
                answered_by,
                ..
            } if about == subject => Some(answered_by.clone()),
            _ => None,
        });
        if answer.as_deref() == Some(TIMEOUT) {
            continue;
        }
        let status = match (&answer, halted) {
            (Some(_), _) => ask::Status::Answered,
            (None, true) => ask::Status::Expired,
            (None, false) => ask::Status::Open,
        };
        let on_timeout = policy
            .rules
            .iter()
            .find(|candidate| candidate.name == rule)
            .map(|rule| rule.on_timeout)
            .unwrap_or_default();
        out.push(Raised {
            run_id: event.run.0.clone(),
            subject_seq: *subject,
            step: event.step,
            prompt: prompt.clone(),
            call,
            rule,
            raised_at: event.ts,
            expires_at: event.ts.saturating_add(wait),
            on_timeout,
            status,
            answered_by: answer.unwrap_or_default(),
        });
    }
    out
}

/// The asks a person can still act on.
pub fn pending(events: &[Event]) -> Vec<Raised> {
    asks(events)
        .into_iter()
        .filter(Raised::is_pending)
        .collect()
}

/// The `Value` of an argument list, for a caller that has only the event.
pub fn arguments_of(events: &[Event], subject_seq: u64) -> Option<&Value> {
    events.iter().find_map(|event| match &event.body {
        EventType::ToolCall(call) if event.seq == subject_seq => Some(&call.arguments),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::Reversible;
    use serde_json::json;

    const POLICY: &str = r#"
[budget]
ask_timeout_secs = 90

[[rule]]
name = "no-rm"
match = { tool = "sandbox.exec", argv0 = "rm" }
action = "ask"

[[rule]]
name = "pushes"
match = { tool = "sandbox.exec", argv0 = "git" }
action = "ask"
on_timeout = "deny"
"#;

    struct Trace(Vec<Event>);

    impl Trace {
        fn new(policy: Option<&str>) -> Self {
            let mut trace = Self(Vec::new());
            let mut created = json!({"agent": "main"});
            if let Some(policy) = policy {
                created["policy"] = json!(policy);
            }
            trace.push(0, "run.created", created);
            trace.push(
                0,
                "run.state",
                json!({"state": "running", "reason": "start"}),
            );
            trace
        }

        fn push(&mut self, step: u64, kind: &str, data: Value) -> u64 {
            let seq = self.0.len() as u64;
            let event = json!({
                "v": 0, "run": "run_test", "seq": seq,
                "ts": format!("2026-12-01T10:00:{:02}Z", seq),
                "step": step, "agent": "main", "hash": "blake3:00",
                "type": kind, "data": data,
            });
            self.0
                .push(serde_json::from_value(event).expect("an event"));
            seq
        }

        /// A call, the decision to ask about it under `rule`, and the ask.
        fn ask(&mut self, step: u64, rule: &str, argv: &[&str]) -> u64 {
            let call = self.push(
                step,
                "tool.call",
                json!({
                    "id": "c", "name": "exec", "server": "sandbox",
                    "arguments": {"argv": argv}, "external": false,
                }),
            );
            self.push(
                step,
                "policy.decision",
                json!({
                    "subject": call, "rule": rule,
                    "decision": {"outcome": "ask", "prompt": "Allow it?"},
                    "budget": {"tokens_used": 0, "tokens_limit": null, "usd_used": 0.0,
                        "usd_limit": null, "wall_secs_used": 0, "wall_secs_limit": null,
                        "tool_calls_used": 0, "tool_calls_limit": null},
                }),
            );
            self.push(
                step,
                "policy.ask",
                json!({"subject": call, "prompt": "Allow it?"}),
            );
            call
        }

        fn answer(&mut self, step: u64, subject: u64, by: &str, allow: bool) {
            self.push(
                step,
                "policy.answer",
                json!({
                    "subject": subject, "answered_by": by, "allow": allow,
                }),
            );
        }

        fn state(&mut self, step: u64, state: &str, reason: &str) {
            self.push(step, "run.state", json!({"state": state, "reason": reason}));
        }
    }

    #[test]
    fn an_ask_nobody_has_answered_is_open_and_says_when_it_runs_out() {
        let mut trace = Trace::new(Some(POLICY));
        let call = trace.ask(1, "no-rm", &["rm", "-rf", "build"]);
        trace.state(1, "suspended", "ask");

        let asks = asks(&trace.0);
        assert_eq!(asks.len(), 1);
        let ask = &asks[0];
        assert_eq!(ask.status, ask::Status::Open);
        assert_eq!((ask.subject_seq, ask.step), (call, 1));
        assert_eq!(ask.rule, "no-rm");
        assert_eq!(ask.on_timeout, OnTimeout::Halt);
        assert_eq!((ask.expires_at - ask.raised_at).whole_seconds(), 90);
        assert!(ask.is_pending());

        let sent = ask.to_ask(&[9; 16], true);
        assert_eq!(sent.run_id, "run_test");
        assert_eq!(
            (sent.tool.as_str(), sent.server.as_str()),
            ("exec", "sandbox")
        );
        let arguments: Value = serde_json::from_str(&sent.args_json).expect("arguments");
        assert_eq!(arguments, json!({"argv": ["rm", "-rf", "build"]}));
        assert_eq!(sent.args_blob, "");
        assert_eq!(sent.prompt, "Allow it?");
        assert_eq!(sent.on_timeout, "halt");
        assert_eq!(sent.status(), ask::Status::Open);
        assert_eq!(sent.nonce, [9; 16]);
        // The ask's ts is seq 4, at 10:00:04, and it waits 90 seconds.
        assert_eq!(sent.raised_at, "2026-12-01T10:00:04Z");
        assert_eq!(sent.expires_at, "2026-12-01T10:01:34Z");
        let blast = sent.blast.expect("a blast radius");
        assert_eq!(blast.touches, ["build"]);
        assert_eq!(blast.reversible(), Reversible::ViaSnapshot);
        assert!(blast.estimate);
    }

    #[test]
    fn an_answered_ask_says_who_answered_and_is_no_longer_pending() {
        let mut trace = Trace::new(Some(POLICY));
        let call = trace.ask(1, "no-rm", &["rm", "x"]);
        trace.answer(1, call, "link:phone-1", true);
        let asks = asks(&trace.0);
        assert_eq!(asks[0].status, ask::Status::Answered);
        assert_eq!(asks[0].answered_by, "link:phone-1");
        assert!(pending(&trace.0).is_empty());
    }

    #[test]
    fn an_ask_the_run_halted_on_is_expired_and_still_pending() {
        let mut trace = Trace::new(Some(POLICY));
        trace.ask(1, "no-rm", &["rm", "x"]);
        trace.state(1, "halted", "ask unanswered after 90 s");
        let pending = pending(&trace.0);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, ask::Status::Expired);
    }

    #[test]
    fn an_ask_a_timeout_denied_is_gone() {
        let mut trace = Trace::new(Some(POLICY));
        let call = trace.ask(1, "pushes", &["git", "push"]);
        // Still open, and it says what its timeout will do.
        assert_eq!(asks(&trace.0)[0].on_timeout, OnTimeout::Deny);
        trace.answer(1, call, "timeout", false);
        assert!(asks(&trace.0).is_empty());
    }

    #[test]
    fn a_resumed_run_lists_the_ask_it_raised_again_and_not_the_one_it_left() {
        let mut trace = Trace::new(Some(POLICY));
        trace.push(1, "checkpoint", json!({"step": 1, "snapshot": null}));
        let first = trace.ask(2, "no-rm", &["rm", "x"]);
        trace.state(2, "halted", "ask unanswered after 90 s");
        trace.state(2, "running", "resumed");
        let second = trace.ask(2, "no-rm", &["rm", "x"]);
        assert_ne!(first, second);

        let asks = asks(&trace.0);
        assert_eq!(asks.len(), 1);
        assert_eq!(asks[0].subject_seq, second);
        assert_eq!(
            asks[0].status,
            ask::Status::Open,
            "the run is running again"
        );
    }

    #[test]
    fn a_run_with_no_recorded_policy_waits_the_default_time() {
        let mut trace = Trace::new(None);
        trace.ask(1, "", &["rm", "x"]);
        let ask = &asks(&trace.0)[0];
        let waits = (ask.expires_at - ask.raised_at).whole_seconds();
        assert_eq!(waits, tether_policy::DEFAULT_ASK_TIMEOUT_SECS as i64);
        assert_eq!(ask.on_timeout, OnTimeout::Halt);
    }

    #[test]
    fn arguments_over_the_inline_cap_are_named_by_their_hash() {
        let mut trace = Trace::new(Some(POLICY));
        let long = "x".repeat(40_000);
        trace.ask(1, "no-rm", &["rm", &long]);
        let sent = asks(&trace.0)[0].to_ask(&[0; 16], false);
        assert_eq!(sent.args_json, "");
        assert!(sent.args_blob.starts_with("blake3:"));
        assert_eq!(
            arguments_of(&trace.0, sent.subject_seq).expect("arguments")["argv"][1],
            long
        );
    }
}
