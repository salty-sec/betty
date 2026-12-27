//! The client: one profile, one HTTP connection pool, and the call that sends a request and reads the reply.
//!
//! Every call does the same things whichever API it speaks: build the request body for the profile's API, send it
//! (trying again a few times if the server can't be reached or says it's busy, but never once any of the reply has
//! arrived), read the streamed events as they come, and hand back the whole reply with its timings. A reply whose
//! stream ends before the server said it was finished is an error, not a short reply, so a dropped connection can't
//! pass for a model that stopped talking.
//!
//! When the profile has a `[server]` table (see [`crate::server`]), the client also owns a [`ServerKeeper`]. A request
//! that can't reach the server then waits for the keeper to bring it back (restarting a server Betty started, or
//! waiting a little for one it didn't) and is sent again, still only when nothing of its reply had arrived.

use crate::{
    chat::{self, ChatStream, clip, error_text},
    collect::Collector,
    messages::{self, MessagesStream},
    profile::{Api, Profile, ProfileError},
    responses::{self, ResponsesStream},
    server::{Notify, Recovery, ServerKeeper},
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

/// How many times one request may wait for the server to come back. A request that makes the server crash every time
/// (one too big for its memory, say) would otherwise restart it forever.
const MAX_RECOVERIES: u32 = 2;

/// The most a reply that isn't streamed (or an error's body) may hold before it is refused, so a server that never
/// stops sending can't fill the memory.
const MAX_WHOLE_REPLY: usize = 64 * 1024 * 1024;

/// A model client for one profile.
pub struct Client {
    profile: Profile,
    http: reqwest::Client,
    key: Option<String>,
    /// The profile's extra headers, with `${NAME}` replaced by the environment variable.
    headers: Vec<(String, String)>,
    name: String,
    /// The effort level in use, which starts as the profile's `effort_level` and can be changed during a session.
    effort: std::sync::RwLock<String>,
    /// Looks after the server, when the profile has an allowed `[server]` table.
    server: Option<ServerKeeper>,
}

/// Written by hand so that the API key and the headers' values (which may hold a key too) never show up in a debug
/// print or a log.
impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("Client")
            .field("name", &self.name)
            .field("api", &self.profile.api)
            .field("base_url", &self.profile.base_url)
            .field("model", &self.profile.model)
            .field("key", &self.key.as_ref().map(|_| "(hidden)"))
            .field("headers", &header_names)
            .field("server", &self.server.is_some())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client for `profile`. Fails when the profile needs an API key that isn't set, or a header names an
    /// environment variable that isn't set.
    pub fn new(profile: Profile) -> Result<Client, ProfileError> {
        let key = profile.api_key()?;
        let headers = profile
            .headers
            .iter()
            .map(|(k, v)| expand_env(v).map(|v| (k.clone(), v)))
            .collect::<Result<Vec<_>, String>>()
            .map_err(|var| {
                ProfileError::Invalid(format!(
                    "the profile {:?} has a header that uses the environment variable {var}, and it isn't set",
                    profile.name
                ))
            })?;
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
        let server = ServerKeeper::new(
            &profile,
            http.clone(),
            auth_headers(profile.api, key.as_deref(), &headers),
        );
        Ok(Client {
            profile,
            http,
            key,
            headers,
            name,
            effort,
            server,
        })
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// The keeper of the model server, when the profile has a `[server]` table that may run (see
    /// [`Profile::server_allowed`]; [`Profile::server_blocked`] says why one was left out).
    pub fn server(&self) -> Option<&ServerKeeper> {
        self.server.as_ref()
    }

    /// Send the server keeper's messages ("the model server stopped; restarting it") to `notify`. Does nothing for a
    /// profile without a server keeper.
    pub fn with_notices(self, notify: Notify) -> Client {
        if let Some(keeper) = &self.server {
            keeper.set_notices(notify);
        }
        self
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
        for (k, v) in &self.headers {
            rb = rb.header(k, v);
        }
        rb
    }

    fn idle(&self) -> Duration {
        Duration::from_secs(self.profile.idle_timeout_s)
    }

    /// Send a request, giving up when the server doesn't answer within the idle limit. A server can accept the
    /// connection and then say nothing at all, and without a limit here the call would wait forever.
    async fn send_once(&self, rb: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
        let idle = self.idle();
        match tokio::time::timeout(idle, rb.send()).await {
            Err(_) => Err(format!(
                "the server accepted the connection but didn't answer within {} seconds",
                idle.as_secs()
            )),
            Ok(Err(e)) => Err(describe(&e)),
            Ok(Ok(resp)) => Ok(resp),
        }
    }

    /// The models the server says it has (`GET {base_url}/models`).
    pub async fn models(&self) -> Result<Vec<String>, ModelError> {
        let mut resp = self
            .send_once(self.with_auth(self.http.get(self.url("models"))))
            .await
            .map_err(ModelError::Unreachable)?;
        let status = resp.status();
        let text = self.read_all(&mut resp).await?;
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

    /// One model call. When the server goes away partway through its reply and the server keeper brings it back, the
    /// request is sent again and the reply begins afresh: what `on_delta` was given until then has no place in it.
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
        let mut recoveries = 0;
        loop {
            let started = Instant::now();
            let resp = match self.send(path, &body, &mut recoveries).await {
                Ok(r) => r,
                Err(e) => return cut_off_call(&e, req.max_tokens, started).ok_or(e),
            };
            let broke = match self.read_reply(resp, &req, opts, started, on_delta).await {
                Err(ModelError::Unreachable(why)) => why,
                done => return done,
            };
            let mut hint = String::new();
            // A server on its way out may still answer for a moment.
            if self.server.as_ref().is_some_and(|k| k.config().restart) {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            match self.recover(&mut recoveries, false, &mut hint).await {
                Ok(true) => {}
                Ok(false) => return Err(with_note(ModelError::Unreachable(broke), &hint)),
                Err(why) => return Err(ModelError::Unreachable(format!("{broke}. {why}"))),
            }
        }
    }

    async fn read_reply(
        &self,
        mut resp: reqwest::Response,
        req: &Request<'_>,
        opts: &CallOptions,
        started: Instant,
        on_delta: &(dyn Fn(Delta) + Send + Sync),
    ) -> Result<Reply, ModelError> {
        let mut col = Collector::new(&self.profile, req, opts.trust_server_stop, started, on_delta);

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
        let idle = self.idle();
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
            for ev in parser.try_push(&chunk).map_err(ModelError::BadReply)? {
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

    /// Send the request, trying again while the server can't be reached or is busy, and, when the server keeper looks
    /// after this server, waiting for it to come back.
    async fn send(&self, path: &str, body: &Value, recoveries: &mut u32) -> Result<reqwest::Response, ModelError> {
        let url = self.url(path);
        let mut attempt = 0;
        // What the keeper said the person can do, when it had nothing to wait for; added to the final error.
        let mut hint = String::new();
        loop {
            let rb = self
                .with_auth(self.http.post(&url))
                .header(reqwest::header::ACCEPT, "text/event-stream, application/json")
                .json(body);
            // Nothing of the reply has arrived before the headers, so trying again can't repeat anything seen.
            let wait = match self.send_once(rb).await {
                Err(e) => {
                    let back = self
                        .recover(recoveries, false, &mut hint)
                        .await
                        .map_err(|why| ModelError::Unreachable(format!("{url}: {e}. {why}")))?;
                    if back {
                        attempt = 0;
                        continue;
                    }
                    if attempt >= self.profile.retries {
                        return Err(with_note(ModelError::Unreachable(format!("{url}: {e}")), &hint));
                    }
                    backoff(attempt)
                }
                Ok(resp) if resp.status().is_success() => {
                    if let Some(keeper) = &self.server {
                        keeper.mark_seen();
                    }
                    return Ok(resp);
                }
                Ok(mut resp) => {
                    let status = resp.status().as_u16();
                    let busy = matches!(status, 429 | 502 | 503 | 504);
                    if !busy || attempt >= self.profile.retries {
                        let text = self.read_all(&mut resp).await.unwrap_or_default();
                        // A server that is still loading its model answers 503 to everything; if the keeper can
                        // wait for it to be ready, do that rather than fail.
                        if status == 503 {
                            let back = self
                                .recover(recoveries, true, &mut hint)
                                .await
                                .map_err(|why| with_note(server_error(status, &text), &why))?;
                            if back {
                                attempt = 0;
                                continue;
                            }
                        }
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

    /// After a request couldn't reach the server (or, with `answered`, the server said 503, not ready): when the
    /// keeper looks after it and it is down, wait for it to come back. `Ok(true)` means it is back and the request
    /// should be sent again. `Ok(false)` means there was nothing to wait for (no keeper, the server looks fine, or
    /// nobody has started it and Betty may not start it by itself, in which case `hint` says what the person can
    /// do), so the usual retries go on. An error says why the server didn't come back, or that this request has
    /// already waited [`MAX_RECOVERIES`] times (`recoveries` counts them, those partway through a reply included).
    async fn recover(&self, recoveries: &mut u32, answered: bool, hint: &mut String) -> Result<bool, String> {
        let Some(keeper) = &self.server else {
            return Ok(false);
        };
        if !keeper.looks_down().await {
            return Ok(false);
        }
        if *recoveries >= MAX_RECOVERIES {
            return Err(format!(
                "The model server went away {MAX_RECOVERIES} times while this request was being sent, so it wasn't \
                 sent again; the request itself may be what stops the server (one too large for its memory, for \
                 example). Its log is {}.",
                keeper.log_path().display()
            ));
        }
        match keeper.recover(answered).await? {
            Recovery::Back => {
                *recoveries += 1;
                Ok(true)
            }
            Recovery::Nothing(note) => {
                *hint = note;
                Ok(false)
            }
        }
    }

    /// Read a whole reply that isn't streamed, up to [`MAX_WHOLE_REPLY`].
    async fn read_all(&self, resp: &mut reqwest::Response) -> Result<String, ModelError> {
        let idle = self.idle();
        let mut bytes = Vec::new();
        loop {
            match tokio::time::timeout(idle, resp.chunk()).await {
                Err(_) => return Err(ModelError::Unreachable("the server stopped sending its reply".into())),
                Ok(Err(e)) => return Err(ModelError::Unreachable(describe(&e))),
                Ok(Ok(None)) => break,
                Ok(Ok(Some(b))) => {
                    if bytes.len() + b.len() > MAX_WHOLE_REPLY {
                        return Err(ModelError::BadReply(format!(
                            "the reply was larger than {} MB, which is far more than any model's answer, so it was \
                             refused",
                            MAX_WHOLE_REPLY / (1024 * 1024)
                        )));
                    }
                    bytes.extend_from_slice(&b);
                }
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

    fn keeps_thinking(&self) -> bool {
        self.profile.keeps_thinking()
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

/// A header's value with each `${NAME}` replaced by the environment variable `NAME`. Fails with the variable's name
/// when it isn't set, so a request never goes out with a key missing from its header. Anything else, including a `$`
/// not followed by `{`, is kept as written.
pub(crate) fn expand_env(value: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let name = &after[..end];
        match std::env::var(name) {
            Ok(v) if !name.is_empty() => out.push_str(&v),
            _ => return Err(name.to_string()),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// An error with a sentence added saying what was tried about it (or the error as it is, for an empty note).
fn with_note(e: ModelError, note: &str) -> ModelError {
    if note.is_empty() {
        return e;
    }
    match e {
        ModelError::Server { status, message } => ModelError::Server {
            status,
            message: format!("{message}. {note}"),
        },
        ModelError::Unreachable(m) => ModelError::Unreachable(format!("{m}. {note}")),
        ModelError::BadReply(m) => ModelError::BadReply(format!("{m}. {note}")),
    }
}

/// The headers that authenticate a request to the server, for the server keeper's health checks.
fn auth_headers(api: Api, key: Option<&str>, extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    match api {
        Api::Messages => {
            out.push(("anthropic-version".to_string(), "2023-06-01".to_string()));
            if let Some(key) = key {
                out.push(("x-api-key".to_string(), key.to_string()));
            }
        }
        Api::Chat | Api::Responses => {
            if let Some(key) = key {
                out.push(("authorization".to_string(), format!("Bearer {key}")));
            }
        }
    }
    out.extend(extra.iter().cloned());
    out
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
