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

    /// Text that must outlast compaction word for word (the model's notebook, say). It is added to the summary
    /// that replaces the conversation, after the summary itself.
    fn keep_through_compaction<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/// Several hooks, asked in order. Before a call, the first to block wins; after a call, every note is kept; when
/// the model finishes, the first that sends it back to work wins; text kept through compaction is joined.
#[derive(Default)]
pub struct HookList(pub Vec<std::sync::Arc<dyn Hooks>>);

impl HookList {
    pub fn push(&mut self, hooks: std::sync::Arc<dyn Hooks>) {
        self.0.push(hooks);
    }
}

impl Hooks for HookList {
    fn before_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async move {
            for h in &self.0 {
                if let HookVerdict::Block(why) = h.before_tool(call).await {
                    return HookVerdict::Block(why);
                }
            }
            HookVerdict::Continue
        })
    }

    fn after_tool<'a>(&'a self, call: &'a ToolCall, output: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let mut notes = Vec::new();
            for h in &self.0 {
                if let Some(n) = h.after_tool(call, output).await.filter(|n| !n.trim().is_empty()) {
                    notes.push(n.trim().to_string());
                }
            }
            (!notes.is_empty()).then(|| notes.join("\n\n"))
        })
    }

    fn on_finish<'a>(&'a self, final_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            for h in &self.0 {
                if let Some(m) = h.on_finish(final_text).await {
                    return Some(m);
                }
            }
            None
        })
    }

    fn on_compact<'a>(&'a self, summary: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for h in &self.0 {
                h.on_compact(summary).await;
            }
        })
    }

    fn keep_through_compaction<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let mut kept = Vec::new();
            for h in &self.0 {
                if let Some(k) = h.keep_through_compaction().await.filter(|k| !k.trim().is_empty()) {
                    kept.push(k.trim().to_string());
                }
            }
            (!kept.is_empty()).then(|| kept.join("\n\n"))
        })
    }
}

/// No hooks.
pub struct NoHooks;

impl Hooks for NoHooks {}
