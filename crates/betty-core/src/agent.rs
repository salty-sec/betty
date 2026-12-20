//! The loop.
//!
//! A turn starts with the user's words. Betty sends the conversation to the model; if the reply calls tools, Betty
//! runs them (asking the approver first for any that change things), adds their results to the conversation and
//! sends it again. The turn ends when the model answers without calling a tool, when the person stops it, when a
//! model call fails, or when the turn has used its allowed number of model calls.
//!
//! Whatever way a turn ends, the conversation is left in a shape a model server will accept on the next turn: every
//! tool call has exactly one result.

use crate::{
    cancel::Cancel,
    event::{Discard, EndReason, Event, PROTOCOL_VERSION, Sink},
    hooks::{HookVerdict, Hooks, NoHooks},
    message::{Message, Origin, Part, ToolCall},
    model::{Delta, Model, ModelError, Request, Stop, ToolSpec},
    prompt::rough_tokens,
    session::SessionLog,
    tool::{Approver, Decision, DenyAll, Tool, ToolCtx, ToolOutput, clip_middle},
};
use std::{collections::HashSet, sync::Arc, time::Instant};

/// What a tool call that was stopped partway is answered with.
pub const NOT_RUN_CANCELLED: &str = "[stopped by the user before this ran]";
/// What a tool call that was running when the person stopped the turn is answered with.
const STOPPED_WHILE_RUNNING: &str = "[stopped by the user while this was running; it may have done part of its work]";

/// What the model is asked when the conversation is compacted. It goes at the end of the conversation the server has
/// already read, so the server reads only this request before writing the summary: compaction as a continuation,
/// not a fresh read of everything (a lesson from Nyquist and Shannon's proxy).
const COMPACT_REQUEST: &str = "The context is nearly full, so the conversation so far is about to be replaced by a \
summary that you write now. Write it as plain text and call no tools. Include: what the user asked for, in their own \
words where the wording matters; the decisions made and why; every file read, changed or created, and what changed; \
commands that mattered and what they showed, with exact error messages; what is finished; what is left; and the very \
next step. Leave out nothing needed to carry on, and nothing else.";

/// What the summary is introduced with when it replaces the conversation.
const SUMMARY_INTRO: &str = "This conversation continues from an earlier part that was replaced by a summary to make \
room. The summary:";

/// What an old tool result is cut down to when old output is trimmed.
const TRIMMED_NOTE: &str = "[older output trimmed to make room]";

/// The limits one agent works within.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Model calls in one turn before the loop stops and says so. A guard against a model that never finishes.
    pub max_steps: u32,
    /// The server's context window in tokens, when known. With it, every reply limit is sized to the room left.
    pub context_tokens: Option<u64>,
    /// The longest reply ever asked for. Servers pick their own limit otherwise (Strata picks 32,768), and a whole
    /// program written in one call can need more.
    pub max_reply: u32,
    /// The shortest reply limit asked for, even when the context is nearly full.
    pub min_reply: u32,
    /// Tokens kept free at the end of the context, because the prompt's size between calls is only an estimate.
    pub reply_margin: u32,
    /// Shorten old tool output, all in one sweep, once the prompt fills this share of the context (0.65 for 65%).
    /// None: never. Needs `context_tokens`.
    pub trim_at: Option<f64>,
    /// Old tool results longer than this many characters are cut down to it when output is trimmed.
    pub trim_keep: usize,
    /// Replace the conversation with a summary once the prompt fills this share of the context (0.8 for 80%).
    /// None: only when asked. Needs `context_tokens`.
    pub compact_at: Option<f64>,
    /// The most times hooks may send the model back to work in one turn.
    pub max_hook_continues: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_steps: 100,
            context_tokens: None,
            max_reply: 65_536,
            min_reply: 1_024,
            reply_margin: 512,
            trim_at: None,
            trim_keep: 1_500,
            compact_at: None,
            max_hook_continues: 3,
        }
    }
}

/// One agent: a model, its tools, and one conversation.
pub struct Agent {
    model: Arc<dyn Model>,
    tools: Vec<Arc<dyn Tool>>,
    specs: Vec<ToolSpec>,
    system: String,
    history: Vec<Message>,
    ctx: ToolCtx,
    approver: Arc<dyn Approver>,
    hooks: Arc<dyn Hooks>,
    sink: Arc<dyn Sink>,
    limits: Limits,
    log: Option<SessionLog>,
    session: String,
    turns: u32,
    announced: bool,
    /// The prompt size the server reported for the last request.
    last_prompt_tokens: u64,
    /// How long the conversation was when the last request went out; what was added since is estimated.
    sent_len: usize,
    /// The conversation changed in place (trimmed, compacted, cut back) since the server last counted it, so its
    /// size is estimated from scratch until the next call.
    recount: bool,
    /// For each of the person's requests in the conversation: where it is, and the turn it started.
    requests: Vec<(usize, u32)>,
    /// The turn in which compacting by itself last failed. It isn't tried again in that turn, so a model that can't
    /// write a summary doesn't cost an extra call on every step.
    compact_failed: Option<u32>,
}

/// What a rewind removed.
#[derive(Clone, Debug, PartialEq)]
pub struct Rewound {
    /// The request that was taken back, so a front end can offer it for editing.
    pub request: Vec<Part>,
    /// The turn that request started. Changes to files made from this turn on can be put back.
    pub turn: u32,
    /// How many messages were removed.
    pub messages_removed: usize,
}

impl Agent {
    /// An agent with no tools, a default working folder, and an approver that says no to every change until one is
    /// given. Use the builder methods to fill in the rest.
    pub fn new(model: Arc<dyn Model>, system: impl Into<String>) -> Self {
        Agent {
            model,
            tools: Vec::new(),
            specs: Vec::new(),
            system: system.into(),
            history: Vec::new(),
            ctx: ToolCtx::default(),
            approver: Arc::new(DenyAll("no one is here to approve changes".into())),
            hooks: Arc::new(NoHooks),
            sink: Arc::new(Discard),
            limits: Limits::default(),
            log: None,
            session: String::new(),
            turns: 0,
            announced: false,
            last_prompt_tokens: 0,
            sent_len: 0,
            recount: false,
            requests: Vec::new(),
            compact_failed: None,
        }
    }

    /// The tools the model can call. Their order is the order the model sees them in, and it stays the same for the
    /// whole session so the server's cached prefix keeps matching.
    pub fn with_tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        self.specs = tools.iter().map(|t| t.spec()).collect();
        self.tools = tools;
        self
    }

    pub fn with_ctx(mut self, ctx: ToolCtx) -> Self {
        self.ctx = ctx;
        self
    }

    pub fn with_approver(mut self, approver: Arc<dyn Approver>) -> Self {
        self.approver = approver;
        self
    }

    pub fn with_hooks(mut self, hooks: Arc<dyn Hooks>) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn with_sink(mut self, sink: Arc<dyn Sink>) -> Self {
        self.sink = sink;
        self
    }

    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Keep every message and model call in a session log. The log's id becomes the session's id.
    pub fn with_log(mut self, mut log: SessionLog) -> Self {
        log.header(&self.ctx.cwd, self.model.name());
        self.session = log.id.clone();
        self.log = Some(log);
        self
    }

    /// Name the session when there is no log to take the name from.
    pub fn with_session_id(mut self, id: impl Into<String>) -> Self {
        self.session = id.into();
        self
    }

    pub fn history(&self) -> &[Message] {
        &self.history
    }

    pub fn system(&self) -> &str {
        &self.system
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.specs.iter().map(|s| s.name.clone()).collect()
    }

    pub fn model_name(&self) -> &str {
        self.model.name()
    }

    /// Roughly how many tokens the model reads before anything is said: the system prompt and the tool
    /// descriptions. On local hardware this is the first wait of every session, so Betty reports it.
    pub fn opening_tokens(&self) -> usize {
        let specs: usize = self
            .specs
            .iter()
            .map(|s| rough_tokens(&s.name) + rough_tokens(&s.description) + rough_tokens(&s.parameters.to_string()))
            .sum();
        rough_tokens(&self.system) + specs
    }

    /// The sink events go to, so a front end can send its own events (a mode change, a question) the same way.
    pub fn sink(&self) -> Arc<dyn Sink> {
        self.sink.clone()
    }

    /// How many turns this agent has started, including turns of a restored conversation.
    pub fn turns(&self) -> u32 {
        self.turns
    }

    /// The working folder tools run in.
    pub fn cwd(&self) -> &std::path::Path {
        &self.ctx.cwd
    }

    /// Carry on an earlier conversation, for example one read back from a session log. The messages are not logged
    /// again. Each of the person's requests in it counts as one turn.
    pub fn restore(&mut self, messages: Vec<Message>) {
        self.history = messages;
        self.requests.clear();
        self.turns = 0;
        for (i, m) in self.history.iter().enumerate() {
            if m.is_request() {
                self.turns += 1;
                self.requests.push((i, self.turns));
            }
        }
        self.last_prompt_tokens = 0;
        self.sent_len = 0;
        self.recount = true;
    }

    /// The person's requests in the conversation, oldest first, as text (pictures counted, not shown). A rewind
    /// takes a number from this list, counting from 1.
    pub fn requests(&self) -> Vec<String> {
        self.requests
            .iter()
            .map(|(i, _)| {
                let m = &self.history[*i];
                let pictures = m.images().len();
                let text = m.user_text();
                match pictures {
                    0 => text,
                    1 => format!("{text} [1 picture]"),
                    n => format!("{text} [{n} pictures]"),
                }
            })
            .collect()
    }

    /// Cut the conversation back to just before request `n` (counting from 1, as in [`Agent::requests`]): that
    /// request and everything after it go. Returns what was removed, or why nothing was. Files the tools changed are
    /// not touched here: the turn in the answer tells the front end from which turn on to put them back.
    pub fn rewind(&mut self, n: usize) -> Result<Rewound, String> {
        if self.requests.is_empty() {
            return Err("there is no request to go back to".into());
        }
        let Some(&(index, turn)) = n.checked_sub(1).and_then(|i| self.requests.get(i)) else {
            return Err(format!(
                "there is no request {n}; the requests are numbered 1 to {}",
                self.requests.len()
            ));
        };
        let request = match &self.history[index] {
            Message::User { content, .. } => content.clone(),
            _ => Vec::new(),
        };
        let removed = self.history.len() - index;
        self.history.truncate(index);
        self.requests.truncate(n - 1);
        if let Some(log) = &mut self.log {
            log.rewind(index);
        }
        self.recount = true;
        self.sent_len = self.sent_len.min(index);
        self.sink.emit(Event::Rewound {
            request: n,
            messages_removed: removed,
        });
        Ok(Rewound {
            request,
            turn,
            messages_removed: removed,
        })
    }

    /// The effort levels the model offers, and the one in use.
    pub fn efforts(&self) -> (Vec<String>, Option<String>) {
        (self.model.efforts(), self.model.effort())
    }

    /// Change the effort level for the calls that follow.
    pub fn set_effort(&self, level: &str) -> Result<(), String> {
        self.model.set_effort(level)?;
        self.sink.emit(Event::EffortChanged {
            level: level.to_string(),
        });
        Ok(())
    }

    /// Send the `Ready` event, if it hasn't been sent. A turn sends it by itself; call this to send it sooner.
    pub fn announce(&mut self) {
        if self.announced {
            return;
        }
        self.announced = true;
        self.sink.emit(Event::Ready {
            protocol: PROTOCOL_VERSION,
            session: self.session.clone(),
            model: self.model.name().to_string(),
            cwd: self.ctx.cwd.display().to_string(),
            tools: self.tool_names(),
            opening_tokens: self.opening_tokens(),
        });
    }

    /// One turn: the user's words, then model calls and tool calls until the model answers without a tool.
    ///
    /// Returns how the turn ended. A failed model call is also reported as an `Error` event and returned as the
    /// error, so a caller can tell a broken server from a finished turn.
    pub async fn turn(&mut self, text: impl Into<String>, cancel: &Cancel) -> Result<EndReason, ModelError> {
        self.turn_with(vec![Part::text(text)], cancel).await
    }

    /// One turn from a request made of parts: text and pictures.
    pub async fn turn_with(&mut self, content: Vec<Part>, cancel: &Cancel) -> Result<EndReason, ModelError> {
        self.announce();
        self.turns += 1;
        let request = Message::user_parts(content);
        self.sink.emit(Event::TurnStart {
            turn: self.turns,
            text: request.user_text(),
        });
        self.requests.push((self.history.len(), self.turns));
        let mut turn_start = self.history.len();
        self.push(request);
        let mut hook_continues = 0;

        for step in 1..=self.limits.max_steps {
            if cancel.is_cancelled() {
                return Ok(self.end(step - 1, EndReason::Cancelled));
            }

            // Make room first if the conversation has grown past the limits: trim old output, then compact.
            match self.make_room(cancel).await {
                Ok(true) => turn_start = 0,
                Ok(false) => {}
                Err(_) if cancel.is_cancelled() => return Ok(self.end(step - 1, EndReason::Cancelled)),
                // A failed compaction is reported as an error event; the turn carries on and the model call that
                // follows says whether there is still room.
                Err(_) => {}
            }

            let max_tokens = self.reply_room();
            self.sent_len = self.history.len();
            let sink = self.sink.clone();
            let on_delta = move |d: Delta| match d {
                Delta::Text(delta) => sink.emit(Event::Text { delta }),
                Delta::Thinking(delta) => sink.emit(Event::Thinking { delta }),
                Delta::ToolProgress { name, chars, path } => sink.emit(Event::ToolProgress { name, chars, path }),
            };
            let req = Request {
                system: &self.system,
                messages: &self.history,
                tools: &self.specs,
                turn_start,
                max_tokens: Some(max_tokens),
            };
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                r = self.model.complete(req, &on_delta) => Some(r),
            };
            let mut reply = match result {
                None => return Ok(self.end(step, EndReason::Cancelled)),
                Some(Err(e)) => {
                    self.sink.emit(Event::Error { message: e.to_string() });
                    self.end(step, EndReason::Error);
                    return Err(e);
                }
                Some(Ok(reply)) => reply,
            };

            self.last_prompt_tokens = reply.usage.prompt_tokens;
            self.recount = reply.usage.prompt_tokens == 0;
            let event = Event::Step {
                n: step,
                usage: reply.usage.clone(),
                stop: reply.stop,
                calls_from_text: reply.calls_from_text,
                max_tokens: Some(max_tokens),
            };
            self.log_event(&event);
            self.sink.emit(event);

            // Some servers leave call ids empty or repeat them. Every call needs its own id, because its result is
            // matched to it.
            fix_call_ids(&mut reply.calls, self.turns, step);

            // A reply that ran into the reply limit partway through a tool call leaves that call's arguments
            // unfinished, and some servers still call it a tool call. The model is told it ran out of room, which
            // it can act on, rather than "invalid JSON", which sent it in circles (Nyquist run 1).
            let completion = reply.usage.completion_tokens;
            let cut_off = reply.stop == Stop::Length
                || (reply.calls.iter().any(ToolCall::args_broken) && completion * 100 >= u64::from(max_tokens) * 97);

            let calls = reply.calls.clone();
            let final_text = reply.text.clone();
            self.push(Message::Assistant {
                text: reply.text,
                thinking: reply.thinking,
                calls: reply.calls,
                server_state: reply.server_state,
            });
            if calls.is_empty() {
                if reply.stop == Stop::Length {
                    return Ok(self.end(step, EndReason::Length));
                }
                // A hook may send the model back to work (the tests haven't run since the last change, say).
                if hook_continues < self.limits.max_hook_continues {
                    let more = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => None,
                        m = self.hooks.on_finish(&final_text) => m,
                    };
                    if let Some(message) = more.filter(|m| !m.trim().is_empty()) {
                        hook_continues += 1;
                        self.sink.emit(Event::Notice {
                            message: format!("A hook sent the model back to work: {}", message.trim()),
                        });
                        self.push(Message::from_betty(Origin::Hook, message.trim()));
                        continue;
                    }
                }
                return Ok(self.end(step, EndReason::Done));
            }

            for (i, call) in calls.iter().enumerate() {
                match self.run_call(call, cut_off.then_some(max_tokens), cancel).await {
                    CallOutcome::Finished(out) => self.push_result(call, out),
                    CallOutcome::Stopped { started } => {
                        let note = if started {
                            STOPPED_WHILE_RUNNING
                        } else {
                            NOT_RUN_CANCELLED
                        };
                        // Every call gets its result, in the conversation and as an event, so an app can close
                        // every card it opened.
                        self.stopped_result(call, note, false);
                        for rest in &calls[i + 1..] {
                            self.stopped_result(rest, NOT_RUN_CANCELLED, true);
                        }
                        return Ok(self.end(step, EndReason::Cancelled));
                    }
                }
            }
        }
        Ok(self.end(self.limits.max_steps, EndReason::MaxSteps))
    }

    async fn run_call(&self, call: &ToolCall, cut_off: Option<u32>, cancel: &Cancel) -> CallOutcome {
        self.sink.emit(Event::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            args: call.args.clone(),
        });
        let t0 = Instant::now();
        let mut outcome = self.decide_and_run(call, cut_off, cancel).await;
        if let CallOutcome::Finished(out) = &mut outcome {
            let note = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                n = self.hooks.after_tool(call, out) => n,
            };
            if let Some(note) = note.filter(|n| !n.trim().is_empty()) {
                out.text = format!("{}\n\n[note from a hook] {}", out.text, note.trim());
            }
            self.sink.emit(Event::ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                ok: !out.is_error,
                output: out.text.clone(),
                ms: t0.elapsed().as_millis() as u64,
                images: out.images.len(),
            });
        }
        outcome
    }

    async fn decide_and_run(&self, call: &ToolCall, cut_off: Option<u32>, cancel: &Cancel) -> CallOutcome {
        if call.args_broken() {
            let text = match cut_off {
                Some(limit) => format!(
                    "Your reply reached the reply limit ({limit} tokens) before this {} call was finished, so it \
                     didn't run. Make the call again with less in it: for a big file, write the first part, then add \
                     the rest in further calls.",
                    call.name
                ),
                None => format!(
                    "The arguments for {} weren't valid JSON, so it didn't run. What arrived was: {}",
                    call.name,
                    clip_middle(&call.args_text(), 2_000)
                ),
            };
            return CallOutcome::Finished(ToolOutput::err(text));
        }
        if !call.args.is_object() {
            return CallOutcome::Finished(ToolOutput::err(format!(
                "The arguments for {} must be a JSON object, so it didn't run.",
                call.name
            )));
        }
        let Some(index) = self.specs.iter().position(|s| s.name == call.name) else {
            let known = if self.specs.is_empty() {
                "there are none".to_string()
            } else {
                self.tool_names().join(", ")
            };
            return CallOutcome::Finished(ToolOutput::err(format!(
                "There is no tool named {:?}. The tools are: {known}.",
                call.name
            )));
        };
        let tool = self.tools[index].clone();

        let verdict = tokio::select! {
            biased;
            _ = cancel.cancelled() => return CallOutcome::Stopped { started: false },
            v = self.hooks.before_tool(call) => v,
        };
        if let HookVerdict::Block(why) = verdict {
            let why = why.trim();
            let text = if why.is_empty() {
                "A hook blocked this call, so it didn't run.".to_string()
            } else {
                format!("A hook blocked this call, so it didn't run. The hook said: {why}")
            };
            return CallOutcome::Finished(ToolOutput::err(text));
        }

        // A refusal that holds whatever the call is (a deny rule) applies to the tools that only look, too.
        if let Some(why) = self.approver.refuses(call) {
            let why = why.trim();
            let text = if why.is_empty() {
                "It isn't allowed, so it didn't run.".to_string()
            } else {
                format!("It isn't allowed, so it didn't run. The reason given: {why}")
            };
            return CallOutcome::Finished(ToolOutput::err(text));
        }

        if tool.changes_things() {
            self.sink.emit(Event::ApprovalNeeded {
                id: call.id.clone(),
                name: call.name.clone(),
                args: call.args.clone(),
            });
            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => return CallOutcome::Stopped { started: false },
                d = self.approver.decide(call) => d,
            };
            let (allowed, reason) = match &decision {
                Decision::Allow => (true, String::new()),
                Decision::Deny(why) => (false, why.trim().to_string()),
            };
            self.sink.emit(Event::ApprovalGiven {
                id: call.id.clone(),
                allowed,
                reason: reason.clone(),
            });
            if !allowed {
                let why = if reason.is_empty() {
                    String::new()
                } else {
                    format!(" The reason given: {reason}")
                };
                return CallOutcome::Finished(ToolOutput::err(format!("It wasn't approved, so it didn't run.{why}")));
            }
        }

        let timeout = self.ctx.timeout;
        let ctx = ToolCtx {
            turn: self.turns,
            call_id: call.id.clone(),
            ..self.ctx.clone()
        };
        let out = tokio::select! {
            biased;
            _ = cancel.cancelled() => return CallOutcome::Stopped { started: true },
            r = tokio::time::timeout(timeout, tool.call(&call.args, &ctx)) => match r {
                Ok(out) => out,
                Err(_) => ToolOutput::err(format!(
                    "{} was still running after {} seconds, so the wait for it was given up.",
                    call.name,
                    timeout.as_secs()
                )),
            },
        };
        let text = clip_middle(&out.text, self.ctx.max_output);
        CallOutcome::Finished(ToolOutput { text, ..out })
    }

    /// The reply limit to ask for: up to `max_reply`, less when the context has less room left. The prompt's size is
    /// the server's own count from the last call plus an estimate (about four characters a token) for what has been
    /// added since; before the first call, it is estimated from the system prompt and tool descriptions.
    fn reply_room(&self) -> u32 {
        let Some(context) = self.limits.context_tokens else {
            return self.limits.max_reply;
        };
        let prompt = self.prompt_estimate();
        let room = context.saturating_sub(prompt + u64::from(self.limits.reply_margin));
        let floor = u64::from(self.limits.min_reply.min(self.limits.max_reply));
        room.clamp(floor, u64::from(self.limits.max_reply)) as u32
    }

    /// The prompt's size in tokens as the next request would send it: the server's own count from the last call
    /// plus an estimate (about four characters a token) for what has been added since. Before the first call, or
    /// after the conversation changed in place, it is estimated from scratch.
    pub fn prompt_estimate(&self) -> u64 {
        let fresh = self.last_prompt_tokens == 0 || self.recount;
        let start = if fresh {
            0
        } else {
            self.sent_len.min(self.history.len())
        };
        let added: usize = self.history[start..].iter().map(Message::approx_chars).sum();
        let base = if fresh {
            self.opening_tokens() as u64
        } else {
            self.last_prompt_tokens
        };
        base + (added as u64).div_ceil(4)
    }

    /// Trim old output and compact when the conversation has passed the limits. Returns whether it compacted.
    async fn make_room(&mut self, cancel: &Cancel) -> Result<bool, ModelError> {
        let Some(context) = self.limits.context_tokens.filter(|c| *c > 0) else {
            return Ok(false);
        };
        let share = |tokens: u64| tokens as f64 / context as f64;
        if let Some(at) = self.limits.trim_at
            && share(self.prompt_estimate()) >= at
        {
            self.trim_old_output();
        }
        if let Some(at) = self.limits.compact_at
            && share(self.prompt_estimate()) >= at
            && self.compact_failed != Some(self.turns)
        {
            let result = self.compact_inner(cancel, None, true).await;
            if !matches!(result, Ok(true)) {
                self.compact_failed = Some(self.turns);
            }
            return result;
        }
        Ok(false)
    }

    /// Cut every long tool result down to `trim_keep` characters, except the results of the latest reply. Done all
    /// at once, so the server's cached prefix is broken once rather than on every call. Returns how many results
    /// were cut.
    pub fn trim_old_output(&mut self) -> usize {
        let keep = self.limits.trim_keep.max(200);
        // The latest reply's results are what the model is working with right now; leave them whole.
        let last_reply = self
            .history
            .iter()
            .rposition(|m| matches!(m, Message::Assistant { .. }))
            .unwrap_or(0);
        let mut results = 0;
        let mut saved = 0;
        for m in &mut self.history[..last_reply] {
            if let Message::Tool { output, images, .. } = m
                && (output.chars().count() > keep + TRIMMED_NOTE.len() || !images.is_empty())
            {
                if output.chars().count() > keep + TRIMMED_NOTE.len() {
                    let before = output.len();
                    let short = clip_middle(output, keep);
                    *output = format!("{TRIMMED_NOTE}\n{short}");
                    saved += before.saturating_sub(output.len());
                }
                saved += images.len() * crate::message::IMAGE_CHARS;
                images.clear();
                results += 1;
            }
        }
        if results > 0 {
            self.recount = true;
            self.sink.emit(Event::Trimmed {
                results,
                chars_saved: saved,
            });
        }
        results
    }

    /// Replace the conversation with a summary the model writes of it. `focus` adds the person's own words on what
    /// the summary should keep. Returns whether the conversation was replaced; a failed model call is reported and
    /// returned, and the conversation is left as it was.
    pub async fn compact(&mut self, cancel: &Cancel, focus: Option<&str>) -> Result<bool, ModelError> {
        self.compact_inner(cancel, focus, false).await
    }

    async fn compact_inner(
        &mut self,
        cancel: &Cancel,
        focus: Option<&str>,
        mid_turn: bool,
    ) -> Result<bool, ModelError> {
        if self.history.is_empty() {
            return Ok(false);
        }
        let before = self.prompt_estimate();
        // The request being worked on, when the summary is made partway through a turn: the summary alone may not
        // carry its exact words.
        let open_request = if mid_turn {
            self.requests.last().map(|(i, _)| self.history[*i].user_text())
        } else {
            None
        };
        let mut ask = COMPACT_REQUEST.to_string();
        if let Some(focus) = focus.map(str::trim).filter(|f| !f.is_empty()) {
            ask.push_str(&format!(
                "\n\nThe user asked that the summary keep this in particular: {focus}"
            ));
        }
        let mut messages = self.history.clone();
        messages.push(Message::from_betty(Origin::Summary, ask));
        let room = self.limits.context_tokens.map_or(8_192, |c| {
            c.saturating_sub(before + 600 + u64::from(self.limits.reply_margin))
                .clamp(512, 8_192)
        }) as u32;
        let sink = self.sink.clone();
        let on_delta = move |d: Delta| {
            if let Delta::Thinking(delta) = d {
                sink.emit(Event::Thinking { delta });
            }
        };
        let req = Request {
            system: &self.system,
            messages: &messages,
            tools: &self.specs,
            turn_start: self.history.len(),
            max_tokens: Some(room),
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ModelError::Unreachable("stopped by the user".into())),
            r = self.model.complete(req, &on_delta) => r,
        };
        let reply = match result {
            Ok(r) => r,
            Err(e) => {
                self.sink.emit(Event::Error {
                    message: format!("Couldn't compact the conversation: {e}"),
                });
                return Err(e);
            }
        };
        let step = Event::Step {
            n: 0,
            usage: reply.usage.clone(),
            stop: reply.stop,
            calls_from_text: reply.calls_from_text,
            max_tokens: Some(room),
        };
        self.log_event(&step);
        self.sink.emit(step);
        let summary = reply.text.trim().to_string();
        if summary.is_empty() {
            self.sink.emit(Event::Error {
                message: "Couldn't compact the conversation: the model wrote no summary.".into(),
            });
            return Ok(false);
        }
        let mut text = format!("{SUMMARY_INTRO}\n\n{summary}");
        if let Some(request) = open_request {
            text.push_str(&format!(
                "\n\nThe request being worked on when the summary was made, in the user's words:\n\n{request}\n\n\
                 Carry on with it from where the summary leaves off."
            ));
        }
        if let Some(kept) = self.hooks.keep_through_compaction().await {
            text.push_str(&format!("\n\n{kept}"));
        }
        self.history = vec![Message::from_betty(Origin::Summary, text)];
        self.requests.clear();
        self.recount = true;
        self.sent_len = 0;
        if let Some(log) = &mut self.log {
            log.reset("compacted", &self.history);
        }
        let after = self.prompt_estimate();
        self.sink.emit(Event::Compacted {
            before_tokens: before,
            after_tokens: after,
            summary: summary.clone(),
        });
        self.hooks.on_compact(&summary).await;
        Ok(true)
    }

    /// Answer a call that the person's stop kept from finishing. `announce` sends its `tool_call` event first, for
    /// calls the loop never got to.
    fn stopped_result(&mut self, call: &ToolCall, note: &str, announce: bool) {
        if announce {
            self.sink.emit(Event::ToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                args: call.args.clone(),
            });
        }
        self.sink.emit(Event::ToolResult {
            id: call.id.clone(),
            name: call.name.clone(),
            ok: false,
            output: note.to_string(),
            ms: 0,
            images: 0,
        });
        self.push_result(call, ToolOutput::err(note));
    }

    fn push_result(&mut self, call: &ToolCall, out: ToolOutput) {
        self.push(Message::Tool {
            call_id: call.id.clone(),
            name: call.name.clone(),
            output: out.text,
            is_error: out.is_error,
            images: out.images,
        });
    }

    fn push(&mut self, message: Message) {
        if let Some(log) = &mut self.log {
            log.message(&message);
        }
        self.history.push(message);
    }

    fn log_event(&mut self, event: &Event) {
        if let Some(log) = &mut self.log {
            log.event(event);
        }
    }

    fn end(&mut self, steps: u32, reason: EndReason) -> EndReason {
        let event = Event::TurnEnd {
            turn: self.turns,
            steps,
            reason,
        };
        self.log_event(&event);
        self.sink.emit(event);
        reason
    }
}

enum CallOutcome {
    Finished(ToolOutput),
    /// The person stopped the turn: before the tool started, or while it ran.
    Stopped {
        started: bool,
    },
}

/// Give every call in a reply its own, non-empty id. Ids the server gave are kept as they are, so what goes back to
/// the server matches what it sent.
fn fix_call_ids(calls: &mut [ToolCall], turn: u32, step: u32) {
    let mut seen = HashSet::new();
    for (i, call) in calls.iter_mut().enumerate() {
        if call.id.is_empty() || !seen.insert(call.id.clone()) {
            call.id = format!("call_{turn}_{step}_{i}");
            seen.insert(call.id.clone());
        }
    }
}
