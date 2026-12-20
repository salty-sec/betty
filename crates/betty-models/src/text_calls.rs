//! Tool calls and thinking written into the reply's text.
//!
//! A server that knows a model's chat template picks the tool calls out of what the model writes and returns them
//! as structured calls, and puts the model's thinking in a field of its own. Not every server does, for every model:
//! a server run without its template's tool parser, or a model newer than the server's parsers, hands back the raw
//! text instead. Betty recognises the common shapes so those models still work:
//!
//! - `<tool_call>{"name": ..., "arguments": {...}}</tool_call>` (Hermes, Qwen 2.5 and 3, many fine-tunes)
//! - `<tool_call><function=name><parameter=key>value</parameter></function></tool_call>` (Qwen 3 Coder and its
//!   relatives), with each value typed by the tool's schema, so `5` becomes a number where the schema says number
//!   and stays text where it says string
//! - `[TOOL_CALLS][{"name": ..., "arguments": {...}}]` and `[TOOL_CALLS]name[ARGS]{...}` (Mistral)
//! - `<|python_tag|>{"name": ..., "parameters": {...}}` (Llama 3.1 and later)
//! - a reply that is nothing but `{"name": ..., "arguments": {...}}` naming one of the tools
//!
//! and thinking written between `<think>` and `</think>` at the start of the reply.
//!
//! While a reply streams, [`ContentFilter`] sends thinking to the thinking stream and holds back anything from the
//! start of a tool call on, so the person watching doesn't see raw call markup. After the reply, [`split_think`] and
//! [`extract_calls`] take the whole text apart.

use betty_core::{Delta, ToolCall, ToolSpec};
use serde_json::{Map, Value};
use std::ops::Range;

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";
/// The markers that start a tool call written as text.
const CALL_MARKERS: &[&str] = &["<tool_call>", "<function=", "[TOOL_CALLS]", "<|python_tag|>"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Nothing but whitespace has arrived; it isn't known yet whether the reply starts with thinking.
    Start,
    Think,
    Text,
    /// A tool call has started; the rest is held back.
    Held,
}

/// Sorts streamed text into thinking, text to show, and text held back because it is a tool call.
#[derive(Debug)]
pub struct ContentFilter {
    state: State,
    pending: String,
    look_for_calls: bool,
    /// Text that followed `</think>` starts with blank lines that aren't worth showing.
    strip_lead: bool,
    held: String,
}

impl ContentFilter {
    /// `think_open`: the prompt itself opened a `<think>` block, so the reply begins inside it. `look_for_calls`:
    /// hold back text from the first tool-call marker on.
    pub fn new(think_open: bool, look_for_calls: bool) -> Self {
        ContentFilter {
            state: if think_open { State::Think } else { State::Start },
            pending: String::new(),
            look_for_calls,
            strip_lead: false,
            held: String::new(),
        }
    }

    /// The next piece of the reply's text, and what to send on for it.
    pub fn push(&mut self, piece: &str) -> Vec<Delta> {
        let mut out = Vec::new();
        if self.state == State::Held {
            self.held.push_str(piece);
            return out;
        }
        self.pending.push_str(piece);
        self.run(&mut out);
        out
    }

    /// The reply ended: send what was being kept back in case it was the start of a tag.
    pub fn finish(&mut self) -> Vec<Delta> {
        let rest = std::mem::take(&mut self.pending);
        match self.state {
            State::Think if !rest.is_empty() => vec![Delta::Thinking(rest)],
            State::Start | State::Text if !rest.trim().is_empty() || (!rest.is_empty() && !self.strip_lead) => {
                vec![Delta::Text(rest)]
            }
            _ => Vec::new(),
        }
    }

    /// The text held back from the first tool-call marker on. When it turns out not to hold a call after all, the
    /// client sends it on at the end so nothing the model wrote is lost.
    pub fn held(&self) -> &str {
        &self.held
    }

    fn run(&mut self, out: &mut Vec<Delta>) {
        loop {
            match self.state {
                State::Start => {
                    let t = self.pending.trim_start();
                    if t.is_empty() || (t.len() < THINK_OPEN.len() && THINK_OPEN.starts_with(t)) {
                        return;
                    }
                    if let Some(rest) = t.strip_prefix(THINK_OPEN) {
                        self.pending = rest.to_string();
                        self.state = State::Think;
                    } else {
                        self.state = State::Text;
                    }
                }
                State::Think => {
                    if let Some(at) = self.pending.find(THINK_CLOSE) {
                        let thinking = self.pending[..at].to_string();
                        if !thinking.is_empty() {
                            out.push(Delta::Thinking(thinking));
                        }
                        self.pending = self.pending[at + THINK_CLOSE.len()..].to_string();
                        self.state = State::Text;
                        self.strip_lead = true;
                    } else {
                        let keep = partial_suffix(&self.pending, &[THINK_CLOSE]);
                        let send = self.pending.len() - keep;
                        if send > 0 {
                            out.push(Delta::Thinking(self.pending[..send].to_string()));
                            self.pending.drain(..send);
                        }
                        return;
                    }
                }
                State::Text => {
                    if self.strip_lead {
                        let trimmed = self.pending.trim_start();
                        if trimmed.is_empty() {
                            self.pending.clear();
                            return;
                        }
                        self.pending = trimmed.to_string();
                        self.strip_lead = false;
                    }
                    if self.look_for_calls
                        && let Some(at) = first_marker(&self.pending)
                    {
                        let before = &self.pending[..at];
                        if !before.is_empty() {
                            out.push(Delta::Text(before.to_string()));
                        }
                        self.held = self.pending[at..].to_string();
                        self.pending.clear();
                        self.state = State::Held;
                        return;
                    }
                    let keep = if self.look_for_calls {
                        partial_suffix(&self.pending, CALL_MARKERS)
                    } else {
                        0
                    };
                    let send = self.pending.len() - keep;
                    if send > 0 {
                        out.push(Delta::Text(self.pending[..send].to_string()));
                        self.pending.drain(..send);
                    }
                    return;
                }
                State::Held => return,
            }
        }
    }
}

/// The length of the longest end of `s` that could be the start of one of `tags`.
fn partial_suffix(s: &str, tags: &[&str]) -> usize {
    let mut best = 0;
    for tag in tags {
        for len in (1..tag.len()).rev() {
            if len <= best || len > s.len() || !s.is_char_boundary(s.len() - len) {
                continue;
            }
            if tag.starts_with(&s[s.len() - len..]) {
                best = len;
                break;
            }
        }
    }
    best
}

fn first_marker(s: &str) -> Option<usize> {
    CALL_MARKERS.iter().filter_map(|m| s.find(m)).min()
}

/// Split thinking written inline from the rest of the reply. `think_open`: the prompt opened the `<think>` block, so
/// everything up to `</think>` is thinking. Returns `None` when the reply holds no inline thinking.
pub fn split_think(content: &str, think_open: bool) -> Option<(String, String)> {
    let inner = if think_open {
        content
    } else {
        content.trim_start().strip_prefix(THINK_OPEN)?
    };
    Some(match inner.find(THINK_CLOSE) {
        Some(at) => (
            inner[..at].to_string(),
            inner[at + THINK_CLOSE.len()..].trim_start().to_string(),
        ),
        None => (inner.to_string(), String::new()),
    })
}

/// Find tool calls written into `text`. Returns the text before the first call and the calls, or `None` when the
/// text holds no recognisable call. Calls come back with empty ids; the loop gives each one its own.
pub fn extract_calls(text: &str, tools: &[ToolSpec]) -> Option<(String, Vec<ToolCall>)> {
    let Some(at) = first_marker(text) else {
        return whole_reply_call(text, tools);
    };
    let before = text[..at].trim_end().to_string();
    let rest = &text[at..];
    let mut calls = Vec::new();
    if rest.starts_with("<tool_call>") || rest.starts_with("<function=") {
        for block in blocks(rest, "<tool_call>", "</tool_call>") {
            let body = block.trim();
            if body.starts_with("<function=") {
                calls.extend(xml_calls(body, tools));
            } else if let Some(call) = json_call(body) {
                calls.push(call);
            }
        }
        if calls.is_empty() && rest.starts_with("<function=") {
            calls.extend(xml_calls(rest, tools));
        }
    } else if let Some(body) = rest.strip_prefix("[TOOL_CALLS]") {
        calls.extend(mistral_calls(body));
    } else if let Some(body) = rest.strip_prefix("<|python_tag|>") {
        for part in body.split(';') {
            if let Some(call) = json_call(part.trim()) {
                calls.push(call);
            }
        }
    }
    if calls.is_empty() { None } else { Some((before, calls)) }
}

/// The pieces of `text` between each `open` and its `close` (or the end, for a block cut off partway). Text that
/// starts without `open` counts as one block.
fn blocks<'a>(text: &'a str, open: &str, close: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = text;
    if !rest.starts_with(open) {
        let end = rest.find(open).unwrap_or(rest.len());
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    while let Some(start) = rest.find(open) {
        let body = &rest[start + open.len()..];
        match body.find(close) {
            Some(end) => {
                out.push(&body[..end]);
                rest = &body[end + close.len()..];
            }
            None => {
                out.push(body);
                break;
            }
        }
    }
    out
}

/// `{"name": ..., "arguments": {...}}` (or `"parameters"`), keeping the arguments' text exactly as written.
fn json_call(body: &str) -> Option<ToolCall> {
    let start = body.find('{')?;
    let body = &body[start..];
    let spans = object_spans(body);
    let name_span = spans.iter().find(|(k, _)| k == "name")?.1.clone();
    let name = serde_json::from_str::<String>(&body[name_span]).ok()?;
    let args = spans
        .iter()
        .find(|(k, _)| k == "arguments" || k == "parameters")
        .map(|(_, r)| &body[r.clone()]);
    let raw = match args {
        None => String::new(),
        // Some models write the arguments as a JSON string holding JSON.
        Some(a) if a.starts_with('"') => serde_json::from_str::<String>(a).unwrap_or_else(|_| a.to_string()),
        Some(a) => a.to_string(),
    };
    Some(ToolCall::from_raw("", name, raw))
}

/// Mistral's shapes: a JSON array of calls, or `name[ARGS]{...}` repeated.
fn mistral_calls(body: &str) -> Vec<ToolCall> {
    let trimmed = body.trim_start();
    if trimmed.starts_with('[') {
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        return items
            .iter()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?;
                let args = item
                    .get("arguments")
                    .or_else(|| item.get("parameters"))
                    .cloned()
                    .unwrap_or(Value::Object(Map::new()));
                Some(ToolCall::new(
                    item.get("id").and_then(Value::as_str).unwrap_or(""),
                    name,
                    args,
                ))
            })
            .collect();
    }
    body.split("[TOOL_CALLS]")
        .filter_map(|part| {
            let (head, args) = part.split_once("[ARGS]")?;
            let name = head.split("[CALL_ID]").next()?.trim();
            (!name.is_empty()).then(|| ToolCall::from_raw("", name, args.trim()))
        })
        .collect()
}

/// `<function=name><parameter=key>value</parameter>...</function>`, possibly several.
fn xml_calls(text: &str, tools: &[ToolSpec]) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for block in blocks(text, "<function=", "</function>") {
        let Some((name, body)) = block.split_once('>') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let schema = tools
            .iter()
            .find(|t| t.name == name)
            .and_then(|t| t.parameters.get("properties"));
        let mut args = Map::new();
        for param in blocks(body, "<parameter=", "</parameter>") {
            let Some((key, value)) = param.split_once('>') else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let value = value.strip_prefix('\n').unwrap_or(value);
            let value = value.strip_suffix('\n').unwrap_or(value);
            let kind = schema
                .and_then(|p| p.get(key))
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str);
            args.insert(key.to_string(), typed(value, kind));
        }
        calls.push(ToolCall::new("", name, Value::Object(args)));
    }
    calls
}

/// A parameter's text, typed by what the tool's schema says it is.
fn typed(value: &str, kind: Option<&str>) -> Value {
    let parsed = || serde_json::from_str::<Value>(value.trim()).ok();
    match kind {
        Some("string") => Value::String(value.to_string()),
        Some("integer" | "number") => parsed()
            .filter(Value::is_number)
            .unwrap_or_else(|| Value::String(value.to_string())),
        Some("boolean") => match value.trim().to_ascii_lowercase().as_str() {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::String(value.to_string()),
        },
        Some("object" | "array" | "null") => parsed().unwrap_or_else(|| Value::String(value.to_string())),
        _ => parsed()
            .filter(|v| !v.is_string())
            .unwrap_or_else(|| Value::String(value.to_string())),
    }
}

/// A reply that is nothing but one call object naming a known tool.
fn whole_reply_call(text: &str, tools: &[ToolSpec]) -> Option<(String, Vec<ToolCall>)> {
    let t = text.trim();
    if !(t.starts_with('{') && t.ends_with('}')) || tools.is_empty() {
        return None;
    }
    let call = json_call(t)?;
    if !tools.iter().any(|s| s.name == call.name) || call.args_broken() || call.raw.as_deref() == Some("") {
        return None;
    }
    Some((String::new(), vec![call]))
}

/// The keys of the JSON object at the start of `s`, each with where its value sits in `s`. Stops quietly at the
/// first thing that isn't valid, which is what a cut-off reply needs: a value that runs to the end without closing
/// gets the span to the end.
fn object_spans(s: &str) -> Vec<(String, Range<usize>)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 1;
    let skip_ws = |i: &mut usize| {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    };
    loop {
        skip_ws(&mut i);
        if i >= b.len() || b[i] != b'"' {
            return out;
        }
        let Some(kend) = crate::progress::string_end(&s[i..]) else {
            return out;
        };
        let Ok(key) = serde_json::from_str::<String>(&s[i..i + kend]) else {
            return out;
        };
        i += kend;
        skip_ws(&mut i);
        if i >= b.len() || b[i] != b':' {
            return out;
        }
        i += 1;
        skip_ws(&mut i);
        let start = i;
        let end = value_end(s, i);
        out.push((key, start..end.unwrap_or(s.len())));
        let Some(end) = end else { return out };
        i = end;
        skip_ws(&mut i);
        if i < b.len() && b[i] == b',' {
            i += 1;
        } else {
            return out;
        }
    }
}

/// Where the JSON value starting at `s[i]` ends, or `None` if it runs off the end.
fn value_end(s: &str, i: usize) -> Option<usize> {
    let b = s.as_bytes();
    match *b.get(i)? {
        b'"' => crate::progress::string_end(&s[i..]).map(|e| i + e),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j += crate::progress::string_end(&s[j..])?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']') && !b[j].is_ascii_whitespace() {
                j += 1;
            }
            (j < b.len()).then_some(j)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "write".into(),
            description: String::new(),
            parameters: json!({"type": "object", "properties": {
                "path": {"type": "string"}, "content": {"type": "string"},
                "line": {"type": "integer"}, "force": {"type": "boolean"}, "tags": {"type": "array"}
            }}),
        }]
    }

    fn stream(filter: &mut ContentFilter, pieces: &[&str]) -> (String, String) {
        let (mut text, mut thinking) = (String::new(), String::new());
        let mut deltas: Vec<Delta> = pieces.iter().flat_map(|p| filter.push(p)).collect();
        deltas.extend(filter.finish());
        for d in deltas {
            match d {
                Delta::Text(t) => text.push_str(&t),
                Delta::Thinking(t) => thinking.push_str(&t),
                Delta::ToolProgress { .. } => {}
            }
        }
        (text, thinking)
    }

    #[test]
    fn hermes_calls_keep_their_argument_text_byte_for_byte() {
        let text = "Writing it now.\n<tool_call>\n{\"name\": \"write\", \"arguments\": {\"path\": \"a.txt\",  \"content\": \"hi\"}}\n</tool_call>";
        let (before, calls) = extract_calls(text, &tools()).unwrap();
        assert_eq!(before, "Writing it now.");
        assert_eq!(calls[0].name, "write");
        assert_eq!(
            calls[0].raw.as_deref(),
            Some("{\"path\": \"a.txt\",  \"content\": \"hi\"}")
        );
    }

    #[test]
    fn several_hermes_calls_and_string_encoded_arguments() {
        let text = "<tool_call>{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"b\\\"}\"}</tool_call>\n<tool_call>{\"name\":\"read\",\"arguments\":{}}</tool_call>";
        let (_, calls) = extract_calls(text, &tools()).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].args, json!({"path": "b"}));
        assert_eq!(calls[1].name, "read");
    }

    #[test]
    fn a_call_cut_off_partway_is_kept_with_broken_arguments() {
        let text = "<tool_call>\n{\"name\": \"write\", \"arguments\": {\"path\": \"a.txt\", \"content\": \"half of";
        let (_, calls) = extract_calls(text, &tools()).unwrap();
        assert!(calls[0].args_broken());
    }

    #[test]
    fn xml_parameters_are_typed_by_the_schema() {
        let text = "<tool_call>\n<function=write>\n<parameter=path>\n5.txt\n</parameter>\n<parameter=line>\n12\n</parameter>\n<parameter=force>\nTrue\n</parameter>\n<parameter=tags>\n[\"a\"]\n</parameter>\n<parameter=content>\nline one\n  line two\n</parameter>\n</function>\n</tool_call>";
        let (_, calls) = extract_calls(text, &tools()).unwrap();
        assert_eq!(
            calls[0].args,
            json!({"path": "5.txt", "line": 12, "force": true, "tags": ["a"], "content": "line one\n  line two"})
        );
        let keys: Vec<&String> = calls[0].args.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["path", "line", "force", "tags", "content"]);
    }

    #[test]
    fn mistral_and_llama_shapes() {
        let (_, calls) = extract_calls(
            "[TOOL_CALLS][{\"name\": \"write\", \"arguments\": {\"path\": \"x\"}}]",
            &tools(),
        )
        .unwrap();
        assert_eq!(calls[0].args, json!({"path": "x"}));
        let (_, calls) = extract_calls("[TOOL_CALLS]write[ARGS]{\"path\": \"y\"}", &tools()).unwrap();
        assert_eq!(calls[0].raw.as_deref(), Some("{\"path\": \"y\"}"));
        let (_, calls) = extract_calls(
            "<|python_tag|>{\"name\": \"write\", \"parameters\": {\"path\": \"z\"}}",
            &tools(),
        )
        .unwrap();
        assert_eq!(calls[0].args, json!({"path": "z"}));
    }

    #[test]
    fn a_bare_json_reply_counts_only_when_it_names_a_tool() {
        assert!(extract_calls("{\"name\": \"write\", \"arguments\": {\"path\": \"a\"}}", &tools()).is_some());
        assert!(extract_calls("{\"name\": \"Ada\", \"arguments\": {\"x\": 1}}", &tools()).is_none());
        assert!(extract_calls("Plain words, no calls.", &tools()).is_none());
    }

    #[test]
    fn inline_thinking_is_split_off() {
        assert_eq!(
            split_think("<think>\nhmm\n</think>\n\nThe answer.", false),
            Some(("\nhmm\n".into(), "The answer.".into()))
        );
        assert_eq!(
            split_think("hmm</think>The answer.", true),
            Some(("hmm".into(), "The answer.".into()))
        );
        assert_eq!(split_think("No thinking here.", false), None);
    }

    #[test]
    fn the_filter_routes_thinking_and_holds_back_call_markup() {
        let mut f = ContentFilter::new(false, true);
        let (text, thinking) = stream(
            &mut f,
            &[
                "  <thi",
                "nk>let me see</th",
                "ink>\n\nI'll write it.\n<tool_",
                "call>{\"name\"",
                ": \"write\"}",
            ],
        );
        assert_eq!(thinking, "let me see");
        assert_eq!(text, "I'll write it.\n");
        assert!(f.held().starts_with("<tool_call>"));
    }

    #[test]
    fn the_filter_passes_ordinary_text_through_and_releases_a_partial_tag_at_the_end() {
        let mut f = ContentFilter::new(false, true);
        let (text, thinking) = stream(&mut f, &["Hello ", "there <tool"]);
        assert_eq!(text, "Hello there <tool");
        assert!(thinking.is_empty());
    }

    #[test]
    fn with_think_open_the_reply_starts_as_thinking() {
        let mut f = ContentFilter::new(true, false);
        let (text, thinking) = stream(&mut f, &["pondering", "</think>", "done"]);
        assert_eq!((text.as_str(), thinking.as_str()), ("done", "pondering"));
    }
}
