//! The client: one profile, one HTTP connection pool, and the call that sends a request and reads the reply.
//!
//! Every call does the same things whichever API it speaks: build the request body for the profile's API, send it
//! (trying again a few times if the server can't be reached or says it's busy, but never once any of the reply has
//! arrived), read the streamed events as they come, and hand back the whole reply with its timings. A reply whose
//! stream ends before the server said it was finished is an error, not a short reply, so a dropped connection can't
//! pass for a model that stopped talking.

use crate::{
    chat::{self, ChatStream, clip, error_text},
    collect::Collector,
    messages::{self, MessagesStream},
    profile::{Api, Profile, ProfileError},
    responses::{self, ResponsesStream},
    sse::{SseEvent, SseParser},
};
use betty_core::{BoxFuture, Delta, Model, ModelError, Reply, Request};
use serde_json::{Map, Value};
use std::time::{Duration, Instant};

/// Whether the model must call a tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolChoice {
    /// The model decides (the usual way).
    #[default]
    Auto,
    /// The model must call one of the tools, where the server honours it (the profile's `tool_choice`).
    Required,
    /// The model must not call a tool.
    None,
}

/// Settings for one call that the agent loop doesn't use but the conformance checks (and later features, such as
/// plan mode) do.
#[derive(Clone, Debug, Default)]
pub struct CallOptions {
    pub tool_choice: ToolChoice,
    /// Stream or not, overriding the profile.
    pub stream: Option<bool>,
    /// Extra fields merged into the request body last.
    pub extra: Map<String, Value>,
    /// Take the server's word on why the reply stopped. By default a reply exactly as long as the reply limit counts
    /// as cut off even when the server says it finished, because some servers say that; the conformance checks turn
    /// this on to see what the server itself says.
    pub trust_server_stop: bool,
}

/// A model client for one profile.
#[derive(Debug)]
pub struct Client {
    profile: Profile,
    http: reqwest::Client,
    key: Option<String>,
    name: String,
    /// The effort level in use, which starts as the profile's `effort_level` and can be changed during a session.
    effort: std::sync::RwLock<String>,
}

impl Client {
    /// A client for `profile`. Fails when the profile needs an API key that isn't set.
    pub fn new(profile: Profile) -> Result<Client, ProfileError> {
        let key = profile.api_key()?;
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(profile.connect_timeout_s))
            .user_agent(concat!("betty/", env!("CARGO_PKG_VERSION")));
        if profile.is_local() {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|e| ProfileError::Invalid(format!("couldn't set up the HTTP client: {e}")))?;
        let name = if !profile.name.is_empty() {
            profile.name.clone()
        } else if !profile.model.is_empty() {
            format!("{} at {}", profile.model, profile.base_url)
        } else {
            profile.base_url.clone()
        };
        let effort = std::sync::RwLock::new(profile.effort_level.clone());
        Ok(Client {
            profile,
            http,
            key,
            name,
            effort,
        })
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{path}", self.profile.base_url.trim_end_matches('/'))
    }

    fn with_auth(&self, mut rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.profile.api {
            Api::Messages => {
                rb = rb.header("anthropic-version", "2023-06-01");
                if let Some(key) = &self.key {
                    rb = rb.header("x-api-key", key);
                }
            }
            Api::Chat | Api::Responses => {
                if let Some(key) = &self.key {
                    rb = rb.bearer_auth(key);
                }
            }
        }
        for (k, v) in &self.profile.headers {
            rb = rb.header(k, v);
        }
        rb
    }

    /// The models the server says it has (`GET {base_url}/models`).
    pub async fn models(&self) -> Result<Vec<String>, ModelError> {
        let resp = self
            .with_auth(self.http.get(self.url("models")))
            .send()
            .await
            .map_err(|e| ModelError::Unreachable(describe(&e)))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| ModelError::Unreachable(describe(&e)))?;
        if !status.is_success() {
            return Err(server_error(status.as_u16(), &text));
        }
        let v: Value =
            serde_json::from_str(&text).map_err(|e| ModelError::BadReply(format!("{e}: {}", clip(&text))))?;
        let list = v
            .get("data")
            .or_else(|| v.get("models"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(list
            .iter()
            .filter_map(|m| {
                m.get("id")
                    .or_else(|| m.get("name"))
                    .or_else(|| m.get("model"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect())
    }

    /// The request body a call would send. Useful for seeing exactly what goes to a server.
    pub fn request_body(&self, req: &Request<'_>, opts: &CallOptions) -> Value {
        let stream = opts.stream.unwrap_or(self.profile.stream);
        // The effort level can change during a session; the body builders read it from the profile.
        let level = self.effort.read().map(|e| e.clone()).unwrap_or_default();
        let changed;
        let profile = if level == self.profile.effort_level {
            &self.profile
        } else {
            changed = Profile {
                effort_level: level,
                ..self.profile.clone()
            };
            &changed
        };
        match profile.api {
            Api::Chat => chat::body(profile, req, opts, stream),
            Api::Messages => messages::body(profile, req, opts, stream),
            Api::Responses => responses::body(profile, req, opts, stream),
        }
    }

    /// One model call.
    pub async fn call(
        &self,
        req: Request<'_>,
        opts: &CallOptions,
        on_delta: &(dyn Fn(Delta) + Send + Sync),
    ) -> Result<Reply, ModelError> {
        let path = match self.profile.api {
            Api::Chat => "chat/completions",
            Api::Messages => "messages",
            Api::Responses => "responses",
        };
        let body = self.request_body(&req, opts);
        let started = Instant::now();
        let mut resp = match self.send(path, &body).await {
            Ok(r) => r,
            Err(e) => return cut_off_call(&e, req.max_tokens, started).ok_or(e),
        };
        let mut col = Collector::new(&self.profile, &req, opts.trust_server_stop, started, on_delta);

        let is_stream = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("text/event-stream"));
        if !is_stream {
            let text = self.read_all(&mut resp).await?;
            let v: Value = serde_json::from_str(&text)
                .map_err(|e| ModelError::BadReply(format!("the reply wasn't JSON ({e}): {}", clip(&text))))?;
            match self.profile.api {
                Api::Chat => chat::whole(&v, &mut col)?,
                Api::Messages => messages::whole(&v, &mut col)?,
                Api::Responses => responses::whole(&v, &self.profile, &mut col)?,
            }
            return Ok(col.finish(req.tools));
        }

        let mut stream = match self.profile.api {
            Api::Chat => Stream::Chat(ChatStream::default()),
            Api::Messages => Stream::Messages(MessagesStream::default()),
            Api::Responses => Stream::Responses(ResponsesStream::new(&self.profile)),
        };
        let mut parser = SseParser::new();
        let idle = Duration::from_secs(self.profile.idle_timeout_s);
        loop {
            let chunk = match tokio::time::timeout(idle, resp.chunk()).await {
                Err(_) => {
                    return Err(ModelError::Unreachable(format!(
                        "the server sent nothing for {} seconds partway through the reply",
                        idle.as_secs()
                    )));
                }
                Ok(Err(e)) => {
                    return Err(ModelError::Unreachable(format!(
                        "the reply broke off: {}",
                        describe(&e)
                    )));
                }
                Ok(Ok(None)) => break,
                Ok(Ok(Some(bytes))) => bytes,
            };
            for ev in parser.push(&chunk) {
                stream.event(&ev, &mut col)?;
            }
        }
        if let Some(ev) = parser.finish() {
            stream.event(&ev, &mut col)?;
        }
        if !stream.complete() {
            return Err(ModelError::Unreachable(
                "the connection closed before the server finished the reply".into(),
            ));
        }
        stream.end(&mut col);
        Ok(col.finish(req.tools))
    }

    /// Send the request, trying again while the server can't be reached or is busy.
    async fn send(&self, path: &str, body: &Value) -> Result<reqwest::Response, ModelError> {
        let url = self.url(path);
        let mut attempt = 0;
        loop {
            let rb = self
                .with_auth(self.http.post(&url))
                .header(reqwest::header::ACCEPT, "text/event-stream, application/json")
                .json(body);
            let wait = match rb.send().await {
                Err(e) => {
                    if attempt >= self.profile.retries {
                        return Err(ModelError::Unreachable(format!("{url}: {}", describe(&e))));
                    }
                    backoff(attempt)
                }
                Ok(resp) if resp.status().is_success() => return Ok(resp),
                Ok(mut resp) => {
                    let status = resp.status().as_u16();
                    let busy = matches!(status, 429 | 502 | 503 | 504);
                    if !busy || attempt >= self.profile.retries {
                        let text = self.read_all(&mut resp).await.unwrap_or_default();
                        return Err(server_error(status, &text));
                    }
                    resp.headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|s| Duration::from_secs(s.min(30)))
                        .unwrap_or_else(|| backoff(attempt))
                }
            };
            attempt += 1;
            tokio::time::sleep(wait).await;
        }
    }

    async fn read_all(&self, resp: &mut reqwest::Response) -> Result<String, ModelError> {
        let idle = Duration::from_secs(self.profile.idle_timeout_s);
        let mut bytes = Vec::new();
        loop {
            match tokio::time::timeout(idle, resp.chunk()).await {
                Err(_) => return Err(ModelError::Unreachable("the server stopped sending its reply".into())),
                Ok(Err(e)) => return Err(ModelError::Unreachable(describe(&e))),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(b))) => bytes.extend_from_slice(&b),
            }
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

impl Model for Client {
    fn name(&self) -> &str {
        &self.name
    }

    fn complete<'a>(
        &'a self,
        req: Request<'a>,
        on_delta: &'a (dyn Fn(Delta) + Send + Sync),
    ) -> BoxFuture<'a, Result<Reply, ModelError>> {
        Box::pin(async move { self.call(req, &CallOptions::default(), on_delta).await })
    }

    fn efforts(&self) -> Vec<String> {
        self.profile.effort_names()
    }

    fn effort(&self) -> Option<String> {
        self.effort.read().ok().map(|e| e.clone()).filter(|e| !e.is_empty())
    }

    fn set_effort(&self, level: &str) -> Result<(), String> {
        if !level.is_empty() && !self.profile.effort.contains_key(level) {
            let names = self.profile.effort_names();
            return Err(if names.is_empty() {
                "this model's profile has no effort levels (add an [effort] table to it; see docs/models.md)".into()
            } else {
                format!(
                    "there is no effort level {level:?}; this model's are {}",
                    names.join(", ")
                )
            });
        }
        if let Ok(mut e) = self.effort.write() {
            *e = level.to_string();
        }
        Ok(())
    }
}

enum Stream {
    Chat(ChatStream),
    Messages(MessagesStream),
    Responses(ResponsesStream),
}

impl Stream {
    fn event(&mut self, ev: &SseEvent, col: &mut Collector<'_>) -> Result<(), ModelError> {
        match self {
            Stream::Chat(s) => s.event(ev, col),
            Stream::Messages(s) => s.event(ev, col),
            Stream::Responses(s) => s.event(ev, col),
        }
    }

    fn complete(&self) -> bool {
        match self {
            Stream::Chat(s) => s.complete(),
            Stream::Messages(s) => s.complete(),
            Stream::Responses(s) => s.complete(),
        }
    }

    fn end(self, col: &mut Collector<'_>) {
        match self {
            Stream::Chat(_) => {}
            Stream::Messages(s) => s.end(col),
            Stream::Responses(s) => s.end(col),
        }
    }
}

/// Ollama answers a reply that ran into the reply limit partway through a tool call with an HTTP 500 error
/// ("invalid tool call arguments for \"write\": unexpected end of JSON input") instead of handing back what was
/// written. What the model wrote is lost either way, but the loop can still tell the model plainly that it ran out of
/// room, which it can act on, rather than stopping the turn with a server error. So that error becomes a cut-off
/// reply holding an unfinished call to the named tool.
fn cut_off_call(e: &ModelError, max_tokens: Option<u32>, started: Instant) -> Option<Reply> {
    let ModelError::Server {
        status: Some(500),
        message,
    } = e
    else {
        return None;
    };
    let rest = message.split("invalid tool call arguments for ").nth(1)?;
    if !(rest.contains("unexpected end of JSON") || rest.contains("unexpected EOF")) {
        return None;
    }
    let name = rest.trim_start().strip_prefix('"')?.split('"').next()?;
    if name.is_empty() {
        return None;
    }
    let total = started.elapsed().as_secs_f64();
    Some(Reply {
        calls: vec![betty_core::ToolCall::from_raw("", name, "{")],
        stop: betty_core::Stop::Length,
        usage: betty_core::Usage {
            completion_tokens: max_tokens.map(u64::from).unwrap_or(0),
            first_token_s: total,
            total_s: total,
            ..betty_core::Usage::default()
        },
        ..Reply::default()
    })
}

/// 1, 2, 4 ... seconds, at most 8.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.min(3))
}

fn server_error(status: u16, body: &str) -> ModelError {
    let message = match serde_json::from_str::<Value>(body) {
        Ok(v) => match v.get("error") {
            Some(e) => error_text(e),
            None => v
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| clip(body)),
        },
        Err(_) if body.trim().is_empty() => "(no details given)".into(),
        Err(_) => clip(body.trim()),
    };
    ModelError::Server {
        status: Some(status),
        message,
    }
}

/// A connection error in plain words, with its underlying cause (reqwest's own message alone is often just "error
/// sending request").
fn describe(e: &reqwest::Error) -> String {
    use std::error::Error;
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let more = s.to_string();
        if !text.contains(&more) {
            text.push_str(": ");
            text.push_str(&more);
        }
        source = s.source();
    }
    text
}
