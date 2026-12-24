//! Running git, for the person's app, for worktrees and for the `git` tool.
//!
//! Commands in the sandbox can look at a repository but not change it, because `.git` is read-only there: git runs
//! programs that its configuration names (hooks, filters, a file watcher), so a command that could write there could
//! have something run outside the sandbox later (`docs/decisions/0012`). Betty runs git outside it, and so has to
//! mind the same thing:
//!
//! - **Looking** ([`Git::look`]) runs nothing that a repository's own configuration names. An app asks how things
//!   stand every few seconds, in folders a model works in, so looking has to be safe whatever the model left there.
//! - **Changing** ([`Git::change`]) uses the filters the person set up, since leaving one out would save the wrong
//!   content (git-crypt's would save secrets in the open). It never runs hooks: the ones that check a commit run in
//!   the sandbox instead ([`commit`]). A repository that turned up while the session ran is only used when its
//!   configuration names no programs ([`harmless_config`]).
//!
//! `docs/git.md` explains all of it from the person's side.

use crate::{paths, sandbox::Sandbox};
use serde::Serialize;
use std::{
    collections::HashSet,
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use tokio::process::Command;

/// How long looking at a repository may take.
const LOOKING: Duration = Duration::from_secs(30);
/// How long a change that stays on this computer may take.
const CHANGING: Duration = Duration::from_secs(180);
/// How long the repository's own check before a commit may take.
const CHECKING: Duration = Duration::from_secs(570);

/// The most of one file's changes that is handed to an app, in bytes, and of all of them together.
const PATCH: usize = 200_000;
const PATCHES: usize = 3_000_000;
/// The most changed files listed.
const FILES: usize = 1_000;
/// The most commits listed.
const COMMITS: usize = 50;

/// Variables that point git at something other than the folder it runs in are left out. These say who the person is and
/// how they reach other computers, so they stay (`GIT_SSL_...` and `GIT_CONFIG_...` do too).
const KEPT_VARIABLES: [&str; 8] = [
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_ASKPASS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_SSH_VARIANT",
];

/// Where Betty keeps what is hers: `$XDG_DATA_HOME/betty`, usually `~/.local/share/betty`.
pub fn data_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| paths::home().map(|h| h.join(".local/share")))
        .map(|d| d.join("betty"))
}

/// Whether git is installed.
pub fn installed() -> bool {
    crate::sandbox::which("git").is_some()
}

/// A repository's working folder, and where git keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct Git {
    /// The top of the working folder.
    pub top: PathBuf,
    /// This working folder's part of the repository (a worktree has its own).
    pub dir: PathBuf,
    /// The repository itself, shared by all its worktrees.
    pub common: PathBuf,
}

/// What a git command said.
#[derive(Debug)]
pub struct Said {
    pub ok: bool,
    pub code: Option<i32>,
    pub out: Vec<u8>,
    pub err: String,
}

impl Said {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.out).trim_end().to_string()
    }

    /// What it printed, standard error first, for somebody to read.
    pub fn everything(&self) -> String {
        [self.err.trim(), self.text().trim()]
            .iter()
            .filter(|t| !t.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn or_why(self) -> Result<Said, String> {
        if self.ok {
            return Ok(self);
        }
        let why = self.everything();
        Err(if why.is_empty() {
            format!("git failed (exit code {})", self.code.unwrap_or(-1))
        } else {
            why
        })
    }
}

/// git in `folder`, with nothing in its environment that would point it elsewhere, and nobody to ask.
fn git(folder: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(folder).stdin(Stdio::null()).kill_on_drop(true);
    for (name, _) in std::env::vars_os() {
        let kept = |n: &str| {
            KEPT_VARIABLES.contains(&n)
                || n.starts_with("GIT_SSL_")
                || (n.starts_with("GIT_CONFIG_") && n != "GIT_CONFIG_PARAMETERS")
        };
        if name.to_str().is_some_and(|n| n.starts_with("GIT_") && !kept(n)) {
            c.env_remove(name);
        }
    }
    for name in crate::sandbox::secret_variables() {
        c.env_remove(name);
    }
    c.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true")
        .env("GIT_MERGE_AUTOEDIT", "no")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat");
    c
}

/// Settings for this one command, which win over every configuration file, and over the ones the person's environment
/// has.
fn configure<S: AsRef<str>>(c: &mut Command, settings: &[(S, &str)]) {
    let theirs: usize = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    c.env("GIT_CONFIG_COUNT", (theirs + settings.len()).to_string());
    for (i, (key, value)) in settings.iter().enumerate() {
        c.env(format!("GIT_CONFIG_KEY_{}", theirs + i), key.as_ref())
            .env(format!("GIT_CONFIG_VALUE_{}", theirs + i), value);
    }
}

async fn run(mut c: Command, limit: Duration) -> Result<Said, String> {
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = tokio::time::timeout(limit, c.output())
        .await
        .map_err(|_| format!("git took more than {} seconds, so it was stopped", limit.as_secs()))?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "git isn't installed here".to_string()
            } else {
                format!("git couldn't be started: {e}")
            }
        })?;
    Ok(Said {
        ok: out.status.success(),
        code: out.status.code(),
        out: out.stdout,
        err: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

impl Git {
    /// The repository `folder` is in: None when it isn't in one (or there is no git), and an error when git won't use
    /// it (one that belongs to somebody else, say).
    pub async fn find(folder: &Path) -> Result<Option<Git>, String> {
        let mut c = git(folder);
        c.env("LC_ALL", "C")
            .args(["rev-parse", "--path-format=absolute", "--show-toplevel"])
            .args(["--absolute-git-dir", "--git-common-dir"]);
        let said = match run(c, LOOKING).await {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        if !said.ok {
            let nothing = ["not a git repository", "must be run in a work tree"];
            return if nothing.iter().any(|n| said.err.contains(n)) {
                Ok(None)
            } else {
                Err(said.err.lines().next().unwrap_or("git won't use this folder").into())
            };
        }
        let lines: Vec<&[u8]> = said.out.split(|b| *b == b'\n').filter(|l| !l.is_empty()).collect();
        let [top, dir, common] = lines.as_slice() else {
            return Ok(None);
        };
        Ok(Some(Git {
            top: path_of(top),
            dir: path_of(dir),
            common: path_of(common),
        }))
    }

    /// A command that only looks, and runs nothing the repository's own configuration names.
    async fn looking(&self) -> Command {
        let mut c = git(&self.top);
        c.env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            // No repository has to be reached to look at this one.
            .env("GIT_ALLOW_PROTOCOL", "none");
        let mut settings: Vec<(String, &str)> = vec![
            ("core.fsmonitor".into(), "false"),
            ("core.hooksPath".into(), "/dev/null"),
            ("core.quotePath".into(), "false"),
            ("log.showSignature".into(), "false"),
        ];
        for name in self.own_filters().await {
            settings.extend([
                (format!("filter.{name}.clean"), ""),
                (format!("filter.{name}.smudge"), ""),
                (format!("filter.{name}.process"), ""),
                (format!("filter.{name}.required"), "false"),
            ]);
        }
        configure(&mut c, &settings);
        c
    }

    /// The filters that the repository's own configuration defines, rather than the person's (git-lfs is usually in
    /// the person's).
    async fn own_filters(&self) -> Vec<String> {
        let mut c = git(&self.top);
        c.args(["config", "--null", "--show-scope", "--get-regexp", r"^filter\."]);
        let Ok(said) = run(c, LOOKING).await else {
            return Vec::new();
        };
        let mut names: Vec<String> = Vec::new();
        let mut parts = said.out.split(|b| *b == 0);
        while let (Some(scope), Some(entry)) = (parts.next(), parts.next()) {
            let key = String::from_utf8_lossy(entry.split(|b| *b == b'\n').next().unwrap_or(b"")).into_owned();
            let name = key
                .strip_prefix("filter.")
                .and_then(|k| k.rsplit_once('.'))
                .map(|(n, _)| n.to_string());
            if let Some(name) = name
                && !matches!(scope, b"global" | b"system")
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
        names
    }

    /// Run a git command that only looks.
    pub async fn look(&self, args: &[&str]) -> Result<Said, String> {
        let mut c = self.looking().await;
        c.args(args);
        run(c, LOOKING).await
    }

    /// Run a git command that changes the repository, or the files in it. No hooks run.
    pub async fn change<S: AsRef<std::ffi::OsStr>>(&self, args: &[S], limit: Duration) -> Result<Said, String> {
        let mut c = git(&self.top);
        configure(&mut c, &[("core.hooksPath", "/dev/null"), ("core.fsmonitor", "false")]);
        // Pushing into a folder on this computer runs that folder's hooks, which a command may have written.
        let pushes = args.first().is_some_and(|a| a.as_ref() == "push");
        c.env(
            "GIT_ALLOW_PROTOCOL",
            if pushes {
                "https:http:ssh:git"
            } else {
                "https:http:ssh:git:file"
            },
        );
        // Without a terminal, ssh can't ask for anything: it fails at once rather than waiting.
        if std::env::var_os("GIT_SSH_COMMAND").is_none() && std::env::var_os("GIT_SSH").is_none() {
            let set = self.look(&["config", "--get", "core.sshCommand"]).await;
            if !set.is_ok_and(|s| s.ok) {
                c.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
            }
        }
        c.args(args);
        run(c, limit).await
    }

    /// One line that a looking command prints; None when it fails or prints nothing.
    pub async fn line(&self, args: &[&str]) -> Option<String> {
        let said = self.look(args).await.ok().filter(|s| s.ok)?;
        Some(said.text()).filter(|t| !t.is_empty())
    }

    /// The branch it is on: None when it is on none (a commit was checked out by itself).
    pub async fn branch(&self) -> Option<String> {
        self.line(&["symbolic-ref", "--quiet", "--short", "HEAD"]).await
    }

    /// The commit it is at; None before the first commit.
    pub async fn head(&self) -> Option<String> {
        self.line(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).await
    }

    /// How many files differ from the last commit, the ones git doesn't know yet included.
    pub async fn uncommitted(&self) -> usize {
        match self
            .look(&[
                "status",
                "--porcelain",
                "-z",
                "--untracked-files=all",
                "--no-renames",
                "--ignore-submodules=dirty",
            ])
            .await
        {
            Ok(s) if s.ok => s.out.split(|b| *b == 0).filter(|p| !p.is_empty()).count(),
            _ => 0,
        }
    }

    /// What is under way in the working folder: a merge, a rebase, a cherry-pick or a revert that stopped partway.
    pub fn unfinished(&self) -> Option<&'static str> {
        [
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
        ]
        .into_iter()
        .find(|(file, _)| self.dir.join(file).exists())
        .map(|(_, what)| what)
    }

    /// The repository's hooks that would run at these points.
    pub async fn hooks(&self, names: &[&'static str]) -> Vec<&'static str> {
        use std::os::unix::fs::PermissionsExt;
        // Asked without the setting that keeps hooks from running, since that is where they are looked up.
        let mut c = git(&self.top);
        c.args(["rev-parse", "--path-format=absolute", "--git-path", "hooks"]);
        let Ok(said) = run(c, LOOKING).await else {
            return Vec::new();
        };
        let dir = path_of(said.out.trim_ascii_end());
        names
            .iter()
            .filter(|n| {
                std::fs::metadata(dir.join(n)).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
            .copied()
            .collect()
    }

    /// The commit to compare with when there is none yet: git's name for an empty folder.
    async fn empty_tree(&self) -> Option<String> {
        self.line(&["hash-object", "-t", "tree", "/dev/null"]).await
    }
}

/// Settings that name no program and lead git nowhere else, which a repository made during the session may have.
/// `None` when that is all there is; otherwise the first setting that is something more.
pub async fn harmless_config(repo: &Git) -> Option<String> {
    const FINE: [&str; 15] = [
        "core.repositoryformatversion",
        "core.filemode",
        "core.bare",
        "core.logallrefupdates",
        "core.ignorecase",
        "core.precomposeunicode",
        "core.symlinks",
        "core.autocrlf",
        "core.eol",
        "core.quotepath",
        "init.defaultbranch",
        "user.name",
        "user.email",
        "extensions.objectformat",
        "extensions.refstorage",
    ];
    if repo.dir != repo.common {
        return Some("a repository kept somewhere else".into());
    }
    let mut c = git(&repo.top);
    c.args(["config", "--local", "--no-includes", "--null", "--name-only", "--list"]);
    let Ok(said) = run(c, LOOKING).await else {
        return Some("a configuration that can't be read".into());
    };
    if !said.ok {
        return Some("a configuration that can't be read".into());
    }
    said.out
        .split(|b| *b == 0)
        .map(String::from_utf8_lossy)
        .filter(|k| !k.is_empty())
        .find(|k| {
            let branch = k.starts_with("branch.") && [".remote", ".merge", ".rebase"].iter().any(|e| k.ends_with(e));
            let remote = k.starts_with("remote.") && [".url", ".fetch", ".pushurl"].iter().any(|e| k.ends_with(e));
            !(FINE.contains(&k.as_ref()) || branch || remote)
        })
        .map(|k| k.into_owned())
}

// ── How things stand ─────────────────────────────────────────────────────────

/// One file that changed.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Changed {
    pub path: String,
    /// What it was called before, when it was renamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `added`, `changed`, `deleted`, `renamed` or `conflict`.
    pub how: &'static str,
    pub added: u64,
    pub removed: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
    /// All of the change is in a commit already.
    pub committed: bool,
    /// The change itself, as `git diff` writes it, when it was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
}

/// One commit, in a line.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Commit {
    pub id: String,
    pub subject: String,
    /// Seconds since the epoch.
    pub at: i64,
}

/// How a working folder stands.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct State {
    /// The top of the working folder.
    pub top: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit it is at, shortened; none before the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// How many files aren't committed.
    pub uncommitted: usize,
    /// What changed: since the last commit, or, in a worktree of a session's own, since it parted from the person's
    /// branch.
    pub files: Vec<Changed>,
    /// There are more changed files than are listed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    /// The commits since it parted from the person's branch, newest first (a worktree of a session's own).
    pub commits: Vec<Commit>,
    /// A merge or a rebase that stopped partway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unfinished: Option<&'static str>,
}

/// An index of its own, in which the files git doesn't know yet count as new ones, so that one comparison shows
/// everything. The repository's own index is left alone.
struct SpareIndex(PathBuf);

impl SpareIndex {
    fn new(repo: &Git) -> Option<SpareIndex> {
        static N: AtomicU32 = AtomicU32::new(0);
        // Not in the temporary folder, where a command in the sandbox could put something in its place.
        let dir = data_dir()?.join("git");
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!(
            "{}-{}.index",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        match std::fs::copy(repo.dir.join("index"), &path) {
            Ok(_) => Some(SpareIndex(path)),
            // Nothing was ever added.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(SpareIndex(path)),
            Err(_) => None,
        }
    }
}

impl Drop for SpareIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("index.lock"));
    }
}

/// How the working folder stands, compared with `since` (or the last commit); with `patches`, what changed in each
/// file too.
pub async fn state(repo: &Git, since: Option<&str>, patches: bool) -> Result<State, String> {
    let head = repo.head().await;
    let mut state = State {
        top: repo.top.display().to_string(),
        branch: repo.branch().await,
        head: head.as_ref().map(|h| h.chars().take(8).collect()),
        unfinished: repo.unfinished(),
        ..State::default()
    };
    let last = match &head {
        Some(h) => h.clone(),
        None => repo.empty_tree().await.ok_or("git can't be used in this folder")?,
    };
    let base = since.map_or_else(|| last.clone(), str::to_string);
    let index = SpareIndex::new(repo);
    if let Some(index) = &index {
        let mut c = repo.looking().await;
        c.env("GIT_INDEX_FILE", &index.0)
            .args(["add", "--intent-to-add", "--ignore-errors", "--", "."]);
        // A file it can't read is left out rather than hiding all the others.
        let _ = run(c, LOOKING).await?;
    }
    let compare = async |with: &str, how: &[&str]| -> Result<Vec<u8>, String> {
        let mut c = repo.looking().await;
        if let Some(index) = &index {
            c.env("GIT_INDEX_FILE", &index.0);
        }
        c.args(["diff", "--no-ext-diff", "--no-textconv", "--no-color", "-M"])
            .args(["--ignore-submodules=dirty", "--src-prefix=a/", "--dst-prefix=b/"])
            .args(how)
            .args([with, "--"]);
        Ok(run(c, LOOKING).await?.or_why()?.out)
    };
    let (mut files, more) = read_raw(&compare(&base, &["--raw", "-z"]).await?);
    state.more = more;
    count_lines(&compare(&base, &["--numstat", "-z"]).await?, &mut files);
    if base == last {
        state.uncommitted = files.len();
    } else {
        let (open, _) = read_raw(&compare(&last, &["--raw", "-z", "--no-renames"]).await?);
        state.uncommitted = open.len();
        let open: HashSet<&str> = open.iter().map(|f| f.path.as_str()).collect();
        for f in &mut files {
            f.committed = !open.contains(f.path.as_str()) && !f.from.as_deref().is_some_and(|p| open.contains(p));
        }
        state.commits = commits(repo, &base).await;
    }
    if patches && !files.is_empty() {
        add_patches(&compare(&base, &["--patch"]).await?, &mut files);
    }
    state.files = files;
    Ok(state)
}

/// The commits after `since`, newest first.
pub async fn commits(repo: &Git, since: &str) -> Vec<Commit> {
    let (range, most) = (format!("{since}..HEAD"), format!("--max-count={COMMITS}"));
    let Ok(said) = repo
        .look(&[
            "log",
            "--no-show-signature",
            "--no-color",
            &most,
            "--format=%h%x09%ct%x09%s",
            &range,
        ])
        .await
    else {
        return Vec::new();
    };
    said.text()
        .lines()
        .filter_map(|l| {
            let mut parts = l.splitn(3, '\t');
            Some(Commit {
                id: parts.next()?.into(),
                at: parts.next()?.parse().ok()?,
                subject: parts.next()?.into(),
            })
        })
        .collect()
}

/// `git diff --raw -z`: the files that changed, and whether there were more than are kept.
fn read_raw(out: &[u8]) -> (Vec<Changed>, bool) {
    let mut files: Vec<Changed> = Vec::new();
    let mut parts = out.split(|b| *b == 0);
    while let Some(head) = parts.next() {
        let Some(letter) = head.rsplit(|b| *b == b' ').next().and_then(|s| s.first().copied()) else {
            continue;
        };
        let Some(first) = parts.next() else { break };
        let first = String::from_utf8_lossy(first).into_owned();
        let (path, from, how) = match letter {
            b'R' | b'C' => {
                let Some(to) = parts.next() else { break };
                let from = (letter == b'R').then_some(first);
                (
                    String::from_utf8_lossy(to).into_owned(),
                    from,
                    if letter == b'R' { "renamed" } else { "added" },
                )
            }
            b'A' => (first, None, "added"),
            b'D' => (first, None, "deleted"),
            b'U' => (first, None, "conflict"),
            _ => (first, None, "changed"),
        };
        // A file in conflict is listed twice: once as such, and once as changed.
        if let Some(f) = files.iter_mut().find(|f| f.path == path) {
            if how == "conflict" {
                f.how = how;
            }
            continue;
        }
        if files.len() == FILES {
            return (files, true);
        }
        files.push(Changed {
            path,
            from,
            how,
            ..Changed::default()
        });
    }
    (files, false)
}

/// `git diff --numstat -z`: how many lines each file gained and lost.
fn count_lines(out: &[u8], files: &mut [Changed]) {
    let mut parts = out.split(|b| *b == 0);
    while let Some(entry) = parts.next() {
        let entry = String::from_utf8_lossy(entry).into_owned();
        let mut cols = entry.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        // A renamed file's two names follow by themselves.
        let path = if path.is_empty() {
            let _ = parts.next();
            parts
                .next()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .unwrap_or_default()
        } else {
            path.to_string()
        };
        if let Some(f) = files.iter_mut().find(|f| f.path == path) {
            f.binary = added == "-";
            f.added = added.parse().unwrap_or(0);
            f.removed = removed.parse().unwrap_or(0);
        }
    }
}

/// `git diff --patch`: each file's part of it, in the order the files are listed in.
fn add_patches(out: &[u8], files: &mut [Changed]) {
    let text = String::from_utf8_lossy(out);
    let mut starts: Vec<usize> = text.match_indices("\ndiff --git ").map(|(i, _)| i + 1).collect();
    if text.starts_with("diff --git ") {
        starts.insert(0, 0);
    }
    let mut left = PATCHES;
    let mut at = 0;
    for f in files.iter_mut() {
        // The parts and the files are in the same order, but a file in conflict may have no part.
        let Some(found) = (at..starts.len()).find(|i| {
            let line = text[starts[*i]..].lines().next().unwrap_or("");
            line.ends_with(&format!("b/{}", f.path)) || line.ends_with(&format!("b/{}\"", f.path))
        }) else {
            continue;
        };
        at = found + 1;
        let part = &text[starts[found]..starts.get(at).copied().unwrap_or(text.len())];
        if f.binary || part.len() > PATCH || part.len() > left {
            continue;
        }
        left -= part.len();
        f.patch = Some(part.trim_end_matches('\n').to_string());
    }
}

// ── Committing ───────────────────────────────────────────────────────────────

/// The repository's own check before a commit (its `pre-commit` hook), run in the sandbox: it is often a script in
/// the project, which a model may have changed. An error is what it printed when it refused.
pub async fn check_commit(repo: &Git, sandbox: &Sandbox) -> Result<(), String> {
    if repo.hooks(&["pre-commit"]).await.is_empty() {
        return Ok(());
    }
    let mut c = sandbox.command("git hook run --ignore-missing pre-commit 2>&1", &repo.top);
    c.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(unix)]
    c.process_group(0);
    let said = run(c, CHECKING).await?;
    if said.ok {
        return Ok(());
    }
    let mut why = said.everything();
    if why.contains("index.lock") || why.contains("Read-only file system") {
        why.push_str(
            "\n(The check runs in the sandbox, where it can't change .git. One that adds files to the commit by \
             itself can't work there; what it changed in the files can be added and committed again.)",
        );
    }
    Err(format!(
        "The repository's check before a commit (pre-commit) refused it:\n{why}"
    ))
}

/// The hooks at these points that weren't run, said in a sentence; None when there are none.
pub async fn hooks_not_run(repo: &Git, names: &[&'static str]) -> Option<String> {
    let there = repo.hooks(names).await;
    (!there.is_empty()).then(|| {
        format!(
            "The repository has a hook that wasn't run, because hooks don't run outside the sandbox: {}.",
            there.join(", ")
        )
    })
}

/// Commit everything that changed in the working folder, with `message`. Returns the new commit.
pub async fn commit(repo: &Git, message: &str, sandbox: &Sandbox) -> Result<Commit, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("A commit needs a message.".into());
    }
    if let Some(what) = repo.unfinished()
        && what != "merge"
    {
        return Err(format!(
            "A {what} stopped partway here. Finish it first, or give it up."
        ));
    }
    if repo.line(&["ls-files", "--unmerged"]).await.is_some() {
        return Err("Both sides of a merge changed the same lines, and that isn't settled yet.".into());
    }
    repo.change(&["add", "--all", "--", "."], CHANGING).await?.or_why()?;
    let staged = repo.look(&["diff", "--cached", "--quiet", "--no-ext-diff"]).await?;
    if staged.ok && repo.unfinished().is_none() {
        return Err("There is nothing to commit: everything is committed already.".into());
    }
    check_commit(repo, sandbox).await?;
    repo.change(&["commit", "--quiet", "-m", message], CHANGING)
        .await?
        .or_why()?;
    let line = repo
        .line(&[
            "log",
            "-1",
            "--no-show-signature",
            "--no-color",
            "--format=%h%x09%ct%x09%s",
        ])
        .await
        .unwrap_or_default();
    let mut parts = line.splitn(3, '\t');
    Ok(Commit {
        id: parts.next().unwrap_or("").into(),
        at: parts.next().and_then(|a| a.parse().ok()).unwrap_or(0),
        subject: parts.next().unwrap_or("").into(),
    })
}

/// A path as git prints it with `-z`, from bytes (not every name is UTF-8).
pub(crate) fn paths_in(out: &[u8]) -> Vec<PathBuf> {
    out.split(|b| *b == 0).filter(|p| !p.is_empty()).map(path_of).collect()
}

/// Two folders are the same one, whatever links lead there.
pub(crate) fn same(a: &Path, b: &Path) -> bool {
    a.as_os_str().as_bytes() == b.as_os_str().as_bytes() || paths::real(a) == paths::real(b)
}
