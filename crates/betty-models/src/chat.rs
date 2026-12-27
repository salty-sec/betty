//! OpenAI chat completions: `POST {base_url}/chat/completions`.
//!
//! This is the API nearly every engine serves, so it is the one Betty leans on most. The request is the system
//! prompt as the first message, then the conversation; tools go in `tools` as functions. Each tool call goes back
//! with its arguments exactly as the model wrote them (`ToolCall::raw`), so the server's cached copy of the
//! conversation keeps matching (see `docs/decisions/0002-tool-calls-byte-for-byte.md`).
//!
//! The streamed reply is a series of `data:` events, each a chunk holding a small `delta` of text, thinking
//! (`reasoning_content`, or `reasoning` on some servers) or a tool call's arguments, ending with `data: [DONE]`. The
//! token counts come in a last chunk when asked for with `stream_options.include_usage`. llama.cpp's server and
//! Strata also send `timings`, with their own reading and writing speeds and how much of the prompt came from cache.

use crate::{
    client::{CallOptions, ToolChoice},
    collect::Collector,
    pictures,
    profile::{Profile, merge},
    sse::SseEvent,
    told,
};
use betty_core::{Message, ModelError, Request, Stop};
use serde_json::{Map, Value, json};

/// The request body.
pub fn body(profile: &Profile, req: &Request<'_>, opts: &CallOptions, stream: bool) -> Value {
    let mut body = Map::new();
    if !profile.model.is_empty() {
        body.insert("model".into(), json!(profile.model));
    }
    body.insert("messages".into(), Value::Array(messages(profile, req)));
    if let Some(max) = req.max_tokens {
        body.insert(profile.max_tokens_field.clone(), json!(max));
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {"name": t.name, "description": t.description, "parameters": t.parameters}
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        match opts.tool_choice {
            ToolChoice::Auto => {}
            ToolChoice::Required if profile.tool_choice => {
                body.insert("tool_choice".into(), json!("required"));
            }
            ToolChoice::Required => {}
            ToolChoice::None => {
                body.insert("tool_choice".into(), json!("none"));
            }
        }
        // Sent either way: servers allow several calls in one reply unless told not to.
        body.insert("parallel_tool_calls".into(), json!(profile.parallel_tool_calls));
    }
    body.insert("stream".into(), json!(stream));
    if stream {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    merge(&mut body, &profile.body);
    if let Some(effort) = profile.effort_fields() {
        merge(&mut body, effort);
    }
    merge(&mut body, &opts.extra);
    Value::Object(body)
}

/// The conversation in chat-completions form.
pub fn messages(profile: &Profile, req: &Request<'_>) -> Vec<Value> {
    let mut out = Vec::with_capacity(req.messages.len() + 1);
    if !req.system.is_empty() {
        out.push(json!({"role": "system", "content": req.system}));
    }
    // Pictures from a run of tool results wait here until the run ends: a user message can't go between them.
    let mut tool_run: Vec<&Message> = Vec::new();
    let text_part = |t: &str| json!({"type": "text", "text": t});
    let image_part = |i: &betty_core::Image| json!({"type": "image_url", "image_url": {"url": pictures::data_url(i)}});
    for (i, m) in req.messages.iter().enumerate() {
        if !matches!(m, Message::Tool { .. }) {
            pictures::flush_tool_run(profile.vision, &mut tool_run, &mut out, text_part, image_part);
        }
        match m {
            Message::User { .. } if m.came_while_working() => {
                let words = told::marked(m, profile.vision);
                let field = |v: &Value| (v["role"] == "tool" || v["role"] == "user").then_some("content");
                if !told::add_to_last(&mut out, field, &words, text_part) {
                    out.push(json!({"role": "user", "content": words}));
                }
                if let Some(pictures) = pictures::with_message(m, profile.vision, text_part, image_part) {
                    out.push(pictures);
                }
            }
            Message::User { .. } => {
                let content = pictures::user_content(m, profile.vision, text_part, image_part);
                out.push(json!({"role": "user", "content": content}));
            }
            Message::Assistant {
                text, thinking, calls, ..
            } => {
                let mut msg = Map::new();
                msg.insert("role".into(), json!("assistant"));
                let content = if text.is_empty() && !calls.is_empty() {
                    Value::Null
                } else {
                    json!(text)
                };
                msg.insert("content".into(), content);
                if profile.send_thinking && i >= req.thinking_from && !thinking.is_empty() {
                    msg.insert("reasoning_content".into(), json!(thinking));
                }
                if !calls.is_empty() {
                    let calls: Vec<Value> = calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": {"name": c.name, "arguments": args_to_send(c)}
                            })
                        })
                        .collect();
                    msg.insert("tool_calls".into(), Value::Array(calls));
                }
                out.push(Value::Object(msg));
            }
            Message::Tool {
                call_id,
                output,
                images,
                ..
            } => {
                let content = pictures::tool_output(output, images, profile.vision);
                out.push(json!({"role": "tool", "tool_call_id": call_id, "content": content}));
                tool_run.push(m);
            }
        }
    }
    pictures::flush_tool_run(profile.vision, &mut tool_run, &mut out, text_part, image_part);
    out
}

/// A call's arguments as they go back to a server, never empty: a call with no arguments goes back as `{}`. Servers
/// that render the conversation with a chat template parse every call's arguments, and llama.cpp's server refuses
/// the whole request (HTTP 500) over an empty string.
pub(crate) fn args_to_send(call: &betty_core::ToolCall) -> String {
    let args = call.args_to_send();
    if args.trim().is_empty() { "{}".to_string() } else { args }
}

/// Reads the streamed reply.
#[derive(Debug, Default)]
pub(crate) struct ChatStream {
    finished: bool,
    done: bool,
    /// For servers that leave out a call's `index`: the key given to each call id, and the call last named.
    id_keys: std::collections::HashMap<String, u64>,
    last_key: Option<u64>,
}

/// Keys given to calls by their id start here, well clear of any `index` a server sends.
const ID_KEYS: u64 = 1 << 32;

impl ChatStream {
    pub(crate) fn event(&mut self, ev: &SseEvent, col: &mut Collector<'_>) -> Result<(), ModelError> {
        let data = ev.data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        if data.is_empty() {
            return Ok(());
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ModelError::BadReply(format!("a streamed chunk wasn't JSON ({e}): {data}")))?;
        check_error(&v)?;
        if let Some(choice) = v.get("choices").and_then(|c| c.get(0)) {
            if let Some(delta) = choice.get("delta") {
                if let Some(t) = thinking_of(delta) {
                    col.thinking(t);
                }
                if let Some(t) = delta.get("content").and_then(Value::as_str) {
                    col.text(t);
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for (pos, call) in calls.iter().enumerate() {
                        let f = call.get("function");
                        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                        let key = self.key(call.get("index").and_then(Value::as_u64), id, pos);
                        let name = f.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("");
                        col.call_start(key, id, name);
                        match f.and_then(|f| f.get("arguments")) {
                            Some(Value::String(piece)) => col.call_args(key, piece),
                            // A server that sends the arguments as an object sends them whole.
                            Some(obj @ Value::Object(_)) => col.call_args_done(key, &obj.to_string()),
                            _ => {}
                        }
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                col.stop = stop_of(reason);
                self.finished = true;
            }
        }
        usage(&v, col);
        Ok(())
    }

    /// The key a streamed call's pieces are gathered under: its `index` when the server sends one (a new id under an
    /// index already in use starts a new call; see [`Collector::call_start`]). Without an index, the call's id, so
    /// that calls sent one per chunk stay apart; and a piece with neither belongs to the call last named, or failing
    /// that to its place in the chunk.
    fn key(&mut self, index: Option<u64>, id: &str, pos: usize) -> u64 {
        let key = match index {
            Some(i) => i,
            None if !id.is_empty() => {
                let next = ID_KEYS + self.id_keys.len() as u64;
                *self.id_keys.entry(id.to_string()).or_insert(next)
            }
            None => self.last_key.unwrap_or(pos as u64),
        };
        self.last_key = Some(key);
        key
    }

    /// The reply arrived whole, rather than being cut off by a broken connection.
    pub(crate) fn complete(&self) -> bool {
        self.done || self.finished
    }
}

/// Reads a reply that wasn't streamed.
pub(crate) fn whole(v: &Value, col: &mut Collector<'_>) -> Result<(), ModelError> {
    check_error(v)?;
    let choice = v
        .get("choices")
        .and_then(|c| c.get(0))
        .ok_or_else(|| ModelError::BadReply(format!("the reply has no choices: {}", clip(&v.to_string()))))?;
    let msg = choice.get("message").cloned().unwrap_or(Value::Null);
    if let Some(t) = thinking_of(&msg) {
        col.thinking(t);
    }
    if let Some(t) = msg.get("content").and_then(Value::as_str) {
        col.text(t);
    }
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for (i, call) in calls.iter().enumerate() {
            let f = call.get("function");
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let name = f.and_then(|f| f.get("name")).and_then(Value::as_str).unwrap_or("");
            let args = match f.and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string(),
            };
            col.call_whole(i as u64, id, name, &args);
        }
    }
    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        col.stop = stop_of(reason);
    }
    usage(v, col);
    Ok(())
}

fn thinking_of(v: &Value) -> Option<&str> {
    v.get("reasoning_content")
        .and_then(Value::as_str)
        .or_else(|| v.get("reasoning").and_then(Value::as_str))
}

/// Why a reply stopped, from the reason a server gives. Chat completions and Anthropic Messages word it differently,
/// and some servers mix the two, so one list serves both.
pub(crate) fn stop_of(reason: &str) -> Stop {
    match reason {
        "stop" | "eos" | "end_turn" | "stop_sequence" => Stop::End,
        "tool_calls" | "function_call" | "tool_use" => Stop::ToolUse,
        "length" | "max_tokens" | "model_context_window_exceeded" => Stop::Length,
        _ => Stop::Other,
    }
}

/// Token counts, from `usage` and (on llama.cpp's server and Strata) `timings`.
fn usage(v: &Value, col: &mut Collector<'_>) {
    let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64);
    if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
        if let Some(n) = num(u, "prompt_tokens") {
            col.usage.prompt_tokens = n;
        }
        if let Some(n) = num(u, "completion_tokens") {
            col.usage.completion_tokens = n;
        }
        if let Some(n) = u.get("prompt_tokens_details").and_then(|d| num(d, "cached_tokens")) {
            col.usage.cached_tokens = n;
        }
    }
    if let Some(t) = v.get("timings").filter(|t| t.is_object()) {
        let rate = |k: &str| t.get(k).and_then(Value::as_f64).filter(|r| r.is_finite() && *r > 0.0);
        if let Some(r) = rate("prompt_per_second") {
            col.usage.read_tps = Some(r);
        }
        if let Some(r) = rate("predicted_per_second") {
            col.usage.write_tps = Some(r);
        }
        if col.usage.cached_tokens == 0
            && let Some(n) = num(t, "cache_n")
        {
            col.usage.cached_tokens = n;
        }
        if col.usage.prompt_tokens == 0
            && let Some(n) = num(t, "prompt_n")
        {
            col.usage.prompt_tokens = n + num(t, "cache_n").unwrap_or(0);
        }
        if col.usage.completion_tokens == 0
            && let Some(n) = num(t, "predicted_n")
        {
            col.usage.completion_tokens = n;
        }
    }
}

/// An error reported inside a reply that otherwise looked fine (some servers report errors mid-stream this way).
pub(crate) fn check_error(v: &Value) -> Result<(), ModelError> {
    match v.get("error") {
        None | Some(Value::Null) => Ok(()),
        Some(e) => Err(ModelError::Server {
            status: None,
            message: error_text(e),
        }),
    }
}

/// The readable part of an error object: `{"message": ...}`, a bare string, or the whole thing.
pub(crate) fn error_text(e: &Value) -> String {
    match e {
        Value::String(s) => s.clone(),
        Value::Object(o) => o
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| clip(&e.to_string())),
        other => clip(&other.to_string()),
    }
}

pub(crate) fn clip(s: &str) -> String {
    betty_core::tool::clip_middle(s, 600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use betty_core::{ToolCall, ToolSpec};

    fn profile() -> Profile {
        Profile::builtin("llama-cpp").unwrap()
    }

    #[test]
    fn tool_calls_go_back_byte_for_byte_and_thinking_from_where_it_is_wanted() {
        let raw = "{\"path\": \"a.txt\",   \"content\": \"x\"}";
        let history = vec![
            Message::user("first"),
            Message::Assistant {
                text: "ok".into(),
                thinking: "old thoughts".into(),
                calls: vec![],
                server_state: None,
            },
            Message::user("second"),
            Message::Assistant {
                text: String::new(),
                thinking: "new thoughts".into(),
                calls: vec![ToolCall::from_raw("c1", "write", raw)],
                server_state: None,
            },
            Message::Tool {
                call_id: "c1".into(),
                name: "write".into(),
                output: "done".into(),
                is_error: false,
                images: Vec::new(),
            },
        ];
        let tools = [ToolSpec {
            name: "write".into(),
            description: "Write a file.".into(),
            parameters: json!({"type": "object"}),
        }];
        let req = Request {
            system: "Be brief.",
            messages: &history,
            tools: &tools,
            thinking_from: 2,
            max_tokens: Some(100),
        };
        let mut p = profile();
        p.send_thinking = true;
        let body = body(&p, &req, &CallOptions::default(), true);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0], json!({"role": "system", "content": "Be brief."}));
        assert!(
            msgs[2].get("reasoning_content").is_none(),
            "thinking from before isn't sent"
        );
        assert_eq!(msgs[4]["reasoning_content"], "new thoughts");
        assert_eq!(msgs[4]["content"], Value::Null);
        assert_eq!(msgs[4]["tool_calls"][0]["function"]["arguments"], raw);
        assert_eq!(
            msgs[5],
            json!({"role": "tool", "tool_call_id": "c1", "content": "done"})
        );
        assert_eq!(body["max_tokens"], 100);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["tools"][0]["function"]["name"], "write");
        // The serialised request holds the raw text exactly, escaped as a JSON string.
        let text = serde_json::to_string(&body).unwrap();
        assert!(text.contains(&serde_json::to_string(raw).unwrap()));
    }

    #[test]
    fn a_call_with_empty_arguments_goes_back_as_an_empty_object() {
        assert_eq!(args_to_send(&ToolCall::from_raw("c", "list", "")), "{}");
        assert_eq!(args_to_send(&ToolCall::from_raw("c", "list", "  ")), "{}");
        assert_eq!(
            args_to_send(&ToolCall::from_raw("c", "read", "{\"a\": 1}")),
            "{\"a\": 1}"
        );
    }

    #[test]
    fn tool_choice_is_sent_only_when_the_server_honours_it() {
        let tools = [ToolSpec {
            name: "t".into(),
            description: String::new(),
            parameters: json!({"type": "object"}),
        }];
        let history = [Message::user("hi")];
        let req = Request {
            system: "",
            messages: &history,
            tools: &tools,
            thinking_from: 0,
            max_tokens: None,
        };
        let opts = CallOptions {
            tool_choice: ToolChoice::Required,
            ..CallOptions::default()
        };
        let mut p = profile();
        assert_eq!(body(&p, &req, &opts, false)["tool_choice"], "required");
        p.tool_choice = false;
        assert!(body(&p, &req, &opts, false).get("tool_choice").is_none());
    }
}
