//! The MCP client: tools from MCP servers.
//!
//! For each server in the settings, Betty connects, asks for its tools once at the start, and adds them to the
//! model's list after its own, so the list stays the same for the whole session and the server's cached prefix keeps
//! matching. A server that can't be reached is reported and left out; the session goes on without it.
//!
//! Every MCP tool counts as one that changes things, and so asks before it runs in the default mode, unless the
//! server marks it as only reading (`readOnlyHint`). The model reads a tool's description and results as
//! information, never as instructions: what a server returns is data, like a web page.

use crate::PROTOCOL_VERSION;
use betty_core::{BoxFuture, Image, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use betty_models::sse::SseParser;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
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

enum Transport {
    Stdio {
        stdin: AsyncMutex<ChildStdin>,
        pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
        /// The server's last lines on standard error, for explaining a failure.
        stderr: Arc<Mutex<VecDeque<String>>>,
        _child: Mutex<Child>,
    },
    Http {
        http: reqwest::Client,
        url: String,
        headers: BTreeMap<String, String>,
        session: Mutex<Option<String>>,
        version: Mutex<String>,
    },
}

/// A connection to one MCP server.
pub struct McpClient {
    pub name: String,
    transport: Transport,
    next_id: AtomicU64,
    /// What the server calls itself, from its answer to `initialize`.
    pub server: String,
    /// Instructions the server gave for using its tools, if any.
    pub instructions: String,
}

/// How long to wait for a server's answer to anything but a tool call.
const SETUP_WAIT: Duration = Duration::from_secs(30);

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
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>> = Arc::default();
        let stderr: Arc<Mutex<VecDeque<String>>> = Arc::default();

        let stdin = AsyncMutex::new(stdin);
        let client = Arc::new(McpClient {
            name: name.to_string(),
            transport: Transport::Stdio {
                stdin,
                pending: pending.clone(),
                stderr: stderr.clone(),
                _child: Mutex::new(child),
            },
            next_id: AtomicU64::new(1),
            server: String::new(),
            instructions: String::new(),
        });

        if let Some(err) = stderr_pipe {
            let keep = stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut k) = keep.lock() {
                        k.push_back(line);
                        if k.len() > 20 {
                            k.pop_front();
                        }
                    }
                }
            });
        }
        // Read the server's messages: answers go to whoever is waiting; the server's own requests are answered.
        let weak = Arc::downgrade(&client);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let is_answer = msg.get("result").is_some() || msg.get("error").is_some();
                if is_answer {
                    if let Some(id) = msg.get("id").and_then(Value::as_u64)
                        && let Some(tx) = pending.lock().ok().and_then(|mut p| p.remove(&id))
                    {
                        let _ = tx.send(msg);
                    }
                } else if msg.get("id").is_some()
                    && let Some(client) = weak.upgrade()
                {
                    let reply = answer_server_request(&msg);
                    client.send_line(&reply).await;
                }
            }
            // The server has gone: everyone still waiting hears so.
            if let Ok(mut p) = pending.lock() {
                p.clear();
            }
        });
        let client = Self::initialize(client).await?;
        Ok(client)
    }

    /// Connect to a server over HTTP.
    pub async fn connect_http(name: &str, config: &ServerConfig) -> Result<Arc<McpClient>, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("betty/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| e.to_string())?;
        let client = Arc::new(McpClient {
            name: name.to_string(),
            transport: Transport::Http {
                http,
                url: config.url.clone(),
                headers: config.headers.clone(),
                session: Mutex::new(None),
                version: Mutex::new(PROTOCOL_VERSION.to_string()),
            },
            next_id: AtomicU64::new(1),
            server: String::new(),
            instructions: String::new(),
        });
        Self::initialize(client).await
    }

    async fn initialize(client: Arc<McpClient>) -> Result<Arc<McpClient>, String> {
        let result = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"roots": {"listChanged": false}},
                    "clientInfo": {"name": "betty", "version": env!("CARGO_PKG_VERSION")}
                }),
                SETUP_WAIT,
            )
            .await?;
        if let Transport::Http { version, .. } = &client.transport
            && let Some(v) = result.get("protocolVersion").and_then(Value::as_str)
            && let Ok(mut have) = version.lock()
        {
            *have = v.to_string();
        }
        client.notify("notifications/initialized", json!({})).await;
        let server = result
            .pointer("/serverInfo/name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let instructions = result
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        // The fields are filled in once, before anyone else holds the client.
        match Arc::try_unwrap(client) {
            Ok(mut c) => {
                c.server = server;
                c.instructions = instructions;
                Ok(Arc::new(c))
            }
            Err(shared) => Ok(shared),
        }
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
        let mut out = ToolOutput::ok(String::new());
        out.is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
        let mut texts: Vec<String> = Vec::new();
        for item in result.get("content").and_then(Value::as_array).into_iter().flatten() {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => texts.push(item.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                "image" => {
                    let data = item.get("data").and_then(Value::as_str).unwrap_or("");
                    let media = item.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                    if !data.is_empty() {
                        out.images.push(Image {
                            media_type: media.into(),
                            data: data.into(),
                        });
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

    async fn send_line(&self, msg: &Value) {
        if let Transport::Stdio { stdin, .. } = &self.transport {
            let mut w = stdin.lock().await;
            let _ = w.write_all(format!("{msg}\n").as_bytes()).await;
            let _ = w.flush().await;
        }
    }

    async fn notify(&self, method: &str, params: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        match &self.transport {
            Transport::Stdio { .. } => self.send_line(&msg).await,
            Transport::Http { .. } => {
                let _ = self.post(&msg).await;
            }
        }
    }

    async fn request(&self, method: &str, params: Value, wait: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let reply = match &self.transport {
            Transport::Stdio { pending, stderr, .. } => {
                let (tx, rx) = oneshot::channel();
                if let Ok(mut p) = pending.lock() {
                    p.insert(id, tx);
                }
                self.send_line(&msg).await;
                match tokio::time::timeout(wait, rx).await {
                    Ok(Ok(v)) => v,
                    Ok(Err(_)) => {
                        let last = stderr.lock().map(|s| s.iter().cloned().collect::<Vec<_>>().join(" | "));
                        let last = last.unwrap_or_default();
                        return Err(if last.is_empty() {
                            "the server stopped".into()
                        } else {
                            format!("the server stopped; it last said: {last}")
                        });
                    }
                    Err(_) => {
                        if let Ok(mut p) = pending.lock() {
                            p.remove(&id);
                        }
                        self.notify(
                            "notifications/cancelled",
                            json!({"requestId": id, "reason": "timed out"}),
                        )
                        .await;
                        return Err(format!("no answer within {} seconds", wait.as_secs()));
                    }
                }
            }
            Transport::Http { .. } => tokio::time::timeout(wait, self.post(&msg))
                .await
                .map_err(|_| format!("no answer within {} seconds", wait.as_secs()))??
                .ok_or("the server gave no answer")?,
        };
        if let Some(err) = reply.get("error") {
            let message = err.get("message").and_then(Value::as_str).unwrap_or("an error");
            return Err(format!("the server answered with an error: {message}"));
        }
        Ok(reply.get("result").cloned().unwrap_or(Value::Null))
    }

    /// POST one message over HTTP; the answer to a request comes back as JSON or as a stream of events.
    async fn post(&self, msg: &Value) -> Result<Option<Value>, String> {
        let Transport::Http {
            http,
            url,
            headers,
            session,
            version,
        } = &self.transport
        else {
            return Ok(None);
        };
        let mut rb = http
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(msg.to_string());
        if msg.get("method").and_then(Value::as_str) != Some("initialize")
            && let Ok(v) = version.lock()
        {
            rb = rb.header("MCP-Protocol-Version", v.as_str());
        }
        if let Some(s) = session.lock().ok().and_then(|s| s.clone()) {
            rb = rb.header("Mcp-Session-Id", s);
        }
        for (k, v) in headers {
            rb = rb.header(k, expand_env(v));
        }
        // A connection kept open from an earlier request may have been closed by the server in the meantime; the
        // request never reached it, so it is safe to send once more on a fresh connection.
        let retry = rb.try_clone();
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(first) => match retry {
                Some(again) if first.is_request() || first.is_connect() => {
                    again.send().await.map_err(|e| format!("couldn't reach {url}: {e}"))?
                }
                _ => return Err(format!("couldn't reach {url}: {first}")),
            },
        };
        if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok())
            && let Ok(mut have) = session.lock()
        {
            *have = Some(s.to_string());
        }
        let status = resp.status();
        if status.as_u16() == 202 || status.as_u16() == 204 {
            return Ok(None);
        }
        let is_stream = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.starts_with("text/event-stream"));
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("the server answered {status}: {}", text.trim()));
        }
        let want = msg.get("id").cloned();
        if !is_stream {
            let text = resp.text().await.map_err(|e| e.to_string())?;
            if text.trim().is_empty() {
                return Ok(None);
            }
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("its answer wasn't JSON: {e}"))?;
            return Ok(Some(v));
        }
        let mut parser = SseParser::new();
        let mut resp = resp;
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            for ev in parser.push(&chunk) {
                if let Ok(v) = serde_json::from_str::<Value>(&ev.data)
                    && (v.get("result").is_some() || v.get("error").is_some())
                    && v.get("id") == want.as_ref()
                {
                    return Ok(Some(v));
                }
            }
        }
        Err("the server's stream ended without an answer".into())
    }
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

/// The answer to a request the server makes of Betty.
fn answer_server_request(msg: &Value) -> Value {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    match msg.get("method").and_then(Value::as_str).unwrap_or("") {
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "roots/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"roots": []}}),
        other => json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": -32601, "message": format!("Betty doesn't offer {other}")
        }}),
    }
}

/// One MCP server tool, as a Betty tool.
pub struct McpTool {
    client: Arc<McpClient>,
    def: McpToolDef,
    full_name: String,
}

/// The name the model sees: `mcp__<server>__<tool>`, with anything but letters, digits, `_` and `-` replaced, as
/// the APIs require of tool names.
pub fn tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let name = format!("mcp__{}__{}", clean(server), clean(tool));
    name.chars().take(64).collect()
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
        Box::pin(async move { self.client.call_tool(&self.def.name, args, ctx.timeout).await })
    }
}

/// What connecting to the servers in the settings came to.
pub struct Connected {
    pub tools: Vec<Arc<dyn Tool>>,
    pub clients: Vec<Arc<McpClient>>,
    /// One line per server, for the person: how many tools it gave, or why it was left out.
    pub notices: Vec<String>,
}

/// Connect to every server at the same time. The tools come out in the servers' name order, so the list is the same
/// every time.
pub async fn connect_all(servers: &BTreeMap<String, ServerConfig>, cwd: &Path) -> Connected {
    let mut set = tokio::task::JoinSet::new();
    for (name, config) in servers {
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
    let mut results = Vec::new();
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
    for (name, result) in results {
        match result {
            Ok((client, defs)) => {
                out.notices.push(format!(
                    "MCP server {name}: {} tool{}",
                    defs.len(),
                    if defs.len() == 1 { "" } else { "s" }
                ));
                for def in defs {
                    let full_name = tool_name(&name, &def.name);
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

    #[test]
    fn tool_names_are_made_safe_for_every_api() {
        assert_eq!(tool_name("git hub", "create.issue"), "mcp__git_hub__create_issue");
        assert!(tool_name("s", &"x".repeat(100)).len() <= 64);
    }

    #[test]
    fn header_values_take_keys_from_the_environment() {
        // PATH is always set; the test checks only that it was put in.
        let v = expand_env("Bearer ${PATH}");
        assert!(v.starts_with("Bearer ") && !v.contains("${"));
        assert_eq!(expand_env("plain"), "plain");
    }
}
