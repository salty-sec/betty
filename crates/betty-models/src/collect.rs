//! Putting a reply together as it streams in. The three API modules read their own wire formats and hand the pieces
//! to a [`Collector`], which sends deltas on to the loop, keeps time, and builds the [`Reply`] at the end, so what
//! happens to text, thinking and tool calls is the same whichever API they came through.

use crate::{
    profile::{Profile, ToolCallMode},
    progress::CallProgress,
    text_calls::{ContentFilter, extract_calls, split_think},
};
use betty_core::{Delta, Reply, Request, Stop, ToolCall, ToolSpec, Usage};
use serde_json::Value;
use std::{collections::HashMap, time::Instant};

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    args: String,
    progress: CallProgress,
}

pub(crate) struct Collector<'a> {
    on_delta: &'a (dyn Fn(Delta) + Send + Sync),
    filter: ContentFilter,
    look_for_calls: bool,
    think_open: bool,
    content: String,
    thinking: String,
    /// The calls in the order they began.
    calls: Vec<PartialCall>,
    /// Which call each key (an API's own index or id for a call) points at now.
    keys: HashMap<u64, usize>,
    started: Instant,
    first: Option<f64>,
    pub usage: Usage,
    pub stop: Stop,
    pub server_state: Option<Value>,
    /// The reply limit asked for, and whether to believe a server that says it finished when it wrote that many.
    max_tokens: Option<u32>,
    trust_stop: bool,
}

impl<'a> Collector<'a> {
    pub(crate) fn new(
        profile: &Profile,
        req: &Request<'_>,
        trust_stop: bool,
        started: Instant,
        on_delta: &'a (dyn Fn(Delta) + Send + Sync),
    ) -> Self {
        let tools = req.tools;
        let look_for_calls = profile.tool_calls == ToolCallMode::Auto && !tools.is_empty();
        Collector {
            on_delta,
            filter: ContentFilter::new(profile.think_open_in_prompt, look_for_calls),
            look_for_calls,
            think_open: profile.think_open_in_prompt,
            content: String::new(),
            thinking: String::new(),
            calls: Vec::new(),
            keys: HashMap::new(),
            started,
            first: None,
            usage: Usage::default(),
            stop: Stop::End,
            server_state: None,
            max_tokens: req.max_tokens,
            trust_stop,
        }
    }

    fn mark_first(&mut self) {
        if self.first.is_none() {
            self.first = Some(self.started.elapsed().as_secs_f64());
        }
    }

    pub(crate) fn text(&mut self, piece: &str) {
        if piece.is_empty() {
            return;
        }
        self.mark_first();
        self.content.push_str(piece);
        for d in self.filter.push(piece) {
            (self.on_delta)(d);
        }
    }

    pub(crate) fn thinking(&mut self, piece: &str) {
        if piece.is_empty() {
            return;
        }
        self.mark_first();
        self.thinking.push_str(piece);
        (self.on_delta)(Delta::Thinking(piece.to_string()));
    }

    /// The call a key points at, made when the key is new.
    fn call_at(&mut self, key: u64) -> &mut PartialCall {
        let at = match self.keys.get(&key) {
            Some(&at) => at,
            None => self.new_call(key),
        };
        &mut self.calls[at]
    }

    fn new_call(&mut self, key: u64) -> usize {
        self.calls.push(PartialCall::default());
        let at = self.calls.len() - 1;
        self.keys.insert(key, at);
        at
    }

    /// A tool call began (or more of its identity arrived). Some servers send the name in pieces, some repeat it
    /// whole in every chunk; both end up as the one name. A different id under a key already in use is a new call
    /// (a server that reuses one index for several calls), so two calls never run together into one.
    pub(crate) fn call_start(&mut self, key: u64, id: &str, name: &str) {
        self.mark_first();
        let at = match self.keys.get(&key) {
            Some(&at) if id.is_empty() || self.calls[at].id.is_empty() || self.calls[at].id == id => at,
            _ => self.new_call(key),
        };
        let call = &mut self.calls[at];
        if !id.is_empty() && call.id.is_empty() {
            call.id = id.to_string();
        }
        if !name.is_empty() && call.name != name {
            call.name.push_str(name);
        }
    }

    pub(crate) fn call_args(&mut self, key: u64, piece: &str) {
        self.mark_first();
        let call = self.call_at(key);
        call.args.push_str(piece);
        if let Some(d) = call.progress.update(&call.name, &call.args) {
            (self.on_delta)(d);
        }
    }

    /// The server sent a call's whole arguments at the end. They count only when the pieces didn't arrive, so the
    /// text the model streamed stays exactly as it was.
    pub(crate) fn call_args_done(&mut self, key: u64, whole: &str) {
        let call = self.call_at(key);
        if call.args.is_empty() {
            call.args = whole.to_string();
        }
    }

    /// A whole call at once, from a reply that wasn't streamed.
    pub(crate) fn call_whole(&mut self, key: u64, id: &str, name: &str, args: &str) {
        self.call_start(key, id, name);
        self.call_args_done(key, args);
    }

    pub(crate) fn finish(mut self, tools: &[ToolSpec]) -> Reply {
        for d in self.filter.finish() {
            (self.on_delta)(d);
        }
        let mut text = std::mem::take(&mut self.content);
        let mut thinking = std::mem::take(&mut self.thinking);
        if let Some((inline, rest)) = split_think(&text, self.think_open) {
            if !thinking.is_empty() && !inline.is_empty() {
                thinking.push('\n');
            }
            thinking.push_str(&inline);
            text = rest;
        }
        let mut calls: Vec<ToolCall> = std::mem::take(&mut self.calls)
            .into_iter()
            .filter(|c| !c.name.is_empty())
            .map(|c| ToolCall::from_raw(c.id, c.name, c.args))
            .collect();
        let mut calls_from_text = false;
        if calls.is_empty() && self.look_for_calls {
            let held = self.filter.held().to_string();
            if held.is_empty() {
                // A reply that is nothing but a call object has no marker for the filter to hold back at.
                if let Some((rest, found)) = extract_calls(&text, tools) {
                    text = rest;
                    calls = found;
                    calls_from_text = true;
                }
            } else if let Some(shown) = text.strip_suffix(held.as_str()) {
                // The filter held back everything from the first marker on; the text before it was shown already.
                let shown = shown.trim_end().to_string();
                match extract_calls(&held, tools) {
                    Some((rest, found)) => {
                        // What the model wrote around its calls was held back too: show it now.
                        if !rest.is_empty() {
                            (self.on_delta)(Delta::Text(rest.clone()));
                        }
                        text = match (shown.is_empty(), rest.is_empty()) {
                            (_, true) => shown,
                            (true, false) => rest,
                            (false, false) => format!("{shown}\n{rest}"),
                        };
                        calls = found;
                        calls_from_text = true;
                    }
                    // It looked like the start of a call but wasn't one: show what was held back.
                    None => (self.on_delta)(Delta::Text(held)),
                }
            } else {
                // The held text should always end the reply's text; if it somehow doesn't, show it rather than
                // lose it.
                (self.on_delta)(Delta::Text(held));
            }
        }
        let mut usage = self.usage;
        usage.total_s = self.started.elapsed().as_secs_f64();
        usage.first_token_s = self.first.unwrap_or(usage.total_s);
        // Some servers say a reply finished normally when it ran into the reply limit (Ollama's Responses API, for
        // one). A reply exactly as long as the limit was cut off, and the loop needs to know that.
        let at_limit = self
            .max_tokens
            .is_some_and(|m| m > 0 && usage.completion_tokens >= u64::from(m));
        let stop = if self.stop == Stop::End && at_limit && !self.trust_stop {
            Stop::Length
        } else if !calls.is_empty() && self.stop == Stop::End {
            Stop::ToolUse
        } else {
            self.stop
        };
        Reply {
            text,
            thinking,
            calls,
            usage,
            stop,
            calls_from_text,
            server_state: self.server_state,
        }
    }
}
