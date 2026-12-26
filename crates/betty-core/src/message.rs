//! The conversation, as Betty keeps it. Each model client turns it into its own wire format (OpenAI chat, Anthropic
//! Messages, OpenAI Responses), so nothing here belongs to any one API.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A picture: its media type (such as `image/png`) and its bytes in base64, as every API wants them.
///
/// Pictures are kept whole in the conversation and the session log. A model client decides how to send them: in the
/// API's own picture blocks for a model that can read pictures, or as a short note in their place for one that
/// can't, because one picture sent to a server without vision fails every request after it (found in testing).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub media_type: String,
    pub data: String,
}

impl Image {
    /// Roughly how many bytes the picture holds (base64 carries three bytes in every four characters).
    pub fn bytes(&self) -> usize {
        self.data.len() / 4 * 3
    }

    /// The note sent in a picture's place to a model that can't read pictures.
    pub fn note(&self) -> String {
        format!(
            "[a picture ({}, about {} KB) was here; this model can't read pictures, so it was left out]",
            self.media_type,
            self.bytes().div_ceil(1024)
        )
    }
}

/// One piece of what the user sent: text or a picture. This is why the session log stores a list of parts rather
/// than a bare string.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Part {
    Text { text: String },
    Image(Image),
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Part::Text { text: text.into() }
    }
}

/// Roughly how many characters a picture counts for when the prompt's size is guessed between calls. Servers count
/// pictures as a fixed-ish number of tokens (often 1,000 to 1,600), not by their size in base64.
pub const IMAGE_CHARS: usize = 6_000;

/// A tool call the model made.
///
/// `args` is the parsed JSON object. When the model's arguments didn't parse, `args` is a JSON string holding the raw
/// text, and the loop tells the model so instead of running anything.
///
/// `raw` holds the arguments exactly as the model wrote them, and the model clients send that text back byte for
/// byte. Local servers keep a cache of the conversation they have already read (the "prefix cache"), and it only
/// helps while what is sent next starts with exactly what was sent before. If a tool call came back re-serialised,
/// with its keys sorted or its spacing changed, the server would read everything from that point on again. In one
/// measured case (Qwen 4 on a local server) that cost 21,000 tokens and about 35 seconds on one large file write.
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

    /// The arguments as they go back to a server: the model's own text, except when it isn't valid JSON (a call cut
    /// off by the reply limit) or is empty (a call with no arguments), when it is `{}`. Servers that turn the
    /// conversation into a prompt with a chat template parse every call's arguments, and llama.cpp's server refuses
    /// the whole request (HTTP 500) when one doesn't parse, an empty string included. The tool's result already tells
    /// the model what happened to the call.
    pub fn args_to_send(&self) -> String {
        let empty = self.raw.as_deref().is_some_and(|r| r.trim().is_empty());
        if self.args_broken() || empty {
            "{}".to_string()
        } else {
            self.args_text()
        }
    }
}

/// Where a user message came from when the person didn't write it. Servers see these as ordinary user messages; Betty
/// keeps the difference so that a rewind goes back to the person's own requests, not to a note Betty added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// A hook asked the model to carry on, with this message.
    Hook,
    /// The summary that replaced the conversation when it was compacted.
    Summary,
    /// A question put to the model to the side of the conversation (whether a goal has been met, say). It is sent
    /// once and never kept in the conversation.
    Aside,
    /// Something said to the model while it was working on a request (see [`crate::mail`]).
    WhileWorking,
}

/// One entry in the conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    /// What the user asked, or something Betty put in the user's place (see [`Origin`]).
    User {
        content: Vec<Part>,
        /// Where the message came from when it isn't the person's own request. None means it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<Origin>,
    },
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
        /// Pictures the tool handed back (a picture file it read, a screenshot).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
}

impl Message {
    /// A user message holding one piece of text.
    pub fn user(text: impl Into<String>) -> Self {
        Message::User {
            content: vec![Part::text(text)],
            origin: None,
        }
    }

    /// A user message from its parts (text and pictures).
    pub fn user_parts(content: Vec<Part>) -> Self {
        Message::User { content, origin: None }
    }

    /// A user message Betty added in the person's place.
    pub fn from_betty(origin: Origin, text: impl Into<String>) -> Self {
        Message::User {
            content: vec![Part::text(text)],
            origin: Some(origin),
        }
    }

    /// The person's own request (a user message Betty didn't add).
    pub fn is_request(&self) -> bool {
        matches!(self, Message::User { origin: None, .. })
    }

    /// Something said to the model while it was working on a request.
    pub fn came_while_working(&self) -> bool {
        matches!(
            self,
            Message::User {
                origin: Some(Origin::WhileWorking),
                ..
            }
        )
    }

    /// A tool result with no pictures.
    pub fn tool(
        call_id: impl Into<String>,
        name: impl Into<String>,
        output: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Message::Tool {
            call_id: call_id.into(),
            name: name.into(),
            output: output.into(),
            is_error,
            images: Vec::new(),
        }
    }

    /// The text of a user message, its text parts joined; empty for other messages.
    pub fn user_text(&self) -> String {
        match self {
            Message::User { content, .. } => content
                .iter()
                .filter_map(|p| match p {
                    Part::Text { text } => Some(text.as_str()),
                    Part::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    /// The pictures in a user message or a tool result.
    pub fn images(&self) -> Vec<&Image> {
        match self {
            Message::User { content, .. } => content
                .iter()
                .filter_map(|p| match p {
                    Part::Image(i) => Some(i),
                    Part::Text { .. } => None,
                })
                .collect(),
            Message::Tool { images, .. } => images.iter().collect(),
            Message::Assistant { .. } => Vec::new(),
        }
    }

    /// Roughly how many characters this message adds to a request, its thinking included. Used to guess the
    /// prompt's size between calls.
    pub fn approx_chars(&self) -> usize {
        self.approx_chars_sent(true)
    }

    /// Roughly how many characters this message adds to a request, in characters rather than bytes (so text in
    /// scripts that need several bytes a character isn't counted several times over). `with_thinking` says whether
    /// the reply's thinking is sent, which it isn't always (see [`Request::thinking_from`](crate::Request)).
    pub fn approx_chars_sent(&self, with_thinking: bool) -> usize {
        let chars = |s: &str| s.chars().count();
        match self {
            Message::User { .. } => chars(&self.user_text()) + self.images().len() * IMAGE_CHARS,
            Message::Assistant {
                text, thinking, calls, ..
            } => {
                let thinking = if with_thinking { chars(thinking) } else { 0 };
                chars(text)
                    + thinking
                    + calls
                        .iter()
                        .map(|c| chars(&c.name) + chars(&c.args_to_send()))
                        .sum::<usize>()
            }
            Message::Tool { output, images, .. } => chars(output) + images.len() * IMAGE_CHARS,
        }
    }
}

/// What [`close_open_calls`] changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Repaired {
    /// Tool calls that had no result and were given one saying they never finished.
    pub added: usize,
    /// Tool results that answered no call of the reply before them (or answered one a second time), left out.
    pub dropped: usize,
}

impl Repaired {
    pub fn changed(&self) -> bool {
        self.added + self.dropped > 0
    }
}

/// What a tool call is answered with when the conversation stopped before its result was written: Betty was closed
/// or killed while the call ran, say, and the conversation is being carried on from its log.
pub const ENDED_BEFORE_RESULT: &str = "[the session ended before this finished]";

/// Put a conversation back into the shape every model server insists on: each tool call has exactly one result,
/// straight after the reply that made it, in the order the calls were made. A conversation read back from a log can
/// break this when the session stopped between a reply and its results (the last results never written), or when a
/// line of the log couldn't be read. Missing results are added as errors saying the call never finished; results
/// that answer nothing are left out. A conversation already in shape is left exactly as it is.
pub fn close_open_calls(messages: &mut Vec<Message>) -> Repaired {
    let mut repaired = Repaired::default();
    let mut out = Vec::with_capacity(messages.len());
    // The calls of the latest reply, and the results that answered them so far.
    let mut open: Vec<ToolCall> = Vec::new();
    let mut answers: Vec<Message> = Vec::new();

    fn close(open: &mut Vec<ToolCall>, answers: &mut Vec<Message>, out: &mut Vec<Message>, repaired: &mut Repaired) {
        for call in open.drain(..) {
            let found = answers
                .iter()
                .position(|m| matches!(m, Message::Tool { call_id, .. } if *call_id == call.id));
            match found {
                Some(i) => out.push(answers.remove(i)),
                None => {
                    repaired.added += 1;
                    out.push(Message::tool(call.id, call.name, ENDED_BEFORE_RESULT, true));
                }
            }
        }
        answers.clear();
    }

    for m in messages.drain(..) {
        match &m {
            Message::Tool { call_id, .. } => {
                let asked = open.iter().any(|c| c.id == *call_id);
                let answered = answers
                    .iter()
                    .any(|a| matches!(a, Message::Tool { call_id: id, .. } if id == call_id));
                if asked && !answered {
                    answers.push(m);
                } else {
                    repaired.dropped += 1;
                }
            }
            _ => {
                close(&mut open, &mut answers, &mut out, &mut repaired);
                if let Message::Assistant { calls, .. } = &m {
                    open = calls.clone();
                }
                out.push(m);
            }
        }
    }
    close(&mut open, &mut answers, &mut out, &mut repaired);
    *messages = out;
    repaired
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
    fn broken_arguments_go_back_as_an_empty_object() {
        let broken = ToolCall::from_raw("1", "write", r#"{"path": "b.txt", "content": "unfin"#);
        assert_eq!(broken.args_to_send(), "{}");
        let fine = ToolCall::from_raw("2", "write", r#"{"path":  "b.txt"}"#);
        assert_eq!(fine.args_to_send(), r#"{"path":  "b.txt"}"#);
    }

    #[test]
    fn empty_arguments_mean_no_arguments() {
        let call = ToolCall::from_raw("1", "list", "");
        assert_eq!(call.args, serde_json::json!({}));
    }

    #[test]
    fn empty_arguments_go_back_as_an_empty_object() {
        assert_eq!(ToolCall::from_raw("1", "list", "").args_to_send(), "{}");
        assert_eq!(ToolCall::from_raw("1", "list", "  \n").args_to_send(), "{}");
    }

    #[test]
    fn sizes_are_counted_in_characters_and_old_thinking_can_be_left_out() {
        let user = Message::user("é".repeat(100));
        assert_eq!(user.approx_chars(), 100);
        let reply = Message::Assistant {
            text: "ok".into(),
            thinking: "hmm".into(),
            calls: vec![],
            server_state: None,
        };
        assert_eq!(reply.approx_chars_sent(true), 5);
        assert_eq!(reply.approx_chars_sent(false), 2);
    }

    fn reply_with(ids: &[&str]) -> Message {
        Message::Assistant {
            text: String::new(),
            thinking: String::new(),
            calls: ids
                .iter()
                .map(|id| ToolCall::new(*id, "read", serde_json::json!({})))
                .collect(),
            server_state: None,
        }
    }

    #[test]
    fn a_conversation_in_shape_is_left_alone() {
        let mut messages = vec![
            Message::user("go"),
            reply_with(&["a", "b"]),
            Message::tool("a", "read", "1", false),
            Message::tool("b", "read", "2", false),
            Message::user("again"),
        ];
        let before = messages.clone();
        assert!(!close_open_calls(&mut messages).changed());
        assert_eq!(messages, before);
    }

    #[test]
    fn calls_left_without_a_result_get_one() {
        // Cut after the reply: no results were written at all.
        let mut messages = vec![Message::user("go"), reply_with(&["a", "b"])];
        let r = close_open_calls(&mut messages);
        assert_eq!(r, Repaired { added: 2, dropped: 0 });
        assert_eq!(messages.len(), 4);
        assert!(
            matches!(&messages[2], Message::Tool { call_id, output, is_error: true, .. } if call_id == "a" && output == ENDED_BEFORE_RESULT)
        );
        assert!(matches!(&messages[3], Message::Tool { call_id, .. } if call_id == "b"));

        // Cut between two results, with the person's next request after it.
        let mut messages = vec![
            Message::user("go"),
            reply_with(&["a", "b"]),
            Message::tool("a", "read", "1", false),
            Message::user("carry on"),
        ];
        assert_eq!(close_open_calls(&mut messages).added, 1);
        assert!(matches!(&messages[3], Message::Tool { call_id, .. } if call_id == "b"));
        assert!(messages[4].is_request());
    }

    #[test]
    fn results_that_answer_nothing_are_left_out() {
        let mut messages = vec![
            Message::user("go"),
            reply_with(&["a"]),
            Message::tool("a", "read", "1", false),
            Message::tool("a", "read", "again", false),
            Message::tool("zzz", "read", "stray", false),
        ];
        assert_eq!(close_open_calls(&mut messages), Repaired { added: 0, dropped: 2 });
        assert_eq!(messages.len(), 3);
    }
}
