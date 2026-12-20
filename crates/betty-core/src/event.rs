//! What the loop tells whoever is watching: a terminal, an app over JSON lines, a test.
//!
//! Every event serialises to one JSON object with a `type` field, so an app can read them line by line. The shapes
//! here are the start of Betty's own protocol; docs/protocol.md describes each one. When a change would break an app
//! that reads them, [`PROTOCOL_VERSION`] goes up.

use crate::model::{Stop, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The version of the event shapes below.
pub const PROTOCOL_VERSION: u32 = 1;

/// Why a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The model answered without calling a tool.
    Done,
    /// The model's last reply reached the reply limit.
    Length,
    /// The turn used up its allowed number of model calls.
    MaxSteps,
    /// The person stopped it.
    Cancelled,
    /// A model call failed.
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Sent once when an agent is ready: which model (a name for people, never shown to the model), the working
    /// folder, the tools on offer, and roughly how many tokens the opening prompt (system prompt plus tool
    /// descriptions) costs before anything is said.
    Ready {
        protocol: u32,
        session: String,
        model: String,
        cwd: String,
        tools: Vec<String>,
        opening_tokens: usize,
    },
    /// A turn began with the user's words.
    TurnStart { turn: u32, text: String },
    /// Visible text from the model, as it streams.
    Text { delta: String },
    /// The model's thinking, as it streams (when the server shows it).
    Thinking { delta: String },
    /// A tool call's arguments are still arriving.
    ToolProgress {
        name: String,
        chars: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// The model called a tool.
    ToolCall { id: String, name: String, args: Value },
    /// A tool that changes things is waiting for a yes or no.
    ApprovalNeeded { id: String, name: String, args: Value },
    /// The approver answered.
    ApprovalGiven {
        id: String,
        allowed: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
    },
    /// A tool call finished (or was refused, or didn't run). `output` is what the model is shown.
    ToolResult {
        id: String,
        name: String,
        ok: bool,
        output: String,
        ms: u64,
    },
    /// One model call finished: what it cost, how it ended, and the reply limit that was asked for.
    Step {
        n: u32,
        usage: Usage,
        stop: Stop,
        calls_from_text: bool,
        max_tokens: Option<u32>,
    },
    /// The turn is over.
    TurnEnd { turn: u32, steps: u32, reason: EndReason },
    /// Something went wrong that the person should hear about.
    Error { message: String },
}

/// Who hears the events. Called from the loop's task, so it must be quick; anything slow belongs on a channel.
pub trait Sink: Send + Sync {
    fn emit(&self, event: Event);
}

/// A sink that drops everything.
pub struct Discard;

impl Sink for Discard {
    fn emit(&self, _event: Event) {}
}

/// A sink that keeps everything, for tests and for looking back over a turn.
#[derive(Default)]
pub struct Collect(pub std::sync::Mutex<Vec<Event>>);

impl Collect {
    pub fn events(&self) -> Vec<Event> {
        self.0.lock().map(|e| e.clone()).unwrap_or_default()
    }
}

impl Sink for Collect {
    fn emit(&self, event: Event) {
        if let Ok(mut events) = self.0.lock() {
            events.push(event);
        }
    }
}
