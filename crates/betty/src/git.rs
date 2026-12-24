//! `betty worktree` and `betty git`: looking after the worktrees sessions work in, and how a folder's repository
//! stands. Each prints for people, or as JSON with `--json`, which is how an app shows the same.

use crate::current_dir;
use betty_tools::{
    git::{self, Git, State},
    sandbox::{Sandbox, SandboxPolicy},
    settings,
    worktrees::{self, Stuck, Worktree},
};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{io::IsTerminal, path::Path, process::ExitCode};

#[derive(Subcommand)]
pub enum WorktreeCommand {
    /// List the worktrees made for this repository, and what was done in each.
    List {
        /// Print JSON, for apps.
        #[arg(long)]
        json: bool,
    },
    /// Bring a worktree's work into your own folder: merge its branch into the one you're on.
    Bring {
        /// Its name. Without it, the worktree you're in.
        name: Option<String>,
        /// The message for a commit of what isn't committed there yet.
        #[arg(long, short, value_name = "TEXT")]
        message: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete a worktree and its branch, with everything that wasn't brought in.
    Discard {
        /// Its name. Without it, the worktree you're in.
        name: Option<String>,
        /// Don't ask, even when there is work in it that would be lost.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum GitCommand {
    /// Say how this folder's repository stands: its branch, what changed, and what isn't committed.
    State {
        /// With what changed in each file.
        #[arg(long)]
        patch: bool,
        #[arg(long)]
        json: bool,
    },
    /// Commit everything that changed. The repository's own check before a commit runs in the sandbox.
    Commit {
        #[arg(long, short, value_name = "TEXT")]
        message: String,
        #[arg(long)]
        json: bool,
    },
}

/// What a command found, for people and for apps.
struct Told {
    text: String,
    json: Value,
}

fn finish(went: Result<Told, Stuck>, json: bool) -> ExitCode {
    match (went, json) {
        (Ok(told), true) => println!("{}", told.json),
        (Ok(told), false) => println!("{}", told.text),
        (Err(stuck), true) => {
            println!("{}", json!({ "error": stuck }));
            return ExitCode::FAILURE;
        }
        (Err(stuck), false) => {
            eprintln!("betty: {}", stuck.why);
            for c in &stuck.conflicts {
                eprintln!("  {c}");
            }
            if let Some(into) = stuck.into.filter(|_| !stuck.conflicts.is_empty()) {
                eprintln!("Merge {into} into the worktree's branch, settle them there, and try again.");
            }
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

pub async fn worktree(command: WorktreeCommand) -> ExitCode {
    let cwd = current_dir();
    match command {
        WorktreeCommand::List { json } => finish(list(&cwd).await, json),
        WorktreeCommand::Bring { name, message, json } => finish(bring(&cwd, name, message).await, json),
        WorktreeCommand::Discard { name, yes, json } => finish(discard(&cwd, name, yes || json).await, json),
    }
}

pub async fn git(command: GitCommand) -> ExitCode {
    let cwd = current_dir();
    match command {
        GitCommand::State { patch, json } => finish(stands(&cwd, patch).await, json),
        GitCommand::Commit { message, json } => finish(commit(&cwd, &message).await, json),
    }
}

/// A sandbox for the repository's own check before a commit, the way a session in this folder would have it.
async fn sandbox(cwd: &Path) -> Sandbox {
    let loaded = settings::load(cwd);
    let s = &loaded.settings;
    let mut policy = SandboxPolicy::for_project(cwd);
    policy.writable.extend(s.writable());
    policy.network = s.sandbox.network.unwrap_or(false);
    let sandbox = Sandbox::new(policy, std::env::current_exe().ok(), s.sandbox.enabled.unwrap_or(true));
    sandbox.start().await;
    sandbox
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

async fn list(cwd: &Path) -> Result<Told, Stuck> {
    let all = worktrees::list(cwd).await?;
    let lines: Vec<String> = all
        .iter()
        .map(|l| {
            let mut done = Vec::new();
            if l.ahead > 0 {
                done.push(plural(l.ahead, "commit"));
            }
            if l.state.uncommitted > 0 {
                done.push(format!("{} not committed", plural(l.state.uncommitted, "file")));
            }
            if done.is_empty() {
                done.push("nothing new".into());
            }
            let w = &l.worktree;
            format!("{}  ({})  {}", w.name, done.join(", "), w.path.display())
        })
        .collect();
    Ok(Told {
        text: if lines.is_empty() {
            "No worktrees. betty ask --worktree works in one.".into()
        } else {
            lines.join("\n")
        },
        json: json!({ "worktrees": all }),
    })
}

async fn bring(cwd: &Path, name: Option<String>, message: Option<String>) -> Result<Told, Stuck> {
    let w = worktrees::named(cwd, name.as_deref()).await?;
    let b = worktrees::bring(&w, message.as_deref(), &sandbox(&w.path).await).await?;
    Ok(Told {
        text: format!(
            "{} from {} went into {} in {}. betty worktree discard {} deletes the worktree when you're done with it.",
            plural(b.commits, "commit"),
            w.name,
            b.into,
            w.of.display(),
            w.name
        ),
        json: json!({ "brought": b }),
    })
}

async fn discard(cwd: &Path, name: Option<String>, sure: bool) -> Result<Told, Stuck> {
    let w = worktrees::named(cwd, name.as_deref()).await?;
    if !sure && let Ok(state) = worktrees::standing(&w, false).await {
        let lost = state.files.len();
        if lost > 0 && !agreed(&w, lost) {
            return Err(format!("{} was left as it is (--yes deletes it without asking).", w.name).into());
        }
    }
    // Not from inside the folder that goes.
    let _ = std::env::set_current_dir(&w.of);
    worktrees::discard(&w).await?;
    Ok(Told {
        text: format!("{} and its branch are gone.", w.name),
        json: json!({ "discarded": w.name }),
    })
}

fn agreed(w: &Worktree, lost: usize) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!(
        "{} changed in {} and that isn't in your folder. Delete it for good? (y/n) ",
        plural(lost, "file"),
        w.name
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

async fn stands(cwd: &Path, patches: bool) -> Result<Told, Stuck> {
    let Some(repo) = Git::find(cwd).await? else {
        return Ok(Told {
            text: "This folder isn't in a git repository.".into(),
            json: json!({ "repository": false }),
        });
    };
    let own = worktrees::holding(cwd);
    let state = match &own {
        Some(w) => worktrees::standing(w, patches).await?,
        None => git::state(&repo, None, patches).await?,
    };
    let mut json = json!({ "repository": true, "state": state });
    if let Some(w) = &own {
        json["worktree"] = json!(w);
        // Where the work would go now, which may not be the branch it came from.
        if let Ok(Some(theirs)) = Git::find(&w.of).await {
            json["into"] = json!(theirs.branch().await);
        }
    }
    Ok(Told {
        text: in_words(&state, own.as_ref()),
        json,
    })
}

fn in_words(s: &State, own: Option<&Worktree>) -> String {
    let mut out = match (&s.branch, own) {
        (Some(b), Some(w)) => format!("On {b}, a worktree of {}.", w.of.display()),
        (Some(b), None) => format!("On {b}."),
        (None, _) => format!("On no branch, at {}.", s.head.as_deref().unwrap_or("no commit yet")),
    };
    if let Some(what) = s.unfinished {
        out.push_str(&format!(" A {what} stopped partway."));
    }
    if s.files.is_empty() {
        out.push_str(" Nothing changed.");
    }
    for c in &s.commits {
        out.push_str(&format!("\n  {} {}", c.id, c.subject));
    }
    for f in &s.files {
        let from = f.from.as_ref().map(|p| format!(" (was {p})")).unwrap_or_default();
        let saved = if f.committed { "" } else { ", not committed" };
        out.push_str(&format!(
            "\n  {} {}{from}  +{} -{}{saved}",
            f.how, f.path, f.added, f.removed
        ));
        if let Some(p) = &f.patch {
            out.push_str(&format!("\n{p}"));
        }
    }
    out
}

async fn commit(cwd: &Path, message: &str) -> Result<Told, Stuck> {
    let repo = Git::find(cwd)
        .await?
        .ok_or_else(|| "This folder isn't in a git repository.".to_string())?;
    let done = git::commit(&repo, message, &sandbox(&repo.top).await).await?;
    Ok(Told {
        text: format!("Committed {} {}", done.id, done.subject),
        json: json!({ "commit": done }),
    })
}
