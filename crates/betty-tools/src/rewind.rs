//! What each request changed in the files, so that going back to an earlier one can put them back: changes made by
//! commands as well as by the file tools, and after a session was carried on (`docs/rewind.md`).
//!
//! Betty can't see inside a command. So before and after each call that may change files, the project's folder is
//! looked through, and a copy is kept of every file it holds, by the hash of its content, in Betty's data folder.
//! Files whose size, times and inode haven't changed aren't read again, so looking costs little after the first time.
//! What differs between the two looks is what the call changed.
//!
//! A file is only put back when it is still as the last call left it, and nobody else touched it between the calls.
//! Anything else is the person's, or somebody's, and is left alone and named. What is written over is itself kept
//! until the next request, so a rewind can be taken back.
//!
//! The record of changes is kept beside the session's log (`<session>.changes`, one JSON object per line).

use crate::{args, files::open_regular, paths, place, readonly::only_looks};
use betty_core::{
    BoxFuture, Event, HookVerdict, Hooks, LeftAlone, PutBack, Sink, Tool, ToolCall, ToolCtx, ToolKind, ToolOutput,
    ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// The largest file a copy is kept of.
const MAX_FILE: u64 = 20 * 1024 * 1024;
/// The most that one session copies.
const MAX_COPIED: u64 = 500 * 1024 * 1024;
/// The most files a folder may hold for commands' changes to be followed.
const MAX_FILES: usize = 20_000;
/// The most that is kept for one project, over all its sessions.
const MAX_KEPT: u64 = 2 * 1024 * 1024 * 1024;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How long copies are kept.
const KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A file that changed this shortly before it was read may change again without its times showing it.
const UNSETTLED: Duration = Duration::from_secs(2);
/// How long after a call was stopped its changes are looked for: its processes get half a second to end.
const STOPPED: Duration = Duration::from_millis(700);
/// Folders that are left out where no `.gitignore` says so: they hold what a command can make again.
const HEAVY: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".gradle",
    ".tox",
];

/// What was at a path.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kept {
    /// A file, whose content is kept under this hash.
    File { hash: String, mode: u32 },
    /// A symbolic link, and where it leads.
    Link(String),
    /// A file no copy was kept of: too large, or too much was copied already.
    Large { len: u64, modified: u128, inode: u64 },
    /// A folder, a pipe or the like.
    Other,
}

/// One path that a call changed. `None`: nothing was there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Change {
    path: PathBuf,
    old: Option<Kept>,
    new: Option<Kept>,
}

/// What one call did.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Did {
    changes: Vec<Change>,
    /// Folders it made.
    folders: Vec<PathBuf>,
    /// It ran a command, which may have changed what isn't looked at.
    command: bool,
    /// The git command it ran on the repository.
    git: Option<String>,
    /// Another tool with effects of its own, such as an MCP server's.
    tool: Option<String>,
    /// The folder couldn't be looked through, so its changes aren't known.
    unseen: bool,
}

/// One request, and what was done for it.
#[derive(Clone, Debug, PartialEq)]
struct Asked {
    turn: u32,
    /// Tells it from others when a session is carried on.
    hash: String,
    did: Vec<Did>,
}

/// What going back would do, or did, to the files.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub files: Vec<PutBack>,
    pub left: Vec<LeftAlone>,
    /// What can't be undone, in sentences.
    pub cannot: Vec<String>,
}

struct Step {
    path: PathBuf,
    now: Option<Kept>,
    to: Option<Kept>,
}

/// The last rewind, for taking it back.
struct Undone {
    asked: Vec<Asked>,
    steps: Vec<Step>,
}

#[derive(Clone, PartialEq)]
struct Stamp {
    len: u64,
    modified: u128,
    changed: u128,
    inode: u64,
    mode: u32,
}

#[derive(Default)]
struct Inner {
    asked: Vec<Asked>,
    /// What was read before, when it was read, and what it was.
    read: HashMap<PathBuf, (Stamp, u128, Kept)>,
    copied: u64,
    undone: Option<Undone>,
    /// The folder has too many files to follow. It isn't counted again in this session.
    too_many: bool,
    /// Looking for what a stopped call changed.
    pending: Option<std::thread::JoinHandle<()>>,
}

/// The files of a folder at one moment.
#[derive(Default)]
struct Look {
    files: BTreeMap<PathBuf, Kept>,
    folders: BTreeSet<PathBuf>,
    /// There are too many to follow.
    unseen: bool,
}

impl Look {
    fn unseen() -> Look {
        Look {
            unseen: true,
            ..Look::default()
        }
    }
}

/// What of the files a call may change.
#[derive(Clone)]
enum Scope {
    /// One file, by its real path.
    File(PathBuf),
    /// Anything in the project's folder.
    Folder,
}

/// The record of one session's changes. See the module's documentation.
pub struct Rewind {
    /// The project's folder, links followed.
    root: PathBuf,
    /// Where copies are kept.
    store: PathBuf,
    /// The record beside the session's log; none when the session isn't saved.
    record: Option<PathBuf>,
    /// The project says itself what git ignores.
    in_git: bool,
    /// It is the person's home folder, or holds it: all their files, rather than a project's.
    is_home: bool,
    inner: Mutex<Inner>,
}

fn nanos(t: std::io::Result<SystemTime>) -> u128 {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn stamp(meta: &std::fs::Metadata) -> Stamp {
    #[cfg(unix)]
    let (changed, inode, mode) = {
        use std::os::unix::fs::MetadataExt;
        let changed = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
        (u128::try_from(changed).unwrap_or(0), meta.ino(), meta.mode() & 0o777)
    };
    #[cfg(not(unix))]
    let (changed, inode, mode) = (nanos(meta.modified()), 0, 0o644);
    Stamp {
        len: meta.len(),
        modified: nanos(meta.modified()),
        changed,
        inode,
        mode,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hash_of_request(text: &str) -> String {
    hash(text.as_bytes())[..16].to_string()
}

/// Only the person may look into a folder that holds copies of their files.
fn private_folder(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl Rewind {
    /// Follow what is changed in `project`. `data` is Betty's data folder, and `record` the file for what was
    /// changed (none keeps it only for this session, copies included).
    pub fn new(project: &Path, data: &Path, record: Option<PathBuf>) -> std::io::Result<Arc<Rewind>> {
        let root = paths::real(project);
        let all = data.join("rewind");
        let name = hash(root.as_os_str().as_encoded_bytes())[..16].to_string();
        let store = match &record {
            Some(_) => all.join(name),
            None => all.join(format!(
                "unsaved-{}-{}",
                std::process::id(),
                nanos(Ok(SystemTime::now()))
            )),
        };
        if let Some(folder) = record.as_deref().and_then(Path::parent) {
            std::fs::create_dir_all(folder)?;
        }
        private_folder(&all)?;
        private_folder(&store)?;
        let this = Rewind {
            is_home: paths::home().is_some_and(|h| paths::real(&h).starts_with(&root)),
            in_git: root.ancestors().any(|a| a.join(".git").exists()),
            root,
            store: store.clone(),
            record,
            inner: Mutex::new(Inner::default()),
        };
        if let Some(asked) = this.record.as_deref().and_then(read_record) {
            this.lock().asked = asked;
        }
        std::thread::spawn(move || tidy(&all, &store));
        Ok(Arc::new(this))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A request begins: what is done from here on belongs to it, and the last rewind can't be taken back any more.
    pub fn request(&self, turn: u32, text: &str) {
        self.settled();
        let mut inner = self.lock();
        inner.undone = None;
        let hash = hash_of_request(text);
        self.write(&json!({ "request": { "turn": turn, "hash": hash } }));
        inner.asked.push(Asked {
            turn,
            hash,
            did: Vec::new(),
        });
    }

    /// The session was carried on. Its conversation numbers the requests anew, and compaction may have left some
    /// out: `requests` holds the ones it still has, each with its turn. What was done for a request that is gone
    /// goes with the one before it.
    pub fn carried_on(&self, requests: &[(u32, String)]) {
        let mut inner = self.lock();
        // Matched from the end, because what is missing is missing at the start.
        let mut turns = vec![None; inner.asked.len()];
        let mut upto = inner.asked.len();
        for (turn, text) in requests.iter().rev() {
            let hash = hash_of_request(text);
            let Some(at) = inner.asked[..upto].iter().rposition(|a| a.hash == hash) else {
                continue;
            };
            turns[at] = Some(*turn);
            upto = at;
        }
        let mut turn = 0;
        for (a, known) in inner.asked.iter_mut().zip(turns) {
            turn = known.unwrap_or(turn);
            a.turn = turn;
        }
        self.rewrite(&inner.asked);
    }

    // ── Following a call ─────────────────────────────────────────────────────

    /// Do `work`, and note what it changed under the request `turn`. When it is dropped partway (the person stopped
    /// it, or it took too long), what it had changed by then is noted all the same.
    async fn around<T>(self: &Arc<Self>, turn: u32, scope: Scope, did: Did, work: impl Future<Output = T>) -> T {
        let (this, look) = (self.clone(), scope.clone());
        let before = tokio::task::spawn_blocking(move || {
            this.settled();
            this.look(&look)
        })
        .await
        .unwrap_or_default();
        let mut open = Open {
            of: self.clone(),
            turn,
            scope,
            did,
            before: Some(before),
        };
        let out = work.await;
        if let Some(before) = open.before.take() {
            let (this, scope, did) = (self.clone(), open.scope.clone(), std::mem::take(&mut open.did));
            let _ = tokio::task::spawn_blocking(move || this.close(turn, &scope, did, before)).await;
        }
        out
    }

    /// Wait until what a stopped call changed is noted.
    fn settled(&self) {
        let pending = self.lock().pending.take();
        if let Some(p) = pending {
            let _ = p.join();
        }
    }

    fn close(&self, turn: u32, scope: &Scope, mut did: Did, before: Look) {
        let after = self.look(scope);
        did.unseen = before.unseen || after.unseen;
        if !did.unseen {
            for path in before
                .files
                .keys()
                .chain(after.files.keys().filter(|p| !before.files.contains_key(*p)))
            {
                let (old, new) = (before.files.get(path), after.files.get(path));
                if old != new {
                    did.changes.push(Change {
                        path: path.clone(),
                        old: old.cloned(),
                        new: new.cloned(),
                    });
                }
            }
            did.folders = after.folders.difference(&before.folders).cloned().collect();
        }
        if did == Did::default() {
            return;
        }
        let mut inner = self.lock();
        if !inner.asked.iter().any(|a| a.turn == turn) {
            self.write(&json!({ "request": { "turn": turn, "hash": "" } }));
            inner.asked.push(Asked {
                turn,
                hash: String::new(),
                did: Vec::new(),
            });
        }
        self.write(&json!({ "turn": turn, "did": did }));
        if let Some(a) = inner.asked.iter_mut().rev().find(|a| a.turn == turn) {
            a.did.push(did);
        }
    }

    /// The request being worked on, for the hooks, which aren't told.
    fn current(&self) -> Option<(u32, bool)> {
        self.lock().asked.last().map(|a| (a.turn, !a.did.is_empty()))
    }

    // ── Looking ──────────────────────────────────────────────────────────────

    fn look(&self, scope: &Scope) -> Look {
        let mut look = Look::default();
        let mut inner = self.lock();
        let inner = &mut *inner;
        match scope {
            Scope::File(path) => {
                // The folders that writing it would make.
                let mut folder = path.parent();
                while let Some(f) = folder.filter(|f| f.starts_with(&self.root) || !f.exists()) {
                    if f.is_dir() {
                        look.folders.insert(f.to_path_buf());
                    }
                    folder = f.parent();
                }
                if let Some(kept) = self.at(inner, path) {
                    look.files.insert(path.clone(), kept);
                }
            }
            Scope::Folder if inner.too_many || self.is_home => return Look::unseen(),
            Scope::Folder => {
                let heavy = !self.in_git;
                let store = self.store.parent().map(Path::to_path_buf).unwrap_or_default();
                let walk = ignore::WalkBuilder::new(&self.root)
                    .hidden(false)
                    .ignore(false)
                    .require_git(false)
                    .filter_entry(move |e| {
                        let name = e.file_name();
                        name != ".git"
                            && e.path() != store
                            && !(heavy && e.depth() > 0 && HEAVY.iter().any(|h| name == *h))
                    })
                    .build();
                // Counted before anything is copied.
                let mut files = Vec::new();
                for entry in walk.flatten().skip(1) {
                    let is_folder = entry.file_type().is_some_and(|t| t.is_dir());
                    let path = entry.into_path();
                    // One whose name isn't text can't be written down.
                    if path.to_str().is_none() {
                        continue;
                    }
                    if is_folder {
                        look.folders.insert(path);
                    } else if files.len() < MAX_FILES {
                        files.push(path);
                    } else {
                        inner.too_many = true;
                        return Look::unseen();
                    }
                }
                for path in files {
                    if let Some(kept) = self.at(inner, &path) {
                        look.files.insert(path, kept);
                    }
                }
            }
        }
        look
    }

    /// What is at a path now, with a copy kept of it.
    fn at(&self, inner: &mut Inner, path: &Path) -> Option<Kept> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        if meta.file_type().is_symlink() {
            let to = std::fs::read_link(path).ok()?;
            return Some(to.to_str().map_or(Kept::Other, |t| Kept::Link(t.to_string())));
        }
        if !meta.is_file() {
            return Some(Kept::Other);
        }
        let now = nanos(Ok(SystemTime::now()));
        let outside = stamp(&meta);
        if let Some((s, read, kept)) = inner.read.get(path)
            && *s == outside
            && outside.changed.max(outside.modified) + UNSETTLED.as_nanos() < *read
        {
            return Some(kept.clone());
        }
        let kept = self.copy(inner, path, &outside).unwrap_or(Kept::Large {
            len: outside.len,
            modified: outside.modified,
            inode: outside.inode,
        });
        inner.read.insert(path.to_path_buf(), (outside, now, kept.clone()));
        Some(kept)
    }

    /// Keep a copy of a file, if it isn't too large.
    fn copy(&self, inner: &mut Inner, path: &Path, outside: &Stamp) -> Option<Kept> {
        if outside.len > MAX_FILE {
            return None;
        }
        let mut bytes = Vec::with_capacity(outside.len as usize);
        let file = open_regular(path).ok()?;
        file.take(MAX_FILE + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_FILE {
            return None;
        }
        let hash = hash(&bytes);
        let object = self.object(&hash);
        match std::fs::metadata(&object) {
            // Used again: it is kept from now on.
            Ok(m) if m.len() == bytes.len() as u64 => {
                if m.modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > DAY)
                    && let Ok(f) = std::fs::File::options().append(true).open(&object)
                {
                    let _ = f.set_modified(SystemTime::now());
                }
            }
            _ => {
                if inner.copied + bytes.len() as u64 > MAX_COPIED {
                    return None;
                }
                let folder = object.parent()?;
                std::fs::create_dir_all(folder).ok()?;
                let new = folder.join(format!("{hash}.{}", std::process::id()));
                std::fs::write(&new, &bytes)
                    .and_then(|()| std::fs::rename(&new, &object))
                    .ok()?;
                inner.copied += bytes.len() as u64;
            }
        }
        Some(Kept::File {
            hash,
            mode: outside.mode,
        })
    }

    fn object(&self, hash: &str) -> PathBuf {
        self.store.join(&hash[..2]).join(&hash[2..])
    }

    /// A copy, if it is still there and whole.
    fn kept(&self, hash_: &str) -> Option<Vec<u8>> {
        if hash_.len() != 64 || !hash_.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        std::fs::read(self.object(hash_)).ok().filter(|b| hash(b) == hash_)
    }

    // ── Going back ───────────────────────────────────────────────────────────

    /// What going back to before the request `turn` would do to the files.
    pub fn plan(&self, turn: u32) -> Plan {
        self.settled();
        let mut inner = self.lock();
        self.work_out(&mut inner, turn).0
    }

    fn shown(&self, path: &Path) -> String {
        path.strip_prefix(&self.root).unwrap_or(path).display().to_string()
    }

    fn work_out(&self, inner: &mut Inner, turn: u32) -> (Plan, Vec<Step>) {
        let since: Vec<Did> = inner
            .asked
            .iter()
            .filter(|a| a.turn >= turn)
            .flat_map(|a| a.did.iter().cloned())
            .collect();
        // Each path's changes, in order.
        let mut paths: Vec<(PathBuf, Vec<Change>)> = Vec::new();
        let mut at: HashMap<PathBuf, usize> = HashMap::new();
        for c in since.iter().flat_map(|d| &d.changes) {
            let i = *at.entry(c.path.clone()).or_insert_with(|| {
                paths.push((c.path.clone(), Vec::new()));
                paths.len() - 1
            });
            paths[i].1.push(c.clone());
        }
        let mut plan = Plan::default();
        let mut steps = Vec::new();
        for (path, changes) in paths {
            let (Some(first), Some(last)) = (changes.first(), changes.last()) else {
                continue;
            };
            let now = self.at(inner, &path);
            let to = first.old.clone();
            if now == to {
                continue;
            }
            let shown = self.shown(&path);
            let why = if now != last.new {
                Some("it was changed after that, by you or another program")
            } else if changes.windows(2).any(|w| w[0].new != w[1].old) {
                Some("you or another program changed it in between")
            } else if matches!(now, Some(Kept::Large { .. })) {
                Some("it is too large to keep a copy of")
            } else {
                match &to {
                    Some(Kept::Large { .. }) => Some("it was too large to keep a copy of"),
                    Some(Kept::Other) => Some("it wasn't a file before"),
                    Some(Kept::File { hash, .. }) if self.kept(hash).is_none() => Some("its copy is no longer there"),
                    _ if matches!(now, Some(Kept::Other)) => Some("it isn't a file now"),
                    _ if !in_place(&path) => Some("a folder on the way to it is now a link to somewhere else"),
                    _ => None,
                }
            };
            if let Some(why) = why {
                plan.left.push(LeftAlone {
                    path: shown,
                    why: why.into(),
                });
                continue;
            }
            plan.files.push(PutBack {
                path: shown,
                how: match (&now, &to) {
                    (_, None) => "removed",
                    (None, _) => "brought_back",
                    _ => "put_back",
                }
                .into(),
            });
            steps.push(Step { path, now, to });
        }
        plan.files.sort_by(|a, b| a.path.cmp(&b.path));
        plan.left.sort_by(|a, b| a.path.cmp(&b.path));
        plan.cannot = self.cannot(&since);
        (plan, steps)
    }

    fn cannot(&self, since: &[Did]) -> Vec<String> {
        let mut out = Vec::new();
        let mut git: Vec<&str> = since.iter().filter_map(|d| d.git.as_deref()).collect();
        git.dedup();
        if !git.is_empty() {
            out.push(format!(
                "What git did stays done, commits and branches included: {}.",
                listed(&git)
            ));
        }
        let tools: BTreeSet<&str> = since.iter().filter_map(|d| d.tool.as_deref()).collect();
        if !tools.is_empty() {
            let tools: Vec<&str> = tools.into_iter().collect();
            out.push(format!(
                "What these tools did outside the project's files stays done: {}.",
                listed(&tools)
            ));
        }
        if since.iter().any(|d| d.unseen) {
            out.push(format!(
                "This is your home folder, or has more than {MAX_FILES} files. That is too much to keep copies of, so what \
                 commands changed isn't put back."
            ));
        } else if since.iter().any(|d| d.command) {
            out.push(if self.in_git {
                "If a command changed files that git ignores, or anything outside this folder, that stays as it is."
                    .into()
            } else {
                "If a command changed installed packages, build output, or anything outside this folder, that stays as \
                 it is."
                    .into()
            });
        }
        out
    }

    /// Put the files back as they were before the request `turn`. Returns what was done.
    pub fn go_back(&self, turn: u32) -> Plan {
        self.settled();
        let mut inner = self.lock();
        let (mut plan, steps) = self.work_out(&mut inner, turn);
        let mut done = Vec::new();
        for s in steps {
            match self.put(&s.path, s.to.as_ref()) {
                Ok(()) => done.push(s),
                Err(e) => {
                    let shown = self.shown(&s.path);
                    plan.files.retain(|f| f.path != shown);
                    plan.left.push(LeftAlone {
                        path: shown,
                        why: format!("it couldn't be written: {e}"),
                    });
                }
            }
        }
        // The folders that were made, once they are empty: the deepest first.
        let mut folders: Vec<PathBuf> = inner
            .asked
            .iter()
            .filter(|a| a.turn >= turn)
            .flat_map(|a| a.did.iter().flat_map(|d| d.folders.iter().cloned()))
            .collect();
        folders.sort_by_key(|f| std::cmp::Reverse(f.components().count()));
        for f in folders.iter().filter(|f| in_place(f)) {
            let _ = std::fs::remove_dir(f);
        }
        let at = inner
            .asked
            .iter()
            .position(|a| a.turn >= turn)
            .unwrap_or(inner.asked.len());
        let asked = inner.asked.split_off(at);
        self.rewrite(&inner.asked);
        inner.undone = Some(Undone { asked, steps: done });
        plan
    }

    /// Take the last rewind back: the files that it changed are again as they were before it, unless somebody has
    /// changed them since. None when there is nothing to take back.
    pub fn forward(&self) -> Option<Plan> {
        let mut inner = self.lock();
        let undone = inner.undone.take()?;
        let mut plan = Plan::default();
        for s in &undone.steps {
            let shown = self.shown(&s.path);
            let why = if self.at(&mut inner, &s.path) != s.to {
                Some("it was changed after that, by you or another program".to_string())
            } else if !in_place(&s.path) {
                Some("a folder on the way to it is now a link to somewhere else".to_string())
            } else {
                self.put(&s.path, s.now.as_ref())
                    .err()
                    .map(|e| format!("it couldn't be written: {e}"))
            };
            match why {
                Some(why) => plan.left.push(LeftAlone { path: shown, why }),
                None => plan.files.push(PutBack {
                    path: shown,
                    how: match (&s.to, &s.now) {
                        (_, None) => "removed",
                        (None, _) => "brought_back",
                        _ => "put_back",
                    }
                    .into(),
                }),
            }
        }
        inner.asked.extend(undone.asked);
        self.rewrite(&inner.asked);
        Some(plan)
    }

    /// Make what is at `path` what was kept, at that path and through no link (see [`place`]).
    fn put(&self, path: &Path, what: Option<&Kept>) -> std::io::Result<()> {
        // A link that is there goes, and what it leads to stays.
        #[cfg(unix)]
        match place::remove_link(path) {
            // The folder it was in is gone too.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            other => other?,
        }
        match what {
            None => match place::remove(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
            Some(Kept::File { hash, mode }) => {
                let bytes = self
                    .kept(hash)
                    .ok_or_else(|| std::io::Error::other("its copy is no longer there"))?;
                place::write(path, &bytes)?;
                #[cfg(unix)]
                place::permit(path, *mode)?;
                #[cfg(not(unix))]
                let _ = mode;
                Ok(())
            }
            #[cfg(unix)]
            Some(Kept::Link(to)) => {
                place::remove(path)?;
                place::link(Path::new(to), path)
            }
            Some(_) => Err(std::io::Error::other("it isn't a file")),
        }
    }

    // ── The record ───────────────────────────────────────────────────────────

    /// Add a line to the record. One that can't be written mustn't stop the work.
    fn write(&self, line: &Value) {
        if let Some(path) = &self.record
            && let Ok(mut f) = private_file(path, true)
        {
            let _ = f.write_all(format!("{line}\n").as_bytes());
        }
    }

    /// Write the whole record anew, beside the old one and then in its place.
    fn rewrite(&self, asked: &[Asked]) {
        let Some(path) = &self.record else { return };
        let mut text = String::new();
        for a in asked {
            text.push_str(&format!(
                "{}\n",
                json!({ "request": { "turn": a.turn, "hash": a.hash } })
            ));
            for d in &a.did {
                text.push_str(&format!("{}\n", json!({ "turn": a.turn, "did": d })));
            }
        }
        let new = path.with_extension("changes.new");
        let _ = private_file(&new, false)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .and_then(|()| std::fs::rename(&new, path));
    }

    /// The session has ended. The copies of one that isn't saved go with it.
    pub fn end(&self) {
        self.settled();
        if self.record.is_none() {
            let _ = std::fs::remove_dir_all(&self.store);
        }
    }
}

fn private_file(path: &Path, append: bool) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::File::options();
    o.create(true).write(true).append(append).truncate(!append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// A few of them, joined for a sentence.
fn listed(all: &[&str]) -> String {
    let shown: Vec<&str> = all.iter().take(4).copied().collect();
    match all.len() - shown.len() {
        0 => shown.join("; "),
        more => format!("{}; and {more} more", shown.join("; ")),
    }
}

/// The path leads where it says: none of the folders on the way is a link.
fn in_place(path: &Path) -> bool {
    path.parent().is_some_and(|p| paths::real(p) == p)
}

fn read_record(path: &Path) -> Option<Vec<Asked>> {
    #[derive(Deserialize)]
    struct Head {
        turn: u32,
        hash: String,
    }
    #[derive(Deserialize)]
    struct Line {
        request: Option<Head>,
        turn: Option<u32>,
        did: Option<Did>,
    }
    let text = std::fs::read_to_string(path).ok()?;
    let mut asked: Vec<Asked> = Vec::new();
    // A line cut short by a crash is left out.
    for line in text.lines().filter_map(|l| serde_json::from_str::<Line>(l).ok()) {
        if let Some(h) = line.request {
            asked.push(Asked {
                turn: h.turn,
                hash: h.hash,
                did: Vec::new(),
            });
        }
        if let (Some(turn), Some(did)) = (line.turn, line.did)
            && let Some(a) = asked.iter_mut().rev().find(|a| a.turn == turn)
        {
            a.did.push(did);
        }
    }
    Some(asked)
}

/// Delete the copies nothing has used for a long time, and the oldest ones when there are too many. Once a day.
fn tidy(all: &Path, store: &Path) {
    let age = |m: &std::fs::Metadata| m.modified().ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
    let list = |p: &Path| std::fs::read_dir(p).into_iter().flatten().flatten();
    // What an unsaved session left behind when it was killed.
    for e in list(all).filter(|e| e.file_name().to_string_lossy().starts_with("unsaved-")) {
        if e.path() != store && e.metadata().is_ok_and(|m| age(&m) > 2 * DAY) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    let mark = store.join("tidied");
    if std::fs::metadata(&mark).is_ok_and(|m| age(&m) < DAY) {
        return;
    }
    let _ = std::fs::write(&mark, "");
    let mut objects: Vec<(Duration, u64, PathBuf)> = list(store)
        .filter(|e| e.path().is_dir())
        .flat_map(|d| list(&d.path()))
        .filter_map(|e| e.metadata().ok().map(|m| (age(&m), m.len(), e.path())))
        .collect();
    objects.sort_by_key(|(age, ..)| *age);
    let mut kept = 0;
    for (age, len, path) in objects {
        kept += len;
        if age > KEEP || (kept > MAX_KEPT && age > DAY) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A call that is being followed. Dropped before it was closed, it sees to that by itself.
struct Open {
    of: Arc<Rewind>,
    turn: u32,
    scope: Scope,
    did: Did,
    before: Option<Look>,
}

impl Drop for Open {
    fn drop(&mut self) {
        let Some(before) = self.before.take() else { return };
        let (of, turn, scope, did) = (
            self.of.clone(),
            self.turn,
            self.scope.clone(),
            std::mem::take(&mut self.did),
        );
        let look = std::thread::spawn(move || {
            std::thread::sleep(STOPPED);
            of.close(turn, &scope, did, before);
        });
        self.of.lock().pending = Some(look);
    }
}

// ── Between the loop and the tools ───────────────────────────────────────────

/// A tool whose calls are followed.
struct Followed {
    tool: Arc<dyn Tool>,
    rewind: Arc<Rewind>,
}

impl Followed {
    /// What a call may change and what to note about it; None for one that changes no files.
    fn scope(&self, call: &Value, ctx: &ToolCtx) -> Option<(Scope, Did)> {
        let subject = self.tool.subject(call);
        let name = self.tool.spec().name;
        match self.tool.kind() {
            // The file the change was approved for, wherever its path leads by now.
            ToolKind::Edit if ctx.target.is_some() => Some((Scope::File(ctx.target.clone()?), Did::default())),
            ToolKind::Edit => {
                let path = subject.or_else(|| args::opt_text(call, "path").map(str::to_string))?;
                let path = paths::real(&paths::resolve(&ctx.cwd, &path));
                Some((Scope::File(path), Did::default()))
            }
            // Python isn't read as a shell would read it.
            ToolKind::Execute | ToolKind::Repository
                if name != "python" && subject.as_deref().is_some_and(only_looks) =>
            {
                None
            }
            ToolKind::Execute => Some((
                Scope::Folder,
                Did {
                    command: true,
                    ..Did::default()
                },
            )),
            ToolKind::Repository => Some((
                Scope::Folder,
                Did {
                    git: subject,
                    ..Did::default()
                },
            )),
            ToolKind::Other => Some((
                Scope::Folder,
                Did {
                    tool: Some(name.trim_start_matches("mcp__").replace("__", ": ")),
                    ..Did::default()
                },
            )),
            ToolKind::Read | ToolKind::Network | ToolKind::Talk | ToolKind::Isolated => None,
        }
    }
}

impl Tool for Followed {
    fn spec(&self) -> ToolSpec {
        self.tool.spec()
    }
    fn changes_things(&self) -> bool {
        self.tool.changes_things()
    }
    fn kind(&self) -> ToolKind {
        self.tool.kind()
    }
    fn subject(&self, args: &Value) -> Option<String> {
        self.tool.subject(args)
    }
    fn target(&self, args: &Value, cwd: &Path) -> Option<PathBuf> {
        self.tool.target(args, cwd)
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        self.tool.other_names()
    }
    fn waits_for_person(&self) -> bool {
        self.tool.waits_for_person()
    }
    fn may_repeat(&self) -> bool {
        self.tool.may_repeat()
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        match self.scope(args, ctx) {
            Some((scope, did)) => Box::pin(self.rewind.around(ctx.turn, scope, did, self.tool.call(args, ctx))),
            None => self.tool.call(args, ctx),
        }
    }
}

/// The tools, with every one that may change files followed.
pub fn follow(rewind: &Arc<Rewind>, tools: Vec<Arc<dyn Tool>>) -> Vec<Arc<dyn Tool>> {
    tools
        .into_iter()
        .map(|tool| {
            if tool.changes_things() {
                Arc::new(Followed {
                    tool,
                    rewind: rewind.clone(),
                })
            } else {
                tool
            }
        })
        .collect()
}

/// The hooks, followed too: one that formats each file after an edit changes it, for the same request.
pub struct FollowedHooks {
    pub hooks: Arc<dyn Hooks>,
    pub rewind: Arc<Rewind>,
    /// The person has hooks of their own, which may change files after a call.
    pub own: bool,
    /// The tools that change nothing, after which there is nothing to follow.
    pub look_only: Vec<String>,
}

impl Hooks for FollowedHooks {
    fn before_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, HookVerdict> {
        self.hooks.before_tool(call)
    }
    fn after_tool<'a>(&'a self, call: &'a ToolCall, output: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        let work = self.hooks.after_tool(call, output);
        match self.rewind.current() {
            Some((turn, _)) if self.own && !self.look_only.contains(&call.name) => {
                Box::pin(self.rewind.around(turn, Scope::Folder, Did::default(), work))
            }
            _ => work,
        }
    }
    fn on_finish<'a>(&'a self, final_text: &'a str) -> BoxFuture<'a, Option<String>> {
        let work = self.hooks.on_finish(final_text);
        match self.rewind.current() {
            // The project's check runs only after something changed.
            Some((turn, true)) => Box::pin(self.rewind.around(turn, Scope::Folder, Did::default(), work)),
            Some((turn, false)) if self.own => Box::pin(self.rewind.around(turn, Scope::Folder, Did::default(), work)),
            _ => work,
        }
    }
    fn on_compact<'a>(&'a self, summary: &'a str) -> BoxFuture<'a, ()> {
        self.hooks.on_compact(summary)
    }
    fn keep_through_compaction<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        self.hooks.keep_through_compaction()
    }
}

/// Passes events on, and tells the record when a request begins.
pub struct FollowedSink {
    pub sink: Arc<dyn Sink>,
    pub rewind: Arc<Rewind>,
}

impl Sink for FollowedSink {
    fn emit(&self, event: Event) {
        if let Event::TurnStart { turn, text } = &event {
            self.rewind.request(*turn, text);
        }
        self.sink.emit(event);
    }
}
