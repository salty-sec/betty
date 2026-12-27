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
//! Ordinary text mustn't turn into a real call, so a marker counts only at the start of a line (after any spaces or
//! tabs) and outside a ``` code block, and a call counts only when it names one of the tools the request offered. Text
//! the model wrote around its calls is kept.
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
    /// The text still to be sorted starts at the start of a line, where a call's marker may come.
    line_start: bool,
    /// Inside a ``` code block, where a call's marker is only an example.
    in_fence: bool,
    held: String,
}

impl ContentFilter {
    /// `think_open`: the prompt itself opened a `<think>` block, so the reply begins inside it. `look_for_calls`:
    /// hold back text from the first tool-call marker on (at the start of a line, outside a code block).
    pub fn new(think_open: bool, look_for_calls: bool) -> Self {
        ContentFilter {
            state: if think_open { State::Think } else { State::Start },
            pending: String::new(),
            look_for_calls,
            strip_lead: false,
            line_start: true,
            in_fence: false,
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
                        self.line_start = true;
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
                        self.line_start = true;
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
                    if !self.look_for_calls {
                        if !self.pending.is_empty() {
                            out.push(Delta::Text(std::mem::take(&mut self.pending)));
                        }
                        return;
                    }
                    self.sort_lines(out);
                    return;
                }
                State::Held => return,
            }
        }
    }
}

impl ContentFilter {
    /// Send on the text line by line, holding back from a line that starts a tool call. The start of a line is held
    /// until it is clear whether it starts a call or a code block; the rest of a line goes straight through.
    fn sort_lines(&mut self, out: &mut Vec<Delta>) {
        loop {
            if self.pending.is_empty() {
                return;
            }
            if !self.line_start {
                let newline = self.pending.find('\n');
                let end = newline.map_or(self.pending.len(), |i| i + 1);
                self.line_start = newline.is_some();
                out.push(Delta::Text(self.pending.drain(..end).collect()));
                continue;
            }
            let newline = self.pending.find('\n');
            let end = newline.map_or(self.pending.len(), |i| i + 1);
            let line = &self.pending[..end];
            let t = line.trim_start_matches([' ', '\t']);
            let indent = line.len() - t.len();
            if t.starts_with(FENCE) {
                self.in_fence = !self.in_fence;
            } else if !self.in_fence && CALL_MARKERS.iter().any(|m| t.starts_with(m)) {
                if indent > 0 {
                    out.push(Delta::Text(self.pending[..indent].to_string()));
                }
                self.held = self.pending[indent..].to_string();
                self.pending.clear();
                self.state = State::Held;
                return;
            } else if newline.is_none()
                && (t.is_empty()
                    || FENCE.starts_with(t)
                    || (!self.in_fence && CALL_MARKERS.iter().any(|m| m.starts_with(t))))
            {
                // Not yet clear what this line is: wait for more of it.
                return;
            }
            self.line_start = newline.is_some();
            out.push(Delta::Text(self.pending.drain(..end).collect()));
        }
    }
}

/// What opens and closes a code block in Markdown.
const FENCE: &str = "```";

/// Where the first tool-call marker in `s` starts, counting only a marker at the start of a line (after any spaces or
/// tabs) and outside a ``` code block. `s` is taken to begin at the start of a line, outside a code block.
fn find_marker(s: &str) -> Option<usize> {
    let mut in_fence = false;
    let mut at = 0;
    for line in s.split_inclusive('\n') {
        let t = line.trim_start_matches([' ', '\t']);
        if t.starts_with(FENCE) {
            in_fence = !in_fence;
        } else if !in_fence && CALL_MARKERS.iter().any(|m| t.starts_with(m)) {
            return Some(at + line.len() - t.len());
        }
        at += line.len();
    }
    None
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

/// Find tool calls written into `text`, which is taken to begin at the start of a line. Returns the text with the
/// calls taken out (what the model wrote before, between and after them) and the calls, or `None` when the text holds
/// no recognisable call to one of `tools`. A marker counts only at the start of a line and outside a ``` code block,
/// and a group of calls that names none of `tools` stays in the text as it was. Calls come back with empty ids
/// unless the model gave one; the loop gives each call its own.
pub fn extract_calls(text: &str, tools: &[ToolSpec]) -> Option<(String, Vec<ToolCall>)> {
    let mut calls = Vec::new();
    let mut kept = String::new();
    let mut rest = text;
    while let Some(at) = find_marker(rest) {
        kept.push_str(&rest[..at]);
        let group = &rest[at..];
        let (found, used) = call_group(group, tools);
        let used = used.max(1).min(group.len());
        let known: Vec<ToolCall> = found
            .into_iter()
            .filter(|c| tools.iter().any(|t| t.name == c.name))
            .collect();
        if known.is_empty() {
            kept.push_str(&group[..used]);
        } else {
            calls.extend(known);
        }
        rest = &group[used..];
    }
    kept.push_str(rest);
    if calls.is_empty() {
        return whole_reply_call(text, tools);
    }
    Some((kept.trim().to_string(), calls))
}

/// The calls in one group starting at a marker, and how much of `s` the group takes up. A group cut off partway
/// takes the rest of the text.
fn call_group(s: &str, tools: &[ToolSpec]) -> (Vec<ToolCall>, usize) {
    const TOOL_CALL_CLOSE: &str = "</tool_call>";
    const FUNCTION_CLOSE: &str = "</function>";
    if let Some(body) = s.strip_prefix("<tool_call>") {
        let (inner, used) = match body.find(TOOL_CALL_CLOSE) {
            Some(end) => (&body[..end], s.len() - body.len() + end + TOOL_CALL_CLOSE.len()),
            None => (body, s.len()),
        };
        let inner = inner.trim();
        let calls = if inner.starts_with("<function=") {
            xml_calls(inner, tools)
        } else {
            json_call(inner).into_iter().collect()
        };
        return (calls, used);
    }
    if s.starts_with("<function=") {
        let mut used = s.find(FUNCTION_CLOSE).map_or(s.len(), |e| e + FUNCTION_CLOSE.len());
        // A closing `</tool_call>` whose opening tag the server swallowed goes with the call.
        let after = s[used..].trim_start();
        if let Some(r) = after.strip_prefix(TOOL_CALL_CLOSE) {
            used = s.len() - r.len();
        }
        return (xml_calls(&s[..used], tools), used);
    }
    if let Some(body) = s.strip_prefix("[TOOL_CALLS]") {
        let (calls, used) = mistral_calls(body);
        return (calls, s.len() - body.len() + used);
    }
    if let Some(body) = s.strip_prefix("<|python_tag|>") {
        let (calls, used) = llama_calls(body);
        return (calls, s.len() - body.len() + used);
    }
    (Vec::new(), 0)
}

/// Llama's `<|python_tag|>` body: one or more call objects, separated by `;` between them (and only there, so a `;`
/// inside an argument stays where it is). Returns the calls and how much of `body` they take up.
fn llama_calls(body: &str) -> (Vec<ToolCall>, usize) {
    let b = body.as_bytes();
    let mut calls = Vec::new();
    let mut i = 0;
    let skip_ws = |i: &mut usize| {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    };
    loop {
        let mut j = i;
        skip_ws(&mut j);
        if j >= b.len() || b[j] != b'{' {
            break;
        }
        let end = value_end(body, j).unwrap_or(body.len());
        calls.extend(json_call(&body[j..end]));
        i = end;
        let mut k = i;
        skip_ws(&mut k);
        if k < b.len() && b[k] == b';' {
            i = k + 1;
        } else {
            break;
        }
    }
    (calls, i)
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

/// The parts of a call object, `{"name": ..., "arguments": {...}}` (or `"parameters"`, and an optional `"id"`): the
/// name, the arguments' text exactly as written (`None` when there are none), and the id.
fn json_call_parts(body: &str) -> Option<(String, Option<String>, String)> {
    let start = body.find('{')?;
    let body = &body[start..];
    let spans = object_spans(body);
    let text_of = |key: &str| {
        spans
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, r)| serde_json::from_str::<String>(&body[r.clone()]).ok())
    };
    let name = text_of("name")?;
    let id = text_of("id").unwrap_or_default();
    let args = spans
        .iter()
        .find(|(k, _)| k == "arguments" || k == "parameters")
        .map(|(_, r)| &body[r.clone()]);
    let raw = args.map(|a| {
        if a.starts_with('"') {
            // Some models write the arguments as a JSON string holding JSON.
            serde_json::from_str::<String>(a).unwrap_or_else(|_| a.to_string())
        } else {
            a.to_string()
        }
    });
    Some((name, raw, id))
}

/// A call object, keeping the arguments' text exactly as written. A call written with no arguments gets `{}`, since
/// servers refuse a call sent back with empty arguments.
fn json_call(body: &str) -> Option<ToolCall> {
    let (name, raw, id) = json_call_parts(body)?;
    let raw = raw.filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "{}".into());
    Some(ToolCall::from_raw(id, name, raw))
}

/// Mistral's shapes, after `[TOOL_CALLS]`: a JSON array of calls, or `name[ARGS]{...}`. Only the first value is read,
/// so text after it isn't taken for part of the call, and each call's arguments keep the text the model wrote.
/// Returns the calls and how much of `body` they take up.
fn mistral_calls(body: &str) -> (Vec<ToolCall>, usize) {
    let lead = body.len() - body.trim_start().len();
    let t = &body[lead..];
    if t.starts_with('[') {
        let end = value_end(t, 0).unwrap_or(t.len());
        let calls = array_items(&t[..end]).into_iter().filter_map(json_call).collect();
        return (calls, lead + end);
    }
    let Some(args_at) = body.find("[ARGS]") else {
        return (Vec::new(), 0);
    };
    let name = body[..args_at].split("[CALL_ID]").next().unwrap_or("").trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return (Vec::new(), 0);
    }
    let args = &body[args_at + "[ARGS]".len()..];
    let lead = args.len() - args.trim_start().len();
    let end = if args[lead..].starts_with('{') {
        value_end(args, lead).unwrap_or(args.len())
    } else {
        args.find('\n').unwrap_or(args.len())
    };
    let raw = args[lead..end].trim_end();
    let raw = if raw.is_empty() { "{}" } else { raw };
    (vec![ToolCall::from_raw("", name, raw)], body.len() - args.len() + end)
}

/// The items of the JSON array at the start of `s`, each as the text it was written as. An array cut off partway
/// gives the items so far, the last running to the end.
fn array_items(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 1;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] == b']' {
            return out;
        }
        let Some(end) = value_end(s, i) else {
            out.push(&s[i..]);
            return out;
        };
        out.push(&s[i..end]);
        i = end;
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == b',' {
            i += 1;
        } else {
            return out;
        }
    }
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
            let kinds = schema.and_then(|p| p.get(key)).map(kinds).unwrap_or_default();
            args.insert(key.to_string(), typed(value, &kinds));
        }
        calls.push(ToolCall::new("", name, Value::Object(args)));
    }
    calls
}

/// The kinds of value a parameter's schema allows: its `type` (one, or a list), or those of its `anyOf` or `oneOf`,
/// which is how an optional value is often written. Empty when the schema doesn't say.
fn kinds(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(one)) => vec![one],
        Some(Value::Array(several)) => several.iter().filter_map(Value::as_str).collect(),
        _ => {
            let choices = ["anyOf", "oneOf"]
                .iter()
                .find_map(|k| schema.get(k))
                .and_then(Value::as_array);
            let all: Vec<Vec<&str>> = choices.into_iter().flatten().map(kinds).collect();
            // One choice that doesn't say what it is leaves everything open.
            if all.iter().any(Vec::is_empty) {
                vec![]
            } else {
                all.concat()
            }
        }
    }
}

/// A parameter's text as a value of one of the kinds the tool's schema allows. Text stays text wherever it may be
/// text; it is read as something else only where it can't be, or where the schema doesn't say.
fn typed(value: &str, kinds: &[&str]) -> Value {
    let text = || Value::String(value.to_string());
    let bare = value.trim();
    let parsed = serde_json::from_str::<Value>(bare).ok();
    let may_be = |kind: &str| kinds.contains(&kind);
    if kinds.is_empty() {
        return parsed.filter(|v| !v.is_string()).unwrap_or_else(text);
    }
    if may_be("null") && bare == "null" {
        return Value::Null;
    }
    if may_be("string") {
        return text();
    }
    if may_be("boolean") && ["true", "false"].contains(&bare.to_ascii_lowercase().as_str()) {
        return Value::Bool(bare.eq_ignore_ascii_case("true"));
    }
    parsed
        .filter(|v| match v {
            Value::Number(_) => may_be("integer") || may_be("number"),
            // A list or an object of the wrong kind says more as it is than as text.
            Value::Object(_) | Value::Array(_) => may_be("object") || may_be("array"),
            _ => false,
        })
        .unwrap_or_else(text)
}

/// A reply that is nothing but one call object naming a known tool.
fn whole_reply_call(text: &str, tools: &[ToolSpec]) -> Option<(String, Vec<ToolCall>)> {
    let t = text.trim();
    if !(t.starts_with('{') && t.ends_with('}')) || tools.is_empty() {
        return None;
    }
    // Without arguments it is more likely a piece of data than a call.
    let (_, raw, _) = json_call_parts(t)?;
    if raw.is_none_or(|r| r.trim().is_empty()) {
        return None;
    }
    let call = json_call(t)?;
    if !tools.iter().any(|s| s.name == call.name) || call.args_broken() {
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
        let tool = |name: &str, parameters| ToolSpec {
            name: name.into(),
            description: String::new(),
            parameters,
        };
        vec![
            tool(
                "write",
                json!({"type": "object", "properties": {
                    "path": {"type": "string"}, "content": {"type": "string"},
                    "line": {"type": "integer"}, "force": {"type": "boolean"}, "tags": {"type": "array"}
                }}),
            ),
            tool(
                "read",
                json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ),
            tool(
                "bash",
                json!({"type": "object", "properties": {"command": {"type": "string"}}}),
            ),
            tool("list", json!({"type": "object", "properties": {}})),
        ]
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
    fn optional_text_stays_text() {
        let schema = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        let read = |value: &str, s: &Value| typed(value, &kinds(s));
        for optional in [
            schema(r#"{"anyOf": [{"type": "string"}, {"type": "null"}], "default": null}"#),
            schema(r#"{"oneOf": [{"type": "null"}, {"type": "string"}]}"#),
            schema(r#"{"type": ["string", "null"]}"#),
        ] {
            assert_eq!(read("12345", &optional), "12345");
            assert_eq!(read("true", &optional), "true");
            assert_eq!(read("{\"a\": 1}", &optional), "{\"a\": 1}");
            assert_eq!(read("null", &optional), Value::Null);
        }
        let number = schema(r#"{"anyOf": [{"type": "integer"}, {"type": "null"}]}"#);
        assert_eq!(read("5", &number), 5);
        assert_eq!(read("None of them", &number), "None of them");
        let list = schema(r#"{"anyOf": [{"type": "array", "items": {"type": "string"}}, {"type": "null"}]}"#);
        assert_eq!(read("[\"a\"]", &list), json!(["a"]));
        // Nothing said, or something this doesn't follow: read it as what it looks like, as before.
        for open in [
            schema("{}"),
            schema(r##"{"anyOf": [{"$ref": "#/x"}, {"type": "null"}]}"##),
        ] {
            assert_eq!(read("5", &open), 5);
            assert_eq!(read("five", &open), "five");
        }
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
    fn a_semicolon_inside_a_llama_argument_stays_where_it_is() {
        let text = "<|python_tag|>{\"name\": \"bash\", \"parameters\": {\"command\": \"cd a; ls\"}}; \
                    {\"name\": \"read\", \"parameters\": {\"path\": \"b;c\"}}";
        let (rest, calls) = extract_calls(text, &tools()).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].args, json!({"command": "cd a; ls"}));
        assert_eq!(calls[0].raw.as_deref(), Some("{\"command\": \"cd a; ls\"}"));
        assert_eq!(calls[1].args, json!({"path": "b;c"}));
        assert_eq!(rest, "");
    }

    #[test]
    fn markers_in_ordinary_text_and_code_blocks_are_not_calls() {
        // Mid-line, the marker is the model talking about the format.
        let text =
            "Models write <tool_call>{\"name\": \"write\", \"arguments\": {\"path\": \"x\"}}</tool_call> like this.";
        assert!(extract_calls(text, &tools()).is_none());
        // In a code block, it is an example.
        let text = "Here is the format:\n```\n<tool_call>\n{\"name\": \"write\", \"arguments\": {\"path\": \"x\"}}\n</tool_call>\n```\nThat's all.";
        assert!(extract_calls(text, &tools()).is_none());
        // Naming a tool that wasn't offered, it stays text.
        let text = "<tool_call>{\"name\": \"launch\", \"arguments\": {}}</tool_call>";
        assert!(extract_calls(text, &tools()).is_none());
        // After a code block closes, a marker at the start of a line counts again.
        let text = "```\n<tool_call>{}</tool_call>\n```\n<tool_call>{\"name\": \"read\", \"arguments\": {\"path\": \"y\"}}</tool_call>";
        let (rest, calls) = extract_calls(text, &tools()).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read");
        assert!(rest.starts_with("```"), "{rest:?}");
    }

    #[test]
    fn text_around_calls_is_kept() {
        let text = "Reading both.\n<tool_call>{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}</tool_call>\n\
                    Then the second.\n<tool_call>{\"name\": \"read\", \"arguments\": {\"path\": \"b\"}}</tool_call>\n\
                    I'll wait for both.";
        let (rest, calls) = extract_calls(text, &tools()).unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(rest, "Reading both.\n\nThen the second.\n\nI'll wait for both.");
        // Mistral's array form, with words after it: only the array is the call.
        let (rest, calls) = extract_calls(
            "[TOOL_CALLS][{\"name\": \"read\", \"arguments\": {\"path\":  \"x\"}, \"id\": \"abc123def\"}] Done.",
            &tools(),
        )
        .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].raw.as_deref(),
            Some("{\"path\":  \"x\"}"),
            "the arguments go back byte for byte"
        );
        assert_eq!(calls[0].id, "abc123def");
        assert_eq!(rest, "Done.");
    }

    #[test]
    fn a_call_with_no_arguments_gets_an_empty_object() {
        for text in [
            "<tool_call>{\"name\": \"list\"}</tool_call>",
            "<|python_tag|>{\"name\": \"list\"}",
            "[TOOL_CALLS]list[ARGS]",
            "[TOOL_CALLS][{\"name\": \"list\"}]",
        ] {
            let (_, calls) = extract_calls(text, &tools()).unwrap_or_else(|| panic!("{text}"));
            assert_eq!(calls[0].raw.as_deref(), Some("{}"), "{text}");
            assert_eq!(calls[0].args_to_send(), "{}", "{text}");
        }
        // A whole reply that is only a name, with no arguments, is more likely data than a call.
        assert!(extract_calls("{\"name\": \"list\"}", &tools()).is_none());
    }

    #[test]
    fn the_filter_shows_markers_mid_line_and_in_code_blocks() {
        let mut f = ContentFilter::new(false, true);
        let (text, _) = stream(
            &mut f,
            &[
                "Use <tool",
                "_call> tags.\n``",
                "`\n<tool_call>{}</tool_call>\n``",
                "`\nDone.",
            ],
        );
        assert_eq!(
            text,
            "Use <tool_call> tags.\n```\n<tool_call>{}</tool_call>\n```\nDone."
        );
        assert!(f.held().is_empty());
        let mut f = ContentFilter::new(false, true);
        let (text, _) = stream(&mut f, &["Now:\n  <tool_ca", "ll>{\"name\""]);
        assert_eq!(text, "Now:\n  ");
        assert!(f.held().starts_with("<tool_call>"));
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
