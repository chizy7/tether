//! `tether ui <run> [<run-b>]`: a trace in the browser.
//!
//! One HTML file, built into the binary, served on localhost with a few JSON
//! endpoints beside it. Everything the page shows comes from `tether-trace`:
//! the same events `inspect` prints, the same blobs, and with two runs the
//! same diff `tether diff` prints. The traces are read once, when the
//! command starts. Beside the events there is each run's list of policy
//! decisions, every one with the call it is about and the rule that made
//! it, and the recorded policy with where each rule is written in it, so a
//! decision can be followed to the text that decided it.
//!
//! A trace holds whatever the agent saw and said, so the server keeps it on
//! this machine: it listens on the loopback address only, answers only
//! requests addressed to that address by name, and sends no header that
//! would let another site's page read a response.

use std::collections::{BTreeMap, HashMap};
use std::path::Path as FsPath;
use std::sync::Arc;

use anyhow::Context;
use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};
use tether_policy::rules::qualified_name;
use tether_policy::RulePolicy;
use tether_trace::blob::hash_bytes;
use tether_trace::{diff, BlobStore, TraceReader};
use tether_types::{Decision, Event, EventType, RunState};

use crate::{describe, pack};

/// The page. Its one script and one style block carry a nonce, set afresh
/// for each start of the server.
const PAGE: &str = include_str!("../../../ui/index.html");

pub struct Options {
    pub runs: Vec<String>,
    pub port: u16,
    pub open: bool,
    /// The `seq` of an event of the first run to open the page on.
    pub at: Option<u64>,
}

/// One trace, read into memory.
struct Loaded {
    /// The path as it was given, for the page to show.
    given: String,
    events: Vec<Event>,
    /// Why the trace does not verify, if it does not. What could be read
    /// of it is still shown.
    damaged: Option<String>,
    blobs: BlobStore,
    /// Keeps a packed trace's scratch copy alive while the server runs.
    _opened: pack::Opened,
}

struct App {
    /// The runs, as `a` and, when there are two, `b`.
    runs: BTreeMap<&'static str, Loaded>,
    /// What a request's `Host` header may be.
    hosts: [String; 2],
    page: String,
    policy: HeaderValue,
    /// The event of run `a` the page opens on, if one was asked for.
    at: Option<u64>,
}

fn load(given: &str) -> anyhow::Result<Loaded> {
    let opened = pack::open(given)?;
    let path = opened.path().to_owned();
    let mut events = Vec::new();
    let mut damaged = None;
    for event in TraceReader::open(&path).with_context(|| format!("opening {given}"))? {
        match event {
            Ok(event) => events.push(event),
            Err(e) => {
                damaged = Some(e.to_string());
                break;
            }
        }
    }
    if damaged.is_some() {
        // Show what the file holds, checked or not. Lines that are not
        // events at all are left out.
        events = TraceReader::open_unverified(&path)?
            .filter_map(Result::ok)
            .collect();
    }
    Ok(Loaded {
        given: given.to_owned(),
        events,
        damaged,
        blobs: BlobStore::for_trace(FsPath::new(&path)),
        _opened: opened,
    })
}

/// What makes an event stand out: a refusal, a question, a failure, a halt.
fn mark(event: &Event) -> Option<&'static str> {
    match &event.body {
        EventType::PolicyDecision {
            decision: Decision::Deny { .. },
            ..
        }
        | EventType::PolicyAnswer { allow: false, .. } => Some("deny"),
        EventType::PolicyDecision {
            decision: Decision::Ask { .. },
            ..
        }
        | EventType::PolicyAsk { .. } => Some("ask"),
        EventType::RunStateChanged {
            state: RunState::Halted,
            ..
        } => Some("halt"),
        EventType::ToolResult(result) if result.is_error => Some("error"),
        _ => None,
    }
}

/// The strongest mark among several, for a step's dot.
fn strongest(marks: impl Iterator<Item = &'static str>) -> Option<&'static str> {
    let rank = |mark: &str| match mark {
        "halt" => 4,
        "deny" => 3,
        "ask" => 2,
        _ => 1,
    };
    marks.max_by_key(|mark| rank(mark))
}

/// The policy file a run recorded in `run.created`, if it recorded one.
fn recorded_policy(run: &Loaded) -> Option<&str> {
    match &run.events.first()?.body {
        EventType::RunCreated(data) => data["policy"].as_str(),
        _ => None,
    }
}

/// Where each rule of a policy file is written: its name and the first and
/// last of its lines, counted from 1.
///
/// The names come from loading the file, which is what numbers a rule with
/// no name. The lines come from the text: each `[[rule]]` header opens the
/// next rule, which runs to the line before the next table. A file that
/// does not load, or that writes its rules some other way, gives no places;
/// the text is still shown.
fn rule_places(text: &str) -> Vec<(String, usize, usize)> {
    let Ok(policy) = RulePolicy::from_toml(text) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let code = |line: &str| line.split('#').next().unwrap_or_default().trim().to_owned();
    let headers: Vec<usize> = (0..lines.len())
        .filter(|at| code(lines[*at]).replace(' ', "") == "[[rule]]")
        .collect();
    let rules = &policy.config().rules;
    if headers.len() != rules.len() {
        return Vec::new();
    }
    headers
        .iter()
        .zip(rules)
        .map(|(start, rule)| {
            let next_table = (start + 1..lines.len()).find(|at| code(lines[*at]).starts_with('['));
            let mut end = next_table.unwrap_or(lines.len());
            // Blank lines and comments ahead of the next table belong to it.
            while end > start + 1 && code(lines[end - 1]).is_empty() {
                end -= 1;
            }
            (rule.name.clone(), start + 1, end)
        })
        .collect()
}

/// Every policy decision of a run, each with what it was about, how an ask
/// was answered, and the rule that made it.
fn decisions_of(run: &Loaded) -> Vec<Value> {
    let events = tether_trace::effective(&run.events);
    let mut asked: HashMap<u64, Value> = HashMap::new();
    let mut answers: HashMap<u64, Value> = HashMap::new();
    for event in &events {
        match &event.body {
            EventType::ToolCall(call) => {
                let tool = qualified_name(call);
                let about = format!("{tool} {}", call.arguments);
                asked.insert(event.seq, json!({"kind": "tool", "about": about}));
            }
            EventType::ModelRequest(request) => {
                let about = format!("model request to {}", request.model);
                asked.insert(event.seq, json!({"kind": "model", "about": about}));
            }
            EventType::PolicyAnswer {
                subject,
                answered_by,
                allow,
            } => {
                let answer = json!({"allow": allow, "answered_by": answered_by});
                answers.insert(*subject, answer);
            }
            _ => {}
        }
    }
    events
        .iter()
        .filter_map(|event| {
            let EventType::PolicyDecision {
                subject,
                rule,
                decision,
                ..
            } = &event.body
            else {
                return None;
            };
            let (outcome, why) = match decision {
                Decision::Allow => ("allow", None),
                Decision::Deny { reason } => ("deny", Some(reason)),
                Decision::Ask { prompt } => ("ask", Some(prompt)),
            };
            let about = asked.get(subject);
            Some(json!({
                "seq": event.seq,
                "step": event.step,
                "subject": subject,
                "kind": about.map(|about| about["kind"].clone()),
                "about": about.map(|about| about["about"].clone()),
                "outcome": outcome,
                "answer": answers.get(subject),
                "rule": rule,
                "why": why,
            }))
        })
        .collect()
}

fn overview(run: &Loaded) -> Value {
    let mut steps: BTreeMap<u64, Vec<&Event>> = BTreeMap::new();
    let (mut state, mut outcome, mut budget) = (None, None, None);
    for event in &run.events {
        steps.entry(event.step).or_default().push(event);
        match &event.body {
            EventType::RunStateChanged { state: now, reason } => {
                state = Some(json!({
                    "state": format!("{now:?}").to_lowercase(),
                    "reason": reason,
                    "step": event.step,
                }));
            }
            EventType::RunFinished(data) => outcome = Some(data["outcome"].clone()),
            EventType::BudgetTick { budget: now, .. } => budget = Some(*now),
            _ => {}
        }
    }
    let count = |events: &[&Event], wanted: fn(&EventType) -> bool| {
        events.iter().filter(|event| wanted(&event.body)).count()
    };
    let steps: Vec<Value> = steps
        .iter()
        .map(|(step, events)| {
            json!({
                "step": step,
                "events": events.len(),
                "model_requests": count(events, |body| matches!(body, EventType::ModelRequest(_))),
                "tool_calls": count(events, |body| matches!(body, EventType::ToolCall(_))),
                "mark": strongest(events.iter().filter_map(|event| mark(event))),
            })
        })
        .collect();
    json!({
        "path": run.given,
        "run": run.events.first().map(|event| event.run.0.as_str()),
        "events": run.events.len(),
        "damaged": run.damaged,
        "state": state,
        "outcome": outcome,
        "budget": budget,
        "steps": steps,
    })
}

fn not_found(what: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": what}))).into_response()
}

async fn page(State(app): State<Arc<App>>) -> Html<String> {
    Html(app.page.clone())
}

async fn list_runs(State(app): State<Arc<App>>) -> Json<Value> {
    let listed: BTreeMap<&str, Value> = app
        .runs
        .iter()
        .map(|(key, run)| {
            let mut overview = overview(run);
            // Where the page was asked to open, with the step to find it in.
            let at = app.at.filter(|_| *key == "a");
            let event = at.and_then(|seq| run.events.iter().find(|event| event.seq == seq));
            if let Some(event) = event {
                overview["at"] = json!({"seq": event.seq, "step": event.step});
            }
            (*key, overview)
        })
        .collect();
    Json(json!(listed))
}

async fn decisions(State(app): State<Arc<App>>, Path(key): Path<String>) -> Response {
    match app.runs.get(key.as_str()) {
        Some(run) => Json(json!(decisions_of(run))).into_response(),
        None => not_found("no such run"),
    }
}

/// The policy a run recorded, whole, and where each of its rules is.
async fn policy(State(app): State<Arc<App>>, Path(key): Path<String>) -> Response {
    let Some(run) = app.runs.get(key.as_str()) else {
        return not_found("no such run");
    };
    let text = recorded_policy(run);
    let rules: Vec<Value> = text
        .map(rule_places)
        .unwrap_or_default()
        .into_iter()
        .map(|(name, first, last)| json!({"name": name, "first": first, "last": last}))
        .collect();
    Json(json!({"text": text, "rules": rules})).into_response()
}

async fn step(State(app): State<Arc<App>>, Path((key, step)): Path<(String, u64)>) -> Response {
    let Some(run) = app.runs.get(key.as_str()) else {
        return not_found("no such run");
    };
    let events: Vec<Value> = run
        .events
        .iter()
        .filter(|event| event.step == step)
        .map(|event| {
            let (kind, summary) = describe(event);
            json!({
                "seq": event.seq,
                "type": kind,
                "summary": summary,
                "mark": mark(event),
                "event": event,
            })
        })
        .collect();
    Json(json!(events)).into_response()
}

async fn blob(State(app): State<Arc<App>>, Path((key, hash)): Path<(String, String)>) -> Response {
    let Some(run) = app.runs.get(key.as_str()) else {
        return not_found("no such run");
    };
    // The store takes nothing that is not a hash, so this cannot be used to
    // read any other file.
    match run.blobs.get(&hash) {
        Ok(bytes) => {
            let body = match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => json!({"kind": "json", "value": value, "bytes": bytes.len()}),
                Err(_) => match String::from_utf8(bytes) {
                    Ok(text) => json!({"kind": "text", "value": text, "bytes": text.len()}),
                    Err(not_text) => json!({"kind": "binary", "bytes": not_text.as_bytes().len()}),
                },
            };
            Json(body).into_response()
        }
        Err(e) => not_found(&e.to_string()),
    }
}

async fn compare(State(app): State<Arc<App>>) -> Response {
    let (Some(a), Some(b)) = (app.runs.get("a"), app.runs.get("b")) else {
        return not_found("there is one run, so nothing to compare");
    };
    let result = diff(&a.events, &b.events);
    let side = |side: &Option<tether_trace::diff::Side>| {
        side.as_ref().map(|side| {
            let decision = side.decision.as_ref().map(|decision| {
                let answer = decision.answer.as_ref();
                json!({
                    "outcome": decision.outcome,
                    "answer": answer.map(|(allow, by)| json!({"allow": allow, "answered_by": by})),
                    "rule": decision.rule,
                    "why": decision.reason,
                    "about": decision.about,
                })
            });
            json!({"seq": side.seq, "summary": side.summary, "decision": decision})
        })
    };
    let counts = |counts: Option<tether_trace::diff::Counts>| {
        counts.map(|c| {
            json!({
                "model_requests": c.model_requests,
                "tool_calls": c.tool_calls,
                "decisions": c.decisions,
            })
        })
    };
    let divergences: Vec<Value> = result
        .divergences
        .iter()
        .map(|d| {
            json!({
                "step": d.step,
                "what": d.what.name(),
                "detail": d.detail,
                "a": side(&d.a),
                "b": side(&d.b),
            })
        })
        .collect();
    let steps: Vec<Value> = result
        .steps
        .iter()
        .map(|s| {
            json!({
                "step": s.step,
                "a": counts(s.a),
                "b": counts(s.b),
                "divergences": s.divergences,
            })
        })
        .collect();
    Json(json!({
        "policy_differs": result.policy_differs,
        "decisions_same": result.decisions_same,
        "steps": steps,
        "divergences": divergences,
    }))
    .into_response()
}

/// Refuse a request that was not addressed to this server by its loopback
/// name, and say on every response what the page may load.
async fn guard(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|host| host.to_str().ok());
    // Another site's name pointed at this address would arrive here with
    // that site's name as its host.
    if !host.is_some_and(|host| app.hosts.iter().any(|ours| ours == host)) {
        return (
            StatusCode::FORBIDDEN,
            "this server answers only on localhost",
        )
            .into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, app.policy.clone());
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Try to open `url` in the user's browser. Not being able to is fine: the
/// address is printed.
fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

pub async fn ui(options: Options) -> anyhow::Result<()> {
    let mut runs = BTreeMap::new();
    for (key, given) in ["a", "b"].into_iter().zip(&options.runs) {
        runs.insert(key, load(given)?);
    }
    if let (Some(at), Some(first)) = (options.at, runs.get("a")) {
        if !first.events.iter().any(|event| event.seq == at) {
            anyhow::bail!(
                "{} has no event {at}; its last is {}",
                first.given,
                first.events.last().map_or(0, |event| event.seq)
            );
        }
    }

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", options.port))
        .await
        .with_context(|| format!("listening on 127.0.0.1:{}", options.port))?;
    let port = listener.local_addr()?.port();

    // Only the page's own script and style run: each carries this value,
    // which nothing in a trace can know.
    let seed = format!(
        "{}:{}:{port}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos())
    );
    let nonce = hash_bytes(seed.as_bytes())
        .trim_start_matches("blake3:")
        .chars()
        .take(32)
        .collect::<String>();
    let policy = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; style-src 'nonce-{nonce}'; \
         connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let app = Arc::new(App {
        runs,
        hosts: [format!("127.0.0.1:{port}"), format!("localhost:{port}")],
        page: PAGE.replace("__NONCE__", &nonce),
        policy: HeaderValue::from_str(&policy)?,
        at: options.at,
    });

    let router = Router::new()
        .route("/", get(page))
        .route("/api/runs", get(list_runs))
        .route("/api/run/{key}/step/{step}", get(step))
        .route("/api/run/{key}/blob/{hash}", get(blob))
        .route("/api/run/{key}/decisions", get(decisions))
        .route("/api/run/{key}/policy", get(self::policy))
        .route("/api/diff", get(compare))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app);

    let url = format!("http://127.0.0.1:{port}/");
    // Written at once, and a reader that has gone away is not a reason to
    // stop serving: `println!` would panic on a closed pipe.
    {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        let _ = writeln!(
            out,
            "serving {} at {url}\nCtrl-C to stop",
            options.runs.join(" and ")
        );
        let _ = out.flush();
    }
    if options.open {
        open_browser(&url);
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .context("serving")
}
