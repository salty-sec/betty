//! Permission modes and rules: what runs at once, what asks first, and what is refused.
//!
//! The [`Policy`] is an approver (see `betty_core::Approver`): the loop asks it about every tool call that changes
//! something, and it decides from the mode, the person's rules, and what the call does. When it can't decide, it
//! asks the person through a [`Prompter`], offering to allow the call once, to allow calls like it for the rest of
//! the session, or to refuse it with a reason the model is told.
//!
//! The order it decides in:
//!
//! 1. A **deny** rule that matches refuses the call, in every mode, full access included.
//! 2. **Full access** allows everything else.
//! 3. **Plan mode** allows only looking: tools that read, commands that only look ([`crate::readonly`]), questions,
//!    and leaving plan mode. Everything else is refused, and the model is told to finish its plan first.
//! 4. An **ask** rule that matches asks.
//! 5. An **allow** rule that matches (from the settings, or allowed for the session) allows.
//! 6. Otherwise it goes by what the call does: a command that only looks runs; any other command runs without
//!    asking when it will run inside a working sandbox (the sandbox is the guard), and asks when it won't; a change
//!    to a file inside the project runs in the accept-edits mode and asks in the default mode; a change outside the
//!    project, or to Betty's or git's own settings, always asks; anything else asks.

use crate::{
    args, paths,
    readonly::{only_looks, split_parts},
    sandbox::{Sandbox, Status},
};
use betty_core::{Approver, BoxFuture, Decision, Event, Sink, Tool, ToolCall, ToolKind};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

/// What the model is told when plan mode stops a change.
pub const PLAN_REFUSAL: &str = "You're in plan mode, where you look around and plan but change nothing. This call \
would change something, so it didn't run. Keep looking with tools that only read, and when the plan is ready, call \
exit_plan_mode with it.";

/// The permission modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Asks before changes, apart from commands that run inside the sandbox.
    Default,
    /// Changes to files inside the project go ahead without asking.
    AcceptEdits,
    /// Look and plan only; nothing changes until the person approves the plan.
    Plan,
    /// Everything goes ahead without asking, and commands run outside the sandbox. Deny rules still hold.
    FullAccess,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Default => "default",
            Mode::AcceptEdits => "accept_edits",
            Mode::Plan => "plan",
            Mode::FullAccess => "full_access",
        }
    }

    /// Read a mode's name, as written in settings or typed by the person (`accept-edits`, `accept_edits` and
    /// `acceptedits` all work).
    pub fn parse(text: &str) -> Option<Mode> {
        match text.trim().to_lowercase().replace(['-', ' ', '_'], "").as_str() {
            "default" | "normal" | "ask" => Some(Mode::Default),
            "acceptedits" | "edits" => Some(Mode::AcceptEdits),
            "plan" => Some(Mode::Plan),
            "fullaccess" | "full" | "yolo" => Some(Mode::FullAccess),
            _ => None,
        }
    }

    /// One line on what the mode does, for the person.
    pub fn describe(self) -> &'static str {
        match self {
            Mode::Default => "asks before changing files or running commands outside the sandbox",
            Mode::AcceptEdits => "changes files in the project without asking; asks for the rest",
            Mode::Plan => "looks and plans only, and changes nothing until you approve the plan",
            Mode::FullAccess => "does everything without asking, with commands outside the sandbox (deny rules hold)",
        }
    }
}

/// The current mode, shared by the policy, the plan-mode tool and the front end.
pub struct ModeCell {
    mode: RwLock<Mode>,
    /// The sandbox, switched off in full access and back on when leaving it (if the settings want it).
    sandbox: Option<Arc<Sandbox>>,
    sandbox_wanted: bool,
    sink: RwLock<Option<Arc<dyn Sink>>>,
}

impl ModeCell {
    pub fn new(mode: Mode, sandbox: Option<Arc<Sandbox>>) -> Arc<Self> {
        let sandbox_wanted = sandbox.as_ref().is_some_and(|s| s.wanted());
        let cell = Arc::new(ModeCell {
            mode: RwLock::new(mode),
            sandbox,
            sandbox_wanted,
            sink: RwLock::new(None),
        });
        cell.apply_sandbox(mode);
        cell
    }

    /// Where mode changes are announced (a `mode_changed` event).
    pub fn set_sink(&self, sink: Arc<dyn Sink>) {
        if let Ok(mut s) = self.sink.write() {
            *s = Some(sink);
        }
    }

    pub fn get(&self) -> Mode {
        self.mode.read().map(|m| *m).unwrap_or(Mode::Default)
    }

    pub fn set(&self, mode: Mode) {
        let changed = match self.mode.write() {
            Ok(mut m) => {
                let changed = *m != mode;
                *m = mode;
                changed
            }
            Err(_) => false,
        };
        self.apply_sandbox(mode);
        if changed && let Some(sink) = self.sink.read().ok().and_then(|s| s.clone()) {
            sink.emit(Event::ModeChanged {
                mode: mode.name().into(),
            });
        }
    }

    fn apply_sandbox(&self, mode: Mode) {
        if let Some(sandbox) = &self.sandbox {
            sandbox.set_enabled(self.sandbox_wanted && mode != Mode::FullAccess);
        }
    }
}

/// A permission rule: a tool's name (`*` allowed, as in `mcp__github__*`), and optionally a pattern its subject
/// must match: `bash(cargo test*)`, `edit(src/**)`, `write(docs/*.md)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub tool: String,
    pub pattern: Option<String>,
}

impl Rule {
    /// Read a rule as written in the settings.
    pub fn parse(text: &str) -> Result<Rule, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("an empty rule".into());
        }
        match text.find('(') {
            None => Ok(Rule {
                tool: text.to_lowercase(),
                pattern: None,
            }),
            Some(open) => {
                let Some(inner) = text[open + 1..].strip_suffix(')') else {
                    return Err(format!("{text:?} has a ( without a closing ) at the end"));
                };
                let tool = text[..open].trim().to_lowercase();
                if tool.is_empty() {
                    return Err(format!("{text:?} names no tool"));
                }
                Ok(Rule {
                    tool,
                    pattern: Some(inner.trim().to_string()).filter(|p| !p.is_empty()),
                })
            }
        }
    }

    fn matches_tool(&self, name: &str) -> bool {
        wildcard(&self.tool, &name.to_lowercase())
    }

    /// Whether the rule matches a call to `name` whose subject is `subject`. For a command, `subject` is one part
    /// of it; for a file, its path relative to the project when inside it.
    fn matches(&self, name: &str, subject: Option<&str>) -> bool {
        if !self.matches_tool(name) {
            return false;
        }
        match (&self.pattern, subject) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(p), Some(s)) => wildcard(p, s),
        }
    }
}

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.pattern {
            Some(p) => write!(f, "{}({p})", self.tool),
            None => write!(f, "{}", self.tool),
        }
    }
}

/// `*` matches any run of characters (slashes and spaces included); everything else matches itself.
pub fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// The person's rules, from their settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rules {
    pub allow: Vec<Rule>,
    pub ask: Vec<Rule>,
    pub deny: Vec<Rule>,
}

/// The person's answer to an approval request.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    /// Yes, this once.
    Once,
    /// Yes, and to calls like it for the rest of the session (what that means is in the request).
    Session,
    /// No, with a reason for the model (may be empty).
    No(String),
}

/// What the person is asked.
#[derive(Clone, Debug)]
pub struct ApprovalRequest {
    pub call: ToolCall,
    pub kind: ToolKind,
    /// What will happen, in a line: "run: cargo test", "edit src/main.rs".
    pub summary: String,
    /// More to look at: the lines an edit changes, the start of a file being written.
    pub detail: Option<String>,
    /// Why Betty is asking rather than going ahead.
    pub why: String,
    /// What "allow for this session" would allow.
    pub session: String,
}

/// Whoever answers approval requests: a person at a terminal, an app's approval card.
pub trait Prompter: Send + Sync {
    fn approve<'a>(&'a self, request: &'a ApprovalRequest) -> BoxFuture<'a, Answer>;
}

/// Says no to everything, telling the model nobody was there to ask.
pub struct NoOneToApprove;

impl Prompter for NoOneToApprove {
    fn approve<'a>(&'a self, _request: &'a ApprovalRequest) -> BoxFuture<'a, Answer> {
        Box::pin(async {
            Answer::No(
                "nobody was there to approve it; the user can allow it with a rule in their settings, the \
                 accept-edits mode or full access"
                    .into(),
            )
        })
    }
}

/// The decision before the person is asked.
#[derive(Clone, Debug, PartialEq)]
enum Verdict {
    Allow,
    Deny(String),
    Ask(String),
}

/// The permission policy for one session.
pub struct Policy {
    mode: Arc<ModeCell>,
    rules: Rules,
    session: Mutex<Vec<Rule>>,
    tools: HashMap<String, Arc<dyn Tool>>,
    project: PathBuf,
    sandbox: Option<Arc<Sandbox>>,
    prompter: Arc<dyn Prompter>,
    /// Ask before commands even when they will run inside the sandbox.
    ask_in_sandbox: bool,
}

impl Policy {
    pub fn new(
        mode: Arc<ModeCell>,
        rules: Rules,
        tools: &[Arc<dyn Tool>],
        project: &Path,
        sandbox: Option<Arc<Sandbox>>,
        prompter: Arc<dyn Prompter>,
    ) -> Self {
        Policy {
            mode,
            rules,
            session: Mutex::new(Vec::new()),
            tools: tools.iter().map(|t| (t.spec().name, t.clone())).collect(),
            project: project.to_path_buf(),
            sandbox,
            prompter,
            ask_in_sandbox: false,
        }
    }

    /// Ask before commands even when they will run inside the sandbox (`sandboxed_commands = "ask"`).
    pub fn ask_in_sandbox(mut self, ask: bool) -> Self {
        self.ask_in_sandbox = ask;
        self
    }

    /// The rules allowed for this session so far.
    pub fn session_rules(&self) -> Vec<Rule> {
        self.session.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn subject_parts(&self, kind: ToolKind, subject: Option<&str>) -> Vec<String> {
        match (kind, subject) {
            (ToolKind::Execute, Some(cmd)) => split_parts(cmd),
            (ToolKind::Edit | ToolKind::Read, Some(path)) => {
                vec![paths::relative_to(&self.project, &paths::resolve(&self.project, path))]
            }
            (_, Some(s)) => vec![s.to_string()],
            (_, None) => Vec::new(),
        }
    }

    fn verdict(&self, call: &ToolCall) -> Verdict {
        let tool = self.tools.get(&call.name);
        let kind = tool.map_or(ToolKind::Other, |t| t.kind());
        let subject = tool.and_then(|t| t.subject(&call.args));
        let parts = self.subject_parts(kind, subject.as_deref());
        let hides_more = subject
            .as_deref()
            .is_some_and(|s| kind == ToolKind::Execute && (s.contains("$(") || s.contains('`')));

        // A rule on a command matches when it matches every part (`cargo test && rm -rf x` is two commands).
        let any_part = |rules: &[Rule]| -> Option<Rule> {
            rules
                .iter()
                .find(|r| {
                    if parts.is_empty() {
                        r.matches(&call.name, None)
                    } else {
                        parts.iter().any(|p| r.matches(&call.name, Some(p)))
                    }
                })
                .cloned()
        };
        let every_part = |rules: &[Rule]| -> bool {
            if hides_more {
                return false;
            }
            if parts.is_empty() {
                rules.iter().any(|r| r.matches(&call.name, None))
            } else {
                parts
                    .iter()
                    .all(|p| rules.iter().any(|r| r.matches(&call.name, Some(p))))
            }
        };

        if let Some(rule) = any_part(&self.rules.deny) {
            return Verdict::Deny(format!("a rule in the user's settings refuses it ({rule})"));
        }
        let mode = self.mode.get();
        if mode == Mode::FullAccess {
            return Verdict::Allow;
        }
        if mode == Mode::Plan {
            let looks = kind == ToolKind::Talk
                || kind == ToolKind::Read
                || (kind == ToolKind::Execute && subject.as_deref().is_some_and(only_looks));
            return if looks {
                Verdict::Allow
            } else {
                Verdict::Deny(PLAN_REFUSAL.into())
            };
        }
        if let Some(rule) = any_part(&self.rules.ask) {
            return Verdict::Ask(format!("your settings ask first for {rule}"));
        }
        let session = self.session_rules();
        if every_part(&self.rules.allow) || every_part(&session) {
            return Verdict::Allow;
        }
        match kind {
            ToolKind::Talk | ToolKind::Read => Verdict::Allow,
            ToolKind::Execute => {
                let cmd = subject.unwrap_or_default();
                if only_looks(&cmd) {
                    return Verdict::Allow;
                }
                match &self.sandbox {
                    Some(sb) if sb.active() && !self.ask_in_sandbox => Verdict::Allow,
                    Some(sb) if sb.active() => Verdict::Ask("your settings ask first for every command".into()),
                    Some(sb) => match sb.status() {
                        Status::Unavailable { why } => Verdict::Ask(format!(
                            "the sandbox couldn't start, so this would run outside it ({why})"
                        )),
                        _ => Verdict::Ask("the sandbox is switched off, so this would run outside it".into()),
                    },
                    None => Verdict::Ask("there is no sandbox, so this would run outside one".into()),
                }
            }
            ToolKind::Edit => {
                let Some(path) = subject else {
                    return Verdict::Ask("it changes a file".into());
                };
                let path = paths::resolve(&self.project, &path);
                if is_protected(&self.project, &path) {
                    return Verdict::Ask("it changes Betty's or git's own settings, which always asks".into());
                }
                if !paths::inside(&self.project, &path) {
                    return Verdict::Ask("it changes a file outside the project".into());
                }
                if mode == Mode::AcceptEdits {
                    Verdict::Allow
                } else {
                    Verdict::Ask("it changes a file".into())
                }
            }
            ToolKind::Network => Verdict::Ask("it reaches out to the network".into()),
            ToolKind::Other => Verdict::Ask("it may change something".into()),
        }
    }

    fn request(&self, call: &ToolCall, why: String) -> ApprovalRequest {
        let tool = self.tools.get(&call.name);
        let kind = tool.map_or(ToolKind::Other, |t| t.kind());
        let subject = tool.and_then(|t| t.subject(&call.args));
        let (summary, detail) = describe(call, kind, subject.as_deref());
        let session = match (kind, subject.as_deref()) {
            (ToolKind::Execute, Some(cmd)) => match command_prefix(cmd) {
                Some(prefix) => format!("allow commands starting with `{prefix}` for the rest of this session"),
                None => "allow this exact command again for the rest of this session".into(),
            },
            (ToolKind::Edit, Some(path)) if paths::inside(&self.project, &paths::resolve(&self.project, path)) => {
                "allow changes to files in the project for the rest of this session (the accept-edits mode)".into()
            }
            (ToolKind::Edit, Some(path)) => format!("allow changes to {path} for the rest of this session"),
            _ => format!("allow {} for the rest of this session", call.name),
        };
        ApprovalRequest {
            call: call.clone(),
            kind,
            summary,
            detail,
            why,
            session,
        }
    }

    /// Remember a "yes for this session".
    fn allow_for_session(&self, call: &ToolCall) {
        let tool = self.tools.get(&call.name);
        let kind = tool.map_or(ToolKind::Other, |t| t.kind());
        let subject = tool.and_then(|t| t.subject(&call.args));
        let rule = match (kind, subject.as_deref()) {
            (ToolKind::Execute, Some(cmd)) => Rule {
                tool: call.name.to_lowercase(),
                pattern: Some(match command_prefix(cmd) {
                    Some(prefix) => format!("{prefix}*"),
                    None => cmd.trim().to_string(),
                }),
            },
            (ToolKind::Edit, Some(path)) => {
                let full = paths::resolve(&self.project, path);
                if paths::inside(&self.project, &full) && !is_protected(&self.project, &full) {
                    self.mode.set(Mode::AcceptEdits);
                    return;
                }
                Rule {
                    tool: call.name.to_lowercase(),
                    pattern: Some(paths::relative_to(&self.project, &full)),
                }
            }
            _ => Rule {
                tool: call.name.to_lowercase(),
                pattern: None,
            },
        };
        if let Ok(mut s) = self.session.lock()
            && !s.contains(&rule)
        {
            s.push(rule);
        }
    }
}

impl Approver for Policy {
    fn decide<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            match self.verdict(call) {
                Verdict::Allow => Decision::Allow,
                Verdict::Deny(why) => Decision::Deny(why),
                Verdict::Ask(why) => {
                    let request = self.request(call, why);
                    match self.prompter.approve(&request).await {
                        Answer::Once => Decision::Allow,
                        Answer::Session => {
                            self.allow_for_session(call);
                            Decision::Allow
                        }
                        Answer::No(reason) => Decision::Deny(reason),
                    }
                }
            }
        })
    }
}

/// Paths a change to which always asks: Betty's own settings (a model mustn't grant itself permissions) and git's
/// internals (hooks there run code).
fn is_protected(project: &Path, path: &Path) -> bool {
    let rel = paths::relative_to(project, path);
    let real = paths::real(path);
    rel.starts_with(".betty/")
        || rel == ".betty"
        || rel.starts_with(".git/")
        || rel == ".git"
        || paths::home().is_some_and(|h| real.starts_with(paths::real(&h.join(".config/betty"))))
}

/// The first two words of a simple command (`cargo test`), for a "yes for this session" rule. None for a command
/// that joins several, or hides others inside it.
fn command_prefix(cmd: &str) -> Option<String> {
    let cmd = cmd.trim();
    if split_parts(cmd).len() != 1 || cmd.contains("$(") || cmd.contains('`') || cmd.contains('>') {
        return None;
    }
    let words: Vec<&str> = cmd.split_whitespace().take(2).collect();
    match words.as_slice() {
        [one] => Some((*one).to_string()),
        [a, b] if !b.starts_with('-') => Some(format!("{a} {b}")),
        [a, _] => Some((*a).to_string()),
        _ => None,
    }
}

/// What a call will do, in a line, and anything worth looking at before saying yes.
fn describe(call: &ToolCall, kind: ToolKind, subject: Option<&str>) -> (String, Option<String>) {
    let args = &call.args;
    match (kind, call.name.as_str()) {
        (ToolKind::Execute, _) => (format!("run: {}", subject.unwrap_or("")), None),
        (ToolKind::Edit, "edit") => {
            let old = args::opt_text(args, "old_text").unwrap_or("");
            let new = args::opt_text(args, "new_text").unwrap_or("");
            let all = if args::opt_bool(args, "replace_all").unwrap_or(false) {
                " (every match)"
            } else {
                ""
            };
            (
                format!("edit {}{all}", subject.unwrap_or("")),
                Some(diff_lines(old, new, 40)),
            )
        }
        (ToolKind::Edit, "write") => {
            let content = args::opt_text(args, "content").unwrap_or("");
            let lines = content.lines().count();
            let head: Vec<String> = content.lines().take(20).map(|l| format!("+ {l}")).collect();
            let more = if lines > 20 {
                format!("\n  … {} more lines", lines - 20)
            } else {
                String::new()
            };
            (
                format!("write {} ({lines} lines)", subject.unwrap_or("")),
                Some(format!("{}{more}", head.join("\n"))),
            )
        }
        _ => {
            let text = match args {
                Value::Object(m) if m.is_empty() => String::new(),
                other => betty_core::tool::clip_middle(&other.to_string(), 400),
            };
            (format!("{} {text}", call.name).trim().to_string(), None)
        }
    }
}

/// The removed lines marked `-` and the added lines marked `+`, at most `max` lines.
fn diff_lines(old: &str, new: &str, max: usize) -> String {
    let mut out: Vec<String> = old.lines().map(|l| format!("- {l}")).collect();
    out.extend(new.lines().map(|l| format!("+ {l}")));
    if out.len() > max {
        let more = out.len() - max;
        out.truncate(max);
        out.push(format!("  … {more} more lines"));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_are_read_as_written() {
        assert_eq!(
            Rule::parse("Bash(cargo test*)").unwrap(),
            Rule {
                tool: "bash".into(),
                pattern: Some("cargo test*".into())
            }
        );
        assert_eq!(Rule::parse("edit").unwrap().pattern, None);
        assert!(Rule::parse("bash(oops").is_err());
        assert!(Rule::parse("(x)").is_err());
    }

    #[test]
    fn wildcards_match_runs_of_anything() {
        assert!(wildcard("cargo test*", "cargo test --all"));
        assert!(wildcard("src/**", "src/a/b.rs"));
        assert!(wildcard("*.md", "docs/x.md"));
        assert!(!wildcard("cargo test*", "cargo build"));
        assert!(wildcard("mcp__github__*", "mcp__github__create_issue"));
    }

    #[test]
    fn a_session_rule_takes_the_first_two_words_of_a_simple_command() {
        assert_eq!(command_prefix("cargo test --all").as_deref(), Some("cargo test"));
        assert_eq!(command_prefix("make").as_deref(), Some("make"));
        assert_eq!(command_prefix("ls -la").as_deref(), Some("ls"));
        assert_eq!(command_prefix("cargo test && rm -rf x"), None);
        assert_eq!(command_prefix("echo $(whoami)"), None);
    }

    #[test]
    fn modes_are_read_however_they_are_spelled() {
        assert_eq!(Mode::parse("accept-edits"), Some(Mode::AcceptEdits));
        assert_eq!(Mode::parse("Full Access"), Some(Mode::FullAccess));
        assert_eq!(Mode::parse("plan"), Some(Mode::Plan));
        assert_eq!(Mode::parse("sideways"), None);
    }
}
