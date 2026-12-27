//! The loop.
//!
//! A turn starts with the user's words. Betty sends the conversation to the model; if the reply calls tools, Betty
//! runs them (asking the approver first for any that change things), adds their results to the conversation and
//! sends it again. The turn ends when the model answers without calling a tool, when the person stops it, when a
//! model call fails, or when the turn has used its allowed number of model calls.
//!
//! Whatever way a turn ends, the conversation is left in a shape a model server will accept on the next turn: every
//! tool call has exactly one result. That holds for a turn stopped through its [`Cancel`] switch; a turn whose future
//! is simply dropped stops wherever it was, and can leave a call without its result.

use crate::{
    cancel::Cancel,
    event::{Discard, EndReason, Event, PROTOCOL_VERSION, Sink, Worktree},
    hooks::{HookVerdict, Hooks, NoHooks},
    mail::{Mail, Told},
    message::{IMAGE_CHARS, Message, Origin, Part, ToolCall, close_open_calls},
    model::{Delta, Model, ModelError, Request, Stop, ToolSpec},
    prompt::rough_tokens,
    session::SessionLog,
    tool::{Approver, Decision, DenyAll, Tool, ToolCtx, ToolKind, ToolOutput, clip_middle},
};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant},
};

/// What a tool call that was stopped partway is answered with.
pub const NOT_RUN_CANCELLED: &str = "[stopped by the user before this ran]";
/// What a tool call that was running when the person stopped the turn is answered with.
const STOPPED_WHILE_RUNNING: &str = "[stopped by the user while this was running; it may have done part of its work]";

/// What the model is asked when the conversation is compacted. It goes at the end of the conversation the server has
/// already read, so the server reads only this request before writing the summary: compaction as a continuation,
/// not a fresh read of everything (a lesson from earlier harnesses on local servers).
const COMPACT_REQUEST: &str = "The context is nearly full, so the conversation so far is about to be replaced by a \
summary that you write now. Write it as plain text and call no tools. Include: what the user asked for, in their own \
words where the wording matters; the decisions made and why; every file read, changed or created, and what changed; \
commands that mattered and what they showed, with exact error messages; what is finished; what is left; and the very \
next step. Leave out nothing needed to carry on, and nothing else.";

/// Added to the compaction request when the conversation had to be shortened to leave room for the summary.
const COMPACT_SHORTENED: &str = "Some of the conversation above was shortened, or its earliest part left out, so \
that there is room for the summary; summarise what is there.";

/// Roughly how many tokens the compaction request and the summary's introduction take.
const COMPACT_ASK_TOKENS: u64 = 600;

/// The least and the most room, in tokens, that compaction sets aside for the summary before it shortens the
/// conversation it sends: a quarter of the context, between these. A model that thinks spends its thinking from the
/// same room, and one given 1,571 tokens spent them all on thinking and wrote no summary (2026-12-21).
const SUMMARY_FLOOR: u64 = 1_024;
const SUMMARY_CEILING: u64 = 6_144;

/// The longest reply asked for when compacting, thinking included.
const SUMMARY_REPLY_MAX: u64 = 16_384;

/// Added to the compaction request when the first try brought no summary.
const COMPACT_AGAIN: &str = "The last try at this ran out of room before any of the summary was written. Think only \
briefly, then write the summary.";

/// What the conversation continues from when its older part was left out without a summary.
const LEFT_OUT_INTRO: &str = "The earlier part of this conversation was left out to make room, and there is no \
summary of it. Check the files and the state of the work before relying on memory.";

/// The most a summary carries, in characters, of what was said to the model while it worked, and of one message. The
/// newest are kept: a long turn in a team can bring a great many.
const TOLD_MAX: usize = 12_000;
const TOLD_ONE_MAX: usize = 6_000;

/// What the summary is introduced with when it replaces the conversation.
const SUMMARY_INTRO: &str = "This conversation continues from an earlier part that was replaced by a summary to make \
room. The summary:";

/// Added after a summary that ran into the reply limit.
const SUMMARY_CUT_SHORT: &str = "[This summary reached the length limit and was cut short, so its end may be \
missing. Check the files and the state of the work before relying on what it says is left to do.]";

/// What an old tool result is cut down to when old output is trimmed.
const TRIMMED_NOTE: &str = "[older output trimmed to make room]";

/// The shortest a tool's output is clipped to when the context is nearly full, in characters.
const OUTPUT_FLOOR: usize = 2_000;

/// The longest note a hook may add to a tool's result, in characters.
const HOOK_NOTE_MAX: usize = 2_000;

/// How many times in a row the conversation may be compacted by itself with little done in between. A long turn on a
/// small context can need many compactions; several close together mean each summary is about as big as what it
/// replaced.
const MAX_AUTO_COMPACTIONS: u32 = 2;

/// How many model calls after a compaction the next one no longer counts as "in a row".
const COMPACTION_SPACING: u32 = 5;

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
    /// A sweep shortens results, oldest first, until the prompt is 15 points under this share (but no lower than
    /// 30%), so the next sweep, and the cache break it costs, waits until the conversation has grown again.
    /// None: never, unless the prompt no longer fits at all and compaction is on. Needs `context_tokens`.
    pub trim_at: Option<f64>,
    /// Old tool results longer than this many characters are cut down to it when output is trimmed.
    pub trim_keep: usize,
    /// Replace the conversation with a summary once the prompt fills this share of the context (0.8 for 80%).
    /// None: only when asked. Needs `context_tokens`.
    pub compact_at: Option<f64>,
    /// The most times hooks may send the model back to work in one turn.
    pub max_hook_continues: u32,
    /// When the model makes the same tool call (same tool, same arguments, word for word) this many times in one
    /// request, with no change to a file in between, the call still runs but its result says so, suggesting another
    /// approach. 0: never.
    pub repeat_note: u32,
    /// When the model makes the same tool call this many times in one request, it isn't run again; its result says
    /// why. Only a call that could show nothing new is held back: no file was changed and nothing else that changes
    /// things ran since it was last made, and it said the same the last two times. 0: never.
    pub repeat_skip: u32,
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
            repeat_note: 3,
            repeat_skip: 5,
        }
    }
}

/// How often one call has been made in the current request, and what happened around it.
#[derive(Clone, Debug, Default)]
struct Repeat {
    times: u32,
    /// `files_changed` and `others_ran` as they stood when the call last finished.
    files_changed: u64,
    others_ran: u64,
    /// A hash of what the call said last, and whether that was what it had said the time before.
    said: Option<u64>,
    same_again: bool,
}

/// What the loop does about a call the model has made before.
#[derive(Clone, Copy, Debug, Default)]
struct Repeated {
    times: u32,
    /// Running it again could show nothing new.
    pointless: bool,
}

/// One agent: a model, its tools, and one conversation.
pub struct Agent {
    model: Arc<dyn Model>,
    tools: Vec<Arc<dyn Tool>>,
    specs: Vec<ToolSpec>,
    /// Names given to more than one tool. Only the first tool of each name is kept; the `ready` event is followed
    /// by a notice naming these.
    duplicate_tools: Vec<String>,
    system: String,
    history: Vec<Message>,
    ctx: ToolCtx,
    approver: Arc<dyn Approver>,
    hooks: Arc<dyn Hooks>,
    sink: Arc<dyn Sink>,
    limits: Limits,
    log: Option<SessionLog>,
    session: String,
    worktree: Option<Worktree>,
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
    /// Where the current turn (or, between turns, the last one) began in the conversation. Every request of the turn
    /// sends it, and so does a compaction or a question to the side, so the server sees the same thinking and
    /// server state as on the last call and its cached prefix still matches.
    turn_start: usize,
    /// From where on thinking is still sent to a model that keeps it ([`Model::keeps_thinking`]): it goes when the
    /// conversation is shortened, which breaks the server's cached prefix anyway.
    kept_from: usize,
    /// The person's request for the current turn, exactly as it came (text and pictures), so a summary made partway
    /// through the turn carries it word for word however many times the conversation is compacted.
    open_request: Vec<Part>,
    /// What was said to the model since then, while it worked on that request. A summary carries it the same way.
    told: Vec<Vec<Part>>,
    /// Where messages for the model come from while it works.
    mail: Option<Arc<dyn Mail>>,
    /// The turn in which compacting by itself last failed. It isn't tried again in that turn, so a model that can't
    /// write a summary doesn't cost an extra call on every step.
    compact_failed: Option<u32>,
    /// Automatic compactions in the current turn, counted afresh once [`COMPACTION_SPACING`] model calls have passed
    /// since the last one.
    compactions: u32,
    /// Model calls in the current turn since the last automatic compaction.
    since_compaction: u32,
    /// How many tokens this server counts for what Betty estimates as one, raised when a prompt that was estimated to
    /// fit turned out not to. Dense text (hashes, process lists, minified code) runs well under four characters a
    /// token.
    density: f64,
    /// Whether the notice that compaction won't be tried again this turn has been sent.
    compact_skip_noticed: bool,
    /// The last compaction left the prompt still past `compact_at` (the system prompt, the tools and the summary
    /// alone fill that much), so compacting by itself again would only cost a model call each step. Cleared when
    /// the conversation is cut back, carried on from elsewhere, or compacted on request.
    compact_futile: bool,
    /// The prompt's estimated size after the last trimming sweep. The next sweep waits until the prompt has grown
    /// well past it, so a conversation that trimming can't bring under `trim_at` isn't trimmed again on every step.
    trimmed_to: Option<u64>,
    /// How many times each tool call (by tool and arguments, word for word) has been made in the current turn.
    repeats: HashMap<(String, String), Repeat>,
    /// How many calls have changed a file so far, and how many of any other kind that may change things have run.
    files_changed: u64,
    others_ran: u64,
    /// A carried-on conversation was repaired before a log was attached; the log is told when it is.
    repaired_unlogged: bool,
    /// Notices raised before the `ready` event, sent straight after it, so an app always hears `ready` first.
    early_notices: Vec<String>,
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
    /// What was removed, for [`Agent::redo`].
    removed: Vec<Message>,
    requests: Vec<(usize, u32)>,
    /// Where it was cut.
    at: usize,
}

impl Agent {
    /// An agent with no tools, a default working folder, and an approver that says no to every change until one is
    /// given. Use the builder methods to fill in the rest.
    pub fn new(model: Arc<dyn Model>, system: impl Into<String>) -> Self {
        Agent {
            model,
            tools: Vec::new(),
            specs: Vec::new(),
            duplicate_tools: Vec::new(),
            system: system.into(),
            history: Vec::new(),
            ctx: ToolCtx::default(),
            approver: Arc::new(DenyAll("no one is here to approve changes".into())),
            hooks: Arc::new(NoHooks),
            sink: Arc::new(Discard),
            limits: Limits::default(),
            log: None,
            session: String::new(),
            worktree: None,
            turns: 0,
            announced: false,
            last_prompt_tokens: 0,
            sent_len: 0,
            recount: false,
            requests: Vec::new(),
            turn_start: 0,
            kept_from: 0,
            open_request: Vec::new(),
            told: Vec::new(),
            mail: None,
            compact_failed: None,
            compactions: 0,
            since_compaction: 0,
            density: 1.0,
            compact_skip_noticed: false,
            compact_futile: false,
            trimmed_to: None,
            repeats: HashMap::new(),
            files_changed: 0,
            others_ran: 0,
            repaired_unlogged: false,
            early_notices: Vec::new(),
        }
    }

    /// The tools the model can call. Their order is the order the model sees them in, and it stays the same for the
    /// whole session so the server's cached prefix keeps matching.
    ///
    /// Two tools with the same name would leave the model unable to choose between them, and the loop and the
    /// permission rules could each pick a different one, so only the first tool of each name is kept. The names
    /// left out are reported in a notice after the `ready` event.
    pub fn with_tools(mut self, tools: Vec<Arc<dyn Tool>>) -> Self {
        let mut names = HashSet::new();
        self.tools.clear();
        self.specs.clear();
        self.duplicate_tools.clear();
        for tool in tools {
            let spec = tool.spec();
            if names.insert(spec.name.clone()) {
                self.specs.push(spec);
                self.tools.push(tool);
            } else if !self.duplicate_tools.contains(&spec.name) {
                self.duplicate_tools.push(spec.name);
            }
        }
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

    /// Where to look, between steps, for messages that came while the model worked.
    pub fn with_mail(mut self, mail: Arc<dyn Mail>) -> Self {
        self.mail = Some(mail);
        self
    }

    /// The session works in a worktree of its own. Said in the `ready` event and in the log; give it before the log.
    pub fn with_worktree(mut self, worktree: Option<Worktree>) -> Self {
        self.worktree = worktree;
        self
    }

    /// Keep every message and model call in a session log. The log's id becomes the session's id.
    pub fn with_log(mut self, mut log: SessionLog) -> Self {
        log.header(&self.ctx.cwd, self.model.name(), self.worktree.as_ref());
        if self.repaired_unlogged {
            // The conversation was carried on from this log and repaired; the log has to say so, or its message
            // count and the conversation's would differ and a later rewind would cut in the wrong place.
            log.reset("repaired", &self.history);
            self.repaired_unlogged = false;
        }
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
    ///
    /// A conversation that stopped while a tool call ran (Betty closed or killed partway through a turn) has a call
    /// with no result, which every model server refuses. Each such call is given a result saying the session ended
    /// before it finished, and a notice says how many. The repair is written to the session log as a `reset`
    /// record, now if the agent has a log, or when it is given one.
    pub fn restore(&mut self, mut messages: Vec<Message>) {
        let repaired = close_open_calls(&mut messages);
        self.history = messages;
        self.requests.clear();
        self.turns = 0;
        for (i, m) in self.history.iter().enumerate() {
            if m.is_request() {
                self.turns += 1;
                self.requests.push((i, self.turns));
            }
        }
        self.turn_start = self.requests.last().map_or(self.history.len(), |(i, _)| *i);
        self.kept_from = 0;
        self.last_prompt_tokens = 0;
        self.sent_len = 0;
        self.recount = true;
        self.trimmed_to = None;
        self.compact_futile = false;
        if repaired.changed() {
            if repaired.added > 0 {
                let calls = if repaired.added == 1 {
                    "1 tool call".to_string()
                } else {
                    format!("{} tool calls", repaired.added)
                };
                self.notice(format!(
                    "The saved session stopped before {calls} finished; the conversation now says so, so it can \
                     carry on."
                ));
            }
            match &mut self.log {
                Some(log) => log.reset("repaired", &self.history),
                None => self.repaired_unlogged = true,
            }
        }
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
        let gone = self.history.split_off(index);
        let removed = gone.len();
        let requests = self.requests.split_off(n - 1);
        if let Some(log) = &mut self.log {
            log.rewind(index);
        }
        self.recount = true;
        self.sent_len = self.sent_len.min(index);
        self.turn_start = self.turn_start.min(index);
        self.kept_from = self.kept_from.min(index);
        self.trimmed_to = None;
        self.compact_futile = false;
        self.sink.emit(Event::Rewound {
            request: n,
            messages_removed: removed,
            requests_removed: requests.len(),
        });
        Ok(Rewound {
            request,
            turn,
            messages_removed: removed,
            removed: gone,
            requests,
            at: index,
        })
    }

    /// Take a rewind back: what it removed is in the conversation again. Only right after it, before anything else
    /// was said; otherwise nothing happens and the answer is false.
    pub fn redo(&mut self, back: Rewound) -> bool {
        if self.history.len() != back.at || back.removed.is_empty() {
            return false;
        }
        self.history.extend(back.removed);
        self.requests.extend(back.requests);
        self.turn_start = self.requests.last().map_or(self.history.len(), |(i, _)| *i);
        self.recount = true;
        self.trimmed_to = None;
        if let Some(log) = &mut self.log {
            log.reset("redone", &self.history);
        }
        true
    }

    /// The person's requests in the conversation, oldest first: the turn each started, and its text.
    pub fn request_turns(&self) -> Vec<(u32, String)> {
        self.requests
            .iter()
            .map(|(i, turn)| (*turn, self.history[*i].user_text()))
            .collect()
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

    /// Send the `Ready` event, if it hasn't been sent. A turn sends it by itself; call this to send it sooner. When
    /// tools were left out because another tool had the same name, a notice follows naming them.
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
            context: self.limits.context_tokens.filter(|c| *c > 0),
            efforts: self.model.efforts(),
            effort: self.model.effort().filter(|e| !e.is_empty()),
            worktree: self.worktree.clone(),
            takes_messages: self.mail.is_some(),
        });
        if !self.duplicate_tools.is_empty() {
            self.sink.emit(Event::Notice {
                message: format!(
                    "More than one tool is named {}; only the first of each name is offered.",
                    self.duplicate_tools.join(", ")
                ),
            });
        }
        for message in std::mem::take(&mut self.early_notices) {
            self.sink.emit(Event::Notice { message });
        }
    }

    /// Send a notice, or keep it until the `ready` event has gone out.
    fn notice(&mut self, message: String) {
        if self.announced {
            self.sink.emit(Event::Notice { message });
        } else {
            self.early_notices.push(message);
        }
    }

    /// One turn: the user's words, then model calls and tool calls until the model answers without a tool.
    ///
    /// Returns how the turn ended. A failed model call is also reported as an `Error` event and returned as the
    /// error, so a caller can tell a broken server from a finished turn.
    ///
    /// Stop a turn by throwing its [`Cancel`] switch and letting the future finish, never by dropping the future:
    /// only a turn that runs to its end gives every tool call a result and writes its `turn_end`.
    pub async fn turn(&mut self, text: impl Into<String>, cancel: &Cancel) -> Result<EndReason, ModelError> {
        self.turn_with(vec![Part::text(text)], cancel).await
    }

    /// One turn from a request made of parts: text and pictures.
    ///
    /// As with [`Agent::turn`], stop it through `cancel`, not by dropping the future, or the conversation can be
    /// left with a tool call that has no result.
    pub async fn turn_with(&mut self, content: Vec<Part>, cancel: &Cancel) -> Result<EndReason, ModelError> {
        self.announce();
        self.turns += 1;
        self.open_request = content.clone();
        self.told.clear();
        let request = Message::user_parts(content);
        self.sink.emit(Event::TurnStart {
            turn: self.turns,
            text: request.user_text(),
        });
        self.requests.push((self.history.len(), self.turns));
        self.turn_start = self.history.len();
        self.compactions = 0;
        self.since_compaction = 0;
        self.compact_skip_noticed = false;
        self.repeats.clear();
        self.push(request);
        let mut hook_continues = 0;
        let mut last_step = self.limits.max_steps;
        let mut step = 0;

        while step < last_step {
            step += 1;
            if cancel.is_cancelled() {
                return Ok(self.end(step - 1, EndReason::Cancelled));
            }

            // What was said to the model during the last step. Whoever said it is watching, so the turn gets its
            // full number of steps again: "hand it over now" is no use to a model with one step left.
            if self.read_mail() {
                last_step = (step - 1).saturating_add(self.limits.max_steps);
            }

            // Make room first if the conversation has grown past the limits: trim old output, then compact. A
            // failed compaction is reported as an error event; the turn carries on and the model call that follows
            // says whether there is still room.
            let _ = self.make_room(cancel).await;
            if cancel.is_cancelled() {
                return Ok(self.end(step - 1, EndReason::Cancelled));
            }

            let mut refused = 0;
            let (mut reply, max_tokens) = loop {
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
                    thinking_from: self.thinking_from(),
                    max_tokens: Some(max_tokens),
                };
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    r = self.model.complete(req, &on_delta) => Some(r),
                };
                match result {
                    None => return Ok(self.end(step, EndReason::Cancelled)),
                    // The prompt was bigger than estimated and the server wouldn't take it. Ending the turn would
                    // leave the work undone, and the next turn would open on the same full context.
                    Some(Err(e)) if e.context_full() && refused < 2 && self.may_make_room() => {
                        refused += 1;
                        if !self.make_room_after_refusal(refused, cancel).await {
                            if cancel.is_cancelled() {
                                return Ok(self.end(step, EndReason::Cancelled));
                            }
                            self.sink.emit(failed(&e, e.to_string()));
                            self.end(step, EndReason::Error);
                            return Err(e);
                        }
                    }
                    Some(Err(e)) => {
                        self.sink.emit(failed(&e, e.to_string()));
                        self.end(step, EndReason::Error);
                        return Err(e);
                    }
                    Some(Ok(reply)) => break (reply, max_tokens),
                }
            };
            self.since_compaction += 1;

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

            // Some servers leave call ids empty or repeat them, within a reply or across the conversation. Every
            // call needs its own id, because its result is matched to it.
            fix_call_ids(&mut reply.calls, &self.history, self.turns, step);

            // A reply that ran into the reply limit partway through a tool call leaves that call's arguments
            // unfinished, and some servers still call it a tool call. The model is told it ran out of room, which
            // it can act on, rather than "invalid JSON", which sent an earlier prototype's model in circles.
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
                    if cancel.is_cancelled() {
                        return Ok(self.end(step, EndReason::Cancelled));
                    }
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
                let repeat = self.count_repeat(call);
                match self.run_call(call, cut_off.then_some(max_tokens), repeat, cancel).await {
                    CallOutcome::Finished { out, ran, said, .. } => {
                        if ran {
                            self.note_result(call, !out.is_error, said);
                        }
                        self.push_result(call, out);
                    }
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
        Ok(self.end(step, EndReason::MaxSteps))
    }

    /// Give the model what was said to it while it worked. Whether there was anything.
    ///
    /// It joins the conversation before the next request is made, so it is after everything the server has read.
    fn read_mail(&mut self) -> bool {
        let came = self.mail.as_ref().map(|m| m.take()).unwrap_or_default();
        let any = !came.is_empty();
        for Told { id, content } in came {
            let message = Message::User {
                content: content.clone(),
                origin: Some(Origin::WhileWorking),
            };
            self.sink.emit(Event::MessageRead {
                id,
                text: message.user_text(),
                while_working: true,
            });
            self.told.push(content);
            self.push(message);
        }
        if any {
            // It may ask for something to be run again, which is then no repetition.
            self.repeats.clear();
        }
        any
    }

    /// Ask the model one question to the side of the conversation, and return its answer's text.
    ///
    /// The model is sent the system prompt, the conversation as it stands and `question` as a last message marked
    /// as Betty's own ([`Origin::Aside`]), with the same tool list as every other call so the server's cached prefix
    /// still matches; any tool call in the reply is ignored. The answer is held to `max_tokens`, or to the room left
    /// in the context when that is less. Nothing is added to the conversation or the session log, except a `step`
    /// event (with `n` 0) recording what the call cost. Front ends use it to ask, say, whether a goal has been met.
    ///
    /// A failed call returns the model's error and sends no event. When `cancel` is thrown the call is abandoned
    /// and an error is returned too; check `cancel.is_cancelled()` to tell a stop from a failure.
    pub async fn ask_aside(&mut self, question: &str, max_tokens: u32, cancel: &Cancel) -> Result<String, ModelError> {
        let limit = match self.limits.context_tokens.filter(|c| *c > 0) {
            Some(context) => {
                let used = self.prompt_estimate() + rough_tokens(question) as u64 + u64::from(self.limits.reply_margin);
                let room = context.saturating_sub(used);
                let floor = u64::from(self.limits.min_reply.min(max_tokens));
                room.max(floor).min(u64::from(max_tokens)) as u32
            }
            None => max_tokens,
        };
        let mut messages = self.history.clone();
        messages.push(Message::from_betty(Origin::Aside, question));
        let req = Request {
            system: &self.system,
            messages: &messages,
            tools: &self.specs,
            thinking_from: self.thinking_from().min(self.history.len()),
            max_tokens: Some(limit),
        };
        let quiet = |_: Delta| {};
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = self.model.complete(req, &quiet) => Some(r),
        };
        let reply = match result {
            None => {
                return Err(ModelError::Unreachable(
                    "stopped by the user before the answer came".into(),
                ));
            }
            Some(r) => r?,
        };
        let step = Event::Step {
            n: 0,
            usage: reply.usage.clone(),
            stop: reply.stop,
            calls_from_text: reply.calls_from_text,
            max_tokens: Some(limit),
        };
        self.log_event(&step);
        self.sink.emit(step);
        Ok(reply.text.trim().to_string())
    }

    fn tool(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        let index = self.specs.iter().position(|s| s.name == name)?;
        self.tools.get(index)
    }

    /// Count one more making of this call in the current turn. A change to a file starts the count again: running
    /// the tests after each fix is the same call every time, and is how the work is done.
    fn count_repeat(&mut self, call: &ToolCall) -> Repeated {
        if self.tool(&call.name).is_some_and(|t| t.may_repeat()) {
            return Repeated::default();
        }
        let entry = self.repeats.entry((call.name.clone(), call.args_text())).or_default();
        if entry.files_changed != self.files_changed {
            *entry = Repeat {
                files_changed: self.files_changed,
                ..Repeat::default()
            };
        }
        entry.times += 1;
        Repeated {
            times: entry.times,
            pointless: entry.same_again && entry.others_ran == self.others_ran,
        }
    }

    /// Note that a call ran, for telling whether making it again could show anything new. `said` is a hash of its
    /// result as the tool gave it.
    fn note_result(&mut self, call: &ToolCall, worked: bool, said: u64) {
        if let Some(tool) = self.tool(&call.name).filter(|t| t.changes_things()) {
            if tool.kind() == ToolKind::Edit {
                self.files_changed += u64::from(worked);
            } else {
                self.others_ran += 1;
            }
        }
        if let Some(entry) = self.repeats.get_mut(&(call.name.clone(), call.args_text())) {
            entry.files_changed = self.files_changed;
            entry.others_ran = self.others_ran;
            entry.same_again = entry.said == Some(said);
            entry.said = Some(said);
        }
    }

    /// The call with its arguments under the names the tool gives them ([`Tool::other_names`]), for a model that
    /// calls them something else. The conversation keeps the call as the model wrote it.
    fn with_right_names(&self, call: &ToolCall) -> ToolCall {
        let mut call = call.clone();
        let names = self.tool(&call.name).map_or(&[][..], |t| t.other_names());
        if let Some(args) = call.args.as_object_mut() {
            for (other, right) in names {
                if !args.contains_key(*right)
                    && let Some(v) = args.remove(*other)
                {
                    args.insert((*right).to_string(), v);
                }
            }
        }
        call
    }

    async fn run_call(&self, call: &ToolCall, cut_off: Option<u32>, repeat: Repeated, cancel: &Cancel) -> CallOutcome {
        let call = &self.with_right_names(call);
        self.sink.emit(Event::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            args: call.args.clone(),
        });
        let t0 = Instant::now();
        let skip = self.limits.repeat_skip > 0 && repeat.times >= self.limits.repeat_skip && repeat.pointless;
        let mut outcome = if skip {
            // The model is going in circles: running the same call again would cost time and show it nothing new.
            CallOutcome::Finished {
                out: ToolOutput::err(format!(
                    "This exact call has now been made {} times in this request and nothing has changed since the last \
                     one, so it was skipped rather than run again. Try a different approach.",
                    repeat.times
                )),
                ran_ms: 0,
                ran: false,
                said: 0,
            }
        } else {
            self.decide_and_run(call, cut_off, cancel).await
        };
        if let CallOutcome::Finished { out, ran_ms, said, .. } = &mut outcome {
            let mut hash = DefaultHasher::new();
            out.text.hash(&mut hash);
            *said = hash.finish();
            if !skip {
                let note = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    n = self.hooks.after_tool(call, out) => n,
                };
                if let Some(note) = note.filter(|n| !n.trim().is_empty()) {
                    out.text = format!(
                        "{}\n\n[note from a hook] {}",
                        out.text,
                        clip_middle(note.trim(), HOOK_NOTE_MAX)
                    );
                }
                if self.limits.repeat_note > 0 && repeat.times >= self.limits.repeat_note {
                    out.text = format!(
                        "{}\n\n[You have made this exact call {} times in this request without changing a file in \
                         between. If it isn't working, try a different approach.]",
                        out.text, repeat.times
                    );
                }
            }
            let total = t0.elapsed().as_millis() as u64;
            self.sink.emit(Event::ToolResult {
                id: call.id.clone(),
                name: call.name.clone(),
                ok: !out.is_error,
                output: out.text.clone(),
                ms: *ran_ms,
                wait_ms: total.saturating_sub(*ran_ms),
                images: out.images.len(),
            });
        }
        outcome
    }

    async fn decide_and_run(&self, call: &ToolCall, cut_off: Option<u32>, cancel: &Cancel) -> CallOutcome {
        let refused = |text: String| CallOutcome::Finished {
            out: ToolOutput::err(text),
            ran_ms: 0,
            ran: false,
            said: 0,
        };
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
            return refused(text);
        }
        if !call.args.is_object() {
            return refused(format!(
                "The arguments for {} must be a JSON object, so it didn't run.",
                call.name
            ));
        }
        let Some(index) = self.specs.iter().position(|s| s.name == call.name) else {
            let known = if self.specs.is_empty() {
                "there are none".to_string()
            } else {
                self.tool_names().join(", ")
            };
            return refused(format!(
                "There is no tool named {:?}. The tools are: {known}.",
                call.name
            ));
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
            return refused(text);
        }

        // A refusal that holds whatever the call is (a deny rule) applies to the tools that only look, too.
        if let Some(why) = self.approver.refuses(call) {
            let why = why.trim();
            let text = if why.is_empty() {
                "It isn't allowed, so it didn't run.".to_string()
            } else {
                format!("It isn't allowed, so it didn't run. The reason given: {why}")
            };
            return refused(text);
        }

        // Where the change would land, worked out once: the approver judges this file, and the tool changes it and no
        // other, whatever has become of the path by then.
        let target = tool.target(&call.args, &self.ctx.cwd);
        if tool.changes_things() {
            self.sink.emit(Event::ApprovalNeeded {
                id: call.id.clone(),
                name: call.name.clone(),
                args: call.args.clone(),
            });
            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                d = self.approver.decide_on(call, target.as_deref()) => Some(d),
            };
            let Some(decision) = decision else {
                // An app shows a card for every `approval_needed`; this closes it.
                self.sink.emit(Event::ApprovalGiven {
                    id: call.id.clone(),
                    allowed: false,
                    reason: "stopped".into(),
                });
                return CallOutcome::Stopped { started: false };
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
                return refused(format!("It wasn't approved, so it didn't run.{why}"));
            }
        }

        // A person may be away for longer than any tool should run, and their answer still counts then.
        let timeout = if tool.waits_for_person() {
            Duration::MAX
        } else {
            self.ctx.timeout
        };
        let max_output = self.output_limit();
        let ctx = ToolCtx {
            turn: self.turns,
            call_id: call.id.clone(),
            target,
            max_output,
            ..self.ctx.clone()
        };
        let started = Instant::now();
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
        let ran_ms = started.elapsed().as_millis() as u64;
        let text = clip_middle(&out.text, max_output);
        CallOutcome::Finished {
            out: ToolOutput { text, ..out },
            ran_ms,
            ran: true,
            said: 0,
        }
    }

    /// The longest a tool's output may be, in characters: `max_output`, or less when the context has less room
    /// left. Half the room left (at about four characters a token) goes to the output, so the reply still has room
    /// after it, but never less than 2,000 characters. Without this, one big result on a small context fills the
    /// window, and neither trimming (which spares the latest results) nor compaction (which sends them) can help.
    fn output_limit(&self) -> usize {
        let max = self.ctx.max_output;
        let Some(context) = self.limits.context_tokens.filter(|c| *c > 0) else {
            return max;
        };
        let room = context.saturating_sub(self.prompt_estimate() + u64::from(self.limits.reply_margin));
        let fit = usize::try_from(room.saturating_mul(2)).unwrap_or(usize::MAX);
        max.min(fit.max(OUTPUT_FLOOR))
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
    /// after the conversation changed in place, it is estimated from scratch. Thinking that isn't sent back isn't
    /// counted.
    pub fn prompt_estimate(&self) -> u64 {
        let fresh = self.last_prompt_tokens == 0 || self.recount;
        let start = if fresh {
            0
        } else {
            self.sent_len.min(self.history.len())
        };
        let added: usize = self.history[start..]
            .iter()
            .enumerate()
            .map(|(k, m)| m.approx_chars_sent(start + k >= self.thinking_from()))
            .sum();
        let base = if fresh {
            self.opening_tokens() as u64
        } else {
            self.last_prompt_tokens
        };
        base + (added as f64 * self.density / 4.0).ceil() as u64
    }

    /// From where on in the conversation the model's thinking goes back with its replies.
    fn thinking_from(&self) -> usize {
        if self.model.keeps_thinking() {
            self.kept_from.min(self.turn_start)
        } else {
            self.turn_start
        }
    }

    /// About how many tokens the thinking from before this turn takes, where it is sent.
    fn old_thinking(&self) -> u64 {
        let old = self.thinking_from()..self.turn_start.min(self.history.len());
        let chars: usize = self.history[old]
            .iter()
            .map(|m| m.approx_chars_sent(true) - m.approx_chars_sent(false))
            .sum();
        (chars as f64 * self.density / 4.0) as u64
    }

    /// Stop sending the thinking from before this turn. Returns about how many tokens that saves.
    fn drop_old_thinking(&mut self) -> u64 {
        let saved = self.old_thinking();
        self.kept_from = self.turn_start;
        self.recount |= saved > 0;
        saved
    }

    /// The conversation's size in characters, as it is sent.
    fn chars_sent(&self) -> usize {
        let from = self.thinking_from();
        let sent = self.history.iter().enumerate();
        sent.map(|(k, m)| m.approx_chars_sent(k >= from)).sum()
    }

    /// Whether Betty may shorten this conversation by itself: the context's size is known, and trimming or
    /// compaction is on.
    fn may_make_room(&self) -> bool {
        self.limits.context_tokens.is_some_and(|c| c > 0)
            && (self.limits.trim_at.is_some() || self.limits.compact_at.is_some())
    }

    /// Make room after the server refused a prompt as too big for its context: the first time by trimming and
    /// compacting as usual, the second by leaving out the older part of the conversation. Returns whether the
    /// conversation got shorter.
    async fn make_room_after_refusal(&mut self, refused: u32, cancel: &Cancel) -> bool {
        self.sink.emit(Event::Notice {
            message: "The conversation no longer fits the model's context, so room is being made and the request sent \
                      again."
                .into(),
        });
        // What was added since the last count is what was estimated too low.
        self.density = (self.density * 1.25).min(2.0);
        let before = self.chars_sent();
        if refused == 1 {
            self.trimmed_to = None;
            let context = self.limits.context_tokens.unwrap_or(0);
            let half = context / 2;
            self.trim_sweep(Some(half), true);
            if self.prompt_estimate() > half
                && self.limits.compact_at.is_some()
                && self.compact_failed != Some(self.turns)
            {
                let _ = self.compact_inner(cancel, None, true).await;
                if cancel.is_cancelled() {
                    return false;
                }
            }
        }
        if refused > 1 || self.chars_sent() >= before {
            self.leave_out_older(true).await;
        }
        self.chars_sent() < before
    }

    /// The room to set aside for a summary (thinking and all) in a context of this size.
    fn summary_room(context: u64) -> u64 {
        (context / 4).clamp(SUMMARY_FLOOR, SUMMARY_CEILING)
    }

    /// The share of the context at which the conversation is compacted: `at`, or earlier in a small context, where
    /// the room left at `at` would be too little to write a summary in.
    fn compact_share(&self, at: f64, context: u64) -> f64 {
        let need = COMPACT_ASK_TOKENS + Self::summary_room(context) + u64::from(self.limits.reply_margin);
        at.min(1.0 - need as f64 / context as f64).max(at.min(0.5))
    }

    /// Trim old output and compact when the conversation has passed the limits. Returns whether it compacted.
    ///
    /// In order: a trimming sweep of old output once the prompt passes `trim_at`; compaction once it passes
    /// `compact_at`; and, as a last resort, a sweep that trims the latest results too, when the prompt leaves no room
    /// for the shortest reply or compaction can't help. The last resort needs trimming or compaction to be on.
    async fn make_room(&mut self, cancel: &Cancel) -> Result<bool, ModelError> {
        let Some(context) = self.limits.context_tokens.filter(|c| *c > 0) else {
            return Ok(false);
        };
        let size = context as f64;
        let share = |tokens: u64| tokens as f64 / size;
        let tokens_at = |share: f64| (share * size) as u64;

        if let Some(at) = self.limits.trim_at {
            let estimate = self.prompt_estimate();
            let (target, gap) = trim_target(at);
            let due = self.trimmed_to.is_none_or(|t| estimate >= t + tokens_at(gap));
            // Only a sweep that cut something broke the server's cache; one that found nothing to cut tries again
            // on the next step, when this step's results have become old output.
            if share(estimate) >= at && due {
                let thinking = self.old_thinking() > 0;
                if self.trim_sweep(Some(tokens_at(target)), false) > 0 || thinking {
                    self.trimmed_to = Some(self.prompt_estimate());
                }
            }
        }

        let mut result = Ok(false);
        let mut compaction_stuck = false;
        if let Some(at) = self.limits.compact_at.map(|at| self.compact_share(at, context))
            && share(self.prompt_estimate()) >= at
        {
            if self.since_compaction >= COMPACTION_SPACING {
                self.compactions = 0;
            }
            if self.compact_failed == Some(self.turns) || self.compact_futile {
                compaction_stuck = true;
            } else if self.compactions >= MAX_AUTO_COMPACTIONS {
                compaction_stuck = true;
                if !self.compact_skip_noticed {
                    self.compact_skip_noticed = true;
                    self.sink.emit(Event::Notice {
                        message: format!(
                            "The conversation has been compacted {MAX_AUTO_COMPACTIONS} times in a row, so it won't \
                             be compacted again just yet; old output is trimmed instead."
                        ),
                    });
                }
            } else {
                result = self.compact_inner(cancel, None, true).await;
                if cancel.is_cancelled() {
                    return result;
                }
                if matches!(result, Ok(true)) {
                    self.compactions += 1;
                    self.since_compaction = 0;
                    let after = self.prompt_estimate();
                    if share(after) >= at {
                        // The system prompt, the tools and the summary alone fill that much: compacting again
                        // would cost a model call on every step and change nothing.
                        self.compact_futile = true;
                        compaction_stuck = true;
                        self.sink.emit(Event::Notice {
                            message: format!(
                                "Even after compacting, the conversation fills about {:.0}% of the context, past the \
                                 {:.0}% at which it is compacted, so it won't be compacted by itself again; old \
                                 output is trimmed instead. A larger context, a shorter system prompt or fewer tools \
                                 would help.",
                                share(after) * 100.0,
                                at * 100.0
                            ),
                        });
                    }
                } else {
                    self.compact_failed = Some(self.turns);
                    compaction_stuck = true;
                }
            }
        }

        // The last resort: trim the latest results too, rather than send a request that can't fit or keep a
        // conversation over the compaction limit that compaction can't bring down.
        if self.limits.trim_at.is_some() || self.limits.compact_at.is_some() {
            let estimate = self.prompt_estimate();
            let reserve = u64::from(self.limits.reply_margin) + u64::from(self.limits.min_reply);
            let no_room = estimate + reserve >= context;
            if no_room || compaction_stuck {
                let at = self.limits.trim_at.or(self.limits.compact_at).unwrap_or(0.65);
                let target = tokens_at(trim_target(at).0).min(context.saturating_sub(reserve));
                self.trim_sweep(Some(target), true);
            }
        }
        result
    }

    /// Cut every long tool result down to `trim_keep` characters, except the results of the latest reply. Done all
    /// at once, so the server's cached prefix is broken once rather than on every call. Returns how many results
    /// were cut.
    pub fn trim_old_output(&mut self) -> usize {
        self.trim_sweep(None, false)
    }

    /// Stop sending the thinking from earlier turns, then cut long tool results down to `trim_keep` characters, oldest
    /// first, until the prompt is estimated at `target` tokens or under (all of them, with no target). The latest reply's results are what the model is
    /// working with right now, so they are left whole unless `include_latest`. A sweep that cut anything is reported
    /// as a `trimmed` event and written to the session log as a `reset`, so a carried-on session sees the same
    /// shortened conversation. Returns how many results were cut.
    fn trim_sweep(&mut self, target: Option<u64>, include_latest: bool) -> usize {
        let keep = self.limits.trim_keep.max(200);
        let end = if include_latest {
            self.history.len()
        } else {
            self.history
                .iter()
                .rposition(|m| matches!(m, Message::Assistant { .. }))
                .unwrap_or(0)
        };
        let estimate = self.prompt_estimate();
        let estimate = estimate.saturating_sub(self.drop_old_thinking());
        let (results, saved) = clip_results(&mut self.history[..end], keep, estimate, target);
        if results > 0 {
            self.recount = true;
            self.sink.emit(Event::Trimmed {
                results,
                chars_saved: saved,
            });
            if let Some(log) = &mut self.log {
                log.reset("trimmed", &self.history);
            }
        }
        results
    }

    /// Replace the conversation with a summary the model writes of it. `focus` adds the person's own words on what
    /// the summary should keep. Returns whether the conversation was replaced; a failed model call is reported and
    /// returned, and the conversation is left as it was. When `cancel` is thrown, the conversation is left as it was,
    /// a notice says so, and `Ok(false)` is returned.
    pub async fn compact(&mut self, cancel: &Cancel, focus: Option<&str>) -> Result<bool, ModelError> {
        let done = self.compact_inner(cancel, focus, false).await;
        if matches!(done, Ok(true)) {
            self.compact_futile = false;
        }
        done
    }

    /// The conversation as the compaction request sends it, from where on it carries the model's thinking, its
    /// estimated size in tokens, and whether it had to be shortened. It is the conversation as it stands, so the server
    /// reads only the request for the summary, unless that would leave less than `room` tokens for the summary. Then a
    /// copy is shortened: the thinking from earlier turns goes, tool results are cut down, oldest first, and if that
    /// isn't enough the oldest exchanges, or the oldest steps of one long turn, are left out.
    fn compaction_messages(&self, estimate: u64, room: u64) -> (Vec<Message>, usize, u64, bool) {
        let mut messages = self.history.clone();
        let Some(context) = self.limits.context_tokens.filter(|c| *c > 0) else {
            return (messages, self.thinking_from(), estimate, false);
        };
        let need = COMPACT_ASK_TOKENS + room + u64::from(self.limits.reply_margin);
        let limit = context.saturating_sub(need);
        if estimate <= limit {
            return (messages, self.thinking_from(), estimate, false);
        }
        let mut tokens = estimate.saturating_sub(self.old_thinking());
        if tokens <= limit {
            return (messages, self.turn_start, tokens, false);
        }
        let mut changed = false;
        let first = self.limits.trim_keep.max(200);
        for keep in [first, first.min(300)] {
            let (results, saved) = clip_results(&mut messages, keep, tokens, Some(limit));
            changed |= results > 0;
            tokens = tokens.saturating_sub(saved as u64 / 4);
            if tokens <= limit {
                return (messages, self.turn_start, tokens, changed);
            }
        }
        // Leave out the oldest exchanges, each up to the next user message, so the copy still starts where a
        // conversation can start and every call keeps its result.
        let mut thinking_from = self.turn_start;
        while tokens > limit {
            let next =
                |m: &[Message], from: usize, f: fn(&Message) -> bool| m.iter().skip(from).position(f).map(|p| p + from);
            let cut = if let Some(cut) = next(&messages, 1, |m| {
                matches!(m, Message::User { .. }) && !m.came_while_working()
            }) {
                0..cut
            } else if let Some(cut) = next(&messages, 2, |m| matches!(m, Message::Assistant { .. })) {
                // One long turn: its request stays, and its oldest steps (a reply and its results) go.
                1..cut
            } else {
                break;
            };
            let chars: usize = messages[cut.clone()]
                .iter()
                .enumerate()
                .map(|(k, m)| m.approx_chars_sent(cut.start + k >= thinking_from))
                .sum();
            if cut.start == 0 {
                thinking_from = thinking_from.saturating_sub(cut.end);
            }
            messages.drain(cut);
            tokens = tokens.saturating_sub((chars as f64 * self.density / 4.0) as u64);
            changed = true;
        }
        (messages, thinking_from, tokens, changed)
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
        let mut ask = COMPACT_REQUEST.to_string();
        if let Some(focus) = focus.map(str::trim).filter(|f| !f.is_empty()) {
            ask.push_str(&format!(
                "\n\nThe user asked that the summary keep this in particular: {focus}"
            ));
        }
        let context = self.limits.context_tokens.filter(|c| *c > 0);
        let mut reply = None;
        // Two tries: the second, when a model spent all its room thinking or the server found the prompt too big,
        // sends less of the conversation and so leaves twice the room.
        for attempt in 1..=2 {
            let room = context.map_or(0, |c| (Self::summary_room(c) * attempt).min(c / 2));
            let (messages, thinking_from, sent, shortened) = self.compaction_messages(before, room);
            let mut ask = ask.clone();
            if shortened {
                ask.push_str(&format!("\n\n{COMPACT_SHORTENED}"));
            }
            if attempt > 1 {
                ask.push_str(&format!("\n\n{COMPACT_AGAIN}"));
            }
            match self.ask_for_summary(cancel, messages, thinking_from, sent, ask).await {
                Asked::Stopped => {
                    self.stopped_compacting();
                    return Ok(false);
                }
                Asked::Answered(r) if !r.text.trim().is_empty() => {
                    reply = Some(r);
                    break;
                }
                // Only running out of room is worth a second try; a model that simply wrote nothing would again.
                Asked::Answered(r) if r.stop != Stop::Length || context.is_none() => break,
                Asked::Answered(_) => {}
                Asked::Failed(e) if e.context_full() && context.is_some() => {
                    self.density = (self.density * 1.25).min(2.0);
                }
                Asked::Failed(e) => {
                    self.sink
                        .emit(failed(&e, format!("Couldn't compact the conversation: {e}")));
                    return Err(e);
                }
            }
        }
        let Some(reply) = reply else {
            // Asked for by the person, a conversation without a summary is better left as it is: there is room yet.
            // Needed to carry on, it is shortened without one.
            if mid_turn && context.is_some() && self.leave_out_older(true).await {
                self.sink.emit(Event::Notice {
                    message: "The model wrote no summary, so the older part of the conversation was left out instead, \
                              with a list of what was done in it."
                        .into(),
                });
                return Ok(true);
            }
            self.sink.emit(Event::Error {
                message: "Couldn't compact the conversation: the model wrote no summary.".into(),
                unreachable: false,
            });
            return Ok(false);
        };
        let summary = reply.text.trim().to_string();
        // A summary cut off by the reply limit is still kept: it holds most of what matters, and asking again
        // would run into the same limit. Both the model and the person are told it is incomplete.
        let mut text = format!("{SUMMARY_INTRO}\n\n{summary}");
        if reply.stop == Stop::Length {
            text.push_str(&format!("\n\n{SUMMARY_CUT_SHORT}"));
            self.sink.emit(Event::Notice {
                message: "The summary reached its length limit and was cut short; it was kept, with a note saying so."
                    .into(),
            });
        }
        self.start_again_from(cancel, before, text, summary, mid_turn, Vec::new())
            .await
    }

    /// Ask the model for a summary of `messages`, with `ask` as the request.
    async fn ask_for_summary(
        &mut self,
        cancel: &Cancel,
        mut messages: Vec<Message>,
        thinking_from: usize,
        sent: u64,
        ask: String,
    ) -> Asked {
        messages.push(Message::from_betty(Origin::Summary, ask));
        let room = self.limits.context_tokens.map_or(8_192, |c| {
            c.saturating_sub(sent + COMPACT_ASK_TOKENS + u64::from(self.limits.reply_margin))
                .clamp(512, SUMMARY_REPLY_MAX)
        }) as u32;
        let sink = self.sink.clone();
        let on_delta = move |d: Delta| {
            if let Delta::Thinking(delta) = d {
                sink.emit(Event::Thinking { delta });
            }
        };
        // Thinking from the same place on as in the last request, so the server sees the same thinking and server
        // state it saw then: anything else breaks its cached prefix, and Anthropic refuses a tool-use reply stripped of its
        // signed thinking.
        let req = Request {
            system: &self.system,
            messages: &messages,
            tools: &self.specs,
            thinking_from,
            max_tokens: Some(room),
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            r = self.model.complete(req, &on_delta) => Some(r),
        };
        let reply = match result {
            None => return Asked::Stopped,
            Some(Err(e)) => return Asked::Failed(e),
            Some(Ok(r)) => r,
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
        Asked::Answered(reply)
    }

    /// Leave out the older part of the conversation without the model's help, keeping the latest steps whole where
    /// they fit in about half the context. What was left out is replaced by the person's requests from it and a list
    /// of the calls made. Returns whether anything was left out.
    async fn leave_out_older(&mut self, mid_turn: bool) -> bool {
        let Some(context) = self.limits.context_tokens.filter(|c| *c > 0) else {
            return false;
        };
        let before = self.prompt_estimate();
        self.drop_old_thinking();
        let budget = (context / 2).saturating_sub(self.opening_tokens() as u64 + COMPACT_ASK_TOKENS);
        let size =
            |m: &Message, k: usize| (m.approx_chars_sent(k >= self.turn_start) as f64 * self.density / 4.0) as u64;
        // The tail starts at a reply, so every result kept still follows its call. The last reply always stays.
        let mut cut = None;
        let mut tail = 0;
        for k in (0..self.history.len()).rev() {
            tail += size(&self.history[k], k);
            if matches!(self.history[k], Message::Assistant { .. }) {
                if cut.is_some() && tail > budget {
                    break;
                }
                cut = Some(k);
            }
        }
        let Some(cut) = cut.filter(|c| *c > 0) else {
            return false;
        };
        let mut kept = self.history[cut..].to_vec();
        let kept_size: u64 = kept.iter().enumerate().map(|(k, m)| size(m, cut + k)).sum();
        clip_results(&mut kept, self.limits.trim_keep.max(200), kept_size, Some(budget));
        // The request being worked on is repeated in full when it is in the part left out, and so is what came after
        // it, so they aren't listed as well.
        let in_turn = mid_turn && cut > self.turn_start;
        let left_out = self.history[..cut].iter().enumerate();
        let done = what_was_done(
            left_out
                .filter(|(k, m)| !in_turn || (*k != self.turn_start && !m.came_while_working()))
                .map(|(_, m)| m),
        );
        let keeps_turn = self.turn_start.checked_sub(cut).map(|at| at + 1);
        let text = format!("{LEFT_OUT_INTRO}\n\n{done}");
        let ok = self
            .start_again_from(&Cancel::new(), before, text, done, in_turn, kept)
            .await;
        if let Some(at) = keeps_turn {
            self.turn_start = at;
            self.kept_from = at;
        }
        matches!(ok, Ok(true))
    }

    /// Replace the conversation with `text` (a summary, introduced), the request being worked on when this happens
    /// partway through a turn, what the hooks ask to keep, and then `kept`, the messages that stay as they are.
    async fn start_again_from(
        &mut self,
        cancel: &Cancel,
        before: u64,
        mut text: String,
        summary: String,
        mid_turn: bool,
        kept_messages: Vec<Message>,
    ) -> Result<bool, ModelError> {
        let mut pictures = Vec::new();
        if mid_turn {
            // The request being worked on: the summary alone may not carry its exact words.
            let request = Message::user_parts(self.open_request.clone());
            text.push_str(&format!(
                "\n\nThe request being worked on when the summary was made, in the user's words:\n\n{}\n\n",
                request.user_text()
            ));
            // So may what came after it, which can change the request ("stop there and hand it over").
            let told: Vec<&Vec<Part>> = self
                .told
                .iter()
                .filter(|t| {
                    !kept_messages
                        .iter()
                        .any(|m| m.came_while_working() && matches!(m, Message::User { content, .. } if content == *t))
                })
                .collect();
            let words = what_was_told(&told);
            if words.is_empty() {
                text.push_str("Carry on with it from where the summary leaves off.");
            } else {
                text.push_str(&format!(
                    "What was sent to you after it, while you were working, oldest first:\n\n{words}\n\n\
                     Carry on from where the summary leaves off. Where these differ from the request, the latest counts."
                ));
            }
            pictures = self
                .open_request
                .iter()
                .chain(told.into_iter().flatten())
                .filter(|p| matches!(p, Part::Image(_)))
                .cloned()
                .collect();
        }
        let kept = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            k = self.hooks.keep_through_compaction() => Some(k),
        };
        let Some(kept) = kept else {
            self.stopped_compacting();
            return Ok(false);
        };
        if let Some(kept) = kept {
            text.push_str(&format!("\n\n{kept}"));
        }
        let mut content = vec![Part::text(text)];
        content.extend(pictures);
        self.history = vec![Message::User {
            content,
            origin: Some(Origin::Summary),
        }];
        self.history.extend(kept_messages);
        self.requests.clear();
        self.recount = true;
        self.sent_len = 0;
        self.turn_start = 0;
        self.kept_from = 0;
        self.trimmed_to = None;
        if let Some(log) = &mut self.log {
            log.reset("compacted", &self.history);
        }
        let after = self.prompt_estimate();
        self.sink.emit(Event::Compacted {
            before_tokens: before,
            after_tokens: after,
            summary: summary.clone(),
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = self.hooks.on_compact(&summary) => {}
        }
        Ok(true)
    }

    fn stopped_compacting(&self) {
        self.sink.emit(Event::Notice {
            message: "Compacting was stopped, so the conversation is as it was.".into(),
        });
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
            wait_ms: 0,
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
    /// The call ended with this output. `ran_ms` is how long the tool itself ran (0 when it never started), `ran`
    /// whether it started at all, and `said` a hash of the output before any notes were added to it.
    Finished {
        out: ToolOutput,
        ran_ms: u64,
        ran: bool,
        said: u64,
    },
    /// The person stopped the turn: before the tool started, or while it ran.
    Stopped { started: bool },
}

/// The event for a model call that failed: what went wrong, and whether the server is out of reach.
fn failed(e: &ModelError, message: String) -> Event {
    Event::Error {
        message,
        unreachable: e.unreachable(),
    }
}

/// The share of the context a trimming sweep that starts at `at` trims down to, and how much the prompt must grow
/// after a sweep before the next. The gap keeps a conversation near the limit from being trimmed (and its cached
/// prefix broken) on every step.
fn trim_target(at: f64) -> (f64, f64) {
    let target = (at - 0.15).max(0.3).min(at);
    (target, (at - target).max(0.05))
}

/// Cut long tool results in `messages`, oldest first, down to `keep` characters each, and drop their pictures, until
/// the prompt (estimated at `tokens` before the cut) is at `target` or under; with no target, cut them all. A result
/// cut before is cut again from its own text, not with a second note. Returns how many results were cut and how many
/// characters that saved.
fn clip_results(messages: &mut [Message], keep: usize, mut tokens: u64, target: Option<u64>) -> (usize, usize) {
    let mut results = 0;
    let mut saved = 0;
    for m in messages {
        if target.is_some_and(|t| tokens <= t) {
            break;
        }
        let Message::Tool { output, images, .. } = m else {
            continue;
        };
        let before = output.chars().count();
        let long = before > keep + TRIMMED_NOTE.len();
        if !long && images.is_empty() {
            continue;
        }
        let mut cut = 0;
        if long {
            let body = output
                .strip_prefix(TRIMMED_NOTE)
                .map_or(output.as_str(), |b| b.trim_start());
            let short = format!("{TRIMMED_NOTE}\n{}", clip_middle(body, keep));
            cut += before.saturating_sub(short.chars().count());
            *output = short;
        }
        cut += images.len() * IMAGE_CHARS;
        images.clear();
        results += 1;
        saved += cut;
        tokens = tokens.saturating_sub(cut as u64 / 4);
    }
    (results, saved)
}

/// What came of asking for a summary.
enum Asked {
    Answered(crate::Reply),
    Failed(ModelError),
    Stopped,
}

/// What was said to the model while it worked, word for word, for a summary to carry: the newest that fit.
fn what_was_told(told: &[&Vec<Part>]) -> String {
    let mut room = TOLD_MAX;
    let mut words = Vec::new();
    for t in told.iter().rev() {
        let text = clip_middle(Message::user_parts(t.to_vec()).user_text().trim(), TOLD_ONE_MAX);
        let size = text.chars().count();
        if size > room {
            break;
        }
        room -= size;
        if !text.is_empty() {
            words.push(text);
        }
    }
    words.reverse();
    words.join("\n\n")
}

/// The requests and tool calls in `messages`, as a short list: what stands in for a part of the conversation that was
/// left out without a summary.
fn what_was_done<'a>(messages: impl Iterator<Item = &'a Message>) -> String {
    const LINES: usize = 40;
    let mut asked = Vec::new();
    let mut did: Vec<String> = Vec::new();
    for m in messages {
        match m {
            Message::User { origin, .. } => {
                let text = m.user_text();
                let text = text.strip_prefix(LEFT_OUT_INTRO).unwrap_or(&text).trim();
                let long = if origin.is_some() { 3_000 } else { 1_200 };
                if !text.is_empty() {
                    asked.push(clip_middle(text, long));
                }
            }
            Message::Assistant { calls, .. } => {
                for c in calls {
                    let about = ["path", "command", "name", "title", "id", "pattern", "url", "to"]
                        .iter()
                        .find_map(|k| c.args.get(*k).and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .lines()
                        .next()
                        .unwrap_or("");
                    let line = format!("- {} {}", c.name, about.chars().take(140).collect::<String>());
                    let line = line.trim_end().to_string();
                    if did.last() != Some(&line) {
                        did.push(line);
                    }
                }
            }
            Message::Tool { .. } => {}
        }
    }
    let mut out = Vec::new();
    if !asked.is_empty() {
        out.push(format!("What was asked in it:\n\n{}", asked.join("\n\n")));
    }
    if !did.is_empty() {
        let skipped = did.len().saturating_sub(LINES);
        let more = if skipped > 0 {
            format!("- ({skipped} earlier calls)\n")
        } else {
            String::new()
        };
        out.push(format!(
            "The tools called in it, in order:\n\n{more}{}",
            did[skipped..].join("\n")
        ));
    }
    out.join("\n\n")
}

/// Give every call in a reply its own, non-empty id, different from every call id already in the conversation.
/// Ids the server gave are kept as they are when they are new, so what goes back to the server matches what it
/// sent. Made-up ids are checked too: after a rewind and a resume, turn numbers can come round again.
fn fix_call_ids(calls: &mut [ToolCall], history: &[Message], turn: u32, step: u32) {
    let mut seen: HashSet<String> = history
        .iter()
        .flat_map(|m| match m {
            Message::Assistant { calls, .. } => calls.iter().map(|c| c.id.clone()).collect(),
            _ => Vec::new(),
        })
        .collect();
    for (i, call) in calls.iter_mut().enumerate() {
        if call.id.is_empty() || !seen.insert(call.id.clone()) {
            let mut id = format!("call_{turn}_{step}_{i}");
            let mut n = 1;
            while seen.contains(&id) {
                id = format!("call_{turn}_{step}_{i}_{n}");
                n += 1;
            }
            seen.insert(id.clone());
            call.id = id;
        }
    }
}
