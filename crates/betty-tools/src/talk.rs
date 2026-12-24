//! The tools that talk to the person or change how Betty works: the todo list, questions, and leaving plan mode.

use crate::{
    args,
    permissions::{Mode, ModeCell},
};
use betty_core::{BoxFuture, Question, Questioner, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// One item on the todo list.
#[derive(Clone, Debug, PartialEq)]
pub struct Todo {
    pub text: String,
    pub status: TodoStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TodoStatus {
    Pending,
    InProgress,
    Done,
}

impl TodoStatus {
    /// The status a model means, however it writes it.
    fn read(word: &str) -> Option<TodoStatus> {
        let word = word.trim().to_lowercase().replace(['-', ' '], "_");
        Some(match word.as_str() {
            "" | "pending" | "todo" | "to_do" | "open" | "not_started" => TodoStatus::Pending,
            "in_progress" | "inprogress" | "doing" | "active" | "started" => TodoStatus::InProgress,
            "done" | "completed" | "complete" | "finished" => TodoStatus::Done,
            _ => return None,
        })
    }

    fn mark(self) -> &'static str {
        match self {
            TodoStatus::Pending => "[ ]",
            TodoStatus::InProgress => "[~]",
            TodoStatus::Done => "[x]",
        }
    }
}

/// `todo`: the model's own list of steps for the work in hand, replaced whole on each call so it always says where
/// things stand. The front end shows it to the person.
#[derive(Default)]
pub struct TodoTool {
    pub list: Mutex<Vec<Todo>>,
}

impl TodoTool {
    /// The list as the person sees it.
    pub fn render(&self) -> String {
        let list = self.list.lock().map(|l| l.clone()).unwrap_or_default();
        if list.is_empty() {
            return "The todo list is empty.".into();
        }
        list.iter()
            .map(|t| format!("{} {}", t.status.mark(), t.text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Tool for TodoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo".into(),
            description: "Keep a todo list for work with several steps: send the whole list each time, each item \
                          pending, in_progress or done. Keep one item in_progress at a time."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "text": {"type": "string"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "done"]}
                            },
                            "required": ["text", "status"]
                        }
                    }
                },
                "required": ["items"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Talk
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        &[("todos", "items"), ("tasks", "items")]
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = self.update(args);
        Box::pin(async move { out })
    }
}

impl TodoTool {
    /// Replace the list. One item that can't be read refuses the whole call and leaves the list as it was, rather
    /// than dropping the item or guessing where it stands.
    fn update(&self, args: &Value) -> ToolOutput {
        let Some(items) = args.get("items").and_then(list) else {
            return ToolOutput::err("items must be a list of {text, status}. The list was left as it was.");
        };
        let mut list = Vec::new();
        for (n, item) in items.iter().enumerate() {
            let refused = |why: String| ToolOutput::err(format!("Item {} {why} The list was left as it was.", n + 1));
            let text = item
                .as_str()
                .or_else(|| first_text(item, TEXT_NAMES))
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return refused("has no text.".into());
            }
            let word = item.get("status").and_then(Value::as_str).unwrap_or("");
            let Some(status) = TodoStatus::read(word) else {
                return refused(format!(
                    "has the status {word:?}, but it must be pending, in_progress or done."
                ));
            };
            list.push(Todo {
                text: text.to_string(),
                status,
            });
        }
        let busy = list.iter().filter(|t| t.status == TodoStatus::InProgress).count();
        if let Ok(mut l) = self.list.lock() {
            *l = list;
        }
        let mut out = self.render();
        if busy > 1 {
            out.push_str("\n[note: more than one item is in progress; finish one before starting the next]");
        }
        ToolOutput::ok(out)
    }
}

/// What models call the text of a step.
const TEXT_NAMES: &[&str] = &["text", "content", "task", "title", "step", "description"];

/// The first of these keys that holds some text.
fn first_text<'a>(item: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|n| item.get(n).and_then(Value::as_str).filter(|s| !s.trim().is_empty()))
}

/// A list, given as one or as JSON text of one, which is how some models send it.
fn list(value: &Value) -> Option<Vec<Value>> {
    match value {
        Value::Array(items) => Some(items.clone()),
        Value::String(s) => match serde_json::from_str(s) {
            Ok(Value::Array(items)) => Some(items),
            _ => None,
        },
        _ => None,
    }
}

/// The answers on offer, as the person is to read them. An option may be more than text: a label, with a
/// description after it.
fn options(args: &Value) -> Vec<String> {
    let Some(given) = args.get("options") else {
        return Vec::new();
    };
    let items = list(given).unwrap_or_else(|| match given {
        // One to a line is another way they come.
        Value::String(s) => s.lines().map(Value::from).collect(),
        _ => Vec::new(),
    });
    items
        .iter()
        .filter_map(|item| {
            let label = match item {
                Value::Object(_) => first_text(item, &["label", "text", "title", "name", "option", "value"])
                    .map_or_else(|| item.to_string(), str::to_string),
                Value::String(s) => s.clone(),
                Value::Null => return None,
                other => other.to_string(),
            };
            let label = label.trim();
            let more = item.get("description").and_then(Value::as_str).unwrap_or("").trim();
            match (label.is_empty(), more.is_empty()) {
                (true, _) => None,
                (_, true) => Some(label.to_string()),
                _ => Some(format!("{label} ({more})")),
            }
        })
        .collect()
}

/// `ask_user`: a question for the person, with answers to pick from.
pub struct AskUser(pub Arc<dyn Questioner>);

impl Tool for AskUser {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".into(),
            description: "Ask the user a question when you need a decision only they can make. Offer the likely \
                          answers as options; they can also answer in their own words."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": {"type": "string"},
                    "options": {"type": "array", "items": {"type": "string"}},
                    "multiple": {"type": "boolean", "description": "More than one option may be picked."}
                },
                "required": ["question"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Talk
    }
    fn waits_for_person(&self) -> bool {
        true
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        &[("choices", "options"), ("multi_select", "multiple")]
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let question = match args::text(args, "question") {
                Ok(q) if !q.trim().is_empty() => q.trim().to_string(),
                Ok(_) => return ToolOutput::err("The question is empty."),
                Err(e) => return e,
            };
            let q = Question {
                id: ctx.call_id.clone(),
                question,
                options: options(args),
                multiple: args::opt_bool(args, "multiple").unwrap_or(false),
            };
            match self.0.ask(&q).await {
                Some(answer) if !answer.trim().is_empty() => {
                    ToolOutput::ok(format!("The user answered: {}", answer.trim()))
                }
                _ => ToolOutput::ok(
                    "The user didn't answer. Carry on with what you can do without the answer, or stop and say \
                     what you need from them.",
                ),
            }
        })
    }
}

/// How the person answered a finished plan.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanAnswer {
    /// Go ahead, in this mode (default, or accept edits).
    Go(Mode),
    /// Keep planning, with what to change.
    KeepPlanning(String),
}

/// Who answers a finished plan: the person at the terminal, an app's plan card.
pub trait PlanReviewer: Send + Sync {
    fn review<'a>(&'a self, plan: &'a str) -> BoxFuture<'a, PlanAnswer>;
}

/// `exit_plan_mode`: hand the plan over for a go-ahead.
pub struct ExitPlanMode {
    pub mode: Arc<ModeCell>,
    pub reviewer: Arc<dyn PlanReviewer>,
}

impl Tool for ExitPlanMode {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "exit_plan_mode".into(),
            description: "In plan mode, when your plan is ready: give the plan to the user for approval. If they \
                          approve, you can start making changes."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"plan": {"type": "string", "description": "The plan, in Markdown."}},
                "required": ["plan"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Talk
    }
    fn waits_for_person(&self) -> bool {
        true
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            if self.mode.get() != Mode::Plan {
                return ToolOutput::err(
                    "You aren't in plan mode, so there is nothing to leave. Carry on with the work.",
                );
            }
            let plan = match args::text(args, "plan") {
                Ok(p) if !p.trim().is_empty() => p.trim().to_string(),
                Ok(_) => return ToolOutput::err("The plan is empty."),
                Err(e) => return e,
            };
            match self.reviewer.review(&plan).await {
                PlanAnswer::Go(mode) => {
                    self.mode.set(mode);
                    ToolOutput::ok("The user approved the plan. Plan mode is over: carry it out now.")
                }
                PlanAnswer::KeepPlanning(why) if why.trim().is_empty() => ToolOutput::ok(
                    "The user didn't approve the plan yet. Stay in plan mode and ask what they would like changed.",
                ),
                PlanAnswer::KeepPlanning(why) => ToolOutput::ok(format!(
                    "The user didn't approve the plan yet. They said: {}. Stay in plan mode and revise it.",
                    why.trim()
                )),
            }
        })
    }
}
