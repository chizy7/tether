//! The daemon as the model's HTTP endpoint, driven as an agent's own
//! provider client would drive it: a base URL and an API key.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tetherd::proto::tether_client::TetherClient;
use tetherd::proto::{CreateRunRequest, FinishRequest, Run, RunRef};
use tokio::sync::Notify;
use tonic::transport::Channel;

/// What the scripted model says, turn by turn.
const SCRIPT: &str = r#"{
  "replies": [
    [{"type": "text", "text": "Reading it."},
     {"type": "tool_use", "id": "toolu_1", "name": "Read", "arguments": {"file_path": "notes.txt"}}],
    [{"type": "tool_use", "id": "toolu_2", "name": "Bash", "arguments": {"command": "rm -rf ."}}],
    [{"type": "text", "text": "Done."}]
  ]
}"#;

const POLICY: &str = r#"
[[rule]]
name = "reads"
match = { tool = "agent.Read" }
action = "allow"

[[rule]]
name = "no-shell"
match = { server = "agent" }
action = "deny"
reason = "no shell here"
"#;

async fn wait_for(socket: &Path) -> TetherClient<Channel> {
    for _ in 0..200 {
        if let Ok(client) = tetherd::connect(socket).await {
            return client;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no daemon on {}", socket.display());
}

/// A directory with the script and the policy in it.
fn files() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("script.json"), SCRIPT).expect("write script");
    std::fs::write(dir.path().join("tether.toml"), POLICY).expect("write policy");
    dir
}

fn create(dir: &Path, provider: &str) -> CreateRunRequest {
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    CreateRunRequest {
        policy_path: path("tether.toml"),
        provider: provider.into(),
        script_path: path("script.json"),
        dir: path("runs"),
        ..CreateRunRequest::default()
    }
}

/// The events of a trace, as JSON.
fn events(trace: &str) -> Vec<Value> {
    std::fs::read_to_string(trace)
        .expect("read trace")
        .lines()
        .map(|line| serde_json::from_str(line).expect("event"))
        .collect()
}

fn types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().expect("type"))
        .collect()
}

/// A stored message or body, read back from beside the trace.
fn blob(trace: &str, hash: &str) -> Vec<u8> {
    let hex = hash.strip_prefix("blake3:").expect("a blake3 hash");
    let path = PathBuf::from(trace)
        .with_extension("blobs")
        .join("blake3")
        .join(&hex[..2])
        .join(hex);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// An agent's HTTP client: the endpoint, and the token as its API key.
struct Agent {
    http: reqwest::Client,
    endpoint: String,
    token: String,
}

impl Agent {
    fn of(run: &Run) -> Self {
        assert!(
            run.endpoint.starts_with("http://127.0.0.1:"),
            "{}",
            run.endpoint
        );
        assert!(run.token.starts_with("tether-") && run.token.len() == 39);
        Self {
            http: reqwest::Client::new(),
            endpoint: run.endpoint.clone(),
            token: run.token.clone(),
        }
    }

    fn post(&self, path: &str, body: &Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{path}", self.endpoint))
            .header("content-type", "application/json")
            .body(body.to_string())
    }

    /// As the Anthropic SDK sends it.
    async fn messages(&self, body: &Value) -> reqwest::Response {
        self.post("/v1/messages", body)
            .header("x-api-key", &self.token)
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .expect("send")
    }

    /// A call to one of the tool hook's two addresses.
    async fn hook(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .post(path, &body)
            .header("x-tether-run", &self.token)
            .send()
            .await
            .expect("send");
        let status = response.status().as_u16();
        (status, response.json_value().await)
    }
}

/// The few things these tests read off a response.
trait Read {
    async fn json_value(self) -> Value;
    fn content_type(&self) -> String;
}

impl Read for reqwest::Response {
    async fn json_value(self) -> Value {
        let bytes = self.bytes().await.expect("body");
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!("not JSON ({e}): {}", String::from_utf8_lossy(&bytes));
        })
    }

    fn content_type(&self) -> String {
        let value = self.headers().get("content-type").expect("content-type");
        value.to_str().expect("text").to_owned()
    }
}

fn user(text: &str) -> Value {
    json!({"role": "user", "content": text})
}

#[tokio::test]
async fn an_agent_pointed_at_the_daemon_gets_a_trace_of_its_model_calls_and_its_tools() {
    let dir = files();
    let socket = dir.path().join("d.sock");
    let daemon = tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, Duration::from_secs(30)).await }
    });
    let mut client = wait_for(&socket).await;
    let run = client
        .create_run(create(dir.path(), "fake"))
        .await
        .expect("create")
        .into_inner();
    let agent = Agent::of(&run);

    // Only a run's token gets an answer, and only at the addresses served.
    let stranger = agent
        .post("/v1/messages", &json!({}))
        .header("x-api-key", "sk-ant-somebody-elses")
        .send()
        .await
        .expect("send");
    assert_eq!(stranger.status(), 401);
    let error = stranger.json_value().await;
    assert_eq!(error["error"]["type"], "authentication_error");
    let nobody = agent
        .post("/v1/messages", &json!({}))
        .send()
        .await
        .expect("send");
    assert_eq!(nobody.status(), 401);
    let elsewhere = agent
        .post("/v1/messages/count_tokens", &json!({}))
        .header("x-api-key", &agent.token)
        .send()
        .await
        .expect("send");
    assert_eq!(elsewhere.status(), 404);
    // A request that cannot be read is refused before the run hears of it.
    let unreadable = agent.messages(&json!({"model": "m"})).await;
    assert_eq!(unreadable.status(), 400);
    let error = unreadable.json_value().await;
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert!(
        error["error"]["message"]
            .as_str()
            .expect("message")
            .contains("no messages list"),
        "{error}"
    );
    assert_eq!(
        types(&events(&run.trace_path)),
        ["run.created", "run.state"]
    );

    // First turn, as the Anthropic SDK asks: one JSON body back.
    let system =
        json!([{"type": "text", "text": "Be brief.", "cache_control": {"type": "ephemeral"}}]);
    let tools =
        json!([{"name": "Read", "description": "Read a file", "input_schema": {"type": "object"}}]);
    let mut history = vec![user("What is in notes.txt?")];
    let first = agent
        .messages(&json!({
            "model": "claude-test", "max_tokens": 1024, "system": system,
            "tools": tools, "messages": history,
        }))
        .await;
    assert_eq!(first.status(), 200);
    assert_eq!(first.content_type(), "application/json");
    let first = first.json_value().await;
    assert_eq!(first["type"], "message");
    assert_eq!(first["role"], "assistant");
    assert_eq!(first["model"], "claude-test");
    assert_eq!(first["stop_reason"], "tool_use");
    assert_eq!(
        first["content"],
        json!([
            {"type": "text", "text": "Reading it."},
            {"type": "tool_use", "id": "toolu_1", "name": "Read", "input": {"file_path": "notes.txt"}},
        ])
    );

    // The agent's tool hook asks before the tool runs, and reports after.
    let (status, verdict) = agent
        .hook(
            "/v1/tool_calls",
            json!({"id": "toolu_1", "name": "Read", "arguments": {"file_path": "notes.txt"}}),
        )
        .await;
    assert_eq!((status, &verdict), (200, &json!({"decision": "allow"})));
    let (status, _) = agent
        .hook(
            "/v1/tool_results",
            json!({"id": "toolu_1", "content": "hello\n"}),
        )
        .await;
    assert_eq!(status, 200);
    // A result for a call that was never asked about is not taken.
    let (status, error) = agent
        .hook("/v1/tool_results", json!({"id": "toolu_9", "content": "?"}))
        .await;
    assert_eq!(status, 404, "{error}");

    // Second turn, streamed.
    history.push(json!({"role": "assistant", "content": first["content"]}));
    history.push(json!({"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "toolu_1", "content": "hello\n"},
    ]}));
    let second = agent
        .messages(&json!({
            "model": "claude-test", "max_tokens": 1024, "system": system,
            "tools": tools, "messages": history, "stream": true,
        }))
        .await;
    assert_eq!(second.status(), 200);
    assert_eq!(second.content_type(), "text/event-stream");
    let stream = second.text().await.expect("stream");
    assert!(stream.starts_with("event: message_start\n"), "{stream}");
    assert!(
        stream.contains(r#""partial_json":"{\"command\":\"rm -rf .\"}""#),
        "{stream}"
    );
    assert!(stream.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));

    // This one the policy denies: the hook is told, with the reason.
    let (status, verdict) = agent
        .hook(
            "/v1/tool_calls",
            json!({"id": "toolu_2", "name": "Bash", "arguments": {"command": "rm -rf ."}}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        verdict,
        json!({"decision": "deny", "reason": "denied by policy: no shell here"})
    );

    let finish = FinishRequest {
        run_id: run.run_id.clone(),
        outcome_json: r#"{"exit_code": 0}"#.into(),
    };
    client
        .finish(tetherd::for_run(finish, &run.token))
        .await
        .expect("finish");
    // A finished run answers nothing more, with a status no client retries.
    let late = agent.messages(&json!({"model": "m", "messages": []})).await;
    assert_eq!(late.status(), 403);

    tether_trace::verify(&run.trace_path).expect("verify");
    let trace = events(&run.trace_path);
    assert_eq!(
        types(&trace),
        [
            "run.created",
            "run.state",
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
            "tool.call",
            "policy.decision",
            "tool.result",
            "budget.tick",
            "checkpoint",
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
            "tool.call",
            "policy.decision",
            "tool.result",
            "budget.tick",
            "run.state",
            "run.finished",
        ]
    );
    // This agent reports its tools, so the run is not model-only.
    assert!(trace[0]["data"].get("model_only").is_none());

    // The request is recorded in Tether's form: the system prompt and each
    // message as blobs, everything else the agent sent as params.
    let request = &trace[2]["data"];
    assert_eq!(request["provider"], "fake");
    assert_eq!(request["model"], "claude-test");
    assert_eq!(request["tools"], json!([]));
    assert_eq!(
        request["params"],
        json!({"max_tokens": 1024, "tools": tools})
    );
    let hashes = request["messages"].as_array().expect("messages");
    assert_eq!(hashes.len(), 2);
    let stored = |hash: &Value| -> Value {
        serde_json::from_slice(&blob(&run.trace_path, hash.as_str().expect("hash")))
            .expect("a message")
    };
    assert_eq!(
        stored(&hashes[0]),
        json!({"role": "system", "content": [
            {"type": "provider", "provider": "anthropic", "block": system[0]},
        ]})
    );
    assert_eq!(
        stored(&hashes[1]),
        json!({"role": "user", "content": [{"type": "text", "text": "What is in notes.txt?"}]})
    );
    // The second request repeats those two messages, so it stores no copy.
    let again = trace[11]["data"]["messages"].as_array().expect("messages");
    assert_eq!(again[..2], hashes[..]);
    assert_eq!(trace[11]["data"]["params"]["stream"], true);

    // The agent's tools, as policy saw them.
    assert_eq!(trace[6]["data"]["server"], "agent");
    assert_eq!(trace[6]["data"]["name"], "Read");
    assert_eq!(trace[6]["data"]["external"], true);
    assert_eq!(trace[7]["data"]["rule"], "reads");
    assert_eq!(trace[8]["data"]["content"], "hello\n");
    assert_eq!(trace[8]["data"]["is_error"], false);
    assert_eq!(trace[16]["data"]["rule"], "no-shell");
    assert_eq!(trace[16]["data"]["decision"]["outcome"], "deny");
    assert_eq!(trace[17]["data"]["is_error"], true);
    assert_eq!(trace[20]["data"]["outcome"], json!({"exit_code": 0}));

    daemon.abort();
}

#[cfg(feature = "openai_compat")]
#[tokio::test]
async fn the_openai_shape_is_answered_too_and_a_model_only_run_takes_no_tool_reports() {
    let dir = files();
    let socket = dir.path().join("d.sock");
    let daemon = tokio::spawn({
        let socket = socket.clone();
        async move { tetherd::serve(&socket, Duration::from_secs(30)).await }
    });
    let mut client = wait_for(&socket).await;
    let run = client
        .create_run(CreateRunRequest {
            model_only: true,
            ..create(dir.path(), "fake")
        })
        .await
        .expect("create")
        .into_inner();
    let agent = Agent::of(&run);
    // As the OpenAI SDK sends it: the base URL ends in /v1, the key is a
    // bearer token.
    let chat = |body: Value| {
        agent
            .post("/v1/chat/completions", &body)
            .bearer_auth(&agent.token)
            .send()
    };

    let first = chat(json!({
        "model": "local-model",
        "messages": [{"role": "system", "content": "Be brief."}, user("What is in notes.txt?")],
    }))
    .await
    .expect("send");
    assert_eq!(first.status(), 200);
    let first = first.json_value().await;
    assert_eq!(first["object"], "chat.completion");
    assert_eq!(first["model"], "local-model");
    let choice = &first["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert_eq!(choice["message"]["content"], "Reading it.");
    assert_eq!(
        choice["message"]["tool_calls"],
        json!([{"id": "toolu_1", "type": "function",
                "function": {"name": "Read", "arguments": "{\"file_path\":\"notes.txt\"}"}}])
    );

    // Streamed, with token counts asked for.
    let second = chat(json!({
        "model": "local-model", "stream": true, "stream_options": {"include_usage": true},
        "messages": [user("And then?")],
    }))
    .await
    .expect("send");
    assert_eq!(second.content_type(), "text/event-stream");
    let stream = second.text().await.expect("stream");
    assert!(stream.contains("chat.completion.chunk"), "{stream}");
    assert!(stream.contains(r#""usage":{"#), "{stream}");
    assert!(stream.ends_with("data: [DONE]\n\n"), "{stream}");

    // The run was created to hold model calls alone.
    let (status, error) = agent
        .hook(
            "/v1/tool_calls",
            json!({"id": "toolu_1", "name": "Read", "arguments": {}}),
        )
        .await;
    assert_eq!(status, 409, "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .expect("message")
            .contains("model-only"),
        "{error}"
    );

    // Halted from outside, the run refuses the next request and says why.
    let halt = RunRef {
        run_id: run.run_id.clone(),
    };
    client
        .halt(tetherd::for_run(halt, &run.token))
        .await
        .expect("halt");
    let refused = chat(json!({"model": "local-model", "messages": [user("Still there?")]}))
        .await
        .expect("send");
    assert_eq!(refused.status(), 403);
    let error = refused.json_value().await;
    assert_eq!(error["error"]["type"], "permission_error");

    let trace = events(&run.trace_path);
    assert_eq!(trace[0]["data"]["model_only"], true);
    assert_eq!(
        types(&trace),
        [
            "run.created",
            "run.state",
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
            "checkpoint",
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
            "run.state",
        ]
    );
    assert_eq!(trace[11]["data"]["state"], "halted");
    daemon.abort();
}

/// One request the stand-in provider received.
#[derive(Clone)]
struct Received {
    path_and_query: String,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

/// A stand-in for the provider: answers a streamed request with `first`,
/// then waits to be told before it sends `rest`, and answers a request for
/// the model `broken` with an error of its own.
struct Provider {
    received: Mutex<Vec<Received>>,
    go_on: Notify,
}

const FIRST: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":420,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}\n\n";
const REST: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"lo.\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":7}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const REJECTED: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"no such model"},"request_id":"req_no"}"#;

async fn provider(
    axum::extract::State(provider): axum::extract::State<Arc<Provider>>,
    request: axum::extract::Request,
) -> axum::response::Response {
    use axum::body::Body;

    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.expect("body");
    let path_and_query = parts.uri.path_and_query().expect("path").to_string();
    provider.received.lock().expect("lock").push(Received {
        path_and_query,
        headers: parts.headers,
        body: body.to_vec(),
    });
    let asked: Value = serde_json::from_slice(&body).expect("JSON");
    let response = axum::response::Response::builder().header("request-id", "req_from_provider");
    if asked["model"] == "broken" {
        return response
            .status(400)
            .header("content-type", "application/json")
            .body(Body::from(REJECTED))
            .expect("response");
    }
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<&'static str, std::io::Error>>();
    tx.send(Ok(FIRST)).expect("send");
    tokio::spawn(async move {
        provider.go_on.notified().await;
        tx.send(Ok(REST)).expect("send");
    });
    response
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(
            tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
        ))
        .expect("response")
}

#[tokio::test]
async fn a_request_goes_to_the_provider_as_written_and_its_answer_streams_back_unchanged() {
    // The provider, on a local port.
    let upstream = Arc::new(Provider {
        received: Mutex::default(),
        go_on: Notify::new(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("addr");
    let router = axum::Router::new()
        .fallback(provider)
        .with_state(upstream.clone());
    tokio::spawn(async move { axum::serve(listener, router).await });

    // The daemon as a release runs it, with the provider's key in its own
    // environment and nowhere else.
    let dir = files();
    let socket = dir.path().join("d.sock");
    let mut daemon = std::process::Command::new(env!("CARGO_BIN_EXE_tetherd"))
        .arg("--socket")
        .arg(&socket)
        .args(["--idle-secs", "30"])
        .env("ANTHROPIC_API_KEY", "sk-the-real-key")
        .env("ANTHROPIC_BASE_URL", format!("http://{address}"))
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("TETHER_PRICING")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn tetherd");
    let mut client = wait_for(&socket).await;
    let run = client
        .create_run(CreateRunRequest {
            model_only: true,
            ..create(dir.path(), "anthropic")
        })
        .await
        .expect("create")
        .into_inner();
    let agent = Agent::of(&run);

    // Written by hand, so its bytes are not what any encoder here would
    // produce: odd spacing, keys out of order, a field Tether does not know.
    let body = r#"{"stream":true,  "messages":[{"role":"user","content":"Say hello."}],
        "system":"Be brief.", "model":"claude-opus-5-5", "max_tokens":64, "hologram":{"z":1,"a":2}}"#;
    let mut response = agent
        .http
        .post(format!("{}/v1/messages?beta=true", agent.endpoint))
        .header("content-type", "application/json")
        .header("x-api-key", &agent.token)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "something-2026-01-01")
        .body(body)
        .send()
        .await
        .expect("send");
    assert_eq!(response.status(), 200);
    assert_eq!(response.content_type(), "text/event-stream");
    assert_eq!(
        response.headers().get("request-id").expect("request-id"),
        "req_from_provider"
    );

    // The start of the answer reaches the agent while the provider is
    // still holding the rest back: it is passed on as it arrives.
    let mut got = Vec::new();
    while got.len() < FIRST.len() {
        let chunk = tokio::time::timeout(Duration::from_secs(10), response.chunk())
            .await
            .expect("the first part must arrive before the provider sends the rest")
            .expect("chunk")
            .expect("more");
        got.extend_from_slice(&chunk);
    }
    assert_eq!(got, FIRST.as_bytes());
    upstream.go_on.notify_one();
    while let Some(chunk) = response.chunk().await.expect("chunk") {
        got.extend_from_slice(&chunk);
    }
    let whole = format!("{FIRST}{REST}");
    assert_eq!(String::from_utf8(got).expect("text"), whole);

    // What the provider was sent: the agent's bytes, the daemon's key.
    let sent = upstream.received.lock().expect("lock")[0].clone();
    assert_eq!(sent.path_and_query, "/v1/messages?beta=true");
    assert_eq!(String::from_utf8(sent.body).expect("text"), body);
    let header = |name: &str| sent.headers.get(name).and_then(|value| value.to_str().ok());
    assert_eq!(header("x-api-key"), Some("sk-the-real-key"));
    assert_eq!(header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(header("anthropic-beta"), Some("something-2026-01-01"));

    // The trace holds the call collapsed into one response, as for any run.
    let mut trace = Vec::new();
    for _ in 0..200 {
        trace = events(&run.trace_path);
        if types(&trace).contains(&"budget.tick") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        types(&trace),
        [
            "run.created",
            "run.state",
            "model.request",
            "policy.decision",
            "model.response",
            "budget.tick",
        ]
    );
    assert_eq!(trace[0]["data"]["model_only"], true);
    assert_eq!(trace[0]["data"]["model"]["provider"], "anthropic");
    let request = &trace[2]["data"];
    assert_eq!(request["model"], "claude-opus-5-5");
    assert_eq!(
        request["params"],
        json!({"stream": true, "max_tokens": 64, "hologram": {"z": 1, "a": 2}})
    );
    assert_eq!(request["messages"].as_array().expect("messages").len(), 2);
    let response = &trace[4]["data"];
    assert_eq!(response["stream"], true);
    assert_eq!(response["stop_reason"], "end_turn");
    assert_eq!(response["provider_request_id"], "req_from_provider");
    assert_eq!(response["usage"]["input_tokens"], 420);
    assert_eq!(response["usage"]["output_tokens"], 7);
    assert!(response["ttft_ms"].is_u64());
    let message = blob(&run.trace_path, response["message"].as_str().expect("hash"));
    assert_eq!(
        serde_json::from_slice::<Value>(&message).expect("message"),
        json!({"role": "assistant", "content": [{"type": "text", "text": "Hello."}]})
    );
    let raw = blob(&run.trace_path, response["raw"].as_str().expect("hash"));
    assert_eq!(String::from_utf8(raw).expect("text"), whole);
    // Priced from the built-in table, as the model that answered.
    assert!(trace[5]["data"]["price"]["usd"].as_f64().expect("usd") > 0.0);

    // An error from the provider is the agent's to read, as it was sent.
    // The run halts on it, as it does for any provider error.
    let rejected = agent
        .messages(&json!({"model": "broken", "max_tokens": 1, "messages": [user("Hi.")]}))
        .await;
    assert_eq!(rejected.status(), 400);
    assert_eq!(rejected.text().await.expect("body"), REJECTED);
    let after = agent
        .messages(&json!({"model": "claude-opus-5-5", "max_tokens": 1, "messages": [user("Hi.")]}))
        .await;
    assert_eq!(after.status(), 403);
    let error = after.json_value().await;
    assert!(
        error["error"]["message"]
            .as_str()
            .expect("message")
            .contains("the run is halted"),
        "{error}"
    );
    let trace = events(&run.trace_path);
    let last = trace.last().expect("last");
    assert_eq!(last["data"]["state"], "halted");
    assert_eq!(
        last["data"]["reason"],
        "model error: invalid_request_error (400): no such model"
    );
    // Two requests reached the provider. The one after the halt did not.
    assert_eq!(upstream.received.lock().expect("lock").len(), 2);

    daemon.kill().expect("kill");
    let _ = daemon.wait();
}
