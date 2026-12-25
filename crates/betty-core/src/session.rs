//! The session log: one JSON object per line, written as the session goes, so a conversation can be read back,
//! carried on and measured afterwards. docs/session-log.md describes the format with an example.
//!
//! Each line is one record:
//!
//! ```text
//! {"t": 0,     "session": {"format": 2, "id": "...", "cwd": "...", "model": "...", "started": "YYYYMMDD-HHMMSS"}}
//! {"t": 1.234, "message": {"role": "user", ...}}
//! {"t": 5.678, "event":   {"type": "step", ...}}
//! ```
//!
//! `t` is seconds since the log was opened. The `session` record comes first, and again each time the log is opened
//! to carry a session on. Messages are the conversation, in order. Events are each model call's costs and each
//! turn's end; the streaming events (text as it arrives) are not logged, because the messages already hold the text.
//!
//! Two more records change the conversation rather than add to it (format 2):
//!
//! ```text
//! {"t": 9.1, "rewind": {"keep": 4}}                       the conversation was cut back to its first 4 messages
//! {"t": 9.9, "reset":  {"why": "compacted", "messages": [...]}}   the conversation is now exactly these messages
//! ```
//!
//! A `reset` is written whenever the conversation changes in place: `compacted` (replaced by a summary), `trimmed`
//! (old tool output shortened to make room) and `repaired` (a carried-on conversation was put back into a shape the
//! server accepts, because the session stopped while a tool call ran).
//!
//! Each record is written with a single write, so a crash leaves at most one torn line, at the end; a log opened to
//! carry on after such a line starts its own records on a fresh line.

use crate::{
    event::{Event, Worktree},
    message::Message,
    time::utc_now,
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Instant,
};

/// The version of the log's format. It goes up when old logs would be read wrongly.
pub const LOG_FORMAT: u32 = 2;

pub struct SessionLog {
    file: File,
    opened: Instant,
    pub id: String,
    pub path: PathBuf,
}

impl SessionLog {
    /// A new log in `dir`, in a file no other session has. It is `<id>.jsonl`, or, when that name is taken, the first
    /// free one of `<id>-2.jsonl`, `<id>-3.jsonl` and so on: ids are start times to the second, and several sessions
    /// can start in the same second. The log's `id` says which it became. The folder is made if needed.
    pub fn create(dir: &Path, id: &str) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut name = id.to_string();
        let mut n = 1u32;
        loop {
            let path = dir.join(format!("{name}.jsonl"));
            // Looking for the name and taking it is one step, so two processes can't both get it.
            match File::options().create_new(true).append(true).open(&path) {
                Ok(file) => {
                    return Ok(SessionLog {
                        file,
                        opened: Instant::now(),
                        id: name,
                        path,
                    });
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    n += 1;
                    name = format!("{id}-{n}");
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// An existing log, added to (or a new one at that path). The id is the file name without `.jsonl`.
    ///
    /// When the log's last line was cut short (Betty was killed while writing it), a line break is written first,
    /// so the new records don't run on from the torn one and get lost with it.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let mut file = File::options().create(true).append(true).read(true).open(path)?;
        if file.metadata()?.len() > 0 {
            let mut last = [0u8; 1];
            if file.seek(SeekFrom::End(-1)).is_ok() && file.read_exact(&mut last).is_ok() && last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        let id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session")
            .to_string();
        Ok(SessionLog {
            file,
            opened: Instant::now(),
            id,
            path: path.to_path_buf(),
        })
    }

    /// The `session` record. The agent writes it when it is given the log.
    pub fn header(&mut self, cwd: &Path, model: &str, worktree: Option<&Worktree>) {
        let (_, stamp) = utc_now();
        let mut record = json!({ "t": 0, "session": {
            "format": LOG_FORMAT, "id": self.id, "cwd": cwd, "model": model, "started": stamp,
        }});
        if let Some(w) = worktree {
            record["session"]["worktree"] = json!(w);
        }
        self.line(record);
    }

    pub fn message(&mut self, message: &Message) {
        self.line(json!({ "t": self.secs(), "message": message }));
    }

    pub fn event(&mut self, event: &Event) {
        self.line(json!({ "t": self.secs(), "event": event }));
    }

    /// The conversation was cut back to its first `keep` messages.
    pub fn rewind(&mut self, keep: usize) {
        self.line(json!({ "t": self.secs(), "rewind": { "keep": keep } }));
    }

    /// The conversation was replaced by `messages`: after compaction, trimming or a repair, as `why` says.
    pub fn reset(&mut self, why: &str, messages: &[Message]) {
        self.line(json!({ "t": self.secs(), "reset": { "why": why, "messages": messages } }));
    }

    fn secs(&self) -> f64 {
        (self.opened.elapsed().as_secs_f64() * 1000.0).round() / 1000.0
    }

    fn line(&mut self, record: Value) {
        // One write for the whole line, so a crash can't leave half a record followed by the next one, and a long
        // message isn't written in many small pieces.
        let Ok(mut bytes) = serde_json::to_vec(&record) else {
            return;
        };
        bytes.push(b'\n');
        // A log that can't be written must not stop the work. The person loses the record, not the session.
        let _ = self.file.write_all(&bytes);
    }
}

/// A session read back from its log.
#[derive(Clone, Debug)]
pub struct Saved {
    pub id: String,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    /// The worktree of its own that the session worked in, when it had one.
    pub worktree: Option<Worktree>,
    pub messages: Vec<Message>,
    pub events: Vec<Event>,
    /// Lines that couldn't be read (a line cut short by a crash, or a record from a newer Betty).
    pub skipped: usize,
}

/// Read a log back.
pub fn load(path: &Path) -> std::io::Result<Saved> {
    let reader = BufReader::new(File::open(path)?);
    let id = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let mut saved = Saved {
        id,
        cwd: None,
        model: None,
        worktree: None,
        messages: Vec::new(),
        events: Vec::new(),
        skipped: 0,
    };
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            saved.skipped += 1;
            continue;
        };
        if let Some(s) = record.get("session") {
            if let Some(cwd) = s.get("cwd").and_then(Value::as_str) {
                saved.cwd = Some(PathBuf::from(cwd));
            }
            if let Some(model) = s.get("model").and_then(Value::as_str) {
                saved.model = Some(model.to_string());
            }
            saved.worktree = s.get("worktree").cloned().and_then(|w| serde_json::from_value(w).ok());
        } else if let Some(m) = record.get("message") {
            match serde_json::from_value::<Message>(m.clone()) {
                Ok(m) => saved.messages.push(m),
                Err(_) => saved.skipped += 1,
            }
        } else if let Some(r) = record.get("rewind") {
            match r.get("keep").and_then(Value::as_u64) {
                Some(keep) => saved.messages.truncate(keep as usize),
                None => saved.skipped += 1,
            }
        } else if let Some(r) = record.get("reset") {
            match r.get("messages").cloned().map(serde_json::from_value::<Vec<Message>>) {
                Some(Ok(messages)) => saved.messages = messages,
                _ => saved.skipped += 1,
            }
        } else if let Some(e) = record.get("event") {
            match serde_json::from_value::<Event>(e.clone()) {
                Ok(e) => saved.events.push(e),
                Err(_) => saved.skipped += 1,
            }
        } else {
            saved.skipped += 1;
        }
    }
    Ok(saved)
}
