//! Worktrees: a folder and a branch of its own for a session, so that its work stays apart from the person's folder
//! and from other sessions in the same project.
//!
//! A worktree is git's own: another working folder of the same repository. Betty makes one when a session is started
//! with `--worktree`, from the commit the person's folder is at, on a new branch called `agent/NAME`. Nothing in the
//! person's folder changes until they bring the work in ([`bring`]), and nothing is thrown away unless they say so
//! ([`discard`]); a worktree in which nothing was done goes by itself when its session ends ([`tidy`]).
//!
//! They are kept in `~/.local/share/betty/worktrees/`, outside the project: build tools, linters and searches look up
//! and down the folders around them, and would find every file twice in a worktree inside the project. What each one
//! was made from is in a small JSON file beside it. `docs/git.md` explains worktrees for people, and
//! `docs/decisions/0017` why they work this way.

use crate::{
    git::{self, Git, State, paths_in, same, state},
    sandbox::Sandbox,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// How long making, merging or removing one may take: a large repository has many files to write.
const LONG: Duration = Duration::from_secs(300);

/// A worktree that Betty made, and what it was made from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Worktree {
    pub name: String,
    /// Its folder.
    pub path: PathBuf,
    /// The person's folder it was made from (the top of the repository there).
    pub of: PathBuf,
    /// Its branch.
    pub branch: String,
    /// The branch the person's folder was on.
    #[serde(default)]
    pub from: Option<String>,
    /// The commit it began at.
    pub base: String,
    /// When it was made, in seconds since the epoch.
    pub made: u64,
    /// The commit that was last brought into the person's folder.
    #[serde(default)]
    pub brought: Option<String>,
}

/// A worktree ready for a session.
#[derive(Debug)]
pub struct Opened {
    pub worktree: Worktree,
    /// Where the session works: the worktree, or the same folder in it that the person was in.
    pub folder: PathBuf,
    /// It was made just now.
    pub new: bool,
    /// How many files git ignores were copied along (`.worktreeinclude`).
    pub copied: usize,
    /// How many files in the person's folder aren't committed, and so aren't in a new worktree.
    pub left: usize,
}

/// A worktree and how it stands, for a list.
#[derive(Debug, Serialize)]
pub struct Listed {
    #[serde(flatten)]
    pub worktree: Worktree,
    pub state: State,
    /// How many of its commits the person's branch doesn't have.
    pub ahead: usize,
}

/// Why work couldn't be brought in.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Stuck {
    pub why: String,
    /// The files that both sides changed, when that is the reason.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
    /// The person's branch, for whoever settles them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub into: Option<String>,
}

impl From<String> for Stuck {
    fn from(why: String) -> Stuck {
        Stuck {
            why,
            ..Stuck::default()
        }
    }
}

/// Work that was brought in.
#[derive(Debug, PartialEq, Serialize)]
pub struct Brought {
    /// The branch it went into.
    pub into: String,
    pub commits: usize,
}

fn root() -> Result<PathBuf, String> {
    git::data_dir()
        .map(|d| d.join("worktrees"))
        .ok_or_else(|| "there is no home folder to keep worktrees in".into())
}

/// The folder for one repository's worktrees: its name, and a number that tells it from others called the same.
fn home_of(repo: &Git) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;
    // The repository itself stays the same whichever of its worktrees one starts from.
    let common = &repo.common;
    let folder = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().unwrap_or(common)
    } else {
        common
    };
    let name = slug(&folder.file_name().unwrap_or_default().to_string_lossy());
    // FNV-1a: small, and the same in every version of Betty.
    let number = common
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
        });
    Ok(root()?.join(format!("{name}-{:06x}", number & 0xff_ffff)))
}

/// A name that can be a folder and a branch: lower-case letters, digits and dashes.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 40 {
            break;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// A name for a worktree nobody named.
fn made_up() -> String {
    const HOW: [&str; 16] = [
        "amber", "brisk", "calm", "clear", "early", "gentle", "green", "keen", "late", "light", "plain", "quiet",
        "steady", "swift", "tidy", "warm",
    ];
    const WHAT: [&str; 16] = [
        "badger", "birch", "comet", "delta", "falcon", "fern", "harbor", "lantern", "maple", "meadow", "otter",
        "pebble", "river", "sparrow", "summit", "willow",
    ];
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as usize / 1_000);
    format!("{}-{}", HOW[n % 16], WHAT[(n / 16) % 16])
}

fn note_of(home: &Path, name: &str) -> PathBuf {
    home.join(format!("{name}.json"))
}

fn read(note: &Path) -> Option<Worktree> {
    serde_json::from_slice(&std::fs::read(note).ok()?).ok()
}

fn save(w: &Worktree) -> Result<(), String> {
    let home = w.path.parent().ok_or("a worktree needs a folder")?;
    let text = serde_json::to_vec_pretty(w).map_err(|e| e.to_string())?;
    // Written beside it and moved into place, so that a crash can't leave half of it.
    let (note, new) = (note_of(home, &w.name), home.join(format!(".{}.new", w.name)));
    std::fs::write(&new, text)
        .and_then(|()| std::fs::rename(&new, &note))
        .map_err(|e| format!("couldn't write {}: {e}", note.display()))
}

/// The worktree of Betty's that `folder` is in, if it is in one.
pub fn holding(folder: &Path) -> Option<Worktree> {
    let root = crate::paths::real(&root().ok()?);
    let folder = crate::paths::real(folder);
    let mut parts = folder.strip_prefix(&root).ok()?.components();
    let (home, name) = (root.join(parts.next()?), parts.next()?);
    read(&note_of(&home, &name.as_os_str().to_string_lossy()))
}

/// Open the worktree called `name` for a session that starts in `folder`: the one there is, or a new one. Without a
/// name, a new one gets a name of its own.
pub async fn open(folder: &Path, name: Option<&str>) -> Result<Opened, String> {
    let repo = Git::find(folder).await?.ok_or_else(|| {
        format!(
            "{} isn't in a git repository, and a worktree is another folder of one. Run git init there and commit \
             what is there first, or work in the folder itself.",
            folder.display()
        )
    })?;
    let home = home_of(&repo)?;
    let below = folder_below(&repo, folder);
    let named = name.map(slug).filter(|n| !n.is_empty());
    if let Some(n) = &named
        && let Some(w) = read(&note_of(&home, n))
        && Git::find(&w.path)
            .await
            .ok()
            .flatten()
            .is_some_and(|g| same(&g.top, &w.path))
    {
        let folder = inside(&w.path, &below)?;
        return Ok(Opened {
            worktree: w,
            folder,
            new: false,
            copied: 0,
            left: 0,
        });
    }
    let base = repo.head().await.ok_or(
        "This repository has no commits yet, and a worktree starts from one. Commit what is there first, or work in \
         the folder itself.",
    )?;
    std::fs::create_dir_all(&home).map_err(|e| format!("couldn't make {}: {e}", home.display()))?;
    let has = async |branch: &str| {
        repo.line(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
            .await
            .is_some()
    };
    let wanted = named.clone().unwrap_or_else(made_up);
    let mut name = wanted.clone();
    let mut n = 1;
    // A name that was asked for is kept, even when its branch is still there from before; one that was made up has to
    // be new.
    while home.join(&name).exists() || (named.is_none() && has(&format!("agent/{name}")).await) {
        n += 1;
        name = format!("{wanted}-{n}");
    }
    let (path, branch) = (home.join(&name), format!("agent/{name}"));
    let at = path.display().to_string();
    // One whose folder was deleted by hand is still on git's list, and would be in the way.
    let _ = repo.change(&["worktree", "prune"], LONG).await;
    let base = if has(&branch).await {
        said(repo.change(&["worktree", "add", "--quiet", &at, &branch], LONG).await?)?;
        repo.line(&["merge-base", &base, &branch]).await.unwrap_or(base)
    } else {
        said(
            repo.change(
                &["worktree", "add", "--quiet", "--no-track", "-b", &branch, &at, &base],
                LONG,
            )
            .await?,
        )?;
        base
    };
    let copied = copy_along(&repo, &path).await;
    let w = Worktree {
        name,
        path: path.clone(),
        of: repo.top.clone(),
        branch,
        from: repo.branch().await,
        base,
        made: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        brought: None,
    };
    save(&w)?;
    Ok(Opened {
        folder: inside(&path, &below)?,
        worktree: w,
        new: true,
        copied,
        left: repo.uncommitted().await,
    })
}

fn said(s: git::Said) -> Result<(), String> {
    if s.ok { Ok(()) } else { Err(s.everything()) }
}

/// Where `folder` is in its repository.
fn folder_below(repo: &Git, folder: &Path) -> PathBuf {
    crate::paths::real(folder)
        .strip_prefix(crate::paths::real(&repo.top))
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// The same folder in the worktree. One that git doesn't know (nothing in it is committed) is made.
fn inside(path: &Path, below: &Path) -> Result<PathBuf, String> {
    let folder = path.join(below);
    std::fs::create_dir_all(&folder).map_err(|e| format!("couldn't make {}: {e}", folder.display()))?;
    Ok(folder)
}

/// Copy the files that git ignores and `.worktreeinclude` names (an `.env`, the dependencies) into a new worktree.
/// How many there were.
async fn copy_along(repo: &Git, to: &Path) -> usize {
    if !repo.top.join(".worktreeinclude").is_file() {
        return 0;
    }
    let list = async |how: &str| match repo.look(&["ls-files", "--others", "--ignored", "-z", how]).await {
        Ok(s) if s.ok => paths_in(&s.out),
        _ => Vec::new(),
    };
    let ignored: HashSet<PathBuf> = list("--exclude-standard").await.into_iter().collect();
    let wanted: Vec<PathBuf> = list("--exclude-from=.worktreeinclude")
        .await
        .into_iter()
        .filter(|p| ignored.contains(p))
        .collect();
    let (from, to) = (repo.top.clone(), to.to_path_buf());
    tokio::task::spawn_blocking(move || {
        wanted
            .iter()
            .filter(|p| copy_one(&from.join(p), &to.join(p)).is_ok())
            .count()
    })
    .await
    .unwrap_or(0)
}

fn copy_one(from: &Path, to: &Path) -> std::io::Result<()> {
    let kind = std::fs::symlink_metadata(from)?.file_type();
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if kind.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
    } else if kind.is_file() {
        std::fs::copy(from, to).map(|_| ())
    } else {
        Err(std::io::Error::other("not a file"))
    }
}

/// The repository of a worktree, which has to be there still.
async fn repo_of(w: &Worktree) -> Result<Git, String> {
    match Git::find(&w.path).await? {
        Some(g) if same(&g.top, &w.path) => Ok(g),
        _ => Err(format!("the worktree {} isn't there any more", w.name)),
    }
}

/// How a worktree stands: what changed since it parted from the person's branch.
pub async fn standing(w: &Worktree, patches: bool) -> Result<State, String> {
    let repo = repo_of(w).await?;
    let base = parted(&repo, w).await;
    state(&repo, Some(&base), patches).await
}

/// The commit where the worktree's branch parted from the person's. It moves on when their work is taken in.
async fn parted(repo: &Git, w: &Worktree) -> String {
    match &w.from {
        Some(from) => {
            let from = format!("refs/heads/{from}");
            repo.line(&["merge-base", "HEAD", &from])
                .await
                .unwrap_or_else(|| w.base.clone())
        }
        None => w.base.clone(),
    }
}

/// How many commits of the worktree's `of_theirs` doesn't have.
async fn ahead(repo: &Git, of_theirs: &str) -> usize {
    repo.line(&["rev-list", "--count", "HEAD", &format!("^{of_theirs}")])
        .await
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// The worktrees made for the repository `folder` is in, newest first.
pub async fn list(folder: &Path) -> Result<Vec<Listed>, String> {
    let Some(repo) = Git::find(folder).await? else {
        return Ok(Vec::new());
    };
    let Ok(entries) = std::fs::read_dir(home_of(&repo)?) else {
        return Ok(Vec::new());
    };
    let mut all: Vec<Worktree> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| read(&e.path()))
        .collect();
    all.sort_by_key(|w| std::cmp::Reverse(w.made));
    let mut out = Vec::new();
    for w in all {
        let Ok(state) = standing(&w, false).await else {
            continue;
        };
        out.push(Listed {
            ahead: state.commits.len(),
            state,
            worktree: w,
        });
    }
    Ok(out)
}

/// Find a worktree of the repository `folder` is in by its name (or the one `folder` is in, without one).
pub async fn named(folder: &Path, name: Option<&str>) -> Result<Worktree, String> {
    let Some(name) = name else {
        return holding(folder).ok_or_else(|| "say which worktree (betty worktree list shows them)".into());
    };
    let repo = Git::find(folder)
        .await?
        .ok_or("this folder isn't in a git repository")?;
    read(&note_of(&home_of(&repo)?, &slug(name))).ok_or_else(|| format!("there is no worktree called {name}"))
}

/// Bring a worktree's work into the person's folder: merge its branch into the branch they are on. What isn't
/// committed in the worktree is committed first, with `message`.
///
/// Whether it can be done is found out before anything is touched. When both sides changed the same lines, or the
/// person has changes of their own in a file it would write, nothing happens and the reason comes back.
pub async fn bring(w: &Worktree, message: Option<&str>, sandbox: &Sandbox) -> Result<Brought, Stuck> {
    let repo = repo_of(w).await?;
    let theirs = Git::find(&w.of)
        .await?
        .ok_or_else(|| format!("{} isn't a git repository any more", w.of.display()))?;
    let into = theirs.branch().await.ok_or_else(|| {
        format!(
            "{} isn't on a branch, so there is nothing to bring it into",
            w.of.display()
        )
    })?;
    if let Some(what) = theirs.unfinished() {
        return Err(format!("A {what} stopped partway in {}. Finish it first.", w.of.display()).into());
    }
    if let Some(what) = repo.unfinished() {
        return Err(format!("A {what} stopped partway in the worktree. It has to be finished first.").into());
    }
    if repo.branch().await.as_deref() != Some(w.branch.as_str()) {
        return Err(format!(
            "The worktree isn't on its branch, {}, any more. Switch back to it first.",
            w.branch
        )
        .into());
    }
    if repo.uncommitted().await > 0 {
        let message =
            message.ok_or("Not everything in the worktree is committed, and a commit needs a message.".to_string())?;
        git::commit(&repo, message, sandbox).await?;
    }
    let commits = ahead(&repo, &format!("refs/heads/{into}")).await;
    if commits == 0 {
        return Err(format!("{into} has all of it already.").into());
    }
    let branch = format!("refs/heads/{}", w.branch);
    let tried = theirs
        .change(
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                "HEAD",
                &branch,
            ],
            LONG,
        )
        .await?;
    match tried.code {
        Some(0) => {}
        Some(1) => {
            let conflicts: Vec<String> = String::from_utf8_lossy(&tried.out)
                .lines()
                .skip(1)
                .take_while(|l| !l.is_empty())
                .map(str::to_string)
                .collect();
            return Err(Stuck {
                why: format!("{into} and the worktree changed the same lines."),
                conflicts,
                into: Some(into),
            });
        }
        // A git before 2.38 can't try it out. Then it is only done where giving it up again is sure to work.
        _ if theirs.uncommitted().await > 0 => {
            return Err(format!("Commit or put aside what you changed in {} first.", w.of.display()).into());
        }
        _ => {}
    }
    let text = format!("Merge {} into {into}", w.branch);
    let merged = theirs
        .change(&["merge", "--no-edit", "-m", &text, &branch], LONG)
        .await?;
    if !merged.ok {
        if theirs.unfinished() == Some("merge") {
            let _ = theirs.change(&["merge", "--abort"], LONG).await;
        }
        return Err(not_merged(&merged.everything(), &w.of).into());
    }
    let mut w = w.clone();
    w.brought = repo.head().await;
    save(&w)?;
    Ok(Brought { into, commits })
}

/// Why git wouldn't merge, for the person.
fn not_merged(said: &str, folder: &Path) -> String {
    let files: Vec<&str> = said
        .lines()
        .filter_map(|l| l.strip_prefix('\t'))
        .map(str::trim)
        .collect();
    if (said.contains("local changes") || said.contains("untracked working tree files")) && !files.is_empty() {
        let shown = files.iter().take(5).copied().collect::<Vec<_>>().join(", ");
        let more = files.len().saturating_sub(5);
        let more = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        return format!(
            "You have changes of your own in {shown}{more}, which it would write over. Commit them in {} first, or put \
             them aside.",
            folder.display()
        );
    }
    said.to_string()
}

/// Delete a worktree and its branch, with everything in them that wasn't brought in.
pub async fn discard(w: &Worktree) -> Result<(), String> {
    let theirs = Git::find(&w.of)
        .await?
        .ok_or_else(|| format!("{} isn't a git repository any more", w.of.display()))?;
    let at = w.path.display().to_string();
    let gone = theirs
        .change(&["worktree", "remove", "--force", "--force", &at], LONG)
        .await?;
    if !gone.ok && w.path.exists() {
        return Err(gone.everything());
    }
    let _ = theirs.change(&["worktree", "prune"], LONG).await;
    let _ = theirs.change(&["branch", "--quiet", "-D", &w.branch], LONG).await;
    if let Some(home) = w.path.parent() {
        let _ = std::fs::remove_file(note_of(home, &w.name));
        let _ = std::fs::remove_dir(home);
    }
    Ok(())
}

/// Remove a worktree when a session in it ends and nothing would be lost: nothing was done in it, or all of it was
/// brought in. Whether it went.
pub async fn tidy(w: &Worktree) -> bool {
    let Ok(repo) = repo_of(w).await else { return false };
    if repo.unfinished().is_some() || repo.uncommitted().await > 0 {
        return false;
    }
    let head = repo.head().await;
    // The person took the work, so what git ignores there (build output) can go as well.
    let brought = head.is_some() && head == w.brought;
    if !brought {
        let untouched = head.as_ref() == Some(&w.base)
            && repo.branch().await.as_ref() == Some(&w.branch)
            && nothing_ignored_since(&repo, w.made).await;
        if !untouched {
            return false;
        }
    }
    discard(w).await.is_ok()
}

/// Whether every file that git ignores there was there from the start (copied along): results that a session wrote
/// into an ignored folder are work too.
async fn nothing_ignored_since(repo: &Git, made: u64) -> bool {
    let Ok(said) = repo
        .look(&["ls-files", "--others", "--ignored", "--exclude-standard", "-z"])
        .await
    else {
        return false;
    };
    said.ok
        && paths_in(&said.out).iter().all(|p| {
            std::fs::symlink_metadata(repo.top.join(p))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .is_some_and(|t| t.as_secs() <= made)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_becomes_a_folder_and_a_branch() {
        assert_eq!(slug("Fix the parser's range (again)"), "fix-the-parser-s-range-again");
        assert_eq!(slug("  ../../etc  "), "etc");
        assert_eq!(slug("Überall!"), "berall");
        assert_eq!(slug("--"), "");
        assert!(slug(&"long ".repeat(40)).len() <= 40);
        let name = made_up();
        assert_eq!(slug(&name), name);
    }

    #[test]
    fn git_s_refusal_is_said_in_plain_words() {
        let said = "error: Your local changes to the following files would be overwritten by merge:\n\tsrc/a.rs\n\tb.md\nPlease commit";
        let why = not_merged(said, Path::new("/home/you/p"));
        assert!(
            why.starts_with("You have changes of your own in src/a.rs, b.md,"),
            "{why}"
        );
        assert_eq!(not_merged("fatal: x", Path::new("/p")), "fatal: x");
    }
}
