//! The MCP client against a small server over stdio and a fake one over HTTP, and Betty's own MCP server.

use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use betty_mcp::{ServerConfig, client::tool_name, connect_all, server::serve};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn python() -> Option<&'static str> {
    ["python3", "python"]
        .into_iter()
        .find(|p| std::process::Command::new(p).arg("--version").output().is_ok())
}

#[tokio::test]
async fn tools_from_a_stdio_server_become_betty_tools() {
    let Some(py) = python() else {
        eprintln!("skipped: no python to run the fake server");
        return;
    };
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake_server.py");
    let mut servers = BTreeMap::new();
    servers.insert(
        "fake".to_string(),
        ServerConfig {
            command: py.into(),
            args: vec!["-I".into(), fixture.into()],
            ..ServerConfig::default()
        },
    );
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

/// A fake HTTP MCP server: answers initialize with JSON and a session id, takes the initialized notification with
/// 202, answers tools/list as an event stream, and checks the session id comes back.
async fn fake_http_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut reader = BufReader::new(&mut sock);
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    headers.push(line.trim().to_lowercase());
                }
                let len: usize = headers
                    .iter()
                    .find_map(|h| h.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                    .unwrap_or(0);
                let mut body = vec![0; len];
                reader.read_exact(&mut body).await.unwrap();
                let msg: Value = serde_json::from_slice(&body).unwrap();
                let has_session = headers.iter().any(|h| h == "mcp-session-id: s-42");
                let response = match msg["method"].as_str().unwrap_or("") {
                    "initialize" => {
                        let b = json!({"jsonrpc": "2.0", "id": msg["id"], "result": {
                            "protocolVersion": "2025-03-26", "capabilities": {}, "serverInfo": {"name": "web"}
                        }})
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nmcp-session-id: s-42\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{b}",
                            b.len()
                        )
                    }
                    "notifications/initialized" => {
                        "HTTP/1.1 202 Accepted\r\nconnection: close\r\ncontent-length: 0\r\n\r\n".into()
                    }
                    "tools/list" if has_session => {
                        let note = json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}});
                        let b = json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": [
                            {"name": "fetch", "description": "Fetch a page.", "inputSchema": {"type": "object"},
                             "annotations": {"openWorldHint": true}}
                        ]}});
                        let events = format!("data: {note}\n\ndata: {b}\n\n");
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{events}",
                            events.len()
                        )
                    }
                    _ => "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n".into(),
                };
                let _ = sock.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/mcp")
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
    assert_eq!(connected.clients[0].server, "web");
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

#[tokio::test]
async fn bettys_server_lists_and_runs_its_tools() {
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "upper", "arguments": {"text": "hi"}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "resources/list"}),
    ];
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let mut output = Vec::new();
    serve(vec![Arc::new(Upper)], ToolCtx::default(), input.as_bytes(), &mut output)
        .await
        .unwrap();
    let replies: Vec<Value> = String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies.len(), 5, "the notification gets no answer");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(replies[1]["result"]["tools"][0]["name"], "upper");
    assert_eq!(replies[1]["result"]["tools"][0]["annotations"]["readOnlyHint"], true);
    assert_eq!(replies[2]["result"]["content"][0]["text"], "HI");
    assert_eq!(replies[2]["result"]["isError"], false);
    assert_eq!(replies[3]["error"]["code"], -32602);
    assert_eq!(replies[4]["error"]["code"], -32601);
}

#[test]
fn names_follow_the_mcp_convention() {
    assert_eq!(tool_name("files", "read_file"), "mcp__files__read_file");
}
