//! Anthropic Messages: `POST {base_url}/messages`.
//!
//! The system prompt sits at the top level rather than in the conversation, each message holds a list of content
//! blocks (`text`, `thinking`, `tool_use`, `tool_result`), and tool results go back inside a user message. The reply
//! limit, `max_tokens`, is required.
//!
//! Two things need care:
//!
//! - **Thinking signatures.** When a model thinks before calling a tool, Anthropic's API wants that thinking sent back,
//!   with the signature it came with, on the next request of the same turn. Betty keeps the thinking blocks exactly as
//!   they arrived in the reply's `server_state` and sends them back untouched. Thinking from earlier turns isn't sent
//!   unless the profile says so (`keep_thinking`).
//! - **Prompt caching.** Anthropic's cloud API caches only what a request marks with `cache_control`. With
//!   `cache_marks` on, Betty marks the system prompt, the last tool and the newest message, so each request reads the
//!   conversation so far from cache. Local servers cache by themselves and need no marks.
//!
//! Tool calls go back as `tool_use` blocks whose `input` is a JSON object, not text, so `ToolCall::raw` can't be sent
//! byte for byte here. The model's key order is still kept. A server behind this API renders the call through its
//! own template, so the spacing it caches is its own and stays the same from one request to the next.

use crate::{
    chat::{check_error, clip, error_text, stop_of},
    client::{CallOptions, ToolChoice},
    collect::Collector,
    pictures,
    profile::{Profile, merge},
    sse::SseEvent,
    told,
};
use betty_core::{Message, ModelError, Request};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// The key under which thinking blocks are kept in `server_state`.
const STATE_KEY: &str = "anthropic_blocks";

/// The request body.
pub fn body(profile: &Profile, req: &Request<'_>, opts: &CallOptions, stream: bool) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(profile.model));
    body.insert("max_tokens".into(), json!(req.max_tokens.unwrap_or(profile.max_reply)));
    if !req.system.is_empty() {
        if profile.cache_marks {
            body.insert(
                "system".into(),
                json!([{"type": "text", "text": req.system, "cache_control": {"type": "ephemeral"}}]),
            );
        } else {
            body.insert("system".into(), json!(req.system));
        }
    }
    let mut msgs = messages(req, profile.vision);
    if profile.cache_marks
        && let Some(block) = msgs
            .last_mut()
            .and_then(|m| m.get_mut("content"))
            .and_then(Value::as_array_mut)
            .and_then(|c| c.last_mut())
            .and_then(Value::as_object_mut)
    {
        block.insert("cache_control".into(), json!({"type": "ephemeral"}));
    }
    body.insert("messages".into(), Value::Array(msgs));
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters}))
            .collect();
        if profile.cache_marks
            && let Some(Value::Object(last)) = tools.last_mut()
        {
            last.insert("cache_control".into(), json!({"type": "ephemeral"}));
        }
        body.insert("tools".into(), Value::Array(tools));
        let parallel = profile.parallel_tool_calls;
        match opts.tool_choice {
            ToolChoice::Required if profile.tool_choice => {
                body.insert(
                    "tool_choice".into(),
                    json!({"type": "any", "disable_parallel_tool_use": !parallel}),
                );
            }
            ToolChoice::None => {
                body.insert("tool_choice".into(), json!({"type": "none"}));
            }
            _ if !parallel => {
                body.insert(
                    "tool_choice".into(),
                    json!({"type": "auto", "disable_parallel_tool_use": true}),
                );
            }
            _ => {}
        }
    }
    body.insert("stream".into(), json!(stream));
    merge(&mut body, &profile.body);
    if let Some(effort) = profile.effort_fields() {
        merge(&mut body, effort);
    }
    merge(&mut body, &opts.extra);
    fit_thinking(&mut body);
    Value::Object(body)
}

/// The smallest thinking budget Anthropic's API takes.
const MIN_THINKING_BUDGET: u64 = 1024;

/// Make a thinking budget (from an effort level or the profile's body) fit the request, because Anthropic's API
/// refuses the whole request otherwise. The budget must be at least 1,024 tokens and less than `max_tokens`, and the
/// loop shrinks `max_tokens` to the room left in the context (and `betty check` asks for tiny replies), so the
/// budget is lowered to `max_tokens - 1`, or thinking is left out of this call when there isn't room for the
/// smallest budget. Thinking is also left out when the request makes the model call a tool, which the API refuses
/// with thinking on.
fn fit_thinking(body: &mut Map<String, Value>) {
    let enabled = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t == "enabled");
    if !enabled {
        return;
    }
    let forced = body
        .get("tool_choice")
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t == "any" || t == "tool");
    let max = body.get("max_tokens").and_then(Value::as_u64).unwrap_or(0);
    if forced || max <= MIN_THINKING_BUDGET {
        body.remove("thinking");
        return;
    }
    if let Some(thinking) = body.get_mut("thinking").and_then(Value::as_object_mut)
        && thinking
            .get("budget_tokens")
            .and_then(Value::as_u64)
            .is_some_and(|b| b >= max)
    {
        thinking.insert("budget_tokens".into(), json!(max - 1));
    }
}

/// An Anthropic picture block.
fn image_block(image: &betty_core::Image) -> Value {
    json!({"type": "image", "source": {"type": "base64", "media_type": image.media_type, "data": image.data}})
}

/// The conversation as Anthropic messages. Tool results, and anything the user says straight after them, share one
/// user message, because the API wants user and assistant messages to take turns. Pictures go in their own blocks
/// when `vision` is on, and as notes in their place when it isn't.
pub fn messages(req: &Request<'_>, vision: bool) -> Vec<Value> {
    let mut out: Vec<(String, Vec<Value>)> = Vec::new();
    let mut push = |role: &str, blocks: Vec<Value>| match out.last_mut() {
        Some((r, have)) if r == role && role == "user" => have.extend(blocks),
        _ => out.push((role.to_string(), blocks)),
    };
    for (i, m) in req.messages.iter().enumerate() {
        match m {
            Message::User { .. } => {
                let images = m.images();
                let marked = m.came_while_working().then(|| told::marked(m, vision));
                if let Some(words) = marked.as_ref().filter(|_| images.is_empty() || !vision) {
                    push("user", vec![json!({"type": "text", "text": words})]);
                } else if images.is_empty() {
                    push("user", vec![json!({"type": "text", "text": m.user_text()})]);
                } else if vision {
                    let mut blocks = Vec::new();
                    let text = marked.unwrap_or_else(|| m.user_text());
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                    blocks.extend(images.into_iter().map(image_block));
                    push("user", blocks);
                } else {
                    push(
                        "user",
                        vec![json!({"type": "text", "text": pictures::text_with_notes(m)})],
                    );
                }
            }
            Message::Assistant {
                text,
                calls,
                server_state,
                ..
            } => {
                let mut blocks = Vec::new();
                if i >= req.thinking_from
                    && let Some(kept) = server_state
                        .as_ref()
                        .and_then(|s| s.get(STATE_KEY))
                        .and_then(Value::as_array)
                {
                    blocks.extend(kept.iter().cloned());
                }
                if !text.is_empty() {
                    blocks.push(json!({"type": "text", "text": text}));
                }
                for c in calls {
                    let input = if c.args.is_object() { c.args.clone() } else { json!({}) };
                    blocks.push(json!({"type": "tool_use", "id": c.id, "name": c.name, "input": input}));
                }
                if blocks.is_empty() {
                    // The API refuses an empty assistant message; this only happens if a model said nothing at all.
                    blocks.push(json!({"type": "text", "text": "(empty reply)"}));
                }
                push("assistant", blocks);
            }
            Message::Tool {
                call_id,
                output,
                is_error,
                images,
                ..
            } => {
                let output = &*told::unmarked(output);
                let content = if images.is_empty() {
                    json!(output)
                } else if vision {
                    let mut blocks = vec![json!({"type": "text", "text": output})];
                    blocks.extend(images.iter().map(image_block));
                    Value::Array(blocks)
                } else {
                    json!(pictures::output_with_notes(output, images))
                };
                let mut block = json!({"type": "tool_result", "tool_use_id": call_id, "content": content});
                if *is_error {
                    block["is_error"] = json!(true);
                }
                push("user", vec![block]);
            }
        }
    }
    out.into_iter()
        .map(|(role, content)| json!({"role": role, "content": content}))
        .collect()
}

#[derive(Debug, Default)]
struct Block {
    kind: String,
    thinking: String,
    signature: String,
    redacted: Option<Value>,
    start_input: Option<Value>,
}

/// Reads the streamed reply.
#[derive(Debug, Default)]
pub(crate) struct MessagesStream {
    blocks: BTreeMap<u64, Block>,
    done: bool,
}

impl MessagesStream {
    pub(crate) fn event(&mut self, ev: &SseEvent, col: &mut Collector<'_>) -> Result<(), ModelError> {
        let data = ev.data.trim();
        if data.is_empty() {
            return Ok(());
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ModelError::BadReply(format!("a streamed event wasn't JSON ({e}): {data}")))?;
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(ev.event.as_str());
        let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
        match kind {
            "message_start" => {
                if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                    usage(u, col);
                }
            }
            "content_block_start" => {
                let b = v.get("content_block").cloned().unwrap_or(Value::Null);
                let btype = b.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                let mut block = Block {
                    kind: btype.clone(),
                    ..Block::default()
                };
                match btype.as_str() {
                    "text" => col.text(b.get("text").and_then(Value::as_str).unwrap_or("")),
                    "thinking" => {
                        let t = b.get("thinking").and_then(Value::as_str).unwrap_or("");
                        block.thinking.push_str(t);
                        col.thinking(t);
                    }
                    "redacted_thinking" => block.redacted = Some(b.clone()),
                    "tool_use" => {
                        let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        col.call_start(index, id, name);
                        block.start_input = b
                            .get("input")
                            .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
                            .cloned();
                    }
                    _ => {}
                }
                self.blocks.insert(index, block);
            }
            "content_block_delta" => {
                let d = v.get("delta").cloned().unwrap_or(Value::Null);
                let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                match d.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text_delta" => col.text(&s("text")),
                    "thinking_delta" => {
                        let t = s("thinking");
                        self.blocks.entry(index).or_default().thinking.push_str(&t);
                        col.thinking(&t);
                    }
                    "signature_delta" => self
                        .blocks
                        .entry(index)
                        .or_default()
                        .signature
                        .push_str(&s("signature")),
                    "input_json_delta" => col.call_args(index, &s("partial_json")),
                    _ => {}
                }
            }
            "content_block_stop" => {
                if let Some(input) = self.blocks.get_mut(&index).and_then(|b| b.start_input.take()) {
                    col.call_args_done(index, &input.to_string());
                }
            }
            "message_delta" => {
                if let Some(reason) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    col.stop = stop_of(reason);
                }
                if let Some(u) = v.get("usage") {
                    usage(u, col);
                }
            }
            "message_stop" => self.done = true,
            "error" => {
                return Err(ModelError::Server {
                    status: None,
                    message: error_text(v.get("error").unwrap_or(&v)),
                });
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn complete(&self) -> bool {
        self.done
    }

    /// Keep the thinking blocks that must go back with this reply.
    pub(crate) fn end(self, col: &mut Collector<'_>) {
        let kept: Vec<Value> = self
            .blocks
            .into_values()
            .filter_map(|b| match b.kind.as_str() {
                "thinking" if !b.signature.is_empty() => {
                    Some(json!({"type": "thinking", "thinking": b.thinking, "signature": b.signature}))
                }
                "redacted_thinking" => b.redacted,
                _ => None,
            })
            .collect();
        if !kept.is_empty() {
            col.server_state = Some(json!({ STATE_KEY: kept }));
        }
    }
}

/// Reads a reply that wasn't streamed.
pub(crate) fn whole(v: &Value, col: &mut Collector<'_>) -> Result<(), ModelError> {
    if v.get("type").and_then(Value::as_str) == Some("error") {
        return Err(ModelError::Server {
            status: None,
            message: error_text(v.get("error").unwrap_or(v)),
        });
    }
    check_error(v)?;
    let content = v
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| ModelError::BadReply(format!("the reply has no content: {}", clip(&v.to_string()))))?;
    let mut kept = Vec::new();
    for (i, b) in content.iter().enumerate() {
        match b.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => col.text(b.get("text").and_then(Value::as_str).unwrap_or("")),
            "thinking" => {
                col.thinking(b.get("thinking").and_then(Value::as_str).unwrap_or(""));
                if b.get("signature")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    kept.push(b.clone());
                }
            }
            "redacted_thinking" => kept.push(b.clone()),
            "tool_use" => {
                let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                let input = b.get("input").cloned().unwrap_or(json!({}));
                col.call_whole(i as u64, id, name, &input.to_string());
            }
            _ => {}
        }
    }
    if !kept.is_empty() {
        col.server_state = Some(json!({ STATE_KEY: kept }));
    }
    if let Some(reason) = v.get("stop_reason").and_then(Value::as_str) {
        col.stop = stop_of(reason);
    }
    if let Some(u) = v.get("usage") {
        usage(u, col);
    }
    Ok(())
}

/// Anthropic counts the prompt in three parts: read fresh, read from cache, and written to cache. Betty's prompt size
/// is all three; its cached count is the part read from cache.
fn usage(u: &Value, col: &mut Collector<'_>) {
    let n = |k: &str| u.get(k).and_then(Value::as_u64);
    if let Some(input) = n("input_tokens") {
        col.usage.prompt_tokens =
            input + n("cache_read_input_tokens").unwrap_or(0) + n("cache_creation_input_tokens").unwrap_or(0);
        col.usage.cached_tokens = n("cache_read_input_tokens").unwrap_or(0);
    }
    if let Some(out) = n("output_tokens") {
        col.usage.completion_tokens = out;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use betty_core::{ToolCall, ToolSpec};

    #[test]
    fn tool_results_share_a_user_message_and_signed_thinking_goes_back() {
        let state = json!({STATE_KEY: [{"type": "thinking", "thinking": "plan", "signature": "sig"}]});
        let history = vec![
            Message::user("go"),
            Message::Assistant {
                text: String::new(),
                thinking: "plan".into(),
                calls: vec![
                    ToolCall::from_raw("a", "read", "{\"path\": \"x\", \"n\": 1}"),
                    ToolCall::from_raw("b", "read", "{\"path\": \"y\"}"),
                ],
                server_state: Some(state),
            },
            Message::Tool {
                call_id: "a".into(),
                name: "read".into(),
                output: "one".into(),
                is_error: false,
                images: Vec::new(),
            },
            Message::Tool {
                call_id: "b".into(),
                name: "read".into(),
                output: "no such file".into(),
                is_error: true,
                images: Vec::new(),
            },
        ];
        let tools = [ToolSpec {
            name: "read".into(),
            description: "Read.".into(),
            parameters: json!({"type": "object"}),
        }];
        let req = Request {
            system: "sys",
            messages: &history,
            tools: &tools,
            thinking_from: 0,
            max_tokens: Some(50),
        };
        let mut profile = Profile::builtin("anthropic").unwrap();
        profile.cache_marks = true;
        let body = body(&profile, &req, &CallOptions::default(), true);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["content"][0]["signature"], "sig");
        assert_eq!(msgs[1]["content"][1]["input"], json!({"path": "x", "n": 1}));
        let keys: Vec<&String> = msgs[1]["content"][1]["input"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["path", "n"], "the model's key order is kept");
        assert_eq!(msgs[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[2]["content"][1]["is_error"], true);
        assert_eq!(msgs[2]["content"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["max_tokens"], 50);
    }

    #[test]
    fn a_thinking_budget_is_fitted_to_the_reply_limit() {
        let history = [Message::user("hi")];
        let tools = [ToolSpec {
            name: "read".into(),
            description: "Read.".into(),
            parameters: json!({"type": "object"}),
        }];
        let mut profile = Profile::builtin("anthropic").unwrap();
        profile.effort_level = "high".into(); // a budget of 16,000 tokens
        let req = |max| Request {
            system: "",
            messages: &history,
            tools: &tools,
            thinking_from: 0,
            max_tokens: Some(max),
        };
        let opts = CallOptions::default();
        // Room for the whole budget: unchanged.
        let b = body(&profile, &req(32_000), &opts, false);
        assert_eq!(b["thinking"]["budget_tokens"], 16_000);
        // Less room than the budget: the budget shrinks to just under the limit.
        let b = body(&profile, &req(5_000), &opts, false);
        assert_eq!(b["thinking"]["budget_tokens"], 4_999);
        assert_eq!(b["thinking"]["type"], "enabled");
        // No room for the smallest budget (as in `betty check`'s 16-token reply): no thinking for this call.
        let b = body(&profile, &req(1_024), &opts, false);
        assert!(b.get("thinking").is_none());
        let b = body(&profile, &req(16), &opts, false);
        assert!(b.get("thinking").is_none());
        // Making the model call a tool can't go with thinking.
        let forced = CallOptions {
            tool_choice: ToolChoice::Required,
            ..CallOptions::default()
        };
        let b = body(&profile, &req(32_000), &forced, false);
        assert_eq!(b["tool_choice"]["type"], "any");
        assert!(b.get("thinking").is_none());
        // Thinking turned off is left as it is.
        profile.effort_level = "low".into();
        let b = body(&profile, &req(16), &opts, false);
        assert_eq!(b["thinking"]["type"], "disabled");
    }
}
