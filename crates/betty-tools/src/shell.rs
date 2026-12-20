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
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt};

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

/// Kills a command's whole process group when dropped, so a command stopped partway leaves nothing running.
struct GroupGuard {
    pgid: Option<u32>,
}

impl GroupGuard {
    fn kill(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            kill_group(pgid);
        }
    }
    fn disarm(&mut self) {
        self.pgid = None;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(unix)]
fn kill_group(pgid: u32) {
    use nix::{sys::signal, unistd::Pid};
    let pid = Pid::from_raw(pgid as i32);
    let _ = signal::killpg(pid, signal::Signal::SIGTERM);
    // Give it a moment to finish cleanly, then make sure.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        let _ = signal::killpg(pid, signal::Signal::SIGKILL);
    });
}

#[cfg(not(unix))]
fn kill_group(_pgid: u32) {}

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
    guard: GroupGuard,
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

    /// Stop every background command.
    pub fn stop_all(&self) {
        if let Ok(mut jobs) = self.jobs.lock() {
            for job in jobs.values_mut() {
                job.guard.kill();
            }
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
        let mut guard = GroupGuard { pgid: child.id() };
        let output = Arc::new(Mutex::new(Output::default()));
        let out_task = child.stdout.take().map(|s| tokio::spawn(pump(s, output.clone())));
        let err_task = child.stderr.take().map(|s| tokio::spawn(pump(s, output.clone())));
        let started = Instant::now();
        let status = tokio::time::timeout(limit, child.wait()).await;
        let timed_out = status.is_err();
        if timed_out {
            guard.kill();
        } else {
            // The shell has finished; anything it left running in the background goes too.
            guard.kill();
        }
        // Wait briefly for the last of the output to be read.
        for task in [out_task, err_task].into_iter().flatten() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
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
        let guard = GroupGuard { pgid: child.id() };
        let st = status.clone();
        tokio::spawn(async move {
            let done = match child.wait().await {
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
                    guard,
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
    let mut notes = Vec::new();
    if files {
        notes.push("writing outside the project and the temporary folder is refused");
    }
    if net && !sandbox.policy().network {
        notes.push("there is no network");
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
                        let running = job.status.lock().is_ok_and(|s| s.is_none());
                        job.guard.kill();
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
        if let Ok(mut jobs) = self.jobs.jobs.lock() {
            for job in jobs.values_mut() {
                job.guard.disarm();
            }
        }
    }
}
