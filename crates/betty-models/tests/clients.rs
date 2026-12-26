//! The three clients against a stand-in server that answers with recorded replies in each API's wire format.
//!
//! These run anywhere, with no model server. They check what goes out (the request body, the tool calls sent back
//! byte for byte) and what comes back (text, thinking, tool calls, token counts, stop reasons, errors, retries).
//! The real servers are checked by `betty check` (see docs/models.md); these keep the clients honest in CI.

use betty_core::{
    Agent, AllowAll, BoxFuture, Cancel, Delta, EndReason, Message, Model, ModelError, Request, Stop, Tool, ToolCtx,
    ToolOutput, ToolSpec,
};
use betty_models::{Api, CallOptions, Client, Profile};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// One reply the stand-in server gives.
#[derive(Clone)]
struct Canned {
    status: u16,
    content_type: &'static str,
    extra_headers: Vec<(&'static str, &'static str)>,
    chunks: Vec<String>,
}

fn sse(events: &[Value]) -> Canned {
    let mut chunks: Vec<String> = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    chunks.push("data: [DONE]\n\n".into());
    Canned {
        status: 200,
        content_type: "text/event-stream",
        extra_headers: vec![],
        chunks,
    }
}

fn named_sse(events: &[Value]) -> Canned {
    let chunks = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    Canned {
        status: 200,
        content_type: "text/event-stream",
        extra_headers: vec![],
        chunks,
    }
}

fn json_reply(status: u16, body: Value) -> Canned {
    Canned {
        status,
        content_type: "application/json",
        extra_headers: vec![],
        chunks: vec![body.to_string()],
    }
}

/// What the stand-in server was sent.
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: String,
    body: Value,
}

/// Starts a server on a free local port that answers each connection with the next canned reply.
async fn serve(replies: Vec<Canned>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for reply in replies {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let (head_end, length) = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                    let length = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map(|v| v.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    break (pos + 4, length);
                }
            };
            while buf.len() < head_end + length {
                let n = sock.read(&mut tmp).await.unwrap();
                buf.extend_from_slice(&tmp[..n]);
            }
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let body = serde_json::from_slice(&buf[head_end..head_end + length]).unwrap_or(Value::Null);
            log.lock().unwrap().push(Seen {
                path,
                headers: head.to_lowercase(),
                body,
            });
            let mut head = format!(
                "HTTP/1.1 {} X\r\ncontent-type: {}\r\nconnection: close\r\n",
                reply.status, reply.content_type
            );
            for (k, v) in &reply.extra_headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            sock.write_all(head.as_bytes()).await.unwrap();
            for chunk in &reply.chunks {
                sock.write_all(chunk.as_bytes()).await.unwrap();
                sock.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            let _ = sock.shutdown().await;
        }
    });
    (url, seen)
}

fn profile(api: Api, url: &str) -> Profile {
    let mut p = Profile::for_url(api, url, "test-model");
    p.retries = 1;
    p.headers.insert("x-test".into(), "yes".into());
    p
}

fn write_tool() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "write".into(),
        description: "Write a file.".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}}),
    }]
}

/// Collects the deltas a call streams.
fn recorder() -> (Arc<Mutex<Vec<Delta>>>, impl Fn(Delta) + Send + Sync) {
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    (got, move |d| g.lock().unwrap().push(d))
}

fn joined_text(deltas: &[Delta]) -> String {
    deltas
        .iter()
        .filter_map(|d| match d {
            Delta::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect()
}

async fn ask(
    client: &Client,
    history: &[Message],
    tools: &[ToolSpec],
) -> (Result<betty_core::Reply, ModelError>, Vec<Delta>) {
    let (got, on_delta) = recorder();
    let req = Request {
        system: "Be brief.",
        messages: history,
        tools,
        thinking_from: 0,
        max_tokens: Some(1000),
    };
    let r = client.call(req, &CallOptions::default(), &on_delta).await;
    let deltas = got.lock().unwrap().clone();
    (r, deltas)
}

#[tokio::test]
async fn chat_streams_text_thinking_and_counts() {
    let (url, seen) = serve(vec![sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "reasoning_content": "Let me "}}]}),
        json!({"choices": [{"delta": {"reasoning_content": "think."}}]}),
        json!({"choices": [{"delta": {"content": "Hello"}}]}),
        json!({"choices": [{"delta": {"content": " there."}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 120, "completion_tokens": 9,
               "prompt_tokens_details": {"cached_tokens": 100}},
               "timings": {"prompt_per_second": 650.5, "predicted_per_second": 27.25}}),
    ])])
    .await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, deltas) = ask(&client, &[Message::user("hi")], &[]).await;
    let r = r.unwrap();
    assert_eq!(r.text, "Hello there.");
    assert_eq!(r.thinking, "Let me think.");
    assert_eq!(r.stop, Stop::End);
    assert_eq!(
        (r.usage.prompt_tokens, r.usage.cached_tokens, r.usage.completion_tokens),
        (120, 100, 9)
    );
    assert_eq!(r.usage.read_tps, Some(650.5));
    assert_eq!(r.usage.write_tps, Some(27.25));
    assert_eq!(joined_text(&deltas), "Hello there.");
    assert!(matches!(deltas[0], Delta::Thinking(_)));

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path, "/v1/chat/completions");
    assert!(seen[0].headers.contains("x-test: yes"));
    assert_eq!(seen[0].body["model"], "test-model");
    assert_eq!(seen[0].body["stream"], true);
    assert_eq!(seen[0].body["messages"][0]["role"], "system");
}

#[tokio::test]
async fn chat_tool_call_arguments_arrive_in_pieces_and_stay_exact() {
    let (url, _) = serve(vec![sse(&[
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_9", "type": "function",
               "function": {"name": "write", "arguments": ""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"path\": \"notes.md\","}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "  \"content\": \"# Notes\"}"}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ])])
    .await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, deltas) = ask(&client, &[Message::user("write notes")], &write_tool()).await;
    let r = r.unwrap();
    assert_eq!(r.stop, Stop::ToolUse);
    assert_eq!(r.calls.len(), 1);
    assert_eq!(r.calls[0].id, "call_9");
    assert_eq!(
        r.calls[0].raw.as_deref(),
        Some("{\"path\": \"notes.md\",  \"content\": \"# Notes\"}")
    );
    assert!(!r.calls_from_text);
    let progress: Vec<&Delta> = deltas
        .iter()
        .filter(|d| matches!(d, Delta::ToolProgress { .. }))
        .collect();
    assert!(
        progress
            .iter()
            .any(|d| matches!(d, Delta::ToolProgress { path: Some(p), .. } if p == "notes.md"))
    );
}

#[tokio::test]
async fn chat_calls_written_as_text_are_picked_out_and_hidden_from_the_stream() {
    let (url, _) = serve(vec![sse(&[
        json!({"choices": [{"delta": {"content": "<think>plan</think>Saving it.\n<tool"}}]}),
        json!({"choices": [{"delta": {"content": "_call>\n{\"name\": \"write\", \"arguments\": {\"path\": \"a.txt\"}}\n</tool_call>"}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ])])
    .await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, deltas) = ask(&client, &[Message::user("save")], &write_tool()).await;
    let r = r.unwrap();
    assert!(r.calls_from_text);
    assert_eq!(r.calls[0].raw.as_deref(), Some("{\"path\": \"a.txt\"}"));
    assert_eq!(r.text, "Saving it.");
    assert_eq!(r.thinking, "plan");
    assert_eq!(r.stop, Stop::ToolUse);
    assert!(!joined_text(&deltas).contains("tool_call"));
}

#[tokio::test]
async fn a_stream_that_stops_early_is_an_error_not_a_short_reply() {
    let mut cut = sse(&[json!({"choices": [{"delta": {"content": "Half a sen"}}]})]);
    cut.chunks.pop(); // no [DONE], no finish_reason: the connection just closed
    let (url, _) = serve(vec![cut]).await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("hi")], &[]).await;
    assert!(matches!(r, Err(ModelError::Unreachable(m)) if m.contains("before the server finished")));
}

#[tokio::test]
async fn a_busy_server_is_tried_again_and_errors_are_read_out() {
    let mut busy = json_reply(503, json!({"error": {"message": "loading model"}}));
    busy.extra_headers.push(("retry-after", "0"));
    let ok = sse(&[json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]})]);
    let (url, seen) = serve(vec![busy, ok]).await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("hi")], &[]).await;
    assert_eq!(r.unwrap().text, "ok");
    assert_eq!(seen.lock().unwrap().len(), 2);

    let (url, _) = serve(vec![json_reply(
        400,
        json!({"error": {"message": "tools are not supported"}}),
    )])
    .await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("hi")], &[]).await;
    assert_eq!(
        r.unwrap_err(),
        ModelError::Server {
            status: Some(400),
            message: "tools are not supported".into()
        }
    );
}

#[tokio::test]
async fn a_reply_as_long_as_the_limit_counts_as_cut_off() {
    let (url, _) = serve(vec![sse(&[
        json!({"choices": [{"delta": {"content": "1 2 3"}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 1000}}),
    ])])
    .await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("count")], &[]).await;
    assert_eq!(r.unwrap().stop, Stop::Length);
}

#[tokio::test]
async fn ollamas_error_for_a_cut_off_call_becomes_a_cut_off_reply() {
    let (url, _) = serve(vec![json_reply(
        500,
        json!({"error": {"message": "llama-server returned invalid tool call arguments for \"write\": unexpected end of JSON input"}}),
    )])
    .await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("write it all")], &write_tool()).await;
    let r = r.unwrap();
    assert_eq!(r.stop, Stop::Length);
    assert_eq!(r.calls[0].name, "write");
    assert!(r.calls[0].args_broken());
}

#[tokio::test]
async fn chat_replies_that_are_not_streamed() {
    let (url, _) = serve(vec![json_reply(
        200,
        json!({"choices": [{"message": {"role": "assistant", "content": null,
               "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "write", "arguments": "{\"path\":\"b\"}"}}]},
               "finish_reason": "tool_calls"}],
               "usage": {"prompt_tokens": 5, "completion_tokens": 7}}),
    )])
    .await;
    let mut p = profile(Api::Chat, &url);
    p.stream = false;
    let client = Client::new(p).unwrap();
    let (r, _) = ask(&client, &[Message::user("hi")], &write_tool()).await;
    let r = r.unwrap();
    assert_eq!(r.calls[0].raw.as_deref(), Some("{\"path\":\"b\"}"));
    assert_eq!(r.usage.completion_tokens, 7);
}

#[tokio::test]
async fn messages_streams_signed_thinking_text_and_a_tool_call() {
    let (url, seen) = serve(vec![named_sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 20, "cache_read_input_tokens": 300,
               "cache_creation_input_tokens": 0, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Need a file."}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "c2ln"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Writing."}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "write", "input": {}}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"path\": "}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "\"x.md\"}"}}),
        json!({"type": "content_block_stop", "index": 2}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 42}}),
        json!({"type": "message_stop"}),
    ])])
    .await;
    let client = Client::new(profile(Api::Messages, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("go")], &write_tool()).await;
    let r = r.unwrap();
    assert_eq!(r.thinking, "Need a file.");
    assert_eq!(r.text, "Writing.");
    assert_eq!(r.calls[0].id, "toolu_1");
    assert_eq!(r.calls[0].args, json!({"path": "x.md"}));
    assert_eq!(r.stop, Stop::ToolUse);
    assert_eq!(
        (r.usage.prompt_tokens, r.usage.cached_tokens, r.usage.completion_tokens),
        (320, 300, 42)
    );
    let state = r.server_state.unwrap();
    assert_eq!(state["anthropic_blocks"][0]["signature"], "c2ln");

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path, "/v1/messages");
    assert!(seen[0].headers.contains("anthropic-version: 2023-06-01"));
    assert_eq!(seen[0].body["system"], "Be brief.");
    assert_eq!(seen[0].body["tools"][0]["input_schema"]["type"], "object");
}

#[tokio::test]
async fn messages_errors_inside_the_stream_are_reported() {
    let (url, _) = serve(vec![named_sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}}),
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ])])
    .await;
    let client = Client::new(profile(Api::Messages, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("go")], &[]).await;
    assert_eq!(
        r.unwrap_err(),
        ModelError::Server {
            status: None,
            message: "Overloaded".into()
        }
    );
}

#[tokio::test]
async fn responses_streams_reasoning_text_and_a_function_call() {
    let (url, seen) = serve(vec![named_sse(&[
        json!({"type": "response.created", "response": {"status": "in_progress"}}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Checking."}),
        json!({"type": "response.output_text.delta", "output_index": 1, "delta": "On it."}),
        json!({"type": "response.output_item.added", "output_index": 2,
               "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "write", "arguments": ""}}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 2, "delta": "{\"path\":"}),
        json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1", "output_index": 2, "delta": " \"y\"}"}),
        json!({"type": "response.function_call_arguments.done", "item_id": "fc_1", "output_index": 2, "arguments": "{\"path\": \"y\"}"}),
        json!({"type": "response.completed", "response": {"status": "completed",
               "usage": {"input_tokens": 50, "input_tokens_details": {"cached_tokens": 32}, "output_tokens": 12}}}),
    ])])
    .await;
    let client = Client::new(profile(Api::Responses, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("go")], &write_tool()).await;
    let r = r.unwrap();
    assert_eq!(r.thinking, "Checking.");
    assert_eq!(r.text, "On it.");
    assert_eq!(r.calls[0].id, "call_1");
    assert_eq!(r.calls[0].raw.as_deref(), Some("{\"path\": \"y\"}"));
    assert_eq!(r.stop, Stop::ToolUse);
    assert_eq!(
        (r.usage.prompt_tokens, r.usage.cached_tokens, r.usage.completion_tokens),
        (50, 32, 12)
    );

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path, "/v1/responses");
    assert_eq!(seen[0].body["instructions"], "Be brief.");
    assert_eq!(seen[0].body["store"], false);
}

#[tokio::test]
async fn responses_marks_a_reply_cut_off_by_the_limit() {
    let (url, _) = serve(vec![named_sse(&[
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "1, 2,"}),
        json!({"type": "response.incomplete", "response": {"status": "incomplete",
               "incomplete_details": {"reason": "max_output_tokens"}, "usage": {"input_tokens": 9, "output_tokens": 4}}}),
    ])])
    .await;
    let client = Client::new(profile(Api::Responses, &url)).unwrap();
    let (r, _) = ask(&client, &[Message::user("count")], &[]).await;
    assert_eq!(r.unwrap().stop, Stop::Length);
}

/// A tool that writes nothing and says it did.
struct FakeWrite;

impl Tool for FakeWrite {
    fn spec(&self) -> ToolSpec {
        write_tool().remove(0)
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move { ToolOutput::ok(format!("wrote {}", args["path"].as_str().unwrap_or("?"))) })
    }
}

#[tokio::test]
async fn the_whole_loop_sends_the_models_own_call_back_byte_for_byte() {
    let raw = "{\"path\": \"todo.txt\",   \"content\": \"milk\"}";
    let (url, seen) = serve(vec![
        sse(&[
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_a", "function": {"name": "write", "arguments": raw}}]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}],
                   "usage": {"prompt_tokens": 40, "completion_tokens": 15}}),
        ]),
        sse(&[json!({"choices": [{"delta": {"content": "Done."}, "finish_reason": "stop"}],
                     "usage": {"prompt_tokens": 70, "completion_tokens": 2}})]),
    ])
    .await;
    let client: Arc<dyn Model> = Arc::new(Client::new(profile(Api::Chat, &url)).unwrap());
    let mut agent = Agent::new(client, "Be brief.")
        .with_tools(vec![Arc::new(FakeWrite)])
        .with_approver(Arc::new(AllowAll));
    let end = agent.turn("add milk to my list", &Cancel::new()).await.unwrap();
    assert_eq!(end, EndReason::Done);

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let msgs = seen[1].body["messages"].as_array().unwrap().clone();
    let sent_back = &msgs[2]["tool_calls"][0]["function"]["arguments"];
    assert_eq!(sent_back, raw, "the call goes back exactly as the model wrote it");
    assert_eq!(
        msgs[3],
        json!({"role": "tool", "tool_call_id": "call_a", "content": "wrote todo.txt"})
    );
    // The second request's reply limit was sized from the first reply's real token count.
    assert!(seen[1].body["max_tokens"].as_u64().is_some());
}

fn read_tool() -> Vec<ToolSpec> {
    let mut tools = write_tool();
    tools.push(ToolSpec {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    });
    tools
}

#[tokio::test]
async fn parallel_calls_stay_apart_however_the_server_keys_them() {
    let call = |extra: Value| json!({"choices": [{"delta": {"tool_calls": [extra]}}]});
    let end = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]});
    // No index at all, each call in its own chunks, their pieces interleaved: the ids keep them apart.
    let no_index = sse(&[
        call(json!({"id": "a", "function": {"name": "read", "arguments": "{\"path\":"}})),
        call(json!({"id": "b", "function": {"name": "write", "arguments": "{\"path\":"}})),
        call(json!({"id": "a", "function": {"arguments": " \"x\"}"}})),
        call(json!({"id": "b", "function": {"arguments": " \"y\"}"}})),
        end.clone(),
    ]);
    // Every call under index 0, each with its own id: a new id is a new call.
    let reused_index = sse(&[
        call(json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": ""}})),
        call(json!({"index": 0, "function": {"arguments": "{\"path\": \"x\"}"}})),
        call(json!({"index": 0, "id": "b", "function": {"name": "write", "arguments": ""}})),
        call(json!({"index": 0, "function": {"arguments": "{\"path\": \"y\"}"}})),
        end.clone(),
    ]);
    // Proper indexes, pieces interleaved.
    let interleaved = sse(&[
        call(json!({"index": 0, "id": "a", "function": {"name": "read", "arguments": "{\"path\":"}})),
        call(json!({"index": 1, "id": "b", "function": {"name": "write", "arguments": "{\"path\":"}})),
        call(json!({"index": 0, "function": {"arguments": " \"x\"}"}})),
        call(json!({"index": 1, "function": {"arguments": " \"y\"}"}})),
        end,
    ]);
    for (what, reply) in [
        ("no index", no_index),
        ("reused index", reused_index),
        ("interleaved", interleaved),
    ] {
        let (url, _) = serve(vec![reply]).await;
        let client = Client::new(profile(Api::Chat, &url)).unwrap();
        let (r, _) = ask(&client, &[Message::user("both")], &read_tool()).await;
        let r = r.unwrap();
        let got: Vec<(&str, &str, Value)> = r
            .calls
            .iter()
            .map(|c| (c.id.as_str(), c.name.as_str(), c.args.clone()))
            .collect();
        assert_eq!(
            got,
            [
                ("a", "read", json!({"path": "x"})),
                ("b", "write", json!({"path": "y"}))
            ],
            "{what}"
        );
    }
}

#[tokio::test]
async fn text_after_a_call_written_as_text_is_kept_and_shown() {
    let (url, _) = serve(vec![sse(&[
        json!({"choices": [{"delta": {"content": "Reading it.\n<tool_call>{\"name\": \"read\", "}}]}),
        json!({"choices": [{"delta": {"content": "\"arguments\": {\"path\": \"a\"}}</tool_call>\nBack soon."}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    ])])
    .await;
    let client = Client::new(profile(Api::Chat, &url)).unwrap();
    let (r, deltas) = ask(&client, &[Message::user("read a")], &read_tool()).await;
    let r = r.unwrap();
    assert_eq!(r.calls.len(), 1);
    assert_eq!(r.text, "Reading it.\nBack soon.");
    let shown = joined_text(&deltas);
    assert!(
        shown.contains("Back soon.") && !shown.contains("tool_call"),
        "{shown:?}"
    );
}

#[tokio::test]
async fn parallel_tool_calls_turned_off_is_said_out_loud() {
    let ok = || sse(&[json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]})]);
    let (url, seen) = serve(vec![ok(), ok()]).await;
    let mut p = profile(Api::Chat, &url);
    p.parallel_tool_calls = false;
    let client = Client::new(p).unwrap();
    ask(&client, &[Message::user("hi")], &write_tool()).await.0.unwrap();
    let mut p = profile(Api::Responses, &url);
    p.parallel_tool_calls = false;
    let body = Client::new(p).unwrap().request_body(
        &Request {
            system: "",
            messages: &[Message::user("hi")],
            tools: &write_tool(),
            thinking_from: 0,
            max_tokens: None,
        },
        &CallOptions::default(),
    );
    assert_eq!(seen.lock().unwrap()[0].body["parallel_tool_calls"], false);
    assert_eq!(body["parallel_tool_calls"], false);
}

#[tokio::test]
async fn a_server_that_accepts_and_says_nothing_is_given_up_on() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock); // keep the connection open and never answer
        }
    });
    let mut p = profile(Api::Chat, &url);
    p.idle_timeout_s = 1;
    p.retries = 0;
    let client = Client::new(p).unwrap();
    let started = std::time::Instant::now();
    let (r, _) = ask(&client, &[Message::user("hi")], &[]).await;
    assert!(
        matches!(&r, Err(ModelError::Unreachable(m)) if m.contains("didn't answer")),
        "{r:?}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[tokio::test]
async fn header_values_take_keys_from_the_environment_and_debug_hides_them() {
    let home = std::env::var("HOME").expect("HOME is set when the tests run");
    let ok = sse(&[json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]})]);
    let (url, seen) = serve(vec![ok]).await;
    let mut p = profile(Api::Chat, &url);
    p.headers.insert("x-key".into(), "Key ${HOME}".into());
    p.api_key_env = "HOME".into();
    let client = Client::new(p).unwrap();
    let debug = format!("{client:?}");
    assert!(!debug.contains(&home), "{debug}");
    assert!(debug.contains("(hidden)"), "{debug}");
    ask(&client, &[Message::user("hi")], &[]).await.0.unwrap();
    assert!(
        seen.lock().unwrap()[0]
            .headers
            .contains(&format!("x-key: key {}", home.to_lowercase()))
    );

    let mut p = profile(Api::Chat, &url);
    p.headers
        .insert("x-key".into(), "${BETTY_TEST_SURELY_NOT_SET_9F3A}".into());
    let e = Client::new(p).unwrap_err().to_string();
    assert!(e.contains("BETTY_TEST_SURELY_NOT_SET_9F3A"), "{e}");
}
