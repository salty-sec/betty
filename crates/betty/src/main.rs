//! The `betty` command.
//!
//! - `betty ask` talks to a real model server through a model profile: one question, or a conversation when no
//!   question is given. Betty has no tools of its own yet (they arrive in milestone 3), so this is a conversation
//!   with the model through Betty's loop, with every call's costs shown.
//! - `betty check` runs the conformance checks against a server and says which pass (see docs/models.md).
//! - `betty profiles` lists the model profiles Betty can find.
//! - `betty script FILE` runs the loop against a scripted model and scripted tools, so you can watch a whole turn
//!   (streaming text, tool calls, approvals, results, the per-call costs) without a model server.
//! - `betty prompt` prints the system prompt Betty would send from a folder, with its rough size in tokens.

mod approve;
mod models;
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
    /// Ask a model a question through a model profile, or talk with it when no question is given.
    Ask {
        #[command(flatten)]
        model: models::ModelArgs,
        /// What to ask. Without it, Betty reads one message per line from standard input until it ends.
        question: Option<String>,
        /// Print every event as one JSON object per line (the form an app reads), instead of text for people.
        #[arg(long)]
        jsonl: bool,
        /// Write a session log into this folder.
        #[arg(long, value_name = "DIR")]
        log_dir: Option<PathBuf>,
        /// A prompt folder to use instead of the built-in prompt.
        #[arg(long, value_name = "DIR")]
        prompt_dir: Option<PathBuf>,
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
    Profiles,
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
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("sandbox-exec") {
        return ExitCode::from(betty_tools::sandbox::helper_main(&args[2..]).clamp(0, 255) as u8);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("betty: couldn't start: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(run(Cli::parse()))
}

async fn run(cli: Cli) -> ExitCode {
    match cli.command {
        Command::Ask {
            model,
            question,
            jsonl,
            log_dir,
            prompt_dir,
        } => {
            models::ask(models::AskArgs {
                model,
                question,
                jsonl,
                log_dir,
                prompt_dir,
            })
            .await
        }
        Command::Check {
            model,
            only,
            long_tokens,
            json,
        } => models::check(model, only, long_tokens, json).await,
        Command::Profiles => models::profiles(),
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
        Arc::new(show::JsonLines)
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
