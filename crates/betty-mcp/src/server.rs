//! The MCP server: Betty's own tools for other programs, over standard input and output.
//!
//! `betty mcp` serves the built-in tools (commands, files, search, the todo list) to any MCP client. The client
//! decides what to allow, as it would for any MCP server; Betty still runs commands in its sandbox unless told
//! otherwise. Each tool says whether it only reads (`readOnlyHint`), so a client can let those through without asking.

use betty_core::{Tool, ToolCtx, ToolKind};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// Serve `tools` on `input` and `output` until the input ends.
pub async fn serve<R, W>(tools: Vec<Arc<dyn Tool>>, ctx: ToolCtx, input: R, mut output: W) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = input.lines();
    let mut calls = 0u64;
    while let Some(line) = lines.next_line().await? {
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
        // Notifications (no id) need no answer.
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let result: Result<Value, (i64, String)> = match method {
            "initialize" => {
                let asked = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or(crate::PROTOCOL_VERSION);
                Ok(json!({
                    "protocolVersion": asked,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "betty", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": "Betty's tools: run commands (in a sandbox), read, write and edit files, and search a project."
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools.iter().map(|t| describe(t.as_ref())).collect::<Vec<_>>() })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match tools.iter().find(|t| t.spec().name == name) {
                    None => Err((-32602, format!("there is no tool named {name:?}"))),
                    Some(_) if !args.is_object() => Err((-32602, "arguments must be an object".into())),
                    Some(tool) => {
                        calls += 1;
                        let ctx = ToolCtx {
                            turn: 1,
                            call_id: format!("mcp_{calls}"),
                            ..ctx.clone()
                        };
                        let out = match tokio::time::timeout(ctx.timeout, tool.call(&args, &ctx)).await {
                            Ok(o) => o,
                            Err(_) => betty_core::ToolOutput::err(format!(
                                "{name} was still running after {} seconds and was given up on",
                                ctx.timeout.as_secs()
                            )),
                        };
                        let mut content = vec![
                            json!({"type": "text", "text": betty_core::tool::clip_middle(&out.text, ctx.max_output)}),
                        ];
                        for image in &out.images {
                            content.push(json!({"type": "image", "data": image.data, "mimeType": image.media_type}));
                        }
                        Ok(json!({"content": content, "isError": out.is_error}))
                    }
                }
            }
            other => Err((-32601, format!("Betty doesn't offer {other}"))),
        };
        let reply = match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        };
        write(&mut output, &reply).await?;
    }
    Ok(())
}

fn describe(tool: &dyn Tool) -> Value {
    let spec = tool.spec();
    json!({
        "name": spec.name,
        "description": spec.description,
        "inputSchema": spec.parameters,
        "annotations": {
            "readOnlyHint": !tool.changes_things(),
            "destructiveHint": matches!(tool.kind(), ToolKind::Edit | ToolKind::Execute | ToolKind::Other),
            "openWorldHint": matches!(tool.kind(), ToolKind::Network | ToolKind::Execute),
        }
    })
}

async fn write<W: AsyncWrite + Unpin>(output: &mut W, msg: &Value) -> std::io::Result<()> {
    output.write_all(format!("{msg}\n").as_bytes()).await?;
    output.flush().await
}
