//! Running commands: in the foreground with a time limit, or in the background with their output kept for later.
//!
//! Every command runs through the [`Sandbox`], which decides how it starts. Each command gets a process group of
//! its own, so stopping it (a time limit, the person pressing Ctrl-C, `bash_stop`) stops everything it started, not
//! just the shell.

use crate::{args, sandbox::Sandbox};
use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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
/// The most output kept for one background command; older output is dropped first.
const MAX_JOB_OUTPUT: usize = 1024 * 1024;

/// Output as it arrives from both stdout and stderr, in arrival order.
#[derive(Default, Debug)]
struct Output {
    text: String,
    /// Characters dropped from the front because the buffer was full.
    dropped: usize,
}

impl Output {
    fn push(&mut self, chunk: &str) {
        self.text.push_str(chunk);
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

fn spawn(sandbox: &Sandbox, script: &str, ctx: &ToolCtx) -> std::io::Result<tokio::process::Child> {
    let mut cmd = sandbox.command(script, &ctx.cwd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        // Tools that page or colour their output behave better told there is no terminal.
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("TERM", "dumb")
        .env("NO_COLOR", "1");
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn()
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
}

impl Job {
    fn running(&self) -> bool {
        self.status.lock().is_ok_and(|s| s.is_none())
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
    jobs: Mutex<BTreeMap<String, Job>>,
    next: Mutex<u32>,
}

impl Jobs {
    /// The background commands, for the person: id, command, and whether each is still running.
    pub fn list(&self) -> Vec<(String, String, bool)> {
        self.jobs
            .lock()
            .map(|jobs| {
                jobs.iter()
                    .map(|(id, j)| {
                        (
                            id.clone(),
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
        let mut child = match spawn(&self.0.sandbox, command, ctx) {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(format!("Couldn't start the command: {e}")),
        };
        let output = Arc::new(Mutex::new(Output::default()));
        let out_task = child.stdout.take().map(|s| tokio::spawn(pump(s, output.clone())));
        let err_task = child.stderr.take().map(|s| tokio::spawn(pump(s, output.clone())));
        // From here on, a cancelled call (Ctrl-C) stops the command's whole group when this is dropped.
        let mut running = Running::new(child);
        let started = Instant::now();
        // When the shell finishes, anything it left running in the background is killed with it (see `Group`).
        let status = tokio::time::timeout(limit, running.wait()).await;
        if status.is_err() {
            running.stop().await;
        }
        // Wait briefly for the last of the output to be read. The whole group has gone by now, so the pipes close at
        // once unless something escaped the group; the wait is kept short so that the grace period and this together
        // stay inside the two seconds left before the loop's own limit.
        let drain_until = Instant::now() + Duration::from_secs(1);
        for task in [out_task, err_task].into_iter().flatten() {
            let left = drain_until.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(left, task).await;
        }
        let text = output.lock().map(|o| o.text.clone()).unwrap_or_default();
        let mut text = text.trim_end().to_string();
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
        let mut child = match spawn(&self.0.sandbox, command, ctx) {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(format!("Couldn't start the command: {e}")),
        };
        let id = {
            let mut next = self.0.jobs.next.lock().unwrap_or_else(|e| e.into_inner());
            *next += 1;
            format!("job{next}")
        };
        let output = Arc::new(Mutex::new(Output::default()));
        let status = Arc::new(Mutex::new(None));
        if let Some(s) = child.stdout.take() {
            tokio::spawn(pump(s, output.clone()));
        }
        if let Some(s) = child.stderr.take() {
            tokio::spawn(pump(s, output.clone()));
        }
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
            if let Ok(mut s) = st.lock() {
                *s = Some(done);
            }
        });
        if let Ok(mut jobs) = self.0.jobs.jobs.lock() {
            jobs.insert(
                id.clone(),
                Job {
                    command: command.to_string(),
                    started: Instant::now(),
                    output,
                    shown: 0,
                    status,
                    group,
                    stop,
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
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = self.read(args::opt_text(args, "id"));
        Box::pin(async move { out })
    }
}

impl BashOutput {
    fn read(&self, id: Option<&str>) -> ToolOutput {
        let Ok(mut jobs) = self.0.jobs.jobs.lock() else {
            return ToolOutput::err("internal error");
        };
        let Some(id) = id else {
            if jobs.is_empty() {
                return ToolOutput::ok("No background commands have been started.");
            }
            let list: Vec<String> = jobs
                .iter()
                .map(|(id, j)| {
                    let state = j
                        .status
                        .lock()
                        .ok()
                        .and_then(|s| s.clone())
                        .unwrap_or_else(|| format!("running for {} s", j.started.elapsed().as_secs()));
                    format!("{id}: {} ({state})", j.command)
                })
                .collect();
            return ToolOutput::ok(list.join("\n"));
        };
        let Some(job) = jobs.get_mut(id) else {
            return ToolOutput::err(format!("There is no background command {id:?}."));
        };
        let (new, dropped) = match job.output.lock() {
            Ok(o) => {
                let start = job.shown.saturating_sub(o.dropped).min(o.text.len());
                let mut start = start;
                while !o.text.is_char_boundary(start) {
                    start += 1;
                }
                let lost = o.dropped.saturating_sub(job.shown);
                job.shown = o.dropped + o.text.len();
                (o.text[start..].to_string(), lost)
            }
            Err(_) => (String::new(), 0),
        };
        let state = job
            .status
            .lock()
            .ok()
            .and_then(|s| s.clone())
            .unwrap_or_else(|| format!("still running ({} s so far)", job.started.elapsed().as_secs()));
        let mut text = if new.trim().is_empty() {
            "(nothing new)".to_string()
        } else {
            new.trim_end().to_string()
        };
        if dropped > 0 {
            text = format!("[{dropped} characters of older output were dropped]\n{text}");
        }
        ToolOutput::ok(format!("{text}\n[{id}: {state}]"))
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
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = match args::text(args, "id") {
            Err(e) => e,
            Ok(id) => match self.0.jobs.jobs.lock() {
                Ok(mut jobs) => match jobs.get_mut(id) {
                    None => ToolOutput::err(format!("There is no background command {id:?}.")),
                    Some(job) => {
                        let running = job.running();
                        job.stop();
                        if running {
                            ToolOutput::ok(format!("Stopped {id}."))
                        } else {
                            ToolOutput::ok(format!("{id} had already finished."))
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
