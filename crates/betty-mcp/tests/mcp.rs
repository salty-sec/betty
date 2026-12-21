//! The MCP client against a small server over stdio and a fake one over HTTP, and Betty's own MCP server.

use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use betty_mcp::{McpClient, ServerConfig, client::tool_name, connect_all, server::serve};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn python() -> Option<&'static str> {
    ["python3", "python"]
        .into_iter()
        .find(|p| std::process::Command::new(p).arg("--version").output().is_ok())
}

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_server.py");

fn fake_config(py: &str, extra: &[&str]) -> ServerConfig {
    let mut args = vec!["-I".to_string(), FIXTURE.to_string()];
    args.extend(extra.iter().map(|a| a.to_string()));
    ServerConfig {
        command: py.into(),
        args,
        ..ServerConfig::default()
    }
}

/// The fake stdio server, connected without listing its tools, so request ids are predictable (initialize is 1).
async fn fake_client() -> Option<Arc<McpClient>> {
    let Some(py) = python() else {
        eprintln!("skipped: no python to run the fake server");
        return None;
    };
    Some(
        McpClient::connect_stdio("fake", &fake_config(py, &[]), &std::env::temp_dir())
            .await
            .unwrap(),
    )
}

const LONG: Duration = Duration::from_secs(600);

#[tokio::test]
async fn tools_from_a_stdio_server_become_betty_tools() {
    let Some(py) = python() else {
        eprintln!("skipped: no python to run the fake server");
        return;
    };
    let mut servers = BTreeMap::new();
    servers.insert("fake".to_string(), fake_config(py, &[]));
    servers.insert(
        "broken".to_string(),
        ServerConfig {
            command: "/no/such/program".into(),
            ..ServerConfig::default()
        },
    );
    let connected = connect_all(&servers, &std::env::temp_dir()).await;
    assert_eq!(connected.notices.len(), 2);
    assert!(
        connected.notices[0].contains("broken was left out"),
        "{:?}",
        connected.notices
    );
    assert_eq!(connected.notices[1], "MCP server fake: 2 tools");
    let names: Vec<String> = connected.tools.iter().map(|t| t.spec().name).collect();
    assert_eq!(names, ["mcp__fake__echo", "mcp__fake__shout"]);
    assert_eq!(connected.clients[0].server(), "fake");
    assert_eq!(connected.clients[0].protocol_version(), "2025-06-18");

    let echo = &connected.tools[0];
    assert!(!echo.changes_things(), "readOnlyHint means it only reads");
    assert_eq!(echo.kind(), ToolKind::Read);
    assert!(echo.spec().description.contains("from the fake MCP server"));
    let ctx = ToolCtx::default();
    let out = echo.call(&json!({"text": "hello"}), &ctx).await;
    assert_eq!(out, ToolOutput::ok("hello"));

    let shout = &connected.tools[1];
    assert!(shout.changes_things());
    let out = shout.call(&json!({"text": "hello"}), &ctx).await;
    assert_eq!(out.text, "HELLO");
    assert_eq!(out.images.len(), 1);
}

#[tokio::test]
async fn the_servers_own_requests_are_answered() {
    let Some(client) = fake_client().await else {
        return;
    };
    let out = client.call_tool("ask_back", &json!({}), Duration::from_secs(20)).await;
    assert!(!out.is_error, "{}", out.text);
    let answers: Value = serde_json::from_str(&out.text).unwrap();
    assert_eq!(answers["ping"], true, "{answers}");
    let root = answers["roots"][0].as_str().unwrap_or("");
    assert!(
        root.starts_with("file:///"),
        "the project folder is offered as a root: {answers}"
    );
}

#[tokio::test]
async fn a_server_that_stopped_fails_at_once_and_says_why() {
    let Some(client) = fake_client().await else {
        return;
    };
    let started = Instant::now();
    let out = client.call_tool("die", &json!({}), LONG).await;
    assert!(out.is_error);
    assert!(
        out.text.contains("stopped") && out.text.contains("dying now"),
        "{}",
        out.text
    );
    let out = client.call_tool("echo", &json!({"text": "x"}), LONG).await;
    assert!(out.is_error && out.text.contains("stopped"), "{}", out.text);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "nothing waited for the timeout"
    );
}

#[tokio::test]
async fn bytes_that_arent_text_dont_stop_the_conversation() {
    let Some(client) = fake_client().await else {
        return;
    };
    let out = client.call_tool("bad_bytes", &json!({}), Duration::from_secs(20)).await;
    assert_eq!(out.text, "survived");
    let out = client
        .call_tool("echo", &json!({"text": "still here"}), Duration::from_secs(20))
        .await;
    assert_eq!(out.text, "still here");
}

async fn cancelled_ids(client: &McpClient, want: usize) -> Vec<Value> {
    // The notice goes out from a task of its own, so it may come just after the next request.
    for _ in 0..50 {
        let out = client.call_tool("cancelled", &json!({}), Duration::from_secs(20)).await;
        let ids: Vec<Value> = serde_json::from_str(&out.text).unwrap();
        if ids.len() >= want {
            return ids;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Vec::new()
}

#[tokio::test]
async fn calls_given_up_on_are_cancelled_at_the_server() {
    let Some(client) = fake_client().await else {
        return;
    };
    // The client's own deadline (request 2).
    let out = client.call_tool("hang", &json!({}), Duration::from_millis(300)).await;
    assert!(out.is_error && out.text.contains("no answer"), "{}", out.text);
    assert_eq!(cancelled_ids(&client, 1).await.first(), Some(&json!(2)));

    // A caller that stops waiting, as the agent loop's own timeout does: the future is dropped.
    let dropped = tokio::time::timeout(Duration::from_millis(300), client.call_tool("hang", &json!({}), LONG)).await;
    assert!(dropped.is_err());
    let ids = cancelled_ids(&client, 2).await;
    assert_eq!(ids.len(), 2, "{ids:?}");
}

#[tokio::test]
async fn tool_names_never_clash() {
    let Some(py) = python() else {
        eprintln!("skipped: no python to run the fake server");
        return;
    };
    let mut servers = BTreeMap::new();
    servers.insert("dupes".to_string(), fake_config(py, &["--dupes"]));
    servers.insert("a__b".to_string(), fake_config(py, &[]));
    let connected = connect_all(&servers, &std::env::temp_dir()).await;
    let names: Vec<String> = connected.tools.iter().map(|t| t.spec().name).collect();
    assert_eq!(names.len(), 3, "{names:?}");
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 3, "{names:?}");
    assert!(
        connected.notices.iter().any(|n| n.contains("a__b was left out")),
        "{:?}",
        connected.notices
    );
    assert!(
        connected.notices.iter().any(|n| n.contains("more than once")),
        "{:?}",
        connected.notices
    );
    assert!(
        connected.notices.iter().any(|n| n.contains("already taken")),
        "{:?}",
        connected.notices
    );
}

/// One HTTP request as the fake server sees it: the request line and headers (lower-cased), and the JSON body.
struct Seen {
    head: Vec<String>,
    msg: Value,
}

type Handler = Arc<dyn Fn(&Seen) -> String + Send + Sync>;

/// A fake HTTP server that hands every request to `handler` and sends back what it returns, one request per
/// connection. Returns its address.
async fn http_server(handler: Handler) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let handler = handler.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut sock);
                let mut head = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    head.push(line.trim().to_lowercase());
                }
                let len: usize = head
                    .iter()
                    .find_map(|h| h.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                    .unwrap_or(0);
                let mut body = vec![0; len];
                reader.read_exact(&mut body).await.unwrap();
                let msg = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let response = handler(&Seen { head, msg });
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/mcp")
}

fn json_response(body: &Value, extra: &str) -> String {
    let b = body.to_string();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{extra}connection: close\r\ncontent-length: {}\r\n\r\n{b}",
        b.len()
    )
}

fn stream_response(events: &[Value]) -> String {
    let events: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{events}",
        events.len()
    )
}

const ACCEPTED: &str = "HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
const NOT_FOUND: &str = "HTTP/1.1 404 Not Found\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";

/// A fake HTTP MCP server: answers initialize with JSON and a session id, takes the initialized notification with
/// 202, answers tools/list as an event stream, and checks the session id comes back.
async fn fake_http_server() -> String {
    http_server(Arc::new(|seen: &Seen| {
        let msg = &seen.msg;
        let has_session = seen.head.iter().any(|h| h == "mcp-session-id: s-42");
        match msg["method"].as_str().unwrap_or("") {
            "initialize" => json_response(
                &json!({"jsonrpc": "2.0", "id": msg["id"], "result": {
                    "protocolVersion": "2025-03-26", "capabilities": {}, "serverInfo": {"name": "web"}
                }}),
                "mcp-session-id: s-42\r\n",
            ),
            "notifications/initialized" => ACCEPTED.into(),
            "tools/list" if has_session => stream_response(&[
                json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}}),
                json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": [
                    {"name": "fetch", "description": "Fetch a page.", "inputSchema": {"type": "object"},
                     "annotations": {"openWorldHint": true}}
                ]}}),
            ]),
            _ => "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n".into(),
        }
    }))
    .await
}

#[tokio::test]
async fn tools_from_an_http_server_arrive_over_an_event_stream() {
    let url = fake_http_server().await;
    let mut servers = BTreeMap::new();
    servers.insert(
        "web".to_string(),
        ServerConfig {
            url,
            ..ServerConfig::default()
        },
    );
    let connected = connect_all(&servers, &std::env::temp_dir()).await;
    assert_eq!(connected.notices, ["MCP server web: 1 tool"]);
    let fetch = &connected.tools[0];
    assert_eq!(fetch.spec().name, "mcp__web__fetch");
    assert_eq!(fetch.kind(), ToolKind::Network);
    assert_eq!(connected.clients[0].server(), "web");
}

/// A server that forgets the first session when a tool is called, and asks for a ping in the middle of the call's
/// event stream. Every request line and message it gets is kept, to check what the client sent.
#[tokio::test]
async fn an_http_session_is_renewed_and_the_servers_requests_answered() {
    let log: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let sessions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (l, s) = (log.clone(), sessions.clone());
    let url = http_server(Arc::new(move |seen: &Seen| {
        let msg = &seen.msg;
        l.lock().unwrap().push((seen.head[0].clone(), msg.clone()));
        let session = seen
            .head
            .iter()
            .find_map(|h| h.strip_prefix("mcp-session-id: "))
            .unwrap_or("")
            .to_string();
        if seen.head[0].starts_with("delete") {
            return ACCEPTED.into();
        }
        if msg.get("result").is_some() {
            return ACCEPTED.into();
        }
        match msg["method"].as_str().unwrap_or("") {
            "initialize" => {
                let n = s.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                json_response(
                    &json!({"jsonrpc": "2.0", "id": msg["id"], "result": {
                        "protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "web"}
                    }}),
                    &format!("mcp-session-id: s-{n}\r\n"),
                )
            }
            "notifications/initialized" => ACCEPTED.into(),
            "tools/call" if session == "s-1" => NOT_FOUND.into(),
            "tools/call" if session == "s-2" => stream_response(&[
                json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"}),
                json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"content": [{"type": "text", "text": "done"}]}}),
            ]),
            _ => "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n".into(),
        }
    }))
    .await;
    let config = ServerConfig {
        url,
        ..ServerConfig::default()
    };
    let client = McpClient::connect_http("web", &config).await.unwrap();
    let out = client.call_tool("work", &json!({}), Duration::from_secs(20)).await;
    assert_eq!(out.text, "done");
    assert_eq!(
        sessions.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a new session was set up"
    );
    client.close().await;

    let log = log.lock().unwrap();
    let calls = log.iter().filter(|(_, m)| m["method"] == "tools/call").count();
    assert_eq!(calls, 2, "the call was sent again once, in the new session");
    assert!(
        log.iter().any(|(_, m)| m["id"] == "srv-1" && m["result"] == json!({})),
        "the ping was answered: {log:?}"
    );
    assert!(
        log.iter().any(|(line, _)| line.starts_with("delete")),
        "the session was closed"
    );
}

struct Upper;

impl Tool for Upper {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "upper".into(),
            description: "Upper-case text.".into(),
            parameters: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let t = args["text"].as_str().unwrap_or("").to_uppercase();
        Box::pin(async move { ToolOutput::ok(t) })
    }
}

/// Sleeps for the number of milliseconds it is given, then says so.
struct Sleep;

impl Tool for Sleep {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "sleep".into(),
            description: "Wait.".into(),
            parameters: json!({"type": "object", "properties": {"ms": {"type": "integer"}}}),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let ms = args["ms"].as_u64().unwrap_or(0);
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            ToolOutput::ok("slept")
        })
    }
}

async fn run_server(input: &[u8]) -> Vec<Value> {
    let mut output = Vec::new();
    serve(
        vec![Arc::new(Upper), Arc::new(Sleep)],
        ToolCtx::default(),
        input,
        &mut output,
    )
    .await
    .unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn lines(requests: &[Value]) -> String {
    requests.iter().map(|r| format!("{r}\n")).collect()
}

fn by_id(replies: &[Value], id: i64) -> &Value {
    replies.iter().find(|r| r["id"] == id).unwrap_or(&Value::Null)
}

#[tokio::test]
async fn bettys_server_lists_and_runs_its_tools() {
    let input = lines(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "upper", "arguments": {"text": "hi"}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "resources/list"}),
        json!({"jsonrpc": "2.0", "id": 6, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}}),
    ]);
    let replies = run_server(input.as_bytes()).await;
    assert_eq!(replies.len(), 6, "the notification gets no answer");
    assert_eq!(by_id(&replies, 1)["result"]["protocolVersion"], "2025-03-26");
    let instructions = by_id(&replies, 1)["result"]["instructions"].as_str().unwrap();
    assert!(!instructions.contains("Betty"), "text for a model names no program");
    assert_eq!(by_id(&replies, 2)["result"]["tools"][0]["name"], "upper");
    assert_eq!(
        by_id(&replies, 2)["result"]["tools"][0]["annotations"]["readOnlyHint"],
        true
    );
    assert_eq!(by_id(&replies, 3)["result"]["content"][0]["text"], "HI");
    assert_eq!(by_id(&replies, 3)["result"]["isError"], false);
    assert_eq!(by_id(&replies, 4)["error"]["code"], -32602);
    assert_eq!(by_id(&replies, 5)["error"]["code"], -32601);
    assert_eq!(
        by_id(&replies, 6)["result"]["protocolVersion"],
        betty_mcp::PROTOCOL_VERSION,
        "a version it doesn't know is answered with its own"
    );
}

#[tokio::test]
async fn bettys_server_answers_a_ping_during_a_long_call_and_honours_cancellation() {
    // A long call doesn't hold up a ping: the ping's answer comes first.
    let input = lines(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "sleep", "arguments": {"ms": 300}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
    ]);
    let replies = run_server(input.as_bytes()).await;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], 2);
    assert_eq!(replies[1]["result"]["content"][0]["text"], "slept");

    // A cancelled call stops and gets no answer, so the server is done long before the call would have been.
    let input = lines(&[
        json!({"jsonrpc": "2.0", "id": "long", "method": "tools/call", "params": {"name": "sleep", "arguments": {"ms": 60000}}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}),
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "long"}}),
    ]);
    let started = Instant::now();
    let replies = run_server(input.as_bytes()).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["id"], 2);
}

#[tokio::test]
async fn bettys_server_reads_on_after_bytes_that_arent_text() {
    let mut input = b"\xff\xfe{broken\n".to_vec();
    input.extend_from_slice(lines(&[json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})]).as_bytes());
    let replies = run_server(&input).await;
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["id"], 1);
}

#[test]
fn names_follow_the_mcp_convention() {
    assert_eq!(tool_name("files", "read_file"), "mcp__files__read_file");
}
