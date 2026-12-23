//! The MCP client: tools from MCP servers.
//!
//! For each server in the settings, Betty connects, asks for its tools once at the start, and adds them to the
//! model's list after its own, so the list stays the same for the whole session and the server's cached prefix keeps
//! matching. A server that can't be reached is reported and left out; the session goes on without it.
//!
//! Every MCP tool counts as one that changes things, and so asks before it runs in the default mode, unless the
//! server marks it as only reading (`readOnlyHint`). The model reads a tool's description and results as
//! information, never as instructions: what a server returns is data, like a web page.
//!
//! A server may make requests of Betty too: `ping`, which is answered at once, and `roots/list`, which a program
//! Betty started is answered with the project folder (a `file://` address), so a server that limits itself to its
//! client's roots works in the project. A server reached over HTTP is answered with no roots, since it doesn't run
//! on this computer and the folder's path would tell it nothing useful.
//!
//! A call that is given up on (it ran too long, or the person stopped it) is cancelled at the server with
//! `notifications/cancelled`, so the server can stop the work.

use crate::{Line, LineReader, MAX_MESSAGE, PROTOCOL_VERSION, SUPPORTED_VERSIONS};
use betty_core::{BoxFuture, Image, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use betty_models::sse::SseParser;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::{Child, ChildStdin},
    sync::{Mutex as AsyncMutex, oneshot},
};

/// How to reach one server.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServerConfig {
    /// A program to start, for stdio. Empty for HTTP.
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// An address, for HTTP. Empty for stdio.
    pub url: String,
    pub headers: BTreeMap<String, String>,
    /// How long it may take to be ready, when that is more than the usual thirty seconds: the first time a package is
    /// used, it has to be downloaded.
    pub first_wait: Option<Duration>,
}

/// A tool as a server describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct McpToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
    pub open_world: bool,
}

/// How long to wait for a server's answer to anything but a tool call, and for a notification to go out.
const SETUP_WAIT: Duration = Duration::from_secs(30);

/// How many of a server's last lines on standard error are kept, for explaining a failure.
const STDERR_KEPT: usize = 20;

/// The longest line of a server's standard error that is read; a longer one is skipped, with a note.
const STDERR_LINE_MAX: usize = 64 * 1024;

/// How much of one standard error line is kept for a message.
const STDERR_LINE_SHOWN: usize = 500;

/// The most of an HTTP server's error answer that is read, and how much of it is shown.
const ERROR_BODY_MAX: usize = 64 * 1024;
const ERROR_BODY_SHOWN: usize = 500;

/// The picture types the model APIs take. Anything else a server sends is replaced by a short note.
const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The longest tool name the model APIs take.
const MAX_TOOL_NAME: usize = 64;

/// What the server said about itself when it answered `initialize`.
#[derive(Debug, Default)]
struct ServerInfo {
    server: String,
    instructions: String,
    version: String,
    /// Things worth telling the person, such as a protocol version Betty doesn't know.
    notes: Vec<String>,
}

/// A connection to one MCP server.
pub struct McpClient {
    pub name: String,
    conn: Conn,
    ids: Arc<AtomicU64>,
    info: OnceLock<ServerInfo>,
    /// The program, for stdio. It is stopped when the client goes, which also ends the reader of its output.
    _child: Option<Mutex<Child>>,
}

/// The parts of a connection that are shared with tasks that outlive one request: the reader of a server's output,
/// and the notice that cancels a request that was given up on.
#[derive(Clone)]
enum Conn {
    Stdio(Arc<StdioConn>),
    Http(Arc<HttpConn>),
}

struct StdioConn {
    stdin: AsyncMutex<ChildStdin>,
    pending: Mutex<Pending>,
    /// The server's last lines on standard error, for explaining a failure.
    stderr: Mutex<VecDeque<String>>,
    /// The size of the last message from the server that was too long to read, or 0.
    dropped: AtomicUsize,
    /// The answer to `roots/list`.
    roots: Value,
}

/// Requests waiting for their answers. Once the server's output has ended, `closed` is set and nobody waits again.
#[derive(Default)]
struct Pending {
    waiting: HashMap<u64, oneshot::Sender<Value>>,
    closed: bool,
}

struct HttpConn {
    http: reqwest::Client,
    url: String,
    /// The address as shown in messages: its scheme, host and port only, since some services carry a secret key in
    /// the path or the query, and messages end up on screens and in logs.
    shown: String,
    headers: BTreeMap<String, String>,
    session: Mutex<Option<String>>,
    version: Mutex<String>,
    /// Held while a session that the server forgot is set up again, so concurrent requests set it up only once.
    renewing: AsyncMutex<()>,
    ids: Arc<AtomicU64>,
}

impl McpClient {
    /// Start a server program and connect to it over its standard input and output.
    pub async fn connect_stdio(name: &str, config: &ServerConfig, cwd: &Path) -> Result<Arc<McpClient>, String> {
        let mut cmd = tokio::process::Command::new(&config.command);
        cmd.args(&config.args)
            .envs(&config.env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("couldn't start `{}`: {e}", config.command))?;
        let stdin = child.stdin.take().ok_or("no standard input")?;
        let stdout = child.stdout.take().ok_or("no standard output")?;
        let stderr_pipe = child.stderr.take();
        let conn = Arc::new(StdioConn {
            stdin: AsyncMutex::new(stdin),
            pending: Mutex::default(),
            stderr: Mutex::default(),
            dropped: AtomicUsize::new(0),
            roots: project_roots(cwd),
        });

        // Keep the last lines of standard error, and keep reading it: a server whose error pipe fills up stops.
        let stderr_task = stderr_pipe.map(|err| {
            let conn = conn.clone();
            tokio::spawn(async move {
                let mut lines = LineReader::new(BufReader::new(err), STDERR_LINE_MAX);
                while let Ok(Some(line)) = lines.next().await {
                    let line = match line {
                        Line::Text(t) => cut_chars(&t, STDERR_LINE_SHOWN),
                        Line::TooLong(n) => format!("(a line of {n} bytes, too long to keep)"),
                    };
                    conn.note(line);
                }
            })
        });

        // Read the server's messages: answers go to whoever is waiting; the server's own requests are answered.
        let reader = conn.clone();
        tokio::spawn(async move {
            let mut lines = LineReader::new(BufReader::new(stdout), MAX_MESSAGE);
            loop {
                let line = match lines.next().await {
                    Ok(Some(Line::Text(t))) => t,
                    Ok(Some(Line::TooLong(n))) => {
                        reader.dropped.store(n, Ordering::Relaxed);
                        continue;
                    }
                    Ok(None) | Err(_) => break,
                };
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let is_answer = msg.get("result").is_some() || msg.get("error").is_some();
                if is_answer {
                    if let Some(id) = msg.get("id").and_then(Value::as_u64)
                        && let Some(tx) = reader.pending.lock().ok().and_then(|mut p| p.waiting.remove(&id))
                    {
                        let _ = tx.send(msg);
                    }
                } else if msg.get("id").is_some() && msg.get("method").is_some() {
                    // Written from its own task, so a server that is slow to read can't hold up its answers.
                    let reply = answer_server_request(&msg, &reader.roots);
                    let writer = reader.clone();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(SETUP_WAIT, writer.write(&reply)).await;
                    });
                }
            }
            // Give standard error a moment to catch up, so the reason for stopping is there to quote.
            if let Some(task) = stderr_task {
                let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
            }
            // The server has gone: everyone still waiting hears so, and later requests fail at once.
            reader.close();
        });

        let ids = Arc::new(AtomicU64::new(1));
        let client = Arc::new(McpClient {
            name: name.to_string(),
            conn: Conn::Stdio(conn),
            ids,
            info: OnceLock::new(),
            _child: Some(Mutex::new(child)),
        });
        client.initialize(config.first_wait.unwrap_or(SETUP_WAIT)).await?;
        Ok(client)
    }

    /// Connect to a server over HTTP.
    ///
    /// The HTTP client has no read timeout of its own: every exchange has its own deadline (the tool call's, or
    /// `SETUP_WAIT`), and a read timeout would cut off a long tool call whose event stream is quiet meanwhile.
    pub async fn connect_http(name: &str, config: &ServerConfig) -> Result<Arc<McpClient>, String> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("betty/", env!("CARGO_PKG_VERSION")));
        // A server on this computer is reached directly, never through a proxy that can't see it.
        if is_local_url(&config.url) {
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|e| e.without_url().to_string())?;
        let ids = Arc::new(AtomicU64::new(1));
        let client = Arc::new(McpClient {
            name: name.to_string(),
            conn: Conn::Http(Arc::new(HttpConn {
                http,
                url: config.url.clone(),
                shown: shown_url(&config.url),
                headers: config.headers.clone(),
                session: Mutex::new(None),
                version: Mutex::new(PROTOCOL_VERSION.to_string()),
                renewing: AsyncMutex::new(()),
                ids: ids.clone(),
            })),
            ids,
            info: OnceLock::new(),
            _child: None,
        });
        client.initialize(config.first_wait.unwrap_or(SETUP_WAIT)).await?;
        Ok(client)
    }

    /// What the server calls itself, from its answer to `initialize`.
    pub fn server(&self) -> &str {
        self.info.get().map(|i| i.server.as_str()).unwrap_or("")
    }

    /// Instructions the server gave for using its tools, if any.
    pub fn instructions(&self) -> &str {
        self.info.get().map(|i| i.instructions.as_str()).unwrap_or("")
    }

    /// The protocol version the server answered with.
    pub fn protocol_version(&self) -> &str {
        self.info.get().map(|i| i.version.as_str()).unwrap_or("")
    }

    /// End the connection: an HTTP session is closed at the server (when it gave one), so it can let go of it. A
    /// program is stopped when the client goes in any case. Best effort; nothing waits longer than a few seconds.
    pub async fn close(&self) {
        if let Conn::Http(h) = &self.conn {
            h.close().await;
        }
    }

    async fn initialize(&self, wait: Duration) -> Result<(), String> {
        let roots = matches!(self.conn, Conn::Stdio(_));
        let result = self.request("initialize", init_params(roots), wait).await?;
        let mut info = ServerInfo {
            server: str_at(&result, "/serverInfo/name"),
            instructions: str_at(&result, "/instructions"),
            version: str_at(&result, "/protocolVersion"),
            notes: Vec::new(),
        };
        if let Some(note) = version_note(&info.version) {
            info.notes.push(note);
        }
        if let Conn::Http(h) = &self.conn
            && !info.version.is_empty()
            && let Ok(mut have) = h.version.lock()
        {
            // Even a version Betty doesn't know is sent back, as the server is most likely to accept its own.
            *have = info.version.clone();
        }
        let _ = self.info.set(info);
        self.conn
            .notify("notifications/initialized", json!({}))
            .await
            .map_err(|e| format!("it didn't take the notice that setup was done: {e}"))?;
        Ok(())
    }

    /// Every tool the server offers.
    pub async fn list_tools(&self) -> Result<Vec<McpToolDef>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let result = self.request("tools/list", params, SETUP_WAIT).await?;
            for t in result.get("tools").and_then(Value::as_array).into_iter().flatten() {
                let Some(name) = t.get("name").and_then(Value::as_str) else {
                    continue;
                };
                let hint = |k: &str| t.pointer(&format!("/annotations/{k}")).and_then(Value::as_bool);
                out.push(McpToolDef {
                    name: name.to_string(),
                    description: t
                        .get("description")
                        .and_then(Value::as_str)
                        .or_else(|| t.get("title").and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string(),
                    input_schema: t
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                    read_only: hint("readOnlyHint").unwrap_or(false),
                    open_world: hint("openWorldHint").unwrap_or(false),
                });
            }
            cursor = result.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Call one of the server's tools.
    pub async fn call_tool(&self, name: &str, args: &Value, wait: Duration) -> ToolOutput {
        let result = match self
            .request("tools/call", json!({"name": name, "arguments": args}), wait)
            .await
        {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("The {} server couldn't run {name}: {e}", self.name)),
        };
        tool_output(&result)
    }

    /// Send a request and wait for its answer.
    ///
    /// When the wait runs out, or the caller stops waiting (the future is dropped, as when the person stops a turn
    /// or an outer deadline fires first), the request is forgotten and the server is told to stop it, so its work
    /// doesn't go on for nothing.
    async fn request(&self, method: &str, params: Value, wait: Duration) -> Result<Value, String> {
        let id = self.ids.fetch_add(1, Ordering::SeqCst);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        // The specification forbids cancelling initialize.
        let mut guard = InFlight {
            id,
            conn: self.conn.clone(),
            cancel: method != "initialize",
            reason: "the client stopped waiting",
        };
        let reply = match tokio::time::timeout(wait, self.conn.exchange(id, &msg)).await {
            Ok(Ok(v)) => {
                guard.cancel = false;
                v
            }
            Ok(Err(e)) => {
                guard.cancel = false;
                return Err(e);
            }
            Err(_) => {
                guard.reason = "timed out";
                let mut why = format!("no answer within {} seconds", wait.as_secs_f64().round());
                if let Conn::Stdio(s) = &self.conn {
                    let n = s.dropped.load(Ordering::Relaxed);
                    if n > 0 {
                        why.push_str(&format!(
                            " (the server sent a message of {n} bytes, too long to read, which may have been the \
                             answer)"
                        ));
                    }
                }
                return Err(why);
            }
        };
        if let Some(err) = reply.get("error") {
            let message = err.get("message").and_then(Value::as_str).unwrap_or("an error");
            return Err(format!(
                "the server answered with an error: {}",
                cut_chars(message, 2_000)
            ));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// The parameters of `initialize`. Roots are offered only to a program on this computer; see the module's notes.
fn init_params(roots: bool) -> Value {
    let capabilities = if roots {
        json!({"roots": {"listChanged": false}})
    } else {
        json!({})
    };
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": capabilities,
        "clientInfo": {"name": "betty", "version": env!("CARGO_PKG_VERSION")}
    })
}

/// A note for the person when a server answered in a protocol version Betty doesn't know.
fn version_note(version: &str) -> Option<String> {
    if SUPPORTED_VERSIONS.contains(&version) {
        return None;
    }
    Some(format!(
        "it answered in MCP version {:?}, which Betty doesn't know, so Betty goes on as best it can",
        cut_chars(version, 40)
    ))
}

fn str_at(v: &Value, pointer: &str) -> String {
    v.pointer(pointer).and_then(Value::as_str).unwrap_or("").to_string()
}

/// A request on its way. Dropped before its answer came (a timeout, or a caller that stopped waiting), it forgets
/// the request and tells the server to stop it.
struct InFlight {
    id: u64,
    conn: Conn,
    cancel: bool,
    reason: &'static str,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if let Conn::Stdio(s) = &self.conn {
            s.forget(self.id);
        }
        if !self.cancel {
            return;
        }
        // Drop can't wait, so the notice goes out from its own task; with no runtime left, there is nobody to tell.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (conn, id, reason) = (self.conn.clone(), self.id, self.reason);
        rt.spawn(async move {
            let _ = conn
                .notify("notifications/cancelled", json!({"requestId": id, "reason": reason}))
                .await;
        });
    }
}

impl Conn {
    /// Send one request and wait for the message that answers it (an error answer included).
    async fn exchange(&self, id: u64, msg: &Value) -> Result<Value, String> {
        match self {
            Conn::Stdio(s) => {
                let rx = s.register(id)?;
                s.write(msg).await?;
                rx.await.map_err(|_| s.stopped())
            }
            Conn::Http(h) => h
                .post(msg, true)
                .await?
                .ok_or_else(|| "the server gave no answer".into()),
        }
    }

    /// Send a notification, waiting at most [`SETUP_WAIT`] for it to be taken.
    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let send = async {
            match self {
                Conn::Stdio(s) => s.write(&msg).await,
                Conn::Http(h) => h.post(&msg, false).await.map(|_| ()),
            }
        };
        tokio::time::timeout(SETUP_WAIT, send)
            .await
            .map_err(|_| format!("it wasn't taken within {} seconds", SETUP_WAIT.as_secs()))?
    }
}

impl StdioConn {
    /// Wait for the answer to request `id`. Fails at once when the server has already stopped.
    fn register(&self, id: u64) -> Result<oneshot::Receiver<Value>, String> {
        let (tx, rx) = oneshot::channel();
        let mut p = self.pending.lock().map_err(|_| "the connection broke".to_string())?;
        if p.closed {
            drop(p);
            return Err(self.stopped());
        }
        p.waiting.insert(id, tx);
        Ok(rx)
    }

    fn forget(&self, id: u64) {
        if let Ok(mut p) = self.pending.lock() {
            p.waiting.remove(&id);
        }
    }

    /// The server's output ended: wake everyone waiting (their answers will never come) and turn later requests away.
    fn close(&self) {
        if let Ok(mut p) = self.pending.lock() {
            p.closed = true;
            p.waiting.clear();
        }
    }

    fn is_closed(&self) -> bool {
        self.pending.lock().map(|p| p.closed).unwrap_or(true)
    }

    /// Write one message as a line.
    async fn write(&self, msg: &Value) -> Result<(), String> {
        if self.is_closed() {
            return Err(self.stopped());
        }
        let mut w = self.stdin.lock().await;
        let line = format!("{msg}\n");
        let wrote = match w.write_all(line.as_bytes()).await {
            Ok(()) => w.flush().await,
            Err(e) => Err(e),
        };
        wrote.map_err(|e| format!("{} (writing to it failed: {e})", self.stopped()))
    }

    fn note(&self, line: String) {
        if let Ok(mut k) = self.stderr.lock() {
            k.push_back(line);
            if k.len() > STDERR_KEPT {
                k.pop_front();
            }
        }
    }

    /// Why a request failed because the server stopped, with what it last said on standard error.
    fn stopped(&self) -> String {
        let last = self
            .stderr
            .lock()
            .map(|s| s.iter().cloned().collect::<Vec<_>>().join(" | "))
            .unwrap_or_default();
        if last.is_empty() {
            "the server stopped".into()
        } else {
            format!("the server stopped; it last said: {last}")
        }
    }
}

impl HttpConn {
    /// POST one message; the answer to a request comes back as JSON or as a stream of events. When `may_renew` is
    /// set and the server has forgotten the session (404), a new session is set up and the message sent once more.
    fn post<'a>(&'a self, msg: &'a Value, may_renew: bool) -> BoxFuture<'a, Result<Option<Value>, String>> {
        Box::pin(async move {
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let sent_session = self.session.lock().ok().and_then(|s| s.clone());
            let resp = self.send(msg, sent_session.as_deref()).await?;
            if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok())
                && let Ok(mut have) = self.session.lock()
            {
                *have = Some(s.to_string());
            }
            let status = resp.status();
            if status.as_u16() == 404 && sent_session.is_some() && method != "initialize" {
                if !may_renew {
                    return Err("the server no longer knows this session".into());
                }
                drop(resp);
                self.renew(sent_session.as_deref()).await?;
                return self.post(msg, false).await;
            }
            if status.as_u16() == 202 || status.as_u16() == 204 {
                return Ok(None);
            }
            let is_stream = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|c| c.starts_with("text/event-stream"));
            if !status.is_success() {
                let text = read_capped(resp, ERROR_BODY_MAX).await.unwrap_or_default();
                let text = cut_chars(text.trim(), ERROR_BODY_SHOWN);
                return Err(format!("the server answered {status}: {text}"));
            }
            let want = msg.get("id").cloned();
            if !is_stream {
                let text = read_capped(resp, MAX_MESSAGE).await?;
                if text.trim().is_empty() {
                    return Ok(None);
                }
                let v: Value = serde_json::from_str(&text).map_err(|e| format!("its answer wasn't JSON: {e}"))?;
                return Ok(Some(v));
            }
            let mut parser = SseParser::new();
            let mut resp = resp;
            let mut read = 0usize;
            loop {
                let chunk = resp.chunk().await.map_err(|e| e.without_url().to_string())?;
                let events = match &chunk {
                    Some(c) => {
                        // A stream may carry many messages, but no one answer is larger than the limit.
                        read += c.len();
                        if read > MAX_MESSAGE.saturating_mul(4) {
                            return Err("the server's stream grew too long without an answer".into());
                        }
                        parser.push(c)
                    }
                    None => parser.finish().into_iter().collect(),
                };
                for ev in events {
                    let Ok(v) = serde_json::from_str::<Value>(&ev.data) else {
                        continue;
                    };
                    let is_answer = v.get("result").is_some() || v.get("error").is_some();
                    if is_answer && v.get("id") == want.as_ref() {
                        return Ok(Some(v));
                    }
                    // The server may ask something of Betty while it works; the answer goes in a POST of its own.
                    if !is_answer && v.get("id").is_some() && v.get("method").is_some() {
                        let reply = answer_server_request(&v, &json!([]));
                        let _ = tokio::time::timeout(SETUP_WAIT, self.reply(&reply)).await;
                    }
                }
                if chunk.is_none() {
                    break;
                }
            }
            Err("the server's stream ended without an answer".into())
        })
    }

    /// Build and send one POST. A request is sent a second time only when the first never reached the server: a
    /// failed connection, or (for anything but a tool call, which must never run twice) a connection kept from an
    /// earlier request that the server had closed meanwhile.
    async fn send(&self, msg: &Value, session: Option<&str>) -> Result<reqwest::Response, String> {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let mut rb = self
            .http
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(msg.to_string());
        if method != "initialize"
            && let Ok(v) = self.version.lock()
        {
            rb = rb.header("MCP-Protocol-Version", v.as_str());
        }
        if let Some(s) = session {
            rb = rb.header("Mcp-Session-Id", s);
        }
        for (k, v) in &self.headers {
            rb = rb.header(k, expand_env(v));
        }
        let retry = rb.try_clone();
        match rb.send().await {
            Ok(r) => Ok(r),
            Err(first) => match retry {
                Some(again) if first.is_connect() || (first.is_request() && method != "tools/call") => again
                    .send()
                    .await
                    .map_err(|e| format!("couldn't reach {}: {}", self.shown, e.without_url())),
                _ => Err(format!("couldn't reach {}: {}", self.shown, first.without_url())),
            },
        }
    }

    /// Send an answer to the server's own request. The server takes it with 202 and nothing more is read.
    async fn reply(&self, msg: &Value) -> Result<(), String> {
        let session = self.session.lock().ok().and_then(|s| s.clone());
        let resp = self.send(msg, session.as_deref()).await?;
        let _ = read_capped(resp, ERROR_BODY_MAX).await;
        Ok(())
    }

    /// The server answered 404 to the session `stale`: it has forgotten it (a restart, or an expiry). Set up a new
    /// one, unless a concurrent request has done so already.
    async fn renew(&self, stale: Option<&str>) -> Result<(), String> {
        let _one_at_a_time = self.renewing.lock().await;
        {
            let mut have = self.session.lock().map_err(|_| "the connection broke".to_string())?;
            if have.as_deref() != stale {
                return Ok(());
            }
            *have = None;
        }
        let id = self.ids.fetch_add(1, Ordering::SeqCst);
        let init = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": init_params(false)});
        let answer = tokio::time::timeout(SETUP_WAIT, self.post(&init, false))
            .await
            .map_err(|_| "the server forgot the session and didn't answer when asked for a new one".to_string())??
            .ok_or("the server forgot the session and gave no answer when asked for a new one")?;
        if let Some(v) = answer.pointer("/result/protocolVersion").and_then(Value::as_str)
            && let Ok(mut have) = self.version.lock()
        {
            *have = v.to_string();
        }
        let done = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
        tokio::time::timeout(SETUP_WAIT, self.post(&done, false))
            .await
            .map_err(|_| "the server didn't take the notice that the new session was set up".to_string())??;
        Ok(())
    }

    /// End the session at the server with DELETE, as the specification suggests. Best effort.
    async fn close(&self) {
        let Some(session) = self.session.lock().ok().and_then(|mut s| s.take()) else {
            return;
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), self.delete_request(&session).send()).await;
    }

    fn delete_request(&self, session: &str) -> reqwest::RequestBuilder {
        let mut rb = self.http.delete(&self.url).header("Mcp-Session-Id", session);
        if let Ok(v) = self.version.lock() {
            rb = rb.header("MCP-Protocol-Version", v.as_str());
        }
        for (k, v) in &self.headers {
            rb = rb.header(k, expand_env(v));
        }
        rb
    }
}

impl Drop for HttpConn {
    /// A session still open when the connection goes is closed from a task of its own, when a runtime is there.
    fn drop(&mut self) {
        let Some(session) = self.session.get_mut().ok().and_then(|s| s.take()) else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let request = self.delete_request(&session);
        rt.spawn(async move {
            let _ = tokio::time::timeout(Duration::from_secs(5), request.send()).await;
        });
    }
}

/// Read at most `max` bytes of a response's body as text; a longer body is an error rather than a full memory.
pub(crate) async fn read_capped(mut resp: reqwest::Response, max: usize) -> Result<String, String> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.without_url().to_string())? {
        if body.len() + chunk.len() > max {
            return Err(format!("its answer was longer than {max} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Turn a `tools/call` result into what the model sees.
fn tool_output(result: &Value) -> ToolOutput {
    let mut out = ToolOutput::ok(String::new());
    out.is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut texts: Vec<String> = Vec::new();
    for item in result.get("content").and_then(Value::as_array).into_iter().flatten() {
        match item.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => texts.push(item.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
            "image" => {
                let data = item.get("data").and_then(Value::as_str).unwrap_or("");
                let media = item.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                match picture(media, data) {
                    Ok(image) => out.images.push(image),
                    Err(why) => texts.push(format!("[a picture that couldn't be passed on: {why}]")),
                }
            }
            "resource" => {
                let r = item.get("resource").cloned().unwrap_or_default();
                let uri = r.get("uri").and_then(Value::as_str).unwrap_or("");
                match r.get("text").and_then(Value::as_str) {
                    Some(t) => texts.push(format!("[{uri}]\n{t}")),
                    None => texts.push(format!("[a resource that isn't text: {uri}]")),
                }
            }
            "resource_link" => {
                let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
                let title = item.get("name").and_then(Value::as_str).unwrap_or(uri);
                texts.push(format!("[a link: {title} ({uri})]"));
            }
            "audio" => texts.push("[audio, which can't be passed on]".into()),
            _ => {}
        }
    }
    if texts.is_empty()
        && let Some(structured) = result.get("structuredContent")
    {
        texts.push(structured.to_string());
    }
    out.text = texts.join("\n");
    if out.text.is_empty() && out.images.is_empty() {
        out.text = "(the tool returned nothing)".into();
    }
    out
}

/// A picture from a server, checked: the model APIs refuse a whole request over one picture of a type they don't
/// take or with broken data, so such a picture is turned into a note instead.
fn picture(media: &str, data: &str) -> Result<Image, String> {
    let media = media.trim().to_ascii_lowercase();
    if !IMAGE_TYPES.contains(&media.as_str()) {
        return Err(format!(
            "its type, {}, isn't one of PNG, JPEG, GIF or WebP",
            cut_chars(&media, 60)
        ));
    }
    let data: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if !is_base64(&data) {
        return Err("its data isn't valid base64".into());
    }
    Ok(Image {
        media_type: media,
        data,
    })
}

/// Whether `data` is standard base64 (with its `=` padding), the form the model APIs take pictures in.
fn is_base64(data: &str) -> bool {
    let b = data.as_bytes();
    if b.is_empty() || !b.len().is_multiple_of(4) {
        return false;
    }
    let body = data.trim_end_matches('=');
    if b.len() - body.len() > 2 {
        return false;
    }
    body.bytes()
        .all(|c| c.is_ascii_alphanumeric() || c == b'+' || c == b'/')
}

/// `${NAME}` in a header's value is replaced by the environment variable, so keys stay out of settings files.
fn expand_env(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                out.push_str(&std::env::var(&after[..end]).unwrap_or_default());
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// The part of an address before its path, without any user name or password: what messages show of it.
fn shown_url(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    if scheme.is_empty() {
        host.to_string()
    } else {
        format!("{scheme}://{host}")
    }
}

/// Whether an address is on this computer (the same check the model client makes before skipping the proxy).
pub(crate) fn is_local_url(url: &str) -> bool {
    let shown = shown_url(url);
    let authority = shown.split_once("://").map(|(_, r)| r).unwrap_or(&shown);
    let host = if let Some(h) = authority.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        authority.rsplit_once(':').map(|(h, _)| h).unwrap_or(authority)
    };
    let host = host.to_ascii_lowercase();
    host == "localhost" || host == "::1" || host.starts_with("127.") || host == "0.0.0.0"
}

/// The roots offered to a server program: the project folder, as a `file://` address.
fn project_roots(cwd: &Path) -> Value {
    let dir = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    json!([{"uri": file_uri(&dir), "name": name}])
}

/// A `file://` address for a path, with every byte that may not appear in an address written as `%XX`.
fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut out = String::from("file://");
    if !text.starts_with('/') {
        out.push('/');
    }
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The answer to a request the server makes of its client.
fn answer_server_request(msg: &Value, roots: &Value) -> Value {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    match msg.get("method").and_then(Value::as_str).unwrap_or("") {
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "roots/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"roots": roots}}),
        other => json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": -32601, "message": format!("this client doesn't offer {}", cut_chars(other, 100))
        }}),
    }
}

/// At most `max` characters of `s`, with `…` when it was cut.
fn cut_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut cut: String = s.chars().take(max).collect();
    cut.push('…');
    cut
}

/// One MCP server tool, as a Betty tool.
pub struct McpTool {
    client: Arc<McpClient>,
    def: McpToolDef,
    full_name: String,
}

/// Anything but letters, digits, `_` and `-` replaced with `_`, as the APIs require of tool names.
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The name the model sees: `mcp__<server>__<tool>`, with anything but letters, digits, `_` and `-` replaced, as
/// the APIs require of tool names. A name longer than the APIs take is cut and ends in a short tag made from the
/// full names, so two long names that start alike still differ, and the same tool gets the same name every time.
pub fn tool_name(server: &str, tool: &str) -> String {
    let name = format!("mcp__{}__{}", clean(server), clean(tool));
    if name.len() <= MAX_TOOL_NAME {
        name
    } else {
        tagged(&name, &format!("{server}\0{tool}"))
    }
}

/// `name`, cut if need be, ending in `_` and eight hex digits made from `key`.
fn tagged(name: &str, key: &str) -> String {
    let tag = format!("_{:08x}", stable_hash(key) as u32);
    let keep = MAX_TOOL_NAME - tag.len();
    // Clean names are ASCII, so bytes and characters are the same here.
    let mut out: String = name.chars().take(keep).collect();
    out.push_str(&tag);
    out
}

/// FNV-1a: small, and the same in every build and on every computer (unlike the standard library's hasher), so a
/// tool's name stays the same across sessions and the model's cached prefix keeps matching.
pub(crate) fn stable_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Name each of a server's tools, leaving none with a name already `taken` (the model APIs refuse a list with two
/// tools of one name). A tool the server listed twice is left out; a tool whose cleaned name is already taken (`a.b`
/// beside `a_b`, or a name from another server) gets a tag from its full name. Each change comes with a notice.
fn name_tools(
    server: &str,
    defs: Vec<McpToolDef>,
    taken: &mut HashSet<String>,
    notices: &mut Vec<String>,
) -> Vec<(McpToolDef, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for def in defs {
        if !seen.insert(def.name.clone()) {
            notices.push(format!(
                "MCP server {server}: it listed the tool {:?} more than once, so only the first is used",
                def.name
            ));
            continue;
        }
        let mut full = tool_name(server, &def.name);
        if taken.contains(&full) {
            let renamed = tagged(&full, &format!("{server}\0{}", def.name));
            if taken.contains(&renamed) {
                notices.push(format!(
                    "MCP server {server}: its tool {:?} was left out, as its name is already taken",
                    def.name
                ));
                continue;
            }
            notices.push(format!(
                "MCP server {server}: its tool {:?} is named {renamed}, since {full} was already taken",
                def.name
            ));
            full = renamed;
        }
        taken.insert(full.clone());
        out.push((def, full));
    }
    out
}

impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        let mut parameters = self.def.input_schema.clone();
        if let Value::Object(m) = &mut parameters
            && !m.contains_key("type")
        {
            m.insert("type".into(), json!("object"));
        }
        let description = if self.def.description.chars().count() > 1_024 {
            let cut: String = self.def.description.chars().take(1_000).collect();
            format!("{cut}…")
        } else {
            self.def.description.clone()
        };
        ToolSpec {
            name: self.full_name.clone(),
            description: format!("(from the {} MCP server) {description}", self.client.name),
            parameters,
        }
    }
    fn changes_things(&self) -> bool {
        !self.def.read_only
    }
    fn kind(&self) -> ToolKind {
        if self.def.read_only {
            ToolKind::Read
        } else if self.def.open_world {
            ToolKind::Network
        } else {
            ToolKind::Other
        }
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        // The loop gives up on a call after ctx.timeout too; waiting a little less here means this client's own
        // timeout normally fires first, so the server is told and the model hears why.
        let wait = ctx
            .timeout
            .saturating_sub((ctx.timeout / 20).min(Duration::from_secs(2)));
        Box::pin(async move { self.client.call_tool(&self.def.name, args, wait).await })
    }
}

/// What connecting to the servers in the settings came to.
pub struct Connected {
    pub tools: Vec<Arc<dyn Tool>>,
    pub clients: Vec<Arc<McpClient>>,
    /// One line per server, for the person: how many tools it gave, or why it was left out, then anything else
    /// worth knowing (a renamed tool, an unknown protocol version).
    pub notices: Vec<String>,
}

/// Whether a server may have this name: its tools' names, made as `mcp__<server>__<tool>`, have to stay unambiguous.
pub fn name_fits(name: &str) -> bool {
    let cleaned = clean(name);
    !(name.is_empty() || cleaned.contains("__") || cleaned.starts_with('_') || cleaned.ends_with('_'))
}

/// Connect to every server at the same time. The tools come out in the servers' name order, so the list is the same
/// every time.
pub async fn connect_all(servers: &BTreeMap<String, ServerConfig>, cwd: &Path) -> Connected {
    type Outcome = Result<(Arc<McpClient>, Vec<McpToolDef>), String>;
    let mut set = tokio::task::JoinSet::new();
    let mut results: Vec<(String, Outcome)> = Vec::new();
    for (name, config) in servers {
        // `__` separates the server's name from the tool's, so a server name with it would make names ambiguous.
        if !name_fits(name) {
            results.push((
                name.clone(),
                Err(
                    "its name can't be empty, start or end with `_`, or hold `__` (two underscores, or \
                     characters that become them), since tool names are made as mcp__<server>__<tool>; rename \
                     it in the settings"
                        .into(),
                ),
            ));
            continue;
        }
        let (name, config, cwd) = (name.clone(), config.clone(), cwd.to_path_buf());
        set.spawn(async move {
            let client = if !config.url.is_empty() {
                McpClient::connect_http(&name, &config).await
            } else if !config.command.is_empty() {
                McpClient::connect_stdio(&name, &config, &cwd).await
            } else {
                Err("it has neither a command nor a url".into())
            };
            let tools = match client {
                Ok(c) => c.list_tools().await.map(|t| (c, t)),
                Err(e) => Err(e),
            };
            (name, tools)
        });
    }
    while let Some(joined) = set.join_next().await {
        if let Ok(r) = joined {
            results.push(r);
        }
    }
    results.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = Connected {
        tools: Vec::new(),
        clients: Vec::new(),
        notices: Vec::new(),
    };
    let mut taken = HashSet::new();
    for (name, result) in results {
        match result {
            Ok((client, defs)) => {
                let mut extra = Vec::new();
                let named = name_tools(&name, defs, &mut taken, &mut extra);
                out.notices.push(format!(
                    "MCP server {name}: {} tool{}",
                    named.len(),
                    if named.len() == 1 { "" } else { "s" }
                ));
                if let Some(info) = client.info.get() {
                    out.notices
                        .extend(info.notes.iter().map(|n| format!("MCP server {name}: {n}")));
                }
                out.notices.extend(extra);
                for (def, full_name) in named {
                    out.tools.push(Arc::new(McpTool {
                        client: client.clone(),
                        def,
                        full_name,
                    }));
                }
                out.clients.push(client);
            }
            Err(e) => out.notices.push(format!("MCP server {name} was left out: {e}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(name: &str) -> McpToolDef {
        McpToolDef {
            name: name.into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            read_only: false,
            open_world: false,
        }
    }

    #[test]
    fn tool_names_are_made_safe_for_every_api() {
        assert_eq!(tool_name("git hub", "create.issue"), "mcp__git_hub__create_issue");
        let long_a = tool_name("s", &format!("{}a", "x".repeat(100)));
        let long_b = tool_name("s", &format!("{}b", "x".repeat(100)));
        assert_eq!(long_a.len(), 64);
        assert_ne!(long_a, long_b, "the tag keeps long names that start alike apart");
        assert_eq!(
            long_a,
            tool_name("s", &format!("{}a", "x".repeat(100))),
            "and is the same every time"
        );
    }

    #[test]
    fn tools_never_share_a_name() {
        let mut taken = HashSet::new();
        let mut notices = Vec::new();
        let named = name_tools(
            "srv",
            vec![def("a.b"), def("a_b"), def("a.b"), def("c")],
            &mut taken,
            &mut notices,
        );
        let names: Vec<&str> = named.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names.len(), 3, "{names:?}");
        assert_eq!(names[0], "mcp__srv__a_b");
        assert!(names[1].starts_with("mcp__srv__a_b_") && names[1].len() == "mcp__srv__a_b".len() + 9);
        assert_eq!(names[2], "mcp__srv__c");
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices.iter().any(|n| n.contains("more than once")));
        assert!(notices.iter().any(|n| n.contains("already taken")));

        // The same names from a second server with a clashing cleaned name get tags too.
        let again = name_tools("srv", vec![def("c")], &mut taken, &mut notices);
        assert_ne!(again[0].1, "mcp__srv__c");
    }

    #[test]
    fn header_values_take_keys_from_the_environment() {
        // PATH is always set; the test checks only that it was put in.
        let v = expand_env("Bearer ${PATH}");
        assert!(v.starts_with("Bearer ") && !v.contains("${"));
        assert_eq!(expand_env("plain"), "plain");
    }

    #[test]
    fn messages_show_no_secrets_from_an_address() {
        assert_eq!(
            shown_url("https://user:pw@mcp.example.com:8443/s/SECRET/mcp?key=abc#x"),
            "https://mcp.example.com:8443"
        );
        assert_eq!(shown_url("http://127.0.0.1:9000/mcp"), "http://127.0.0.1:9000");
    }

    #[test]
    fn local_addresses_are_recognised() {
        assert!(is_local_url("http://localhost:8080/mcp"));
        assert!(is_local_url("http://127.0.0.1/mcp"));
        assert!(is_local_url("http://[::1]:3000/mcp"));
        assert!(is_local_url("http://user@LOCALHOST/mcp"));
        assert!(!is_local_url("https://mcp.example.com/mcp"));
        assert!(!is_local_url("https://localhost.example.com/mcp"));
    }

    #[test]
    fn only_pictures_the_apis_take_are_passed_on() {
        let out = tool_output(&json!({"content": [
            {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
            {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/svg+xml"},
            {"type": "image", "data": "not base64!", "mimeType": "image/jpeg"},
        ]}));
        assert_eq!(out.images.len(), 1);
        assert!(out.text.contains("image/svg+xml"), "{}", out.text);
        assert!(out.text.contains("isn't valid base64"), "{}", out.text);
        assert!(is_base64("iVBORw0KGgo=") && is_base64("QUJD") && is_base64("QQ=="));
        assert!(!is_base64("QQ=") && !is_base64("Q===") && !is_base64("QU-D") && !is_base64(""));
    }

    #[test]
    fn roots_are_file_addresses() {
        assert_eq!(file_uri(Path::new("/home/me/my notes")), "file:///home/me/my%20notes");
        let r = answer_server_request(
            &json!({"id": 7, "method": "roots/list"}),
            &json!([{"uri": "file:///x"}]),
        );
        assert_eq!(r["result"]["roots"][0]["uri"], "file:///x");
        assert_eq!(r["id"], 7);
    }

    #[test]
    fn unknown_protocol_versions_are_noted() {
        assert!(version_note("2025-03-26").is_none());
        assert!(version_note("2030-01-01").is_some());
    }
}
