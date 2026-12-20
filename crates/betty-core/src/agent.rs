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
    message::{Message, ToolCall},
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
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_steps: 100,
            context_tokens: None,
            max_reply: 65_536,
            min_reply: 1_024,
            reply_margin: 512,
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
            sink: Arc::new(Discard),
            limits: Limits::default(),
            log: None,
            session: String::new(),
            turns: 0,
            announced: false,
            last_prompt_tokens: 0,
            sent_len: 0,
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

    /// Carry on an earlier conversation, for example one read back from a session log. The messages are not logged
    /// again.
    pub fn restore(&mut self, messages: Vec<Message>) {
        self.history = messages;
        self.last_prompt_tokens = 0;
        self.sent_len = 0;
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
        self.announce();
        self.turns += 1;
        let text = text.into();
        let turn_start = self.history.len();
        self.sink.emit(Event::TurnStart {
            turn: self.turns,
            text: text.clone(),
        });
        self.push(Message::user(text));

        for step in 1..=self.limits.max_steps {
            if cancel.is_cancelled() {
                return Ok(self.end(step - 1, EndReason::Cancelled));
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
            self.push(Message::Assistant {
                text: reply.text,
                thinking: reply.thinking,
                calls: reply.calls,
                server_state: reply.server_state,
            });
            if calls.is_empty() {
                let reason = if reply.stop == Stop::Length {
                    EndReason::Length
                } else {
                    EndReason::Done
                };
                return Ok(self.end(step, reason));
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
        let outcome = self.decide_and_run(call, cut_off, cancel).await;
        if let CallOutcome::Finished(out) = &outcome {
            self.sink.emit(Event::ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                ok: !out.is_error,
                output: out.text.clone(),
                ms: t0.elapsed().as_millis() as u64,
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
        let out = tokio::select! {
            biased;
            _ = cancel.cancelled() => return CallOutcome::Stopped { started: true },
            r = tokio::time::timeout(timeout, tool.call(&call.args, &self.ctx)) => match r {
                Ok(out) => out,
                Err(_) => ToolOutput::err(format!(
                    "{} was still running after {} seconds, so Betty stopped waiting for it.",
                    call.name,
                    timeout.as_secs()
                )),
            },
        };
        let text = clip_middle(&out.text, self.ctx.max_output);
        CallOutcome::Finished(ToolOutput {
            text,
            is_error: out.is_error,
        })
    }

    /// The reply limit to ask for: up to `max_reply`, less when the context has less room left. The prompt's size is
    /// the server's own count from the last call plus an estimate (about four characters a token) for what has been
    /// added since; before the first call, it is estimated from the system prompt and tool descriptions.
    fn reply_room(&self) -> u32 {
        let Some(context) = self.limits.context_tokens else {
            return self.limits.max_reply;
        };
        let start = if self.last_prompt_tokens == 0 {
            0
        } else {
            self.sent_len.min(self.history.len())
        };
        let added: usize = self.history[start..].iter().map(Message::approx_chars).sum();
        let base = if self.last_prompt_tokens == 0 {
            self.opening_tokens() as u64
        } else {
            self.last_prompt_tokens
        };
        let prompt = base + (added as u64).div_ceil(4);
        let room = context.saturating_sub(prompt + u64::from(self.limits.reply_margin));
        let floor = u64::from(self.limits.min_reply.min(self.limits.max_reply));
        room.clamp(floor, u64::from(self.limits.max_reply)) as u32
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
        });
        self.push_result(call, ToolOutput::err(note));
    }

    fn push_result(&mut self, call: &ToolCall, out: ToolOutput) {
        self.push(Message::Tool {
            call_id: call.id.clone(),
            name: call.name.clone(),
            output: out.text,
            is_error: out.is_error,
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
