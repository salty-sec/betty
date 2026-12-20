//! The conversation, as Betty keeps it. Each model client turns it into its own wire format (OpenAI chat, Anthropic
//! Messages, OpenAI Responses), so nothing here belongs to any one API.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One piece of what the user sent. Only text exists today; pictures arrive with milestone 3, which is why this is an
/// enum and why the session log stores a list of parts rather than a bare string.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Part {
    Text { text: String },
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Part::Text { text: text.into() }
    }
}

/// A tool call the model made.
///
/// `args` is the parsed JSON object. When the model's arguments didn't parse, `args` is a JSON string holding the raw
/// text, and the loop tells the model so instead of running anything.
///
/// `raw` holds the arguments exactly as the model wrote them, and the model clients send that text back byte for
/// byte. Local servers keep a cache of the conversation they have already read (the "prefix cache"), and it only
/// helps while what is sent next starts with exactly what was sent before. If a tool call came back re-serialised,
/// with its keys sorted or its spacing changed, the server would read everything from that point on again. On the
/// lab's hardware that cost 21,000 tokens and about 35 seconds on one large file write (Nyquist run 1, Qwen 4).
/// `args` keeps the model's key order too, for the same reason, when there is no `raw`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

impl ToolCall {
    /// A call from parsed arguments, with no raw text.
    pub fn new(id: impl Into<String>, name: impl Into<String>, args: Value) -> Self {
        ToolCall {
            id: id.into(),
            name: name.into(),
            args,
            raw: None,
        }
    }

    /// A call from the text the model wrote. The text is kept as it is; if it isn't valid JSON, `args` becomes a
    /// string holding it, which the loop treats as "these arguments didn't parse".
    pub fn from_raw(id: impl Into<String>, name: impl Into<String>, raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let args = if raw.trim().is_empty() {
            Value::Object(Default::default())
        } else {
            serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| Value::String(raw.clone()))
        };
        ToolCall {
            id: id.into(),
            name: name.into(),
            args,
            raw: Some(raw),
        }
    }

    /// The arguments as text: the model's own text when there is some, otherwise the parsed arguments written out
    /// (in the model's key order).
    pub fn args_text(&self) -> String {
        match &self.raw {
            Some(raw) => raw.clone(),
            None => self.args.to_string(),
        }
    }

    /// The arguments didn't parse as JSON.
    pub fn args_broken(&self) -> bool {
        self.args.is_string()
    }
}

/// One entry in the conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    /// What the user asked.
    User { content: Vec<Part> },
    /// What the model said: its visible text, its thinking (when the server shows it), and the tool calls it made.
    Assistant {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        thinking: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        calls: Vec<ToolCall>,
        /// Whatever the server asked to have sent back with this reply, kept exactly as it came and never read by
        /// Betty: the signatures on Anthropic thinking blocks, or the reasoning items of the OpenAI Responses API.
        /// Only the client for the API that wrote it uses it; the others leave it alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_state: Option<Value>,
    },
    /// The result of one tool call, matched to the call by `call_id`.
    Tool {
        call_id: String,
        name: String,
        output: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

impl Message {
    /// A user message holding one piece of text.
    pub fn user(text: impl Into<String>) -> Self {
        Message::User {
            content: vec![Part::text(text)],
        }
    }

    /// The text of a user message, its parts joined; empty for other messages.
    pub fn user_text(&self) -> String {
        match self {
            Message::User { content } => content
                .iter()
                .map(|p| match p {
                    Part::Text { text } => text.as_str(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    /// Roughly how many characters this message adds to a request. Used to guess the prompt's size between calls.
    pub fn approx_chars(&self) -> usize {
        match self {
            Message::User { .. } => self.user_text().len(),
            Message::Assistant {
                text, thinking, calls, ..
            } => text.len() + thinking.len() + calls.iter().map(|c| c.name.len() + c.args_text().len()).sum::<usize>(),
            Message::Tool { output, .. } => output.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_arguments_keep_their_key_order_and_text() {
        let raw = r#"{"path": "b.txt",  "content": "x", "append": false}"#;
        let call = ToolCall::from_raw("1", "write", raw);
        assert_eq!(call.args_text(), raw);
        let keys: Vec<&str> = call.args.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["path", "content", "append"]);
    }

    #[test]
    fn broken_arguments_are_kept_as_a_string() {
        let call = ToolCall::from_raw("1", "write", r#"{"path": "b.txt", "content": "unfinish"#);
        assert!(call.args_broken());
    }

    #[test]
    fn empty_arguments_mean_no_arguments() {
        let call = ToolCall::from_raw("1", "list", "");
        assert_eq!(call.args, serde_json::json!({}));
    }
}
