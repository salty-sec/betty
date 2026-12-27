//! What a model client provides, and what a model's reply looks like.
//!
//! Betty's core knows nothing about HTTP or any particular API. A model client (there is one for OpenAI chat
//! completions, one for Anthropic Messages and one for OpenAI Responses) implements [`Model`]: it takes a
//! [`Request`], streams pieces of the reply back as [`Delta`]s while they arrive, and returns the whole [`Reply`].
//! The clients live in the `betty-models` crate.

use crate::{
    BoxFuture,
    message::{Message, ToolCall},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A tool as the model sees it: a name, a few plain words about what it does, and a JSON schema for its arguments.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Everything one model call needs.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolSpec],
    /// From where on in `messages` the model's thinking goes back with its replies. It is where the current turn
    /// began, or earlier for a model that keeps its thinking ([`Model::keeps_thinking`]).
    pub thinking_from: usize,
    /// The longest reply to ask for. The loop sizes it to the room left in the context window, so a long reply
    /// stops cleanly at a known limit instead of running into the end of the context.
    pub max_tokens: Option<u32>,
}

/// A piece of the reply as it streams in.
#[derive(Clone, Debug, PartialEq)]
pub enum Delta {
    Text(String),
    Thinking(String),
    /// A tool call's arguments are still arriving (a big file being written): how many characters so far, and the
    /// file's path once it is known. Without this, a long write looks like nothing happening.
    ToolProgress {
        name: String,
        chars: usize,
        path: Option<String>,
    },
}

/// What one model call cost. Every call's usage goes to the sink and the session log, because measuring is part of
/// what Betty is for.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Tokens in the request, as the server counted them.
    pub prompt_tokens: u64,
    /// Of those, how many the server already had in its cache and did not read again.
    pub cached_tokens: u64,
    /// Tokens the model wrote.
    pub completion_tokens: u64,
    /// The server's own reading and writing speeds in tokens a second, when it reports them (llama.cpp's server and
    /// Strata do).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_tps: Option<f64>,
    /// Seconds from sending the request to the first token, and to the end of the reply.
    pub first_token_s: f64,
    pub total_s: f64,
}

/// Why the model stopped writing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    /// It finished what it had to say.
    #[default]
    End,
    /// It stopped to have its tool calls run.
    ToolUse,
    /// It reached the reply limit.
    Length,
    /// Anything else the server reported.
    Other,
}

/// A whole reply.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reply {
    pub text: String,
    pub thinking: String,
    pub calls: Vec<ToolCall>,
    pub usage: Usage,
    pub stop: Stop,
    /// The tool calls came back written inside the text (as some models do when the server doesn't parse them) and
    /// the client pulled them out, rather than arriving as structured calls. Worth knowing when measuring a model.
    pub calls_from_text: bool,
    /// What the server asked to have sent back with this reply (see `Message::Assistant::server_state`).
    pub server_state: Option<Value>,
}

/// Why a model call failed.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelError {
    /// The server couldn't be reached, or the connection broke partway.
    Unreachable(String),
    /// The server answered with an error. `status` is the HTTP status when there was one.
    Server { status: Option<u16>, message: String },
    /// The server answered, but the reply couldn't be understood.
    BadReply(String),
}

impl ModelError {
    /// Whether the server is out of reach or not ready (HTTP 503), rather than there and unwilling.
    pub fn unreachable(&self) -> bool {
        matches!(
            self,
            ModelError::Unreachable(_) | ModelError::Server { status: Some(503), .. }
        )
    }

    /// Whether the server refused the request because the prompt is bigger than the model's context. Betty can act on
    /// that (make room and ask again), where any other refusal is passed on. Servers word it differently: llama.cpp
    /// "exceeds the available context size", vLLM and OpenAI "maximum context length", Anthropic "prompt is too long".
    pub fn context_full(&self) -> bool {
        let ModelError::Server { status, message } = self else {
            return false;
        };
        if !matches!(status, None | Some(400 | 413 | 422 | 500)) {
            return false;
        }
        let m = message.to_lowercase();
        [
            "exceeds the available context",
            "exceed_context_size",
            "context_length_exceeded",
            "maximum context length",
            "prompt is too long",
            "exceeds the context",
            "exceeds the model's context",
            "larger than the context",
            "longer than the context",
        ]
        .iter()
        .any(|w| m.contains(w))
    }
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelError::Unreachable(e) => write!(f, "couldn't reach the model server: {e}"),
            ModelError::Server {
                status: Some(s),
                message,
            } => write!(f, "the model server answered {s}: {message}"),
            ModelError::Server { status: None, message } => write!(f, "the model server reported: {message}"),
            ModelError::BadReply(e) => write!(f, "couldn't understand the model server's reply: {e}"),
        }
    }
}

impl std::error::Error for ModelError {}

/// A model client.
pub trait Model: Send + Sync {
    /// A name for people and logs (for example the model and the server it runs on). It is never put in the prompt:
    /// a model told a name tends to start claiming it (found in testing).
    fn name(&self) -> &str;

    /// Send the conversation, call `on_delta` as text and thinking arrive, and return the whole reply.
    fn complete<'a>(
        &'a self,
        req: Request<'a>,
        on_delta: &'a (dyn Fn(Delta) + Send + Sync),
    ) -> BoxFuture<'a, Result<Reply, ModelError>>;

    /// Whether thinking from earlier turns goes back too. Leaving it out at each new turn changes the prompt from the
    /// first reply of the turn before, and a server that caches prompts then reads that whole turn again. The loop
    /// leaves it out all the same once the conversation has to get shorter.
    fn keeps_thinking(&self) -> bool {
        false
    }

    /// The effort levels this model offers (such as low, medium and high), in the order to show them. Empty when it
    /// offers none.
    fn efforts(&self) -> Vec<String> {
        Vec::new()
    }

    /// The effort level in use, if any.
    fn effort(&self) -> Option<String> {
        None
    }

    /// Change the effort level for the calls that follow. An empty level means none. The error says why the level
    /// can't be used, in words for the person.
    fn set_effort(&self, level: &str) -> Result<(), String> {
        if level.is_empty() {
            Ok(())
        } else {
            Err("this model has no effort levels".into())
        }
    }
}
