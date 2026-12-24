//! Reading, writing and editing files, with the two guards that make edits safe.
//!
//! - **Read before you change.** An existing file can only be edited or overwritten after it has been read in this
//!   session, so the model never changes a file it hasn't seen. To overwrite it whole, all of it must have been read;
//!   an edit names the exact text it replaces, so having seen part of the file is enough.
//! - **Nothing changed behind your back.** If a file changed on disk after the model read it (the person saved it in
//!   their editor, a command rewrote it), the edit is refused and the model is asked to read it again, rather than
//!   writing over someone else's change.
//! - **Only what was approved.** A change is made to the file the permission rules judged ([`ToolCtx::target`]),
//!   through no link at all (see [`place`]).
//!
//! What a request changed, so that it can be put back, is noted by [`crate::rewind`], for commands as well.

use crate::{args, paths, place};
use base64::Engine;
use betty_core::{BoxFuture, Image, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    hash::Hasher,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// The most lines `read` returns when no limit is given.
const DEFAULT_LINES: usize = 2_000;
/// Lines longer than this are cut when read, so one minified file can't fill the context.
const MAX_LINE: usize = 2_000;
/// The room `read` leaves, in characters, for the note under a page that says how to read on.
const NOTE_ROOM: usize = 300;
/// The most lines of a change `edit` shows back, from its start and from its end. The model wrote them, so it only
/// needs enough to see that they landed where it meant.
const SHOWN_START: usize = 20;
const SHOWN_END: usize = 5;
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

/// What has been seen of one file.
#[derive(Clone, Debug)]
struct Seen {
    stamp: Stamp,
    /// The lines the model has been shown, as ranges in order that don't touch; None for all of it.
    lines: Option<Vec<(usize, usize)>>,
}

/// Ranges of lines with one more added, joined where they meet.
fn joined(mut ranges: Vec<(usize, usize)>, more: (usize, usize)) -> Vec<(usize, usize)> {
    ranges.push(more);
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (from, to) in ranges {
        match out.last_mut() {
            Some(last) if from <= last.1 + 1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    out
}

/// What the session knows about each file a tool has read or written, by its real path (links followed), so two
/// spellings of one file share what is known about it.
#[derive(Default, Debug)]
pub struct FileState {
    seen: Mutex<HashMap<PathBuf, Seen>>,
}

impl FileState {
    /// Note that the file was read or written whole just now, with this content.
    pub fn saw(&self, path: &Path, content: &[u8]) {
        self.note(path, content, |_| None);
    }

    /// Note that lines `from` to `to` of the `total` in this content were shown. Pages read one after the other add
    /// up to the whole file, as long as it stays the same.
    fn saw_lines(&self, path: &Path, content: &[u8], (from, to): (usize, usize), total: usize) {
        self.note(path, content, |before| {
            let before = match before {
                Some(Seen { lines: None, .. }) => return None,
                Some(Seen { lines: Some(l), .. }) => l.clone(),
                None => Vec::new(),
            };
            let now = joined(before, (from, to));
            (now != [(1, total)]).then_some(now)
        });
    }

    /// Note that the file was changed in place just now, from line `from` on. What had been seen of the lines above
    /// still holds; the numbers of those below may have moved, so they count as unseen unless all of it was seen.
    fn changed_from(&self, path: &Path, content: &[u8], from: usize) {
        let whole = self
            .seen
            .lock()
            .is_ok_and(|s| s.get(path).is_some_and(|s| s.lines.is_none()));
        let above: Vec<(usize, usize)> = self
            .seen
            .lock()
            .ok()
            .and_then(|s| s.get(path).and_then(|s| s.lines.clone()))
            .unwrap_or_default()
            .into_iter()
            .filter(|(start, _)| *start < from)
            .map(|(start, end)| (start, end.min(from - 1)))
            .collect();
        self.note(path, content, |_| (!whole).then_some(above));
    }

    /// Keep what the file is like now, with the lines `lines` works out from what was known of this same content.
    fn note(&self, path: &Path, content: &[u8], lines: impl FnOnce(Option<&Seen>) -> Option<Vec<(usize, usize)>>) {
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        let stamp = Stamp::of(&meta, content);
        if let Ok(mut seen) = self.seen.lock() {
            let lines = lines(seen.get(path).filter(|s| s.stamp == stamp));
            seen.insert(path.to_path_buf(), Seen { stamp, lines });
        }
    }

    /// Whether the model may change the file now: None if it may, or what to tell it if it may not. `whole`: the
    /// change replaces everything in it, so everything in it must have been seen.
    pub fn check(&self, path: &Path, shown: &str, whole: bool) -> Option<String> {
        let Ok(meta) = std::fs::metadata(path) else {
            return None;
        };
        let seen = self.seen.lock().ok()?.get(path).cloned();
        let Some(Seen { stamp: then, lines }) = seen else {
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
        if changed {
            return Some(format!(
                "{shown} has changed on disk since it was last read (someone or something else changed it). Read it \
                 again before changing it."
            ));
        }
        let lines = lines.filter(|_| whole)?;
        let seen: Vec<String> = lines.iter().map(|(from, to)| format!("{from} to {to}")).collect();
        Some(format!(
            "Only part of {shown} has been read (lines {}), and this would replace all of it. Use edit to change part \
             of it, or read the rest first. If none of it is needed, remove it with bash and write it anew.",
            seen.join(", ")
        ))
    }
}

/// What the file tools share.
#[derive(Default, Debug)]
pub struct Files {
    pub state: FileState,
}

/// The names other tools of this kind give their arguments, which models trained on them write out of habit.
const OTHER_NAMES: &[(&str, &str)] = &[
    ("file_path", "path"),
    ("filepath", "path"),
    ("filename", "path"),
    ("file", "path"),
    ("old_string", "old_text"),
    ("old_str", "old_text"),
    ("new_string", "new_text"),
    ("new_str", "new_text"),
    ("contents", "content"),
];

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
        let (files, args, cwd, room) = (self.0.clone(), args.clone(), ctx.cwd.clone(), ctx.max_output);
        Box::pin(blocking(move || read(&files, &args, &cwd, room)))
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        OTHER_NAMES
    }
}

/// `room` is the most characters the result may have. A file that doesn't fit is read up to the last line that does,
/// rather than having its middle cut out, and only the lines shown count as read.
fn read(files: &Files, args: &Value, cwd: &Path, room: usize) -> Result<ToolOutput, ToolOutput> {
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
    let text = String::from_utf8_lossy(&bytes);
    if text.is_empty() {
        files.state.saw(&real, &bytes);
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
    let room = room.saturating_sub(NOTE_ROOM).max(NOTE_ROOM);
    let longest = MAX_LINE.min(room / 2);
    let (mut out, mut used, mut last) = (String::new(), 0, offset - 1);
    let mut full = false;
    for (i, line) in text.lines().enumerate().skip(offset - 1).take(limit) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = if line.chars().count() > longest {
            let cut: String = line.chars().take(longest).collect();
            format!("{:>6}\t{cut} [... line cut at {longest} characters]\n", i + 1)
        } else {
            format!("{:>6}\t{line}\n", i + 1)
        };
        let length = line.chars().count();
        full = last >= offset && used + length > room;
        if full {
            break;
        }
        out.push_str(&line);
        used += length;
        last = i + 1;
    }
    files.state.saw_lines(&real, &bytes, (offset, last), total);
    if last < total {
        let why = if full { ": no more fits in one result" } else { "" };
        out.push_str(&format!(
            "[lines {offset} to {last} of {total}{why}; to read on, use offset {}]\n",
            last + 1
        ));
    } else if offset > 1 {
        out.push_str(&format!("[lines {offset} to {last} of {total}, the end of the file]\n"));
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
        let (files, args, ctx) = (self.0.clone(), args.clone(), ctx.clone());
        Box::pin(blocking(move || write(&files, &args, &ctx)))
    }
    fn target(&self, args: &Value, cwd: &Path) -> Option<PathBuf> {
        target(args, cwd)
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        OTHER_NAMES
    }
}

/// The file a change would really land in: the path with every link followed.
fn target(args: &Value, cwd: &Path) -> Option<PathBuf> {
    let path = args::path(args, "path").ok()?;
    Some(paths::real(&paths::resolve(cwd, path)))
}

/// The file to change, which must be a regular file or not exist yet: the one the call was approved for, or, where
/// nothing was asked, the one the path leads to now.
fn change_target(args: &Value, shown: &str, ctx: &ToolCtx) -> Result<PathBuf, ToolOutput> {
    let path = match &ctx.target {
        Some(path) => path.clone(),
        None => target(args, &ctx.cwd).unwrap_or_default(),
    };
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_dir() => Err(ToolOutput::err(format!("{shown} is a folder, not a file."))),
        // Every link was followed, so one here is part of a loop, or has only just been put there.
        Ok(m) if m.file_type().is_symlink() => Err(ToolOutput::err(format!(
            "{shown} is a symbolic link that leads round in a loop, or that appeared just now, so it can't be changed."
        ))),
        Ok(m) if !m.is_file() => Err(ToolOutput::err(not_regular(shown))),
        _ => Ok(path),
    }
}

/// The byte order mark some editors on Windows start a text file with.
const BOM: &str = "\u{feff}";

fn write(files: &Files, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolOutput> {
    let shown = args::path(args, "path")?;
    let mut content = args::text(args, "content")?.to_string();
    let path = change_target(args, shown, ctx)?;
    if let Some(why) = files.state.check(&path, shown, true) {
        return Err(ToolOutput::err(why));
    }
    let existed = path.exists();
    let mut kept = "";
    if existed {
        let old = place::read(&path, MAX_TEXT).map_err(|e| ToolOutput::err(format!("Couldn't read {shown}: {e}")))?;
        let Ok(old) = String::from_utf8(old) else {
            return Err(ToolOutput::err(format!(
                "{shown} isn't UTF-8 text, and writing it here would lose the characters that aren't. Change it with a \
                 command that keeps its encoding, or remove it with bash first if none of it is needed."
            )));
        };
        // The model is shown neither line ends nor the mark, so it can't be expected to keep them.
        if mostly_crlf(&old) && !content.contains("\r\n") {
            content = content.replace('\n', "\r\n");
            kept = ", keeping its Windows line ends";
        }
        if old.starts_with(BOM) && !content.starts_with(BOM) {
            content.insert_str(0, BOM);
        }
    }
    place::write(&path, content.as_bytes()).map_err(|e| ToolOutput::err(format!("Couldn't write {shown}: {e}")))?;
    files.state.saw(&path, content.as_bytes());
    let lines = content.lines().count();
    Ok(ToolOutput::ok(if existed {
        format!("Replaced {shown} ({lines} lines{kept}).")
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
        let (files, args, ctx) = (self.0.clone(), args.clone(), ctx.clone());
        Box::pin(blocking(move || edit(&files, &args, &ctx)))
    }
    fn target(&self, args: &Value, cwd: &Path) -> Option<PathBuf> {
        target(args, cwd)
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        OTHER_NAMES
    }
}

fn edit(files: &Files, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolOutput> {
    let shown = args::path(args, "path")?;
    let mut old = args::text(args, "old_text")?.to_string();
    let mut new = args::text(args, "new_text")?.to_string();
    let all = args::opt_bool(args, "replace_all").unwrap_or(false);
    let path = change_target(args, shown, ctx)?;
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
    if let Some(why) = files.state.check(&path, shown, false) {
        return Err(ToolOutput::err(why));
    }
    let bytes =
        place::read(&path, MAX_TEXT).map_err(|e| ToolOutput::err(format!("Couldn't read {shown} as text: {e}")))?;
    let text = String::from_utf8(bytes).map_err(|_| {
        ToolOutput::err(format!(
            "{shown} isn't UTF-8 text, so it can't be edited by replacing text."
        ))
    })?;

    let mut found = find_matches(&text, &old);
    let mut note = "";
    // Text copied from a read with its line numbers still on. Nothing is guessed: without them it has to be in the
    // file word for word, at exactly the lines they name.
    if found.is_empty()
        && let Some((first, bare)) = without_numbers(&old)
    {
        found = find_matches(&text, &bare)
            .into_iter()
            .filter(|(at, _)| line_at(&text, *at) == first)
            .collect();
        if !found.is_empty() {
            old = bare;
            new = without_numbers(&new).map_or(new, |(_, bare)| bare);
            note = " (old_text had line numbers in it, which were left out)";
        }
    }
    let count = found.len();
    if count == 0 {
        return Err(ToolOutput::err(no_match(
            &text.replace("\r\n", "\n"),
            &old.replace("\r\n", "\n"),
            shown,
        )));
    }
    if old == new {
        return Err(ToolOutput::err(
            "old_text and new_text are the same, so there is nothing to change.",
        ));
    }
    if count > 1 && !all {
        let lines: Vec<String> = found
            .iter()
            .map(|(at, _)| line_at(&text, *at).to_string())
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
    place::write(&path, changed.as_bytes()).map_err(|e| ToolOutput::err(format!("Couldn't write {shown}: {e}")))?;
    let start_line = line_at(&text, found[0].0);
    files.state.changed_from(&path, changed.as_bytes(), start_line);
    let what = if count > 1 {
        format!("Replaced {count} matches in {shown}{note}.")
    } else {
        format!("Changed {shown} at line {start_line}{note}.")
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

/// The number of the line that holds the byte at `at`.
fn line_at(text: &str, at: usize) -> usize {
    text[..at].matches('\n').count() + 1
}

/// Text whose every line starts with a line number and a tab, as `read` shows them and counting up by one: the first
/// number, and the text without them. None when any line doesn't.
fn without_numbers(text: &str) -> Option<(usize, String)> {
    let mut first = None;
    let mut bare = String::with_capacity(text.len());
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let (number, rest) = line.split_once('\t')?;
        let number: usize = number.trim_start().parse().ok()?;
        if number != *first.get_or_insert(number) + i {
            return None;
        }
        bare.push_str(rest);
    }
    first.map(|n| (n, bare))
}

/// A few numbered lines around a change, so the model sees the result without reading the file again. A long change
/// is shown by its start and its end.
fn snippet(text: &str, start: usize, len: usize) -> String {
    let from = start.saturating_sub(3).max(1);
    let to = start + len + 2;
    let left_out = (len > SHOWN_START + SHOWN_END + 1).then(|| (start + SHOWN_START, start + len - SHOWN_END));
    let mut out: Vec<String> = Vec::new();
    for (i, l) in text.lines().enumerate().skip(from - 1).take(to - from + 1) {
        let n = i + 1;
        match left_out {
            Some((a, b)) if n == a => out.push(format!("[... {} more lines of the change ...]", b - a)),
            Some((a, b)) if n > a && n < b => {}
            _ => out.push(format!("{n:>6}\t{}", l.strip_suffix('\r').unwrap_or(l))),
        }
    }
    out.join("\n")
}

/// A line with its spacing evened out, and with the quotes, dashes and spaces that word processors put in as the ones
/// on a keyboard.
fn plain(line: &str) -> String {
    line.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' => '\'',
            '\u{201c}' | '\u{201d}' => '"',
            '\u{2010}'..='\u{2014}' | '\u{2212}' => '-',
            c => c,
        })
        .collect()
}

/// The most lines of the file shown when `old_text` nearly matched.
const NEAR_LINES: usize = 15;

/// Why old_text didn't match, with the likeliest reason when it can be found, and what the file has there, so the
/// model can copy it from the message.
fn no_match(text: &str, old: &str, shown: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let at = |from: usize, count: usize| {
        let to = (from + count.min(NEAR_LINES)).min(lines.len());
        let there: Vec<String> = lines[from..to]
            .iter()
            .map(|l| l.chars().take(MAX_LINE).collect())
            .collect();
        format!("From line {} the file has:\n{}", from + 1, there.join("\n"))
    };
    let wanted: Vec<String> = old.trim().lines().map(plain).collect();
    let have: Vec<String> = lines.iter().map(|l| plain(l)).collect();
    // The whole of old_text, but for spacing and the shape of quotes and dashes. Its first and last lines may be
    // parts of lines.
    let same = |from: usize| {
        let last = wanted.len() - 1;
        let there = &have[from..=from + last];
        if last == 0 {
            return there[0].contains(&wanted[0]);
        }
        there[0].ends_with(&wanted[0]) && there[1..last] == wanted[1..last] && there[last].starts_with(&wanted[last])
    };
    if !old.trim().is_empty()
        && let Some(from) = (0..(have.len() + 1).saturating_sub(wanted.len())).find(|&from| same(from))
    {
        let there: Vec<String> = lines[from..from + wanted.len()]
            .iter()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let asked: Vec<String> = old
            .trim()
            .lines()
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let spacing = there.join("\n").contains(&asked.join("\n"));
        let what = if spacing {
            "different spacing or indentation"
        } else {
            "different quotes, dashes or spaces"
        };
        return format!(
            "old_text wasn't found in {shown}. It is there with {what}: copy it exactly. {}",
            at(from, wanted.len())
        );
    }
    let first = old.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if !first.is_empty()
        && let Some(n) = lines.iter().position(|l| l.contains(first))
        && wanted.len() > 1
    {
        return format!(
            "old_text wasn't found in {shown}. Its first line appears at line {}, so the lines after it differ from \
             the file. Copy the text exactly. {}",
            n + 1,
            at(n, wanted.len() + 2)
        );
    }
    if !old.contains('\n') && old.contains("\\n") && text.contains(&old.replace("\\n", "\n")) {
        return format!(
            "old_text wasn't found in {shown}. It has \\n written as two characters where the file has a new line: \
             write real line breaks."
        );
    }
    format!("old_text wasn't found in {shown}. Read the file again to see its current content.")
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
pub(crate) fn open_regular(path: &Path) -> std::io::Result<File> {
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

/// A NUL byte in the first 8 KB means binary, as git decides.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8_192).any(|b| *b == 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("betty-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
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
