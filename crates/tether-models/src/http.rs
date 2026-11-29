//! What the HTTP adapters share: the client, retries, and reading a stream
//! of server-sent events. Nothing here knows a provider's message shape.

use std::future::Future;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::{Completion, Forward, Forwarded, ModelError};

pub(crate) fn provider(message: impl Into<String>) -> ModelError {
    ModelError::Provider(message.into())
}

/// An environment variable, with an empty value counted as unset.
pub(crate) fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

pub(crate) fn client() -> reqwest::Client {
    // Never follow a redirect: the request carries an API key in a header,
    // and a redirect could take it, and the prompt, to another host.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("tether/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        // Between chunks, not for the whole response: a long answer
        // streams for minutes.
        .read_timeout(Duration::from_secs(600))
        .build()
        .unwrap_or_default()
}

/// One HTTP attempt that did not produce a completion.
pub(crate) struct Failed {
    pub error: ModelError,
    /// Worth trying again.
    pub retry: bool,
    /// How long the provider asked the client to wait first.
    pub after: Option<Duration>,
}

impl Failed {
    pub fn fatal(error: ModelError) -> Self {
        Self {
            error,
            retry: false,
            after: None,
        }
    }

    pub fn retryable(error: ModelError) -> Self {
        Self {
            error,
            retry: true,
            after: None,
        }
    }
}

/// Run `attempt` until it succeeds, fails for good, or has been retried
/// `max_retries` times. The wait starts at `first_delay` and doubles, unless
/// the failure says how long to wait.
pub(crate) async fn with_retries<F, Fut>(
    max_retries: u32,
    first_delay: Duration,
    mut attempt: F,
) -> Result<Completion, ModelError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Completion, Failed>>,
{
    let mut delay = first_delay;
    let mut retries = 0;
    loop {
        match attempt().await {
            Ok(completion) => return Ok(completion),
            Err(failed) if failed.retry && retries < max_retries => {
                tokio::time::sleep(failed.after.unwrap_or(delay)).await;
                delay *= 2;
                retries += 1;
            }
            Err(failed) => return Err(failed.error),
        }
    }
}

/// A response with an error status, read to its end.
pub(crate) struct Refusal {
    pub status: u16,
    /// The response's headers, for a caller that hands the response on.
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub request_id: Option<String>,
    /// Worth trying again: a timeout, a conflict, a rate limit or a server
    /// error, unless the provider's `x-should-retry` header says otherwise.
    pub retry: bool,
    /// How long the provider asked the client to wait first.
    pub after: Option<Duration>,
}

/// What came back from one request that reached the provider.
pub(crate) enum Sent {
    /// A success status, with the request id from the `id_header` header.
    Ok(reqwest::Response, Option<String>),
    Refused(Refusal),
}

/// The headers of a response that mean something to whoever it is handed on
/// to. Left out: the ones about this connection and this encoding, which
/// the next hop sets for itself, and cookies.
fn passed_on(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    const NOT_PASSED_ON: [&str; 7] = [
        "connection",
        "content-encoding",
        "content-length",
        "keep-alive",
        "set-cookie",
        "transfer-encoding",
        "upgrade",
    ];
    headers
        .iter()
        .filter(|(name, _)| !NOT_PASSED_ON.contains(&name.as_str()))
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect()
}

/// Send `request` once. An error is a request that got no response at all.
pub(crate) async fn send_once(
    request: reqwest::RequestBuilder,
    id_header: &str,
) -> Result<Sent, ModelError> {
    let response = request
        .send()
        .await
        .map_err(|e| provider(format!("request failed: {e}")))?;

    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let request_id = header(id_header);
    let status = response.status();
    if status.is_success() {
        return Ok(Sent::Ok(response, request_id));
    }
    let should_retry = header("x-should-retry");
    let after = header("retry-after")
        .and_then(|secs| secs.parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs >= 0.0)
        .map(|secs| Duration::from_secs_f64(secs.min(60.0)));
    let headers = passed_on(response.headers());
    let body = response.text().await.unwrap_or_default();
    let retry = match should_retry.as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => matches!(status.as_u16(), 408 | 409 | 429) || status.is_server_error(),
    };
    Ok(Sent::Refused(Refusal {
        status: status.as_u16(),
        headers,
        body,
        request_id,
        retry,
        after,
    }))
}

/// Send `request` and return the response if its status is a success, with
/// the request id from the `id_header` header. An error status becomes the
/// error `api_error` makes of it, retryable for a timeout, a conflict, a rate
/// limit or a server error unless the provider's `x-should-retry` header says
/// otherwise.
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
    id_header: &str,
    api_error: fn(u16, &str, Option<String>) -> ModelError,
) -> Result<(reqwest::Response, Option<String>), Failed> {
    match send_once(request, id_header)
        .await
        .map_err(Failed::retryable)?
    {
        Sent::Ok(response, request_id) => Ok((response, request_id)),
        Sent::Refused(refusal) => Err(Failed {
            error: api_error(refusal.status, &refusal.body, refusal.request_id),
            retry: refusal.retry,
            after: refusal.after,
        }),
    }
}

/// Collapses a streamed response into the body an unstreamed one would have
/// been, as the stream goes by.
pub(crate) trait Collect: Default {
    fn feed(&mut self, chunk: &[u8]) -> Result<(), ModelError>;
    /// True once any content has arrived, for time to first token.
    fn saw_content(&self) -> bool;
    fn finish(self) -> Result<Value, ModelError>;
}

/// How one provider's requests are made and its responses read.
pub(crate) struct Wire<'a> {
    pub max_retries: u32,
    pub retry_delay: Duration,
    /// The header a response's request id is in.
    pub id_header: &'a str,
    pub api_error: fn(u16, &str, Option<String>) -> ModelError,
    /// A whole response body as a completion.
    pub parse: fn(&Value) -> Result<Completion, ModelError>,
}

/// Send the request `request` builds, a body the agent wrote, and hand the
/// response to `call.to` as it arrives: the status and headers, then every
/// chunk, unchanged. The same bytes are collapsed into the completion that
/// is returned, with the whole body as its `raw`.
///
/// A rate limit or a server error is retried as for any other request, and
/// nothing is handed on until the retries are over. If they run out, the
/// provider's own error response is handed on and the error is returned.
/// Nothing retries once a successful response has started.
pub(crate) async fn forward<C: Collect>(
    wire: Wire<'_>,
    request: impl Fn() -> reqwest::RequestBuilder,
    call: &Forward,
) -> Result<Completion, ModelError> {
    let started = Instant::now();
    let mut delay = wire.retry_delay;
    let mut retries = 0;
    let (mut response, request_id) = loop {
        let again = retries < wire.max_retries;
        match send_once(request(), wire.id_header).await {
            Ok(Sent::Ok(response, request_id)) => break (response, request_id),
            Ok(Sent::Refused(refusal)) if refusal.retry && again => {
                tokio::time::sleep(refusal.after.unwrap_or(delay)).await;
            }
            Err(_) if again => tokio::time::sleep(delay).await,
            Ok(Sent::Refused(refusal)) => {
                // The agent gets the provider's error, not a summary of it.
                // A send fails only when nobody is reading any more.
                let _ = call.to.send(Forwarded::Head {
                    status: refusal.status,
                    headers: refusal.headers,
                });
                let _ = call
                    .to
                    .send(Forwarded::Body(refusal.body.clone().into_bytes()));
                return Err((wire.api_error)(
                    refusal.status,
                    &refusal.body,
                    refusal.request_id,
                ));
            }
            Err(e) => return Err(e),
        }
        delay *= 2;
        retries += 1;
    };

    let _ = call.to.send(Forwarded::Head {
        status: response.status().as_u16(),
        headers: passed_on(response.headers()),
    });
    let mut raw = Vec::new();
    let mut ttft_ms = None;
    let mut collector = C::default();
    // The first thing the collector could not read. The agent still gets the
    // rest of the stream: it is the agent's response, whatever this build
    // makes of it.
    let mut unread = None;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| provider(format!("reading response: {e}")))?
    {
        raw.extend_from_slice(&chunk);
        let _ = call.to.send(Forwarded::Body(chunk.to_vec()));
        if call.stream && unread.is_none() {
            if let Err(e) = collector.feed(&chunk) {
                unread = Some(e);
            }
            if ttft_ms.is_none() && collector.saw_content() {
                ttft_ms = Some(started.elapsed().as_millis() as u64);
            }
        }
    }
    if let Some(e) = unread {
        return Err(e);
    }
    let body = if call.stream {
        collector.finish()?
    } else {
        serde_json::from_slice(&raw).map_err(|e| provider(format!("response is not JSON: {e}")))?
    };

    let mut completion = (wire.parse)(&body)?;
    completion.ttft_ms = ttft_ms;
    completion.stream = call.stream;
    completion.provider_request_id = request_id;
    completion.raw = Some(raw);
    Ok(completion)
}

/// Splits a server-sent event stream into the `data` of each event.
#[derive(Default)]
pub(crate) struct Sse {
    /// Bytes of a line not yet ended.
    line: Vec<u8>,
    /// `data:` lines of the event being read.
    data: String,
}

impl Sse {
    /// Take the next bytes of the stream, which may split anywhere, and
    /// return the data of each event they complete.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        for byte in chunk {
            if *byte != b'\n' {
                self.line.push(*byte);
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let line = String::from_utf8_lossy(&line);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.is_empty() {
                // A blank line ends the event.
                let data = std::mem::take(&mut self.data);
                if !data.is_empty() {
                    events.push(data);
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(data.strip_prefix(' ').unwrap_or(data));
            }
            // `event:` repeats the type inside the data; comments start with `:`.
        }
        events
    }
}
