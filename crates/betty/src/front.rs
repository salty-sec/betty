//! The person's side of a session: reading what they type (or what an app sends), and asking them for approvals,
//! answers and plan go-aheads.
//!
//! There are two front ends:
//!
//! - **The terminal**, for people. Questions and approvals are printed on standard error and answered by typing a
//!   line. When standard input isn't a terminal (Betty was run from a script), nobody can be asked: approvals are
//!   refused (unless `--yes`), questions go unanswered, plans aren't approved, and the model is told so.
//! - **JSON lines** (`--jsonl`), for apps such as Shannon. Every event goes out as a JSON object on standard output,
//!   and the app sends JSON objects back on standard input: requests, messages for the model while it works,
//!   approvals, answers, plan go-aheads and stops. `docs/protocol.md` describes them.
//!
//! One task reads standard input for the whole session and hands each line on, so the request loop and the prompts
//! never compete for it. A stop (`{"type": "cancel"}`) is acted on as soon as it is read, even mid-turn.

use betty_core::{BoxFuture, Cancel, Event, Question, Questioner, Sink};
use betty_tools::{
    permissions::{Answer, ApprovalRequest, Mode, Prompter},
    talk::{PlanAnswer, PlanReviewer},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    sync::{Mutex as AsyncMutex, Notify, mpsc},
};

/// Something the person or the app sent, other than a stop or a reply to a prompt.
#[derive(Clone, Debug)]
pub enum Incoming {
    /// A line of text: a request, or a slash command.
    Text(String),
    /// A JSON request from an app: `{"type": "request", ...}` or `{"type": "command", ...}`.
    Json(Value),
    /// Messages for the model (`{"type": "message", ...}`) that no turn took in, for the next one to start with.
    Messages(Vec<Value>),
}

/// The messages an app has sent for the model, until a turn takes them in or the next one starts with them.
#[derive(Default)]
struct Waiting {
    messages: Mutex<VecDeque<Value>>,
    /// How many of them start no turn by themselves, because the last one failed.
    left: AtomicUsize,
    came: Notify,
}

impl Waiting {
    fn put(&self, message: Value) {
        if let Ok(mut m) = self.messages.lock() {
            m.push_back(message);
        }
        self.came.notify_one();
    }

    fn take(&self) -> Vec<Value> {
        self.left.store(0, Ordering::SeqCst);
        self.messages
            .lock()
            .map(|mut m| m.drain(..).collect())
            .unwrap_or_default()
    }

    fn len(&self) -> usize {
        self.messages.lock().map(|m| m.len()).unwrap_or(0)
    }
}

/// Standard input, read by one task for the whole session.
pub struct Input {
    requests: AsyncMutex<mpsc::UnboundedReceiver<Incoming>>,
    /// Requests typed ahead while a prompt was waiting, kept for after it (see [`Input::line`]).
    held: Mutex<VecDeque<Incoming>>,
    replies: AsyncMutex<mpsc::UnboundedReceiver<Value>>,
    messages: Arc<Waiting>,
    /// The switch for the turn that is running, so a stop read from input reaches it.
    pub current: Arc<Mutex<Cancel>>,
}

impl Input {
    /// Start reading standard input. With `jsonl`, lines are JSON messages from an app.
    pub fn start(jsonl: bool) -> Arc<Input> {
        let (req_tx, req_rx) = mpsc::unbounded_channel();
        let (rep_tx, rep_rx) = mpsc::unbounded_channel();
        let current = Arc::new(Mutex::new(Cancel::new()));
        let stop = current.clone();
        let messages = Arc::new(Waiting::default());
        let came = messages.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !jsonl {
                    if req_tx.send(Incoming::Text(line)).is_err() {
                        break;
                    }
                    continue;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(v) if v.is_object() => match v.get("type").and_then(Value::as_str).unwrap_or("") {
                        "cancel" | "stop" => {
                            if let Ok(c) = stop.lock() {
                                c.cancel();
                            }
                        }
                        "approval" | "answer" | "plan" => {
                            let _ = rep_tx.send(v);
                        }
                        "message" => came.put(v),
                        _ => {
                            let _ = req_tx.send(Incoming::Json(v));
                        }
                    },
                    // Something meant as a message that didn't parse is reported, never taken as a request: a
                    // broken approval mustn't reach the model as words.
                    _ if trimmed.starts_with('{') => {
                        eprintln!("betty: a line on standard input wasn't valid JSON, so it was ignored: {trimmed}");
                    }
                    // A line that isn't a JSON object is taken as a request in plain words.
                    _ => {
                        let _ = req_tx.send(Incoming::Text(line));
                    }
                }
            }
        });
        Arc::new(Input {
            requests: AsyncMutex::new(req_rx),
            held: Mutex::new(VecDeque::new()),
            replies: AsyncMutex::new(rep_rx),
            messages,
            current,
        })
    }

    /// The next request or command; None when input has ended.
    pub async fn next(&self) -> Option<Incoming> {
        if let Some(held) = self.held.lock().ok().and_then(|mut h| h.pop_front()) {
            return Some(held);
        }
        let mut requests = self.requests.lock().await;
        loop {
            if self.messages.len() > self.messages.left.load(Ordering::SeqCst) {
                return Some(Incoming::Messages(self.messages()));
            }
            tokio::select! {
                biased;
                _ = self.messages.came.notified() => {}
                request = requests.recv() => {
                    // The last lines before input ended may have been messages.
                    if request.is_none() {
                        let messages = self.messages();
                        return (!messages.is_empty()).then_some(Incoming::Messages(messages));
                    }
                    return request;
                }
            }
        }
    }

    /// A turn failed. The messages that came during it start no turn of their own, which would only fail the same way:
    /// they go to the model with whatever is sent next.
    pub fn leave_messages(&self) {
        self.messages.left.store(self.messages.len(), Ordering::SeqCst);
    }

    /// The messages for the model that have come since the last look.
    pub fn messages(&self) -> Vec<Value> {
        self.messages.take()
    }

    /// The next line typed after the prompt was shown, for a prompt at the terminal; None when input has ended.
    /// Lines typed before it (the next request, typed while the model was working) are kept for afterwards rather
    /// than taken as the answer: a "yes..." typed ahead mustn't approve a call nobody has seen yet.
    async fn line(&self) -> Option<String> {
        let mut requests = self.requests.lock().await;
        while let Ok(early) = requests.try_recv() {
            if let Ok(mut h) = self.held.lock() {
                h.push_back(early);
            }
        }
        loop {
            match requests.recv().await? {
                Incoming::Text(t) => return Some(t),
                Incoming::Json(_) | Incoming::Messages(_) => continue,
            }
        }
    }

    /// The app's reply of type `kind` for `id`; None when input has ended. Replies for something else (another id,
    /// or no id at all) are reported and dropped, so a late reply for an earlier call can't answer this one.
    async fn reply(&self, kind: &str, id: &str, sink: &dyn Sink) -> Option<Value> {
        let mut replies = self.replies.lock().await;
        loop {
            let v = replies.recv().await?;
            let matches =
                v.get("type").and_then(Value::as_str) == Some(kind) && v.get("id").and_then(Value::as_str) == Some(id);
            if matches {
                return Some(v);
            }
            sink.emit(Event::Error {
                message: format!("a reply was sent for something not being asked about (waiting for {kind} {id}): {v}"),
                unreachable: false,
            });
        }
    }
}

fn ask_line(prompt: &str) {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
}

/// Asks at the terminal.
pub struct TerminalPrompts {
    pub input: Arc<Input>,
}

impl Prompter for TerminalPrompts {
    fn approve<'a>(&'a self, r: &'a ApprovalRequest) -> BoxFuture<'a, Answer> {
        Box::pin(async move {
            eprintln!("\n┌ Allow? {}", r.summary);
            if let Some(detail) = &r.detail {
                for line in detail.lines() {
                    eprintln!("│ {line}");
                }
            }
            eprintln!("│ (asking because {})", r.why);
            eprintln!("│ y = yes   a = yes, and {}   n = no (a reason can follow)", r.session);
            ask_line("└ ");
            let Some(line) = self.input.line().await else {
                return Answer::No("input ended before an answer".into());
            };
            let line = line.trim();
            let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            match word.to_lowercase().as_str() {
                "y" | "yes" => Answer::Once,
                "a" | "always" | "s" | "session" => Answer::Session,
                "n" | "no" | "" => Answer::No(rest.trim().to_string()),
                // Anything else is taken as a no, with what was typed as the reason.
                _ => Answer::No(line.to_string()),
            }
        })
    }
}

impl Questioner for TerminalPrompts {
    fn ask<'a>(&'a self, q: &'a Question) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            eprintln!("\n? {}", q.question);
            for (i, o) in q.options.iter().enumerate() {
                eprintln!("  {}. {o}", i + 1);
            }
            let how = match (q.options.is_empty(), q.multiple) {
                (true, _) => "type your answer",
                (false, false) => "type a number or your own answer",
                (false, true) => "type numbers separated by commas, or your own answer",
            };
            ask_line(&format!("  ({how}; Enter alone skips) > "));
            let line = self.input.line().await?;
            pick(&line, &q.options)
        })
    }
}

/// Turn "2" or "1, 3" into the options they number; anything else is the person's own answer.
fn pick(line: &str, options: &[String]) -> Option<String> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let numbers: Option<Vec<usize>> = line
        .split(',')
        .map(|p| {
            p.trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1 && *n <= options.len())
        })
        .collect();
    match numbers {
        Some(ns) if !ns.is_empty() && !options.is_empty() => {
            Some(ns.iter().map(|n| options[n - 1].clone()).collect::<Vec<_>>().join(", "))
        }
        _ => Some(line.to_string()),
    }
}

impl PlanReviewer for TerminalPrompts {
    fn review<'a>(&'a self, plan: &'a str) -> BoxFuture<'a, PlanAnswer> {
        Box::pin(async move {
            eprintln!("\n┌ The plan:");
            for line in plan.lines() {
                eprintln!("│ {line}");
            }
            eprintln!("│ y = go ahead (asking before changes)   e = go ahead, accepting edits   n = keep planning");
            eprintln!("│ (after n, say what to change)");
            ask_line("└ ");
            let Some(line) = self.input.line().await else {
                return PlanAnswer::KeepPlanning(String::new());
            };
            let line = line.trim();
            let (word, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            match word.to_lowercase().as_str() {
                "y" | "yes" => PlanAnswer::Go(Mode::Default),
                "e" | "edits" => PlanAnswer::Go(Mode::AcceptEdits),
                "n" | "no" | "" => PlanAnswer::KeepPlanning(rest.trim().to_string()),
                _ => PlanAnswer::KeepPlanning(line.to_string()),
            }
        })
    }
}

/// Asks an app over JSON lines.
pub struct JsonPrompts {
    pub input: Arc<Input>,
    pub sink: Arc<dyn Sink>,
    plans: AtomicU64,
}

impl JsonPrompts {
    pub fn new(input: Arc<Input>, sink: Arc<dyn Sink>) -> Self {
        JsonPrompts {
            input,
            sink,
            plans: AtomicU64::new(0),
        }
    }
}

impl Prompter for JsonPrompts {
    fn approve<'a>(&'a self, r: &'a ApprovalRequest) -> BoxFuture<'a, Answer> {
        Box::pin(async move {
            self.sink.emit(Event::ApprovalRequest {
                id: r.call.id.clone(),
                name: r.call.name.clone(),
                summary: r.summary.clone(),
                detail: r.detail.clone().unwrap_or_default(),
                why: r.why.clone(),
                session: r.session.clone(),
            });
            let Some(v) = self.input.reply("approval", &r.call.id, self.sink.as_ref()).await else {
                return Answer::No("input ended before an answer".into());
            };
            let reason = v.get("reason").and_then(Value::as_str).unwrap_or("").to_string();
            match v.get("answer").and_then(Value::as_str).unwrap_or("no") {
                "once" | "yes" | "allow" => Answer::Once,
                "session" | "always" => Answer::Session,
                _ => Answer::No(reason),
            }
        })
    }
}

impl Questioner for JsonPrompts {
    fn ask<'a>(&'a self, q: &'a Question) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            self.sink.emit(Event::Question {
                id: q.id.clone(),
                question: q.question.clone(),
                options: q.options.clone(),
                multiple: q.multiple,
            });
            let v = self.input.reply("answer", &q.id, self.sink.as_ref()).await?;
            match v.get("text") {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Array(a)) => Some(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")),
                _ => None,
            }
        })
    }
}

impl PlanReviewer for JsonPrompts {
    fn review<'a>(&'a self, plan: &'a str) -> BoxFuture<'a, PlanAnswer> {
        Box::pin(async move {
            let id = format!("plan_{}", self.plans.fetch_add(1, Ordering::SeqCst) + 1);
            self.sink.emit(Event::PlanReady {
                id: id.clone(),
                plan: plan.to_string(),
            });
            let Some(v) = self.input.reply("plan", &id, self.sink.as_ref()).await else {
                return PlanAnswer::KeepPlanning(String::new());
            };
            let feedback = v.get("feedback").and_then(Value::as_str).unwrap_or("").to_string();
            match v.get("answer").and_then(Value::as_str).unwrap_or("") {
                "go" | "yes" | "default" => PlanAnswer::Go(Mode::Default),
                "accept_edits" | "edits" => PlanAnswer::Go(Mode::AcceptEdits),
                _ => PlanAnswer::KeepPlanning(feedback),
            }
        })
    }
}

/// Says yes to every approval (`--yes`). The sandbox and deny rules still hold.
pub struct YesToAll;

impl Prompter for YesToAll {
    fn approve<'a>(&'a self, _r: &'a ApprovalRequest) -> BoxFuture<'a, Answer> {
        Box::pin(async { Answer::Once })
    }
}

/// A plan reviewer for when nobody can be asked.
pub struct NoReviewer;

impl PlanReviewer for NoReviewer {
    fn review<'a>(&'a self, _plan: &'a str) -> BoxFuture<'a, PlanAnswer> {
        Box::pin(async {
            PlanAnswer::KeepPlanning(
                "nobody was there to approve the plan; give it as your answer instead, so the user can read it".into(),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::pick;

    #[test]
    fn numbers_pick_options_and_words_are_kept() {
        let opts = vec!["red".to_string(), "blue".to_string(), "green".to_string()];
        assert_eq!(pick("2", &opts).as_deref(), Some("blue"));
        assert_eq!(pick("1, 3", &opts).as_deref(), Some("red, green"));
        assert_eq!(pick("purple", &opts).as_deref(), Some("purple"));
        assert_eq!(pick("4", &opts).as_deref(), Some("4"));
        assert_eq!(pick("  ", &opts), None);
    }
}
