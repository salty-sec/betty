//! Hooks: the person's own programs, run at set points in a turn.
//!
//! The core only says where hooks run and what their answers mean. Running them (as commands, with the call on
//! standard input) is done in `betty-tools`, because the core starts no processes.
//!
//! The points are:
//! - **before a tool call**, after its arguments are checked and before anyone is asked to approve it. A hook can
//!   block the call, and the model is told why;
//! - **after a tool call**. A hook can add a note to what the model is shown (a test result, a lint warning);
//! - **when the model has finished** (it answered without calling a tool). A hook can send it back to work with a
//!   message, for example "the tests haven't been run since the last change";
//! - **after the conversation is compacted**, with the summary, for a hook that wants to keep it.

use crate::{BoxFuture, message::ToolCall, tool::ToolOutput};

/// What a hook says about a tool call before it runs.
#[derive(Clone, Debug, PartialEq)]
pub enum HookVerdict {
    /// Carry on as usual: the call goes to the approver, then runs.
    Continue,
    /// Don't run it. The model is told the reason.
    Block(String),
}

/// The hooks for one agent. Every method has a default that does nothing, so an implementation only writes the
/// points it cares about.
pub trait Hooks: Send + Sync {
    fn before_tool<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async { HookVerdict::Continue })
    }

    /// A note to add to what the model is shown, if any.
    fn after_tool<'a>(&'a self, _call: &'a ToolCall, _output: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    /// Given the model's final words, a message that sends it back to work, if any. The loop allows only a few of
    /// these in one turn, so two hooks that disagree can't keep a turn going forever.
    fn on_finish<'a>(&'a self, _final_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn on_compact<'a>(&'a self, _summary: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// No hooks.
pub struct NoHooks;

impl Hooks for NoHooks {}
