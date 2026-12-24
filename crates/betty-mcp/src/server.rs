//! The MCP server: Betty's own tools for other programs, over standard input and output.
//!
//! `betty mcp` serves the built-in tools (commands, files, search, the todo list) to any MCP client. The client
//! decides what to allow, as it would for any MCP server; Betty still runs commands in its sandbox unless told
//! otherwise. Each tool says whether it only reads (`readOnlyHint`), so a client can let those through without asking.
//!
//! Each tool call runs in a task of its own, so a long command doesn't hold up a ping or another call, and a client
//! can stop a call with `notifications/cancelled`; a cancelled call gets no answer, as the specification asks.

use crate::{Line, LineReader, MAX_MESSAGE, PROTOCOL_VERSION, SUPPORTED_VERSIONS};
use betty_core::{Tool, ToolCtx, ToolKind};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tokio::{
    io::{AsyncBufRead, AsyncWrite, AsyncWriteExt},
    task::{AbortHandle, JoinSet},
};

/// What the server tells a client about itself. Clients put this into their model's prompt, so it describes the
/// tools without naming any program or vendor.
const INSTRUCTIONS: &str = "Tools to run commands (in a sandbox), read, write and edit files, and search a project.";

/// Serve `tools` on `input` and `output` until the input ends and every call still running has been answered.
pub async fn serve<R, W>(tools: Vec<Arc<dyn Tool>>, ctx: ToolCtx, input: R, mut output: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let tools: Arc<[Arc<dyn Tool>]> = tools.into();
    let mut lines = LineReader::new(input, MAX_MESSAGE);
    // Calls still running, with the id of the request each answers; and a way to stop each, by that id.
    let mut running: JoinSet<(Value, Value)> = JoinSet::new();
    let mut stoppers: HashMap<String, AbortHandle> = HashMap::new();
    let mut input_open = true;
    let mut calls = 0u64;
    loop {
        if !input_open && running.is_empty() {
            return Ok(());
        }
        tokio::select! {
            line = lines.next(), if input_open => {
                let line = match line? {
                    None => {
                        input_open = false;
                        continue;
                    }
                    Some(Line::TooLong(n)) => {
                        let reply = json!({"jsonrpc": "2.0", "id": null, "error": {
                            "code": -32700, "message": format!("a message of {n} bytes was too long and was dropped")
                        }});
                        write(&mut output, &reply).await?;
                        continue;
                    }
                    Some(Line::Text(t)) => t,
                };
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let msg: Value = match serde_json::from_str(line) {
                    Ok(v) => v,
                    Err(e) => {
                        let reply = json!({"jsonrpc": "2.0", "id": null, "error": {
                            "code": -32700, "message": format!("not JSON: {e}")
                        }});
                        write(&mut output, &reply).await?;
                        continue;
                    }
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                // Notifications (no id) get no answer; the one that matters here stops a running call.
                let Some(id) = msg.get("id").cloned() else {
                    if method == "notifications/cancelled"
                        && let Some(asked) = params.get("requestId")
                        && let Some(stop) = stoppers.remove(&key(asked))
                    {
                        stop.abort();
                    }
                    continue;
                };
                // A message with an id but no method answers a request; this server makes none.
                if msg.get("method").is_none() {
                    continue;
                }
                let result: Result<Value, (i64, String)> = match method {
                    "initialize" => {
                        let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
                        let version = if SUPPORTED_VERSIONS.contains(&asked) { asked } else { PROTOCOL_VERSION };
                        Ok(json!({
                            "protocolVersion": version,
                            "capabilities": {"tools": {"listChanged": false}},
                            "serverInfo": {"name": "betty", "version": env!("CARGO_PKG_VERSION")},
                            "instructions": INSTRUCTIONS
                        }))
                    }
                    "ping" => Ok(json!({})),
                    "tools/list" => Ok(json!({ "tools": tools.iter().map(|t| describe(t.as_ref())).collect::<Vec<_>>() })),
                    "tools/call" => {
                        let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                        match tools.iter().position(|t| t.spec().name == name) {
                            None => Err((-32602, format!("there is no tool named {name:?}"))),
                            Some(_) if !args.is_object() => Err((-32602, "arguments must be an object".into())),
                            Some(i) => {
                                calls += 1;
                                let ctx = ToolCtx {
                                    turn: 1,
                                    call_id: format!("mcp_{calls}"),
                                    ..ctx.clone()
                                };
                                let tools = tools.clone();
                                let task_id = id.clone();
                                let stop = running.spawn(async move {
                                    let result = run(tools[i].as_ref(), &name, &args, &ctx).await;
                                    let reply = json!({"jsonrpc": "2.0", "id": task_id, "result": result});
                                    (task_id, reply)
                                });
                                stoppers.insert(key(&id), stop);
                                continue;
                            }
                        }
                    }
                    other => Err((-32601, format!("this server doesn't offer {other}"))),
                };
                let reply = match result {
                    Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                    Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
                };
                write(&mut output, &reply).await?;
            }
            Some(done) = running.join_next(), if !running.is_empty() => {
                // A cancelled call ends as an error here, and gets no answer.
                if let Ok((id, reply)) = done {
                    stoppers.remove(&key(&id));
                    write(&mut output, &reply).await?;
                }
            }
        }
    }
}

/// A request id as a map key: JSON-RPC ids may be numbers or strings, and `1` and `"1"` are different ids.
fn key(id: &Value) -> String {
    id.to_string()
}

/// Run one tool call and shape its output as a `tools/call` result.
async fn run(tool: &dyn Tool, name: &str, args: &Value, ctx: &ToolCtx) -> Value {
    let out = match tokio::time::timeout(ctx.timeout, tool.call(args, ctx)).await {
        Ok(o) => o,
        Err(_) => betty_core::ToolOutput::err(format!(
            "{name} was still running after {} seconds and was given up on",
            ctx.timeout.as_secs()
        )),
    };
    let mut content = vec![json!({"type": "text", "text": betty_core::tool::clip_middle(&out.text, ctx.max_output)})];
    for image in &out.images {
        content.push(json!({"type": "image", "data": image.data, "mimeType": image.media_type}));
    }
    json!({"content": content, "isError": out.is_error})
}

fn describe(tool: &dyn Tool) -> Value {
    let spec = tool.spec();
    json!({
        "name": spec.name,
        "description": spec.description,
        "inputSchema": spec.parameters,
        "annotations": {
            "readOnlyHint": !tool.changes_things(),
            "destructiveHint": matches!(
                tool.kind(),
                ToolKind::Edit | ToolKind::Execute | ToolKind::Repository | ToolKind::Other
            ),
            "openWorldHint": matches!(tool.kind(), ToolKind::Network | ToolKind::Execute | ToolKind::Repository),
        }
    })
}

async fn write<W: AsyncWrite + Unpin>(output: &mut W, msg: &Value) -> std::io::Result<()> {
    output.write_all(format!("{msg}\n").as_bytes()).await?;
    output.flush().await
}
