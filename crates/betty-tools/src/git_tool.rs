//! `git`: the git commands that change the repository, which a command in the sandbox can't run, because `.git` is
//! read-only there (`docs/decisions/0012`).
//!
//! The model writes what it would write after `git` in a terminal. There is no shell behind it: the words are read
//! here, several commands may follow each other with `&&`, and only the subcommands and options that run no program of
//! somebody's choosing are let through. Each call goes to the permission policy ([`ToolKind::Repository`]), which
//! asks the person unless it only looks; see [`crate::permissions`]. `docs/git.md` explains it for people.

use crate::{
    args,
    git::{self, Git, Said, check_commit, harmless_config, hooks_not_run},
    readonly::only_looks,
    sandbox::Sandbox,
};
use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

/// The subcommands that change something, which the tool runs. The ones that only look run too.
const CHANGES: &[&str] = &[
    "add",
    "branch",
    "checkout",
    "cherry-pick",
    "commit",
    "fetch",
    "init",
    "merge",
    "mv",
    "pull",
    "push",
    "rebase",
    "remote",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "switch",
    "tag",
];

/// The start of options that run a program, write a file anywhere, or bring settings along.
const REFUSED_OPTIONS: &[&str] = &[
    "--exec",
    "--upload-pack",
    "--receive-pack",
    "--template",
    "--separate-git-dir",
    "--git-dir",
    "--work-tree",
    "--output",
    "--open-files-in-pager",
    "--ext-diff",
    "--textconv",
    "--config",
];

/// The ways of merging that come with git. Any other names a program.
const STRATEGIES: &[&str] = &["ort", "recursive", "resolve", "octopus", "ours", "subtree"];

/// Read what comes after `git`: the words of each command, several joined with `&&` or on lines of their own. A
/// leading `git` is left out.
pub fn read_commands(text: &str) -> Result<Vec<Vec<String>>, String> {
    let mut commands: Vec<Vec<String>> = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut chars = text.trim().chars().peekable();
    let end_word = |word: &mut Option<String>, commands: &mut Vec<Vec<String>>| {
        if let Some(w) = word.take()
            && let Some(last) = commands.last_mut()
        {
            last.push(w);
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                let w = word.get_or_insert_default();
                loop {
                    match chars.next() {
                        None => return Err(format!("a {c} is never closed")),
                        Some(n) if n == c => break,
                        Some('$') if c == '"' && chars.peek() == Some(&'(') => {
                            return Err(
                                "there is no shell here, so $(...) isn't filled in; write the text itself between \
                                 quotes (it may have several lines)"
                                    .into(),
                            );
                        }
                        Some('\\') if c == '"' => match chars.next() {
                            Some(n @ ('"' | '\\' | '$' | '`')) => w.push(n),
                            Some('\n') => {}
                            Some(n) => {
                                w.push('\\');
                                w.push(n);
                            }
                            None => return Err("a \" is never closed".into()),
                        },
                        Some(n) => w.push(n),
                    }
                }
            }
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(n) => word.get_or_insert_default().push(n),
            },
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                end_word(&mut word, &mut commands);
                commands.push(Vec::new());
            }
            '\n' => {
                end_word(&mut word, &mut commands);
                commands.push(Vec::new());
            }
            '|' | ';' | '&' | '<' | '>' | '`' | '(' | ')' => {
                return Err(format!(
                    "there is no shell here, so {c} can't be used; several git commands can follow each other with &&"
                ));
            }
            '$' if matches!(chars.peek(), Some('(' | '{')) => {
                return Err("there is no shell here, so $ isn't filled in".into());
            }
            c if c.is_whitespace() => end_word(&mut word, &mut commands),
            c => word.get_or_insert_default().push(c),
        }
    }
    end_word(&mut word, &mut commands);
    for c in &mut commands {
        if c.first().is_some_and(|w| w == "git") {
            c.remove(0);
        }
    }
    commands.retain(|c| !c.is_empty());
    if commands.is_empty() {
        return Err("the command is empty".into());
    }
    Ok(commands)
}

fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:@,+^%{}".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// A command as somebody would type it in a terminal, `git` included.
fn written(command: &[String]) -> String {
    std::iter::once("git".to_string())
        .chain(command.iter().map(|w| quoted(w)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the tool may run a command at all: None when it may, or what to tell the model.
fn refused(command: &[String]) -> Option<String> {
    let sub = command.first().map_or("", String::as_str);
    if only_looks(&written(command)) {
        return None;
    }
    if sub.starts_with('-') {
        return Some("start with the subcommand, such as commit or switch; options for git itself aren't taken".into());
    }
    if !CHANGES.contains(&sub) {
        return Some(format!(
            "git {sub} isn't offered here (these are: {}, and the commands that only look)",
            CHANGES.join(", ")
        ));
    }
    let options: Vec<&str> = command[1..]
        .iter()
        .map(String::as_str)
        .take_while(|a| *a != "--")
        .filter(|a| a.starts_with('-') && *a != "-")
        .collect();
    for o in &options {
        // git takes the start of a long option for the whole of it, so `--upload-p` has to be refused as well.
        let name = o.split('=').next().unwrap_or(o);
        let runs = name.len() > 3
            && REFUSED_OPTIONS
                .iter()
                .any(|r| r.starts_with(name) || name.starts_with(r));
        let fine = ["--no-", "--ours"].iter().any(|f| name.starts_with(f)) || matches!(name, "--ex" | "--te" | "--co");
        // `rebase -x` runs a command after each commit.
        let short = sub == "rebase" && !o.starts_with("--") && o.contains('x');
        if (runs && !fine) || short {
            return Some(format!(
                "the option {o} isn't offered here, because it can run a program or write anywhere"
            ));
        }
    }
    let mut words = command[1..].iter();
    while let Some(w) = words.next() {
        let strategy = match w.as_str() {
            "-s" | "--strategy" if matches!(sub, "merge" | "rebase" | "pull" | "cherry-pick" | "revert") => {
                words.next().map(String::as_str)
            }
            _ => w.strip_prefix("--strategy="),
        };
        if let Some(s) = strategy
            && sub != "commit"
            && !STRATEGIES.contains(&s)
        {
            return Some(format!("there is no way of merging called {s}"));
        }
    }
    if sub == "init"
        && command[1..]
            .iter()
            .any(|a| !a.starts_with('-') && a != "main" && a != "master")
    {
        return Some("init makes the working folder a repository; it takes no other folder".into());
    }
    None
}

/// What a command could lose, or who else it reaches, for the person who is asked about it.
fn care(command: &[String]) -> Option<&'static str> {
    let has = |names: &[&str]| {
        command[1..].iter().any(|a| {
            names.iter().any(|n| {
                a == n
                    || (n.starts_with("--") && a.starts_with(&format!("{n}=")))
                    // A short option may stand together with others (`-fd`).
                    || (n.len() == 2 && *n != "--" && !a.starts_with("--") && a.starts_with('-') && a.contains(&n[1..]))
            })
        })
    };
    let undoes = "it can throw away changes that aren't committed";
    match command.first()?.as_str() {
        "reset" if has(&["--hard", "--merge", "--keep"]) => Some(undoes),
        "restore" if !has(&["--staged", "-S"]) || has(&["--worktree", "-W"]) => Some(undoes),
        "checkout" if has(&["-f", "--force", "--", ".", "-B"]) || command.len() > 2 && !has(&["-b", "--orphan"]) => {
            Some(undoes)
        }
        "switch" if has(&["-f", "--force", "--discard-changes", "-C", "--force-create"]) => Some(undoes),
        "rm" if has(&["-f", "--force"]) => Some(undoes),
        "stash" if matches!(command.get(1).map(String::as_str), Some("drop" | "clear")) => {
            Some("it throws away changes that were put aside")
        }
        "branch" if has(&["-D", "-d", "--delete", "-f", "--force", "-M"]) => {
            Some("it can lose commits that are on no other branch")
        }
        "tag" if has(&["-d", "--delete", "-f", "--force"]) => Some("it removes or moves a tag"),
        "push"
            if has(&[
                "-f",
                "--force",
                "--force-with-lease",
                "--delete",
                "-d",
                "--mirror",
                "--prune",
            ]) =>
        {
            Some("it can throw away commits in the repository it sends to, other people's included")
        }
        "push" if command[1..].iter().any(|a| a.starts_with('+') || a.starts_with(':')) => {
            Some("it can throw away commits in the repository it sends to, other people's included")
        }
        "push" => Some("it sends commits to another computer, where others may see them"),
        "fetch" | "pull" => Some("it reaches out to the network"),
        "rebase" => Some("it rewrites commits"),
        "commit" if has(&["--amend"]) => Some("it rewrites the last commit"),
        _ => None,
    }
}

/// Why the person is asked about a call, in words that go after "asking because".
pub(crate) fn why_ask(command: &str) -> String {
    let care = read_commands(command)
        .ok()
        .and_then(|cs| cs.iter().find_map(|c| care(c)));
    care.unwrap_or("it changes the git repository, outside the sandbox")
        .to_string()
}

/// The call only saves work on the branch it is on: it adds and commits, and takes nothing back.
pub(crate) fn only_saves(command: &str) -> bool {
    read_commands(command).is_ok_and(|commands| {
        commands.iter().all(|c| {
            let saves = matches!(c.first().map(String::as_str), Some("add" | "commit"));
            only_looks(&written(c)) || (saves && care(c).is_none() && refused(c).is_none())
        })
    })
}

/// What "yes for the session" to a call would cover: the subcommand, for one that can't lose anything and stays on
/// this computer; None (only the call itself) for any other.
pub(crate) fn session_prefix(command: &str) -> Option<Vec<String>> {
    let commands = read_commands(command).ok()?;
    let [one] = commands.as_slice() else { return None };
    // Where `mv` puts a file matters each time: it could be a folder of settings.
    if one[0] == "mv" {
        return None;
    }
    (care(one).is_none() && refused(one).is_none()).then(|| vec!["git".into(), one[0].clone()])
}

/// `git`: change the repository.
pub struct GitTool {
    pub sandbox: Arc<Sandbox>,
    /// The repositories that were there when the session began, or that this tool made, by where git keeps them.
    known: Mutex<Vec<PathBuf>>,
}

impl GitTool {
    /// `known` is the repository the session starts in, if it starts in one.
    pub fn new(sandbox: Arc<Sandbox>, known: Option<PathBuf>) -> GitTool {
        GitTool {
            sandbox,
            known: Mutex::new(known.into_iter().collect()),
        }
    }

    /// Whether git may run here with the repository's own configuration in force.
    async fn trusted(&self, repo: &Git) -> Result<(), String> {
        if self.known.lock().is_ok_and(|k| k.contains(&repo.common)) {
            return Ok(());
        }
        match harmless_config(repo).await {
            None => Ok(()),
            Some(what) => Err(format!(
                "This repository was made while the session ran, and its configuration has {what}, which could run a \
                 program outside the sandbox. The user has to look at it, and run this command themselves."
            )),
        }
    }

    async fn one(&self, command: &[String], ctx: &ToolCtx, left: Duration) -> Result<String, String> {
        let sub = command[0].as_str();
        let looks = only_looks(&written(command));
        let found = Git::find(&ctx.cwd).await?;
        let Some(repo) = found else {
            if sub != "init" {
                return Err("This folder isn't in a git repository. git init makes it one.".into());
            }
            // Only the working folder is known yet.
            let here = Git {
                top: ctx.cwd.clone(),
                dir: ctx.cwd.join(".git"),
                common: ctx.cwd.join(".git"),
            };
            if here.dir.exists() {
                return Err("There is a .git here already that git can't use. The user has to look at it.".into());
            }
            let said = here.change(command, left).await?;
            if said.ok
                && let Ok(Some(made)) = Git::find(&ctx.cwd).await
                && let Ok(mut known) = self.known.lock()
            {
                known.push(made.common);
            }
            return tell(command, said, None);
        };
        // Paths in the command start at the working folder, which may be below the repository's top.
        let here = Git {
            top: ctx.cwd.clone(),
            ..repo.clone()
        };
        if looks {
            let words: Vec<&str> = command.iter().map(String::as_str).collect();
            return tell(command, here.look(&words).await?, None);
        }
        self.trusted(&repo).await?;
        let skips = command
            .iter()
            .any(|a| a == "--no-verify" || (sub == "commit" && a == "-n"));
        let mut note = None;
        if sub == "commit" && !skips {
            // The check looks at what is about to be committed, so `commit -a` adds it first.
            let all = |a: &String| a == "--all" || (a.starts_with('-') && !a.starts_with("--") && a.contains('a'));
            if command[1..].iter().take_while(|a| *a != "--").any(all) && !repo.hooks(&["pre-commit"]).await.is_empty()
            {
                let said = repo.change(&["add", "--update"], left).await?;
                if !said.ok {
                    return tell(command, said, None);
                }
            }
            check_commit(&repo, &self.sandbox).await?;
            note = hooks_not_run(&repo, &["prepare-commit-msg", "commit-msg", "post-commit"]).await;
        } else if !skips {
            let names: &[&'static str] = match sub {
                "push" => &["pre-push"],
                "merge" | "pull" => &["pre-merge-commit", "commit-msg", "post-merge"],
                "rebase" => &["pre-rebase", "post-rewrite"],
                "switch" | "checkout" => &["post-checkout"],
                _ => &[],
            };
            if !names.is_empty() {
                note = hooks_not_run(&repo, names).await;
            }
        }
        tell(command, here.change(command, left).await?, note)
    }
}

/// What the model is told: what git printed, or that it printed nothing.
fn tell(command: &[String], said: Said, note: Option<String>) -> Result<String, String> {
    let mut text = said.everything();
    if said.ok {
        if text.is_empty() {
            text = if only_looks(&written(command)) {
                "(nothing to show)".into()
            } else {
                "Done.".into()
            };
        }
        if let Some(note) = note {
            text.push_str(&format!("\n[{note}]"));
        }
        return Ok(text);
    }
    if text.is_empty() {
        text = "git failed and didn't say why.".into();
    }
    let lower = text.to_lowercase();
    let hint = if lower.contains("please tell me who you are") || lower.contains("unable to auto-detect email") {
        "The user has to say who they are: git config --global user.name and user.email, in a terminal."
    } else if lower.contains("conflict") && !lower.contains("resolve all conflicts manually") {
        "To settle the conflicts: edit the files, taking out the <<<<<<<, ======= and >>>>>>> lines, git add them, and \
         then commit (or --continue). --abort goes back to before."
    } else if lower.contains("terminal prompts disabled") || lower.contains("permission denied (publickey") {
        "Signing in needs the user: they can run this command themselves in a terminal."
    } else if lower.contains("transport 'file' not allowed") {
        "Pushing into a folder on this computer runs that folder's own hooks, so the user has to do it."
    } else {
        ""
    };
    if !hint.is_empty() {
        text.push_str(&format!("\n[{hint}]"));
    }
    Err(format!("{text}\n[exit code {}]", said.code.unwrap_or(-1)))
}

impl Tool for GitTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git".into(),
            description: "Run a git command that changes the repository, which bash can't do (.git is read-only \
                          there): add, commit, switch, branch, merge, rebase, stash, restore, fetch, pull, push and \
                          the like. Several may be joined with &&. To look (status, diff, log), use bash."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"command": {
                    "type": "string",
                    "description": "What comes after git, such as: add -A && git commit -m 'Fix the parser'"
                }},
                "required": ["command"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Repository
    }
    fn subject(&self, args: &Value) -> Option<String> {
        let text = args::opt_text(args, "command")?;
        Some(match read_commands(text) {
            Ok(commands) => commands.iter().map(|c| written(c)).collect::<Vec<_>>().join(" && "),
            // It won't run; the person's rules still see what was asked for.
            Err(_) => format!("git {}", text.trim()),
        })
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let commands = match args::text(args, "command").map(read_commands) {
                Ok(Ok(c)) => c,
                Ok(Err(why)) => return ToolOutput::err(format!("The command can't be read: {why}.")),
                Err(e) => return e,
            };
            if !git::installed() {
                return ToolOutput::err("git isn't installed on this computer.");
            }
            // All of them are looked at before the first one runs.
            if let Some(why) = commands.iter().find_map(|c| refused(c)) {
                return ToolOutput::err(format!("Nothing ran: {why}."));
            }
            let left = ctx
                .timeout
                .saturating_sub(Duration::from_secs(5))
                .max(Duration::from_secs(1));
            let mut out: Vec<String> = Vec::new();
            let several = commands.len() > 1;
            for c in &commands {
                let title = if several {
                    format!("$ {}\n", written(c))
                } else {
                    String::new()
                };
                match self.one(c, ctx, left).await {
                    Ok(said) => out.push(format!("{title}{said}")),
                    Err(why) => {
                        out.push(format!("{title}{why}"));
                        return ToolOutput::err(out.join("\n"));
                    }
                }
            }
            ToolOutput::ok(out.join("\n"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<Vec<String>> {
        read_commands(text).unwrap()
    }

    fn first(text: &str) -> Vec<String> {
        read(text).remove(0)
    }

    #[test]
    fn commands_are_read_the_way_a_shell_reads_them() {
        assert_eq!(first("commit -m 'Fix the parser'"), ["commit", "-m", "Fix the parser"]);
        assert_eq!(
            read("add -A && git commit -am \"Say \\\"hi\\\"\n\nAnd `why`\""),
            [vec!["add", "-A"], vec!["commit", "-am", "Say \"hi\"\n\nAnd `why`"]]
        );
        assert_eq!(first("git add src/*.rs 'a b'"), ["add", "src/*.rs", "a b"]);
        assert_eq!(read("add -A\ncommit -m x").len(), 2);
        for bad in [
            "commit -m \"$(cat x)\"",
            "status | head",
            "add x; rm y",
            "log > x",
            "commit -m 'x",
            "add $(ls)",
            "",
            "  && ",
        ] {
            assert!(read_commands(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_command_is_written_as_somebody_would_type_it() {
        assert_eq!(
            written(&first("commit -m \"it's done\"")),
            r"git commit -m 'it'\''s done'"
        );
        assert_eq!(written(&first("git switch -c new")), "git switch -c new");
    }

    #[test]
    fn what_could_run_a_program_is_refused() {
        for bad in [
            "-c core.pager=x log",
            "config core.fsmonitor ./x",
            "rebase -x ./x main",
            "rebase -ix ./x main",
            "rebase --exec ./x main",
            "rebase --exe=./x main",
            "fetch --upload-pack ./x origin",
            "fetch --upload-p=./x origin",
            "push --receive-pack=./x origin",
            "init --template=./x",
            "init --separate-git-dir=/tmp/x",
            "init ../elsewhere",
            "merge -s ./x main",
            "merge --strategy=evil main",
            "clone https://example.com/x",
            "submodule update",
            "worktree add ../x",
            "filter-branch --all",
            "gc",
        ] {
            assert!(refused(&first(bad)).is_some(), "{bad}");
        }
        for good in [
            "add -A",
            "commit -m 'x' --signoff",
            "commit -s -m x",
            "rebase --continue",
            "rebase --onto main a b",
            "merge -s ours old",
            "merge --no-ff topic",
            "push -u origin HEAD",
            "stash push -m 'later' -- src",
            "status -sb",
            "log --oneline -5",
            "init",
            "init -b main",
            "checkout --theirs a.txt",
            "commit --reset-author --amend --no-edit",
            "restore --staged .",
            "fetch --tags --prune",
        ] {
            assert_eq!(refused(&first(good)), None, "{good}");
        }
    }

    #[test]
    fn the_person_hears_what_could_be_lost() {
        for risky in [
            "reset --hard HEAD~1",
            "restore .",
            "restore --staged --worktree x",
            "checkout -- x",
            "checkout HEAD x",
            "switch -f main",
            "stash drop",
            "branch -D old",
            "push -f",
            "push origin +main",
            "push origin :old",
            "rebase main",
            "commit --amend",
        ] {
            assert!(care(&first(risky)).is_some(), "{risky}");
            assert_eq!(session_prefix(risky), None, "{risky}");
            assert!(!only_saves(risky), "{risky}");
        }
        for calm in [
            "add -A",
            "commit -m x",
            "switch main",
            "switch -c a",
            "checkout -b a",
            "restore --staged x",
        ] {
            assert_eq!(care(&first(calm)), None, "{calm}");
        }
        assert_eq!(session_prefix("commit -m x"), Some(vec!["git".into(), "commit".into()]));
        assert_eq!(session_prefix("push"), None);
        assert!(only_saves("add -A && git commit -m x"));
        assert!(!only_saves("add -A && git push"));
        assert!(why_ask("add -A && push").contains("another computer"));
    }
}
