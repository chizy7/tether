//! `tether-link serve`: the link at work.
//!
//! One loop owns everything: the connection to the relay, a session per
//! connected device, and what it has read of each run. Three things feed
//! it: frames from the relay, the list of runs each project's daemon is
//! asked for every second, and the events of the runs it follows.
//!
//! What it holds of a run is the run's events and nothing made up: every
//! summary, ask and budget it sends is derived from them when it is sent.
//! Stop the link and start it again and a phone is shown the same thing.
//!
//! What the link will not do is not a matter of checks here. It has no
//! request that edits a policy, and nothing a phone sends reaches a command
//! line: an answer is a yes or a no about a call the policy already asked
//! about, and a halt and a resume name a run.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use prost::Message as _;
use tether_trace::{BlobStore, INLINE_LIMIT};
use tether_types::{Event, EventType, RunState};
use tetherd::proto;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::sync::mpsc;

use crate::asks::{self, Raised};
use crate::daemon::{Daemon, Failure, Project};
use crate::push;
use crate::relay::{
    self, client_frame, relay_frame, Envelope, Notify, PushKind, RelayFrame, Unpair,
};
use crate::relay_client::{OtherVersion, RelayClient};
use crate::remote::{
    self, error, frame, request, response, sealed_push, Frame, Packet, Request, Response,
    RunStateKind,
};
use crate::session::{self, Handshake, Nonces, Transport};
use crate::store::{Device, Identity, Store};
use crate::summarize::{self, budget_state, step_detail, step_summaries};

/// The most steps a `Tail` is answered with when it does not say.
const DEFAULT_TAIL_STEPS: usize = 200;

/// The most runs or steps in one answer.
const MAX_PAGE: usize = 200;
const DEFAULT_PAGE: usize = 50;

/// The most bytes of a blob in one answer.
const MAX_BLOB_BYTES: usize = 256 * 1024;

/// How `serve` is run.
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// The relay to use; without one, the one this link was paired through.
    pub relay_url: Option<String>,
    /// The project directories to serve. Empty is the current directory.
    pub projects: Vec<PathBuf>,
    /// How often each daemon is asked for its runs.
    pub poll: Duration,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            relay_url: None,
            projects: Vec::new(),
            poll: Duration::from_secs(1),
        }
    }
}

/// What reaches the loop from the tasks it started.
enum Input {
    Runs {
        project: usize,
        result: Result<Vec<proto::RunSummary>, Failure>,
    },
    Events {
        run_id: String,
        events: Vec<Event>,
    },
    FollowEnded {
        run_id: String,
    },
}

enum Stage {
    Shaking(Box<Handshake>),
    Live(Box<Transport>),
}

/// One connected device.
struct Session {
    stage: Stage,
    /// True once it has said hello.
    greeted: bool,
    /// The project whose runs it is watching; `Some("")` is all of them.
    watch: Option<String>,
    tails: HashSet<String>,
}

struct Run {
    project: usize,
    summary: proto::RunSummary,
    /// The trace so far, in order. Empty until the run is first needed.
    events: Vec<Event>,
    following: bool,
    /// Events before this were already in the trace when the link first
    /// saw the run. They are shown, and are not news: no push goes out for
    /// an ask that was raised before the link was started.
    news_from: u64,
}

impl Run {
    fn blobs(&self) -> BlobStore {
        BlobStore::for_trace(Path::new(&self.summary.trace_path))
    }

    fn can_snapshot(&self) -> bool {
        matches!(self.summary.sandbox.as_str(), "docker" | "firecracker")
    }
}

struct ProjectState {
    project: Project,
    daemon: Daemon,
    online: bool,
    /// False until the daemon has answered once.
    seen: bool,
}

struct Engine {
    store: Store,
    identity: Identity,
    host_name: String,
    devices: Vec<Device>,
    devices_read_at: Option<std::time::SystemTime>,
    /// The paired devices the relay has said are unpaired. Their records
    /// are kept; nothing is read from them or sent to them until the relay
    /// lists them as peers again.
    unpaired: HashSet<String>,
    /// What the person at the terminal is to be told, in order.
    notices: Vec<String>,
    projects: Vec<ProjectState>,
    runs: HashMap<String, Run>,
    sessions: HashMap<String, Session>,
    nonces: Nonces,
    /// What to send the relay, in order, once the current input is handled.
    out: Vec<(client_frame::Kind, Option<String>)>,
    /// Pushes that belong right behind the answer being made: a tail's
    /// asks follow its ack.
    after_answer: Vec<remote::push::Kind>,
    /// The device each recent `Envelope` or `Notify` went to, and whether
    /// it was an `Envelope`, by the frame id it went with, so the relay's
    /// refusal of one can end the right session.
    sent: HashMap<u64, (String, bool)>,
    tx: mpsc::Sender<Input>,
}

fn now_unix() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn failure(code: error::Code, message: impl Into<String>) -> response::Kind {
    response::Kind::Error(remote::Error {
        code: code as i32,
        message: message.into(),
    })
}

fn from_daemon(failure: Failure) -> response::Kind {
    response::Kind::Error(remote::Error {
        code: failure.code as i32,
        message: failure.message,
    })
}

/// The `data` of a run's `run.created`: from its events once they are
/// read, and until then from the first line of its trace.
fn created(run: &Run) -> serde_json::Value {
    let first = match run.events.first() {
        Some(first) => Some(first.clone()),
        None => {
            use std::io::BufRead as _;
            let mut line = String::new();
            std::fs::File::open(&run.summary.trace_path)
                .ok()
                .and_then(|file| std::io::BufReader::new(file).read_line(&mut line).ok())
                .and_then(|_| serde_json::from_str::<Event>(&line).ok())
        }
    };
    match first.map(|event| event.body) {
        Some(EventType::RunCreated(data)) => data,
        _ => serde_json::Value::Null,
    }
}

fn text_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn parsed(ts: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(ts, &Rfc3339).ok()
}

/// Every event of the trace at `path` from line `from` on. A line that is
/// not an event ends the reading: it is the one being written.
fn read_trace(path: &Path, from: usize) -> Vec<Event> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .skip(from)
        .map_while(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Follows one run: its events from `from` on, in batches, until the daemon
/// says the run is over or stops answering.
async fn follow(
    project: Project,
    run_id: String,
    trace: PathBuf,
    from: u64,
    tx: mpsc::Sender<Input>,
) {
    let mut daemon = Daemon::new(project);
    match daemon.events(&run_id, from).await {
        Ok(mut stream) => loop {
            let Ok(Some(first)) = stream.message().await else {
                break;
            };
            // Take what else is ready, so a burst is one input and not many.
            let mut batch = vec![first];
            while batch.len() < 512 {
                let next = tokio::time::timeout(Duration::from_millis(5), stream.message()).await;
                match next {
                    Ok(Ok(Some(event))) => batch.push(event),
                    _ => break,
                }
            }
            let events = batch
                .iter()
                .map_while(|event| serde_json::from_str(&event.json).ok())
                .collect();
            let input = Input::Events {
                run_id: run_id.clone(),
                events,
            };
            if tx.send(input).await.is_err() {
                return;
            }
        },
        // A run from a daemon before this one: its trace is all there is.
        Err(failure) if failure.code == error::Code::NotFound => {
            let from = usize::try_from(from).unwrap_or(usize::MAX);
            let events = tokio::task::spawn_blocking(move || read_trace(&trace, from))
                .await
                .unwrap_or_default();
            let input = Input::Events {
                run_id: run_id.clone(),
                events,
            };
            if tx.send(input).await.is_err() {
                return;
            }
        }
        Err(_) => {}
    }
    let _ = tx.send(Input::FollowEnded { run_id }).await;
}

/// Asks one project's daemon for its runs, again and again.
async fn poll(index: usize, project: Project, every: Duration, tx: mpsc::Sender<Input>) {
    let mut daemon = Daemon::new(project);
    loop {
        let result = daemon.list_runs().await;
        if tx
            .send(Input::Runs {
                project: index,
                result,
            })
            .await
            .is_err()
        {
            return;
        }
        tokio::time::sleep(every).await;
    }
}

impl Engine {
    fn device(&self, device_id: &str) -> Option<&Device> {
        self.devices
            .iter()
            .find(|device| device.device_id == device_id)
    }

    /// Reads `devices.json` again if it changed. A device no longer in it
    /// loses its session now, and the relay is told to stop routing to it.
    fn refresh_devices(&mut self) {
        let modified = std::fs::metadata(self.store.devices_path())
            .and_then(|meta| meta.modified())
            .ok();
        if modified == self.devices_read_at && self.devices_read_at.is_some() {
            return;
        }
        let Ok(devices) = self.store.devices() else {
            // Half-written or unreadable: keep what was read before.
            return;
        };
        self.devices_read_at = modified;
        // A device paired again is a new pairing, and no longer marked.
        self.unpaired = match self.store.unpaired() {
            Ok(marks) => marks.into_keys().collect(),
            Err(_) => HashSet::new(),
        };
        let gone: Vec<String> = self
            .devices
            .iter()
            .filter(|old| !devices.iter().any(|new| new.device_id == old.device_id))
            .map(|old| old.device_id.clone())
            .collect();
        self.devices = devices;
        for device_id in gone {
            tracing::info!(device = %device_id, "device revoked");
            self.end_session(&device_id);
            let unpair = client_frame::Kind::Unpair(Unpair {
                peer_device_id: device_id,
            });
            self.out.push((unpair, None));
        }
    }

    fn end_session(&mut self, device_id: &str) {
        self.sessions.remove(device_id);
        self.nonces.forget_device(device_id);
    }

    /// The relay says, in one way or another, that it no longer has
    /// `device_id` paired with this link. Nothing proves the device asked
    /// for that, so all this does is take access away: the session ends,
    /// nothing more is read from the device or sent to it, and its record
    /// and keys stay where they are, marked. The mark comes off when the
    /// relay lists the device again: see [`Engine::paired_again`].
    fn mark_unpaired(&mut self, device_id: &str, how: &str) {
        let Some(device) = self.device(device_id) else {
            return;
        };
        if self.unpaired.contains(device_id) {
            return;
        }
        let name = device.name.clone();
        let now = OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .ok()
            .and_then(|now| now.format(&Rfc3339).ok())
            .unwrap_or_default();
        if let Err(e) = self.store.mark_unpaired(device_id, &now) {
            // Still unpaired for as long as this process runs.
            tracing::warn!(device = %device_id, "cannot record that a device is unpaired: {e:#}");
        }
        self.unpaired.insert(device_id.to_owned());
        self.end_session(device_id);
        self.notices.push(format!(
            "\"{name}\" ({device_id}) is no longer paired at the relay ({how}). Its record \
             is kept, and it is let in again if the relay lists it again. Otherwise pair \
             it again with `tether-link pair`, or remove it with \
             `tether-link devices revoke {device_id}`"
        ));
    }

    /// The relay lists a marked device as a peer again, so the mark comes
    /// off. That gives the relay nothing: it was never the relay's word
    /// that made the device trusted. Its stored keys do that, and a session
    /// still has to prove them. A mark that could not come off would only
    /// turn a relay's passing fault into every phone pairing again.
    fn paired_again(&mut self, device_id: &str) {
        if !self.unpaired.remove(device_id) {
            return;
        }
        if let Err(e) = self.store.clear_unpaired(device_id) {
            tracing::warn!(device = %device_id, "cannot record that a device is paired again: {e:#}");
        }
        let name = self
            .device(device_id)
            .map(|device| device.name.clone())
            .unwrap_or_default();
        self.notices.push(format!(
            "\"{name}\" ({device_id}) is paired at the relay again"
        ));
    }

    /// The relay's answer to hello lists every device it has paired with
    /// this link. One the link holds that is not there was unpaired while
    /// the link was away, or the relay has forgotten it.
    fn on_hello_ack(&mut self, ack: &relay::RelayHelloAck) {
        self.refresh_devices();
        for peer in &ack.peers {
            self.paired_again(&peer.device_id);
        }
        let missing: Vec<String> = self
            .devices
            .iter()
            .filter(|device| !ack.peers.iter().any(|p| p.device_id == device.device_id))
            .map(|device| device.device_id.clone())
            .collect();
        for device_id in missing {
            self.mark_unpaired(&device_id, "the relay does not list it");
        }
    }

    /// The devices with a session that has said hello.
    fn greeted(&self) -> Vec<String> {
        self.sessions
            .iter()
            .filter(|(_, session)| session.greeted && matches!(session.stage, Stage::Live(_)))
            .map(|(device_id, _)| device_id.clone())
            .collect()
    }

    fn envelope(&mut self, device_id: &str, packet: &Packet) {
        let envelope = client_frame::Kind::Envelope(Envelope {
            to_device: device_id.to_owned(),
            ciphertext: packet.encode_to_vec(),
            from_device: String::new(),
        });
        self.out.push((envelope, Some(device_id.to_owned())));
    }

    /// Seals `body` for a device's session and queues it. Nothing happens
    /// if the device has no live session.
    fn send(&mut self, device_id: &str, id: u64, body: frame::Body) {
        let Some(session) = self.sessions.get_mut(device_id) else {
            return;
        };
        let Stage::Live(transport) = &mut session.stage else {
            return;
        };
        let mut frame = Frame {
            id,
            body: Some(body),
        };
        // The other side reads no frame over the cap, and the relay passes
        // on no packet that holds one. An answer that large is an error in
        // its place, so the phone is not left waiting; a push is not sent.
        let bytes = frame.encoded_len();
        if bytes > session::MAX_FRAME {
            let is_answer = matches!(frame.body, Some(frame::Body::Response(_)));
            tracing::warn!(device = %device_id, "not sending a frame of {bytes} bytes");
            if !is_answer {
                return;
            }
            let kind = failure(
                error::Code::Unknown,
                format!(
                    "the answer is {bytes} bytes and a frame holds {}: ask for less",
                    session::MAX_FRAME
                ),
            );
            frame.body = Some(frame::Body::Response(Response { kind: Some(kind) }));
        }
        match transport.seal(&frame) {
            Ok(packet) => self.envelope(device_id, &packet),
            Err(e) => {
                tracing::warn!(device = %device_id, "ending a session that cannot seal: {e:#}");
                self.end_session(device_id);
            }
        }
    }

    fn push(&mut self, device_id: &str, kind: remote::push::Kind) {
        let body = frame::Body::Push(remote::Push { kind: Some(kind) });
        self.send(device_id, 0, body);
    }

    /// A push to a device that is not connected, sealed so that only it can
    /// read it.
    fn notify(
        &mut self,
        device: &Device,
        kind: PushKind,
        collapse_key: String,
        payload: sealed_push::Kind,
    ) {
        let counter = match self.store.next_push_counter(&device.device_id) {
            Ok(counter) => counter,
            Err(e) => {
                tracing::warn!("no push sent: {e:#}");
                return;
            }
        };
        let sealed = remote::SealedPush {
            sent_at_unix: now_unix(),
            counter,
            kind: Some(payload),
        };
        match push::seal(&device.push_public_key, kind, &sealed) {
            Ok(sealed) => {
                let notify = client_frame::Kind::Notify(Notify {
                    to_device: device.device_id.clone(),
                    kind: kind as i32,
                    collapse_key,
                    sealed,
                });
                // By its frame id, so `NOT_PAIRED` names the device.
                self.out.push((notify, Some(device.device_id.clone())));
            }
            Err(e) => tracing::warn!(device = %device.device_id, "no push sent: {e:#}"),
        }
    }

    /// The paired devices with no session that has said hello. One the
    /// relay has unpaired is not among them: a push to it goes nowhere.
    fn away(&self) -> Vec<Device> {
        let here = self.greeted();
        self.devices
            .iter()
            .filter(|device| !here.contains(&device.device_id))
            .filter(|device| !self.unpaired.contains(&device.device_id))
            .cloned()
            .collect()
    }

    // ---------- runs ----------

    /// A run as the phone lists it. What only the events can say (the
    /// model, the last step, pending asks) is there once they are read.
    fn run_summary(&self, run: &Run) -> remote::RunSummary {
        let summary = &run.summary;
        let project = &self.projects[run.project].project;
        let mut out = remote::RunSummary {
            run_id: summary.run_id.clone(),
            project_id: project.id.clone(),
            agent: summary.agent.clone(),
            model: String::new(),
            // The two enums have the same numbers by design.
            state: summary.state,
            state_reason: summary.state_reason.clone(),
            started_at: summary.started_at.clone(),
            updated_at: summary.updated_at.clone(),
            steps: u32::try_from(summary.steps).unwrap_or(u32::MAX),
            last_seq: summary.last_seq,
            last_step: None,
            budget: summary.budget.as_ref().map(|budget| remote::BudgetState {
                tokens_used: budget.tokens_used,
                tokens_limit: budget.tokens_limit.unwrap_or(0),
                usd_used_micros: (budget.usd_used * 1e6).round() as i64,
                usd_limit_micros: budget
                    .usd_limit
                    .map(|usd| (usd * 1e6).round() as i64)
                    .unwrap_or(0),
                wall_secs_used: budget.wall_secs_used,
                wall_secs_limit: budget.wall_secs_limit.unwrap_or(0),
                tool_calls_used: budget.tool_calls_used,
                tool_calls_limit: budget.tool_calls_limit.unwrap_or(0),
                usd_per_minute_micros: 0,
                secs_to_usd_cap: 0,
            }),
            pending_asks: 0,
            model_only: summary.model_only,
            parent_run_id: summary.parent_run_id.clone(),
            parent_step: u32::try_from(summary.parent_step).unwrap_or(u32::MAX),
            sandbox: summary.sandbox.clone(),
            can_snapshot: run.can_snapshot(),
            resumable: summary.state() == proto::RunState::Halted,
            // Whether its agent reads notes is in its trace, so not known
            // until that is read.
            steerable: false,
            // Until the trace is read: a run with a step and without the
            // one thing the daemon's list says rules a fork out.
            forkable: !summary.model_only && summary.steps > 0,
            rerunnable: false,
            rerun: false,
        };
        // Both are in `run.created`. Only a launched run and a run with a
        // parent are looked at for them.
        if summary.rerunnable || !summary.parent_run_id.is_empty() {
            let created = created(run);
            out.rerun = created["parent"]["mode"] == tether_types::RERUN;
            // The daemon says nothing refuses a rerun of the trace. The
            // program to start is in the project's file, if it still is.
            out.rerunnable = summary.rerunnable
                && created["launched_from"]["agent"]
                    .as_str()
                    .is_some_and(|table| project.agents().iter().any(|agent| agent.name == table));
        }
        if run.events.is_empty() {
            return out;
        }
        // A run the daemon no longer holds has nobody to read a note.
        out.steerable = summary.live && summarize::steerable(&run.events);
        out.forkable = summarize::forkable(&run.events);

        // The events are ahead of the daemon's list by up to one poll.
        let kept = tether_trace::effective(&run.events);
        if let Some(last) = run.events.last() {
            out.last_seq = last.seq;
            out.updated_at = last.ts.format(&Rfc3339).unwrap_or_default();
        }
        let state = kept.iter().rev().find_map(|event| match &event.body {
            EventType::RunStateChanged { state, reason, .. } => Some((*state, reason.clone())),
            _ => None,
        });
        if let Some((state, reason)) = state {
            out.state = match state {
                RunState::Created => RunStateKind::Created,
                RunState::Running => RunStateKind::Running,
                RunState::Suspended => RunStateKind::Suspended,
                RunState::Halted => RunStateKind::Halted,
                RunState::Finished => RunStateKind::Finished,
            } as i32;
            out.state_reason = reason;
            out.resumable = state == RunState::Halted;
        }
        out.model = run
            .events
            .iter()
            .find_map(|event| match &event.body {
                EventType::ModelRequest(request) => Some(request.model.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let blobs = run.blobs();
        let steps = step_summaries(&run.events, &|hash| blobs.get(hash).ok(), None);
        out.steps = u32::try_from(steps.len()).unwrap_or(u32::MAX);
        out.last_step = steps.into_iter().next_back();
        if let Some(budget) = budget_state(&run.events) {
            out.budget = Some(budget);
        }
        out.pending_asks = u32::try_from(asks::pending(&run.events).len()).unwrap_or(u32::MAX);
        out
    }

    fn follow(&mut self, run_id: &str) {
        let Some(run) = self.runs.get_mut(run_id) else {
            return;
        };
        if run.following {
            return;
        }
        run.following = true;
        tokio::spawn(follow(
            self.projects[run.project].project.clone(),
            run_id.to_owned(),
            PathBuf::from(&run.summary.trace_path),
            run.events.len() as u64,
            self.tx.clone(),
        ));
    }

    /// Takes a daemon's list of runs.
    fn on_runs(&mut self, project: usize, result: Result<Vec<proto::RunSummary>, Failure>) {
        let online = result.is_ok();
        let state = &mut self.projects[project];
        let first = !state.seen;
        let changed = state.online != online || first;
        state.online = online;
        if changed {
            let link = remote::LinkState {
                project_id: state.project.id.clone(),
                daemon_online: online,
            };
            for device_id in self.greeted() {
                self.push(&device_id, remote::push::Kind::Link(link.clone()));
            }
        }
        let Ok(list) = result else {
            return;
        };
        self.projects[project].seen = true;

        let mut to_follow = Vec::new();
        let mut appeared = Vec::new();
        for summary in list {
            let run_id = summary.run_id.clone();
            let run = self.runs.entry(run_id.clone()).or_insert_with(|| {
                appeared.push(run_id.clone());
                Run {
                    project,
                    // A run that was there when the link started is not
                    // news; one that appears later is, from its first event.
                    news_from: if first { summary.last_seq + 1 } else { 0 },
                    summary: summary.clone(),
                    events: Vec::new(),
                    following: false,
                }
            });
            run.summary = summary;
            // Follow every run that is not over, and any that is being
            // shown and has grown.
            let behind = run.summary.last_seq + 1 > run.events.len() as u64;
            let wanted = run.summary.state() != proto::RunState::Finished || !run.events.is_empty();
            if behind && wanted && !run.following {
                to_follow.push(run_id);
            }
        }
        for run_id in to_follow {
            self.follow(&run_id);
        }
        if !first {
            for run_id in appeared {
                self.tell_watchers(&run_id);
            }
        }
    }

    /// Sends the run's summary to every device watching its project.
    fn tell_watchers(&mut self, run_id: &str) {
        let Some(run) = self.runs.get(run_id) else {
            return;
        };
        let project_id = self.projects[run.project].project.id.clone();
        let summary = self.run_summary(run);
        let watching: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                session.greeted
                    && session
                        .watch
                        .as_ref()
                        .is_some_and(|watch| watch.is_empty() || *watch == project_id)
            })
            .map(|(device_id, _)| device_id.clone())
            .collect();
        for device_id in watching {
            self.push(&device_id, remote::push::Kind::Run(summary.clone()));
        }
    }

    /// Reads the run's trace if nothing of it has been read yet.
    fn ensure_loaded(&mut self, run_id: &str) {
        let Some(run) = self.runs.get(run_id) else {
            return;
        };
        if !run.events.is_empty() {
            return;
        }
        let events = read_trace(Path::new(&run.summary.trace_path), 0);
        self.on_events(run_id, events);
    }

    /// Takes more of a run's events and sends what follows from them.
    fn on_events(&mut self, run_id: &str, events: Vec<Event>) {
        let Some(run) = self.runs.get_mut(run_id) else {
            return;
        };
        let first_new = run.events.len() as u64;
        for event in events {
            // Dense from 0: anything else is a repeat or a gap, and a gap
            // is filled by the next follow.
            if event.seq == run.events.len() as u64 {
                run.events.push(event);
            }
        }
        if run.events.len() as u64 == first_new {
            return;
        }
        let news_from = run.news_from.max(first_new);
        let news: Vec<Event> = run
            .events
            .iter()
            .filter(|event| event.seq >= news_from)
            .cloned()
            .collect();

        // The steps that changed, to every device tailing the run.
        let tailing: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, session)| session.greeted && session.tails.contains(run_id))
            .map(|(device_id, _)| device_id.clone())
            .collect();
        if !tailing.is_empty() {
            let run = &self.runs[run_id];
            let blobs = run.blobs();
            let changed: Vec<remote::StepSummary> =
                step_summaries(&run.events, &|hash| blobs.get(hash).ok(), None)
                    .into_iter()
                    .filter(|step| step.last_seq >= first_new)
                    .collect();
            for device_id in &tailing {
                for step in &changed {
                    self.push(device_id, remote::push::Kind::Step(step.clone()));
                }
            }
        }
        self.tell_watchers(run_id);

        // What is news: an ask raised, answered or run out, and a run that
        // stopped.
        let raised = asks::asks(&self.runs[run_id].events);
        for event in &news {
            match &event.body {
                EventType::PolicyAsk { subject, .. } | EventType::PolicyAnswer { subject, .. } => {
                    if let Some(ask) = raised.iter().find(|ask| ask.subject_seq == *subject) {
                        self.deliver_ask(ask);
                    }
                }
                EventType::RunStateChanged { state, reason, .. }
                    if matches!(state, RunState::Halted | RunState::Finished) =>
                {
                    if *state == RunState::Halted {
                        let expired: Vec<&Raised> =
                            raised.iter().filter(|ask| ask.is_pending()).collect();
                        for ask in expired {
                            self.deliver_ask(ask);
                        }
                    }
                    let kind = if *state == RunState::Halted {
                        RunStateKind::Halted
                    } else {
                        RunStateKind::Finished
                    };
                    let payload = sealed_push::Kind::RunState(remote::RunStatePush {
                        run_id: run_id.to_owned(),
                        state: kind as i32,
                        reason: reason.clone(),
                        agent: self.runs[run_id].summary.agent.clone(),
                    });
                    for device in self.away() {
                        self.notify(
                            &device,
                            PushKind::RunState,
                            run_id.to_owned(),
                            payload.clone(),
                        );
                    }
                }
                _ => {}
            }
        }
    }

    /// Sends an ask to every paired device: in its session if it has one,
    /// each with a nonce of its own, and as a sealed push if it does not
    /// and the ask is still open.
    fn deliver_ask(&mut self, ask: &Raised) {
        let can_snapshot = self.runs.get(&ask.run_id).is_some_and(Run::can_snapshot);
        for device_id in self.greeted() {
            let nonce = if ask.is_pending() {
                match self.nonces.issue(&device_id, &ask.run_id, ask.subject_seq) {
                    Ok(nonce) => nonce.to_vec(),
                    Err(e) => {
                        tracing::warn!("no nonce: {e:#}");
                        continue;
                    }
                }
            } else {
                Vec::new()
            };
            let sent = ask.to_ask(&nonce, can_snapshot);
            self.push(&device_id, remote::push::Kind::Ask(sent));
        }
        if ask.status != remote::ask::Status::Open {
            return;
        }
        let payload = sealed_push::Kind::Ask(remote::AskPush {
            run_id: ask.run_id.clone(),
            subject_seq: ask.subject_seq,
            tool: ask
                .call
                .as_ref()
                .map(|call| call.name.clone())
                .unwrap_or_default(),
            title: ask.prompt.clone(),
            expires_at: ask.expires_at.format(&Rfc3339).unwrap_or_default(),
        });
        let collapse = format!("{}+{}", ask.run_id, ask.subject_seq);
        for device in self.away() {
            self.notify(&device, PushKind::Ask, collapse.clone(), payload.clone());
        }
    }

    // ---------- the relay ----------

    async fn on_frame(&mut self, frame: RelayFrame) {
        self.refresh_devices();
        match frame.kind {
            Some(relay_frame::Kind::Envelope(envelope)) => self.on_envelope(envelope).await,
            Some(relay_frame::Kind::Peer(peer)) if peer.unpaired => {
                self.mark_unpaired(&peer.device_id, "it was unpaired from the phone");
            }
            Some(relay_frame::Kind::Peer(peer)) => {
                // Only a paired peer is spoken of this way.
                self.paired_again(&peer.device_id);
                if !peer.online {
                    self.end_session(&peer.device_id);
                }
            }
            Some(relay_frame::Kind::Error(error)) => {
                // The device an `Envelope` or a `Notify` was for.
                let (device_id, in_session) = match self.sent.remove(&frame.id) {
                    Some((device_id, in_session)) => (Some(device_id), in_session),
                    None => (None, false),
                };
                match (error.code(), device_id) {
                    (relay::relay_error::Code::PeerOffline, Some(device_id)) => {
                        self.end_session(&device_id);
                    }
                    (relay::relay_error::Code::PeerOffline, None) => {}
                    // The relay dropped a packet of the session, and Noise
                    // counts them: nothing after it would open. The phone
                    // starts again. A push that was dropped is just lost.
                    (relay::relay_error::Code::RateLimited, Some(device_id)) if in_session => {
                        tracing::warn!(device = %device_id, "ending a session: the relay is limiting it");
                        self.end_session(&device_id);
                    }
                    (relay::relay_error::Code::RateLimited, _) => {
                        tracing::warn!("the relay is limiting this link: {}", error.message);
                    }
                    (relay::relay_error::Code::NotPaired, Some(device_id))
                        if self.device(&device_id).is_some() =>
                    {
                        self.mark_unpaired(&device_id, "the relay will not route to it");
                    }
                    // A device revoked here since: the relay agrees.
                    (relay::relay_error::Code::NotPaired, Some(_)) => {}
                    _ => tracing::warn!("the relay said no: {}", error.message),
                }
            }
            _ => {}
        }
    }

    async fn on_envelope(&mut self, envelope: Envelope) {
        let device_id = envelope.from_device;
        let Some(device) = self.device(&device_id).cloned() else {
            // Not paired, or revoked: nothing it sends is read.
            return;
        };
        if self.unpaired.contains(&device_id) {
            // Unpaired at the relay, which should not be routing this. It
            // is let in again when the relay lists it as a peer.
            return;
        }
        let Ok(packet) = Packet::decode(envelope.ciphertext.as_slice()) else {
            return;
        };
        if !packet.handshake.is_empty() {
            self.on_handshake(&device, &packet.handshake);
            return;
        }
        let opened = match self
            .sessions
            .get_mut(&device_id)
            .map(|session| &mut session.stage)
        {
            Some(Stage::Live(transport)) => transport.open(&packet),
            _ => return,
        };
        let frame = match opened {
            Ok(frame) => frame,
            Err(e) => {
                // Noise counts messages: after one that does not open, none
                // will. The phone starts again.
                tracing::warn!(device = %device_id, "ending a session: {e:#}");
                self.end_session(&device_id);
                return;
            }
        };
        let Some(frame::Body::Request(request)) = frame.body else {
            return;
        };
        let kind = self.on_request(&device, request).await;
        let body = frame::Body::Response(Response { kind: Some(kind) });
        self.send(&device_id, frame.id, body);
        for push in std::mem::take(&mut self.after_answer) {
            self.push(&device_id, push);
        }
    }

    /// A handshake message from a paired device: the first of a new
    /// session, or the third of one under way.
    fn on_handshake(&mut self, device: &Device, message: &[u8]) {
        let device_id = &device.device_id;
        if let Some(Session {
            stage: Stage::Shaking(handshake),
            ..
        }) = self.sessions.get_mut(device_id)
        {
            if handshake.read(message).is_ok() && handshake.is_finished() {
                let proved = handshake.remote_static();
                let Some(session) = self.sessions.remove(device_id) else {
                    return;
                };
                let Stage::Shaking(handshake) = session.stage else {
                    return;
                };
                // The key it paired with, or it is not that device.
                if proved.as_deref() != Some(device.static_public_key.as_slice()) {
                    tracing::warn!(device = %device_id, "handshake with a key that is not the paired one");
                    return;
                }
                if let Ok((transport, _)) = handshake.finish() {
                    let session = Session {
                        stage: Stage::Live(Box::new(transport)),
                        greeted: false,
                        watch: None,
                        tails: HashSet::new(),
                    };
                    self.sessions.insert(device_id.clone(), session);
                }
                return;
            }
            // Not the third message: the phone started over.
        }

        self.end_session(device_id);
        let Ok(mut handshake) = Handshake::responder(&self.identity.static_private_key) else {
            return;
        };
        if handshake.read(message).is_err() {
            return;
        }
        let Ok(reply) = handshake.write(&[]) else {
            return;
        };
        let session = Session {
            stage: Stage::Shaking(Box::new(handshake)),
            greeted: false,
            watch: None,
            tails: HashSet::new(),
        };
        self.sessions.insert(device_id.clone(), session);
        let packet = Packet {
            handshake: reply,
            transport: Vec::new(),
        };
        self.envelope(device_id, &packet);
    }

    // ---------- requests ----------

    async fn on_request(&mut self, device: &Device, request: Request) -> response::Kind {
        let device_id = device.device_id.as_str();
        let Some(kind) = request.kind else {
            return failure(
                error::Code::Unsupported,
                "a request this link does not know",
            );
        };
        let greeted = self
            .sessions
            .get(device_id)
            .is_some_and(|session| session.greeted);
        if !greeted && !matches!(kind, request::Kind::Hello(_)) {
            return failure(error::Code::Unauthorized, "say hello first");
        }
        match kind {
            request::Kind::Hello(hello) => self.hello(device, hello),
            request::Kind::ListRuns(list) => self.list_runs(list),
            request::Kind::GetRun(get) => {
                self.ensure_loaded(&get.run_id);
                match self.runs.get(&get.run_id) {
                    Some(run) => response::Kind::Run(self.run_summary(run)),
                    None => failure(error::Code::NotFound, "no such run"),
                }
            }
            request::Kind::WatchRuns(watch) => {
                if let Some(session) = self.sessions.get_mut(device_id) {
                    session.watch = (!watch.stop).then_some(watch.project_id);
                }
                response::Kind::Empty(remote::Empty {})
            }
            request::Kind::Tail(tail) => self.tail(device_id, tail),
            request::Kind::StopTail(stop) => {
                if let Some(session) = self.sessions.get_mut(device_id) {
                    session.tails.remove(&stop.run_id);
                }
                response::Kind::Empty(remote::Empty {})
            }
            request::Kind::GetSteps(get) => {
                self.ensure_loaded(&get.run_id);
                let Some(run) = self.runs.get(&get.run_id) else {
                    return failure(error::Code::NotFound, "no such run");
                };
                let blobs = run.blobs();
                let all = step_summaries(&run.events, &|hash| blobs.get(hash).ok(), None);
                let limit = match get.limit as usize {
                    0 => DEFAULT_PAGE,
                    limit => limit.min(MAX_PAGE),
                };
                response::Kind::Steps(remote::StepList {
                    total_steps: u32::try_from(all.len()).unwrap_or(u32::MAX),
                    steps: all
                        .into_iter()
                        .filter(|step| step.step >= get.from_step)
                        .take(limit)
                        .collect(),
                })
            }
            request::Kind::GetStep(get) => {
                self.ensure_loaded(&get.run_id);
                let Some(run) = self.runs.get(&get.run_id) else {
                    return failure(error::Code::NotFound, "no such run");
                };
                let blobs = run.blobs();
                match step_detail(&run.events, get.step, &|hash| blobs.get(hash).ok(), None) {
                    Some(detail) => response::Kind::Step(detail),
                    None => failure(error::Code::NotFound, "no such step"),
                }
            }
            request::Kind::GetBlob(get) => self.blob(get),
            request::Kind::ListAsks(list) => self.list_asks(device_id, &list.project_id),
            request::Kind::Answer(answer) => self.answer(device, answer).await,
            request::Kind::Halt(halt) => self.halt(device, halt).await,
            request::Kind::Resume(resume) => self.resume(device, resume).await,
            request::Kind::Steer(steer) => self.steer(device, steer).await,
            request::Kind::AmendBudget(amend) => self.amend_budget(device, amend).await,
            request::Kind::Fork(fork) => self.fork(device, fork).await,
            request::Kind::Launch(launch) => self.launch(device, launch).await,
        }
    }

    fn hello(&mut self, device: &Device, hello: remote::Hello) -> response::Kind {
        if hello.device_id != device.device_id {
            return failure(
                error::Code::Unauthorized,
                "that is not this session's device",
            );
        }
        let major = |version: &str| version.split('.').next().map(str::to_owned);
        if major(&hello.protocol_version) != major(remote::PROTOCOL_VERSION) {
            return failure(
                error::Code::Unsupported,
                format!(
                    "this link speaks remote protocol {} and the phone {}",
                    remote::PROTOCOL_VERSION,
                    hello.protocol_version
                ),
            );
        }
        if let Some(session) = self.sessions.get_mut(&device.device_id) {
            session.greeted = true;
        }
        response::Kind::HelloAck(remote::HelloAck {
            protocol_version: remote::PROTOCOL_VERSION.to_owned(),
            link_version: env!("CARGO_PKG_VERSION").to_owned(),
            tether_version: env!("CARGO_PKG_VERSION").to_owned(),
            host_name: self.host_name.clone(),
            projects: self
                .projects
                .iter()
                .map(|state| remote::Project {
                    id: state.project.id.clone(),
                    name: state.project.name.clone(),
                    daemon_online: state.online,
                    // Read now: the file is the person's to edit, and the
                    // list is what it has when the phone asks.
                    agents: state.project.agents(),
                })
                .collect(),
            server_time_unix: now_unix(),
        })
    }

    fn list_runs(&self, list: remote::ListRuns) -> response::Kind {
        let mut runs: Vec<&Run> = self
            .runs
            .values()
            .filter(|run| {
                list.project_id.is_empty()
                    || self.projects[run.project].project.id == list.project_id
            })
            .collect();
        // Newest first, by the time and not by its text.
        runs.sort_by(|a, b| {
            let key = |run: &Run| (parsed(&run.summary.started_at), run.summary.run_id.clone());
            key(b).cmp(&key(a))
        });
        let mut summaries: Vec<remote::RunSummary> = runs
            .into_iter()
            .map(|run| self.run_summary(run))
            .filter(|summary| list.states.is_empty() || list.states.contains(&summary.state))
            .collect();
        if !list.after.is_empty() {
            let at = summaries
                .iter()
                .position(|summary| summary.run_id == list.after);
            summaries = match at {
                Some(at) => summaries.split_off(at + 1),
                None => Vec::new(),
            };
        }
        let limit = match list.limit as usize {
            0 => DEFAULT_PAGE,
            limit => limit.min(MAX_PAGE),
        };
        let more = summaries.len() > limit;
        summaries.truncate(limit);
        let next = match (more, summaries.last()) {
            (true, Some(last)) => last.run_id.clone(),
            _ => String::new(),
        };
        response::Kind::RunList(remote::RunList {
            runs: summaries,
            next,
        })
    }

    fn tail(&mut self, device_id: &str, tail: remote::Tail) -> response::Kind {
        self.ensure_loaded(&tail.run_id);
        let Some(run) = self.runs.get(&tail.run_id) else {
            return failure(error::Code::NotFound, "no such run");
        };
        let blobs = run.blobs();
        let mut steps: Vec<remote::StepSummary> =
            step_summaries(&run.events, &|hash| blobs.get(hash).ok(), None)
                .into_iter()
                .filter(|step| step.last_seq >= tail.from_seq)
                .collect();
        let most = match tail.max_steps as usize {
            0 => DEFAULT_TAIL_STEPS,
            most => most.min(MAX_PAGE),
        };
        if steps.len() > most {
            steps = steps.split_off(steps.len() - most);
        }
        let ack = remote::TailAck {
            last_seq: run.events.last().map(|event| event.seq).unwrap_or(0),
            first_step: steps.first().map(|step| step.step).unwrap_or(0),
            steps,
        };
        // The asks waiting on this run come with the tail, each with a
        // nonce, so the phone can answer from the run's own screen.
        let waiting = asks::pending(&run.events);
        let can_snapshot = run.can_snapshot();
        if let Some(session) = self.sessions.get_mut(device_id) {
            session.tails.insert(tail.run_id.clone());
        }
        // Queued behind the answer: `on_envelope` sends the ack first.
        let mut pushes = Vec::new();
        for ask in &waiting {
            if let Ok(nonce) = self.nonces.issue(device_id, &ask.run_id, ask.subject_seq) {
                pushes.push(ask.to_ask(&nonce, can_snapshot));
            }
        }
        self.after_answer
            .extend(pushes.into_iter().map(remote::push::Kind::Ask));
        response::Kind::TailAck(ack)
    }

    fn blob(&self, get: remote::GetBlob) -> response::Kind {
        let found = self
            .runs
            .values()
            .find_map(|run| run.blobs().get(&get.hash).ok());
        // Arguments over the inline cap are in the event and not in the
        // store: the hash of their JSON is how a summary names them.
        let found = found.or_else(|| {
            self.runs
                .values()
                .flat_map(|run| &run.events)
                .find_map(|event| {
                    let EventType::ToolCall(call) = &event.body else {
                        return None;
                    };
                    let json = call.arguments.to_string();
                    (json.len() > INLINE_LIMIT
                        && tether_trace::blob::hash_bytes(json.as_bytes()) == get.hash)
                        .then(|| json.into_bytes())
                })
        });
        let Some(data) = found else {
            return failure(
                error::Code::NotFound,
                "no such blob in any run this link has read",
            );
        };
        let total = data.len();
        let offset = usize::try_from(get.offset).unwrap_or(usize::MAX).min(total);
        let limit = match get.limit as usize {
            0 => MAX_BLOB_BYTES,
            limit => limit.min(MAX_BLOB_BYTES),
        };
        let end = offset.saturating_add(limit).min(total);
        let json = serde_json::from_slice::<serde_json::Value>(&data).is_ok();
        response::Kind::Blob(remote::Blob {
            hash: get.hash,
            total_bytes: total as u64,
            offset: offset as u64,
            data: data[offset..end].to_vec(),
            content_type: if json {
                "application/json"
            } else {
                "application/octet-stream"
            }
            .to_owned(),
        })
    }

    fn list_asks(&mut self, device_id: &str, project_id: &str) -> response::Kind {
        // An ask is on a run that is not over, and those are all followed;
        // one not read yet is read now.
        let open: Vec<String> = self
            .runs
            .iter()
            .filter(|(_, run)| {
                run.summary.state() != proto::RunState::Finished
                    && (project_id.is_empty()
                        || self.projects[run.project].project.id == project_id)
            })
            .map(|(run_id, _)| run_id.clone())
            .collect();
        let mut out = Vec::new();
        for run_id in open {
            self.ensure_loaded(&run_id);
            let Some(run) = self.runs.get(&run_id) else {
                continue;
            };
            let can_snapshot = run.can_snapshot();
            for ask in asks::pending(&run.events) {
                if let Ok(nonce) = self.nonces.issue(device_id, &ask.run_id, ask.subject_seq) {
                    out.push(ask.to_ask(&nonce, can_snapshot));
                }
            }
        }
        out.sort_by(|a, b| {
            (parsed(&a.raised_at), &a.run_id).cmp(&(parsed(&b.raised_at), &b.run_id))
        });
        response::Kind::Asks(remote::AskList { asks: out })
    }

    /// The answer as the daemon takes it: who, and the signature to keep.
    fn ask_answer(device: &Device, answer: &remote::Answer) -> proto::AskAnswer {
        proto::AskAnswer {
            run_id: answer.run_id.clone(),
            subject_seq: answer.subject_seq,
            allow: answer.allow,
            answered_by: format!("link:{}", device.device_id),
            note: answer.note.clone(),
            device: device.device_id.clone(),
            signature: answer.signature.clone(),
            signature_alg: device.signing_alg.clone(),
        }
    }

    fn refused(device: &Device, what: &str, refusal: &session::Refusal) -> response::Kind {
        // The reason is for this machine's log. The phone is told only that
        // it was refused: a reason is a hint to whoever is guessing.
        tracing::warn!(device = %device.device_id, "{what} refused: {refusal}");
        failure(error::Code::Unauthorized, format!("{what} refused"))
    }

    async fn answer(&mut self, device: &Device, answer: remote::Answer) -> response::Kind {
        if let Err(refusal) = session::check_answer(&self.nonces, device, &answer) {
            return Self::refused(device, "answer", &refusal);
        }
        self.ensure_loaded(&answer.run_id);
        let Some(run) = self.runs.get(&answer.run_id) else {
            return failure(error::Code::NotFound, "no such run");
        };
        let raised = asks::asks(&run.events);
        match raised
            .iter()
            .find(|ask| ask.subject_seq == answer.subject_seq)
        {
            None => return failure(error::Code::NotFound, "no such ask"),
            Some(ask) if ask.status == remote::ask::Status::Answered => {
                return failure(
                    error::Code::AlreadyAnswered,
                    format!("already answered by {}", ask.answered_by),
                );
            }
            Some(ask) if ask.status == remote::ask::Status::Expired => {
                return failure(
                    error::Code::Expired,
                    "the ask ran out and its run halted; resume the run with this answer",
                );
            }
            Some(_) => {}
        }
        let project = run.project;
        let given = Self::ask_answer(device, &answer);
        // The daemon writes `policy.ask` a moment before it starts waiting
        // on the answer, so an answer that is very quick can find nothing
        // waiting yet. The trace says the ask is open: try again briefly.
        let mut result = self.projects[project].daemon.answer(given.clone()).await;
        for _ in 0..4 {
            if !matches!(&result, Err(failure_) if failure_.code == error::Code::NotFound) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            result = self.projects[project].daemon.answer(given.clone()).await;
        }
        match result {
            Ok(()) => {
                self.nonces
                    .consume(&device.device_id, &answer.run_id, answer.subject_seq);
                response::Kind::Empty(remote::Empty {})
            }
            // Still nothing waiting about that call: someone else answered
            // in the moment between.
            Err(failure_) if failure_.code == error::Code::NotFound => {
                failure(error::Code::AlreadyAnswered, failure_.message)
            }
            Err(failure_) => from_daemon(failure_),
        }
    }

    async fn halt(&mut self, device: &Device, halt: remote::Halt) -> response::Kind {
        if let Err(refusal) = session::check_halt(&mut self.nonces, device, &halt, now_unix()) {
            return Self::refused(device, "halt", &refusal);
        }
        let Some(run) = self.runs.get(&halt.run_id) else {
            return failure(error::Code::NotFound, "no such run");
        };
        let project = run.project;
        tracing::info!(device = %device.device_id, run = %halt.run_id, "halt: {}", halt.reason);
        match self.projects[project].daemon.halt(&halt.run_id).await {
            Ok(()) => response::Kind::Empty(remote::Empty {}),
            Err(failure_) => from_daemon(failure_),
        }
    }

    async fn resume(&mut self, device: &Device, resume: remote::Resume) -> response::Kind {
        if let Err(refusal) = session::check_resume(&mut self.nonces, device, &resume, now_unix()) {
            return Self::refused(device, "resume", &refusal);
        }
        self.ensure_loaded(&resume.run_id);
        let Some(run) = self.runs.get(&resume.run_id) else {
            return failure(error::Code::NotFound, "no such run");
        };
        if self.run_summary(run).state != RunStateKind::Halted as i32 {
            return failure(error::Code::NotHalted, "the run is not halted");
        }
        let project = run.project;
        let given = resume
            .answer
            .as_ref()
            .map(|answer| Self::ask_answer(device, answer));
        match self.projects[project]
            .daemon
            .resume(&resume.run_id, given)
            .await
        {
            Ok(summary) => {
                if let Some(answer) = &resume.answer {
                    self.nonces
                        .consume(&device.device_id, &answer.run_id, answer.subject_seq);
                }
                let Some(run) = self.runs.get_mut(&resume.run_id) else {
                    return failure(error::Code::NotFound, "no such run");
                };
                run.summary = summary;
                // The daemon says running; the events will say so shortly.
                let mut resumed = self.run_summary(&self.runs[&resume.run_id]);
                resumed.state = RunStateKind::Running as i32;
                resumed.state_reason = self.runs[&resume.run_id].summary.state_reason.clone();
                resumed.resumable = false;
                self.follow(&resume.run_id);
                response::Kind::Resumed(resumed)
            }
            Err(failure_) if failure_.message.contains("is not halted") => {
                failure(error::Code::NotHalted, failure_.message)
            }
            Err(failure_) => from_daemon(failure_),
        }
    }

    /// The project of a run a steering request names, once the request
    /// itself has been checked: the device, the time, the nonce and the
    /// signature, by the rules for a `Halt`.
    fn steering<T: crate::signing::Timed>(
        &mut self,
        device: &Device,
        message: &T,
        run_id: &str,
    ) -> Result<usize, Box<response::Kind>> {
        session::check_timed(&mut self.nonces, device, message, now_unix())
            .map_err(|refusal| Box::new(Self::refused(device, T::WHAT, &refusal)))?;
        self.ensure_loaded(run_id);
        match self.runs.get(run_id) {
            Some(run) => Ok(run.project),
            None => Err(Box::new(failure(error::Code::NotFound, "no such run"))),
        }
    }

    async fn steer(&mut self, device: &Device, steer: remote::Steer) -> response::Kind {
        let project = match self.steering(device, &steer, &steer.run_id) {
            Ok(project) => project,
            Err(refused) => return *refused,
        };
        let request = proto::SteerRequest {
            run_id: steer.run_id,
            text: steer.text,
            device: device.device_id.clone(),
            signature: steer.signature,
            signature_alg: device.signing_alg.clone(),
        };
        match self.projects[project].daemon.steer(request).await {
            Ok(result) => response::Kind::Steered(remote::SteerResult {
                posted: result.outcome() == proto::steer_result::Outcome::Posted,
                note_id: result.id,
                seq: result.seq,
                rule: result.rule,
                reason: result.reason,
            }),
            Err(failure_) => from_daemon(failure_),
        }
    }

    async fn amend_budget(
        &mut self,
        device: &Device,
        amend: remote::AmendBudget,
    ) -> response::Kind {
        let project = match self.steering(device, &amend, &amend.run_id) {
            Ok(project) => project,
            Err(refused) => return *refused,
        };
        if amend.to <= 0 {
            return failure(
                error::Code::FailedPrecondition,
                "a limit is more than 0: an amend changes a limit and removes none",
            );
        }
        // Dollars cross this protocol in millionths, as every amount does;
        // the daemon and the policy file have them as dollars.
        let to = match amend.field.as_str() {
            "max_usd" => amend.to as f64 / 1e6,
            _ => amend.to as f64,
        };
        let request = proto::AmendBudgetRequest {
            run_id: amend.run_id,
            field: amend.field,
            to,
            note: amend.note,
            device: device.device_id.clone(),
            signature: amend.signature,
            signature_alg: device.signing_alg.clone(),
        };
        match self.projects[project].daemon.amend_budget(request).await {
            Ok(result) => response::Kind::Amended(remote::AmendResult {
                amended: result.outcome() == proto::amend_budget_result::Outcome::Allowed,
                seq: result.seq,
                rule: result.rule,
                reason: result.reason,
            }),
            Err(failure_) => from_daemon(failure_),
        }
    }

    /// Whether a `Fork` of `run_id` with `rerun` has a program to start,
    /// or why not.
    ///
    /// The daemon's word that nothing refuses a rerun of the run comes
    /// first, and is asked for again if the list this link holds does not
    /// have it yet. A daemon from before 0.9 never gives it. That daemon
    /// does not know `rerun` either and would make a plain fork of the
    /// request, so nothing is sent to it.
    async fn rerunnable(&mut self, project: usize, run_id: &str) -> Result<(), String> {
        let run = &self.runs[run_id];
        let from = created(run)["launched_from"]["agent"]
            .as_str()
            .map(str::to_owned);
        let Some(table) = from else {
            return Err(format!(
                "{run_id} was not launched from an [[agent]] table, so there is no program to \
                 start again for it. It can be forked this way at the terminal, where its \
                 command is"
            ));
        };
        let state = &self.projects[project];
        if !state.project.agents().iter().any(|a| a.name == table) {
            return Err(format!(
                "{run_id} was launched from [[agent]] {table:?}, and the project's tether.toml \
                 has no table of that name now"
            ));
        }
        if run.summary.rerunnable {
            return Ok(());
        }
        let listed = self.projects[project].daemon.list_runs().await;
        let now = listed
            .ok()
            .and_then(|runs| runs.into_iter().find(|listed| listed.run_id == run_id));
        match now {
            Some(summary) if summary.rerunnable => {
                if let Some(run) = self.runs.get_mut(run_id) {
                    run.summary.rerunnable = true;
                }
                Ok(())
            }
            _ => Err(format!(
                "{run_id} cannot be forked by running its program again: its agent ran tools \
                 of its own, or it has asked the model nothing yet, or the project's daemon \
                 is from before 0.9"
            )),
        }
    }

    async fn fork(&mut self, device: &Device, fork: remote::Fork) -> response::Kind {
        let project = match self.steering(device, &fork, &fork.run_id) {
            Ok(project) => project,
            Err(refused) => return *refused,
        };
        if fork.rerun {
            if let Err(why) = self.rerunnable(project, &fork.run_id).await {
                return failure(error::Code::FailedPrecondition, why);
            }
        } else if !fork.task.is_empty() {
            // A plain fork's signature does not have the task in it.
            return failure(
                error::Code::FailedPrecondition,
                "a task is for a fork that runs the agent's program again: set rerun with it",
            );
        } else if fork.note.trim().is_empty() {
            // The note is the one event of a plain fork that says who made
            // it, so one from a phone is never made without it. A rerun
            // says who in `launched_from`, and its note is for the agent.
            return failure(
                error::Code::FailedPrecondition,
                "a fork from a phone says why: the note is what records the device that made it",
            );
        }
        let request = proto::ForkRequest {
            run_id: fork.run_id,
            step: u64::from(fork.step),
            // Never a policy: no request from a phone edits one. The fork
            // is held to its parent's.
            policy: String::new(),
            note: fork.note,
            device: device.device_id.clone(),
            signature: fork.signature,
            signature_alg: device.signing_alg.clone(),
            // With rerun the program of the parent's table drives the
            // fork; without, the daemon's own loop carries it on. The
            // table is in the project's file and nowhere a phone names.
            rerun: fork.rerun,
            task: fork.task,
            config_path: match fork.rerun {
                true => text_of(&self.projects[project].project.config()),
                false => String::new(),
            },
        };
        match self.projects[project].daemon.fork(request).await {
            Ok(summary) => {
                let run_id = summary.run_id.clone();
                self.runs.insert(
                    run_id.clone(),
                    Run {
                        project,
                        news_from: 0,
                        summary,
                        events: Vec::new(),
                        following: false,
                    },
                );
                self.follow(&run_id);
                self.tell_watchers(&run_id);
                response::Kind::Forked(self.run_summary(&self.runs[&run_id]))
            }
            Err(failure_) => from_daemon(failure_),
        }
    }

    /// Start an agent of a project's file as a new run, and follow it.
    ///
    /// All the phone names is the project, the table and the task. The
    /// file is the project's own `tether.toml` and the traces go where the
    /// project's runs go; neither is the phone's to say.
    async fn launch(&mut self, device: &Device, launch: remote::Launch) -> response::Kind {
        if let Err(refusal) = session::check_timed(&mut self.nonces, device, &launch, now_unix()) {
            return Self::refused(device, "launch", &refusal);
        }
        let Some(project) = self
            .projects
            .iter()
            .position(|state| state.project.id == launch.project_id)
        else {
            return failure(error::Code::NotFound, "no such project");
        };
        let request = proto::LaunchRequest {
            config_path: text_of(&self.projects[project].project.config()),
            name: launch.name,
            task: launch.task,
            // Beside the daemon, where this link looks for the project's runs.
            dir: String::new(),
            device: device.device_id.clone(),
            signature: launch.signature,
            signature_alg: device.signing_alg.clone(),
        };
        match self.projects[project].daemon.launch(request).await {
            Ok(proto::LaunchResult {
                run: Some(summary), ..
            }) => {
                let run_id = summary.run_id.clone();
                self.runs.insert(
                    run_id.clone(),
                    Run {
                        project,
                        news_from: 0,
                        summary,
                        events: Vec::new(),
                        following: false,
                    },
                );
                self.follow(&run_id);
                self.tell_watchers(&run_id);
                response::Kind::Launched(self.run_summary(&self.runs[&run_id]))
            }
            Ok(_) => failure(error::Code::Unknown, "the daemon launched no run"),
            Err(failure_) => from_daemon(failure_),
        }
    }
}

/// Serves until the task is dropped or something that cannot be retried
/// fails. `status` is told what a person at the terminal would want to
/// know: connected, lost, connected again.
pub async fn serve(
    store: Store,
    options: ServeOptions,
    mut status: impl FnMut(String),
) -> anyhow::Result<()> {
    let _lock = store.lock()?;
    let identity = store
        .identity()?
        .filter(|identity| !identity.relay_url.is_empty() || options.relay_url.is_some())
        .context("no phone is paired with this link yet: run `tether-link pair` first")?;
    let relay_url = options
        .relay_url
        .clone()
        .unwrap_or_else(|| identity.relay_url.clone());

    let dirs = if options.projects.is_empty() {
        vec![std::env::current_dir().context("no current directory")?]
    } else {
        options.projects.clone()
    };
    let (tx, mut rx) = mpsc::channel(256);
    let mut projects = Vec::new();
    for (index, dir) in dirs.iter().enumerate() {
        let project = Project::new(dir)?;
        status(format!(
            "serving {} ({})",
            project.name,
            project.dir.display()
        ));
        tokio::spawn(poll(index, project.clone(), options.poll, tx.clone()));
        projects.push(ProjectState {
            daemon: Daemon::new(project.clone()),
            project,
            online: false,
            seen: false,
        });
    }

    let mut engine = Engine {
        devices: Vec::new(),
        devices_read_at: None,
        unpaired: HashSet::new(),
        notices: Vec::new(),
        host_name: crate::pair::host_name(),
        store,
        identity,
        projects,
        runs: HashMap::new(),
        sessions: HashMap::new(),
        nonces: Nonces::default(),
        out: Vec::new(),
        after_answer: Vec::new(),
        sent: HashMap::new(),
        tx,
    };
    engine.refresh_devices();
    engine.out.clear();

    let mut wait = Duration::from_secs(1);
    loop {
        match RelayClient::connect(&relay_url, &engine.identity).await {
            Ok((relay, ack)) => {
                status(format!("connected to the relay at {relay_url}"));
                wait = Duration::from_secs(1);
                engine.on_hello_ack(&ack);
                let lost = engine.run(relay, &mut rx, &mut status).await;
                status(format!("lost the relay: {lost:#}; connecting again"));
            }
            // Another relay protocol: no use trying again.
            Err(e) if e.is::<OtherVersion>() => return Err(e),
            Err(e) => status(format!("{e:#}; trying again in {} s", wait.as_secs())),
        }
        // Every session went with the connection.
        let devices: Vec<String> = engine.sessions.keys().cloned().collect();
        for device_id in devices {
            engine.end_session(&device_id);
        }
        // Keep reading runs while waiting, so nothing queues up.
        let until = tokio::time::Instant::now() + wait;
        while let Ok(Some(input)) = tokio::time::timeout_at(until, rx.recv()).await {
            engine.on_input(input);
            engine.out.clear();
        }
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

impl Engine {
    fn on_input(&mut self, input: Input) {
        match input {
            Input::Runs { project, result } => self.on_runs(project, result),
            Input::Events { run_id, events } => self.on_events(&run_id, events),
            Input::FollowEnded { run_id } => {
                if let Some(run) = self.runs.get_mut(&run_id) {
                    run.following = false;
                }
            }
        }
    }

    /// Sends everything queued. An error is the connection gone.
    async fn flush(&mut self, relay: &mut RelayClient) -> anyhow::Result<()> {
        for (kind, device) in std::mem::take(&mut self.out) {
            let in_session = matches!(kind, client_frame::Kind::Envelope(_));
            let id = relay.send(kind).await?;
            if let Some(device_id) = device {
                // Only the last few matter: the relay answers at once.
                if self.sent.len() > 1024 {
                    self.sent.clear();
                }
                self.sent.insert(id, (device_id, in_session));
            }
        }
        Ok(())
    }

    /// Runs on one connection until it is lost, and returns why.
    async fn run(
        &mut self,
        mut relay: RelayClient,
        rx: &mut mpsc::Receiver<Input>,
        status: &mut impl FnMut(String),
    ) -> anyhow::Error {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            for notice in std::mem::take(&mut self.notices) {
                status(notice);
            }
            tokio::select! {
                frame = relay.recv() => match frame {
                    Ok(Some(frame)) => self.on_frame(frame).await,
                    Ok(None) => return anyhow::anyhow!("the relay closed the connection"),
                    Err(e) => return e,
                },
                input = rx.recv() => match input {
                    Some(input) => self.on_input(input),
                    None => return anyhow::anyhow!("nothing is reading the daemons any more"),
                },
                _ = tick.tick() => self.refresh_devices(),
            }
            if let Err(e) = self.flush(&mut relay).await {
                return e;
            }
        }
    }
}
