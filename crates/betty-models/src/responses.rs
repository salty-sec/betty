//! OpenAI Responses: `POST {base_url}/responses`.
//!
//! The system prompt goes in `instructions`, and the conversation in `input` as a list of items: messages,
//! `function_call` items for the model's tool calls (arguments sent back as the model wrote them) and
//! `function_call_output` items for their results. Betty keeps the conversation itself, so it asks the server not to
//! store anything (`store: false`).
//!
//! The streamed reply is a series of named events: text and reasoning arrive as `*.delta` events, a tool call opens
//! with `response.output_item.added` and its arguments follow as `response.function_call_arguments.delta`, and
//! `response.completed` (or `response.incomplete`, when the reply limit was reached) carries the token counts.
//!
//! A model's reasoning can be sent back between tool calls when the server hands it over encrypted
//! (`encrypted_reasoning` in the profile, for OpenAI's cloud); those reasoning items are kept in the reply's
//! `server_state` and sent back untouched during the same turn.

use crate::{
    chat::{check_error, clip, error_text},
    client::{CallOptions, ToolChoice},
    collect::Collector,
    pictures,
    profile::{Profile, merge},
    sse::SseEvent,
};
use betty_core::{Message, ModelError, Request, Stop};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

const STATE_KEY: &str = "responses_reasoning";

/// The request body.
pub fn body(profile: &Profile, req: &Request<'_>, opts: &CallOptions, stream: bool) -> Value {
    let mut body = Map::new();
    if !profile.model.is_empty() {
        body.insert("model".into(), json!(profile.model));
    }
    if !req.system.is_empty() {
        body.insert("instructions".into(), json!(req.system));
    }
    body.insert("input".into(), Value::Array(input(req, profile.vision)));
    if let Some(max) = req.max_tokens {
        body.insert("max_output_tokens".into(), json!(max));
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description,
                       "parameters": t.parameters, "strict": false})
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        match opts.tool_choice {
            ToolChoice::Required if profile.tool_choice => {
                body.insert("tool_choice".into(), json!("required"));
            }
            ToolChoice::None => {
                body.insert("tool_choice".into(), json!("none"));
            }
            _ => {}
        }
        if profile.parallel_tool_calls {
            body.insert("parallel_tool_calls".into(), json!(true));
        }
    }
    body.insert("store".into(), json!(profile.store));
    if profile.encrypted_reasoning {
        body.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    body.insert("stream".into(), json!(stream));
    merge(&mut body, &profile.body);
    if let Some(effort) = profile.effort_fields() {
        merge(&mut body, effort);
    }
    merge(&mut body, &opts.extra);
    Value::Object(body)
}

/// The conversation as Responses input items. Pictures go as `input_image` parts when `vision` is on, and as notes in
/// their place when it isn't.
pub fn input(req: &Request<'_>, vision: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut tool_run: Vec<&Message> = Vec::new();
    let flush = |run: &mut Vec<&Message>, out: &mut Vec<Value>| {
        if vision
            && let Some(m) = pictures::after_tool_results(
                run,
                |t| json!({"type": "input_text", "text": t}),
                |i| json!({"type": "input_image", "image_url": pictures::data_url(i)}),
            )
        {
            out.push(m);
        }
        run.clear();
    };
    for (i, m) in req.messages.iter().enumerate() {
        if !matches!(m, Message::Tool { .. }) {
            flush(&mut tool_run, &mut out);
        }
        match m {
            Message::User { .. } => {
                let images = m.images();
                let content = if images.is_empty() {
                    json!(m.user_text())
                } else if vision {
                    let mut parts = Vec::new();
                    let text = m.user_text();
                    if !text.is_empty() {
                        parts.push(json!({"type": "input_text", "text": text}));
                    }
                    for image in images {
                        parts.push(json!({"type": "input_image", "image_url": pictures::data_url(image)}));
                    }
                    Value::Array(parts)
                } else {
                    json!(pictures::text_with_notes(m))
                };
                out.push(json!({"role": "user", "content": content}));
            }
            Message::Assistant {
                text,
                calls,
                server_state,
                ..
            } => {
                if i >= req.turn_start
                    && let Some(kept) = server_state
                        .as_ref()
                        .and_then(|s| s.get(STATE_KEY))
                        .and_then(Value::as_array)
                {
                    out.extend(kept.iter().cloned());
                }
                if !text.is_empty() {
                    out.push(json!({"role": "assistant", "content": text}));
                }
                for c in calls {
                    out.push(
                        json!({"type": "function_call", "call_id": c.id, "name": c.name, "arguments": c.args_to_send()}),
                    );
                }
            }
            Message::Tool {
                call_id,
                output,
                images,
                ..
            } => {
                let output = if vision || images.is_empty() {
                    output.clone()
                } else {
                    pictures::output_with_notes(output, images)
                };
                out.push(json!({"type": "function_call_output", "call_id": call_id, "output": output}));
                tool_run.push(m);
            }
        }
    }
    flush(&mut tool_run, &mut out);
    out
}

/// Reads the streamed reply.
#[derive(Debug)]
pub(crate) struct ResponsesStream {
    keep_reasoning: bool,
    item_keys: HashMap<String, u64>,
    reasoning: Vec<Value>,
    done: bool,
}

impl ResponsesStream {
    pub(crate) fn new(profile: &Profile) -> Self {
        ResponsesStream {
            keep_reasoning: profile.encrypted_reasoning || profile.store,
            item_keys: HashMap::new(),
            reasoning: Vec::new(),
            done: false,
        }
    }

    pub(crate) fn event(&mut self, ev: &SseEvent, col: &mut Collector<'_>) -> Result<(), ModelError> {
        let data = ev.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return Ok(());
        }
        let v: Value = serde_json::from_str(data)
            .map_err(|e| ModelError::BadReply(format!("a streamed event wasn't JSON ({e}): {data}")))?;
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(ev.event.as_str());
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
        match kind {
            "response.output_text.delta" => col.text(s("delta")),
            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => col.thinking(s("delta")),
            "response.output_item.added" => {
                let item = v.get("item").cloned().unwrap_or(Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let key = self.key(&v, &item);
                    let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    col.call_start(key, call_id, name);
                }
            }
            "response.function_call_arguments.delta" => {
                let key = self.key(&v, &Value::Null);
                col.call_args(key, s("delta"));
            }
            "response.function_call_arguments.done" => {
                let key = self.key(&v, &Value::Null);
                col.call_args_done(key, s("arguments"));
            }
            "response.output_item.done" => {
                let item = v.get("item").cloned().unwrap_or(Value::Null);
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let key = self.key(&v, &item);
                        let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("");
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                        col.call_start(key, call_id, name);
                        col.call_args_done(key, item.get("arguments").and_then(Value::as_str).unwrap_or(""));
                    }
                    Some("reasoning") if self.keep_reasoning => self.reasoning.push(item),
                    _ => {}
                }
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                self.done = true;
                let r = v.get("response").cloned().unwrap_or(Value::Null);
                finished(&r, col)?;
            }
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

    /// The key a call is kept under: its place in the output, found from the event or from its item's id.
    fn key(&mut self, v: &Value, item: &Value) -> u64 {
        let item_id = v
            .get("item_id")
            .and_then(Value::as_str)
            .or_else(|| item.get("id").and_then(Value::as_str))
            .unwrap_or("");
        if let Some(index) = v.get("output_index").and_then(Value::as_u64) {
            if !item_id.is_empty() {
                self.item_keys.insert(item_id.to_string(), index);
            }
            return index;
        }
        if let Some(k) = self.item_keys.get(item_id) {
            return *k;
        }
        let k = 1_000_000 + self.item_keys.len() as u64;
        self.item_keys.insert(item_id.to_string(), k);
        k
    }

    pub(crate) fn complete(&self) -> bool {
        self.done
    }

    pub(crate) fn end(self, col: &mut Collector<'_>) {
        if !self.reasoning.is_empty() {
            col.server_state = Some(json!({ STATE_KEY: self.reasoning }));
        }
    }
}

/// The final response object: why it stopped, the token counts, and an error if it failed.
fn finished(r: &Value, col: &mut Collector<'_>) -> Result<(), ModelError> {
    let status = r.get("status").and_then(Value::as_str).unwrap_or("completed");
    if status == "failed" {
        return Err(ModelError::Server {
            status: None,
            message: r
                .get("error")
                .map(error_text)
                .unwrap_or_else(|| "the response failed without saying why".into()),
        });
    }
    col.stop = match status {
        "completed" => Stop::End,
        "incomplete" => {
            let reason = r
                .get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str);
            if reason == Some("max_output_tokens") {
                Stop::Length
            } else {
                Stop::Other
            }
        }
        _ => Stop::Other,
    };
    if let Some(u) = r.get("usage").filter(|u| u.is_object()) {
        let n = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64);
        if let Some(x) = n(u, "input_tokens") {
            col.usage.prompt_tokens = x;
        }
        if let Some(x) = n(u, "output_tokens") {
            col.usage.completion_tokens = x;
        }
        if let Some(x) = u.get("input_tokens_details").and_then(|d| n(d, "cached_tokens")) {
            col.usage.cached_tokens = x;
        }
    }
    Ok(())
}

/// Reads a reply that wasn't streamed.
pub(crate) fn whole(v: &Value, profile: &Profile, col: &mut Collector<'_>) -> Result<(), ModelError> {
    check_error(v)?;
    let output = v
        .get("output")
        .and_then(Value::as_array)
        .ok_or_else(|| ModelError::BadReply(format!("the reply has no output: {}", clip(&v.to_string()))))?;
    let mut kept = Vec::new();
    for (i, item) in output.iter().enumerate() {
        match item.get("type").and_then(Value::as_str).unwrap_or("") {
            "message" => {
                for part in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                    if part.get("type").and_then(Value::as_str) == Some("output_text") {
                        col.text(part.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                }
            }
            "reasoning" => {
                for key in ["content", "summary"] {
                    for part in item.get(key).and_then(Value::as_array).into_iter().flatten() {
                        col.thinking(part.get("text").and_then(Value::as_str).unwrap_or(""));
                    }
                }
                if profile.encrypted_reasoning || profile.store {
                    kept.push(item.clone());
                }
            }
            "function_call" => {
                let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("");
                col.call_whole(i as u64, s("call_id"), s("name"), s("arguments"));
            }
            _ => {}
        }
    }
    if !kept.is_empty() {
        col.server_state = Some(json!({ STATE_KEY: kept }));
    }
    finished(v, col)
}

#[cfg(test)]
mod tests {
    use super::*;
    use betty_core::{ToolCall, ToolSpec};

    #[test]
    fn calls_and_results_become_items_and_reasoning_goes_back_this_turn() {
        let raw = "{\"q\":  \"rust\"}";
        let history = vec![
            Message::user("look it up"),
            Message::Assistant {
                text: "Searching.".into(),
                thinking: String::new(),
                calls: vec![ToolCall::from_raw("call_1", "search", raw)],
                server_state: Some(
                    json!({STATE_KEY: [{"type": "reasoning", "id": "rs_1", "encrypted_content": "zzz"}]}),
                ),
            },
            Message::Tool {
                call_id: "call_1".into(),
                name: "search".into(),
                output: "found".into(),
                is_error: false,
                images: Vec::new(),
            },
        ];
        let tools = [ToolSpec {
            name: "search".into(),
            description: "Search.".into(),
            parameters: json!({"type": "object"}),
        }];
        let req = Request {
            system: "sys",
            messages: &history,
            tools: &tools,
            turn_start: 0,
            max_tokens: Some(64),
        };
        let profile = Profile::builtin("openai").unwrap();
        let body = body(&profile, &req, &CallOptions::default(), true);
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0], json!({"role": "user", "content": "look it up"}));
        assert_eq!(input[1]["encrypted_content"], "zzz");
        assert_eq!(input[2], json!({"role": "assistant", "content": "Searching."}));
        assert_eq!(input[3]["arguments"], raw);
        assert_eq!(input[4]["type"], "function_call_output");
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["max_output_tokens"], 64);
        assert_eq!(body["store"], false);
        assert_eq!(body["tools"][0]["name"], "search");
    }
}
