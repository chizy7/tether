//! The daemon as the model's HTTP endpoint.
//!
//! An agent that makes its own model calls is pointed here instead of at
//! its provider, by a base URL and nothing else. Each request is a model
//! call on the run its token names: it is read into Tether's form for the
//! trace, policy decides, and then the request goes to the provider as the
//! agent wrote it and the response comes back as the provider sent it,
//! streamed if it was asked for that way.
//!
//! | Request | What it is |
//! | --- | --- |
//! | `POST /v1/messages` | A model call in the Anthropic Messages shape |
//! | `POST /v1/chat/completions` | A model call in the OpenAI Chat Completions shape |
//! | `POST /v1/tool_calls` | "May I run this tool of mine?" from an agent with a tool hook |
//! | `POST /v1/tool_results` | How that tool came out |
//!
//! The tools such an agent runs are its own, and Tether sees them only if
//! the agent says so through the last two. A run created `model_only` has
//! an agent that will not, and refuses them.
//!
//! The token is the only credential. It goes where the provider's API key
//! would, `x-api-key` or `Authorization: Bearer`, or in `x-tether-run`.
//! The provider's own key never leaves the daemon.

use std::convert::Infallible;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, RawQuery, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use serde::Deserialize;
use serde_json::{json, Value};
use tether_core::{AgentCall, RunError};
use tether_models::{Completion, CompletionRequest, Forward, Forwarded, ModelError};
use tether_types::Payload;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_stream::StreamExt;

use crate::service::{Daemon, Entry, Shape};

/// The most a request body may hold: what the largest provider accepts.
const MAX_BODY: usize = 32 * 1024 * 1024;

pub(crate) fn router(daemon: Daemon) -> Router {
    let router = Router::new()
        .route("/v1/messages", post(messages))
        .route("/v1/tool_calls", post(tool_call))
        .route("/v1/tool_results", post(tool_result));
    #[cfg(feature = "openai_compat")]
    let router = router.route("/v1/chat/completions", post(chat_completions));
    router
        .fallback(nothing_here)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(daemon)
}

fn json_response(status: StatusCode, body: &Value) -> Response {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

/// An error of Tether's own, in a body both providers' clients can read:
/// each looks for `error.type` and `error.message`.
fn problem(status: StatusCode, kind: &str, message: impl std::fmt::Display) -> Response {
    let message = format!("tether: {message}");
    json_response(
        status,
        &json!({
            "type": "error",
            "error": {"type": kind, "message": message, "param": null, "code": null},
        }),
    )
}

async fn nothing_here() -> Response {
    problem(
        StatusCode::NOT_FOUND,
        "not_found_error",
        "this endpoint answers POST /v1/messages, /v1/chat/completions, /v1/tool_calls and \
         /v1/tool_results, and nothing else of a provider's API",
    )
}

/// The token a request carries, wherever it put it.
fn token(headers: &HeaderMap) -> Option<&str> {
    let header = |name: &str| {
        let value = headers.get(name)?.to_str().ok()?.trim();
        (!value.is_empty()).then_some(value)
    };
    header("x-tether-run")
        .or_else(|| header("x-api-key"))
        .or_else(|| header("authorization")?.strip_prefix("Bearer "))
}

/// The run a request is for, or the response that says it named none.
fn run_of(daemon: &Daemon, headers: &HeaderMap) -> Result<Arc<Entry>, Box<Response>> {
    token(headers)
        .and_then(|token| daemon.entry_for(token))
        .ok_or_else(|| {
            Box::new(problem(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "no run has this token. Send the run's token as the API key; \
                 `tether run --endpoint` puts it in the agent's environment",
            ))
        })
}

/// Why a call on a run did not go through.
enum Refused {
    /// The run finished and is gone.
    Over,
    Run(RunError),
    /// The task doing the work died.
    Lost(String),
}

impl From<tokio::task::JoinError> for Refused {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::Lost(e.to_string())
    }
}

impl Refused {
    fn response(self) -> Response {
        let error = match self {
            // Not a status a client retries: the run will not come back.
            Self::Over => {
                return problem(
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    "the run has finished",
                )
            }
            Self::Lost(why) => {
                return problem(StatusCode::INTERNAL_SERVER_ERROR, "api_error", why);
            }
            // The request that halted the run was told why. This one is
            // told where that is written down.
            Self::Run(RunError::NotRunning(state)) => {
                let state = format!("{state:?}").to_lowercase();
                return problem(
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    format!("the run is {state} and takes no more calls; the last run.state in its trace says why"),
                );
            }
            Self::Run(error) => error,
        };
        let (status, kind) = match &error {
            // A denied model call, a spent budget, the kill switch.
            RunError::Halted { .. } | RunError::NotRunning(_) => {
                (StatusCode::FORBIDDEN, "permission_error")
            }
            RunError::NoSuchCall(_) => (StatusCode::NOT_FOUND, "not_found_error"),
            RunError::Model(_) => (StatusCode::BAD_GATEWAY, "api_error"),
            RunError::Tools(_) => (StatusCode::SERVICE_UNAVAILABLE, "api_error"),
            RunError::Trace(_) | RunError::NotLaunched => {
                (StatusCode::INTERNAL_SERVER_ERROR, "api_error")
            }
        };
        problem(status, kind, error)
    }
}

impl Shape {
    fn path(self) -> &'static str {
        match self {
            Shape::Anthropic => "/v1/messages",
            #[cfg(feature = "openai_compat")]
            Shape::OpenAi => "/v1/chat/completions",
        }
    }

    /// A request body in this shape as the request Tether records.
    fn decode(self, body: &Value) -> Result<CompletionRequest, ModelError> {
        match self {
            Shape::Anthropic => tether_models::anthropic::endpoint::decode_request(body),
            #[cfg(feature = "openai_compat")]
            Shape::OpenAi => tether_models::openai_compat::endpoint::decode_request(body),
        }
    }

    /// A completion written out in this shape, for a model that sent no
    /// body of its own to hand back.
    fn written(self, completion: &Completion, id: &str, asked: &Asked) -> Response {
        let (body, events) = match self {
            Shape::Anthropic => {
                use tether_models::anthropic::endpoint::{response_body, response_events};
                let body = response_body(completion, &format!("msg_{id}"), &asked.model);
                let events = asked.stream.then(|| response_events(&body));
                (body, events)
            }
            #[cfg(feature = "openai_compat")]
            Shape::OpenAi => {
                use tether_models::openai_compat::endpoint::{response_body, response_events};
                let body = response_body(completion, &format!("chatcmpl-{id}"), &asked.model);
                let events = asked
                    .stream
                    .then(|| response_events(&body, asked.usage_in_stream));
                (body, events)
            }
        };
        match events {
            None => json_response(StatusCode::OK, &body),
            Some(events) => {
                let mut response = Response::new(Body::from(events));
                response.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                response
            }
        }
    }
}

/// What a model request asked for beyond its messages, as far as answering
/// it goes.
struct Asked {
    model: String,
    stream: bool,
    /// An OpenAI-shaped stream ends with token counts only when asked to.
    #[cfg(feature = "openai_compat")]
    usage_in_stream: bool,
}

async fn messages(
    State(daemon): State<Daemon>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    model_call(daemon, Shape::Anthropic, headers, query, body).await
}

#[cfg(feature = "openai_compat")]
async fn chat_completions(
    State(daemon): State<Daemon>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    body: Bytes,
) -> Response {
    model_call(daemon, Shape::OpenAi, headers, query, body).await
}

/// The agent's headers for the adapter to pick from, without the token.
fn headers_of(headers: &HeaderMap) -> Vec<(String, String)> {
    const NOT_PASSED_ON: [&str; 4] = ["authorization", "cookie", "x-api-key", "x-tether-run"];
    headers
        .iter()
        .filter(|(name, _)| !NOT_PASSED_ON.contains(&name.as_str()))
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

/// A provider's response on its way back to the agent: the status and
/// headers it sent, and its body as it arrives.
fn handed_back(
    status: u16,
    headers: Vec<(String, String)>,
    rest: mpsc::UnboundedReceiver<Forwarded>,
) -> Response {
    let pieces = UnboundedReceiverStream::new(rest).filter_map(|piece| match piece {
        Forwarded::Body(bytes) => Some(Ok::<_, Infallible>(bytes)),
        Forwarded::Head { .. } => None,
    });
    let mut response = Response::new(Body::from_stream(pieces));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) {
            response.headers_mut().append(name, value);
        }
    }
    response
}

/// One model call from an agent that was pointed here.
///
/// The work is done in a task of its own, so a client that hangs up does
/// not stop a call half recorded: the provider's answer is still read to
/// its end and written to the trace.
async fn model_call(
    daemon: Daemon,
    shape: Shape,
    headers: HeaderMap,
    query: Option<String>,
    body: Bytes,
) -> Response {
    let entry = match run_of(&daemon, &headers) {
        Ok(entry) => entry,
        Err(response) => return *response,
    };
    // A call from the agent: the run is not abandoned.
    let call = entry.touch();

    let invalid = |why: String| problem(StatusCode::BAD_REQUEST, "invalid_request_error", why);
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(parsed) => parsed,
        Err(e) => return invalid(format!("the request body is not JSON: {e}")),
    };
    let request = match shape.decode(&parsed) {
        Ok(request) => request,
        Err(ModelError::Provider(why)) => return invalid(why),
        Err(e) => return invalid(e.to_string()),
    };
    let asked = Asked {
        model: request.model.clone(),
        stream: parsed["stream"] == true,
        #[cfg(feature = "openai_compat")]
        usage_in_stream: parsed["stream_options"]["include_usage"] == true,
    };

    // A provider is spoken to in its own shape. Nothing here turns one
    // provider's request into another's.
    let native = entry.upstream.shape();
    if let Some(native) = native.filter(|native| *native != shape) {
        return invalid(format!(
            "this run's provider takes requests at {}, not {}",
            native.path(),
            shape.path()
        ));
    }
    let (to, mut from) = mpsc::unbounded_channel();
    let carried = native.map(|_| Forward {
        body: body.to_vec(),
        stream: asked.stream,
        query,
        headers: headers_of(&headers),
        to,
    });

    let task = tokio::spawn({
        let entry = entry.clone();
        async move {
            let _call = call;
            let mut guard = entry.run.lock().await;
            let run = guard.as_mut().ok_or(Refused::Over)?;
            // Sent as the agent wrote it, once policy has let it through.
            entry.upstream.carry(carried);
            let outcome = run.complete(request).await;
            // A request that was refused was never sent. Dropping it here
            // closes the channel, which is how the handler learns of it.
            entry.upstream.carry(None);
            match outcome {
                Ok(completion) => Ok((completion, run.step())),
                Err(e) => {
                    daemon.settle(&entry, run, &e);
                    Err(Refused::Run(e))
                }
            }
        }
    });
    tokio::pin!(task);
    tokio::select! {
        biased;
        // The provider answered: its response is the agent's, error or not.
        Some(Forwarded::Head { status, headers }) = from.recv() => {
            handed_back(status, headers, from)
        }
        done = &mut task => match done.map_err(Refused::from).and_then(|done| done) {
            Ok((completion, step)) => {
                shape.written(&completion, &format!("{}_{step}", entry.run_id), &asked)
            }
            Err(refused) => refused.response(),
        },
    }
}

#[derive(Deserialize)]
struct ToolCallBody {
    id: String,
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

#[derive(Deserialize)]
struct ToolResultBody {
    id: String,
    #[serde(default)]
    content: Value,
    #[serde(default)]
    is_error: bool,
}

fn body_of<T: serde::de::DeserializeOwned>(body: &Bytes, wants: &str) -> Result<T, Box<Response>> {
    serde_json::from_slice(body).map_err(|e| {
        Box::new(problem(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("the body must be JSON with {wants}: {e}"),
        ))
    })
}

/// An agent about to run one of its own tools asks first.
///
/// `{"id", "name", "arguments"}` in; `{"decision": "allow"}` or
/// `{"decision": "deny", "reason"}` out. An agent told `deny` must not run
/// the tool: the trace already holds the refusal as the call's result. One
/// told `allow` runs it and reports with `POST /v1/tool_results`.
async fn tool_call(State(daemon): State<Daemon>, headers: HeaderMap, body: Bytes) -> Response {
    let entry = match run_of(&daemon, &headers) {
        Ok(entry) => entry,
        Err(response) => return *response,
    };
    let call = entry.touch();
    if entry.model_only {
        return problem(
            StatusCode::CONFLICT,
            "invalid_request_error",
            "this run was created model-only, so its trace holds model calls alone. \
             Create the run without model_only to report the agent's tool calls",
        );
    }
    let asked: ToolCallBody = match body_of(&body, "id, name and arguments") {
        Ok(asked) => asked,
        Err(response) => return *response,
    };

    let task = tokio::spawn(async move {
        let _call = call;
        let mut guard = entry.run.lock().await;
        let run = guard.as_mut().ok_or(Refused::Over)?;
        let arguments = asked.arguments.unwrap_or_else(|| json!({}));
        let decided = run.agent_tool_call(&asked.id, &asked.name, arguments).await;
        decided.map_err(|e| {
            daemon.settle(&entry, run, &e);
            Refused::Run(e)
        })
    });
    match task.await.map_err(Refused::from).and_then(|done| done) {
        Ok(AgentCall::Allowed) => json_response(StatusCode::OK, &json!({"decision": "allow"})),
        Ok(AgentCall::Denied(result)) => {
            let reason = match result.content {
                Payload::Inline(Value::String(reason)) => reason,
                other => json!(other).to_string(),
            };
            json_response(
                StatusCode::OK,
                &json!({"decision": "deny", "reason": reason}),
            )
        }
        Err(refused) => refused.response(),
    }
}

/// How a tool the agent ran came out: `{"id", "content", "is_error"}`.
/// `id` is the one it asked about with `POST /v1/tool_calls`.
async fn tool_result(State(daemon): State<Daemon>, headers: HeaderMap, body: Bytes) -> Response {
    let entry = match run_of(&daemon, &headers) {
        Ok(entry) => entry,
        Err(response) => return *response,
    };
    let call = entry.touch();
    let reported: ToolResultBody = match body_of(&body, "id, content and is_error") {
        Ok(reported) => reported,
        Err(response) => return *response,
    };

    let task = tokio::spawn(async move {
        let _call = call;
        let mut guard = entry.run.lock().await;
        let run = guard.as_mut().ok_or(Refused::Over)?;
        let recorded = run.agent_tool_result(&reported.id, reported.content, reported.is_error);
        recorded.await.map_err(|e| {
            daemon.settle(&entry, run, &e);
            Refused::Run(e)
        })
    });
    match task.await.map_err(Refused::from).and_then(|done| done) {
        Ok(_) => json_response(StatusCode::OK, &json!({})),
        Err(refused) => refused.response(),
    }
}
