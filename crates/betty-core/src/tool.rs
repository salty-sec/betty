//! Tools, and the approver that says yes or no to the ones that change things.
//!
//! Milestone 1 defines the interfaces only. The real tools (running commands, reading and editing files, searching,
//! and the rest of the feature list) arrive in milestones 3 and 4.

use crate::{BoxFuture, message::ToolCall, model::ToolSpec};
use serde_json::Value;
use std::{path::PathBuf, time::Duration};

/// What every tool call is given.
#[derive(Clone, Debug)]
pub struct ToolCtx {
    /// The working folder. Relative paths and commands start here.
    pub cwd: PathBuf,
    /// The longest tool output handed back to the model, in characters. Longer output is cut in the middle, keeping
    /// the start and the end, because that is where commands usually say what they did and how it ended.
    pub max_output: usize,
    /// How long one tool call may run before the loop stops waiting for it.
    pub timeout: Duration,
}

impl Default for ToolCtx {
    fn default() -> Self {
        ToolCtx {
            cwd: PathBuf::from("."),
            max_output: 30_000,
            timeout: Duration::from_secs(600),
        }
    }
}

/// What a tool hands back: text for the model, and whether it went wrong.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        ToolOutput {
            text: text.into(),
            is_error: false,
        }
    }
    pub fn err(text: impl Into<String>) -> Self {
        ToolOutput {
            text: text.into(),
            is_error: true,
        }
    }
}

/// A tool the model can call.
pub trait Tool: Send + Sync {
    /// The name, description and argument schema the model sees.
    fn spec(&self) -> ToolSpec;
    /// The tool changes something (a file, the system, the outside world), so it waits for the approver's yes.
    /// Tools that only look don't.
    fn changes_things(&self) -> bool;
    /// Run the call. `args` is always a JSON object here: calls whose arguments didn't parse never reach a tool.
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput>;
}

/// The approver's answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Allow,
    /// No, with the reason given (empty when there was none). The model is told the reason, so it can change course.
    Deny(String),
}

/// Who says yes or no to a tool call that changes things: a person at a terminal, an app's approval card, or a rule.
/// Milestone 3 adds permission modes and saved rules on top of this.
pub trait Approver: Send + Sync {
    fn decide<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Decision>;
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
