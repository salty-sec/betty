//! `betty ask`: a session with a model, Betty's tools, the permission modes, the sandbox, hooks and MCP servers,
//! and the commands a person types between requests (`/mode`, `/compact`, `/rewind` and the rest).

use crate::{
    current_dir,
    front::{Incoming, Input, JsonPrompts, NoReviewer, TerminalPrompts, YesToAll},
    models::ModelArgs,
    show,
};
use base64::Engine;
use betty_core::{
    Agent, Cancel, EndReason, Event, Image, Limits, NoOneToAsk, Part, Questioner, SessionLog, Sink, Tool, ToolCtx,
    prompt::{PromptSources, assemble},
    session::load,
    time::utc_now,
};
use betty_mcp::{ServerConfig, connect_all};
use betty_tools::{
    Toolbox, ToolboxOptions,
    hooks::CommandHooks,
    permissions::{Mode, NoOneToApprove, Policy, Prompter},
    sandbox::{SandboxPolicy, Status},
    settings,
    skills::skill_folders,
    talk::PlanReviewer,
    toolbox,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::IsTerminal,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
};

pub struct AskArgs {
    pub model: ModelArgs,
    pub question: Option<String>,
    pub jsonl: bool,
    pub log_dir: Option<PathBuf>,
    pub no_log: bool,
    pub prompt_dir: Option<PathBuf>,
    pub mode: Option<String>,
    pub full_access: bool,
    pub no_tools: bool,
    pub no_sandbox: bool,
    pub yes: bool,
    pub resume: Option<String>,
}

/// Where session logs go when no folder is given: `$XDG_DATA_HOME/betty/sessions`, usually
/// `~/.local/share/betty/sessions`.
pub fn sessions_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| betty_tools::paths::home().map(|h| h.join(".local/share")))
        .map(|d| d.join("betty/sessions"))
}

/// The session log to carry on: a path, a session's id, or `last` (the newest session started in this folder).
fn find_session(which: &str, dir: Option<&Path>, cwd: &Path) -> Result<PathBuf, String> {
    let as_path = PathBuf::from(which);
    if as_path.is_file() {
        return Ok(as_path);
    }
    let Some(dir) = dir else {
        return Err(format!("there is no session log at {which}"));
    };
    if which != "last" {
        let p = dir.join(format!("{which}.jsonl"));
        return if p.is_file() {
            Ok(p)
        } else {
            Err(format!("there is no session {which:?} in {}", dir.display()))
        };
    }
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)
        .map_err(|_| format!("there are no saved sessions in {}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    logs.sort_by_key(|l| std::cmp::Reverse(l.0));
    let here = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for (_, p) in logs {
        if let Ok(saved) = load(&p)
            && saved
                .cwd
                .as_ref()
                .is_some_and(|c| std::fs::canonicalize(c).unwrap_or(c.clone()) == here)
            && !saved.messages.is_empty()
        {
            return Ok(p);
        }
    }
    Err(format!(
        "no saved session was started in {} (looked in {})",
        cwd.display(),
        dir.display()
    ))
}

/// Everything a running session holds besides the agent.
struct Session {
    agent: Agent,
    tools: Option<Toolbox>,
    sink: Arc<dyn Sink>,
    jsonl: bool,
    context: u64,
    log_path: Option<PathBuf>,
    mcp_tools: Vec<String>,
}

impl Session {
    /// Tell the person something in answer to a command.
    fn say(&self, text: &str) {
        if self.jsonl {
            self.sink.emit(Event::Notice {
                message: text.to_string(),
            });
        } else {
            eprintln!("{text}");
        }
    }
}

pub async fn ask(args: AskArgs) -> ExitCode {
    let client = match args.model.client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("betty: {e}");
            return ExitCode::from(2);
        }
    };
    let context = client.profile().context;
    let max_reply = client.profile().max_reply;
    let cwd = current_dir();
    let (date, stamp) = utc_now();
    let system = assemble(&PromptSources {
        folder: args.prompt_dir.clone(),
        cwd: cwd.clone(),
        date,
    });
    let sink: Arc<dyn Sink> = if args.jsonl {
        Arc::new(show::JsonLines)
    } else {
        Arc::new(show::Terminal::default())
    };
    let loaded = settings::load(&cwd);
    let mut notices = loaded.notices.clone();
    let s = &loaded.settings;

    let input = Input::start(args.jsonl);
    let tty = std::io::stdin().is_terminal();
    let terminal = Arc::new(TerminalPrompts { input: input.clone() });
    let json = Arc::new(JsonPrompts::new(input.clone(), sink.clone()));
    let prompter: Arc<dyn Prompter> = if args.yes {
        Arc::new(YesToAll)
    } else if args.jsonl {
        json.clone()
    } else if tty {
        terminal.clone()
    } else {
        Arc::new(NoOneToApprove)
    };
    let questioner: Arc<dyn Questioner> = if args.jsonl {
        json.clone()
    } else if tty {
        terminal.clone()
    } else {
        Arc::new(NoOneToAsk)
    };
    let reviewer: Arc<dyn PlanReviewer> = if args.jsonl {
        json.clone()
    } else if tty {
        terminal.clone()
    } else {
        Arc::new(NoReviewer)
    };

    let mode = if args.full_access {
        Mode::FullAccess
    } else if let Some(m) = &args.mode {
        match Mode::parse(m) {
            Some(m) => m,
            None => {
                eprintln!(
                    "betty: there is no mode called {m:?}; the modes are default, accept_edits, plan and full_access"
                );
                return ExitCode::from(2);
            }
        }
    } else {
        s.start_mode(&mut notices)
    };

    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    let mut kit = None;
    let mut mcp_tools = Vec::new();
    if !args.no_tools {
        let mut policy = SandboxPolicy::for_project(&cwd);
        for w in s.writable() {
            if !policy.writable.contains(&w) {
                policy.writable.push(w);
            }
        }
        policy.network = s.sandbox.network.unwrap_or(false);
        let k = toolbox(ToolboxOptions {
            project: cwd.clone(),
            sandbox: policy,
            sandbox_enabled: !args.no_sandbox && s.sandbox.enabled.unwrap_or(true),
            helper: std::env::current_exe().ok(),
            mode,
            questioner,
            plan_reviewer: reviewer,
            skill_folders: skill_folders(&cwd),
        });
        notices.extend(k.problems.iter().cloned());
        k.mode.set_sink(sink.clone());
        tools.extend(k.tools.iter().cloned());

        let servers: BTreeMap<String, ServerConfig> = s
            .mcp
            .servers
            .iter()
            .filter(|(_, d)| !d.disabled)
            .map(|(name, d)| {
                (
                    name.clone(),
                    ServerConfig {
                        command: d.command.clone(),
                        args: d.args.clone(),
                        env: d.env.clone(),
                        url: d.url.clone(),
                        headers: d.headers.clone(),
                    },
                )
            })
            .collect();
        if !servers.is_empty() {
            let connected = connect_all(&servers, &cwd).await;
            notices.extend(connected.notices);
            mcp_tools = connected.tools.iter().map(|t| t.spec().name).collect();
            tools.extend(connected.tools);
        }
        let mut rules_notices = Vec::new();
        let rules = s.rules(&mut rules_notices);
        notices.extend(rules_notices);
        let policy = Policy::new(k.mode.clone(), rules, &tools, &cwd, Some(k.sandbox.clone()), prompter)
            .ask_in_sandbox(s.permissions.sandboxed_commands.as_deref() == Some("ask"));
        let status = k.sandbox.start().await;
        notices.push(match status {
            Status::Ready { how } => format!("sandbox: {how}"),
            Status::Off => "sandbox: off (commands run with your own access)".into(),
            Status::Unavailable { why } => {
                format!("sandbox: it couldn't start, so every command will ask before it runs outside it. Why: {why}")
            }
            Status::Unchecked => "sandbox: not checked".into(),
        });
        kit = Some((k, policy));
    }

    let share = |v: Option<f64>, default: f64| match v {
        Some(x) if x <= 0.0 => None,
        Some(x) => Some(x.min(0.99)),
        None => Some(default),
    };
    let mut agent = Agent::new(Arc::new(client), system)
        .with_tools(tools)
        .with_ctx(ToolCtx {
            cwd: cwd.clone(),
            ..ToolCtx::default()
        })
        .with_sink(sink.clone())
        .with_limits(Limits {
            context_tokens: (context > 0).then_some(context),
            max_reply,
            trim_at: share(s.context.trim_at, 0.65),
            compact_at: share(s.context.compact_at, 0.8),
            ..Limits::default()
        });
    let toolbox = match kit {
        Some((k, policy)) => {
            agent = agent.with_approver(Arc::new(policy));
            let hooks = CommandHooks::new(s.hooks.clone(), cwd.clone(), stamp.clone(), sink.clone());
            notices.extend(hooks.problems());
            agent = agent.with_hooks(Arc::new(hooks));
            Some(k)
        }
        None => None,
    };

    // The session log: where the conversation is kept, so it can be carried on later.
    let log_dir = args.log_dir.clone().or_else(sessions_dir);
    let mut log_path = None;
    if let Some(which) = &args.resume {
        match find_session(which, log_dir.as_deref(), &cwd) {
            Ok(path) => match load(&path) {
                Ok(saved) => {
                    let n = saved.messages.len();
                    agent.restore(saved.messages);
                    if saved.skipped > 0 {
                        notices.push(format!(
                            "{} line(s) of the saved session couldn't be read",
                            saved.skipped
                        ));
                    }
                    notices.push(format!("carrying on the session in {} ({n} messages)", path.display()));
                    if !args.no_log
                        && let Ok(log) = SessionLog::open(&path)
                    {
                        agent = agent.with_log(log);
                        log_path = Some(path);
                    }
                }
                Err(e) => {
                    eprintln!("betty: couldn't read {}: {e}", path.display());
                    return ExitCode::from(2);
                }
            },
            Err(e) => {
                eprintln!("betty: {e}");
                return ExitCode::from(2);
            }
        }
    } else if !args.no_log
        && let Some(dir) = &log_dir
    {
        match SessionLog::create(dir, &stamp) {
            Ok(log) => {
                log_path = Some(log.path.clone());
                agent = agent.with_log(log);
            }
            Err(e) => notices.push(format!(
                "couldn't start a session log in {}: {e}; carrying on without one",
                dir.display()
            )),
        }
    }
    if log_path.is_none() {
        agent = agent.with_session_id(stamp.clone());
    }

    // Ctrl-C stops the turn that is running; a second Ctrl-C while it is stopping quits.
    let watched = input.current.clone();
    tokio::spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            let cancel = watched.lock().map(|c| c.clone()).unwrap_or_default();
            if cancel.is_cancelled() {
                std::process::exit(130);
            }
            cancel.cancel();
        }
    });

    let mut session = Session {
        agent,
        tools: toolbox,
        sink: sink.clone(),
        jsonl: args.jsonl,
        context,
        log_path,
        mcp_tools,
    };
    session.agent.announce();
    for n in &notices {
        sink.emit(Event::Notice { message: n.clone() });
    }

    let code = if let Some(question) = args.question {
        let parts = request_parts(&question, &cwd, &sink);
        let cancel = fresh_cancel(&input);
        exit_code(session.agent.turn_with(parts, &cancel).await)
    } else {
        conversation(&mut session, &input, tty && !args.jsonl).await
    };
    if let Some(k) = &session.tools {
        k.shell.jobs.stop_all();
    }
    code
}

fn fresh_cancel(input: &Input) -> Cancel {
    let cancel = Cancel::new();
    if let Ok(mut c) = input.current.lock() {
        *c = cancel.clone();
    }
    cancel
}

async fn conversation(session: &mut Session, input: &Input, prompt: bool) -> ExitCode {
    let mut last = ExitCode::SUCCESS;
    if prompt {
        eprintln!("[type a request, or /help for commands]");
    }
    loop {
        if prompt {
            eprint!("> ");
        }
        let Some(incoming) = input.next().await else {
            break;
        };
        let (text, images) = match incoming {
            Incoming::Text(t) => (t, Vec::new()),
            Incoming::Json(v) => {
                let kind = v.get("type").and_then(Value::as_str).unwrap_or("request");
                let text = v.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                if kind == "command" {
                    let text = if text.starts_with('/') {
                        text
                    } else {
                        format!("/{text}")
                    };
                    (text, Vec::new())
                } else if kind == "request" {
                    (text, json_images(&v, session.agent.cwd(), &session.sink))
                } else {
                    session.sink.emit(Event::Error {
                        message: format!("Betty doesn't understand a message of type {kind:?}"),
                    });
                    continue;
                }
            }
        };
        let trimmed = text.trim();
        if trimmed.is_empty() && images.is_empty() {
            continue;
        }
        if trimmed.starts_with('/') && images.is_empty() {
            match command(session, trimmed, input).await {
                Flow::Continue => continue,
                Flow::Quit => break,
            }
        }
        let mut parts = request_parts(trimmed, session.agent.cwd(), &session.sink);
        parts.extend(images.into_iter().map(Part::Image));
        let cancel = fresh_cancel(input);
        last = exit_code(session.agent.turn_with(parts, &cancel).await);
    }
    last
}

enum Flow {
    Continue,
    Quit,
}

const HELP: &str = "Commands:
  /mode [name]        show the permission mode, or change it (default, accept_edits, plan, full_access)
  /plan               switch to plan mode: look and plan, change nothing until you approve the plan
  /compact [focus]    replace the conversation with a summary now (optionally saying what to keep)
  /rewind [n]         list your requests, or go back to just before request n, putting files back too
                      (add --keep-files to leave the files as they are)
  /undo               go back to just before your last request, putting files back
  /effort [level]     show the effort levels, or change the level
  /todos              show the model's todo list
  /context            how full the context is
  /tools              the tools on offer
  /skills             the skills found
  /sandbox            the sandbox's state
  /jobs               commands running in the background
  /session            where this session is saved, and how to carry it on later
  /quit               end the session
Pictures: put @path/to/picture.png in a request to attach it.";

async fn command(session: &mut Session, line: &str, input: &Input) -> Flow {
    let (name, rest) = line[1..].split_once(char::is_whitespace).unwrap_or((&line[1..], ""));
    let rest = rest.trim();
    match name.to_lowercase().as_str() {
        "help" | "?" => session.say(HELP),
        "quit" | "exit" | "q" => return Flow::Quit,
        "mode" | "plan" => {
            let Some(k) = &session.tools else {
                session.say("There are no tools in this session (--no-tools), so there is no mode.");
                return Flow::Continue;
            };
            let want = if name == "plan" { "plan" } else { rest };
            if want.is_empty() {
                let m = k.mode.get();
                session.say(&format!("Mode: {} ({}).", m.name(), m.describe()));
            } else {
                match Mode::parse(want) {
                    Some(m) => {
                        k.mode.set(m);
                        if session.jsonl {
                            // The mode_changed event already says it.
                        } else {
                            session.say(&format!("Mode: {} ({}).", m.name(), m.describe()));
                        }
                    }
                    None => session.say("The modes are default, accept_edits, plan and full_access."),
                }
            }
        }
        "compact" => {
            let cancel = fresh_cancel(input);
            let focus = (!rest.is_empty()).then_some(rest);
            match session.agent.compact(&cancel, focus).await {
                Ok(true) => {}
                Ok(false) => session.say("Nothing was compacted."),
                Err(_) => {}
            }
        }
        "rewind" | "undo" => rewind(session, name, rest),
        "effort" => {
            let (levels, now) = session.agent.efforts();
            if rest.is_empty() {
                if levels.is_empty() {
                    session.say(
                        "This model's profile has no effort levels (an [effort] table in the profile adds them).",
                    );
                } else {
                    session.say(&format!(
                        "Effort levels: {}. In use: {}.",
                        levels.join(", "),
                        now.unwrap_or_else(|| "none".into())
                    ));
                }
            } else {
                let level = if rest == "none" { "" } else { rest };
                if let Err(e) = session.agent.set_effort(level) {
                    session.say(&format!("Couldn't change the effort: {e}."));
                }
            }
        }
        "todos" | "todo" => match &session.tools {
            Some(k) => session.say(&k.todo.render()),
            None => session.say("There are no tools in this session."),
        },
        "context" => {
            let used = session.agent.prompt_estimate();
            if session.context > 0 {
                session.say(&format!(
                    "About {used} of {} tokens in use ({:.0}%).",
                    session.context,
                    used as f64 * 100.0 / session.context as f64
                ));
            } else {
                session.say(&format!(
                    "About {used} tokens in use. The profile doesn't give the context size, so Betty can't say how full it is."
                ));
            }
        }
        "tools" => {
            let names = session.agent.tool_names();
            let mut text = format!("{} tools: {}", names.len(), names.join(", "));
            if !session.mcp_tools.is_empty() {
                text.push_str(&format!("\n(from MCP servers: {})", session.mcp_tools.join(", ")));
            }
            session.say(&text);
        }
        "skills" => match &session.tools {
            Some(k) if !k.skills.is_empty() => {
                let list: Vec<String> = k
                    .skills
                    .iter()
                    .map(|s| format!("  {}: {} ({})", s.name, s.description, s.dir.display()))
                    .collect();
                session.say(&format!("Skills:\n{}", list.join("\n")));
            }
            _ => session.say(
                "No skills found. Skills go in .betty/skills/<name>/SKILL.md or ~/.config/betty/skills/<name>/SKILL.md.",
            ),
        },
        "sandbox" => match &session.tools {
            Some(k) => {
                let p = k.sandbox.policy();
                let state = match k.sandbox.status() {
                    Status::Ready { how } => format!("on: {how}"),
                    Status::Off => "off: commands run with your own access".into(),
                    Status::Unavailable { why } => format!("wanted but unavailable: {why}"),
                    Status::Unchecked => "not checked yet".into(),
                };
                let writable: Vec<String> = p.writable.iter().map(|w| w.display().to_string()).collect();
                session.say(&format!(
                    "Sandbox {state}\nCommands may write in: {}\nNetwork: {}",
                    writable.join(", "),
                    if p.network { "allowed" } else { "none" }
                ));
            }
            None => session.say("There are no tools in this session."),
        },
        "jobs" => match &session.tools {
            Some(k) => {
                let jobs = k.shell.jobs.list();
                if jobs.is_empty() {
                    session.say("No background commands.");
                } else {
                    let list: Vec<String> = jobs
                        .iter()
                        .map(|(id, cmd, running)| {
                            format!("  {id}: {cmd} ({})", if *running { "running" } else { "finished" })
                        })
                        .collect();
                    session.say(&list.join("\n"));
                }
            }
            None => session.say("There are no tools in this session."),
        },
        "session" => match &session.log_path {
            Some(p) => session.say(&format!(
                "This session is saved in {}. Carry it on later with: betty ask --resume last (from this folder), \
                 or --resume {}",
                p.display(),
                p.file_stem().and_then(|s| s.to_str()).unwrap_or("")
            )),
            None => session.say("This session isn't being saved (--no-log)."),
        },
        other => session.say(&format!("There is no command /{other}. Type /help for the list.")),
    }
    Flow::Continue
}

fn rewind(session: &mut Session, name: &str, rest: &str) {
    let requests = session.agent.requests();
    if requests.is_empty() {
        session.say("There is no request to go back to.");
        return;
    }
    let keep_files = rest.contains("--keep-files");
    let number = rest.split_whitespace().find_map(|w| w.parse::<usize>().ok());
    let n = match (name, number) {
        ("undo", _) => requests.len(),
        (_, Some(n)) => n,
        (_, None) => {
            let list: Vec<String> = requests
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let short: String = r.chars().take(100).collect();
                    format!("  {}. {short}", i + 1)
                })
                .collect();
            session.say(&format!(
                "Your requests:\n{}\nType /rewind <number> to go back to just before one.",
                list.join("\n")
            ));
            return;
        }
    };
    match session.agent.rewind(n) {
        Err(e) => session.say(&format!("Couldn't go back: {e}.")),
        Ok(back) => {
            let mut text = String::new();
            if let Some(k) = &session.tools
                && !keep_files
            {
                let restored = k.files.checkpoints.restore_since(back.turn);
                let mut put_back = Vec::new();
                for r in &restored {
                    let shown = betty_tools::paths::relative_to(session.agent.cwd(), &r.path);
                    match &r.error {
                        Some(e) => text.push_str(&format!("Couldn't put back {shown}: {e}\n")),
                        None if r.removed => put_back.push(format!("{shown} (removed: it was new)")),
                        None => put_back.push(shown),
                    }
                }
                if put_back.is_empty() {
                    text.push_str("No files had been changed by Betty's file tools since then.\n");
                } else {
                    text.push_str(&format!("Files put back: {}.\n", put_back.join(", ")));
                }
                text.push_str(
                    "(Changes made by commands can't be put back; check with git if commands changed files.)\n",
                );
            }
            let request: String = back
                .request
                .iter()
                .filter_map(|p| match p {
                    Part::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            text.push_str(&format!("The request that was taken back:\n{request}"));
            session.say(&text);
        }
    }
}

/// A request's parts: its text, and a picture for each `@path` in it that names a picture file.
fn request_parts(text: &str, cwd: &Path, sink: &Arc<dyn Sink>) -> Vec<Part> {
    let mut parts = vec![Part::text(text)];
    for word in text.split_whitespace() {
        let Some(path) = word.strip_prefix('@') else {
            continue;
        };
        let path = path.trim_end_matches([',', '.', ';', ':', ')', '?', '!']);
        if path.is_empty() {
            continue;
        }
        let full = betty_tools::paths::resolve(cwd, path);
        if !full.is_file() {
            continue;
        }
        match picture(&full) {
            Ok(Some(image)) => parts.push(Part::Image(image)),
            Ok(None) => {}
            Err(e) => sink.emit(Event::Notice {
                message: format!("{path} wasn't attached: {e}"),
            }),
        }
    }
    parts
}

/// Pictures an app sent with a request: `images` as `{media_type, data}` objects, or `files` as paths.
fn json_images(v: &Value, cwd: &Path, sink: &Arc<dyn Sink>) -> Vec<Image> {
    let mut out = Vec::new();
    for i in v.get("images").and_then(Value::as_array).into_iter().flatten() {
        if let (Some(m), Some(d)) = (
            i.get("media_type").and_then(Value::as_str),
            i.get("data").and_then(Value::as_str),
        ) {
            out.push(Image {
                media_type: m.into(),
                data: d.into(),
            });
        }
    }
    for f in v.get("files").and_then(Value::as_array).into_iter().flatten() {
        if let Some(path) = f.as_str() {
            match picture(&betty_tools::paths::resolve(cwd, path)) {
                Ok(Some(image)) => out.push(image),
                Ok(None) => sink.emit(Event::Notice {
                    message: format!("{path} isn't a picture Betty can read (PNG, JPEG, GIF, WebP)"),
                }),
                Err(e) => sink.emit(Event::Notice {
                    message: format!("{path} wasn't attached: {e}"),
                }),
            }
        }
    }
    out
}

/// The file as a picture, if it is one (by its first bytes).
fn picture(path: &Path) -> Result<Option<Image>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let media = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        return Ok(None);
    };
    if bytes.len() > 5 * 1024 * 1024 {
        return Err(format!("it is {} MB; the most is 5 MB", bytes.len() / (1024 * 1024)));
    }
    Ok(Some(Image {
        media_type: media.into(),
        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

pub fn exit_code(r: Result<EndReason, betty_core::ModelError>) -> ExitCode {
    match r {
        Ok(EndReason::Done | EndReason::Length) => ExitCode::SUCCESS,
        Ok(EndReason::MaxSteps) => ExitCode::from(3),
        Ok(EndReason::Cancelled) => ExitCode::from(130),
        Ok(EndReason::Error) | Err(_) => ExitCode::FAILURE,
    }
}

/// `betty mcp`: serve Betty's own tools to an MCP client over standard input and output.
pub async fn serve_mcp(no_sandbox: bool) -> ExitCode {
    let cwd = current_dir();
    let loaded = settings::load(&cwd);
    let s = &loaded.settings;
    let mut policy = SandboxPolicy::for_project(&cwd);
    policy.writable.extend(s.writable());
    policy.network = s.sandbox.network.unwrap_or(false);
    let k = toolbox(ToolboxOptions {
        project: cwd.clone(),
        sandbox: policy,
        sandbox_enabled: !no_sandbox && s.sandbox.enabled.unwrap_or(true),
        helper: std::env::current_exe().ok(),
        mode: Mode::Default,
        questioner: Arc::new(NoOneToAsk),
        plan_reviewer: Arc::new(NoReviewer),
        skill_folders: Vec::new(),
    });
    match k.sandbox.start().await {
        Status::Unavailable { why } => {
            eprintln!("betty mcp: the sandbox couldn't start ({why}); commands run outside it")
        }
        Status::Ready { how } => eprintln!("betty mcp: sandbox: {how}"),
        _ => {}
    }
    // Questions and plan mode belong to a conversation with a person; an MCP client has its own.
    let served: Vec<Arc<dyn Tool>> = k
        .tools
        .iter()
        .filter(|t| !matches!(t.spec().name.as_str(), "ask_user" | "exit_plan_mode"))
        .cloned()
        .collect();
    let ctx = ToolCtx {
        cwd,
        ..ToolCtx::default()
    };
    let result = betty_mcp::server::serve(
        served,
        ctx,
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await;
    k.shell.jobs.stop_all();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("betty mcp: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Join a command's words into one line for the shell, quoting each word that needs it, so
/// `betty sandbox -- bash -c 'echo a; echo b'` runs as typed.
fn shell_join(words: &[String]) -> String {
    words
        .iter()
        .map(|w| {
            let plain = !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
            if plain {
                w.clone()
            } else {
                format!("'{}'", w.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `betty sandbox`: check the sandbox and say what it allows, or run a command inside it.
pub async fn sandbox(command: Vec<String>) -> ExitCode {
    let cwd = current_dir();
    let loaded = settings::load(&cwd);
    let s = &loaded.settings;
    let mut policy = SandboxPolicy::for_project(&cwd);
    policy.writable.extend(s.writable());
    policy.network = s.sandbox.network.unwrap_or(false);
    let sb = betty_tools::sandbox::Sandbox::new(policy.clone(), std::env::current_exe().ok(), true);
    let status = sb.start().await;
    let writable: Vec<String> = policy.writable.iter().map(|w| w.display().to_string()).collect();
    match &status {
        Status::Ready { how } => eprintln!("The sandbox works: {how}."),
        Status::Unavailable { why } => eprintln!("The sandbox can't start here: {why}."),
        _ => {}
    }
    eprintln!(
        "Commands may write in: {}\nNetwork: {}",
        writable.join(", "),
        if policy.network { "allowed" } else { "none" }
    );
    if command.is_empty() {
        return if matches!(status, Status::Ready { .. }) {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    if !matches!(status, Status::Ready { .. }) {
        eprintln!("The command wasn't run, because it would have run outside the sandbox.");
        return ExitCode::FAILURE;
    }
    let script = shell_join(&command);
    match sb.command(&script, &cwd).status().await {
        Ok(st) => ExitCode::from(st.code().unwrap_or(1).clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("betty: couldn't run it: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shell_join;

    #[test]
    fn words_are_quoted_for_the_shell_only_when_needed() {
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(shell_join(&w(&["touch", "/etc/x"])), "touch /etc/x");
        assert_eq!(
            shell_join(&w(&["bash", "-c", "echo a; echo b"])),
            "bash -c 'echo a; echo b'"
        );
        assert_eq!(shell_join(&w(&["echo", "it's"])), "echo 'it'\\''s'");
    }
}
