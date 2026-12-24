//! Permission modes and rules: what runs at once, what asks first, and what is refused.
//!
//! The [`Policy`] is an approver (see `betty_core::Approver`). The loop asks it about every tool call twice over: for
//! every call, [`refuses`](Approver::refuses) applies the person's deny rules, which hold for tools that only look
//! too; for a call that changes something, [`decide`](Approver::decide) decides from the mode, the person's rules,
//! and what the call does. When it can't decide, it asks the person through a [`Prompter`], offering to allow the
//! call once, to allow calls like it for the rest of the session, or to refuse it with a reason the model is told.
//!
//! The order `decide` goes in:
//!
//! 1. A **deny** rule that matches refuses the call, in every mode, full access included.
//! 2. **Full access** allows everything else.
//! 3. **Plan mode** allows only looking: tools that read, commands that only look ([`crate::readonly`]), questions,
//!    and leaving plan mode. Everything else is refused, and the model is told to finish its plan first.
//! 4. A change to Betty's own settings or skills, or to git's internals, asks, whatever the rules say.
//! 5. An **ask** rule that matches asks.
//! 6. An **allow** rule that matches (from the settings, or allowed for the session) allows.
//! 7. Otherwise it goes by what the call does: a command that only looks runs; any other command runs without
//!    asking when it will run inside a working sandbox (the sandbox is the guard), and asks when it won't; with
//!    `sandboxed_commands = "ask"`, every command asks; a change to a file inside the project runs in the
//!    accept-edits mode and asks in the default mode; a change outside the project always asks; a git command that
//!    changes the repository asks, unless it only adds and commits on a branch of the session's own in the
//!    accept-edits mode; anything else asks.

use crate::{
    args, git_tool,
    mcp_servers::is_keys_file,
    paths,
    readonly::{hides_commands, only_looks, redirects_to_file, split_parts, words},
    sandbox::{Sandbox, Status},
    settings,
};
use betty_core::{Approver, BoxFuture, Decision, Event, Sink, Tool, ToolCall, ToolKind};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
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

    /// How much the mode lets through without asking: plan least, then default, accept-edits, and full access
    /// most. Settings use it to take a project's mode only when it is no looser than the person's own.
    pub fn looseness(self) -> u8 {
        match self {
            Mode::Plan => 0,
            Mode::Default => 1,
            Mode::AcceptEdits => 2,
            Mode::FullAccess => 3,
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

/// A "yes for the session". These match literally: a `*` in an approved command is just a `*`.
#[derive(Clone, Debug, PartialEq)]
enum SessionRule {
    /// Commands whose first words are these (`cargo test`), compared word by word.
    Prefix { tool: String, words: Vec<String> },
    /// This command, exactly as it was approved.
    Exact { tool: String, command: String },
    /// Changes to this file (its path relative to the project, or in full outside it).
    Path { tool: String, path: String },
    /// Every call to the tool.
    Tool { tool: String },
}

impl SessionRule {
    /// The rule written the way the settings write rules, for showing to the person.
    fn shown(&self) -> Rule {
        let (tool, pattern) = match self {
            SessionRule::Prefix { tool, words } => (tool, Some(format!("{}*", words.join(" ")))),
            SessionRule::Exact { tool, command } => (tool, Some(command.clone())),
            SessionRule::Path { tool, path } => (tool, Some(path.clone())),
            SessionRule::Tool { tool } => (tool, None),
        };
        Rule {
            tool: tool.clone(),
            pattern,
        }
    }

    /// The rule covers one part of a command (a prefix rule only; the others don't cover parts).
    fn covers_part(&self, name: &str, part: &str) -> bool {
        match self {
            SessionRule::Prefix { tool, words: prefix } => {
                *tool == name.to_lowercase() && !redirects_to_file(part) && words(part).starts_with(prefix)
            }
            _ => false,
        }
    }
}

/// Programs whose next word can be any code at all (`python3 -c ...`, `bash script.sh`), or which run the command
/// that follows them. "Yes for the session" to one of these remembers only the exact command.
const RUNS_ANYTHING: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "csh",
    "tcsh",
    "python",
    "python2",
    "python3",
    "pypy",
    "pypy3",
    "node",
    "nodejs",
    "deno",
    "bun",
    "perl",
    "ruby",
    "php",
    "lua",
    "luajit",
    "tclsh",
    "Rscript",
    "pwsh",
    "osascript",
    "awk",
    "gawk",
    "mawk",
    "env",
    "sudo",
    "doas",
    "su",
    "xargs",
    "exec",
    "eval",
    "command",
    "builtin",
    "nohup",
    "time",
    "timeout",
    "nice",
    "ionice",
    "stdbuf",
    "setsid",
    "watch",
    "find",
    "parallel",
    "ssh",
];

/// Words that may come before the program in a part of a command without being the program: shell keywords, and
/// programs that run the command after them.
const NOT_THE_PROGRAM: &[&str] = &[
    "!", "{", "}", "(", "if", "then", "else", "elif", "do", "while", "until", "time", "exec", "command", "builtin",
    "nohup", "env", "sudo", "doas", "nice", "stdbuf", "setsid",
];

/// The permission policy for one session.
pub struct Policy {
    mode: Arc<ModeCell>,
    rules: Rules,
    session: Mutex<Vec<SessionRule>>,
    tools: HashMap<String, Arc<dyn Tool>>,
    project: PathBuf,
    sandbox: Option<Arc<Sandbox>>,
    prompter: Arc<dyn Prompter>,
    /// Ask before every command, even one that will run inside the sandbox or only looks.
    ask_in_sandbox: bool,
    /// The session works in a worktree of its own, on a branch made for it.
    own_branch: bool,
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
            own_branch: false,
        }
    }

    /// The session works in a worktree of its own, on a branch made for it, so committing there changes nothing of
    /// the person's: in the accept-edits mode it goes ahead without asking.
    pub fn own_branch(mut self, own: bool) -> Self {
        self.own_branch = own;
        self
    }

    /// Ask before every command, even one that will run inside the sandbox or only looks
    /// (`sandboxed_commands = "ask"`). An allow rule still allows.
    pub fn ask_in_sandbox(mut self, ask: bool) -> Self {
        self.ask_in_sandbox = ask;
        self
    }

    /// The rules allowed for this session so far, written the way the settings write rules. They match literally,
    /// apart from the `*` that ends a rule for commands starting with the same words.
    pub fn session_rules(&self) -> Vec<Rule> {
        self.session
            .lock()
            .map(|s| s.iter().map(SessionRule::shown).collect())
            .unwrap_or_default()
    }

    fn kind_and_subject(&self, call: &ToolCall) -> (ToolKind, Option<String>) {
        let tool = self.tools.get(&call.name);
        let kind = tool.map_or(ToolKind::Other, |t| t.kind());
        (kind, tool.and_then(|t| t.subject(&call.args)))
    }

    /// What allow rules match against: each part of a command as written, or a file's path relative to the project
    /// (in full outside it).
    fn subject_parts(&self, kind: ToolKind, subject: Option<&str>) -> Vec<String> {
        match (kind, subject) {
            (ToolKind::Execute | ToolKind::Repository, Some(cmd)) => split_parts(cmd),
            (ToolKind::Edit | ToolKind::Read, Some(path)) => {
                vec![paths::relative_to(&self.project, &paths::resolve(&self.project, path))]
            }
            (_, Some(s)) => vec![s.to_string()],
            (_, None) => Vec::new(),
        }
    }

    /// What deny and ask rules match against, which is more than allow rules do, so that a refusal is hard to slip
    /// past. For a command: the whole of it; each part as written, without its quotes, and with leading settings,
    /// keywords and wrappers such as `env` and `sudo` taken off; and each piece of it split at every `|`, `;`, `&`,
    /// bracket and new line, quoted or not. For a file: its path relative to the project, in full, with symbolic
    /// links followed, and starting with `~` when it is in the home folder.
    fn loose_subjects(&self, kind: ToolKind, subject: Option<&str>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut add = |s: String| {
            let s = s.trim().to_string();
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        };
        match (kind, subject) {
            (ToolKind::Execute | ToolKind::Repository, Some(cmd)) => {
                add(cmd.to_string());
                let pieces = cmd
                    .split(['|', ';', '&', '\n', '(', ')', '`', '{', '}'])
                    .map(str::to_string);
                for part in split_parts(cmd).into_iter().chain(pieces) {
                    add(part.clone());
                    add(part.replace(['\'', '"', '\\'], ""));
                    add(program_and_arguments(&part));
                }
            }
            (ToolKind::Edit | ToolKind::Read, Some(path)) => {
                let full = paths::resolve(&self.project, path);
                let real = paths::real(&full);
                add(paths::relative_to(&self.project, &full));
                for p in [&full, &real] {
                    add(p.display().to_string());
                    if let Some(home) = paths::home()
                        && let Ok(rest) = p.strip_prefix(&home)
                    {
                        add(format!("~/{}", rest.display()));
                    }
                }
            }
            (_, Some(s)) => add(s.to_string()),
            (_, None) => {}
        }
        out
    }

    /// The first rule in `rules` that matches the call, against the loose subjects. A rule about git commands
    /// written for `bash` (`bash(git push*)`) holds for the `git` tool too: these are deny and ask rules, and the
    /// person meant the command, whichever tool runs it.
    fn matching(&self, rules: &[Rule], call: &ToolCall, subjects: &[String]) -> Option<Rule> {
        let git = self
            .tools
            .get(&call.name)
            .is_some_and(|t| t.kind() == ToolKind::Repository);
        rules
            .iter()
            .find(|r| {
                if subjects.is_empty() {
                    r.matches(&call.name, None)
                } else {
                    subjects.iter().any(|s| {
                        r.matches(&call.name, Some(s))
                            || (git && r.pattern.is_some() && r.matches("bash", Some(s)))
                            // `git(push*)` says as much as `git(git push*)`.
                            || (git && s.strip_prefix("git ").is_some_and(|s| r.matches(&call.name, Some(s))))
                    })
                }
            })
            .cloned()
    }

    /// The refusal a deny rule makes, if one matches.
    fn refusal(&self, call: &ToolCall) -> Option<String> {
        let (kind, subject) = self.kind_and_subject(call);
        if matches!(kind, ToolKind::Read | ToolKind::Edit)
            && let Some(path) = subject.as_deref()
            && is_keys_file(&paths::resolve(&self.project, path))
        {
            return Some("it holds the user's keys".into());
        }
        let subjects = self.loose_subjects(kind, subject.as_deref());
        self.matching(&self.rules.deny, call, &subjects)
            .map(|rule| format!("a rule in the user's settings refuses it ({rule})"))
    }

    /// The command, or the change, is covered by the allow rules and the session's rules.
    fn allowed_by_rules(&self, call: &ToolCall, kind: ToolKind, subject: Option<&str>) -> bool {
        let session = self.session.lock().map(|s| s.clone()).unwrap_or_default();
        let name = call.name.to_lowercase();
        let exact = session.iter().any(|r| match r {
            SessionRule::Tool { tool } => *tool == name,
            SessionRule::Exact { tool, command } => *tool == name && subject.is_some_and(|s| s.trim() == command),
            SessionRule::Path { tool, path } => {
                *tool == name
                    && matches!(kind, ToolKind::Edit | ToolKind::Read)
                    && subject
                        .is_some_and(|s| paths::relative_to(&self.project, &paths::resolve(&self.project, s)) == *path)
            }
            SessionRule::Prefix { .. } => false,
        });
        if exact {
            return true;
        }
        // A rule on a command must match every part (`cargo test && rm -rf x` is two commands), and can't cover a
        // command that hides others inside it or is written in a way the split can't follow.
        if matches!(kind, ToolKind::Execute | ToolKind::Repository) && subject.is_some_and(hides_commands) {
            return false;
        }
        let parts = self.subject_parts(kind, subject);
        if parts.is_empty() {
            return self.rules.allow.iter().any(|r| r.matches(&call.name, None));
        }
        parts.iter().all(|p| {
            let short = p.strip_prefix("git ").filter(|_| kind == ToolKind::Repository);
            self.rules
                .allow
                .iter()
                .any(|r| r.matches(&call.name, Some(p)) || short.is_some_and(|s| r.matches(&call.name, Some(s))))
                || (session.iter().any(|r| r.covers_part(&call.name, p))
                    // Yes to `git commit` isn't yes to `git commit --amend`.
                    && (kind != ToolKind::Repository || git_tool::session_prefix(p).is_some()))
        })
    }

    fn verdict(&self, call: &ToolCall) -> Verdict {
        if let Some(why) = self.refusal(call) {
            return Verdict::Deny(why);
        }
        let (kind, subject) = self.kind_and_subject(call);
        let mode = self.mode.get();
        if mode == Mode::FullAccess {
            return Verdict::Allow;
        }
        if mode == Mode::Plan {
            let command_looks =
                matches!(kind, ToolKind::Execute | ToolKind::Repository) && subject.as_deref().is_some_and(only_looks);
            if command_looks && self.ask_in_sandbox {
                return Verdict::Ask("your settings ask first for every command".into());
            }
            return if matches!(kind, ToolKind::Talk | ToolKind::Read | ToolKind::Isolated) || command_looks {
                Verdict::Allow
            } else {
                Verdict::Deny(PLAN_REFUSAL.into())
            };
        }
        // Betty's own settings and skills, and git's internals, always ask: a rule mustn't let a model grant itself
        // permissions or plant code that runs later.
        if self.protected_change(call) {
            return Verdict::Ask("it changes Betty's or git's own settings, which always asks".into());
        }
        let subjects = self.loose_subjects(kind, subject.as_deref());
        if let Some(rule) = self.matching(&self.rules.ask, call, &subjects) {
            return Verdict::Ask(format!("your settings ask first for {rule}"));
        }
        if self.allowed_by_rules(call, kind, subject.as_deref()) {
            return Verdict::Allow;
        }
        match kind {
            // Work inside a throwaway machine changes nothing of the person's, like a sandboxed command.
            ToolKind::Talk | ToolKind::Read | ToolKind::Isolated => Verdict::Allow,
            ToolKind::Execute => {
                if self.ask_in_sandbox {
                    return Verdict::Ask("your settings ask first for every command".into());
                }
                if subject.as_deref().is_some_and(only_looks) {
                    return Verdict::Allow;
                }
                match &self.sandbox {
                    Some(sb) if sb.active() => Verdict::Allow,
                    Some(sb) => match sb.status() {
                        Status::Unavailable { why } => {
                            Verdict::Ask(format!("the sandbox doesn't fully work here ({why})"))
                        }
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
                if !paths::inside(&self.project, &path) {
                    return Verdict::Ask("it changes a file outside the project".into());
                }
                if mode == Mode::AcceptEdits {
                    Verdict::Allow
                } else {
                    Verdict::Ask("it changes a file".into())
                }
            }
            ToolKind::Repository => {
                let command = subject.as_deref().unwrap_or("");
                if self.ask_in_sandbox {
                    Verdict::Ask("your settings ask first for every command".into())
                } else if only_looks(command)
                    || (self.own_branch && mode == Mode::AcceptEdits && git_tool::only_saves(command))
                {
                    Verdict::Allow
                } else {
                    Verdict::Ask(git_tool::why_ask(command))
                }
            }
            ToolKind::Network => Verdict::Ask("it reaches out to the network".into()),
            ToolKind::Other => Verdict::Ask("it may change something".into()),
        }
    }

    /// What "yes for the session" to this call would remember. None when it would switch the accept-edits mode on
    /// instead (a change to a file in the project).
    fn session_rule(&self, call: &ToolCall) -> Option<SessionRule> {
        let (kind, subject) = self.kind_and_subject(call);
        let tool = call.name.to_lowercase();
        Some(match (kind, subject.as_deref()) {
            (ToolKind::Execute, Some(cmd)) => match command_prefix(cmd) {
                Some(words) => SessionRule::Prefix { tool, words },
                None => SessionRule::Exact {
                    tool,
                    command: cmd.trim().to_string(),
                },
            },
            (ToolKind::Repository, Some(cmd)) => match git_tool::session_prefix(cmd) {
                Some(words) => SessionRule::Prefix { tool, words },
                None => SessionRule::Exact {
                    tool,
                    command: cmd.trim().to_string(),
                },
            },
            (ToolKind::Edit, Some(path)) => {
                let full = paths::resolve(&self.project, path);
                if paths::inside(&self.project, &full) && !is_protected(&self.project, &full) {
                    return None;
                }
                SessionRule::Path {
                    tool,
                    path: paths::relative_to(&self.project, &full),
                }
            }
            _ => SessionRule::Tool { tool },
        })
    }

    fn request(&self, call: &ToolCall, why: String) -> ApprovalRequest {
        let (kind, subject) = self.kind_and_subject(call);
        let (summary, detail) = describe(call, kind, subject.as_deref());
        let session = match self.session_rule(call) {
            _ if self.protected_change(call) => {
                "allow only this change (changes to Betty's or git's own settings ask every time)".into()
            }
            None => "allow changes to files in the project for the rest of this session (the accept-edits mode)".into(),
            Some(SessionRule::Prefix { words, .. }) => format!(
                "allow commands starting with `{}` for the rest of this session",
                words.join(" ")
            ),
            Some(SessionRule::Exact { .. }) => "allow this exact command again for the rest of this session".into(),
            Some(SessionRule::Path { path, .. }) => format!("allow changes to {path} for the rest of this session"),
            Some(SessionRule::Tool { tool }) => format!("allow {tool} for the rest of this session"),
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

    /// The call changes a file that always asks ([`is_protected`]).
    fn protected_change(&self, call: &ToolCall) -> bool {
        let (kind, subject) = self.kind_and_subject(call);
        kind == ToolKind::Edit
            && subject.is_some_and(|path| is_protected(&self.project, &paths::resolve(&self.project, &path)))
    }

    /// Remember a "yes for this session". A change to a file that always asks isn't remembered.
    fn allow_for_session(&self, call: &ToolCall) {
        if self.protected_change(call) {
            return;
        }
        let Some(rule) = self.session_rule(call) else {
            self.mode.set(Mode::AcceptEdits);
            return;
        };
        if let Ok(mut s) = self.session.lock()
            && !s.contains(&rule)
        {
            s.push(rule);
        }
    }
}

/// The same call with the file it was found to lead to in place of the path the model wrote. None when that file's
/// name can't be written in a call.
fn on_target(call: &ToolCall, target: &Path) -> Option<ToolCall> {
    let mut call = call.clone();
    let path = target.to_str()?.to_string();
    call.args.as_object_mut()?.insert("path".into(), path.into());
    Some(call)
}

impl Approver for Policy {
    fn decide<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Decision> {
        self.decide_on(call, None)
    }

    /// A change is judged by the file it was found to lead to, `target`, which is the only one the tool will change.
    /// Judging the path in the arguments isn't enough: a command running in the background can make a folder on the
    /// way into a link to somewhere else at any moment, while the person is reading the question, say. The path as
    /// written is judged as well, for the rules that name it, and the stricter answer holds.
    fn decide_on<'a>(&'a self, call: &'a ToolCall, target: Option<&'a Path>) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            let (judged, verdict) = match target.map(|t| on_target(call, t)) {
                None => (call.clone(), self.verdict(call)),
                Some(None) => return Decision::Deny("the file's name isn't valid text".into()),
                Some(Some(real)) => {
                    let verdict = match (self.verdict(&real), self.verdict(call)) {
                        (Verdict::Deny(why), _) | (_, Verdict::Deny(why)) => Verdict::Deny(why),
                        (Verdict::Ask(why), _) | (_, Verdict::Ask(why)) => Verdict::Ask(why),
                        _ => Verdict::Allow,
                    };
                    (real, verdict)
                }
            };
            match verdict {
                Verdict::Allow => Decision::Allow,
                Verdict::Deny(why) => Decision::Deny(why),
                Verdict::Ask(why) => {
                    let request = self.request(call, why);
                    match self.prompter.approve(&request).await {
                        Answer::Once => Decision::Allow,
                        Answer::Session => {
                            self.allow_for_session(&judged);
                            Decision::Allow
                        }
                        Answer::No(reason) => Decision::Deny(reason),
                    }
                }
            }
        })
    }

    /// The person's deny rules hold for every call, the ones to tools that only look included (`read(.env)`,
    /// `mcp__files__*`). Nothing else is refused here: what the mode allows is for [`decide`](Approver::decide),
    /// which only hears about calls that change something.
    fn refuses(&self, call: &ToolCall) -> Option<String> {
        self.refusal(call)
    }
}

/// One part of a command as the shell would run it: the words without their quotes, with leading `NAME=value`
/// settings, shell keywords and wrappers (`env`, `sudo`, `command` and the like, with their options) taken off, and
/// the program named without its folder. `sudo -E /bin/rm -rf x` becomes `rm -rf x`.
fn program_and_arguments(part: &str) -> String {
    let all = words(part);
    let mut w = all.as_slice();
    let mut after_wrapper = false;
    while let Some(first) = w.first() {
        let setting = first
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if setting || NOT_THE_PROGRAM.contains(&first.as_str()) {
            after_wrapper = true;
            w = &w[1..];
        } else if after_wrapper && first.starts_with('-') {
            w = &w[1..];
        } else {
            break;
        }
    }
    let Some((program, rest)) = w.split_first() else {
        return String::new();
    };
    let program = program.rsplit('/').next().unwrap_or(program);
    std::iter::once(program)
        .chain(rest.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Paths a change to which always asks, whatever the rules say: Betty's own settings and skills (a model mustn't
/// grant itself permissions or instructions), and git's internals (hooks there run code). That is any path with a
/// `.git`, `.betty` or `.claude` folder in it (inside the project, counted from the project's folder), and anything
/// in the folder the user's settings are in.
fn is_protected(project: &Path, path: &Path) -> bool {
    const NAMES: &[&str] = &[".git", ".betty", ".claude"];
    let has_named = |p: &Path| {
        p.components()
            .any(|c| matches!(c, Component::Normal(n) if NAMES.iter().any(|name| n == *name)))
    };
    let real = paths::real(path);
    let real_project = paths::real(project);
    let within_real = real.strip_prefix(&real_project).unwrap_or(&real);
    let within = path.strip_prefix(project).unwrap_or(path);
    if has_named(within_real) || has_named(within) {
        return true;
    }
    // The project's model profiles: in a trusted project, a profile there can name a server command to run.
    let first_is_profiles =
        |p: &Path| matches!(p.components().next(), Some(Component::Normal(n)) if n.eq_ignore_ascii_case("profiles"));
    if (real.starts_with(&real_project) && first_is_profiles(within_real))
        || (path.starts_with(project) && first_is_profiles(within))
    {
        return true;
    }
    let config_dirs = settings::user_settings_path()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .into_iter()
        .chain(paths::home().map(|h| h.join(".config/betty")));
    config_dirs
        .into_iter()
        .any(|dir| real.starts_with(paths::real(&dir)) || path.starts_with(&dir))
}

/// The first two words of a simple command (`cargo test`), for a "yes for this session" rule that covers the
/// commands starting with them. None, so that only the exact command is remembered, for a command that joins
/// several, hides others inside it or redirects; one of a single word; one whose second word isn't a subcommand
/// (an option, a path or a pattern, as in `rm -f x` or `rm *.o`); and one whose program runs whatever comes next
/// (`python3 -c ...`, `bash x.sh`, `sudo ...`).
fn command_prefix(cmd: &str) -> Option<Vec<String>> {
    let cmd = cmd.trim();
    if split_parts(cmd).len() != 1 || hides_commands(cmd) || cmd.contains('>') || cmd.contains('<') {
        return None;
    }
    let all = words(cmd);
    let [first, second, ..] = all.as_slice() else {
        return None;
    };
    let program = first.rsplit('/').next().unwrap_or(first);
    let interpreter = RUNS_ANYTHING.contains(&program)
        || ["python", "pypy", "ruby", "perl", "php", "node", "lua"]
            .iter()
            .any(|p| program.starts_with(p));
    let subcommand = second.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && second.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c));
    let plain_program = !first.is_empty() && !first.contains(['=', '*', '?', '[']);
    (plain_program && subcommand && !interpreter).then(|| vec![first.clone(), second.clone()])
}

/// What a call will do, in a line, and anything worth looking at before saying yes.
fn describe(call: &ToolCall, kind: ToolKind, subject: Option<&str>) -> (String, Option<String>) {
    let args = &call.args;
    match (kind, call.name.as_str()) {
        // Python's code is what runs; show it, so nobody approves code they can't see.
        (ToolKind::Execute, "python") => {
            let code = args::opt_text(args, "code").unwrap_or("");
            let lines: Vec<&str> = code.lines().collect();
            let mut shown = lines
                .iter()
                .take(30)
                .map(|l| format!("  {l}"))
                .collect::<Vec<_>>()
                .join("\n");
            if lines.len() > 30 {
                shown.push_str(&format!("\n  … {} more lines", lines.len() - 30));
            }
            (format!("run Python ({} lines)", lines.len()), Some(shown))
        }
        (ToolKind::Execute | ToolKind::Repository, _) => (format!("run: {}", subject.unwrap_or("")), None),
        (ToolKind::Network, "vm_internet") => {
            let on = args::opt_bool(args, "on").unwrap_or(false);
            let name = args::opt_text(args, "name").unwrap_or("");
            if on {
                (
                    format!("switch the internet on for the VM {name}"),
                    Some(
                        "  The VM can then reach the internet, and services on this computer and its local network."
                            .into(),
                    ),
                )
            } else {
                (format!("switch the internet off for the VM {name}"), None)
            }
        }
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
        let prefix = |c: &str| command_prefix(c).map(|w| w.join(" "));
        assert_eq!(prefix("cargo test --all").as_deref(), Some("cargo test"));
        assert_eq!(prefix("npm run build").as_deref(), Some("npm run"));
        // Only the exact command for anything else.
        for c in [
            "make",
            "ls -la",
            "rm *.o",
            "rm -f x",
            "cargo test && rm -rf x",
            "echo $(whoami)",
            "python3 -c 'print(1)'",
            "python3.12 x.py",
            "bash build.sh",
            "sudo make install",
            "FOO=1 make all",
            "cargo test \\'; evil",
            "make all > log",
        ] {
            assert_eq!(prefix(c), None, "{c:?}");
        }
    }

    #[test]
    fn modes_are_read_however_they_are_spelled() {
        assert_eq!(Mode::parse("accept-edits"), Some(Mode::AcceptEdits));
        assert_eq!(Mode::parse("Full Access"), Some(Mode::FullAccess));
        assert_eq!(Mode::parse("plan"), Some(Mode::Plan));
        assert_eq!(Mode::parse("sideways"), None);
    }

    // ---- The policy, with stand-in tools ----

    use betty_core::{ToolCtx, ToolOutput, ToolSpec};
    use serde_json::json;

    struct Fake {
        name: &'static str,
        kind: ToolKind,
    }

    impl Tool for Fake {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: String::new(),
                parameters: json!({}),
            }
        }
        fn changes_things(&self) -> bool {
            self.kind != ToolKind::Read
        }
        fn kind(&self) -> ToolKind {
            self.kind
        }
        fn subject(&self, args: &Value) -> Option<String> {
            args.get("command")
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .map(str::to_string)
        }
        fn call<'a>(&'a self, _args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
            Box::pin(async { ToolOutput::ok("") })
        }
    }

    /// Answers every request with the same answer, and counts them.
    struct Answers(Answer, Mutex<usize>);

    impl Prompter for Answers {
        fn approve<'a>(&'a self, _request: &'a ApprovalRequest) -> BoxFuture<'a, Answer> {
            *self.1.lock().unwrap() += 1;
            let a = self.0.clone();
            Box::pin(async move { a })
        }
    }

    fn project() -> PathBuf {
        let d = std::env::temp_dir().join(format!("betty-permissions-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn policy(mode: Mode, rules: &Rules, answer: Answer) -> (Policy, Arc<Answers>) {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(Fake {
                name: "bash",
                kind: ToolKind::Execute,
            }),
            Arc::new(Fake {
                name: "read",
                kind: ToolKind::Read,
            }),
            Arc::new(Fake {
                name: "edit",
                kind: ToolKind::Edit,
            }),
            Arc::new(Fake {
                name: "mcp__x__list",
                kind: ToolKind::Read,
            }),
        ];
        let answers = Arc::new(Answers(answer, Mutex::new(0)));
        let p = Policy::new(
            ModeCell::new(mode, None),
            rules.clone(),
            &tools,
            &project(),
            None,
            answers.clone(),
        );
        (p, answers)
    }

    fn rules(allow: &[&str], deny: &[&str]) -> Rules {
        Rules {
            allow: allow.iter().map(|r| Rule::parse(r).unwrap()).collect(),
            ask: Vec::new(),
            deny: deny.iter().map(|r| Rule::parse(r).unwrap()).collect(),
        }
    }

    fn bash(cmd: &str) -> ToolCall {
        ToolCall::new("c", "bash", json!({ "command": cmd }))
    }

    fn on(name: &str, path: &str) -> ToolCall {
        ToolCall::new("c", name, json!({ "path": path }))
    }

    fn no() -> Answer {
        Answer::No("no".into())
    }

    async fn allowed(p: &Policy, call: &ToolCall) -> bool {
        p.decide(call).await == Decision::Allow
    }

    #[test]
    fn deny_rules_refuse_tools_that_only_look() {
        let (p, _) = policy(Mode::Plan, &rules(&[], &["read(.env)", "mcp__x__*"]), no());
        let why = p.refuses(&on("read", ".env")).expect("the deny rule must refuse it");
        assert!(why.contains("read(.env)"), "{why}");
        assert!(p.refuses(&on("read", "./sub/../.env")).is_some());
        assert!(
            p.refuses(&on("read", &project().join(".env").display().to_string()))
                .is_some()
        );
        assert!(p.refuses(&on("read", "src/main.rs")).is_none());
        let why = p.refuses(&ToolCall::new("c", "mcp__x__list", json!({}))).unwrap();
        assert!(why.contains("mcp__x__*"), "{why}");
        // A tool the policy has never heard of is still matched by its name.
        assert!(p.refuses(&ToolCall::new("c", "mcp__x__other", json!({}))).is_some());
        assert!(p.refuses(&ToolCall::new("c", "mcp__y__list", json!({}))).is_none());
        // Nothing but a deny rule refuses here, whatever the mode.
        assert!(p.refuses(&bash("rm -rf build")).is_none());
    }

    #[tokio::test]
    async fn deny_rules_on_commands_are_hard_to_slip_past() {
        let (p, _) = policy(Mode::FullAccess, &rules(&[], &["bash(rm *)"]), no());
        for c in [
            "rm -rf x",
            "ls && rm x",
            "echo \\'; rm -rf ~; echo \\'",
            "echo 'a; rm -rf ~'",
            "FOO=1 rm x",
            "sudo -E rm x",
            "env rm x",
            "/bin/rm x",
            "\"rm\" x",
            "(rm x)",
            "if true; then rm x; fi",
            "echo $(rm x)",
        ] {
            assert!(p.refuses(&bash(c)).is_some(), "{c:?} must be refused");
            assert!(matches!(p.decide(&bash(c)).await, Decision::Deny(_)), "{c:?}");
        }
        assert!(allowed(&p, &bash("grep -rn TODO src")).await);
    }

    #[tokio::test]
    async fn allow_rules_dont_stretch_over_escaped_quotes() {
        let (p, asked) = policy(Mode::Default, &rules(&["bash(cargo test*)"], &[]), no());
        assert!(allowed(&p, &bash("cargo test --all")).await);
        assert!(!allowed(&p, &bash("cargo test \\'; touch evil; \\'")).await);
        assert!(!allowed(&p, &bash("cargo test 'unclosed")).await);
        assert!(!allowed(&p, &bash("cargo test <(evil)")).await);
        assert_eq!(*asked.1.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn the_file_of_keys_is_never_read_or_changed() {
        let (p, asked) = policy(Mode::FullAccess, &rules(&["read(*)", "edit(*)"], &[]), Answer::Session);
        let Some(keys) = crate::mcp_servers::keys_path() else {
            return;
        };
        let roundabout = keys.with_file_name("skills/../keys.toml");
        for path in [&keys, &roundabout] {
            for tool in ["read", "edit"] {
                let why = p.refuses(&on(tool, &path.display().to_string()));
                assert!(why.is_some_and(|w| w.contains("keys")), "{tool} {}", path.display());
            }
        }
        assert!(
            p.refuses(&on("read", &keys.with_file_name("settings.toml").display().to_string()))
                .is_none()
        );
        assert_eq!(*asked.1.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn protected_paths_ask_whatever_the_allow_rules_say() {
        let (p, asked) = policy(Mode::AcceptEdits, &rules(&["edit(*)", "edit"], &[]), no());
        assert!(allowed(&p, &on("edit", "src/a.rs")).await);
        for path in [
            ".betty/settings.toml",
            ".git/hooks/pre-commit",
            "vendor/sub/.git/hooks/pre-commit",
            ".claude/skills/x/SKILL.md",
            "~/.claude/skills/x/SKILL.md",
        ] {
            assert!(!allowed(&p, &on("edit", path)).await, "{path} must ask");
        }
        assert_eq!(*asked.1.lock().unwrap(), 5);
        let (p, asked) = policy(Mode::Default, &Rules::default(), Answer::Session);
        assert!(allowed(&p, &on("edit", ".git/hooks/pre-commit")).await);
        assert!(allowed(&p, &on("edit", ".git/hooks/pre-commit")).await);
        assert_eq!(*asked.1.lock().unwrap(), 2, "a yes for the session isn't kept for them");
        assert!(p.session_rules().is_empty());
        assert_eq!(p.mode.get(), Mode::Default);
        if let Some(settings) = settings::user_settings_path() {
            assert!(is_protected(&project(), &settings));
            assert!(is_protected(&project(), &settings.with_file_name("skills/x/SKILL.md")));
        }
        assert!(!is_protected(&project(), &project().join("src/git/x.rs")));

        // Plan mode still refuses them without asking.
        let (p, asked) = policy(Mode::Plan, &rules(&["edit(*)"], &[]), no());
        assert!(matches!(p.decide(&on("edit", ".git/hooks/x")).await, Decision::Deny(why) if why.contains("plan")));
        assert_eq!(*asked.1.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn yes_for_the_session_remembers_exactly_what_was_approved() {
        let (p, _) = policy(Mode::Default, &Rules::default(), Answer::Session);
        for c in [
            "rm *.o",
            "make && make install",
            "python3 -c 'print(1)'",
            "cargo test --all",
        ] {
            assert!(allowed(&p, &bash(c)).await);
        }
        let (p2, asked) = policy(Mode::Default, &Rules::default(), no());
        *p2.session.lock().unwrap() = p.session.lock().unwrap().clone();
        // The same commands again, and commands starting with an approved subcommand.
        for c in [
            "rm *.o",
            "make && make install",
            "python3 -c 'print(1)'",
            "cargo test",
            "cargo test -p x",
        ] {
            assert!(allowed(&p2, &bash(c)).await, "{c:?} was approved");
        }
        // Not anything the approved text could be stretched over.
        for c in [
            "rm -rf ~ x.o",
            "make",
            "make install",
            "python3 evil.py",
            "cargo testx",
            "cargo test > ~/.bashrc",
            "cargo test $(evil)",
        ] {
            assert!(!allowed(&p2, &bash(c)).await, "{c:?} wasn't approved");
        }
        assert_eq!(*asked.1.lock().unwrap(), 7);
        assert!(p.session_rules().iter().any(|r| r.to_string() == "bash(rm *.o)"));
        assert!(p.session_rules().iter().any(|r| r.to_string() == "bash(cargo test*)"));

        // A file outside the project is remembered by its exact path, `*` and all.
        let (p, _) = policy(Mode::Default, &Rules::default(), Answer::Session);
        assert!(allowed(&p, &on("edit", "/tmp/betty-a*.txt")).await);
        let (p2, _) = policy(Mode::Default, &Rules::default(), no());
        *p2.session.lock().unwrap() = p.session.lock().unwrap().clone();
        assert!(allowed(&p2, &on("edit", "/tmp/betty-a*.txt")).await);
        assert!(!allowed(&p2, &on("edit", "/tmp/betty-abc.txt")).await);
    }

    #[tokio::test]
    async fn ask_for_every_command_means_every_command() {
        let (p, asked) = policy(Mode::Default, &rules(&["bash(make*)"], &[]), no());
        let p = p.ask_in_sandbox(true);
        assert!(!allowed(&p, &bash("ls -la")).await);
        assert!(allowed(&p, &bash("make all")).await, "an allow rule still allows");
        assert_eq!(*asked.1.lock().unwrap(), 1);
        let (p, asked) = policy(Mode::Plan, &Rules::default(), no());
        let p = p.ask_in_sandbox(true);
        assert!(!allowed(&p, &bash("ls -la")).await);
        assert_eq!(*asked.1.lock().unwrap(), 1);
    }

    #[test]
    fn a_part_is_read_as_the_shell_would_run_it() {
        assert_eq!(program_and_arguments("sudo -E /bin/rm -rf x"), "rm -rf x");
        assert_eq!(program_and_arguments("FOO=1 'rm' \"x y\""), "rm x y");
        assert_eq!(program_and_arguments("cargo test"), "cargo test");
    }
}
