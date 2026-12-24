//! Running commands: in the foreground with a time limit, or in the background with their output kept for later.
//!
//! Every command runs through the [`Sandbox`], which decides how it starts. Each command gets a process group of
//! its own, so stopping it (a time limit, the person pressing Ctrl-C, `bash_stop`) stops everything it started, not
//! just the shell.

use crate::{args, place, sandbox::Sandbox};
use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Write as _,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::Notify,
};

/// How long a foreground command may run when no limit is given.
const DEFAULT_TIMEOUT: u64 = 120;
/// The longest limit a foreground command may ask for.
const MAX_TIMEOUT: u64 = 600;
/// The most output of one command kept in memory; older output is dropped first, once it is all in a file.
const MAX_JOB_OUTPUT: usize = 1024 * 1024;
/// Output longer than this goes into a file as well as it arrives, before any of it is dropped.
const TO_FILE: usize = 256 * 1024;
/// The most output put in a file for one command, so that one that never stops printing can't fill the disk.
const MAX_FILE: usize = 64 * 1024 * 1024;
/// The room left, in characters, for the lines that say how a command ended and where all of its output is.
const NOTE_ROOM: usize = 900;

/// Where the output that is too long to show is kept: a folder of the session's own in the temporary folder, made
/// when it is first needed and removed with the session.
#[derive(Debug)]
struct Kept {
    folder: PathBuf,
    next: Mutex<u32>,
}

impl Default for Kept {
    fn default() -> Self {
        static SESSIONS: AtomicU32 = AtomicU32::new(0);
        let n = SESSIONS.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!("command-output-{}-{n}-{now:x}", std::process::id());
        Kept {
            folder: crate::paths::real(&std::env::temp_dir()).join(name),
            next: Mutex::new(0),
        }
    }
}

impl Kept {
    /// A new file for one command's output. Commands may write in the temporary folder, so the file is made without
    /// following any link one of them may have put there, and only ever written through the handle from then on.
    fn file(&self) -> std::io::Result<(PathBuf, File)> {
        let n = {
            let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
            *next += 1;
            *next
        };
        let path = self.folder.join(format!("{n}.txt"));
        let file = place::create(&path)?;
        // Output can hold what only its owner should read.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok((path, file))
    }
}

impl Drop for Kept {
    fn drop(&mut self) {
        if *self.next.lock().unwrap_or_else(|e| e.into_inner()) > 0 {
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }
}

/// The file that holds all of a command's output, as far as it could be written.
#[derive(Debug)]
struct Copy {
    path: PathBuf,
    /// None once writing it failed.
    file: Option<File>,
    written: usize,
    /// Some of the output isn't in it: it reached [`MAX_FILE`], or the disk is full.
    short: bool,
}

/// Output as it arrives, stdout and stderr together.
#[derive(Default, Debug)]
struct Output {
    text: String,
    /// Bytes dropped from the front because the buffer was full.
    dropped: usize,
    kept: Arc<Kept>,
    copy: Option<Copy>,
}

impl Output {
    fn new(kept: &Arc<Kept>) -> Arc<Mutex<Output>> {
        Arc::new(Mutex::new(Output {
            kept: kept.clone(),
            ..Output::default()
        }))
    }

    /// Put everything so far in a file, if it isn't in one yet. Nothing has been dropped at that point.
    fn keep_in_file(&mut self) {
        if self.copy.is_none()
            && self.dropped == 0
            && let Ok((path, file)) = self.kept.file()
        {
            self.copy = Some(Copy {
                path,
                file: Some(file),
                written: 0,
                short: false,
            });
            let text = std::mem::take(&mut self.text);
            self.copy_on(&text);
            self.text = text;
        }
    }

    fn copy_on(&mut self, chunk: &str) {
        let Some(copy) = self.copy.as_mut() else { return };
        let mut end = chunk.len().min(MAX_FILE.saturating_sub(copy.written));
        while !chunk.is_char_boundary(end) {
            end -= 1;
        }
        let ok = copy
            .file
            .as_mut()
            .is_some_and(|f| f.write_all(&chunk.as_bytes()[..end]).is_ok());
        if ok {
            copy.written += end;
        } else {
            copy.file = None;
        }
        copy.short |= !ok || end < chunk.len();
    }

    fn push(&mut self, chunk: &str) {
        self.copy_on(chunk);
        self.text.push_str(chunk);
        if self.text.len() > TO_FILE {
            self.keep_in_file();
        }
        if self.text.len() > MAX_JOB_OUTPUT {
            let mut cut = self.text.len() - MAX_JOB_OUTPUT;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
            self.dropped += cut;
        }
    }
}

/// What a command printed from byte `from` on (counted from its first), in at most `room` characters. When there is
/// more than that, the start and the end are shown, and a line between them says how much was left out and which file
/// has all of it.
fn show(output: &mut Output, from: usize, room: usize) -> String {
    let mut start = from.saturating_sub(output.dropped).min(output.text.len());
    while !output.text.is_char_boundary(start) {
        start += 1;
    }
    let lost = output.dropped.saturating_sub(from);
    let text = tidy(&output.text[start..]);
    let text = text.trim_end();
    let total = text.chars().count();
    let room = room.saturating_sub(NOTE_ROOM).max(NOTE_ROOM);
    if lost == 0 && total <= room {
        return text.to_string();
    }
    output.keep_in_file();
    // What was dropped came first, so only the end is left to show then.
    let head = if lost == 0 { room / 2 } else { 0 };
    let tail = (room - head).min(total);
    let first: String = text.chars().take(head).collect();
    let last: String = text.chars().skip(total - tail).collect();
    // Cut at the ends of lines where there are any near.
    let first = first.rfind('\n').map_or(first.as_str(), |at| &first[..at]);
    let last = last.find('\n').map_or(last.as_str(), |at| &last[at + 1..]);
    let whole = match &output.copy {
        Some(copy) if copy.short => format!(
            "The first {} MB of the output is in {}",
            copy.written.div_ceil(1024 * 1024),
            copy.path.display()
        ),
        Some(copy) => format!("All of the output is in {}", copy.path.display()),
        None => "It couldn't be kept in a file, so run the command again with less output to see it".into(),
    };
    let left_out = text.len() - first.len() - last.len() + lost;
    let how = if output.copy.is_some() {
        ": use grep or read on it"
    } else {
        ""
    };
    format!("{first}\n\n[... about {left_out} characters left out here. {whole}{how} ...]\n\n{last}")
        .trim_start()
        .to_string()
}

/// Output as a terminal would leave it: without colour codes and the like, and with a line that was drawn over again
/// and again (a progress bar) as it last stood.
fn tidy(text: &str) -> String {
    static CODES: LazyLock<Regex> = LazyLock::new(|| {
        // Control sequences (colours, moving the cursor); titles and links, up to their end; and the short ones.
        Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?|\x1b[ -/]*[0-~]")
            .expect("a valid pattern")
    });
    if !text.contains(['\x1b', '\r']) {
        return text.to_string();
    }
    let text = CODES.replace_all(text, "");
    text.split('\n')
        .map(|line| {
            let line = line.trim_end_matches('\r');
            line.rsplit('\r').next().unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// How long a command asked to stop gets to finish cleanly before it is killed.
const GRACE: Duration = Duration::from_millis(500);

/// The two signals Betty sends a command's group.
#[derive(Clone, Copy, Debug)]
enum Sig {
    /// Asks it to finish (SIGTERM).
    Term,
    /// Ends it at once (SIGKILL).
    Kill,
}

/// A command's process group, for as long as signalling it is safe.
///
/// Each command starts a group of its own (`process_group(0)`), whose id is the process id of its first process,
/// the leader. A group id is just a number, and the system gives numbers out again once nothing uses them, so a
/// signal sent to a group that has gone could reach a stranger's processes. The rules this follows:
///
/// - **While the leader hasn't been reaped, signalling is safe.** A process keeps its id until it has been waited
///   for, even after it has exited, so no one else can have it, and no new group can take it.
/// - **When the leader has been reaped, what it left running is killed straight away, once, and the group is never
///   signalled again.** Any member still running keeps the group's id in use, so the signal reaches only them; if
///   none is left, nothing gets it. The only gap is the moment between the reap and the signal, and the id can only
///   be reused in that moment if the system has gone through every other process id and the new process has made
///   itself a group leader, which in practice doesn't happen. Waiting longer (a grace period for the leftovers)
///   would widen that gap to the whole wait, so leftovers are killed outright.
/// - Asking a command to stop sends SIGTERM, gives it [`GRACE`] to finish, and sends SIGKILL only if the leader is
///   still unreaped then (so still safe), or right after the reap, as above.
#[derive(Debug)]
struct Group {
    /// None where there are no process groups, or the id couldn't be known.
    pgid: Option<u32>,
    /// The leader hasn't been reaped and nothing has said to forget the group.
    live: AtomicBool,
}

impl Group {
    fn new(pgid: Option<u32>) -> Arc<Group> {
        Arc::new(Group {
            pgid,
            live: AtomicBool::new(pgid.is_some()),
        })
    }

    /// Signal the group, if it is still safe to.
    fn signal(&self, sig: Sig) {
        if self.live.load(Ordering::SeqCst)
            && let Some(pgid) = self.pgid
        {
            send(pgid, sig);
        }
    }

    /// The leader has just been reaped: kill whatever it left running, now, and never signal the group again.
    fn leader_reaped(&self) {
        if self.live.swap(false, Ordering::SeqCst)
            && let Some(pgid) = self.pgid
        {
            send(pgid, Sig::Kill);
        }
    }

    /// Never signal the group again (its leader is being handed to someone else to reap).
    fn forget(&self) {
        self.live.store(false, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn send(pgid: u32, sig: Sig) {
    use nix::{sys::signal, unistd::Pid};
    let sig = match sig {
        Sig::Term => signal::Signal::SIGTERM,
        Sig::Kill => signal::Signal::SIGKILL,
    };
    let _ = signal::killpg(Pid::from_raw(pgid as i32), sig);
}

#[cfg(not(unix))]
fn send(_pgid: u32, _sig: Sig) {}

/// A command that has been started: its leader, until reaped, and its group. Dropping it (the call was cancelled, the
/// session is ending) stops the group.
struct Running {
    child: Option<tokio::process::Child>,
    group: Arc<Group>,
    /// Set on the copy that finishes a stop in the background, so dropping that one doesn't start another.
    detached: bool,
}

impl Running {
    fn new(child: tokio::process::Child) -> Running {
        Running {
            group: Group::new(child.id()),
            child: Some(child),
            detached: false,
        }
    }

    /// Wait for the leader to finish. Once it has, it has been reaped and anything it left running has been killed.
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let Some(child) = self.child.as_mut() else {
            return Err(std::io::Error::other("the command has already been waited for"));
        };
        let status = child.wait().await;
        if status.is_ok() {
            self.child = None;
            self.group.leader_reaped();
        }
        status
    }

    /// Stop the command and everything it started: SIGTERM, a moment to finish cleanly, then SIGKILL. None if it had
    /// already been waited for.
    async fn stop(&mut self) -> Option<std::io::Result<std::process::ExitStatus>> {
        let child = self.child.as_mut()?;
        self.group.signal(Sig::Term);
        let status = match tokio::time::timeout(GRACE, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                // The leader is still unreaped, so the group's id is still its own.
                self.group.signal(Sig::Kill);
                match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                    Ok(status) => status,
                    Err(_) => return Some(Err(std::io::Error::other("it didn't end even when killed"))),
                }
            }
        };
        if status.is_ok() {
            self.child = None;
            self.group.leader_reaped();
        }
        Some(status)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        self.group.signal(Sig::Term);
        if !self.detached
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            // Finish the stop (the grace period, SIGKILL, the reap) without holding anyone up.
            let group = self.group.clone();
            handle.spawn(async move {
                let mut running = Running {
                    child: Some(child),
                    group,
                    detached: true,
                };
                running.stop().await;
            });
        } else {
            // There is no way to wait: kill the group now, while the leader is still unreaped and the id safe, and
            // leave the reaping to tokio (the child is killed and reaped when dropped).
            self.group.signal(Sig::Kill);
            self.group.forget();
            drop(child);
        }
    }
}

/// Start a command, with one pipe for both its stdout and its stderr, so that what it prints comes back in the order
/// it was printed. The second value is the end to read.
fn spawn(sandbox: &Sandbox, script: &str, ctx: &ToolCtx) -> std::io::Result<(tokio::process::Child, Reader)> {
    let (reader, writer) = std::io::pipe()?;
    let mut cmd = sandbox.command(script, &ctx.cwd);
    cmd.stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .kill_on_drop(true)
        // Tools that page or colour their output behave better told there is no terminal.
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("TERM", "dumb")
        .env("NO_COLOR", "1");
    #[cfg(unix)]
    cmd.process_group(0);
    // Betty's own copies of the writing end go with `cmd`, so the reader comes to an end when the command does.
    Ok((cmd.spawn()?, listen(reader)?))
}

#[cfg(unix)]
type Reader = tokio::net::unix::pipe::Receiver;

#[cfg(unix)]
fn listen(reader: std::io::PipeReader) -> std::io::Result<Reader> {
    tokio::net::unix::pipe::Receiver::from_owned_fd(reader.into())
}

#[cfg(not(unix))]
type Reader = tokio::fs::File;

#[cfg(not(unix))]
fn listen(reader: std::io::PipeReader) -> std::io::Result<Reader> {
    Ok(tokio::fs::File::from_std(File::from(
        std::os::windows::io::OwnedHandle::from(reader),
    )))
}

async fn pump(mut from: impl AsyncRead + Unpin, into: Arc<Mutex<Output>>) {
    let mut buf = vec![0u8; 8_192];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                // Hand on whole characters only; keep a split one for the next read.
                let valid = match std::str::from_utf8(&pending) {
                    Ok(_) => pending.len(),
                    Err(e) if e.error_len().is_none() => e.valid_up_to(),
                    Err(_) => pending.len(),
                };
                let chunk = String::from_utf8_lossy(&pending[..valid]).into_owned();
                pending.drain(..valid);
                if let Ok(mut out) = into.lock() {
                    out.push(&chunk);
                }
            }
        }
    }
    if !pending.is_empty()
        && let Ok(mut out) = into.lock()
    {
        out.push(&String::from_utf8_lossy(&pending));
    }
}

/// A command running in the background.
struct Job {
    command: String,
    started: Instant,
    output: Arc<Mutex<Output>>,
    /// How much of the output has been shown to the model already.
    shown: usize,
    status: Arc<Mutex<Option<String>>>,
    group: Arc<Group>,
    /// Asks the task waiting for the command to stop it.
    stop: Arc<Notify>,
    /// It has been asked to.
    stopping: bool,
}

impl Job {
    fn running(&self) -> bool {
        self.status.lock().is_ok_and(|s| s.is_none())
    }

    /// How it ended, or that it hasn't: `still` is how to say so.
    fn state(&self, still: &str) -> String {
        let ended = self.status.lock().ok().and_then(|s| s.clone());
        ended.unwrap_or_else(|| {
            if self.stopping {
                "being stopped".into()
            } else {
                format!("{still} {} s", self.started.elapsed().as_secs())
            }
        })
    }

    /// Ask the command to stop: SIGTERM now, and the task waiting for it sends SIGKILL after the grace period if it
    /// is still running. Nothing is sent to a command that has finished.
    fn stop(&self) {
        if self.running() {
            self.group.signal(Sig::Term);
            self.stop.notify_one();
        }
    }
}

/// The background commands of one session. When the session ends, every one still running is stopped.
#[derive(Default)]
pub struct Jobs {
    /// By number: 1 is `job1`.
    jobs: Mutex<BTreeMap<u32, Job>>,
    next: Mutex<u32>,
}

impl Jobs {
    /// The background commands, for the person: id, command, and whether each is still running.
    pub fn list(&self) -> Vec<(String, String, bool)> {
        self.jobs
            .lock()
            .map(|jobs| {
                jobs.iter()
                    .map(|(n, j)| {
                        (
                            format!("job{n}"),
                            j.command.clone(),
                            j.status.lock().is_ok_and(|s| s.is_none()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Stop every background command that is still running: SIGTERM to each now, and SIGKILL after a moment to any
    /// that is still running then, as long as the runtime keeps going.
    ///
    /// It returns at once, does nothing to a command that has finished, and is safe to call any number of times,
    /// from any thread, including from a task that handles SIGTERM or SIGHUP with `tokio::signal` (it takes a lock,
    /// so it isn't for a raw signal handler). Before the program exits, prefer [`Jobs::stop_all_and_wait`], which
    /// also makes sure of the SIGKILL.
    pub fn stop_all(&self) {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for job in jobs.values() {
            job.stop();
        }
    }

    /// Stop every background command and wait, at most a second or two, until each has ended; any still running
    /// after that is killed outright (while it can still be safely signalled). Safe to call more than once.
    pub async fn stop_all_and_wait(&self) {
        self.stop_all();
        let deadline = Instant::now() + GRACE + Duration::from_secs(1);
        loop {
            let left: Vec<Arc<Group>> = {
                let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
                jobs.values().filter(|j| j.running()).map(|j| j.group.clone()).collect()
            };
            if left.is_empty() {
                return;
            }
            if Instant::now() >= deadline {
                for group in left {
                    group.signal(Sig::Kill);
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// What the command tools share.
pub struct Shell {
    pub sandbox: Arc<Sandbox>,
    pub jobs: Jobs,
    kept: Arc<Kept>,
}

impl Shell {
    pub fn new(sandbox: Arc<Sandbox>) -> Shell {
        Shell {
            sandbox,
            jobs: Jobs::default(),
            kept: Arc::default(),
        }
    }
}

/// `bash`: run a command.
pub struct Bash(pub Arc<Shell>);

impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Run a shell command in the working folder and get its output (stdout and stderr together) \
                          and exit code. Each call starts fresh in the working folder. Set background for servers and \
                          other long jobs, then use bash_output to read what they print."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "The command, run with bash -c."},
                    "timeout": {"type": "integer", "description": "Seconds before it is stopped (default 120, at most 600)."},
                    "background": {"type": "boolean", "description": "Start it and return at once."}
                },
                "required": ["command"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Execute
    }
    fn subject(&self, args: &Value) -> Option<String> {
        args::opt_text(args, "command").map(|c| c.trim().to_string())
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        &[("cmd", "command"), ("run_in_background", "background")]
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let command = match args::text(args, "command") {
                Ok(c) if !c.trim().is_empty() => c.to_string(),
                Ok(_) => return ToolOutput::err("The command is empty."),
                Err(e) => return e,
            };
            if args::opt_bool(args, "background").unwrap_or(false) {
                return self.background(&command, ctx);
            }
            let limit = args::opt_u64(args, "timeout")
                .unwrap_or(DEFAULT_TIMEOUT)
                .clamp(1, MAX_TIMEOUT);
            // Stay inside the loop's own limit for tool calls, so the command's output isn't lost to it.
            let limit = Duration::from_secs(limit).min(
                ctx.timeout
                    .saturating_sub(Duration::from_secs(2))
                    .max(Duration::from_secs(1)),
            );
            self.foreground(&command, limit, ctx).await
        })
    }
}

impl Bash {
    async fn foreground(&self, command: &str, limit: Duration, ctx: &ToolCtx) -> ToolOutput {
        let (child, reader) = match spawn(&self.0.sandbox, command, ctx) {
            Ok(started) => started,
            Err(e) => return ToolOutput::err(format!("Couldn't start the command: {e}")),
        };
        let output = Output::new(&self.0.kept);
        let reading = tokio::spawn(pump(reader, output.clone()));
        // From here on, a cancelled call (Ctrl-C) stops the command's whole group when this is dropped.
        let mut running = Running::new(child);
        let started = Instant::now();
        // When the shell finishes, anything it left running in the background is killed with it (see `Group`).
        let status = tokio::time::timeout(limit, running.wait()).await;
        if status.is_err() {
            running.stop().await;
        }
        // Wait briefly for the last of the output to be read. The whole group has gone by now, so the pipe closes at
        // once unless something escaped the group; the wait is kept short so that the grace period and this together
        // stay inside the two seconds left before the loop's own limit.
        let _ = tokio::time::timeout(Duration::from_secs(1), reading).await;
        let mut text = output
            .lock()
            .map(|mut o| show(&mut o, 0, ctx.max_output))
            .unwrap_or_default();
        let sandbox_note = sandbox_refusal_note(&text, &self.0.sandbox);
        match status {
            Err(_) => {
                text.push_str(&format!(
                    "\n[stopped after {} seconds: it was still running. Use a longer timeout, or background for \
                     something that keeps running]",
                    limit.as_secs()
                ));
                ToolOutput::err(text)
            }
            Ok(Err(e)) => ToolOutput::err(format!("{text}\n[couldn't wait for the command: {e}]")),
            Ok(Ok(st)) => {
                let secs = started.elapsed().as_secs_f64();
                if text.is_empty() {
                    text = "(no output)".into();
                }
                if st.success() {
                    if secs >= 5.0 {
                        text.push_str(&format!("\n[took {secs:.0} seconds]"));
                    }
                    ToolOutput::ok(text)
                } else {
                    let code = match st.code() {
                        Some(c) => format!("exit code {c}"),
                        None => "stopped by a signal".into(),
                    };
                    text.push_str(&format!("\n[{code}]{sandbox_note}"));
                    ToolOutput::err(text)
                }
            }
        }
    }

    fn background(&self, command: &str, ctx: &ToolCtx) -> ToolOutput {
        let (child, reader) = match spawn(&self.0.sandbox, command, ctx) {
            Ok(started) => started,
            Err(e) => return ToolOutput::err(format!("Couldn't start the command: {e}")),
        };
        let number = {
            let mut next = self.0.jobs.next.lock().unwrap_or_else(|e| e.into_inner());
            *next += 1;
            *next
        };
        let id = format!("job{number}");
        let output = Output::new(&self.0.kept);
        let status = Arc::new(Mutex::new(None));
        let reading = tokio::spawn(pump(reader, output.clone()));
        let mut running = Running::new(child);
        let group = running.group.clone();
        let stop = Arc::new(Notify::new());
        let asked = stop.clone();
        let st = status.clone();
        tokio::spawn(async move {
            let finished = tokio::select! {
                status = running.wait() => Some(status),
                _ = asked.notified() => None,
            };
            let status = match finished {
                Some(status) => status,
                None => running
                    .stop()
                    .await
                    .unwrap_or_else(|| Err(std::io::Error::other("it had already been waited for"))),
            };
            let done = match status {
                Ok(s) => match s.code() {
                    Some(c) => format!("finished with exit code {c}"),
                    None => "stopped by a signal".into(),
                },
                Err(e) => format!("couldn't be waited for: {e}"),
            };
            // Said to have ended only once the last of its output has been read, as for a command in the foreground.
            let _ = tokio::time::timeout(Duration::from_secs(1), reading).await;
            if let Ok(mut s) = st.lock() {
                *s = Some(done);
            }
        });
        if let Ok(mut jobs) = self.0.jobs.jobs.lock() {
            jobs.insert(
                number,
                Job {
                    command: command.to_string(),
                    started: Instant::now(),
                    output,
                    shown: 0,
                    status,
                    group,
                    stop,
                    stopping: false,
                },
            );
        }
        ToolOutput::ok(format!(
            "Started {id} in the background. Read its output with bash_output (id {id}); stop it with bash_stop."
        ))
    }
}

/// When a command failed in a way the sandbox causes, say so, so the model can ask for what it needs rather than
/// trying the same thing again.
fn sandbox_refusal_note(output: &str, sandbox: &Sandbox) -> String {
    if !sandbox.active() {
        return String::new();
    }
    let lower = output.to_lowercase();
    let files = lower.contains("permission denied") || lower.contains("read-only file system");
    let net = lower.contains("operation not permitted")
        || lower.contains("network is unreachable")
        || lower.contains("could not resolve host")
        || lower.contains("temporary failure in name resolution");
    let refused = lower.contains("connection refused") || lower.contains("could not connect to server");
    let mut notes = Vec::new();
    if files && lower.contains(".git/") {
        notes.push("the .git folder is read-only (the git tool runs the git commands that change it)");
    } else if files {
        notes.push("writing outside the project and the temporary folder is refused");
    }
    if (net || refused) && !sandbox.policy().network {
        if sandbox.has_localhost() {
            notes.push("there is no internet, and localhost has only the servers you start here");
        } else if net {
            notes.push("there is no network");
        }
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!(
            "\n[note: commands run in a sandbox where {}. If the task needs more, say what and why, and the user \
             can allow it]",
            notes.join(" and ")
        )
    }
}

/// The number of the job a call means: `job3`, or just `3`. None when no id was given, and what to tell the model when
/// it isn't one.
fn job_number(args: &Value) -> Result<Option<u32>, ToolOutput> {
    let id = match args.get("id") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => return Ok(None),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(other) => other.to_string(),
    };
    match id.strip_prefix("job").unwrap_or(&id).parse() {
        Ok(n) => Ok(Some(n)),
        Err(_) => Err(no_job(&id)),
    }
}

fn no_job(id: &str) -> ToolOutput {
    ToolOutput::err(format!(
        "There is no background command {id:?}. bash_output without an id lists them."
    ))
}

const JOB_NAMES: &[(&str, &str)] = &[("job_id", "id"), ("job", "id"), ("bash_id", "id"), ("shell_id", "id")];

/// `bash_output`: what a background command has printed since last asked.
pub struct BashOutput(pub Arc<Shell>);

impl Tool for BashOutput {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_output".into(),
            description: "Read what a background command has printed since you last asked, and whether it is still \
                          running. Without an id, list the background commands."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "The job's id, such as job1."}}
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        JOB_NAMES
    }
    fn may_repeat(&self) -> bool {
        true
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = match job_number(args) {
            Ok(Some(n)) => self.read(n, ctx.max_output),
            Ok(None) => self.list(),
            Err(e) => e,
        };
        Box::pin(async move { out })
    }
}

impl BashOutput {
    fn list(&self) -> ToolOutput {
        let Ok(jobs) = self.0.jobs.jobs.lock() else {
            return ToolOutput::err("internal error");
        };
        if jobs.is_empty() {
            return ToolOutput::ok("No background commands have been started.");
        }
        let list: Vec<String> = jobs
            .iter()
            .map(|(n, j)| format!("job{n}: {} ({})", j.command, j.state("running for")))
            .collect();
        ToolOutput::ok(list.join("\n"))
    }

    fn read(&self, number: u32, room: usize) -> ToolOutput {
        let Ok(mut jobs) = self.0.jobs.jobs.lock() else {
            return ToolOutput::err("internal error");
        };
        let Some(job) = jobs.get_mut(&number) else {
            return no_job(&format!("job{number}"));
        };
        // Asked before the output is read, so that a command said to have finished has nothing more to show.
        let state = job.state("still running after");
        let new = match job.output.lock() {
            Ok(mut o) => {
                let new = show(&mut o, job.shown, room);
                job.shown = o.dropped + o.text.len();
                new
            }
            Err(_) => String::new(),
        };
        let text = if new.trim().is_empty() { "(nothing new)" } else { &new };
        ToolOutput::ok(format!("{text}\n[job{number}: {state}]"))
    }
}

/// `bash_stop`: stop a background command.
pub struct BashStop(pub Arc<Shell>);

impl Tool for BashStop {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_stop".into(),
            description: "Stop a background command and everything it started.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "The job's id, such as job1."}},
                "required": ["id"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        JOB_NAMES
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = match job_number(args) {
            Err(e) => e,
            Ok(None) => ToolOutput::err("The \"id\" argument is missing."),
            Ok(Some(n)) => match self.0.jobs.jobs.lock() {
                Ok(mut jobs) => match jobs.get_mut(&n) {
                    None => no_job(&format!("job{n}")),
                    Some(job) => {
                        let running = job.running();
                        job.stop();
                        job.stopping = running;
                        if running {
                            ToolOutput::ok(format!("Stopped job{n}."))
                        } else {
                            ToolOutput::ok(format!("job{n} had already finished."))
                        }
                    }
                },
                Err(_) => ToolOutput::err("internal error"),
            },
        };
        Box::pin(async move { out })
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.jobs.stop_all();
    }
}
