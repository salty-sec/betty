//! Reading, writing and editing files, with the two guards that make edits safe, and the record that makes them
//! undoable.
//!
//! - **Read before you change.** An existing file can only be edited or overwritten after it has been read in this
//!   session, so the model never changes a file it hasn't seen.
//! - **Nothing changed behind your back.** If a file changed on disk after the model read it (the person saved it in
//!   their editor, a command rewrote it), the edit is refused and the model is asked to read it again, rather than
//!   writing over someone else's change.
//! - **Undo.** Before a tool first changes a file in a turn, its old content is kept ([`Checkpoints`]), so going back
//!   to an earlier request can put the files back as they were. Changes made by commands aren't recorded: Betty
//!   can't see inside a command.

use crate::{args, paths};
use base64::Engine;
use betty_core::{BoxFuture, Image, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    hash::Hasher,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// The most lines `read` returns when no limit is given.
const DEFAULT_LINES: usize = 2_000;
/// Lines longer than this are cut when read, so one minified file can't fill the context.
const MAX_LINE: usize = 2_000;
/// The largest picture `read` hands to the model.
pub const MAX_IMAGE: u64 = 5 * 1024 * 1024;
/// The largest text file `read` and `edit` open.
const MAX_TEXT: u64 = 20 * 1024 * 1024;

/// What a file was like when a tool last read or wrote it, to tell later whether anything else changed it.
///
/// The time it was last changed alone isn't enough: some file systems keep it to the second (or two), so a change
/// soon after a read can leave it the same, and a file system may not keep it at all. So the length, the inode (a
/// file replaced by another, as editors do when they save, has a new one) and a hash of the content are kept too.
#[derive(Clone, Debug, PartialEq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    /// The device and inode, where the system has them.
    id: Option<(u64, u64)>,
    hash: u64,
}

impl Stamp {
    fn of(meta: &std::fs::Metadata, bytes: &[u8]) -> Stamp {
        Stamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            id: file_id(meta),
            hash: content_hash(bytes),
        }
    }
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// A hash of a file's content, to notice a change that kept its length and time. It only has to tell two versions of
/// one file apart within a session, so the standard library's hasher is enough.
fn content_hash(bytes: &[u8]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

/// What the session knows about each file a tool has read or written, by its real path (links followed), so two
/// spellings of one file share what is known about it.
#[derive(Default, Debug)]
pub struct FileState {
    seen: Mutex<HashMap<PathBuf, Stamp>>,
}

impl FileState {
    /// Note that the file was read or written just now, with this content.
    pub fn saw(&self, path: &Path, content: &[u8]) {
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if let Ok(mut seen) = self.seen.lock() {
            seen.insert(path.to_path_buf(), Stamp::of(&meta, content));
        }
    }

    /// Whether the model may change the file now: None if it may, or what to tell it if it may not.
    pub fn check(&self, path: &Path, shown: &str) -> Option<String> {
        let Ok(meta) = std::fs::metadata(path) else {
            return None;
        };
        let then = self.seen.lock().ok()?.get(path).cloned();
        let Some(then) = then else {
            return Some(format!(
                "{shown} already exists and hasn't been read in this session. Read it first, so the change is made \
                 to what is really there."
            ));
        };
        let changed = then.len != meta.len()
            || then.modified != meta.modified().ok()
            || then.id != file_id(&meta)
            // Everything on the outside matches, so the content decides. A file larger than any text read is only
            // compared on the outside, rather than reading it all on every change.
            || (then.len <= MAX_TEXT && !read_capped(path, MAX_TEXT).is_ok_and(|b| content_hash(&b) == then.hash));
        changed.then(|| {
            format!(
                "{shown} has changed on disk since it was last read (someone or something else changed it). Read it \
                 again before changing it."
            )
        })
    }
}

/// One file's content before a tool first changed it in a turn.
#[derive(Clone, Debug)]
struct Change {
    turn: u32,
    path: PathBuf,
    /// None: the file didn't exist.
    before: Option<Vec<u8>>,
}

/// The old content of every file the tools changed, by turn, so a rewind can put the files back.
#[derive(Default, Debug)]
pub struct Checkpoints {
    changes: Mutex<Vec<Change>>,
}

/// What putting one file back did.
#[derive(Clone, Debug, PartialEq)]
pub struct Restored {
    pub path: PathBuf,
    /// The file was put back to its old content, or removed because it didn't exist before.
    pub removed: bool,
    pub error: Option<String>,
}

impl Checkpoints {
    /// Keep the file's current content, if this is the first change to it in `turn`.
    pub fn before_change(&self, turn: u32, path: &Path) {
        let Ok(mut changes) = self.changes.lock() else {
            return;
        };
        if changes.iter().any(|c| c.turn == turn && c.path == path) {
            return;
        }
        let before = read_capped(path, u64::MAX).ok();
        changes.push(Change {
            turn,
            path: path.to_path_buf(),
            before,
        });
    }

    /// The files changed from `turn` on, oldest change first.
    pub fn changed_since(&self, turn: u32) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        if let Ok(changes) = self.changes.lock() {
            for c in changes.iter().filter(|c| c.turn >= turn) {
                if !out.contains(&c.path) {
                    out.push(c.path.clone());
                }
            }
        }
        out
    }

    /// Put back every file changed from `turn` on, as it was before that turn, and forget those changes.
    pub fn restore_since(&self, turn: u32) -> Vec<Restored> {
        let Ok(mut changes) = self.changes.lock() else {
            return Vec::new();
        };
        let mut done: Vec<Restored> = Vec::new();
        // The earliest change from that turn on holds the content as it was before the turn.
        let mut first: Vec<Change> = Vec::new();
        for c in changes.iter().filter(|c| c.turn >= turn) {
            if !first.iter().any(|f| f.path == c.path) {
                first.push(c.clone());
            }
        }
        for c in first {
            let result = match &c.before {
                Some(bytes) => write_regular(&c.path, bytes),
                None => match std::fs::remove_file(&c.path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    other => other,
                },
            };
            done.push(Restored {
                removed: c.before.is_none(),
                error: result.err().map(|e| e.to_string()),
                path: c.path,
            });
        }
        changes.retain(|c| c.turn < turn);
        done
    }
}

/// What the file tools share.
#[derive(Default, Debug)]
pub struct Files {
    pub state: FileState,
    pub checkpoints: Checkpoints,
}

fn path_schema() -> Value {
    json!({"type": "string", "description": "The file's path, relative to the working folder or absolute."})
}

/// Run a tool's work on files on a thread meant for blocking work, so a slow disk or a large file doesn't hold up the
/// rest of the program, and the loop's time limit and Ctrl-C can still stop waiting for it.
pub(crate) async fn blocking(work: impl FnOnce() -> Result<ToolOutput, ToolOutput> + Send + 'static) -> ToolOutput {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result.unwrap_or_else(|e| e),
        Err(e) => ToolOutput::err(format!("The file work stopped unexpectedly: {e}")),
    }
}

/// `read`: a file's lines, numbered; a picture, for a model that can see; a folder's entries.
pub struct Read(pub Arc<Files>);

impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description:
                "Read a file. Text comes back with line numbers; pictures (PNG, JPEG, GIF, WebP) come back as \
                          pictures. Use offset and limit for part of a long file. A folder lists its entries."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": path_schema(),
                    "offset": {"type": "integer", "description": "The first line to read, counting from 1."},
                    "limit": {"type": "integer", "description": "How many lines to read (2000 if not given)."}
                },
                "required": ["path"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn subject(&self, args: &Value) -> Option<String> {
        args::opt_text(args, "path").map(str::to_string)
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let (files, args, cwd) = (self.0.clone(), args.clone(), ctx.cwd.clone());
        Box::pin(blocking(move || read(&files, &args, &cwd)))
    }
}

fn read(files: &Files, args: &Value, cwd: &Path) -> Result<ToolOutput, ToolOutput> {
    let shown = args::path(args, "path")?;
    let path = paths::resolve(cwd, shown);
    let meta = std::fs::metadata(&path).map_err(|e| ToolOutput::err(not_found(shown, &e, cwd)))?;
    if meta.is_dir() {
        return Ok(list_dir(&path, shown));
    }
    if !meta.is_file() {
        return Err(ToolOutput::err(not_regular(shown)));
    }
    let real = paths::real(&path);
    let couldnt = |e: std::io::Error| ToolOutput::err(format!("Couldn't read {shown}: {e}"));
    let mut file = open_regular(&real).map_err(couldnt)?;
    let head = read_head(&mut file).map_err(couldnt)?;
    if let Some(media_type) = picture_type(&head) {
        let too_large = |len: u64| {
            ToolOutput::err(format!(
                "{shown} is a picture of {} MB, larger than the {} MB that can be read.",
                len.div_ceil(1024 * 1024),
                MAX_IMAGE / (1024 * 1024)
            ))
        };
        if meta.len() > MAX_IMAGE {
            return Err(too_large(meta.len()));
        }
        let Some(bytes) = read_rest(&mut file, head, MAX_IMAGE).map_err(couldnt)? else {
            return Err(too_large(MAX_IMAGE + 1));
        };
        files.state.saw(&real, &bytes);
        let image = Image {
            media_type: media_type.into(),
            data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        };
        return Ok(ToolOutput::ok(format!(
            "{shown}: a {media_type} picture, {} KB.",
            bytes.len().div_ceil(1024)
        ))
        .with_image(image));
    }
    let too_large = |len: u64| {
        ToolOutput::err(format!(
            "{shown} is {} MB, too large to read whole. Use grep to find the part you need, or bash with head, \
             tail or sed -n to read part of it.",
            len / (1024 * 1024)
        ))
    };
    if meta.len() > MAX_TEXT {
        return Err(too_large(meta.len()));
    }
    // The file may have grown since its length was looked at, so the read stops at the limit either way.
    let Some(bytes) = read_rest(&mut file, head, MAX_TEXT).map_err(couldnt)? else {
        return Err(too_large(MAX_TEXT + 1));
    };
    if is_binary(&bytes) {
        let hint = if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) {
            " For a PDF, bash with pdftotext reads its text, if it's installed."
        } else {
            ""
        };
        return Err(ToolOutput::err(format!(
            "{shown} is a binary file ({} bytes), not text, so it wasn't read.{hint}",
            bytes.len()
        )));
    }
    files.state.saw(&real, &bytes);
    let text = String::from_utf8_lossy(&bytes);
    if text.is_empty() {
        return Ok(ToolOutput::ok(format!("{shown} is empty.")));
    }
    // A model may ask for any number; saturating keeps a huge offset or limit from overflowing.
    let offset = usize::try_from(args::opt_u64(args, "offset").unwrap_or(1).max(1)).unwrap_or(usize::MAX);
    let limit = args::opt_u64(args, "limit").map_or(DEFAULT_LINES, |l| usize::try_from(l.max(1)).unwrap_or(usize::MAX));
    let total = text.lines().count();
    if offset > total {
        return Err(ToolOutput::err(format!(
            "{shown} has {total} lines, so there is nothing from line {offset}."
        )));
    }
    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.chars().count() > MAX_LINE {
            let cut: String = line.chars().take(MAX_LINE).collect();
            out.push_str(&format!(
                "{:>6}\t{cut} [... line cut at {MAX_LINE} characters]\n",
                i + 1
            ));
        } else {
            out.push_str(&format!("{:>6}\t{line}\n", i + 1));
        }
    }
    let last = (offset - 1).saturating_add(limit).min(total);
    if offset > 1 || last < total {
        out.push_str(&format!(
            "[lines {offset} to {last} of {total}; use offset and limit to read more]\n"
        ));
    }
    Ok(ToolOutput::ok(out))
}

/// `write`: a whole file, new or replaced.
pub struct Write(pub Arc<Files>);

impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Write a whole file, creating it (and its folders) or replacing it. To change part of an \
                          existing file, use edit instead. An existing file must be read first."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": path_schema(),
                    "content": {"type": "string", "description": "The file's whole new content."}
                },
                "required": ["path", "content"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    fn subject(&self, args: &Value) -> Option<String> {
        args::opt_text(args, "path").map(str::to_string)
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let (files, args, cwd, turn) = (self.0.clone(), args.clone(), ctx.cwd.clone(), ctx.turn);
        Box::pin(blocking(move || write(&files, &args, &cwd, turn)))
    }
}

/// Where a change to `shown` really lands, and whether it may land there: the path with every link followed (the
/// same path the permission rules judged, through [`paths::real`]), which must be a regular file or not exist yet.
fn change_target(cwd: &Path, shown: &str) -> Result<PathBuf, ToolOutput> {
    let path = paths::real(&paths::resolve(cwd, shown));
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_dir() => Err(ToolOutput::err(format!("{shown} is a folder, not a file."))),
        // Only a chain of links too long to follow (a loop) is still a link here.
        Ok(m) if m.file_type().is_symlink() => Err(ToolOutput::err(format!(
            "{shown} is a symbolic link that leads round in a loop, so it can't be changed."
        ))),
        Ok(m) if !m.is_file() => Err(ToolOutput::err(not_regular(shown))),
        _ => Ok(path),
    }
}

fn write(files: &Files, args: &Value, cwd: &Path, turn: u32) -> Result<ToolOutput, ToolOutput> {
    let shown = args::path(args, "path")?;
    let content = args::text(args, "content")?;
    let path = change_target(cwd, shown)?;
    if let Some(why) = files.state.check(&path, shown) {
        return Err(ToolOutput::err(why));
    }
    let existed = path.exists();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| ToolOutput::err(format!("Couldn't make the folder for {shown}: {e}")))?;
    }
    files.checkpoints.before_change(turn, &path);
    write_regular(&path, content.as_bytes()).map_err(|e| ToolOutput::err(format!("Couldn't write {shown}: {e}")))?;
    files.state.saw(&path, content.as_bytes());
    let lines = content.lines().count();
    Ok(ToolOutput::ok(if existed {
        format!("Replaced {shown} ({lines} lines).")
    } else {
        format!("Created {shown} ({lines} lines).")
    }))
}

/// `edit`: replace exact text in a file.
pub struct Edit(pub Arc<Files>);

impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Change part of a file by replacing exact text. old_text must match the file exactly, \
                          including indentation, and appear once (or set replace_all). Read the file first."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": path_schema(),
                    "old_text": {"type": "string", "description": "The exact text to replace."},
                    "new_text": {"type": "string", "description": "The text to put in its place."},
                    "replace_all": {"type": "boolean", "description": "Replace every match, not just one."}
                },
                "required": ["path", "old_text", "new_text"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    fn subject(&self, args: &Value) -> Option<String> {
        args::opt_text(args, "path").map(str::to_string)
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let (files, args, cwd, turn) = (self.0.clone(), args.clone(), ctx.cwd.clone(), ctx.turn);
        Box::pin(blocking(move || edit(&files, &args, &cwd, turn)))
    }
}

fn edit(files: &Files, args: &Value, cwd: &Path, turn: u32) -> Result<ToolOutput, ToolOutput> {
    let shown = args::path(args, "path")?;
    let old = args::text(args, "old_text")?;
    let new = args::text(args, "new_text")?;
    let all = args::opt_bool(args, "replace_all").unwrap_or(false);
    let path = change_target(cwd, shown)?;
    if !path.is_file() {
        return Err(ToolOutput::err(format!(
            "{shown} doesn't exist. To make a new file, use write."
        )));
    }
    if old.is_empty() {
        return Err(ToolOutput::err(
            "old_text is empty. Give the exact text to replace, or use write for a whole file.",
        ));
    }
    if old == new {
        return Err(ToolOutput::err(
            "old_text and new_text are the same, so there is nothing to change.",
        ));
    }
    if let Some(why) = files.state.check(&path, shown) {
        return Err(ToolOutput::err(why));
    }
    let bytes =
        read_capped(&path, MAX_TEXT).map_err(|e| ToolOutput::err(format!("Couldn't read {shown} as text: {e}")))?;
    let text = String::from_utf8(bytes).map_err(|_| {
        ToolOutput::err(format!(
            "{shown} isn't UTF-8 text, so it can't be edited by replacing text."
        ))
    })?;

    let found = find_matches(&text, old);
    let count = found.len();
    if count == 0 {
        return Err(ToolOutput::err(no_match(
            &text.replace("\r\n", "\n"),
            &old.replace("\r\n", "\n"),
            shown,
        )));
    }
    if count > 1 && !all {
        let lines: Vec<String> = found
            .iter()
            .map(|(at, _)| (text[..*at].matches('\n').count() + 1).to_string())
            .take(10)
            .collect();
        return Err(ToolOutput::err(format!(
            "old_text appears {count} times in {shown} (at lines {}). Include more of the surrounding text so it \
             matches once, or set replace_all to change every one.",
            lines.join(", ")
        )));
    }
    let crlf_file = mostly_crlf(&text);
    let new_lf = new.replace("\r\n", "\n");
    let mut changed = String::with_capacity(text.len() + new.len());
    let mut kept = 0;
    let mut first_new = String::new();
    for (i, &(from, to)) in found.iter().take(if all { count } else { 1 }).enumerate() {
        // The replacement takes the line ends of the text it replaces, or the file's own where that has none.
        let replaced = &text[from..to];
        let crlf = if replaced.contains("\r\n") {
            true
        } else if replaced.contains('\n') {
            false
        } else {
            crlf_file
        };
        let replacement = if crlf {
            new_lf.replace('\n', "\r\n")
        } else {
            new_lf.clone()
        };
        changed.push_str(&text[kept..from]);
        changed.push_str(&replacement);
        kept = to;
        if i == 0 {
            first_new = replacement;
        }
    }
    changed.push_str(&text[kept..]);
    files.checkpoints.before_change(turn, &path);
    write_regular(&path, changed.as_bytes()).map_err(|e| ToolOutput::err(format!("Couldn't write {shown}: {e}")))?;
    files.state.saw(&path, changed.as_bytes());
    let start_line = text[..found[0].0].matches('\n').count() + 1;
    let what = if count > 1 {
        format!("Replaced {count} matches in {shown}.")
    } else {
        format!("Changed {shown} at line {start_line}.")
    };
    Ok(ToolOutput::ok(format!(
        "{what} The file around the change now reads:\n{}",
        snippet(&changed, start_line, first_new.lines().count().max(1))
    )))
}

/// Where `old` appears in `text`, as byte ranges of `text`, without overlaps.
///
/// Files written on Windows end lines with `\r\n` while a model writes `\n`, and some files mix the two. So the text
/// is first looked for exactly as given; if it isn't there, both are looked at with every `\r\n` read as `\n`, and
/// the matches are mapped back to the file as it is. Either way the file's own line ends outside the matches are
/// kept.
fn find_matches(text: &str, old: &str) -> Vec<(usize, usize)> {
    let exact: Vec<(usize, usize)> = text.match_indices(old).map(|(at, m)| (at, at + m.len())).collect();
    if !exact.is_empty() || !text.contains("\r\n") {
        return exact;
    }
    let old_lf = old.replace("\r\n", "\n");
    if old_lf.is_empty() {
        return Vec::new();
    }
    // Where each removed \r was, counted in the text without them: the \n after it sits at that index.
    let mut removed: Vec<usize> = Vec::new();
    let mut lf = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
            removed.push(lf.len());
            continue;
        }
        lf.push(c);
    }
    // A position in the text without the \r's, as a position in the file: add the \r's before it. A match that starts
    // at a \n that had a \r starts at that \r, so the pair is replaced whole.
    let back = |at: usize| at + removed.partition_point(|&r| r < at);
    lf.match_indices(old_lf.as_str())
        .map(|(at, m)| (back(at), back(at + m.len())))
        .collect()
}

/// Whether most of the file's line ends are `\r\n`.
fn mostly_crlf(text: &str) -> bool {
    let crlf = text.matches("\r\n").count();
    crlf > 0 && crlf * 2 >= text.matches('\n').count()
}

/// A few numbered lines around a change, so the model sees the result without reading the file again.
fn snippet(text: &str, start: usize, len: usize) -> String {
    let from = start.saturating_sub(3).max(1);
    let to = start + len + 2;
    text.lines()
        .enumerate()
        .skip(from - 1)
        .take(to - from + 1)
        .map(|(i, l)| format!("{:>6}\t{}", i + 1, l.strip_suffix('\r').unwrap_or(l)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why old_text didn't match, with the likeliest reason when it can be found.
fn no_match(text: &str, old: &str, shown: &str) -> String {
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let first = old.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let mut msg = format!("old_text wasn't found in {shown}.");
    if !squash(old).is_empty() && squash(text).contains(&squash(old)) {
        msg.push_str(" It is there with different spacing or indentation: copy it exactly from the file.");
    } else if !first.is_empty()
        && let Some((n, _)) = text.lines().enumerate().find(|(_, l)| l.contains(first))
    {
        msg.push_str(&format!(
            " Its first line appears at line {}, so the lines after it differ from the file. Read the file there \
             and copy the text exactly.",
            n + 1
        ));
    } else {
        msg.push_str(" Read the file again to see its current content.");
    }
    msg
}

fn not_found(shown: &str, e: &std::io::Error, cwd: &Path) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!(
            "{shown} doesn't exist (the working folder is {}). Use glob to find files by name.",
            cwd.display()
        )
    } else {
        format!("Couldn't open {shown}: {e}")
    }
}

/// A folder's entries, folders first, marked with a slash.
fn list_dir(path: &Path, shown: &str) -> ToolOutput {
    let Ok(read) = std::fs::read_dir(path) else {
        return ToolOutput::err(format!("Couldn't list the folder {shown}."));
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for e in read.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            dirs.push(format!("{name}/"));
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    let total = dirs.len() + files.len();
    let mut entries: Vec<String> = dirs.into_iter().chain(files).collect();
    let more = entries.len().saturating_sub(500);
    entries.truncate(500);
    let mut out = format!("{shown} is a folder with {total} entries:\n{}", entries.join("\n"));
    if more > 0 {
        out.push_str(&format!("\n[... and {more} more]"));
    }
    ToolOutput::ok(out)
}

/// The picture's media type, by its first bytes (so a misnamed file is still recognised), or None.
fn picture_type(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// The file as a picture for the model, if it is one: Ok(None) when it isn't a picture (PNG, JPEG, GIF or WebP, told
/// by its first bytes, not its name), and an error, worded to follow "it wasn't attached:", when it can't be read,
/// isn't a regular file, or is larger than [`MAX_IMAGE`]. The size is checked before the file is read, and the read
/// stops at the limit, so a huge file is never loaded.
pub fn picture_from_file(path: &Path) -> Result<Option<Image>, String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("it isn't a regular file".into());
    }
    let mut file = open_regular(path).map_err(|e| e.to_string())?;
    let head = read_head(&mut file).map_err(|e| e.to_string())?;
    let Some(media_type) = picture_type(&head) else {
        return Ok(None);
    };
    let too_large = |len: u64| {
        format!(
            "it is {} MB; the most is {} MB",
            len.div_ceil(1024 * 1024),
            MAX_IMAGE / (1024 * 1024)
        )
    };
    if meta.len() > MAX_IMAGE {
        return Err(too_large(meta.len()));
    }
    let Some(bytes) = read_rest(&mut file, head, MAX_IMAGE).map_err(|e| e.to_string())? else {
        return Err(too_large(MAX_IMAGE + 1));
    };
    Ok(Some(Image {
        media_type: media_type.into(),
        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

fn not_regular(shown: &str) -> String {
    format!(
        "{shown} isn't a regular file (it is a device, a pipe or a socket), so it can't be read or changed as one. \
         Use bash to work with it."
    )
}

/// Open a file for reading, refusing anything but a regular file.
///
/// A pipe or a device can look like a file by name: opening a pipe waits for a writer forever, and a device such as
/// `/dev/zero` never ends. On Linux the file is opened without waiting (which changes nothing for a regular file),
/// and what was opened is checked before anything is read from it, so a file swapped for a pipe after it was looked
/// at is caught too.
fn open_regular(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "it isn't a regular file",
        ));
    }
    Ok(file)
}

/// The first bytes of a file, enough to tell a picture by.
fn read_head(file: &mut File) -> std::io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(12);
    std::io::Read::by_ref(file).take(12).read_to_end(&mut head)?;
    Ok(head)
}

/// The rest of a file after `head`, joined to it; None when the whole is larger than `cap` bytes.
fn read_rest(file: &mut File, mut head: Vec<u8>, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
    let left = cap.saturating_add(1).saturating_sub(head.len() as u64);
    std::io::Read::by_ref(file).take(left).read_to_end(&mut head)?;
    Ok((head.len() as u64 <= cap).then_some(head))
}

/// A whole regular file, as long as it is no larger than `cap` bytes.
fn read_capped(path: &Path, cap: u64) -> std::io::Result<Vec<u8>> {
    let mut file = open_regular(path)?;
    read_rest(&mut file, Vec::new(), cap)?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("it is larger than {} MB", cap / (1024 * 1024)),
        )
    })
}

/// Write a whole regular file, creating it if need be, without following a symbolic link at the end of the path.
///
/// The path given is the real one, every link already followed, which is what the permission rules judged. If a link
/// has appeared there since (a command running in the background can make one at any moment), writing through it
/// could reach a file nobody approved, so it is refused instead: on Linux the kernel refuses it as the file is
/// opened (O_NOFOLLOW), elsewhere it is looked for just before. A pipe or a device is refused too, after opening it
/// without waiting, and the file is only emptied once it is known to be a regular file.
fn write_regular(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "it has become a symbolic link since it was checked, so it wasn't written through",
        ));
    }
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "it isn't a regular file",
        ));
    }
    file.set_len(0)?;
    file.write_all(bytes)?;
    file.flush()
}

/// A NUL byte in the first 8 KB means binary, as git decides.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8_192).any(|b| *b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("betty-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    #[test]
    fn writing_never_goes_through_a_link_at_the_end_of_the_path() {
        let d = folder("nofollow");
        std::os::unix::fs::symlink(d.join("target.txt"), d.join("link")).unwrap();
        assert!(write_regular(&d.join("link"), b"x").is_err());
        assert!(!d.join("target.txt").exists());
        write_regular(&d.join("plain.txt"), b"first, longer").unwrap();
        write_regular(&d.join("plain.txt"), b"second").unwrap();
        assert_eq!(std::fs::read(d.join("plain.txt")).unwrap(), b"second");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn pictures_are_told_by_their_first_bytes_and_their_size_is_checked_first() {
        let d = folder("picture");
        std::fs::write(d.join("dot.dat"), b"\x89PNG\r\n\x1a\nrest").unwrap();
        std::fs::write(d.join("notes.png"), b"just text").unwrap();
        let image = picture_from_file(&d.join("dot.dat")).unwrap().unwrap();
        assert_eq!(image.media_type, "image/png");
        assert_eq!(picture_from_file(&d.join("notes.png")).unwrap(), None);
        // A GIF of more than the limit: refused by its size, before it is read.
        let big = File::create(d.join("big.gif")).unwrap();
        big.set_len(MAX_IMAGE + 1).unwrap();
        drop(big);
        std::fs::OpenOptions::new()
            .write(true)
            .open(d.join("big.gif"))
            .unwrap()
            .write_all(b"GIF89a")
            .unwrap();
        let err = picture_from_file(&d.join("big.gif")).unwrap_err();
        assert!(err.contains("the most is 5 MB"), "{err}");
        assert!(picture_from_file(&d).is_err());
        #[cfg(unix)]
        assert!(picture_from_file(Path::new("/dev/zero")).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn matches_are_found_whatever_the_line_ends() {
        assert_eq!(find_matches("a\r\nb\nc\r\n", "b\nc"), vec![(3, 6)]);
        // Read with \r\n as \n, and mapped back so the \r goes with its \n.
        assert_eq!(find_matches("a\r\nb\nc\r\n", "a\nb"), vec![(0, 4)]);
        assert_eq!(find_matches("x\r\ny\r\nx\r\ny\r\n", "x\ny"), vec![(0, 4), (6, 10)]);
        assert_eq!(find_matches("x\r\n", "x\n"), vec![(0, 3)]);
        assert!(find_matches("abc", "d").is_empty());
        assert!(mostly_crlf("a\r\nb\r\nc\n"));
        assert!(!mostly_crlf("a\nb\nc\r\n"));
    }
}
