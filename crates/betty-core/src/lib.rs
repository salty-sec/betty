//! Betty's core: the agent loop and the types around it.
//!
//! Nothing in this crate talks to the network or starts a process. A model, the tools, an approver (who says yes or
//! no to tools that change things) and a sink (who hears what happens) are all handed in from outside. That is what
//! lets the same loop run under a scripted model in a test, in a terminal, or behind an app such as Shannon v2, and
//! it is why the loop can be tested in full without a GPU.
//!
//! The only files this crate touches are the session log it is asked to write and the prompt folder it is asked to
//! read.
//!
//! A tour, in the order a turn uses them:
//! - [`message`]: the conversation as Betty keeps it.
//! - [`model`]: what a model client must provide, and what a reply looks like.
//! - [`tool`]: what a tool must provide, the approver, and the questioner.
//! - [`hooks`]: the points in a turn where the person's own programs can step in.
//! - [`mail`]: what reaches the model while it works.
//! - [`agent`]: the loop itself.
//! - [`event`]: what the loop tells whoever is watching.
//! - [`cancel`]: how a running turn is stopped cleanly.
//! - [`session`]: the session log, one JSON line per message and per model call.
//! - [`prompt`]: how the system prompt is put together.
//! - [`script`]: a scripted model and scripted tools, for tests and demonstrations.

pub mod agent;
pub mod cancel;
pub mod event;
pub mod hooks;
pub mod mail;
pub mod message;
pub mod model;
pub mod prompt;
pub mod script;
pub mod session;
pub mod time;
pub mod tool;

pub use agent::{Agent, Limits, NOT_RUN_CANCELLED, Rewound};
pub use cancel::Cancel;
pub use event::{EndReason, Event, LeftAlone, PROTOCOL_VERSION, PutBack, ServerState, Sink, Worktree};
pub use hooks::{HookList, HookVerdict, Hooks, NoHooks};
pub use mail::{Mail, Told};
pub use message::{ENDED_BEFORE_RESULT, Image, Message, Origin, Part, Repaired, ToolCall, close_open_calls};
pub use model::{Delta, Model, ModelError, Reply, Request, Stop, ToolSpec, Usage};
pub use session::SessionLog;
pub use tool::{
    AllowAll, Approver, Decision, DenyAll, NoOneToAsk, Question, Questioner, Tool, ToolCtx, ToolKind, ToolOutput,
};

use std::{future::Future, pin::Pin};

/// A boxed future that can be sent between threads. Models, tools and approvers return one, so they can sit behind
/// `dyn` without pulling in a macro crate for async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
