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

/// Where the model's server stands, in a [`Event::Server`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    /// Betty is starting it, or starting it again after it stopped.
    Starting,
    /// Betty is waiting for it: it is loading its model, or went away and may come back. Said again every so often
    /// while the wait goes on.
    Waiting,
    /// It answers (again).
    Ready,
    /// It couldn't be started before the session began. Each request tries again.
    Failed,
}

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

/// A session's own worktree: another folder of the person's repository, on a branch of its own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Worktree {
    pub name: String,
    pub branch: String,
    /// The person's folder it was made from.
    pub of: String,
    /// The branch that folder was on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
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
        /// The server's context window in tokens, when the profile says it (so an app can show how full it is).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<u64>,
        /// The effort levels the model offers, in the order to show them, and the one in use.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        efforts: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// The worktree of its own that the session works in, when it has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<Worktree>,
        /// A `message` sent while the model works reaches it between steps.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        takes_messages: bool,
    },
    /// A turn began with the user's words.
    TurnStart { turn: u32, text: String },
    /// The model has been given a message an app sent: between two steps of the turn that is running
    /// (`while_working`), or as the start of the turn that comes next.
    MessageRead {
        /// The app's own name for the message, when it gave one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        text: String,
        while_working: bool,
    },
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
    /// A tool call finished (or was refused, or didn't run). `output` is what the model is shown. `ms` is how long
    /// the tool itself ran; `wait_ms` is the time around it spent on hooks and waiting for an approval.
    ToolResult {
        id: String,
        name: String,
        ok: bool,
        output: String,
        ms: u64,
        #[serde(default, skip_serializing_if = "is_zero_u64")]
        wait_ms: u64,
        /// How many pictures came back with the output.
        #[serde(default, skip_serializing_if = "is_zero")]
        images: usize,
    },
    /// One model call finished: what it cost, how it ended, and the reply limit that was asked for. `n` counts the
    /// turn's model calls from 1; it is 0 for a call made outside the turn's own steps (writing a summary when the
    /// conversation is compacted, or a question asked to the side with `Agent::ask_aside`).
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
    Error {
        message: String,
        /// The model's server couldn't be reached or wasn't ready, so nothing gets done until it runs again.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unreachable: bool,
    },
    /// News of the model's server, when Betty looks after it: a session waits for it rather than failing, and this
    /// says how that is going. These may come before `ready`, while the session's server starts.
    Server { state: ServerState, message: String },
    /// Something the person should know that isn't an error: a hook's message, the sandbox's state, a setting that
    /// couldn't be read.
    Notice { message: String },
    /// Old tool output was shortened in one sweep to make room. Done all at once, so the server's cached prefix
    /// breaks once rather than on every call.
    Trimmed { results: usize, chars_saved: usize },
    /// The conversation was replaced by a summary of it. `before_tokens` is the prompt's size before (the server's
    /// count from the last call, or an estimate), `after_tokens` an estimate of the size now.
    Compacted {
        before_tokens: u64,
        after_tokens: u64,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        summary: String,
    },
    /// The conversation was cut back to just before one of the person's requests. `request` counts from 1, among the
    /// requests that the conversation still held; `requests_removed` says how many went, counted from the end.
    Rewound {
        request: usize,
        messages_removed: usize,
        #[serde(default)]
        requests_removed: usize,
    },
    /// What going back to before a request would do, sent when somebody asks to see it first (by the front end that
    /// has the record of changes, as are the next two).
    RewindPlan {
        request: usize,
        /// How many requests would go, counted from the end.
        requests_removed: usize,
        /// The request itself, which would come back for editing.
        text: String,
        files: Vec<PutBack>,
        left: Vec<LeftAlone>,
        /// What can't be undone, in sentences.
        cannot: Vec<String>,
        /// Why it can't be done at all; then the rest is empty.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        error: String,
    },
    /// The files were put back, after `rewound`.
    FilesPutBack {
        files: Vec<PutBack>,
        left: Vec<LeftAlone>,
        cannot: Vec<String>,
    },
    /// The last rewind was taken back: the requests are in the conversation again, and the files as they were.
    Redone {
        requests: usize,
        files: Vec<PutBack>,
        left: Vec<LeftAlone>,
    },
    /// The effort level changed (empty means none).
    EffortChanged { level: String },
    /// The permission mode changed: `default`, `accept_edits`, `plan` or `full_access`.
    ModeChanged { mode: String },
    /// A person is being asked to approve a tool call, because the permission rules didn't settle it (sent by the
    /// front end that asks). `approval_needed` comes first for every call that changes things, including the ones
    /// the rules then allow; this one means someone is really being asked. `session` says what "allow for the rest
    /// of the session" would allow.
    ApprovalRequest {
        id: String,
        name: String,
        summary: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
        why: String,
        session: String,
    },
    /// In plan mode, the model's plan is ready and waits for the person's go-ahead (sent by the front end that asks).
    PlanReady { id: String, plan: String },
    /// The model asked the person a question (sent by the front end that asks it, so an app can show a card).
    Question {
        id: String,
        question: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        multiple: bool,
    },
}

/// A file that a rewind puts back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PutBack {
    /// From the project's folder, or in full when it is outside.
    pub path: String,
    /// `put_back` to what it held, `removed` (it was new), or `brought_back` (it had been deleted).
    pub how: String,
}

/// A file that a rewind leaves as it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeftAlone {
    pub path: String,
    pub why: String,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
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
