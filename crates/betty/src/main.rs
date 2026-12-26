//! The `betty` command.
//!
//! - `betty ask` works with a model through a model profile, with Betty's tools, the permission modes, the
//!   sandbox, hooks, skills and MCP servers: one request, or a conversation when no request is given.
//! - `betty mcp` serves Betty's own tools to another program over MCP; `betty mcp search`, `add`, `list` and the like
//!   find MCP servers in a registry and look after the ones in the person's settings.
//! - `betty sandbox` checks the sandbox and says what it allows, or runs a command inside it.
//! - `betty worktree` looks after the worktrees that sessions work in, and `betty git` says how a folder's repository
//!   stands (see docs/git.md).
//! - `betty check` runs the conformance checks against a server and says which pass (see docs/models.md).
//! - `betty profiles` lists the model profiles Betty can find.
//! - `betty server start|stop|status` looks after a profile's model server.
//! - `betty script FILE` runs the loop against a scripted model and scripted tools, so you can watch a whole turn
//!   (streaming text, tool calls, approvals, results, the per-call costs) without a model server.
//! - `betty prompt` prints the system prompt Betty would send from a folder, with its rough size in tokens.

mod abilities;
mod approve;
mod front;
mod git;
mod mcp;
mod models;
mod session;
mod show;

use betty_core::{
    Agent, Cancel, EndReason, Limits, SessionLog, ToolCtx,
    prompt::{PromptSources, assemble, rough_tokens},
    script::Script,
    time::utc_now,
};
use clap::{Parser, Subcommand};
use std::{path::PathBuf, process::ExitCode, sync::Arc};

#[derive(Parser)]
#[command(name = "betty", version, about = "Betty, an open agent harness for local models.")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Work with a model on the current folder: one request, or a conversation when no request is given.
    Ask {
        #[command(flatten)]
        model: models::ModelArgs,
        /// What to ask. Without it, Betty reads one request per line from standard input until it ends.
        question: Option<String>,
        /// Speak JSON lines (the form an app reads and writes) instead of text for people. See docs/protocol.md.
        #[arg(long)]
        jsonl: bool,
        /// The permission mode to start in: default, accept_edits, plan or full_access.
        #[arg(long, value_name = "MODE")]
        mode: Option<String>,
        /// Start in full access: no questions, and commands outside the sandbox. Deny rules still hold.
        #[arg(long, conflicts_with = "mode")]
        full_access: bool,
        /// Say yes to every approval request without asking. Unlike full access, the sandbox stays on.
        #[arg(long)]
        yes: bool,
        /// Run commands without the sandbox (they still ask first in the default mode).
        #[arg(long)]
        no_sandbox: bool,
        /// No tools: just a conversation with the model.
        #[arg(long)]
        no_tools: bool,
        /// Carry on a saved session: `last` (the newest one started in this folder), its id, or its log file.
        #[arg(long, value_name = "SESSION")]
        resume: Option<String>,
        /// Work in a worktree of its own: a copy of the project on a new branch, apart from your folder. With a name
        /// (--worktree=NAME), in the one called that, made if it isn't there. See docs/git.md.
        #[arg(long, value_name = "NAME", num_args = 0..=1, require_equals = true)]
        worktree: Option<Option<String>>,
        /// Keep session logs in this folder instead of ~/.local/share/betty/sessions.
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
        /// Don't save this session.
        #[arg(long)]
        no_log: bool,
        /// A prompt folder to use instead of the built-in prompt.
        #[arg(long, value_name = "DIR")]
        prompt_dir: Option<PathBuf>,
        /// Lines to add to the end of the system prompt (an app's own, such as an agent's role). May be repeated.
        #[arg(long, value_name = "TEXT")]
        append_prompt: Vec<String>,
        /// A settings file to add to your own, such as one naming an MCP server for this session only. May be
        /// repeated. See docs/settings.md.
        #[arg(long, value_name = "FILE")]
        settings: Vec<PathBuf>,
        /// Start the model's server if it isn't running (its profile's `[server]` table says how), start it again if it
        /// stops, and leave it running at the end.
        #[arg(long)]
        start_server: bool,
    },
    /// Serve Betty's own tools to another program over MCP (standard input and output), or, with one of the commands
    /// below, find and add MCP servers for Betty to use.
    #[command(args_conflicts_with_subcommands = true)]
    Mcp {
        #[command(subcommand)]
        command: Option<mcp::McpCommand>,
        /// Run commands without the sandbox.
        #[arg(long)]
        no_sandbox: bool,
    },
    /// Look after the worktrees sessions work in (`betty ask --worktree`): list them, bring one's work into your own
    /// folder, or delete one.
    Worktree {
        #[command(subcommand)]
        command: git::WorktreeCommand,
    },
    /// Say how this folder's git repository stands, or commit what changed. Apps use it; you have git itself.
    Git {
        #[command(subcommand)]
        command: git::GitCommand,
    },
    /// Check the sandbox and say what it allows; with a command after `--`, run it inside the sandbox.
    Sandbox {
        /// A command to run inside the sandbox, such as: betty sandbox -- touch /etc/x
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Run the conformance checks against a model server and say which pass.
    Check {
        #[command(flatten)]
        model: models::ModelArgs,
        /// Run only these checks (comma-separated ids, such as tool_call,cache_reuse).
        #[arg(long, value_delimiter = ',', value_name = "IDS")]
        only: Vec<String>,
        /// The long-prompt check's size in tokens (by default half the profile's context, at most 8,000).
        #[arg(long, value_name = "TOKENS", default_value_t = 0)]
        long_tokens: u64,
        /// Print the results as JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// List the model profiles Betty can find, and where it looks for them.
    Profiles {
        /// Print them as JSON (one object per profile, for apps such as Shannon v2) instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Look after a profile's model server (its `[server]` table): start it and leave it running, stop it, start it
    /// afresh, say how it is, or say how it is started.
    Server {
        /// start, stop, restart, status or setup.
        #[arg(value_enum)]
        action: models::ServerAction,
        #[command(flatten)]
        model: models::ModelArgs,
        /// With status: print it as JSON, for apps.
        #[arg(long)]
        json: bool,
        /// With setup: the command that starts the server, as you would type it in a terminal.
        #[arg(long, value_name = "COMMAND")]
        start: Option<String>,
        /// With setup: the command that stops it, for a server Betty can't end by itself (a system service, say).
        #[arg(long, value_name = "COMMAND")]
        stop: Option<String>,
    },
    /// Run one turn of the agent loop against a scripted model, from a script file (see docs/scripts.md).
    Script {
        /// The script file.
        file: PathBuf,
        /// What the user asks. Defaults to the script's own `prompt`.
        prompt: Option<String>,
        /// Print every event as one JSON object per line (the form an app reads), instead of text for people.
        #[arg(long)]
        jsonl: bool,
        /// Say yes to every tool call that changes things, without asking.
        #[arg(long)]
        yes: bool,
        /// Write a session log into this folder.
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
        /// The context window to pretend the model has, in tokens, so replies are sized to the room left.
        #[arg(long, value_name = "TOKENS")]
        context: Option<u64>,
        /// The most model calls in the turn.
        #[arg(long, value_name = "N", default_value_t = 100)]
        max_steps: u32,
        /// A prompt folder to use instead of the built-in prompt.
        #[arg(long, value_name = "DIR")]
        prompt_dir: Option<PathBuf>,
    },
    /// Print the system prompt Betty would send, and its rough size, without sending it anywhere.
    Prompt {
        /// A prompt folder to use instead of the built-in prompt.
        #[arg(long, value_name = "DIR")]
        prompt_dir: Option<PathBuf>,
        /// The working folder whose AGENTS.md (or CLAUDE.md) is added. Defaults to the current folder.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    // The sandbox helper runs before anything else, and before any threads start: making a namespace of its own
    // only works in a process with a single thread. It is how Betty runs a command inside the sandbox, not a
    // command for people, so it isn't in --help.
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if raw.get(1).is_some_and(|a| a == "sandbox-exec") {
        // Paths that aren't valid UTF-8 can't be handed on faithfully, so they are refused rather than mangled.
        let Some(args) = raw
            .into_iter()
            .map(|a| a.into_string().ok())
            .collect::<Option<Vec<String>>>()
        else {
            eprintln!("betty sandbox-exec: an argument isn't valid UTF-8");
            return ExitCode::from(126);
        };
        return ExitCode::from(betty_tools::sandbox::helper_main(&args[2..]).clamp(0, 255) as u8);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("betty: couldn't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run(Cli::parse()));
    // Everything a command had to finish is finished. Dropped in the usual way, the runtime would also wait for the
    // thread that reads standard input, which ends only when the terminal or the app says something more.
    runtime.shutdown_background();
    code
}

async fn run(cli: Cli) -> ExitCode {
    match cli.command {
        Command::Ask {
            model,
            question,
            jsonl,
            mode,
            full_access,
            yes,
            no_sandbox,
            no_tools,
            resume,
            worktree,
            log_dir,
            no_log,
            prompt_dir,
            append_prompt,
            settings,
            start_server,
        } => {
            session::ask(session::AskArgs {
                model,
                question,
                jsonl,
                log_dir,
                no_log,
                prompt_dir,
                append_prompt,
                settings,
                mode,
                full_access,
                no_tools,
                no_sandbox,
                yes,
                resume,
                worktree,
                start_server,
            })
            .await
        }
        Command::Mcp {
            command: Some(command), ..
        } => mcp::run(command).await,
        Command::Mcp {
            command: None,
            no_sandbox,
        } => session::serve_mcp(no_sandbox).await,
        Command::Worktree { command } => git::worktree(command).await,
        Command::Git { command } => git::git(command).await,
        Command::Sandbox { command } => session::sandbox(command).await,
        Command::Check {
            model,
            only,
            long_tokens,
            json,
        } => models::check(model, only, long_tokens, json).await,
        Command::Profiles { json } => models::profiles(json),
        Command::Server {
            action,
            model,
            json,
            start,
            stop,
        } => models::server(action, model, json, start, stop).await,
        Command::Prompt { prompt_dir, cwd } => {
            let cwd = cwd.unwrap_or_else(current_dir);
            let prompt = assemble(&PromptSources {
                folder: prompt_dir,
                cwd,
                date: utc_now().0,
            });
            println!("{prompt}");
            eprintln!(
                "\n[about {} tokens, {} characters]",
                rough_tokens(&prompt),
                prompt.chars().count()
            );
            ExitCode::SUCCESS
        }
        Command::Script {
            file,
            prompt,
            jsonl,
            yes,
            log_dir,
            context,
            max_steps,
            prompt_dir,
        } => {
            run_script(ScriptArgs {
                file,
                prompt,
                jsonl,
                yes,
                log_dir,
                context,
                max_steps,
                prompt_dir,
            })
            .await
        }
    }
}

struct ScriptArgs {
    file: PathBuf,
    prompt: Option<String>,
    jsonl: bool,
    yes: bool,
    log_dir: Option<PathBuf>,
    context: Option<u64>,
    max_steps: u32,
    prompt_dir: Option<PathBuf>,
}

async fn run_script(args: ScriptArgs) -> ExitCode {
    let text = match std::fs::read_to_string(&args.file) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("betty: couldn't read {}: {e}", args.file.display());
            return ExitCode::from(2);
        }
    };
    let script = match Script::from_json(&text) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("betty: {} isn't a valid script: {e}", args.file.display());
            return ExitCode::from(2);
        }
    };
    let Some(request) = args.prompt.or_else(|| script.prompt.clone()) else {
        eprintln!("betty: say what the user asks, either after the file name or as the script's \"prompt\"");
        return ExitCode::from(2);
    };

    let cwd = current_dir();
    let (date, stamp) = utc_now();
    let system = assemble(&PromptSources {
        folder: args.prompt_dir,
        cwd: cwd.clone(),
        date,
    });
    let (model, tools) = script.build();
    let sink: Arc<dyn betty_core::Sink> = if args.jsonl {
        Arc::new(show::JsonLines::default())
    } else {
        Arc::new(show::Terminal::default())
    };
    let approver: Arc<dyn betty_core::Approver> = if args.yes {
        Arc::new(betty_core::AllowAll)
    } else {
        Arc::new(approve::Ask)
    };

    let mut agent = Agent::new(model, system)
        .with_tools(tools)
        .with_ctx(ToolCtx {
            cwd,
            ..ToolCtx::default()
        })
        .with_approver(approver)
        .with_sink(sink)
        .with_limits(Limits {
            max_steps: args.max_steps,
            context_tokens: args.context,
            ..Limits::default()
        })
        .with_session_id(stamp.clone());
    if let Some(dir) = args.log_dir {
        match SessionLog::create(&dir, &stamp) {
            Ok(log) => {
                eprintln!("[session log: {}]", log.path.display());
                agent = agent.with_log(log);
            }
            Err(e) => eprintln!(
                "betty: couldn't start a session log in {}: {e}; carrying on without one",
                dir.display()
            ),
        }
    }

    // Ctrl-C stops the turn cleanly; a second Ctrl-C quits at once.
    let cancel = Cancel::new();
    let on_ctrl_c = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
            if tokio::signal::ctrl_c().await.is_ok() {
                std::process::exit(130);
            }
        }
    });

    match agent.turn(request, &cancel).await {
        Ok(EndReason::Done | EndReason::Length) => ExitCode::SUCCESS,
        Ok(EndReason::MaxSteps) => ExitCode::from(3),
        Ok(EndReason::Cancelled) => ExitCode::from(130),
        Ok(EndReason::Error) | Err(_) => ExitCode::FAILURE,
    }
}

pub(crate) fn current_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
