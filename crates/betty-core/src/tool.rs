//! Tools, the approver that says yes or no to the ones that change things, and the questioner that puts a question
//! to the person.
//!
//! The interfaces live here; the real tools (running commands, reading and editing files, searching, and the rest)
//! live in the `betty-tools` crate, because they touch files and start processes, and the core does neither.

use crate::{
    BoxFuture,
    message::{Image, ToolCall},
    model::ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

/// What every tool call is given.
#[derive(Clone, Debug)]
pub struct ToolCtx {
    /// The working folder. Relative paths and commands start here.
    pub cwd: PathBuf,
    /// The longest tool output handed back to the model, in characters. Longer output is cut in the middle, keeping
    /// the start and the end, because that is where commands usually say what they did and how it ended. The loop
    /// lowers it for a call when the context has less room left, so a tool that can stop at a good place (the end of
    /// a line, a whole page) goes by this rather than being cut.
    pub max_output: usize,
    /// How long one tool call may run before the loop stops waiting for it.
    pub timeout: Duration,
    /// Which turn of the session this call belongs to (the first turn is 1). Tools that change files note it, so a
    /// rewind to an earlier request can put the files back as they were. The loop fills it in for every call.
    pub turn: u32,
    /// The call's id, filled in by the loop for every call.
    pub call_id: String,
    /// The file the call was approved to change ([`Tool::target`]), filled in by the loop. A tool that changes a
    /// file changes this one and no other, wherever the path in its arguments leads by the time it runs.
    pub target: Option<PathBuf>,
}

impl Default for ToolCtx {
    fn default() -> Self {
        ToolCtx {
            cwd: PathBuf::from("."),
            max_output: 30_000,
            timeout: Duration::from_secs(600),
            turn: 0,
            call_id: String::new(),
            target: None,
        }
    }
}

/// What a tool hands back: text for the model, whether it went wrong, and any pictures.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
    pub images: Vec<Image>,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        ToolOutput {
            text: text.into(),
            is_error: false,
            images: Vec::new(),
        }
    }
    pub fn err(text: impl Into<String>) -> Self {
        ToolOutput {
            text: text.into(),
            is_error: true,
            images: Vec::new(),
        }
    }
    /// The same output with a picture added.
    pub fn with_image(mut self, image: Image) -> Self {
        self.images.push(image);
        self
    }
}

/// What kind of thing a tool does. Permission modes and rules decide by kind: plan mode lets `Read` through and
/// stops the rest, the accept-edits mode lets `Edit` through inside the project, and commands are judged by whether
/// they run in the sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Only looks: reads files, searches, lists.
    Read,
    /// Changes files.
    Edit,
    /// Runs commands.
    Execute,
    /// Runs git on the project's repository, outside the sandbox. Asks, unless it only looks.
    Repository,
    /// Reaches out to the network.
    Network,
    /// Talks to the person or changes how Betty works (a question, leaving plan mode). Never blocked by a mode.
    Talk,
    /// Anything else that changes something (a tool from an MCP server, say).
    Other,
    /// Works only inside a throwaway machine, cut off from the person's own system and network (a VM). Like a
    /// sandboxed command, it runs without asking; plan mode allows it, since it changes nothing of the person's.
    Isolated,
}

/// A tool the model can call.
pub trait Tool: Send + Sync {
    /// The name, description and argument schema the model sees.
    fn spec(&self) -> ToolSpec;
    /// The tool changes something (a file, the system, the outside world), so it waits for the approver's yes.
    /// Tools that only look don't.
    fn changes_things(&self) -> bool;
    /// What kind of thing the tool does. By default, `Read` for a tool that doesn't change things and `Other` for
    /// one that does.
    fn kind(&self) -> ToolKind {
        if self.changes_things() {
            ToolKind::Other
        } else {
            ToolKind::Read
        }
    }
    /// What a permission rule matches this call against: the command for a tool that runs commands, the path for a
    /// tool that changes a file. None when the tool has nothing to match (rules then match the tool's name alone).
    fn subject(&self, _args: &Value) -> Option<String> {
        None
    }
    /// The file a call would change, with every link on the way to it followed. The loop works it out once, has the
    /// approver judge that file, and hands the same one to the tool ([`ToolCtx::target`]), so nothing that happens
    /// to the path in between can send the change somewhere else. None for a tool that doesn't change a file.
    /// A tool that wraps another must pass on what the other one says here and in the three methods below.
    fn target(&self, _args: &Value, _cwd: &Path) -> Option<PathBuf> {
        None
    }
    /// Other names models give the arguments (`file_path` for `path`), each with the name meant. The loop puts the
    /// right name in before anything else looks at the call, unless the right one was given as well.
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }
    /// The tool waits for a person's answer, so the time limit on tool calls doesn't hold for it: they may be away.
    fn waits_for_person(&self) -> bool {
        false
    }
    /// Making the same call again is how the tool is used (looking at a job that is still running), so the loop
    /// doesn't take it for a model going in circles.
    fn may_repeat(&self) -> bool {
        false
    }
    /// Run the call. `args` is always a JSON object here: calls whose arguments didn't parse never reach a tool.
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput>;
}

/// A question for the person, with the answers on offer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Question {
    /// The question's id, the same as the tool call's, so an app can match its answer to it.
    pub id: String,
    pub question: String,
    /// The answers on offer. Empty means the person answers in their own words. The person can always write their
    /// own answer instead of picking one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// More than one option may be picked.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub multiple: bool,
}

/// Who answers the model's questions: a person at a terminal, an app's question card. None means no one answered
/// (nobody is there, or the person dismissed it), and the model is told so.
pub trait Questioner: Send + Sync {
    fn ask<'a>(&'a self, question: &'a Question) -> BoxFuture<'a, Option<String>>;
}

/// Nobody to ask: every question goes unanswered.
pub struct NoOneToAsk;

impl Questioner for NoOneToAsk {
    fn ask<'a>(&'a self, _question: &'a Question) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/// The approver's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Allow,
    /// No, with the reason given (empty when there was none). The model is told the reason, so it can change course.
    Deny(String),
}

/// Who says yes or no to a tool call that changes things: a person at a terminal, an app's approval card, or a rule.
/// The permission modes and saved rules (in `betty-tools`) are an approver too, which passes the calls its rules
/// don't settle on to the person.
pub trait Approver: Send + Sync {
    fn decide<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Decision>;

    /// The same, for a call that changes the file `target` ([`Tool::target`]), which is what the loop asks. An
    /// approver that goes by where a change lands judges this file, not the path in the arguments.
    fn decide_on<'a>(&'a self, call: &'a ToolCall, _target: Option<&'a Path>) -> BoxFuture<'a, Decision> {
        self.decide(call)
    }

    /// A refusal that holds for any call, including the ones that only look and so never wait for
    /// [`decide`](Approver::decide): a person's deny rule (`read(.env)`), say. The loop asks this for every call,
    /// before it runs, and the model is told the reason. Quick and without asking anyone; None by default.
    fn refuses(&self, _call: &ToolCall) -> Option<String> {
        None
    }
}

/// Yes to everything. For tests, and for when the user has chosen full access.
pub struct AllowAll;

impl Approver for AllowAll {
    fn decide<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, Decision> {
        Box::pin(async { Decision::Allow })
    }
}

/// No to everything, with a reason the model is told.
pub struct DenyAll(pub String);

impl Approver for DenyAll {
    fn decide<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, Decision> {
        let why = self.0.clone();
        Box::pin(async move { Decision::Deny(why) })
    }
}

/// Cut `text` down to at most about `max` characters by removing the middle, and say how much was removed.
pub fn clip_middle(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(80);
    let head = keep * 2 / 3;
    let tail = keep - head;
    let start: String = text.chars().take(head).collect();
    let end: String = text.chars().skip(total - tail).collect();
    format!(
        "{start}\n\n[... {} characters cut from the middle ...]\n\n{end}",
        total - head - tail
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_left_alone() {
        assert_eq!(clip_middle("hello", 100), "hello");
    }

    #[test]
    fn long_text_keeps_start_and_end() {
        let text = format!("START{}END", "x".repeat(10_000));
        let out = clip_middle(&text, 500);
        assert!(out.starts_with("START"));
        assert!(out.ends_with("END"));
        assert!(out.contains("characters cut from the middle"));
        assert!(out.chars().count() <= 520);
    }

    #[test]
    fn multibyte_text_is_cut_on_character_boundaries() {
        let text = "é".repeat(1_000);
        let out = clip_middle(&text, 200);
        assert!(out.starts_with('é') && out.ends_with('é'));
    }
}
