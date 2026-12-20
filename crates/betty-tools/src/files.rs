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
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// The most lines `read` returns when no limit is given.
const DEFAULT_LINES: usize = 2_000;
/// Lines longer than this are cut when read, so one minified file can't fill the context.
const MAX_LINE: usize = 2_000;
/// The largest picture `read` hands to the model.
const MAX_IMAGE: u64 = 5 * 1024 * 1024;
/// The largest text file `read` opens.
const MAX_TEXT: u64 = 20 * 1024 * 1024;

/// What the session knows about each file a tool has read or written: when it last changed on disk at that moment.
#[derive(Default, Debug)]
pub struct FileState {
    seen: Mutex<HashMap<PathBuf, Option<SystemTime>>>,
}

impl FileState {
    /// Note that the file was read or written just now.
    pub fn saw(&self, path: &Path) {
        let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if let Ok(mut seen) = self.seen.lock() {
            seen.insert(path.to_path_buf(), mtime);
        }
    }

    /// Whether the model may change the file now: None if it may, or what to tell it if it may not.
    pub fn check(&self, path: &Path, shown: &str) -> Option<String> {
        if !path.exists() {
            return None;
        }
        let seen = self.seen.lock().ok()?;
        match seen.get(path) {
            None => Some(format!(
                "{shown} already exists and hasn't been read in this session. Read it first, so the change is made \
                 to what is really there."
            )),
            Some(then) => {
                let now = std::fs::metadata(path).and_then(|m| m.modified()).ok();
                (now != *then).then(|| {
                    format!(
                        "{shown} has changed on disk since it was last read (someone or something else changed \
                         it). Read it again before changing it."
                    )
                })
            }
        }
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
        let before = std::fs::read(path).ok();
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
                Some(bytes) => std::fs::write(&c.path, bytes),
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
        Box::pin(async move { self.run(args, ctx).unwrap_or_else(|e| e) })
    }
}

impl Read {
    fn run(&self, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolOutput> {
        let shown = args::path(args, "path")?;
        let path = paths::resolve(&ctx.cwd, shown);
        let meta = std::fs::metadata(&path).map_err(|e| ToolOutput::err(not_found(shown, &e, &ctx.cwd)))?;
        if meta.is_dir() {
            return Ok(list_dir(&path, shown));
        }
        if let Some(media_type) = picture_type(&path) {
            if meta.len() > MAX_IMAGE {
                return Err(ToolOutput::err(format!(
                    "{shown} is a picture of {} MB, larger than the {} MB that can be read.",
                    meta.len() / (1024 * 1024),
                    MAX_IMAGE / (1024 * 1024)
                )));
            }
            let bytes = std::fs::read(&path).map_err(|e| ToolOutput::err(format!("Couldn't read {shown}: {e}")))?;
            self.0.state.saw(&path);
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
        if meta.len() > MAX_TEXT {
            return Err(ToolOutput::err(format!(
                "{shown} is {} MB, too large to read whole. Use grep to find the part you need, or bash with head, \
                 tail or sed -n to read part of it.",
                meta.len() / (1024 * 1024)
            )));
        }
        let bytes = std::fs::read(&path).map_err(|e| ToolOutput::err(format!("Couldn't read {shown}: {e}")))?;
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
        self.0.state.saw(&path);
        let text = String::from_utf8_lossy(&bytes);
        if text.is_empty() {
            return Ok(ToolOutput::ok(format!("{shown} is empty.")));
        }
        let offset = args::opt_u64(args, "offset").unwrap_or(1).max(1) as usize;
        let limit = args::opt_u64(args, "limit").map_or(DEFAULT_LINES, |l| l.max(1) as usize);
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
        let last = (offset - 1 + limit).min(total);
        if offset > 1 || last < total {
            out.push_str(&format!(
                "[lines {offset} to {last} of {total}; use offset and limit to read more]\n"
            ));
        }
        Ok(ToolOutput::ok(out))
    }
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
        Box::pin(async move { self.run(args, ctx).unwrap_or_else(|e| e) })
    }
}

impl Write {
    fn run(&self, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolOutput> {
        let shown = args::path(args, "path")?;
        let content = args::text(args, "content")?;
        let path = paths::resolve(&ctx.cwd, shown);
        if path.is_dir() {
            return Err(ToolOutput::err(format!("{shown} is a folder, not a file.")));
        }
        if let Some(why) = self.0.state.check(&path, shown) {
            return Err(ToolOutput::err(why));
        }
        let existed = path.exists();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ToolOutput::err(format!("Couldn't make the folder for {shown}: {e}")))?;
        }
        self.0.checkpoints.before_change(ctx.turn, &path);
        std::fs::write(&path, content).map_err(|e| ToolOutput::err(format!("Couldn't write {shown}: {e}")))?;
        self.0.state.saw(&path);
        let lines = content.lines().count();
        Ok(ToolOutput::ok(if existed {
            format!("Replaced {shown} ({lines} lines).")
        } else {
            format!("Created {shown} ({lines} lines).")
        }))
    }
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
        Box::pin(async move { self.run(args, ctx).unwrap_or_else(|e| e) })
    }
}

impl Edit {
    fn run(&self, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolOutput> {
        let shown = args::path(args, "path")?;
        let old = args::text(args, "old_text")?;
        let new = args::text(args, "new_text")?;
        let all = args::opt_bool(args, "replace_all").unwrap_or(false);
        let path = paths::resolve(&ctx.cwd, shown);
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
        if let Some(why) = self.0.state.check(&path, shown) {
            return Err(ToolOutput::err(why));
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| ToolOutput::err(format!("Couldn't read {shown} as text: {e}")))?;

        // Files written on Windows use \r\n; a model writes \n. Match either way and keep the file's own line ends.
        let crlf = text.contains("\r\n") && !old.contains("\r\n");
        let (old, new) = if crlf {
            (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
        } else {
            (old.to_string(), new.to_string())
        };
        let count = text.matches(&old).count();
        if count == 0 {
            return Err(ToolOutput::err(no_match(&text, &old, shown)));
        }
        if count > 1 && !all {
            let lines: Vec<String> = text
                .match_indices(&old)
                .map(|(at, _)| (text[..at].matches('\n').count() + 1).to_string())
                .take(10)
                .collect();
            return Err(ToolOutput::err(format!(
                "old_text appears {count} times in {shown} (at lines {}). Include more of the surrounding text so it \
                 matches once, or set replace_all to change every one.",
                lines.join(", ")
            )));
        }
        let first_at = text.find(&old).unwrap_or(0);
        let changed = if all {
            text.replace(&old, &new)
        } else {
            text.replacen(&old, &new, 1)
        };
        self.0.checkpoints.before_change(ctx.turn, &path);
        std::fs::write(&path, &changed).map_err(|e| ToolOutput::err(format!("Couldn't write {shown}: {e}")))?;
        self.0.state.saw(&path);
        let start_line = text[..first_at].matches('\n').count() + 1;
        let what = if count > 1 {
            format!("Replaced {count} matches in {shown}.")
        } else {
            format!("Changed {shown} at line {start_line}.")
        };
        Ok(ToolOutput::ok(format!(
            "{what} The file around the change now reads:\n{}",
            snippet(&changed, start_line, new.lines().count().max(1))
        )))
    }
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
fn picture_type(path: &Path) -> Option<&'static str> {
    let mut head = [0u8; 12];
    let n = std::fs::File::open(path)
        .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
        .ok()?;
    let head = &head[..n];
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

/// A NUL byte in the first 8 KB means binary, as git decides.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8_192).any(|b| *b == 0)
}
