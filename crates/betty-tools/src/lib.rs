//! Betty's own tools, and what decides when they may run.
//!
//! The core defines what a tool, an approver and a hook are, and starts no processes; this crate is where the tools
//! that touch files and run commands live. A tour:
//!
//! - [`files`]: `read`, `write` and `edit`, with read-before-change, a check that nothing changed on disk since,
//!   and what they share.
//! - [`rewind`]: what each request changed, commands' changes included, so that going back can put the files back.
//! - [`place`]: changing a file at exactly the path that was judged, whatever has become of the path since.
//! - [`search`]: `glob` and `grep`, walking the project the way git sees it.
//! - [`shell`]: `bash`, with background commands (`bash_output`, `bash_stop`).
//! - [`sandbox`]: the sandbox commands run in, and the helper (`betty sandbox-exec`) that builds it.
//! - [`localnet`]: the private `localhost` that the sandboxed commands of one session share.
//! - [`readonly`]: telling whether a command only looks.
//! - [`git`]: running git without running what a repository names, and how a working folder stands.
//! - [`git_tool`]: `git`, for the commands that change the repository, which can't run in the sandbox.
//! - [`worktrees`]: a folder and a branch of its own for a session.
//! - [`permissions`]: the permission modes, the person's rules, and the approver built from them.
//! - [`talk`]: the todo list, questions for the person, and leaving plan mode.
//! - [`skills`]: skills in the open Agent Skills format, loaded through the `skill` tool.
//! - [`python`]: `python`, one interpreter per session that keeps its variables between calls.
//! - [`serial`]: `serial`, serial ports opened, written and read, with every byte logged.
//! - [`hooks`]: the person's own commands, run before and after tool calls, when the model finishes, and after
//!   compaction.
//! - [`settings`]: the user's and the project's settings files.
//! - [`mcp_servers`]: adding MCP servers to the user's, and the file their keys are kept in.
//!
//! [`toolbox`] puts the tools together for one session, sharing what they share.

pub mod args;
pub mod files;
pub mod git;
pub mod git_tool;
pub mod hooks;
pub mod localnet;
pub mod mcp_servers;
pub mod paths;
pub mod permissions;
pub mod place;
pub mod python;
pub mod readonly;
pub mod rewind;
pub mod sandbox;
pub mod search;
pub mod serial;
pub mod settings;
pub mod shell;
pub mod skills;
pub mod talk;
pub mod worktrees;

use betty_core::{Questioner, Tool};
use permissions::{Mode, ModeCell};
use sandbox::{Sandbox, SandboxPolicy};
use std::{path::PathBuf, sync::Arc};

/// What a session's tools are made from.
pub struct ToolboxOptions {
    /// The project folder: where commands start, what the sandbox lets them write, what "inside" means.
    pub project: PathBuf,
    pub sandbox: SandboxPolicy,
    /// Run commands in the sandbox (the person can still switch to full access later).
    pub sandbox_enabled: bool,
    /// The `betty` program, for the sandbox helper. None: only bubblewrap is tried.
    pub helper: Option<PathBuf>,
    pub mode: Mode,
    pub questioner: Arc<dyn Questioner>,
    pub plan_reviewer: Arc<dyn talk::PlanReviewer>,
    /// The folders skills are looked for in (usually [`skills::skill_folders`]).
    pub skill_folders: Vec<PathBuf>,
    /// Offer the `git` tool. The repository the session starts in, when it starts in one, is where git keeps it.
    pub git: Option<GitOption>,
}

/// What the `git` tool is made with.
#[derive(Clone, Debug, Default)]
pub struct GitOption {
    /// The repository that was there when the session began ([`git::Git::common`]).
    pub known: Option<PathBuf>,
}

/// A session's tools, and the shared parts a front end needs to reach (the mode, the sandbox, the todo list, the
/// record of file changes for rewinding, the background commands).
pub struct Toolbox {
    /// The tools, in the order the model sees them. This order never changes during a session, so the server's
    /// cached prefix keeps matching.
    pub tools: Vec<Arc<dyn Tool>>,
    pub files: Arc<files::Files>,
    pub shell: Arc<shell::Shell>,
    pub todo: Arc<talk::TodoTool>,
    pub sandbox: Arc<Sandbox>,
    pub mode: Arc<ModeCell>,
    pub skills: Vec<skills::Skill>,
    /// Problems found while putting the tools together (a skill with no description), for the person.
    pub problems: Vec<String>,
}

/// Put the built-in tools together.
pub fn toolbox(opts: ToolboxOptions) -> Toolbox {
    let sandbox = Arc::new(Sandbox::new(opts.sandbox, opts.helper, opts.sandbox_enabled));
    let mode = ModeCell::new(opts.mode, Some(sandbox.clone()));
    let files = Arc::new(files::Files::default());
    let shell = Arc::new(shell::Shell::new(sandbox.clone()));
    let todo = Arc::new(talk::TodoTool::default());
    let (skills, problems) = skills::discover(&opts.skill_folders);
    let _ = &opts.project;

    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(shell::Bash(shell.clone())),
        Arc::new(shell::BashOutput(shell.clone())),
        Arc::new(shell::BashStop(shell.clone())),
        Arc::new(files::Read(files.clone())),
        Arc::new(files::Write(files.clone())),
        Arc::new(files::Edit(files.clone())),
        Arc::new(search::GlobTool),
        Arc::new(search::GrepTool),
        todo.clone(),
        Arc::new(talk::AskUser(opts.questioner)),
        Arc::new(talk::ExitPlanMode {
            mode: mode.clone(),
            reviewer: opts.plan_reviewer,
        }),
    ];
    if let Some(git) = opts.git {
        tools.push(Arc::new(git_tool::GitTool::new(sandbox.clone(), git.known)));
    }
    // The skill tool lists the skills in its description, so it is only offered when there are some.
    if !skills.is_empty() {
        tools.push(Arc::new(skills::SkillTool { skills: skills.clone() }));
    }
    Toolbox {
        tools,
        files,
        shell,
        todo,
        sandbox,
        mode,
        skills,
        problems,
    }
}
