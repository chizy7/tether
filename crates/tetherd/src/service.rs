//! The gRPC service: runs held by the daemon, driven over the socket.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tether_core::resume::{self, Prepared, ResumeError, ResumeWith};
use tether_core::tools;
use tether_core::{
    AnswerDetail, Answerer, AskOutcome, AskRequest, Clock, Run, RunConfig, RunDeps, RunError,
    SandboxRef, SystemClock,
};
use tether_mcp::sandbox_server::{SandboxServer, SERVER};
use tether_mcp::McpClient;
use tether_models::anthropic::AnthropicAdapter;
use tether_models::fake::FakeAdapter;
use tether_models::{
    Block, Completion, CompletionRequest, Forward, Message, ModelAdapter, ModelError, ToolDef,
};
use tether_policy::{AgentSpec, KillSwitch, PolicyConfig, RulePolicy};
use tether_sandbox::process::ProcessSandbox;
use tether_sandbox::{Sandbox, SandboxSpec};
use tether_types::{EventType, LaunchedFrom, Payload, Price, RunId, RunState, Usage};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::proto;
use crate::proto::tether_server::Tether;
use crate::summary;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What keeps the daemon up: runs in progress and event streams open.
struct Activity {
    busy: AtomicUsize,
    /// When `busy` last dropped to zero, or the daemon started.
    idle_since: Mutex<Instant>,
}

/// The activity `create_run` begins, ended again if the call returns
/// without having made a run.
struct Starting<'a>(&'a Activity, bool);

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.end();
        }
    }
}

impl Activity {
    fn begin(&self) {
        self.busy.fetch_add(1, Ordering::SeqCst);
    }

    fn end(&self) {
        if self.busy.fetch_sub(1, Ordering::SeqCst) == 1 {
            *lock(&self.idle_since) = Instant::now();
        }
    }

    fn idle(&self) -> Option<Duration> {
        (self.busy.load(Ordering::SeqCst) == 0).then(|| lock(&self.idle_since).elapsed())
    }
}

/// What the trace records as `answered_by` for an answer given over the
/// socket by a caller that is not a paired device: whoever holds the run's
/// answer token, or the operator credential.
const ANSWERED_BY: &str = "operator";

/// What `answered_by` starts with when a paired device answered, through
/// the link: `link:<device_id>`.
const LINK: &str = "link:";

/// An answer on its way to the call that asked: yes or no, who gave it,
/// and what came with it.
type Given = (bool, String, AnswerDetail);

/// What an ask is about, as far as telling two asks apart needs: the type
/// of the event, and for a tool call its name and arguments.
type About = (String, Value, Value);

/// What the event at `seq` of the trace at `path` is about. `seq` is dense
/// from 0, so the event is on that line.
fn about(path: &Path, seq: u64) -> Option<About> {
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().nth(usize::try_from(seq).ok()?)?;
    let mut event: Value = serde_json::from_str(line).ok()?;
    let kind = event["type"].as_str()?.to_owned();
    let (name, arguments) = match kind.as_str() {
        "tool.call" => (
            event["data"]["name"].take(),
            event["data"]["arguments"].take(),
        ),
        "model.request" => (Value::Null, Value::Null),
        _ => return None,
    };
    Some((kind, name, arguments))
}

/// An answer that came with a `Resume`, for the ask the run halted on.
/// Resuming does the step again, so that ask comes again under a new seq.
struct Carried {
    trace: PathBuf,
    about: About,
    given: Given,
}

/// Asks waiting for an `Answer` call, by the seq they are about.
#[derive(Default)]
struct Asks {
    pending: Mutex<HashMap<u64, oneshot::Sender<Given>>>,
    /// The other end of each `pending`, from `expect` until `answer` takes
    /// it. The ask is in the trace between the two, and an `Answer` that
    /// comes then finds its waiter.
    expected: Mutex<HashMap<u64, oneshot::Receiver<Given>>>,
    /// Given to the first ask that is about the same thing, once.
    carried: Mutex<Option<Carried>>,
}

impl Asks {
    /// The carried answer, if `subject` is what it was given about.
    fn carried_for(&self, subject: u64) -> Option<Given> {
        let mut carried = lock(&self.carried);
        let same = carried
            .as_ref()
            .is_some_and(|c| about(&c.trace, subject).as_ref() == Some(&c.about));
        if same {
            carried.take().map(|c| c.given)
        } else {
            None
        }
    }
}

#[async_trait]
impl Answerer for Asks {
    fn expect(&self, ask: &AskRequest) {
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(ask.subject, tx);
        lock(&self.expected).insert(ask.subject, rx);
    }

    async fn answer(&self, ask: &AskRequest) -> AskOutcome {
        let expected = lock(&self.expected).remove(&ask.subject);
        if let Some((allow, answered_by, detail)) = self.carried_for(ask.subject) {
            lock(&self.pending).remove(&ask.subject);
            return AskOutcome::Answered {
                allow,
                answered_by,
                detail,
            };
        }
        let rx = expected.unwrap_or_else(|| {
            let (tx, rx) = oneshot::channel();
            lock(&self.pending).insert(ask.subject, tx);
            rx
        });
        let waited = tokio::time::timeout(Duration::from_secs(ask.timeout_secs), rx).await;
        lock(&self.pending).remove(&ask.subject);
        match waited {
            Ok(Ok((allow, answered_by, detail))) => AskOutcome::Answered {
                allow,
                answered_by,
                detail,
            },
            _ => AskOutcome::Unanswered {
                waited_secs: ask.timeout_secs,
            },
        }
    }
}

/// The provider a run's model calls go to.
enum Provider {
    Anthropic(AnthropicAdapter),
    #[cfg(feature = "openai_compat")]
    OpenAi(tether_models::openai_compat::OpenAiCompatAdapter),
    /// The scripted model, which answers whatever it is asked.
    Scripted(FakeAdapter),
    /// No provider can be reached, and this says why to whatever asks. For
    /// a rerun, which needs none until it leaves its recording.
    Missing(NoProvider),
}

/// Stands where a provider would be when there is none: every request
/// fails with the reason.
struct NoProvider {
    /// The provider there would have been.
    id: String,
    why: String,
}

#[async_trait]
impl ModelAdapter for NoProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn complete(&self, _req: CompletionRequest) -> Result<Completion, ModelError> {
        Err(ModelError::Credentials(self.why.clone()))
    }

    fn price(&self, _model: &str, _usage: &Usage) -> Option<Price> {
        None
    }
}

/// The API shapes the HTTP endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shape {
    /// `POST /v1/messages`.
    Anthropic,
    /// `POST /v1/chat/completions`.
    #[cfg(feature = "openai_compat")]
    OpenAi,
}

/// A run's model adapter: its provider, plus one more way to reach it.
///
/// A request that came in over the HTTP endpoint is already written in the
/// provider's shape. The endpoint leaves it here with [`Upstream::carry`]
/// just before it asks the run for the completion, and it then goes out as
/// the agent wrote it instead of being written again from Tether's form.
/// The run loop sees one adapter either way, and policy has decided before
/// either is sent.
pub(crate) struct Upstream {
    provider: Provider,
    carried: Mutex<Option<Forward>>,
}

impl Upstream {
    fn new(provider: Provider) -> Arc<Self> {
        Arc::new(Self {
            provider,
            carried: Mutex::default(),
        })
    }

    fn adapter(&self) -> &dyn ModelAdapter {
        match &self.provider {
            Provider::Anthropic(adapter) => adapter,
            #[cfg(feature = "openai_compat")]
            Provider::OpenAi(adapter) => adapter,
            Provider::Scripted(adapter) => adapter,
            Provider::Missing(adapter) => adapter,
        }
    }

    /// The one shape this run's provider is spoken to in. `None` for the
    /// scripted model, which has no shape and is answered for in either.
    pub(crate) fn shape(&self) -> Option<Shape> {
        match &self.provider {
            Provider::Anthropic(_) => Some(Shape::Anthropic),
            #[cfg(feature = "openai_compat")]
            Provider::OpenAi(_) => Some(Shape::OpenAi),
            Provider::Scripted(_) | Provider::Missing(_) => None,
        }
    }

    /// Leave a request to be sent as it is by the next completion, or take
    /// back one that was not sent. Only while holding the run.
    pub(crate) fn carry(&self, request: Option<Forward>) {
        *lock(&self.carried) = request;
    }
}

#[async_trait]
impl ModelAdapter for Upstream {
    fn id(&self) -> &str {
        self.adapter().id()
    }

    async fn complete(&self, req: CompletionRequest) -> Result<Completion, ModelError> {
        let carried = lock(&self.carried).take();
        match (&self.provider, carried) {
            (Provider::Anthropic(adapter), Some(request)) => adapter.forward(request).await,
            #[cfg(feature = "openai_compat")]
            (Provider::OpenAi(adapter), Some(request)) => adapter.forward(request).await,
            _ => self.adapter().complete(req).await,
        }
    }

    fn price(&self, model: &str, usage: &Usage) -> Option<Price> {
        self.adapter().price(model, usage)
    }
}

pub(crate) struct Entry {
    pub(crate) run_id: String,
    /// What a call about this run must carry.
    token: String,
    /// What an answer to one of this run's asks must carry.
    answer_token: String,
    /// `None` once the run has finished. One call at a time per run.
    pub(crate) run: tokio::sync::Mutex<Option<Run>>,
    pub(crate) upstream: Arc<Upstream>,
    /// The agent runs its own tools and reports none of them.
    pub(crate) model_only: bool,
    trace: PathBuf,
    kill: KillSwitch,
    asks: Arc<Asks>,
    /// Where a budget amend for the run is posted.
    amends: tether_core::Amends,
    /// Where a note for the run's agent is posted.
    steers: tether_core::Steers,
    /// The run was created by an agent that reads its notes, and that
    /// agent is still the one making its calls.
    steerable: bool,
    /// True until the run finishes or halts.
    in_progress: AtomicBool,
    /// When the agent last made a call on this run, or one returned.
    last_call: Mutex<Instant>,
    /// How long the run may go without one before it is halted.
    idle_timeout: Option<Duration>,
    /// For a rerun: whether it has left its recording. While it has not,
    /// what the operator asked of the recorded run is brought back by the
    /// run itself, and nothing new is taken.
    replay: Option<Arc<tether_core::ReplayState>>,
}

impl Entry {
    /// Note a call on the run now, and again when the returned guard is
    /// dropped: a long model call or tool call is not idleness.
    pub(crate) fn touch(self: &Arc<Self>) -> Touch {
        *lock(&self.last_call) = Instant::now();
        Touch(Arc::clone(self))
    }
}

pub(crate) struct Touch(Arc<Entry>);

impl Drop for Touch {
    fn drop(&mut self) {
        *lock(&self.0.last_call) = Instant::now();
    }
}

struct Inner {
    runs: Mutex<HashMap<String, Arc<Entry>>>,
    /// The run each endpoint token names.
    tokens: Mutex<HashMap<String, Arc<Entry>>>,
    /// Where the HTTP endpoint listens, if it does: `http://127.0.0.1:<port>`.
    endpoint: Option<String>,
    /// The daemon's own directory, where its socket is. `ListRuns` reads
    /// the traces in it.
    dir: PathBuf,
    /// The socket it serves, for telling the programs it launches.
    socket: PathBuf,
    /// The operator credential, as written to `operator.token`.
    operator: String,
    activity: Activity,
    next_run: AtomicU64,
}

/// Whether `request` carries `secret` under `key`. Compared without
/// stopping at the first byte that differs, so the time taken says nothing
/// about how much of a guess was right.
fn carries<T>(request: &Request<T>, key: &str, secret: &str) -> bool {
    let Some(given) = request.metadata().get(key) else {
        return false;
    };
    let (given, secret) = (given.as_bytes(), secret.as_bytes());
    let differing = given
        .iter()
        .zip(secret)
        .fold(0u8, |acc, (x, y)| acc | (x ^ y));
    given.len() == secret.len() && differing == 0
}

/// A token for one run: 128 bits from the system, in hex.
pub(crate) fn new_token() -> Result<String, Status> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| Status::internal(format!("no randomness for the run's token: {e}")))?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("tether-{hex}"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Where a provider's SDK looks for its key. A launched program gets the
/// run's token under the one its provider reads, and the others not at all.
const PROVIDER_KEYS: [&str; 3] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
];

/// The most a task may be, in bytes. It travels in the program's
/// environment, where one string has a limit of its own.
const MAX_TASK: usize = 32 * 1024;

/// How long a launched program may go on after its run has halted.
const LINGER: Duration = Duration::from_secs(5);

/// What a launch has worked out from the file, before it makes the run.
struct Launching {
    /// Where the program runs.
    cwd: PathBuf,
    /// The policy file the run is held to.
    policy: PathBuf,
    /// Where the trace goes.
    dir: PathBuf,
    trace: PathBuf,
    task: String,
}

/// Refuse a task the program could not be given, before any run is made.
fn check_task(task: &str) -> Result<(), Status> {
    if task.len() > MAX_TASK {
        return Err(Status::invalid_argument(format!(
            "the task is {} bytes and the most is {MAX_TASK}: it is given to the program in its environment",
            task.len()
        )));
    }
    if task.contains('\0') {
        return Err(Status::invalid_argument(
            "the task has a NUL byte in it, which no environment variable can hold",
        ));
    }
    Ok(())
}

/// The policy file at `config_path`, read for its `[[agent]]` tables, and
/// the directory what they name is beside.
fn tables(config_path: &str) -> Result<(PathBuf, PathBuf, PolicyConfig), Status> {
    let file = PathBuf::from(config_path);
    let text = std::fs::read_to_string(&file).map_err(|e| invalid("config_path", e))?;
    let config = PolicyConfig::from_toml(&text).map_err(|e| invalid("config", e))?;
    // What a table names is beside the file, not beside the daemon.
    let base = file
        .canonicalize()
        .map_err(|e| invalid("config_path", e))?
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    Ok((file, base, config))
}

/// Where the program of `spec`, a table of `file`, runs and under what.
fn launching(
    spec: &AgentSpec,
    file: &Path,
    base: &Path,
    dir: &Path,
    task: String,
) -> Result<Launching, Status> {
    let beside = |path: &Option<String>| path.as_ref().map(|path| base.join(path));
    let at = Launching {
        cwd: beside(&spec.cwd).unwrap_or_else(|| base.to_path_buf()),
        policy: beside(&spec.policy)
            .unwrap_or_else(|| base.join(file.file_name().unwrap_or_default())),
        dir: std::path::absolute(dir).map_err(|e| invalid("dir", e))?,
        trace: PathBuf::new(),
        task,
    };
    if !at.cwd.is_dir() {
        return Err(Status::failed_precondition(format!(
            "[[agent]] {}: its `cwd`, {}, is not a directory",
            spec.name,
            at.cwd.display()
        )));
    }
    Ok(at)
}

#[derive(Clone)]
pub(crate) struct Daemon {
    inner: Arc<Inner>,
}

/// An `AskAnswer` as what the trace will say of it.
///
/// Who answered is what the daemon knows, not what any caller says. The
/// operator is the one caller taken at its word, and only for a paired
/// device: it cannot sign an answer as the terminal or as a timeout.
fn given(operator: bool, req: proto::AskAnswer) -> Result<Given, Status> {
    let text = |text: String| Some(text).filter(|text| !text.is_empty());
    let (answered_by, mut detail) = if operator && !req.answered_by.is_empty() {
        if req.answered_by.len() == LINK.len() || !req.answered_by.starts_with(LINK) {
            return Err(Status::invalid_argument(format!(
                "answered_by is `{LINK}<device_id>` or empty, not {:?}",
                req.answered_by
            )));
        }
        let signature: String = req.signature.iter().map(|b| format!("{b:02x}")).collect();
        let detail = AnswerDetail {
            device: text(req.device),
            signature: text(signature),
            signature_alg: text(req.signature_alg),
            note: None,
        };
        (req.answered_by, detail)
    } else {
        (ANSWERED_BY.to_owned(), AnswerDetail::default())
    };
    detail.note = text(req.note);
    Ok((req.allow, answered_by, detail))
}

fn resume_error(e: ResumeError) -> Status {
    match e {
        ResumeError::Run(e) => run_error(e),
        other => Status::failed_precondition(other.to_string()),
    }
}

/// A run this daemon did not hold can only be carried on with a provider
/// key of the daemon's own, and it has none.
fn no_key(e: tether_models::ModelError) -> Status {
    Status::failed_precondition(format!(
        "this daemon has no key for the run's provider, and it would be the one making the \
         model calls from here on: {e}. Start the daemon with the key in its environment"
    ))
}

fn invalid(what: &str, e: impl std::fmt::Display) -> Status {
    Status::invalid_argument(format!("{what}: {e}"))
}

fn json<T: serde::de::DeserializeOwned>(what: &str, text: &str) -> Result<T, Status> {
    serde_json::from_str(text).map_err(|e| invalid(what, e))
}

/// JSON that may be left empty, read as `empty`.
fn json_or(what: &str, text: &str, empty: Value) -> Result<Value, Status> {
    if text.trim().is_empty() {
        Ok(empty)
    } else {
        json(what, text)
    }
}

fn run_error(e: RunError) -> Status {
    match e {
        RunError::Halted { .. } | RunError::NotRunning(_) | RunError::Model(_) => {
            Status::failed_precondition(e.to_string())
        }
        RunError::NoSuchCall(_) => Status::not_found(e.to_string()),
        RunError::Tools(_) => Status::unavailable(e.to_string()),
        RunError::Trace(_) | RunError::NotLaunched => Status::internal(e.to_string()),
    }
}

impl Inner {
    /// Halt the runs whose agents have gone quiet for longer than they are
    /// allowed.
    ///
    /// An agent that crashed, or was killed, never says so: it just makes no
    /// more calls. Its run would otherwise stay in progress for ever, with
    /// the daemon, its sandbox and its MCP servers kept alive for nobody.
    /// Halting it writes why to the trace, lets go of the servers, and
    /// leaves the run resumable.
    async fn halt_abandoned(&self) {
        let quiet: Vec<Arc<Entry>> = lock(&self.runs)
            .values()
            .filter(|entry| entry.in_progress.load(Ordering::SeqCst))
            .filter(|entry| {
                entry
                    .idle_timeout
                    .is_some_and(|limit| lock(&entry.last_call).elapsed() >= limit)
            })
            .cloned()
            .collect();
        for entry in quiet {
            // A call in flight holds the run: that is work, not idleness.
            let Ok(mut guard) = entry.run.try_lock() else {
                continue;
            };
            let Some(run) = guard.as_mut() else { continue };
            if !matches!(run.state(), RunState::Running | RunState::Suspended) {
                continue;
            }
            let secs = entry.idle_timeout.map_or(0, |limit| limit.as_secs());
            let reason = format!("kill switch: no call from the agent for {secs} s");
            entry.kill.trip(&reason);
            if let Err(e) = run.halt_as_recorded(&reason, false).await {
                tracing::warn!("halting an abandoned run: {e}");
            }
            if entry.in_progress.swap(false, Ordering::SeqCst) {
                self.activity.end();
            }
        }
    }
}

impl Daemon {
    /// A daemon with no runs. `endpoint` is where its HTTP endpoint
    /// listens, for telling the runs it creates. `socket` is the socket it
    /// serves, `dir` its own directory, and `operator` the credential
    /// written there.
    pub(crate) fn new(
        endpoint: Option<String>,
        socket: PathBuf,
        dir: PathBuf,
        operator: String,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                runs: Mutex::default(),
                tokens: Mutex::default(),
                endpoint,
                socket,
                dir,
                operator,
                activity: Activity {
                    busy: AtomicUsize::new(0),
                    idle_since: Mutex::new(Instant::now()),
                },
                next_run: AtomicU64::new(0),
            }),
        }
    }

    /// Resolves once nothing has been in progress for `idle`. Never, if
    /// `idle` is zero: the daemon then stays until it is stopped.
    pub(crate) fn idle_for(&self, idle: Duration) -> impl Future<Output = ()> + Send + 'static {
        let inner = self.inner.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                inner.halt_abandoned().await;
                if idle.is_zero() {
                    continue;
                }
                if inner.activity.idle().is_some_and(|quiet| quiet >= idle) {
                    return;
                }
            }
        }
    }

    fn entry(&self, run_id: &str) -> Result<Arc<Entry>, Status> {
        lock(&self.inner.runs)
            .get(run_id)
            .cloned()
            .ok_or_else(|| Status::not_found(format!("no such run: {run_id}")))
    }

    /// The run a call is about, if the call carries that run's token. A
    /// run id is easy to guess and says nothing about who is calling.
    fn authorized<T>(&self, request: &Request<T>, run_id: &str) -> Result<Arc<Entry>, Status> {
        let entry = self.entry(run_id)?;
        if !carries(request, crate::RUN_TOKEN, &entry.token) {
            return Err(Status::unauthenticated(format!(
                "this call needs the token of {run_id} as `{}` metadata; CreateRun gave it to \
                 the run's creator. An SDK that does not send it is older than this daemon",
                crate::RUN_TOKEN
            )));
        }
        Ok(entry)
    }

    /// Whether a call carries the operator credential.
    fn operator<T>(&self, request: &Request<T>) -> bool {
        carries(request, crate::OPERATOR_TOKEN, &self.inner.operator)
    }

    /// Refuse a call that is for the operator and nobody else, unless it
    /// carries the operator credential. One that carries a run's token or
    /// its answer token instead is told that those cannot do `what`.
    fn operator_only<T>(&self, request: &Request<T>, rpc: &str, what: &str) -> Result<(), Status> {
        if self.operator(request) {
            return Ok(());
        }
        let of_a_run = [crate::RUN_TOKEN, crate::ANSWER_TOKEN]
            .iter()
            .any(|key| request.metadata().contains_key(*key));
        let needs = format!(
            "{rpc} needs the operator credential as `{}` metadata, from `{}` beside the socket",
            crate::OPERATOR_TOKEN,
            crate::OPERATOR_FILE
        );
        Err(if of_a_run {
            Status::permission_denied(format!(
                "{needs}. A run's own token and its answer token cannot {what}"
            ))
        } else {
            Status::unauthenticated(needs)
        })
    }

    /// Refuse `what` for a rerun that is still on its recording. The run
    /// brings back what the operator asked of the recorded run, where the
    /// recording has it, and takes nothing new until it is live: one posted
    /// now would wait for that, and its caller with it.
    fn off_recording(entry: &Entry, what: &str) -> Result<(), Status> {
        match &entry.replay {
            Some(state) if !state.left() => Err(Status::failed_precondition(format!(
                "{} is a rerun still answered from its recording, and takes no {what} until \
                 it is live. What the recording has is brought back where it was",
                entry.run_id
            ))),
            _ => Ok(()),
        }
    }

    /// The model a rerun of `recording` is answered by once it is live:
    /// the script if one was given, else the recorded provider with the
    /// key this daemon holds. With neither it is still a rerun, answered
    /// from its recording, and the first live request says what is missing.
    fn live_model(
        recording: &tether_core::Recording,
        script_path: &str,
    ) -> Result<Arc<Upstream>, Status> {
        if !script_path.is_empty() {
            let scripted = proto::CreateRunRequest {
                provider: "fake".to_owned(),
                script_path: script_path.to_owned(),
                ..Default::default()
            };
            return Self::model(&scripted);
        }
        let provider = recording
            .events()
            .iter()
            .find_map(|event| match &event.body {
                EventType::ModelRequest(request) => Some(request.provider.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let why = match provider.as_str() {
            "fake" => "the recording was made with scripted replies, and there is no provider \
                       behind them to go on with; give replies to stand in with --script"
                .to_owned(),
            _ => match Self::recorded_model(recording) {
                Ok(upstream) => return Ok(upstream),
                Err(status) => status.message().to_owned(),
            },
        };
        Ok(Upstream::new(Provider::Missing(NoProvider {
            id: provider,
            why: format!("the run left its recording and nothing can answer it live: {why}"),
        })))
    }

    /// The run a call is about, if the call carries that run's token or the
    /// operator credential: for what an operator may do to any run, which
    /// is stop it and read it.
    fn authorized_or_operator<T>(
        &self,
        request: &Request<T>,
        run_id: &str,
    ) -> Result<Arc<Entry>, Status> {
        if self.operator(request) {
            return self.entry(run_id);
        }
        self.authorized(request, run_id)
    }

    /// The run an endpoint token names.
    pub(crate) fn entry_for(&self, token: &str) -> Option<Arc<Entry>> {
        lock(&self.inner.tokens).get(token).cloned()
    }

    /// Note that a run is over, once.
    fn ended(&self, entry: &Entry) {
        if entry.in_progress.swap(false, Ordering::SeqCst) {
            self.inner.activity.end();
        }
    }

    /// Note the run's end if a failed call left it halted.
    pub(crate) fn settle(&self, entry: &Entry, run: &Run, e: &RunError) {
        // A run whose trace cannot be written is over as well: nothing more
        // can be recorded, so nothing more will be done.
        if run.state() != RunState::Running || matches!(e, RunError::Trace(_)) {
            self.ended(entry);
        }
    }

    /// Turn a failed call into a status, noting the run's end if it halted.
    fn failed(&self, entry: &Entry, run: &Run, e: RunError) -> Status {
        self.settle(entry, run, &e);
        run_error(e)
    }

    /// Where the trace of a run this daemon does not hold would be: in its
    /// own directory, under the run's id.
    fn trace_of(&self, run_id: &str) -> Result<PathBuf, Status> {
        // An id is a name in that directory and never a path out of it.
        let plain = !run_id.is_empty()
            && run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        let trace = self.inner.dir.join(format!("{run_id}.jsonl"));
        if plain && trace.is_file() {
            Ok(trace)
        } else {
            Err(Status::not_found(format!("no such run: {run_id}")))
        }
    }

    /// The provider a run this daemon never held was recorded with, to
    /// carry it on with.
    fn recorded_model(recording: &tether_core::Recording) -> Result<Arc<Upstream>, Status> {
        let requests = || {
            recording
                .events()
                .iter()
                .filter_map(|event| match &event.body {
                    EventType::ModelRequest(request) => Some(request),
                    _ => None,
                })
        };
        let provider = match requests().next().map(|request| request.provider.as_str()) {
            Some("anthropic") => {
                let mut adapter = AnthropicAdapter::from_env().map_err(no_key)?;
                // Headers are not in a trace. This request field needs one.
                if requests().any(|request| request.params.get("fallbacks").is_some()) {
                    adapter = adapter.beta("server-side-fallback-2026-07-01");
                }
                Provider::Anthropic(adapter)
            }
            #[cfg(feature = "openai_compat")]
            Some("openai_compat") => Provider::OpenAi(
                tether_models::openai_compat::OpenAiCompatAdapter::from_env().map_err(no_key)?,
            ),
            Some(other) => {
                return Err(Status::failed_precondition(format!(
                    "this daemon did not hold the run and has no adapter for its provider \
                     {other:?}; use `tether resume` or `tether fork` on its trace"
                )))
            }
            None => {
                return Err(Status::failed_precondition(
                    "the run made no model request to carry on from",
                ))
            }
        };
        Ok(Upstream::new(provider))
    }

    /// Carry a resumed run on with no agent, to its end or its next halt.
    async fn carry_on(self, entry: Arc<Entry>, next: tether_core::ResumeNext) {
        let mut guard = entry.run.lock().await;
        let Some(mut run) = guard.take() else {
            self.ended(&entry);
            return;
        };
        match crate::unattended::carry_on_resumed(&mut run, next).await {
            Ok(said) => {
                if let Err(e) = run.finish(Value::String(said)).await {
                    tracing::warn!("finishing {}: {e}", entry.run_id);
                }
            }
            Err(e) => {
                tracing::info!("{} stopped after its resume: {e}", entry.run_id);
                // Halted again, and held, so it can be resumed again.
                *guard = Some(run);
            }
        }
        if lock(&entry.asks.carried).take().is_some() {
            tracing::warn!(
                "the answer given with the resume of {} answered nothing: the run did not \
                 ask about that call again",
                entry.run_id
            );
        }
        self.ended(&entry);
    }

    fn model(req: &proto::CreateRunRequest) -> Result<Arc<Upstream>, Status> {
        let provider = Self::provider(req)?;
        Ok(Upstream::new(provider))
    }

    fn provider(req: &proto::CreateRunRequest) -> Result<Provider, Status> {
        match req.provider.as_str() {
            "" | "anthropic" => {
                let mut adapter = AnthropicAdapter::from_env()
                    .map_err(|e| Status::failed_precondition(e.to_string()))?;
                for beta in &req.betas {
                    adapter = adapter.beta(beta);
                }
                Ok(Provider::Anthropic(adapter))
            }
            #[cfg(feature = "openai_compat")]
            "openai_compat" => {
                let adapter = tether_models::openai_compat::OpenAiCompatAdapter::from_env()
                    .map_err(|e| Status::failed_precondition(e.to_string()))?;
                Ok(Provider::OpenAi(adapter))
            }
            "fake" => {
                let text = std::fs::read_to_string(&req.script_path)
                    .map_err(|e| invalid("script_path", e))?;
                let script: Value = json("script", &text)?;
                let replies: Vec<Vec<Block>> = serde_json::from_value(script["replies"].clone())
                    .map_err(|e| invalid("script replies", e))?;
                // A script may put a flat price on each reply, so a dollar
                // budget has something to count without a provider.
                let price = match &script["usd_per_call"] {
                    Value::Null => 0.0,
                    price => price
                        .as_f64()
                        .filter(|price| price.is_finite() && *price >= 0.0)
                        .ok_or_else(|| invalid("script usd_per_call", "not a price"))?,
                };
                Ok(Provider::Scripted(
                    FakeAdapter::new(replies.into_iter().map(Completion::new)).priced(price),
                ))
            }
            other => Err(Status::unimplemented(format!(
                "no adapter for provider {other:?}"
            ))),
        }
    }
    fn new_run_id(&self) -> String {
        format!(
            "run_{}_{}",
            SystemClock.now_ms(),
            self.inner.next_run.fetch_add(1, Ordering::SeqCst)
        )
    }

    /// Start a rerun that was worked out, and hold it for the program that
    /// attaches to it. What comes back is what that program is given.
    async fn hold_rerun(
        &self,
        prepared: tether_core::rerun::Prepared,
        upstream: Arc<Upstream>,
        trace: &Path,
        run_id: String,
        start_servers: bool,
    ) -> Result<(proto::Run, Arc<Entry>), Status> {
        let steerable = prepared.steerable();
        let idle_timeout = prepared.idle_timeout();
        let asks = Arc::new(Asks::default());
        let with = tether_core::rerun::RerunWith {
            model: upstream.clone(),
            answerer: asks.clone(),
            clock: Arc::new(SystemClock),
            start_servers,
        };
        let started = prepared
            .start(trace, RunId(run_id.clone()), with)
            .await
            .map_err(resume_error)?;

        let tools = started
            .run
            .tools()
            .iter()
            .map(|tool| proto::ToolSpec {
                name: tool.name.clone(),
                server: tool.server.clone(),
                description: tool.description.clone(),
                input_schema_json: tool.input_schema.to_string(),
            })
            .collect();
        let (token, answer_token) = (new_token()?, new_token()?);
        let entry = Arc::new(Entry {
            run_id: run_id.clone(),
            token: token.clone(),
            answer_token: answer_token.clone(),
            amends: started.run.amends(),
            steers: started.run.steers(),
            // The program that read its notes is the one asking again.
            steerable,
            run: tokio::sync::Mutex::new(Some(started.run)),
            upstream,
            model_only: false,
            trace: trace.to_path_buf(),
            kill: started.kill,
            asks,
            in_progress: AtomicBool::new(true),
            last_call: Mutex::new(Instant::now()),
            idle_timeout,
            replay: Some(started.state),
        });
        lock(&self.inner.runs).insert(run_id.clone(), entry.clone());
        lock(&self.inner.tokens).insert(token.clone(), entry.clone());
        let made = proto::Run {
            run_id,
            trace_path: trace.to_string_lossy().into_owned(),
            tools,
            endpoint: self.inner.endpoint.clone().unwrap_or_default(),
            token,
            answer_token,
        };
        Ok((made, entry))
    }

    /// `Fork` with `rerun`: fork `parent_trace` at the end of a step by
    /// starting the program of the `[[agent]]` table it was launched from.
    async fn fork_rerun(
        &self,
        req: proto::ForkRequest,
        held: Option<Arc<Entry>>,
        parent_trace: &Path,
        note: Option<tether_core::Note>,
    ) -> Result<proto::RunSummary, Status> {
        let text = |text: String| Some(text).filter(|text| !text.is_empty());
        let run_id = req.run_id;
        check_task(&req.task)?;
        // Until the fork is in progress, this call is what keeps the
        // daemon from deciding it is idle.
        self.inner.activity.begin();
        let mut starting = Starting(&self.inner.activity, true);
        let recording = tether_core::Recording::load(parent_trace).map_err(|e| {
            Status::failed_precondition(format!("reading {}: {e}", parent_trace.display()))
        })?;
        // Everything that refuses does so here, before anything is made.
        if let Some(why) = tether_core::rerun::refusal(&recording) {
            return Err(Status::failed_precondition(format!(
                "{run_id} cannot be rerun: {why}"
            )));
        }
        let Some(recorded) = recording.launched_from() else {
            return Err(Status::failed_precondition(format!(
                "{run_id} was not launched from an [[agent]] table (its run.created has no                  launched_from), so this daemon has no command to run again for it. Fork it                  where its command is: tether fork <trace> --at {} --rerun -- <command>",
                req.step
            )));
        };
        if req.config_path.is_empty() {
            return Err(Status::invalid_argument(format!(
                "config_path: give the policy file that has the [[agent]] table {:?}, which                  {run_id} was launched from",
                recorded.agent
            )));
        }
        let (file, base, config) = tables(&req.config_path)?;
        let Some(spec) = config
            .agents
            .iter()
            .find(|agent| agent.name == recorded.agent)
        else {
            return Err(Status::failed_precondition(format!(
                "{run_id} was launched from [[agent]] {:?}, and {} has no table of that name                  now, so there is no command to run again for it",
                recorded.agent,
                file.display()
            )));
        };
        let given = hex(&Sha256::digest(req.task.as_bytes()));
        if !req.task.is_empty() && given != recorded.task_sha256 {
            return Err(Status::failed_precondition(format!(
                "the task given is not the one {run_id} was launched with: its SHA-256 is                  {given} and the run's is {}. Give the same task, or none",
                recorded.task_sha256
            )));
        }
        let dir = parent_trace.parent().unwrap_or(Path::new("."));
        let mut at = launching(spec, &file, &base, dir, req.task)?;

        // What answers the program once it is live: what answered the
        // parent, if it is held here. For one only found, the provider it
        // recorded with the key this daemon holds, or the table's script.
        let upstream = match &held {
            Some(entry) => entry.upstream.clone(),
            None => {
                let script = match (spec.provider.as_str(), &spec.script) {
                    ("fake", Some(script)) => base.join(script).to_string_lossy().into_owned(),
                    _ => String::new(),
                };
                Self::live_model(&recording, &script)?
            }
        };
        let device = text(req.device);
        let from = LaunchedFrom {
            agent: spec.name.clone(),
            task_sha256: given,
            by: match &device {
                Some(device) => format!("{LINK}{device}"),
                None => ANSWERED_BY.to_owned(),
            },
            // A signature is a device's, or it is nobody's.
            signature: text(hex(&req.signature)).filter(|_| device.is_some()),
            signature_alg: text(req.signature_alg).filter(|_| device.is_some()),
            device,
        };
        let prepared =
            tether_core::rerun::Prepared::fork(recording, req.step, text(req.policy), note)
                .and_then(|prepared| prepared.launched(from))
                .map_err(resume_error)?;
        // Servers named by a policy given with this call, or by the file
        // the creator of a run held here gave, are theirs to start. Those
        // of a trace the daemon only found are not started: a call to one
        // fails and says why.
        let start_servers = prepared.policy_changed() || held.is_some();

        let child = self.new_run_id();
        let trace = tether_core::fork::child_trace(parent_trace, &RunId(child.clone()));
        let (made, entry) = self
            .hold_rerun(prepared, upstream, &trace, child, start_servers)
            .await?;
        // The run now holds the activity this call began.
        starting.1 = false;
        at.trace.clone_from(&trace);

        // The policy is asked before the program is started, as on Launch.
        let mut guard = entry.run.lock().await;
        let run = guard
            .as_mut()
            .ok_or_else(|| Status::internal("the run was taken as it was made"))?;
        let launched = match run.launch().await {
            Ok(launched) => launched,
            Err(e) => return Err(self.failed(&entry, run, e)),
        };
        let started = if launched.allowed {
            self.start_program(spec, &at, &made, &entry)
        } else {
            Ok(())
        };
        if !launched.allowed || started.is_err() {
            let outcome = match &started {
                Err(e) => serde_json::json!({ "error": format!("starting {}: {e}", spec.command) }),
                Ok(()) => serde_json::json!({ "launched": false }),
            };
            if let Some(run) = guard.take() {
                let finished = run.finish(outcome).await;
                self.ended(&entry);
                finished.map_err(run_error)?;
            }
        }
        drop(guard);
        if let Err(e) = started {
            return Err(Status::failed_precondition(format!(
                "[[agent]] {}: its `command`, {:?}, could not be started in {}: {e}. The run {} records that",
                spec.name,
                spec.command,
                at.cwd.display(),
                made.run_id
            )));
        }
        if !launched.allowed {
            return Err(Status::failed_precondition(format!(
                "the launch of {} was refused by the policy the fork starts under: {}.                  Nothing was started; the run {} records that",
                spec.name, launched.reason, made.run_id
            )));
        }
        let mut summary = summary::of_trace(&trace)
            .ok_or_else(|| Status::internal(format!("reading {}", trace.display())))?;
        summary.live = true;
        Ok(summary)
    }

    /// Start the program of a launched run, and see the run to its end.
    ///
    /// The command line is the table's and nothing else: `command`, then
    /// each of `args` as one argument, with no shell between. The task goes
    /// in the environment. The program is given the run the way
    /// `tether run --endpoint` gives it, with the run's token where its
    /// provider's SDK looks for the key, and none of the keys this daemon
    /// holds.
    fn start_program(
        &self,
        spec: &AgentSpec,
        at: &Launching,
        made: &proto::Run,
        entry: &Arc<Entry>,
    ) -> std::io::Result<()> {
        let log = std::fs::File::create(at.trace.with_extension("log"))?;
        let mut program = tokio::process::Command::new(&spec.command);
        program
            .args(&spec.args)
            .current_dir(&at.cwd)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .env("TETHER_TASK", &at.task)
            .env("TETHER_SOCKET", &self.inner.socket)
            .env("TETHER_DIR", &at.dir)
            .env("TETHER_POLICY", &at.policy)
            .env("TETHER_ENDPOINT", &made.endpoint)
            .env("TETHER_RUN", &made.run_id)
            .env("TETHER_RUN_TOKEN", &made.token)
            .env("TETHER_TRACE", &made.trace_path)
            // An SDK that finds this takes the run with `Attach` and makes
            // none of its own.
            .env("TETHER_ATTACH", &made.run_id);
        // A program started from a phone is given no provider key at all.
        for key in PROVIDER_KEYS {
            program.env_remove(key);
        }
        if matches!(spec.provider.as_str(), "anthropic" | "fake") {
            program
                .env("ANTHROPIC_BASE_URL", &made.endpoint)
                .env("ANTHROPIC_API_KEY", &made.token);
        }
        if matches!(spec.provider.as_str(), "openai_compat" | "fake") {
            program
                .env("OPENAI_BASE_URL", format!("{}/v1", made.endpoint))
                .env("OPENAI_API_KEY", &made.token);
        }
        let mut child = program.spawn()?;

        let (daemon, entry) = (self.clone(), entry.clone());
        tokio::spawn(async move {
            let exited = loop {
                tokio::select! {
                    status = child.wait() => break status.ok(),
                    () = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
                if !entry.in_progress.load(Ordering::SeqCst) {
                    // The run is over and the program is not. One that
                    // finished its own run is left to wind down. One whose
                    // run halted under it can do nothing more that is
                    // recorded or allowed, so it is not left running.
                    if entry.run.lock().await.is_some() {
                        let grace = tokio::time::timeout(LINGER, child.wait()).await;
                        if grace.is_err() {
                            let _ = child.kill().await;
                        }
                    } else {
                        let _ = child.wait().await;
                    }
                    break None;
                }
            };
            // The program is done, however it went, and so is the run. One
            // that halted on the way, or that the program finished itself
            // through the SDK, is left as it is.
            let mut held = entry.run.lock().await;
            if held.as_ref().map(Run::state) != Some(RunState::Running) {
                return;
            }
            let Some(run) = held.take() else { return };
            let code = exited.and_then(|status| status.code());
            if let Err(e) = run.finish(serde_json::json!({ "exit_code": code })).await {
                tracing::warn!("finishing the launched run {}: {e}", entry.run_id);
            }
            daemon.ended(&entry);
        });
        Ok(())
    }

    /// Make a run and hold it: what `CreateRun` does, and the first half of
    /// a `Launch`, which says what the run was launched from.
    async fn make_run(
        &self,
        req: proto::CreateRunRequest,
        launched_from: Option<LaunchedFrom>,
    ) -> Result<(proto::Run, Arc<Entry>), Status> {
        // Starting a run is activity from its first moment. Connecting an
        // MCP server can take longer than the idle time, and the daemon must
        // not decide it is idle and leave while a run is being made.
        self.inner.activity.begin();
        let mut starting = Starting(&self.inner.activity, true);
        match req.sandbox.as_str() {
            "" | "process" => {}
            other => {
                return Err(Status::unimplemented(format!(
                    "this build has no {other:?} sandbox, only process"
                )));
            }
        }
        let policy = if req.policy_path.is_empty() {
            RulePolicy::default()
        } else {
            let text =
                std::fs::read_to_string(&req.policy_path).map_err(|e| invalid("policy_path", e))?;
            RulePolicy::from_toml(&text).map_err(|e| invalid("policy", e))?
        };
        let model = Self::model(&req)?;

        let dir = PathBuf::from(if req.dir.is_empty() {
            ".tether"
        } else {
            &req.dir
        });
        // Traces go here. Made for this user alone if it is not there yet.
        crate::create_private_dir(&dir).map_err(|e| invalid("dir", e))?;
        let clock = Arc::new(SystemClock);
        let run_id = format!(
            "run_{}_{}",
            clock.now_ms(),
            self.inner.next_run.fetch_add(1, Ordering::SeqCst)
        );
        let trace = dir.join(format!("{run_id}.jsonl"));
        let workspace = if req.workspace.is_empty() {
            dir.join(format!("{run_id}.workspace"))
        } else {
            PathBuf::from(&req.workspace)
        };

        let sandbox: Arc<dyn Sandbox> = Arc::new(ProcessSandbox::new());
        let spec = SandboxSpec {
            time_limit_secs: Some(600),
            ..SandboxSpec::new(workspace)
        };
        let handle = sandbox
            .start(&spec)
            .await
            .map_err(|e| Status::failed_precondition(format!("starting the sandbox: {e}")))?;
        let asks = Arc::new(Asks::default());
        let kill = KillSwitch::new();
        let builtin: Arc<dyn McpClient> =
            Arc::new(SandboxServer::new(sandbox.clone(), handle.clone()));
        let servers = tools::server_configs(&policy.config().mcp_servers);
        let idle_timeout = policy.config().budget.idle_timeout();
        let registry = tools::connect(Some((SERVER.to_owned(), builtin)), &servers)
            .await
            .map_err(|e| Status::failed_precondition(format!("connecting MCP servers: {e}")))?;
        let deps = RunDeps {
            model: model.clone(),
            tools: Arc::new(registry),
            policy: Arc::new(policy),
            sandbox: Some(SandboxRef { sandbox, handle }),
            answerer: asks.clone(),
            kill: kill.clone(),
            clock,
            replay: None,
        };
        let config = RunConfig {
            agent: if req.agent.is_empty() {
                "main".into()
            } else {
                req.agent
            },
            model_only: req.model_only,
            steerable: req.steerable,
            launched_from,
            ..RunConfig::new(RunId(run_id.clone()), &trace)
        };
        let run = Run::start(config, deps).await.map_err(run_error)?;

        let tools = run
            .tools()
            .iter()
            .map(|tool| proto::ToolSpec {
                name: tool.name.clone(),
                server: tool.server.clone(),
                description: tool.description.clone(),
                input_schema_json: tool.input_schema.to_string(),
            })
            .collect();
        let (token, answer_token) = (new_token()?, new_token()?);
        let entry = Arc::new(Entry {
            run_id: run_id.clone(),
            token: token.clone(),
            answer_token: answer_token.clone(),
            amends: run.amends(),
            steers: run.steers(),
            steerable: req.steerable,
            run: tokio::sync::Mutex::new(Some(run)),
            upstream: model,
            model_only: req.model_only,
            trace: trace.clone(),
            kill,
            asks,
            in_progress: AtomicBool::new(true),
            last_call: Mutex::new(Instant::now()),
            idle_timeout,
            replay: None,
        });
        // The run now holds the activity this call began.
        starting.1 = false;
        lock(&self.inner.runs).insert(run_id.clone(), entry.clone());
        lock(&self.inner.tokens).insert(token.clone(), entry.clone());
        let made = proto::Run {
            run_id,
            trace_path: trace.to_string_lossy().into_owned(),
            tools,
            endpoint: self.inner.endpoint.clone().unwrap_or_default(),
            token,
            answer_token,
        };
        Ok((made, entry))
    }
}

#[tonic::async_trait]
impl Tether for Daemon {
    async fn create_run(
        &self,
        request: Request<proto::CreateRunRequest>,
    ) -> Result<Response<proto::Run>, Status> {
        let (made, _) = self.make_run(request.into_inner(), None).await?;
        Ok(Response::new(made))
    }

    async fn complete(
        &self,
        request: Request<proto::ModelRequest>,
    ) -> Result<Response<proto::ModelResponse>, Status> {
        let entry = self.authorized(&request, &request.get_ref().run_id)?;
        let req = request.into_inner();
        // A call from the agent: the run is not abandoned.
        let _call = entry.touch();
        let messages: Vec<Message> = json("messages_json", &req.messages_json)?;
        let params = json_or(
            "params_json",
            &req.params_json,
            Value::Object(Default::default()),
        )?;

        let mut guard = entry.run.lock().await;
        let run = guard
            .as_mut()
            .ok_or_else(|| Status::failed_precondition("the run has finished"))?;
        let tools = req
            .tools
            .iter()
            .map(|name| {
                let spec = run.tools().iter().find(|tool| tool.name == *name);
                spec.map(|tool| ToolDef {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                })
                .ok_or_else(|| Status::invalid_argument(format!("no such tool: {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let request = CompletionRequest {
            model: req.model,
            messages,
            tools,
            params,
        };
        let reply = match run.complete(request).await {
            Ok(reply) => reply,
            Err(e) => return Err(self.failed(&entry, run, e)),
        };

        let tool_calls = reply
            .message
            .content
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse {
                    id,
                    name,
                    arguments,
                } => Some(proto::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments_json: arguments.to_string(),
                }),
                _ => None,
            })
            .collect();
        Ok(Response::new(proto::ModelResponse {
            message_json: serde_json::to_string(&reply.message)
                .map_err(|e| Status::internal(e.to_string()))?,
            tool_calls,
            input_tokens: reply.usage.input_tokens,
            output_tokens: reply.usage.output_tokens,
            stop_reason: reply.stop_reason.unwrap_or_default(),
            cache_read_tokens: reply.usage.cache_read_tokens,
            cache_write_tokens: reply.usage.cache_write_tokens,
        }))
    }

    async fn call_tool(
        &self,
        request: Request<proto::ToolCallRequest>,
    ) -> Result<Response<proto::ToolResult>, Status> {
        let entry = self.authorized(&request, &request.get_ref().run_id)?;
        let req = request.into_inner();
        // A call from the agent: the run is not abandoned.
        let _call = entry.touch();
        let call = req
            .call
            .ok_or_else(|| Status::invalid_argument("call is missing"))?;
        let arguments = json_or(
            "arguments_json",
            &call.arguments_json,
            Value::Object(Default::default()),
        )?;

        let mut guard = entry.run.lock().await;
        let run = guard
            .as_mut()
            .ok_or_else(|| Status::failed_precondition("the run has finished"))?;
        let result = match run.call_tool(&call.id, &call.name, arguments).await {
            Ok(result) => result,
            Err(e) => return Err(self.failed(&entry, run, e)),
        };
        // The agent always gets the content itself, never a blob reference.
        let content = match &result.content {
            Payload::Inline(value) => value.to_string(),
            blob @ Payload::Blob { .. } => {
                serde_json::to_string(blob).map_err(|e| Status::internal(e.to_string()))?
            }
        };
        Ok(Response::new(proto::ToolResult {
            id: result.id,
            content_json: content,
            is_error: result.is_error,
            duration_ms: result.duration_ms,
        }))
    }

    async fn finish(
        &self,
        request: Request<proto::FinishRequest>,
    ) -> Result<Response<proto::Empty>, Status> {
        let entry = self.authorized(&request, &request.get_ref().run_id)?;
        let req = request.into_inner();
        // A call from the agent: the run is not abandoned.
        let _call = entry.touch();
        let outcome = json_or("outcome_json", &req.outcome_json, Value::Null)?;

        let mut guard = entry.run.lock().await;
        let run = guard
            .take()
            .ok_or_else(|| Status::failed_precondition("the run has finished"))?;
        let finished = run.finish(outcome).await;
        self.ended(&entry);
        finished.map_err(run_error)?;
        Ok(Response::new(proto::Empty {}))
    }

    type EventsStream = ReceiverStream<Result<proto::Event, Status>>;

    async fn events(
        &self,
        request: Request<proto::EventsRequest>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        // A trace holds what the agent saw and said: not for any caller.
        let entry = self.authorized_or_operator(&request, &request.get_ref().run_id)?;
        // `seq` is dense from 0, so the event with seq N is on line N.
        let from_seq =
            usize::try_from(request.get_ref().from_seq).map_err(|e| invalid("from_seq", e))?;
        let (tx, rx) = mpsc::channel(64);
        let daemon = self.clone();
        daemon.inner.activity.begin();
        tokio::spawn(async move {
            let mut sent = from_seq;
            loop {
                // Read before checking, so the events written as the run
                // ended are not missed.
                let over = !entry.in_progress.load(Ordering::SeqCst);
                let lines = read_lines(&entry.trace, sent);
                for line in &lines {
                    let event: Value = serde_json::from_str(line).unwrap_or(Value::Null);
                    let event = proto::Event {
                        seq: event["seq"].as_u64().unwrap_or(sent as u64),
                        r#type: event["type"].as_str().unwrap_or_default().to_owned(),
                        json: line.clone(),
                    };
                    sent += 1;
                    if tx.send(Ok(event)).await.is_err() {
                        // The client stopped listening.
                        daemon.inner.activity.end();
                        return;
                    }
                }
                if over && lines.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            daemon.inner.activity.end();
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn answer(
        &self,
        request: Request<proto::AskAnswer>,
    ) -> Result<Response<proto::Empty>, Status> {
        // Answering takes the answer token or the operator credential and
        // nothing else. The run's own token is what its agent holds, and an
        // agent is not the one to approve its own call.
        let entry = self.entry(&request.get_ref().run_id)?;
        let operator = self.operator(&request);
        if !operator && !carries(&request, crate::ANSWER_TOKEN, &entry.answer_token) {
            return Err(Status::unauthenticated(format!(
                "an answer needs the answer token of {} as `{}` metadata, or the operator \
                 credential as `{}`; CreateRun gave the first to the run's creator, and the \
                 run's own token does not stand in for it",
                entry.run_id,
                crate::ANSWER_TOKEN,
                crate::OPERATOR_TOKEN
            )));
        }
        let req = request.into_inner();
        let subject_seq = req.subject_seq;
        let given = given(operator, req)?;
        let waiting = lock(&entry.asks.pending).remove(&subject_seq);
        let Some(waiting) = waiting else {
            return Err(Status::not_found(format!(
                "no ask is waiting about seq {subject_seq}"
            )));
        };
        // The ask may have timed out in the instant before; nothing to do then.
        let _ = waiting.send(given);
        Ok(Response::new(proto::Empty {}))
    }

    async fn halt(
        &self,
        request: Request<proto::RunRef>,
    ) -> Result<Response<proto::Empty>, Status> {
        let entry = self.authorized_or_operator(&request, &request.get_ref().run_id)?;
        const REASON: &str = "halt requested";
        // A call in flight sees the switch at its next event boundary.
        entry.kill.trip(REASON);
        // With no call in flight there is no boundary coming: halt now.
        if let Ok(mut guard) = entry.run.try_lock() {
            // A run left waiting on an ask counts: its caller went away
            // mid-question, and without this it would wait for ever.
            if let Some(run) = guard
                .as_mut()
                .filter(|run| matches!(run.state(), RunState::Running | RunState::Suspended))
            {
                let halted = run
                    .halt_as_recorded(&format!("kill switch: {REASON}"), false)
                    .await;
                // Over either way, also when the halt could not be written.
                self.ended(&entry);
                halted.map_err(run_error)?;
            }
        }
        Ok(Response::new(proto::Empty {}))
    }

    async fn amend_budget(
        &self,
        request: Request<proto::AmendBudgetRequest>,
    ) -> Result<Response<proto::AmendBudgetResult>, Status> {
        // A run's own tokens are what its agent and its creator hold, and a
        // run does not set its own budget.
        self.operator_only(&request, "AmendBudget", "change its budget")?;
        let req = request.into_inner();
        let entry = self.entry(&req.run_id)?;
        let not_going = || {
            Status::failed_precondition(format!(
                "{} is not running, and a budget is amended while a run is going. A halted \
                 run is given other limits with `tether resume --policy`",
                req.run_id
            ))
        };
        if !entry.in_progress.load(Ordering::SeqCst) {
            return Err(not_going());
        }
        Self::off_recording(&entry, "budget amend")?;
        let text = |text: String| Some(text).filter(|text| !text.is_empty());
        let device = text(req.device);
        let by = match &device {
            Some(device) => format!("{LINK}{device}"),
            None => ANSWERED_BY.to_owned(),
        };
        let signature: String = req.signature.iter().map(|b| format!("{b:02x}")).collect();
        let detail = AnswerDetail {
            // A signature is a device's, or it is nobody's.
            signature: text(signature).filter(|_| device.is_some()),
            signature_alg: text(req.signature_alg).filter(|_| device.is_some()),
            device,
            note: text(req.note),
        };
        let amend = tether_core::Amend::new(&req.field, req.to, by, detail)
            .map_err(Status::invalid_argument)?;

        // A call in flight applies it at its next event boundary. With none
        // in flight there is no boundary coming, so it is applied here, as
        // soon as the run is free.
        let mut told = entry.amends.post(amend);
        let amended = tokio::select! {
            biased;
            amended = &mut told => amended,
            mut held = entry.run.lock() => {
                if let Some(run) = held.as_mut() {
                    if let Err(e) = run.apply_posted().await {
                        self.settle(&entry, run, &e);
                        return Err(run_error(e));
                    }
                }
                drop(held);
                told.await
            }
        };
        // The run ended before its next boundary: nothing was written.
        let amended = amended.map_err(|_| not_going())?;
        let outcome = if amended.allowed {
            proto::amend_budget_result::Outcome::Allowed
        } else {
            proto::amend_budget_result::Outcome::Denied
        };
        Ok(Response::new(proto::AmendBudgetResult {
            outcome: outcome as i32,
            seq: amended.seq,
            rule: amended.rule.unwrap_or_default(),
            reason: amended.reason,
        }))
    }

    async fn steer(
        &self,
        request: Request<proto::SteerRequest>,
    ) -> Result<Response<proto::SteerResult>, Status> {
        // A run's agent reads its notes and does not write them.
        self.operator_only(&request, "Steer", "post it a note")?;
        let req = request.into_inner();
        let entry = self.entry(&req.run_id)?;
        let text = |text: String| Some(text).filter(|text| !text.is_empty());
        let device = text(req.device);
        let by = match &device {
            Some(device) => format!("{LINK}{device}"),
            None => ANSWERED_BY.to_owned(),
        };
        let signature: String = req.signature.iter().map(|b| format!("{b:02x}")).collect();
        let detail = AnswerDetail {
            // A signature is a device's, or it is nobody's.
            signature: text(signature).filter(|_| device.is_some()),
            signature_alg: text(req.signature_alg).filter(|_| device.is_some()),
            device,
            note: None,
        };
        let note =
            tether_core::Note::new(req.text, by, detail).map_err(Status::invalid_argument)?;
        // All of this is before policy: a note that cannot be delivered is
        // refused here and leaves nothing in the trace.
        let not_going = || {
            Status::failed_precondition(format!(
                "{} is not running, and a note is for a run that is going",
                req.run_id
            ))
        };
        if !entry.in_progress.load(Ordering::SeqCst) {
            return Err(not_going());
        }
        Self::off_recording(&entry, "note")?;
        if !entry.steerable {
            return Err(Status::failed_precondition(format!(
                "{} cannot be steered: no agent of it reads notes. A run is steerable when its \
                 agent creates it so and asks for its notes through the SDK; a program that \
                 only uses the model endpoint does not, and neither does a run the daemon is \
                 carrying on after a resume",
                req.run_id
            )));
        }

        // A call in flight records it at its next event boundary. With none
        // in flight there is no boundary coming, so it is recorded here, as
        // soon as the run is free.
        let mut told = entry.steers.post(note);
        let posted = tokio::select! {
            biased;
            posted = &mut told => posted,
            mut held = entry.run.lock() => {
                if let Some(run) = held.as_mut() {
                    if let Err(e) = run.apply_posted().await {
                        self.settle(&entry, run, &e);
                        return Err(run_error(e));
                    }
                }
                drop(held);
                told.await
            }
        };
        // The run ended before its next boundary: nothing was written.
        let posted = posted.map_err(|_| not_going())?;
        let outcome = if posted.allowed {
            proto::steer_result::Outcome::Posted
        } else {
            proto::steer_result::Outcome::Denied
        };
        Ok(Response::new(proto::SteerResult {
            outcome: outcome as i32,
            id: posted.id,
            seq: posted.seq,
            rule: posted.rule.unwrap_or_default(),
            reason: posted.reason,
        }))
    }

    async fn launch(
        &self,
        request: Request<proto::LaunchRequest>,
    ) -> Result<Response<proto::LaunchResult>, Status> {
        // A launch starts a program on this machine with what this daemon
        // holds: for the operator, and for nobody a run has told its token.
        self.operator_only(&request, "Launch", "launch an agent")?;
        let req = request.into_inner();
        check_task(&req.task)?;
        let (file, base, config) = tables(&req.config_path)?;
        let Some(spec) = config.agents.iter().find(|agent| agent.name == req.name) else {
            let names: Vec<&str> = config.agents.iter().map(|a| a.name.as_str()).collect();
            return Err(Status::failed_precondition(if names.is_empty() {
                format!(
                    "{} has no [[agent]] table, so there is nothing to launch. Add one with a `name` and a `command`",
                    file.display()
                )
            } else {
                format!(
                    "{} has no [[agent]] named {:?}. It has: {}",
                    file.display(),
                    req.name,
                    names.join(", ")
                )
            }));
        };
        let beside = |path: &Option<String>| path.as_ref().map(|path| base.join(path));
        let text_of = |path: &Path| path.to_string_lossy().into_owned();
        let dir = if req.dir.is_empty() {
            self.inner.dir.clone()
        } else {
            PathBuf::from(&req.dir)
        };
        let mut at = launching(spec, &file, &base, &dir, req.task)?;
        let by = if req.device.is_empty() {
            "operator".to_owned()
        } else {
            format!("link:{}", req.device)
        };
        let some = |text: String| Some(text).filter(|text| !text.is_empty());
        let device = some(req.device);
        let from = LaunchedFrom {
            agent: spec.name.clone(),
            task_sha256: hex(&Sha256::digest(at.task.as_bytes())),
            by,
            // A signature is a device's, or it is nobody's.
            signature: some(hex(&req.signature)).filter(|_| device.is_some()),
            signature_alg: some(req.signature_alg).filter(|_| device.is_some()),
            device,
        };
        let create = proto::CreateRunRequest {
            policy_path: text_of(&at.policy),
            provider: spec.provider.clone(),
            script_path: beside(&spec.script)
                .as_deref()
                .map(text_of)
                .unwrap_or_default(),
            dir: text_of(&at.dir),
            model_only: !spec.reports_tools,
            steerable: spec.steerable,
            ..Default::default()
        };
        let (made, entry) = self.make_run(create, Some(from)).await?;
        at.trace = PathBuf::from(&made.trace_path);

        // The policy is asked before anything is started. A no is the
        // run's whole story: made, refused, finished.
        let mut guard = entry.run.lock().await;
        let run = guard
            .as_mut()
            .ok_or_else(|| Status::internal("the run was taken as it was made"))?;
        let launched = match run.launch().await {
            Ok(launched) => launched,
            Err(e) => return Err(self.failed(&entry, run, e)),
        };
        let started = if launched.allowed {
            self.start_program(spec, &at, &made, &entry)
        } else {
            Ok(())
        };
        if !launched.allowed || started.is_err() {
            let outcome = match &started {
                Err(e) => serde_json::json!({ "error": format!("starting {}: {e}", spec.command) }),
                Ok(()) => serde_json::json!({ "launched": false }),
            };
            if let Some(run) = guard.take() {
                let finished = run.finish(outcome).await;
                self.ended(&entry);
                finished.map_err(run_error)?;
            }
        }
        drop(guard);
        if let Err(e) = started {
            return Err(Status::failed_precondition(format!(
                "[[agent]] {}: its `command`, {:?}, could not be started in {}: {e}. The run {} records that",
                spec.name,
                spec.command,
                at.cwd.display(),
                made.run_id
            )));
        }
        let mut summary = summary::of_trace(&at.trace)
            .ok_or_else(|| Status::internal(format!("reading {}", at.trace.display())))?;
        summary.live = launched.allowed;
        Ok(Response::new(proto::LaunchResult {
            run: Some(summary),
            launched: launched.allowed,
            seq: launched.seq,
            rule: launched.rule.unwrap_or_default(),
            reason: launched.reason,
        }))
    }

    async fn attach(
        &self,
        request: Request<proto::RunRef>,
    ) -> Result<Response<proto::Run>, Status> {
        let entry = self.authorized(&request, &request.get_ref().run_id)?;
        let _call = entry.touch();
        let guard = entry.run.lock().await;
        let run = guard
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("the run has finished"))?;
        let tools = run
            .tools()
            .iter()
            .map(|tool| proto::ToolSpec {
                name: tool.name.clone(),
                server: tool.server.clone(),
                description: tool.description.clone(),
                input_schema_json: tool.input_schema.to_string(),
            })
            .collect();
        Ok(Response::new(proto::Run {
            run_id: entry.run_id.clone(),
            trace_path: entry.trace.to_string_lossy().into_owned(),
            tools,
            endpoint: self.inner.endpoint.clone().unwrap_or_default(),
            token: entry.token.clone(),
            // The program is not the one to answer its own asks.
            answer_token: String::new(),
        }))
    }

    async fn rerun(
        &self,
        request: Request<proto::RerunRequest>,
    ) -> Result<Response<proto::Run>, Status> {
        // It reads a trace the caller names and, once live, spends with
        // the key this daemon holds: for the operator, as a fork is.
        self.operator_only(&request, "Rerun", "rerun a recording")?;
        let req = request.into_inner();
        let text = |text: String| Some(text).filter(|text| !text.is_empty());

        // Until the run is in progress, this call is what keeps the daemon
        // from deciding it is idle.
        self.inner.activity.begin();
        let mut starting = Starting(&self.inner.activity, true);
        let recorded = PathBuf::from(&req.trace_path);
        let recording = tether_core::Recording::load(&recorded).map_err(|e| {
            Status::failed_precondition(format!("reading {}: {e}", recorded.display()))
        })?;
        // Refused here, before anything is made or started.
        if let Some(why) = tether_core::rerun::refusal(&recording) {
            return Err(Status::failed_precondition(format!(
                "this run cannot be rerun: {why}"
            )));
        }
        let upstream = Self::live_model(&recording, &req.script_path)?;
        let prepared = if req.at_step == 0 {
            if !req.note.is_empty() {
                return Err(Status::invalid_argument(
                    "a note is recorded where a run is forked: give at_step with it",
                ));
            }
            tether_core::rerun::Prepared::new(
                recording,
                text(req.policy),
                req.live_after_divergence,
            )
        } else {
            let note = match text(req.note) {
                Some(note) => Some(
                    tether_core::Note::new(note, "operator".to_owned(), Default::default())
                        .map_err(Status::invalid_argument)?,
                ),
                None => None,
            };
            tether_core::rerun::Prepared::fork(recording, req.at_step, text(req.policy), note)
        }
        .map_err(resume_error)?;
        // Servers named by a policy given with this call are the caller's
        // to start. The recording's own take the caller's say-so.
        let start_servers = prepared.policy_changed() || req.trust_recorded_servers;

        let run_id = self.new_run_id();
        let trace = match text(req.out_path) {
            Some(out) => PathBuf::from(out),
            None => {
                let dir = match text(req.dir) {
                    Some(dir) => PathBuf::from(dir),
                    None => self.inner.dir.clone(),
                };
                crate::create_private_dir(&dir).map_err(|e| invalid("dir", e))?;
                dir.join(format!("{run_id}.jsonl"))
            }
        };
        let (made, _) = self
            .hold_rerun(prepared, upstream, &trace, run_id, start_servers)
            .await?;
        // The run now holds the activity this call began.
        starting.1 = false;
        Ok(Response::new(made))
    }

    async fn fork(
        &self,
        request: Request<proto::ForkRequest>,
    ) -> Result<Response<proto::RunSummary>, Status> {
        // A fork is carried on here, with the provider key this daemon
        // holds: for the operator, not for whoever can name a run.
        self.operator_only(&request, "Fork", "fork it")?;
        let req = request.into_inner();
        let run_id = req.run_id;
        let held = lock(&self.inner.runs).get(&run_id).cloned();
        let parent_trace = match &held {
            Some(entry) => entry.trace.clone(),
            None => self.trace_of(&run_id)?,
        };
        let text = |text: String| Some(text).filter(|text| !text.is_empty());
        let note = match text(req.note) {
            Some(note) => {
                let device = text(req.device.clone());
                let by = match &device {
                    Some(device) => format!("{LINK}{device}"),
                    None => ANSWERED_BY.to_owned(),
                };
                let signature: String = req.signature.iter().map(|b| format!("{b:02x}")).collect();
                let detail = AnswerDetail {
                    // A signature is a device's, or it is nobody's.
                    signature: text(signature).filter(|_| device.is_some()),
                    signature_alg: text(req.signature_alg.clone()).filter(|_| device.is_some()),
                    device,
                    note: None,
                };
                Some(tether_core::Note::new(note, by, detail).map_err(Status::invalid_argument)?)
            }
            None => None,
        };
        if req.rerun {
            let req = proto::ForkRequest {
                run_id,
                note: String::new(),
                ..req
            };
            let forked = self.fork_rerun(req, held, &parent_trace, note).await?;
            return Ok(Response::new(forked));
        }
        if !req.task.is_empty() || !req.config_path.is_empty() {
            return Err(Status::invalid_argument(
                "task and config_path are for a fork made by running the agent's program \
                 again: set rerun with them",
            ));
        }
        let policy = text(req.policy);

        // Until the fork is in progress, this call is what keeps the
        // daemon from deciding it is idle.
        self.inner.activity.begin();
        let mut starting = Starting(&self.inner.activity, true);
        // The parent is read and never written, so it may be a run that is
        // still going: a fork of a step that is over does not wait for it.
        let recording = tether_core::Recording::load(&parent_trace).map_err(|e| {
            Status::failed_precondition(format!("reading {}: {e}", parent_trace.display()))
        })?;
        let prepared =
            tether_core::fork::Prepared::new(&recording, req.step, policy).map_err(resume_error)?;
        // Servers named by a policy the operator gave with this call, or by
        // the file the creator of a run held here gave, are theirs to
        // start. A trace the daemon only found is not trusted to start
        // programs, as with `tether fork`.
        if held.is_none() && !prepared.policy_changed() && !prepared.servers().is_empty() {
            return Err(Status::failed_precondition(format!(
                "{run_id} used MCP servers and this daemon did not hold it; fork it with \
                 `tether fork --trust-recorded-servers` if the trace is yours"
            )));
        }
        let upstream = match &held {
            Some(entry) => entry.upstream.clone(),
            None => Self::recorded_model(&recording)?,
        };
        drop(recording);

        let clock = Arc::new(SystemClock);
        let child = RunId(format!(
            "run_{}_{}",
            clock.now_ms(),
            self.inner.next_run.fetch_add(1, Ordering::SeqCst)
        ));
        let trace = tether_core::fork::child_trace(&parent_trace, &child);
        let asks = Arc::new(Asks::default());
        let kill = KillSwitch::new();
        let with = ResumeWith {
            model: upstream.clone(),
            answerer: asks.clone(),
            kill: kill.clone(),
            clock,
        };
        let mut forked = prepared
            .start(&trace, child.clone(), with)
            .await
            .map_err(resume_error)?;
        if let Some(note) = note {
            // Recorded before the fork's first call, allowed or refused.
            tether_core::fork::note(&mut forked.run, note)
                .await
                .map_err(run_error)?;
        }

        let token = new_token()?;
        let entry = Arc::new(Entry {
            run_id: child.0.clone(),
            token: token.clone(),
            answer_token: new_token()?,
            amends: forked.run.amends(),
            steers: forked.run.steers(),
            // The daemon carries this run on, and its loop reads no notes.
            steerable: false,
            run: tokio::sync::Mutex::new(Some(forked.run)),
            upstream,
            model_only: false,
            trace: trace.clone(),
            kill,
            asks,
            in_progress: AtomicBool::new(true),
            last_call: Mutex::new(Instant::now()),
            // The daemon makes this run's calls, and is not abandoning it.
            idle_timeout: None,
            replay: None,
        });
        // The run now holds the activity this call began.
        starting.1 = false;
        lock(&self.inner.runs).insert(child.0, entry.clone());
        lock(&self.inner.tokens).insert(token, entry.clone());
        let mut summary = summary::of_trace(&trace)
            .ok_or_else(|| Status::internal(format!("reading {}", trace.display())))?;
        summary.live = true;
        tokio::spawn(self.clone().carry_on(entry, forked.next));
        Ok(Response::new(summary))
    }

    async fn take_steers(
        &self,
        request: Request<proto::RunRef>,
    ) -> Result<Response<proto::SteerNotes>, Status> {
        let entry = self.authorized(&request, &request.get_ref().run_id)?;
        if !entry.steerable {
            return Err(Status::failed_precondition(format!(
                "{} was not created steerable, so it has no notes to take. Create the run with `steerable` set",
                entry.run_id
            )));
        }
        // A call from the agent: the run is not abandoned.
        let _call = entry.touch();
        let mut guard = entry.run.lock().await;
        let run = guard
            .as_mut()
            .ok_or_else(|| Status::failed_precondition("the run has finished"))?;
        let notes = match run.take_steers().await {
            Ok(notes) => notes,
            Err(e) => return Err(self.failed(&entry, run, e)),
        };
        let notes = notes
            .into_iter()
            .map(|note| proto::SteerNote {
                id: note.id,
                text: note.text,
                by: note.by,
            })
            .collect();
        Ok(Response::new(proto::SteerNotes { notes }))
    }

    async fn list_runs(
        &self,
        _request: Request<proto::ListRunsRequest>,
    ) -> Result<Response<proto::RunList>, Status> {
        // The runs held here, wherever their traces are, and whether each
        // is in progress.
        let held: HashMap<PathBuf, bool> = lock(&self.inner.runs)
            .values()
            .map(|entry| {
                let live = entry.in_progress.load(Ordering::SeqCst);
                (entry.trace.clone(), live)
            })
            .collect();
        let dir = self.inner.dir.clone();
        // Reading traces is file work, kept off the threads that serve.
        let runs = tokio::task::spawn_blocking(move || {
            let mut paths: Vec<PathBuf> = held.keys().cloned().collect();
            let known: std::collections::HashSet<PathBuf> = paths
                .iter()
                .filter_map(|path| path.canonicalize().ok())
                .collect();
            // And the traces of runs this daemon does not hold.
            paths.extend(
                summary::traces_in(&dir)
                    .into_iter()
                    .filter(|path| path.canonicalize().is_ok_and(|path| !known.contains(&path))),
            );
            let mut runs: Vec<proto::RunSummary> = paths
                .iter()
                .filter_map(|path| {
                    let mut run = summary::of_trace(path)?;
                    run.live = held.get(path).copied().unwrap_or(false);
                    Some(run)
                })
                .collect();
            summary::newest_first(&mut runs);
            runs
        })
        .await
        .map_err(|e| Status::internal(format!("listing runs: {e}")))?;
        Ok(Response::new(proto::RunList { runs }))
    }

    async fn resume(
        &self,
        request: Request<proto::ResumeRequest>,
    ) -> Result<Response<proto::RunSummary>, Status> {
        // A resumed run is carried on here, with the provider key this
        // daemon holds: for the operator, not for whoever can name a run.
        if !self.operator(&request) {
            return Err(Status::unauthenticated(format!(
                "Resume needs the operator credential as `{}` metadata, from `{}` beside the \
                 socket",
                crate::OPERATOR_TOKEN,
                crate::OPERATOR_FILE
            )));
        }
        let req = request.into_inner();
        let run_id = req.run_id;
        let held = lock(&self.inner.runs).get(&run_id).cloned();
        let trace = match &held {
            Some(entry) => entry.trace.clone(),
            None => self.trace_of(&run_id)?,
        };
        if let Some(entry) = &held {
            if entry.in_progress.load(Ordering::SeqCst) {
                return Err(Status::failed_precondition(format!(
                    "{run_id} is not halted"
                )));
            }
            // The halted run lets go of the trace, which is about to be
            // opened again and appended to. Waited for: a run that is only
            // dropped still holds its trace for an instant.
            let halted = entry.run.lock().await.take();
            if let Some(halted) = halted {
                halted.release().await;
            }
        }
        let answer = match req.answer {
            Some(answer) if !answer.run_id.is_empty() && answer.run_id != run_id => {
                return Err(Status::invalid_argument(format!(
                    "the answer is for {}, not for {run_id}",
                    answer.run_id
                )));
            }
            Some(answer) => Some((answer.subject_seq, given(true, answer)?)),
            None => None,
        };

        // Until the run is in progress again, this call is what keeps the
        // daemon from deciding it is idle.
        self.inner.activity.begin();
        let mut starting = Starting(&self.inner.activity, true);
        let opened = resume::open(&trace).map_err(resume_error)?;
        let recording = opened.recording;
        let agents_own = recording.events().iter().any(|event| {
            matches!(&event.body, EventType::ToolCall(call) if call.server == tether_core::AGENT_SERVER)
        });
        if recording.model_only() || agents_own {
            return Err(Status::failed_precondition(format!(
                "{run_id} ran its agent's own tools, which Tether does not have, so it cannot \
                 be carried on without that agent"
            )));
        }
        let prepared = Prepared::new(&recording, None).map_err(resume_error)?;
        // A run this daemon held got its servers from the policy file its
        // creator gave. A trace it only found is not trusted to start
        // programs, as with `tether resume`.
        if held.is_none() && !prepared.servers().is_empty() {
            return Err(Status::failed_precondition(format!(
                "{run_id} used MCP servers and this daemon did not hold it; resume it with \
                 `tether resume --trust-recorded-servers` if the trace is yours"
            )));
        }
        let carried = match answer {
            Some((subject, given)) => {
                // The answer names the ask by its seq in the trace. A fork
                // is read with what it keeps of its parent first, and its
                // own events are numbered after those.
                let numbered = subject + recording.carried();
                let asked = |subject_of: fn(&EventType) -> Option<u64>| {
                    recording
                        .events()
                        .iter()
                        .any(|event| subject_of(&event.body) == Some(numbered))
                };
                let open = asked(|body| match body {
                    EventType::PolicyAsk { subject, .. } => Some(*subject),
                    _ => None,
                }) && !asked(|body| match body {
                    EventType::PolicyAnswer { subject, .. } => Some(*subject),
                    _ => None,
                });
                let about = about(&trace, subject).filter(|_| open).ok_or_else(|| {
                    Status::failed_precondition(format!(
                        "{run_id} has no unanswered ask about seq {subject}"
                    ))
                })?;
                Some(Carried {
                    trace: trace.clone(),
                    about,
                    given,
                })
            }
            None => None,
        };
        let upstream = match &held {
            Some(entry) => entry.upstream.clone(),
            None => Self::recorded_model(&recording)?,
        };
        let model_only = recording.model_only();
        drop(recording);

        let asks = Arc::new(Asks {
            pending: Mutex::default(),
            expected: Mutex::default(),
            carried: Mutex::new(carried),
        });
        let kill = KillSwitch::new();
        let with = ResumeWith {
            model: upstream.clone(),
            answerer: asks.clone(),
            kill: kill.clone(),
            clock: Arc::new(SystemClock),
        };
        let resumed = prepared.start(&trace, with).await.map_err(resume_error)?;

        // The run keeps its tokens if it had any here.
        let (token, answer_token) = match &held {
            Some(entry) => (entry.token.clone(), entry.answer_token.clone()),
            None => (new_token()?, new_token()?),
        };
        let entry = Arc::new(Entry {
            run_id: run_id.clone(),
            token: token.clone(),
            answer_token,
            amends: resumed.run.amends(),
            steers: resumed.run.steers(),
            // The daemon carries this run on, and its loop reads no notes.
            steerable: false,
            run: tokio::sync::Mutex::new(Some(resumed.run)),
            upstream,
            model_only,
            trace: trace.clone(),
            kill,
            asks,
            in_progress: AtomicBool::new(true),
            last_call: Mutex::new(Instant::now()),
            // The daemon makes this run's calls now, and is not abandoning it.
            idle_timeout: None,
            replay: None,
        });
        // The run now holds the activity this call began.
        starting.1 = false;
        lock(&self.inner.runs).insert(run_id.clone(), entry.clone());
        lock(&self.inner.tokens).insert(token, entry.clone());
        // The marker is written: the summary says running, reason resumed,
        // unless the run has already gone further.
        let mut summary = summary::of_trace(&trace)
            .ok_or_else(|| Status::internal(format!("reading {}", trace.display())))?;
        summary.live = true;
        tokio::spawn(self.clone().carry_on(entry, resumed.next));
        Ok(Response::new(summary))
    }
}

/// The complete lines of the trace at `path` after the first `skip`.
fn read_lines(path: &Path, skip: usize) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    // A last line with no newline yet is an event still being written.
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    whole.lines().skip(skip).map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(subject: u64) -> AskRequest {
        AskRequest {
            subject,
            prompt: String::new(),
            rule: None,
            timeout_secs: 5,
            about: None,
        }
    }

    fn yes() -> Given {
        (true, "operator".to_owned(), AnswerDetail::default())
    }

    #[tokio::test]
    async fn an_answer_that_comes_before_the_wait_starts_is_the_answer() {
        // The order a quick operator makes: the ask is expected, it is
        // recorded and seen, the answer arrives, and only then does the
        // run start to wait.
        let asks = Asks::default();
        asks.expect(&ask(7));
        let waiting = lock(&asks.pending)
            .remove(&7)
            .expect("a waiter from the moment the ask is expected");
        waiting.send(yes()).expect("the run has not gone away");

        let outcome = asks.answer(&ask(7)).await;
        let (allow, answered_by, detail) = yes();
        assert_eq!(
            outcome,
            AskOutcome::Answered {
                allow,
                answered_by,
                detail
            }
        );
        assert!(lock(&asks.pending).is_empty());
        assert!(lock(&asks.expected).is_empty());
    }

    #[tokio::test]
    async fn an_ask_nobody_expected_still_waits_for_its_answer() {
        let asks = Arc::new(Asks::default());
        let waiter = asks.clone();
        let waited = tokio::spawn(async move { waiter.answer(&ask(3)).await });
        let waiting = loop {
            if let Some(waiting) = lock(&asks.pending).remove(&3) {
                break waiting;
            }
            tokio::task::yield_now().await;
        };
        waiting.send(yes()).expect("send");
        assert!(matches!(
            waited.await.expect("join"),
            AskOutcome::Answered { allow: true, .. }
        ));
    }
}
