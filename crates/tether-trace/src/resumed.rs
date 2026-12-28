//! Reading a trace that was resumed.
//!
//! A trace is append-only, so a resumed run keeps everything it did before
//! it halted. Resume goes back to the last checkpoint and does the step that
//! was under way again, which leaves that step in the trace twice: once
//! abandoned, once done. A resume is marked by a `run.state` of `running`
//! with the reason `resumed`.
//!
//! A resume may also change the policy the run is held to. The marker then
//! carries the new policy file whole, and the run is held to it from that
//! event on, until a later resume changes it again.
//!
//! A fork whose agent's program was run again (`tether fork --rerun`) has
//! the place it was forked at in its own trace, as a `run.state` of
//! `running` with the reason `forked`. Given a policy of its own, that
//! marker carries it the same way, and the run is held to it from there.

use tether_types::{Event, EventType, RunState};

/// The reason on the `run.state` that marks a resume.
pub const RESUMED: &str = "resumed";

/// True for the `run.state` event that marks a resume.
pub fn is_resume(event: &Event) -> bool {
    matches!(
        &event.body,
        EventType::RunStateChanged {
            state: RunState::Running,
            reason,
            ..
        } if reason == RESUMED
    )
}

/// True for the `run.state` event that marks where a run was forked.
pub fn is_fork(event: &Event) -> bool {
    matches!(
        &event.body,
        EventType::RunStateChanged {
            state: RunState::Running,
            reason,
            ..
        } if reason == crate::fork::FORKED
    )
}

/// The policy files a run was held to, in order, each with the `seq` of the
/// event that brought it in: the one in `run.created`, if the run recorded
/// one, then the one on each resume or fork marker that changed it.
pub fn policies(events: &[Event]) -> Vec<(u64, &str)> {
    events
        .iter()
        .filter_map(|event| {
            let policy = match &event.body {
                EventType::RunCreated(data) => data["policy"].as_str(),
                EventType::RunStateChanged { policy, .. } if is_resume(event) || is_fork(event) => {
                    policy.as_deref()
                }
                _ => None,
            };
            Some((event.seq, policy?))
        })
        .collect()
}

/// The policy file a run is held to after everything in `events`: the last
/// of its [`policies`]. `None` for a run that never recorded one.
pub fn policy_in_force(events: &[Event]) -> Option<&str> {
    policies(events).last().map(|(_, policy)| *policy)
}

/// The policy file in force when the event `seq` was written.
pub fn policy_at(events: &[Event], seq: u64) -> Option<&str> {
    let mut before = policies(events)
        .into_iter()
        .filter(|(from, _)| *from <= seq);
    before.next_back().map(|(_, policy)| policy)
}

/// The events of the run as it finally went: everything except what each
/// resume abandoned, which is the stretch between the checkpoint it went
/// back to and its resume marker. A trace never resumed comes back whole.
pub fn effective(events: &[Event]) -> Vec<&Event> {
    let mut kept: Vec<&Event> = Vec::with_capacity(events.len());
    for event in events {
        if is_resume(event) {
            // Back to the last checkpoint still standing, or to the start of
            // the run if there is none.
            let back_to = kept
                .iter()
                .rposition(|e| matches!(e.body, EventType::Checkpoint { .. }))
                .or_else(|| {
                    kept.iter()
                        .position(|e| matches!(e.body, EventType::RunStateChanged { .. }))
                });
            if let Some(at) = back_to {
                kept.truncate(at + 1);
            }
        }
        kept.push(event);
    }
    kept
}
