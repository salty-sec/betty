//! A scripted model and scripted tools.
//!
//! A script plays the model's part from a list of replies written in advance, and scripted tools hand back outputs
//! written in advance. Together they run the real loop, with its approvals, events, limits and session log, without
//! a model server. The tests use them, and so does `betty script`, which lets anyone watch the loop work before a
//! model server is set up. docs/scripts.md describes the file format.

use crate::{
    BoxFuture,
    message::{Message, ToolCall},
    model::{Delta, Model, ModelError, Reply, Request, Stop, ToolSpec, Usage},
    tool::{Tool, ToolCtx, ToolOutput},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// A whole script, as read from a JSON file.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    /// What the user asks, when the command line doesn't say.
    #[serde(default)]
    pub prompt: Option<String>,
    /// The tools the model is offered.
    #[serde(default)]
    pub tools: Vec<ScriptTool>,
    /// The model's replies, in order: one per model call.
    pub replies: Vec<ScriptReply>,
}

impl Script {
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(text)
    }

    /// The scripted model and tools this script describes.
    pub fn build(&self) -> (Arc<ScriptedModel>, Vec<Arc<dyn Tool>>) {
        let model = ScriptedModel::new(self.replies.clone());
        let tools = self
            .tools
            .iter()
            .map(|t| Arc::new(ScriptedTool::new(t.clone())) as Arc<dyn Tool>)
            .collect();
        (model, tools)
    }
}

/// One scripted model reply.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptReply {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub thinking: String,
    #[serde(default)]
    pub calls: Vec<ScriptCall>,
    /// Why the reply stopped. Left out: `tool_use` when there are calls, `end` when there aren't.
    #[serde(default)]
    pub stop: Option<Stop>,
    #[serde(default)]
    pub usage: Usage,
    /// Fail this model call with this message, as a server error would.
    #[serde(default)]
    pub error: Option<String>,
    /// Wait this long before replying, to stand in for a slow server.
    #[serde(default)]
    pub delay_ms: u64,
}

impl ScriptReply {
    /// A reply that only says something.
    pub fn says(text: impl Into<String>) -> Self {
        ScriptReply {
            text: text.into(),
            ..Default::default()
        }
    }

    /// A reply that calls tools.
    pub fn calls(calls: Vec<ScriptCall>) -> Self {
        ScriptReply {
            calls,
            ..Default::default()
        }
    }
}

/// One scripted tool call. Give `args` as JSON, or `raw` as the exact text the model wrote (which may be broken).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptCall {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub args: Option<Value>,
    #[serde(default)]
    pub raw: Option<String>,
}

impl ScriptCall {
    pub fn new(name: impl Into<String>, args: Value) -> Self {
        ScriptCall {
            name: name.into(),
            args: Some(args),
            ..Default::default()
        }
    }

    pub fn raw(name: impl Into<String>, raw: impl Into<String>) -> Self {
        ScriptCall {
            name: name.into(),
            raw: Some(raw.into()),
            ..Default::default()
        }
    }

    fn to_call(&self, index: usize) -> ToolCall {
        let id = if self.id.is_empty() {
            format!("script_{index}")
        } else {
            self.id.clone()
        };
        match (&self.raw, &self.args) {
            (Some(raw), _) => ToolCall::from_raw(id, &self.name, raw.clone()),
            (None, Some(args)) => ToolCall::new(id, &self.name, args.clone()),
            (None, None) => ToolCall::new(id, &self.name, json!({})),
        }
    }
}

/// What a scripted model was sent, kept so tests can check it.
#[derive(Clone, Debug)]
pub struct SeenRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<String>,
    pub thinking_from: usize,
    pub max_tokens: Option<u32>,
}

/// A model that plays back scripted replies, one per call.
pub struct ScriptedModel {
    replies: Mutex<VecDeque<ScriptReply>>,
    seen: Mutex<Vec<SeenRequest>>,
    keeps_thinking: AtomicBool,
}

impl ScriptedModel {
    pub fn new(replies: Vec<ScriptReply>) -> Arc<Self> {
        Arc::new(ScriptedModel {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
            keeps_thinking: AtomicBool::new(false),
        })
    }

    /// Be a model whose thinking from earlier turns is sent back.
    pub fn keep_thinking(&self) {
        self.keeps_thinking.store(true, Ordering::Relaxed);
    }

    /// Every request the model has been sent so far.
    pub fn seen(&self) -> Vec<SeenRequest> {
        self.seen.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Replies not yet played.
    pub fn remaining(&self) -> usize {
        self.replies.lock().map(|r| r.len()).unwrap_or(0)
    }
}

impl Model for ScriptedModel {
    fn name(&self) -> &str {
        "script"
    }

    fn keeps_thinking(&self) -> bool {
        self.keeps_thinking.load(Ordering::Relaxed)
    }

    fn complete<'a>(
        &'a self,
        req: Request<'a>,
        on_delta: &'a (dyn Fn(Delta) + Send + Sync),
    ) -> BoxFuture<'a, Result<Reply, ModelError>> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(SeenRequest {
                system: req.system.to_string(),
                messages: req.messages.to_vec(),
                tools: req.tools.iter().map(|t| t.name.clone()).collect(),
                thinking_from: req.thinking_from,
                max_tokens: req.max_tokens,
            });
        }
        let next = self.replies.lock().ok().and_then(|mut r| r.pop_front());
        Box::pin(async move {
            let Some(reply) = next else {
                return Err(ModelError::Server {
                    status: None,
                    message: "the script has no more replies".into(),
                });
            };
            if reply.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(reply.delay_ms)).await;
            }
            if let Some(message) = reply.error {
                return Err(ModelError::Server {
                    status: Some(500),
                    message,
                });
            }
            if !reply.thinking.is_empty() {
                on_delta(Delta::Thinking(reply.thinking.clone()));
            }
            // Stream the text in small pieces, the way a server would.
            let chars: Vec<char> = reply.text.chars().collect();
            for piece in chars.chunks(16) {
                on_delta(Delta::Text(piece.iter().collect()));
            }
            let calls: Vec<ToolCall> = reply.calls.iter().enumerate().map(|(i, c)| c.to_call(i)).collect();
            let stop = reply
                .stop
                .unwrap_or(if calls.is_empty() { Stop::End } else { Stop::ToolUse });
            Ok(Reply {
                text: reply.text,
                thinking: reply.thinking,
                calls,
                usage: reply.usage,
                stop,
                calls_from_text: false,
                server_state: None,
            })
        })
    }
}

/// A scripted tool, as written in a script file.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "empty_schema")]
    pub parameters: Value,
    /// It stands for a tool that changes things, so it waits for a yes.
    #[serde(default)]
    pub changes_things: bool,
    /// What each call hands back, in order. Past the end, the last one is repeated; with none, the tool says what
    /// it was called with.
    #[serde(default)]
    pub outputs: Vec<ScriptOutput>,
}

fn empty_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}

/// One scripted tool output: plain text, or text with an error flag and a delay.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum ScriptOutput {
    Text(String),
    Full {
        text: String,
        #[serde(default)]
        error: bool,
        #[serde(default)]
        delay_ms: u64,
    },
}

/// A tool that hands back scripted outputs.
pub struct ScriptedTool {
    def: ScriptTool,
    next: Mutex<usize>,
}

impl ScriptedTool {
    pub fn new(def: ScriptTool) -> Self {
        ScriptedTool {
            def,
            next: Mutex::new(0),
        }
    }
}

impl Tool for ScriptedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.def.name.clone(),
            description: self.def.description.clone(),
            parameters: self.def.parameters.clone(),
        }
    }

    fn changes_things(&self) -> bool {
        self.def.changes_things
    }

    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let index = self
            .next
            .lock()
            .map(|mut n| {
                let i = *n;
                *n += 1;
                i
            })
            .unwrap_or(0);
        let output = self.def.outputs.get(index).or(self.def.outputs.last()).cloned();
        let name = self.def.name.clone();
        Box::pin(async move {
            match output {
                None => ToolOutput::ok(format!("{name} ran with {args}")),
                Some(ScriptOutput::Text(text)) => ToolOutput::ok(text),
                Some(ScriptOutput::Full { text, error, delay_ms }) => {
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    ToolOutput {
                        text,
                        is_error: error,
                        images: Vec::new(),
                    }
                }
            }
        })
    }
}
