//! `betty ask`: a session with a model, Betty's tools, the permission modes, the sandbox, hooks and MCP servers,
//! and the commands a person types between requests (`/mode`, `/compact`, `/rewind` and the rest).

use crate::{
    abilities::{Abilities, Options as AbilityOptions},
    current_dir,
    front::{Incoming, Input, JsonPrompts, NoReviewer, TerminalPrompts, YesToAll},
    models::ModelArgs,
    show,
};
use betty_core::{
    Agent, Cancel, EndReason, Event, HookList, Hooks, Image, Limits, Mail, NoOneToAsk, Part, Questioner, Rewound,
    ServerState, SessionLog, Sink, Told, Tool, ToolCall, ToolCtx,
    prompt::{PromptSources, assemble},
    session::load,
    time::utc_now,
};
use betty_mcp::{McpClient, ServerConfig, connect_all};
use betty_models::{Client, told};
use betty_tools::{
    GitOption, Toolbox, ToolboxOptions,
    git::Git,
    hooks::CommandHooks,
    mcp_servers::Servers,
    permissions::{Mode, NoOneToApprove, Policy, Prompter},
    rewind::{FollowedHooks, FollowedSink, Rewind, follow},
    sandbox::{SandboxPolicy, Status},
    settings,
    skills::skill_folders,
    talk::PlanReviewer,
    toolbox,
    worktrees::{self, Worktree},
};
use serde_json::Value;
use std::io::Write as _;
use std::{
    collections::BTreeMap,
    io::IsTerminal,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};
use tokio::sync::Notify;

pub struct AskArgs {
    pub model: ModelArgs,
    pub question: Option<String>,
    pub jsonl: bool,
    pub log_dir: Option<PathBuf>,
    pub no_log: bool,
    pub prompt_dir: Option<PathBuf>,
    /// An app's own lines, added to the end of the system prompt.
    pub append_prompt: Vec<String>,
    /// Settings files given on the command line, added to the person's own.
    pub settings: Vec<PathBuf>,
    pub mode: Option<String>,
    pub full_access: bool,
    pub no_tools: bool,
    pub no_sandbox: bool,
    pub yes: bool,
    pub resume: Option<String>,
    /// Work in a worktree: the one with this name, or a new one.
    pub worktree: Option<Option<String>>,
    /// Start the model's server if it isn't running, and leave it running.
    pub start_server: bool,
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
    abilities: Option<Abilities>,
    mcp_clients: Vec<Arc<McpClient>>,
    client: Arc<Client>,
    sink: Arc<dyn Sink>,
    jsonl: bool,
    context: u64,
    log_path: Option<PathBuf>,
    mcp_tools: Vec<String>,
    /// The goal being worked towards, set with `/goal` (see [`work_towards_goal`]).
    goal: Option<String>,
    /// The worktree the session works in, when it has one of its own.
    worktree: Option<Worktree>,
    /// What each request changed in the files.
    rewind: Option<Arc<Rewind>>,
    /// The last rewind and the turn count then, for `/redo`: it can be taken back until something else is asked.
    undone: Option<(Rewound, u32)>,
    /// Set when the person asked to quit (a second Ctrl-C, or SIGTERM or SIGHUP): the session ends cleanly.
    quit: Arc<Quit>,
}

/// The request to end the session, from a signal.
#[derive(Default)]
struct Quit {
    asked: AtomicBool,
    notify: Notify,
}

impl Quit {
    fn ask(&self) {
        self.asked.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
        self.notify.notify_one();
    }
    fn asked(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }
}

impl Session {
    /// Tell the person something in answer to a command.
    fn say(&self, text: &str) {
        if self.jsonl {
            self.sink.emit(Event::Notice {
                message: text.to_string(),
            });
        } else {
            // A closed terminal (after SIGHUP) mustn't stop the cleanup with a panic, so write errors are ignored.
            let _ = writeln!(std::io::stderr(), "{text}");
        }
    }
}

pub async fn ask(args: AskArgs) -> ExitCode {
    let client = match args.model.client(args.start_server) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("betty: {e}");
            return ExitCode::from(2);
        }
    };
    let mut app = None;
    let sink: Arc<dyn Sink> = if args.jsonl {
        let lines = Arc::new(show::JsonLines::default());
        app = Some(lines.clone());
        lines
    } else {
        Arc::new(show::Terminal::default())
    };
    let notice_sink = sink.clone();
    let client = Arc::new(client.with_notices(Arc::new(move |state, message: String| {
        notice_sink.emit(Event::Server { state, message })
    })));
    let context = client.profile().context;
    let max_reply = client.profile().max_reply;
    let (date, stamp) = utc_now();

    // The log being carried on, if one is. Found before the folder, because it may name a worktree.
    let log_dir = args.log_dir.clone().or_else(sessions_dir);
    let resume_path = match &args.resume {
        Some(which) => match find_session(which, log_dir.as_deref(), &current_dir()) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("betty: {e}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    let mut early = Vec::new();
    let place = match place(&args.worktree, resume_path.as_deref(), &mut early).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("betty: {e}");
            return ExitCode::from(2);
        }
    };
    let cwd = current_dir();
    let mut system = assemble(&PromptSources {
        folder: args.prompt_dir.clone(),
        cwd: cwd.clone(),
        date,
    });
    if args.jsonl {
        system.push_str("\n\n");
        system.push_str(&told::explained());
    }
    for lines in args.append_prompt.iter().map(|l| l.trim()).filter(|l| !l.is_empty()) {
        system.push_str("\n\n");
        system.push_str(lines);
    }
    if let Some(w) = &place.worktree {
        system.push_str("\n\n");
        system.push_str(&in_a_worktree(w));
    }
    // A worktree's settings, trust and notes are those of the person's folder that it was made from.
    let mut loaded = settings::load(&place.home);
    for file in &args.settings {
        settings::add_given(&mut loaded, file);
    }
    let mut notices = early;
    notices.extend(loaded.notices.iter().cloned());
    let s = &loaded.settings;
    // The model server's key is Betty's, not the commands': keep it out of their environment.
    betty_tools::sandbox::hide_variables(&[client.profile().api_key_env.clone()]);
    if let Some(why) = client.profile().server_blocked() {
        notices.push(why);
    }
    if let Some(keeper) = client.server()
        && let Err(e) = keeper.start_if_auto().await
    {
        sink.emit(Event::Server {
            state: ServerState::Failed,
            message: format!("The model server couldn't be started: {e}"),
        });
    }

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

    // A new session's log: where the conversation is kept, so it can be carried on later. Its file is made before the
    // tools, because the notebook and the record of changes are kept beside it under the same name, and the name is
    // only this session's once the file is there. (Another session may have started in the same second.)
    let mut new_log = None;
    if !args.no_log
        && resume_path.is_none()
        && let Some(dir) = &log_dir
    {
        match SessionLog::create(dir, &stamp) {
            Ok(log) => new_log = Some(log),
            Err(e) => notices.push(format!(
                "couldn't start a session log in {}: {e}; carrying on without one",
                dir.display()
            )),
        }
    }
    let id = new_log.as_ref().map_or(stamp, |log| log.id.clone());
    let saved_in = match &new_log {
        Some(log) => Some(log.path.clone()),
        None => resume_path.clone().filter(|_| !args.no_log),
    };

    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    let mut kit = None;
    let mut mcp_tools = Vec::new();
    let mut mcp_clients = Vec::new();
    let mut abilities: Option<Abilities> = None;
    if !args.no_tools {
        let mut policy = SandboxPolicy::for_project(&cwd);
        for w in s.writable() {
            if !policy.writable.contains(&w) {
                policy.writable.push(w);
            }
        }
        policy.network = s.sandbox.network.unwrap_or(false);
        policy.localhost = s.sandbox.localhost.unwrap_or(true);
        let k = toolbox(ToolboxOptions {
            project: cwd.clone(),
            sandbox: policy,
            sandbox_enabled: !args.no_sandbox && s.sandbox.enabled.unwrap_or(true),
            helper: std::env::current_exe().ok(),
            mode,
            questioner,
            plan_reviewer: reviewer,
            skill_folders: skill_folders(&place.home),
            git: (betty_tools::git::installed() && !s.tools.disabled.iter().any(|d| d == "git")).then_some(GitOption {
                known: place.repository.clone(),
            }),
        });
        notices.extend(k.problems.iter().cloned());
        k.mode.set_sink(sink.clone());
        tools.extend(k.tools.iter().cloned());

        let a = Abilities::build(AbilityOptions {
            project: &cwd,
            notes: &place.home,
            settings: s,
            trusted: loaded.project_trusted,
            sandbox: k.sandbox.clone(),
            notebook_file: saved_in.as_ref().map(|p| p.with_extension("notebook.md")),
            sink: sink.clone(),
        });
        notices.extend(a.notices.iter().cloned());
        tools.extend(a.tools.iter().cloned());
        if let Some(opening) = &a.opening {
            system.push_str("\n\n");
            system.push_str(opening);
        }
        abilities = Some(a);

        let mut servers: BTreeMap<String, ServerConfig> = BTreeMap::new();
        for (name, d) in s.mcp.servers.iter().filter(|(_, d)| !d.disabled) {
            match Servers::of_the_person().and_then(|keys| keys.with_keys(name, d)) {
                Ok(d) => {
                    servers.insert(name.clone(), crate::mcp::config(d));
                }
                Err(e) => notices.push(format!("MCP server {name} was left out: {e}")),
            }
        }
        if !servers.is_empty() {
            let connected = connect_all(&servers, &cwd).await;
            notices.extend(connected.notices);
            mcp_tools = connected.tools.iter().map(|t| t.spec().name).collect();
            tools.extend(connected.tools);
            mcp_clients = connected.clients;
        }
        let mut rules_notices = Vec::new();
        let rules = s.rules(&mut rules_notices);
        notices.extend(rules_notices);
        let policy = Policy::new(k.mode.clone(), rules, &tools, &cwd, Some(k.sandbox.clone()), prompter)
            .ask_in_sandbox(s.permissions.sandboxed_commands.as_deref() == Some("ask"))
            .own_branch(place.worktree.is_some());
        let status = k.sandbox.start().await;
        notices.push(match status {
            Status::Ready { how } => format!("sandbox: {how}"),
            Status::Off => "sandbox: off (commands run with your own access)".into(),
            Status::Unavailable { why } => {
                format!("sandbox: it doesn't fully work here, so every command will ask before it runs. Why: {why}")
            }
            Status::Unchecked => "sandbox: not checked".into(),
        });
        kit = Some((k, policy));
    }

    // Follow what the tools change, so that a rewind can put it back.
    let mut rewind = None;
    if kit.is_some()
        && s.rewind.files != Some(false)
        && let Some(data) = betty_tools::git::data_dir()
    {
        match Rewind::new(&cwd, &data, saved_in.as_ref().map(|p| p.with_extension("changes"))) {
            Ok(r) => rewind = Some(r),
            Err(e) => notices.push(format!(
                "no copies of files are kept, so /rewind can't put them back: {e}"
            )),
        }
    }
    let look_only: Vec<String> = tools
        .iter()
        .filter(|t| !t.changes_things())
        .map(|t| t.spec().name)
        .collect();
    let mut heard = sink.clone();
    if let Some(r) = &rewind {
        tools = follow(r, tools);
        heard = Arc::new(FollowedSink {
            sink: sink.clone(),
            rewind: r.clone(),
        });
    }

    let share = |v: Option<f64>, default: f64| match v {
        Some(x) if x <= 0.0 => None,
        Some(x) => Some(x.min(0.99)),
        None => Some(default),
    };
    let mut agent = Agent::new(client.clone(), system)
        .with_tools(tools)
        .with_ctx(ToolCtx {
            cwd: cwd.clone(),
            ..ToolCtx::default()
        })
        .with_sink(heard)
        .with_worktree(place.worktree.as_ref().map(|w| betty_core::Worktree {
            name: w.name.clone(),
            branch: w.branch.clone(),
            of: w.of.display().to_string(),
            from: w.from.clone(),
        }))
        .with_limits(Limits {
            context_tokens: (context > 0).then_some(context),
            max_reply,
            trim_at: share(s.context.trim_at, 0.65),
            compact_at: share(s.context.compact_at, 0.8),
            ..Limits::default()
        });
    if args.jsonl {
        agent = agent.with_mail(Arc::new(FromApp {
            input: input.clone(),
            cwd: cwd.clone(),
            sink: sink.clone(),
        }));
    }
    let toolbox = match kit {
        Some((k, policy)) => {
            agent = agent.with_approver(Arc::new(policy));
            let hooks = CommandHooks::new(s.hooks.clone(), cwd.clone(), id.clone(), sink.clone());
            notices.extend(hooks.problems());
            // The person's own hooks first, then the checks and the notebook.
            let mut list = HookList::default();
            list.push(Arc::new(hooks));
            for h in abilities.iter().flat_map(|a| a.hooks.iter()) {
                list.push(h.clone() as Arc<dyn Hooks>);
            }
            let mut all: Arc<dyn Hooks> = Arc::new(list);
            if let Some(r) = &rewind {
                all = Arc::new(FollowedHooks {
                    hooks: all,
                    rewind: r.clone(),
                    own: !s.hooks.is_empty(),
                    look_only,
                });
            }
            agent = agent.with_hooks(all);
            Some(k)
        }
        None => None,
    };

    let mut log_path = None;
    if let Some(path) = resume_path {
        {
            match load(&path) {
                Ok(saved) => {
                    let n = saved.messages.len();
                    agent.restore(saved.messages);
                    if let Some(r) = &rewind {
                        r.carried_on(&agent.request_turns());
                    }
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
            }
        }
    } else if let Some(log) = new_log {
        log_path = Some(log.path.clone());
        agent = agent.with_log(log);
    }
    if log_path.is_none() {
        agent = agent.with_session_id(id);
    }

    // Ctrl-C stops the turn that is running; a second Ctrl-C while it is stopping ends the session, cleanly, so
    // background commands, the browser and VMs are stopped; a third leaves at once. SIGTERM and SIGHUP (the
    // terminal closing) end the session cleanly too, and so does an app that is gone: nobody sees what happens any
    // more, and nobody could stop it.
    let quit = Arc::new(Quit::default());
    let watched = input.current.clone();
    let q = quit.clone();
    let jobs = toolbox.as_ref().map(|k| k.shell.clone());
    tokio::spawn(async move {
        let presses = AtomicU32::new(0);
        while tokio::signal::ctrl_c().await.is_ok() {
            let cancel = watched.lock().map(|c| c.clone()).unwrap_or_default();
            if !cancel.is_cancelled() {
                cancel.cancel();
                continue;
            }
            if presses.fetch_add(1, Ordering::SeqCst) == 0 {
                q.ask();
            } else {
                if let Some(shell) = &jobs {
                    shell.jobs.stop_all();
                }
                std::process::exit(130);
            }
        }
    });
    #[cfg(unix)]
    for kind in [
        tokio::signal::unix::SignalKind::terminate(),
        tokio::signal::unix::SignalKind::hangup(),
    ] {
        if let Ok(mut signal) = tokio::signal::unix::signal(kind) {
            let watched = input.current.clone();
            let q = quit.clone();
            let jobs = toolbox.as_ref().map(|k| k.shell.clone());
            tokio::spawn(async move {
                // The first ends the session cleanly; a second, while that cleanup runs, leaves at once.
                let mut first = true;
                while signal.recv().await.is_some() {
                    if first {
                        first = false;
                        if let Ok(c) = watched.lock() {
                            c.cancel();
                        }
                        q.ask();
                    } else {
                        if let Some(shell) = &jobs {
                            shell.jobs.stop_all();
                        }
                        std::process::exit(143);
                    }
                }
            });
        }
    }

    if let Some(app) = app {
        let watched = input.current.clone();
        let q = quit.clone();
        tokio::spawn(async move {
            // Again and again: a turn may be just about to start.
            loop {
                app.nobody_reads().await;
                if let Ok(c) = watched.lock() {
                    c.cancel();
                }
                q.ask();
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });
    }

    let mut session = Session {
        agent,
        tools: toolbox,
        abilities,
        mcp_clients,
        client,
        sink: sink.clone(),
        jsonl: args.jsonl,
        context,
        log_path,
        mcp_tools,
        goal: None,
        worktree: place.worktree,
        rewind,
        undone: None,
        quit,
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
    end_session(&session).await;
    code
}

/// Stop everything the session started: background commands, the interpreter, the browser, VMs, MCP servers, and
/// the model server if Betty started it and it isn't to be kept running.
async fn end_session(session: &Session) {
    if let Some(k) = &session.tools {
        k.shell.jobs.stop_all_and_wait().await;
    }
    if let Some(a) = &session.abilities {
        a.shutdown().await;
    }
    for c in &session.mcp_clients {
        c.close().await;
    }
    if let Some(keeper) = session.client.server()
        && let Some(Err(e)) = keeper.shutdown().await
    {
        let _ = writeln!(std::io::stderr(), "betty: couldn't stop the model server: {e}");
    }
    if let Some(r) = &session.rewind {
        r.end();
    }
    if let Some(w) = &session.worktree {
        // Out of it first, since it may go.
        let _ = std::env::set_current_dir(&w.of);
        if worktrees::tidy(w).await {
            session.say(&format!(
                "The worktree {} was removed: there is nothing in it that isn't in {}.",
                w.name,
                w.of.display()
            ));
        } else if w.path.exists() {
            session.say(&format!(
                "The work is in {}, on the branch {}. To bring it into your folder: betty worktree bring {}. To delete \
                 it: betty worktree discard {}.",
                w.path.display(),
                w.branch,
                w.name,
                w.name
            ));
        }
    }
}

/// Where a session works.
struct Place {
    /// Its own worktree, when it has one.
    worktree: Option<Worktree>,
    /// The folder whose settings, trust, skills and notes hold: the working folder, or for a worktree, the person's
    /// folder that it was made from.
    home: PathBuf,
    /// The repository that is there as the session begins.
    repository: Option<PathBuf>,
}

/// Go to the folder the session works in: a worktree when one is asked for, or when the session being carried on had
/// one, and the current folder otherwise.
async fn place(
    asked: &Option<Option<String>>,
    resume: Option<&Path>,
    notices: &mut Vec<String>,
) -> Result<Place, String> {
    let here = current_dir();
    let saved = resume.and_then(|p| load(p).ok()).and_then(|s| s.worktree);
    let opened = match (asked, saved) {
        (Some(name), saved) => {
            let name = name.clone().or(saved.map(|w| w.name));
            Some(worktrees::open(&here, name.as_deref()).await?)
        }
        (None, Some(w)) if worktrees::holding(&here).is_none() => {
            match worktrees::open(Path::new(&w.of), Some(&w.name)).await {
                Ok(o) => Some(o),
                Err(e) => {
                    notices.push(format!(
                        "this session had a worktree of its own, {}, which can't be opened ({e}); it goes on in {}",
                        w.name,
                        here.display()
                    ));
                    None
                }
            }
        }
        _ => None,
    };
    if let Some(o) = &opened {
        std::env::set_current_dir(&o.folder).map_err(|e| format!("couldn't go to {}: {e}", o.folder.display()))?;
        let w = &o.worktree;
        let mut text = format!(
            "working in the worktree {} on the branch {}: {}",
            w.name,
            w.branch,
            w.path.display()
        );
        if o.new {
            if o.copied > 0 {
                text.push_str(&format!(
                    "; {} file(s) named in .worktreeinclude were copied there",
                    o.copied
                ));
            }
            if o.left > 0 {
                text.push_str(&format!(
                    "; {} file(s) in {} aren't committed, so they aren't in it",
                    o.left,
                    w.of.display()
                ));
            }
        }
        notices.push(text);
    }
    let cwd = current_dir();
    let worktree = match opened {
        Some(o) => Some(o.worktree),
        None => worktrees::holding(&cwd),
    };
    let home = worktree.as_ref().map_or_else(
        || cwd.clone(),
        |w| {
            let below = betty_tools::paths::real(&cwd);
            w.of.join(
                below
                    .strip_prefix(betty_tools::paths::real(&w.path))
                    .unwrap_or(Path::new("")),
            )
        },
    );
    Ok(Place {
        repository: Git::find(&cwd).await.ok().flatten().map(|r| r.common),
        worktree,
        home,
    })
}

/// What a model that works in a worktree is told about it.
fn in_a_worktree(w: &Worktree) -> String {
    let from = w
        .from
        .as_deref()
        .map(|b| format!(" from the branch {b}"))
        .unwrap_or_default();
    format!(
        "The working folder is a git worktree made for this work{from}, on a branch of its own, {}. The user's own folder \
         is {}: leave that one alone. Commit your work here as you finish parts of it, so that the user can take it over. \
         Files that git ignores (installed dependencies, build output, .env files) may be missing here.",
        w.branch,
        w.of.display()
    )
}

/// What an app sends for the model while it works (`{"type": "message", ...}`), for the turn that is running.
struct FromApp {
    input: Arc<Input>,
    cwd: PathBuf,
    sink: Arc<dyn Sink>,
}

impl Mail for FromApp {
    fn take(&self) -> Vec<Told> {
        let messages = self.input.messages().into_iter();
        messages
            .map(|v| {
                let text = v.get("text").and_then(Value::as_str).unwrap_or("").trim();
                let mut content = request_parts(text, &self.cwd, &self.sink);
                content.extend(json_images(&v, &self.cwd, &self.sink).into_iter().map(Part::Image));
                Told {
                    id: v.get("id").and_then(Value::as_str).map(String::from),
                    content,
                }
            })
            .filter(|t| t.content.len() > 1 || t.content != [Part::text("")])
            .collect()
    }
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
        if session.quit.asked() {
            break;
        }
        let incoming = tokio::select! {
            i = input.next() => i,
            _ = session.quit.notify.notified() => None,
        };
        let Some(incoming) = incoming else {
            break;
        };
        // A slash command comes typed as a line, or from an app as a `command`; an app's `request` is always words
        // for the model, even when it starts with a slash ("/etc/hosts is wrong").
        let mut may_be_command = true;
        let (text, images) = match incoming {
            Incoming::Text(t) => (t, Vec::new()),
            // Sent for the model while it worked, but the turn ended before they could be read: they start the next.
            Incoming::Messages(messages) => {
                may_be_command = false;
                let (cwd, mut texts, mut images) = (session.agent.cwd().to_path_buf(), Vec::new(), Vec::new());
                for v in &messages {
                    let text = v.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                    session.sink.emit(Event::MessageRead {
                        id: v.get("id").and_then(Value::as_str).map(String::from),
                        text: text.clone(),
                        while_working: false,
                    });
                    images.extend(json_images(v, &cwd, &session.sink));
                    if !text.is_empty() {
                        texts.push(text);
                    }
                }
                (texts.join("\n\n"), images)
            }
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
                    may_be_command = false;
                    (text, json_images(&v, session.agent.cwd(), &session.sink))
                } else {
                    session.sink.emit(Event::Error {
                        message: format!("Betty doesn't understand a message of type {kind:?}"),
                        unreachable: false,
                    });
                    continue;
                }
            }
        };
        let trimmed = text.trim();
        if trimmed.is_empty() && images.is_empty() {
            continue;
        }
        if may_be_command && trimmed.starts_with('/') && images.is_empty() {
            match command(session, trimmed, input).await {
                Flow::Continue => continue,
                Flow::Quit => break,
            }
        }
        let mut parts = request_parts(trimmed, session.agent.cwd(), &session.sink);
        parts.extend(images.into_iter().map(Part::Image));
        let cancel = fresh_cancel(input);
        let ended = session.agent.turn_with(parts, &cancel).await;
        let finished = matches!(ended, Ok(EndReason::Done));
        if matches!(ended, Ok(EndReason::Error) | Err(_)) {
            input.leave_messages();
        }
        last = exit_code(ended);
        if session.goal.is_some() && finished {
            let goal_code = work_towards_goal(session, input).await;
            if goal_code != ExitCode::SUCCESS {
                last = goal_code;
            }
        }
    }
    last
}

enum Flow {
    Continue,
    Quit,
}

/// The most turns a goal gets before Betty stops and hands back to the person.
const GOAL_ROUNDS: u32 = 10;

/// What the model is asked, on the side, after each turn while a goal is set.
fn goal_question(goal: &str) -> String {
    format!(
        "Judge the work so far against this goal, strictly and from what was actually done and checked, not from \
         what was planned or said:\n\n{goal}\n\nAnswer with MET or NOT MET on the first line, then one or two \
         sentences: how you know it is met, or what is still missing."
    )
}

/// Read the judge's answer: met or not, and its reason.
fn read_verdict(answer: &str) -> (bool, String) {
    let answer = answer.trim();
    let first = answer.lines().next().unwrap_or("").trim().to_uppercase();
    let words: Vec<&str> = first
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty())
        .collect();
    // Met only when the first word says so and nothing on the line takes it back ("MET? No", "Met: not yet").
    let met = matches!(words.first(), Some(&"MET") | Some(&"YES"))
        && !words.iter().any(|w| matches!(*w, "NOT" | "NO" | "UNMET"));
    let reason = answer.lines().skip(1).collect::<Vec<_>>().join(" ").trim().to_string();
    let reason = if reason.is_empty() { answer.to_string() } else { reason };
    (met, reason)
}

/// Keep working until the goal is met: after each turn, the same model judges the work against the goal on the
/// side (the conversation isn't changed by the question), and if it isn't met, the next turn starts with what is
/// missing. It stops when the goal is met, after [`GOAL_ROUNDS`] turns, when a turn ends any other way than
/// finishing (stopped, failed, out of steps), or when the work goes in circles (the judge gives the same reason
/// twice running).
async fn work_towards_goal(session: &mut Session, input: &Input) -> ExitCode {
    let mut last = ExitCode::SUCCESS;
    let mut previous: Option<String> = None;
    let mut round = 1;
    while let Some(goal) = session.goal.clone() {
        if session.quit.asked() {
            break;
        }
        let cancel = fresh_cancel(input);
        let answer = match session.agent.ask_aside(&goal_question(&goal), 2_000, &cancel).await {
            Ok(a) => a,
            Err(_) if cancel.is_cancelled() => {
                session.say("Stopped while judging the goal. The goal is still set; /goal off clears it.");
                break;
            }
            Err(e) => {
                session.say(&format!(
                    "Couldn't judge the goal ({e}); stopping here. The goal is still set."
                ));
                break;
            }
        };
        if answer.trim().is_empty() {
            session.say(
                "The model gave no judgement of the goal (its reply was empty); stopping here. The goal is still set.",
            );
            break;
        }
        let (met, reason) = read_verdict(&answer);
        if met {
            session.say(&format!("Goal met: {reason}"));
            session.goal = None;
            break;
        }
        if previous.as_deref() == Some(reason.as_str()) {
            session.say(&format!(
                "The goal isn't met, and the work seems to be going in circles (the same thing is missing as last \
                 time: {reason}). Stopping here; the goal is still set, so a request carries on with it."
            ));
            break;
        }
        if round >= GOAL_ROUNDS {
            session.say(&format!(
                "The goal isn't met after {GOAL_ROUNDS} turns, so Betty stopped to let you look. What's missing: \
                 {reason}"
            ));
            break;
        }
        round += 1;
        session.say(&format!("Goal not met yet (turn {round} of {GOAL_ROUNDS}): {reason}"));
        let request =
            format!("The goal isn't met yet. What's missing: {reason}\n\nKeep working towards the goal: {goal}");
        previous = Some(reason);
        let cancel = fresh_cancel(input);
        let ended = session.agent.turn_with(vec![Part::text(request)], &cancel).await;
        let finished = matches!(ended, Ok(EndReason::Done));
        last = exit_code(ended);
        if !finished {
            session.say("The turn didn't finish, so work on the goal stopped. The goal is still set.");
            break;
        }
    }
    last
}

const HELP: &str = "Commands:
  /mode [name]        show the permission mode, or change it (default, accept_edits, plan, full_access)
  /plan               switch to plan mode: look and plan, change nothing until you approve the plan
  /compact [focus]    replace the conversation with a summary now (optionally saying what to keep)
  /rewind [n]         list your requests, or go back to just before request n, putting files back too
                      (-1 is the last one; --look only says what would happen; --keep-files leaves the files alone)
  /undo               go back to just before your last request, putting files back
  /redo               take the last /rewind or /undo back, until you ask for something else
  /effort [level]     show the effort levels, or change the level
  /todos              show the model's todo list
  /context            how full the context is
  /tools              the tools on offer
  /skills             the skills found
  /sandbox            the sandbox's state
  /jobs               commands running in the background
  /session            where this session is saved, and how to carry it on later
  /goal [text|off]    work until the goal is met, judged after each turn (at most 10 turns); show or clear it
  /notebook           the model's working notes for this session
  /server [start|stop|restart|status]  the model server, for a profile with a [server] table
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
                Ok(false) if !cancel.is_cancelled() => session.say("Nothing was compacted."),
                Ok(false) => {}
                Err(_) => {}
            }
        }
        "rewind" | "undo" => rewind(session, name, rest),
        "redo" => redo(session),
        "goal" => match rest {
            "" => match &session.goal {
                Some(g) => session.say(&format!("Goal: {g}")),
                None => session.say("No goal is set. /goal <what done looks like> sets one and starts work on it."),
            },
            "off" | "clear" | "none" => {
                session.goal = None;
                session.say("The goal is cleared.");
            }
            goal => {
                session.goal = Some(goal.to_string());
                let request = format!("Work towards this goal until it is met: {goal}");
                let cancel = fresh_cancel(input);
                let ended = session.agent.turn_with(vec![Part::text(request)], &cancel).await;
                if matches!(ended, Ok(EndReason::Done)) {
                    let _ = work_towards_goal(session, input).await;
                } else {
                    session.say("The turn didn't finish, so work on the goal stopped. The goal is still set.");
                }
            }
        },
        "notebook" => match session.abilities.as_ref().and_then(|a| a.notebook.as_ref()) {
            Some(nb) => {
                let text = nb.content();
                session.say(if text.trim().is_empty() { "The notebook is empty." } else { &text });
            }
            None => session.say("There is no notebook in this session."),
        },
        "server" => {
            let Some(keeper) = session.client.server() else {
                let why = session
                    .client
                    .profile()
                    .server_blocked()
                    .unwrap_or_else(|| "This profile has no [server] table, so Betty doesn't look after its server.".into());
                session.say(&why);
                return Flow::Continue;
            };
            match rest {
                "" | "status" => session.say(&keeper.status().await.to_string()),
                "start" | "restart" => {
                    let cancel = fresh_cancel(input);
                    let started = tokio::select! {
                        r = async { if rest == "start" { keeper.ensure_running().await } else { keeper.restart().await } } => Some(r),
                        _ = cancel.cancelled() => None,
                    };
                    match started {
                        Some(Ok(())) => session.say("The model server is answering."),
                        Some(Err(e)) => session.say(&format!("The model server couldn't be started: {e}")),
                        None => session.say("Stopped waiting for the model server."),
                    }
                }
                "stop" => match keeper.stop().await {
                    Ok(msg) => session.say(&msg),
                    Err(e) => session.say(&format!("Couldn't stop the model server: {e}")),
                },
                _ => session.say("/server status, /server start, /server restart or /server stop."),
            }
        }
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
                    network_words(&k.sandbox)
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
    let (keep_files, look) = (rest.contains("--keep-files"), rest.contains("--look"));
    let number = rest.split_whitespace().find_map(|w| w.parse::<i64>().ok());
    let n = match (name, number) {
        ("undo", _) => requests.len(),
        // Counted from the end.
        (_, Some(n)) if n < 0 => requests
            .len()
            .checked_sub(n.unsigned_abs() as usize)
            .map_or(0, |n| n + 1),
        (_, Some(n)) => n as usize,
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
    if look {
        let turns = session.agent.request_turns();
        let at = n.checked_sub(1).and_then(|i| turns.get(i));
        let plan = at
            .zip(session.rewind.as_ref())
            .map(|((turn, _), r)| r.plan(*turn))
            .unwrap_or_default();
        session.sink.emit(Event::RewindPlan {
            request: n,
            requests_removed: at.map_or(0, |_| requests.len() + 1 - n),
            text: at.map(|(_, text)| text.clone()).unwrap_or_default(),
            files: plan.files,
            left: plan.left,
            cannot: plan.cannot,
            error: if at.is_none() {
                "That request isn't in the conversation any more: a summary took its place.".into()
            } else {
                String::new()
            },
        });
        return;
    }
    let back = match session.agent.rewind(n) {
        Err(e) => return session.say(&format!("Couldn't go back: {e}.")),
        Ok(back) => back,
    };
    match &session.rewind {
        Some(r) if !keep_files => {
            let plan = r.go_back(back.turn);
            session.sink.emit(Event::FilesPutBack {
                files: plan.files,
                left: plan.left,
                cannot: plan.cannot,
            });
        }
        _ => {}
    }
    // An app has it already.
    if !session.jsonl {
        let request: Vec<&str> = back
            .request
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        session.say(&format!(
            "The request that was taken back:\n{}\n(/redo takes this back.)",
            request.join("\n")
        ));
    }
    session.undone = Some((back, session.agent.turns()));
}

fn redo(session: &mut Session) {
    let undone = session
        .undone
        .take()
        .filter(|(_, turns)| *turns == session.agent.turns());
    let Some((back, _)) = undone else {
        return session.say("There is no rewind to take back. That works only until you ask for something else.");
    };
    let before = session.agent.requests().len();
    if !session.agent.redo(back) {
        return session.say("The conversation has changed since, so the rewind can't be taken back.");
    }
    let plan = session.rewind.as_ref().and_then(|r| r.forward()).unwrap_or_default();
    session.sink.emit(Event::Redone {
        requests: session.agent.requests().len() - before,
        files: plan.files,
        left: plan.left,
    });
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
    betty_tools::files::picture_from_file(path)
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
    policy.localhost = s.sandbox.localhost.unwrap_or(true);
    let k = toolbox(ToolboxOptions {
        project: cwd.clone(),
        sandbox: policy,
        sandbox_enabled: !no_sandbox && s.sandbox.enabled.unwrap_or(true),
        helper: std::env::current_exe().ok(),
        mode: Mode::Default,
        questioner: Arc::new(NoOneToAsk),
        plan_reviewer: Arc::new(NoReviewer),
        skill_folders: Vec::new(),
        // It runs outside the sandbox, and there is nobody here to ask.
        git: None,
    });
    // Nobody is there to ask, so commands are only served when they run in the sandbox (or the person said
    // --no-sandbox): an MCP client shows its own approvals, but they don't stand in for Betty's sandbox.
    let commands_ok = match k.sandbox.start().await {
        Status::Unavailable { why } => {
            eprintln!(
                "betty mcp: the sandbox doesn't fully work here ({why}), so bash isn't served (use --no-sandbox to \
                 serve it anyway)"
            );
            false
        }
        Status::Ready { how } => {
            eprintln!("betty mcp: sandbox: {how}");
            true
        }
        _ => true,
    };
    let mut rules_notices = Vec::new();
    let rules = s.rules(&mut rules_notices);
    for n in rules_notices {
        eprintln!("betty mcp: {n}");
    }
    // Questions and plan mode belong to a conversation with a person; an MCP client has its own.
    let shown: Vec<Arc<dyn Tool>> = k
        .tools
        .iter()
        .filter(|t| !matches!(t.spec().name.as_str(), "ask_user" | "exit_plan_mode"))
        .filter(|t| commands_ok || !matches!(t.spec().name.as_str(), "bash" | "bash_output" | "bash_stop"))
        .cloned()
        .collect();
    // The person's deny rules hold here as everywhere: each served tool checks them before it runs.
    let policy = Arc::new(Policy::new(
        k.mode.clone(),
        rules,
        &shown,
        &cwd,
        Some(k.sandbox.clone()),
        Arc::new(NoOneToApprove),
    ));
    let served: Vec<Arc<dyn Tool>> = shown
        .into_iter()
        .map(|t| {
            Arc::new(DenyGuard {
                inner: t,
                policy: policy.clone(),
            }) as Arc<dyn Tool>
        })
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
    k.shell.jobs.stop_all_and_wait().await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("betty mcp: {e}");
            ExitCode::FAILURE
        }
    }
}

/// A served tool that checks the person's deny rules before it runs, for `betty mcp`, where no agent loop asks
/// the policy.
struct DenyGuard {
    inner: Arc<dyn Tool>,
    policy: Arc<Policy>,
}

impl Tool for DenyGuard {
    fn spec(&self) -> betty_core::ToolSpec {
        self.inner.spec()
    }
    fn changes_things(&self) -> bool {
        self.inner.changes_things()
    }
    fn kind(&self) -> betty_core::ToolKind {
        self.inner.kind()
    }
    fn subject(&self, args: &Value) -> Option<String> {
        self.inner.subject(args)
    }
    fn target(&self, args: &Value, cwd: &std::path::Path) -> Option<PathBuf> {
        self.inner.target(args, cwd)
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        self.inner.other_names()
    }
    fn waits_for_person(&self) -> bool {
        self.inner.waits_for_person()
    }
    fn may_repeat(&self) -> bool {
        self.inner.may_repeat()
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> betty_core::BoxFuture<'a, betty_core::ToolOutput> {
        Box::pin(async move {
            let call = ToolCall::new(ctx.call_id.clone(), self.inner.spec().name, args.clone());
            if let Some(why) = betty_core::Approver::refuses(self.policy.as_ref(), &call) {
                return betty_core::ToolOutput::err(format!(
                    "It isn't allowed, so it didn't run. The reason given: {why}"
                ));
            }
            self.inner.call(args, ctx).await
        })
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

/// What sandboxed commands may reach over the network, for the person.
fn network_words(sandbox: &betty_tools::sandbox::Sandbox) -> &'static str {
    if sandbox.policy().network {
        "allowed"
    } else if sandbox.has_localhost() {
        "none, but a private localhost that only this session's commands and page tools share"
    } else {
        "none"
    }
}

/// `betty sandbox`: check the sandbox and say what it allows, or run a command inside it.
pub async fn sandbox(command: Vec<String>) -> ExitCode {
    let cwd = current_dir();
    let loaded = settings::load(&cwd);
    let s = &loaded.settings;
    let mut policy = SandboxPolicy::for_project(&cwd);
    policy.writable.extend(s.writable());
    policy.network = s.sandbox.network.unwrap_or(false);
    policy.localhost = s.sandbox.localhost.unwrap_or(true);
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
        network_words(&sb)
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
    use super::{read_verdict, shell_join};

    #[test]
    fn a_goal_is_met_only_when_the_judge_says_so_plainly() {
        assert!(read_verdict("MET\nAll tests pass.").0);
        assert!(read_verdict("**MET**\nDone.").0);
        assert!(read_verdict("Yes\nThe page loads.").0);
        assert!(!read_verdict("NOT MET\nTests fail.").0);
        assert!(!read_verdict("Met: no, the tests still fail").0);
        assert!(!read_verdict("MET? No.").0);
        assert!(!read_verdict("METHODOLOGY is unclear").0);
        assert!(!read_verdict("Not met yet").0);
        assert_eq!(read_verdict("NOT MET\nThe build fails.").1, "The build fails.");
    }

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
