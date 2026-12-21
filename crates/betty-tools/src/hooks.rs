//! Hooks as commands: the person's own programs, run at the points in a turn the core defines.
//!
//! Each hook is a command from the settings, run with `sh -c` in the project folder (outside the sandbox: it is the
//! person's own program, not the model's). It gets the details as one JSON object on its standard input:
//!
//! ```json
//! {"event": "after_tool", "tool": "edit", "args": {...}, "output": "...", "is_error": false,
//!  "cwd": "/home/me/project", "session": "20261220-162149"}
//! ```
//!
//! What its exit code means is the same as in Claude Code, so hooks written for one work with the other:
//!
//! - **0**: carry on. For `after_tool`, anything the hook printed is added to what the model sees.
//! - **2**: for `before_tool`, block the call; for `finish`, send the model back to work. Either way, what the hook
//!   printed on standard error is what the model is told.
//! - **anything else**: the hook went wrong. The person is told; the turn carries on as if the hook weren't there.

use crate::{permissions::wildcard, settings::HookDef};
use betty_core::{BoxFuture, Event, HookVerdict, Hooks, Sink, ToolCall, ToolOutput};
use serde_json::{Value, json};
use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

/// The most of a hook's standard output, and of its standard error, that is kept. A hook printing more is still read
/// to the end, so it never waits on a full pipe, but the rest is dropped: what a hook says goes to the model or the
/// person, and neither needs more than this.
const MAX_HOOK_OUTPUT: usize = 64 * 1024;

/// The hooks from the settings.
pub struct CommandHooks {
    hooks: Vec<HookDef>,
    cwd: PathBuf,
    session: String,
    sink: Arc<dyn Sink>,
}

/// What one hook did.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl CommandHooks {
    pub fn new(hooks: Vec<HookDef>, cwd: PathBuf, session: String, sink: Arc<dyn Sink>) -> Self {
        CommandHooks {
            hooks,
            cwd,
            session,
            sink,
        }
    }

    /// Problems with the hooks as written (an event Betty doesn't know), for the person.
    pub fn problems(&self) -> Vec<String> {
        self.hooks
            .iter()
            .filter(|h| !matches!(h.event.as_str(), "before_tool" | "after_tool" | "finish" | "compact"))
            .map(|h| {
                format!(
                    "A hook for {:?} will never run: the events are before_tool, after_tool, finish and compact",
                    h.event
                )
            })
            .collect()
    }

    fn matching<'a>(&'a self, event: &'a str, tool: Option<&'a str>) -> impl Iterator<Item = &'a HookDef> + 'a {
        self.hooks.iter().filter(move |h| {
            h.event == event
                && match tool {
                    None => true,
                    Some(t) => h.tools.trim().is_empty() || h.tools.split('|').any(|p| wildcard(p.trim(), t)),
                }
        })
    }

    async fn run(&self, hook: &HookDef, mut input: Value) -> Option<Ran> {
        input["cwd"] = json!(self.cwd);
        input["session"] = json!(self.session);
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(&hook.command)
            .current_dir(&self.cwd)
            .env("BETTY_HOOK_EVENT", &hook.event)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A group of its own, so a hook that is stopped takes everything it started with it.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.sink.emit(Event::Notice {
                    message: format!("The {} hook `{}` couldn't start: {e}", hook.event, hook.command),
                });
                return None;
            }
        };
        let mut group = HookGroup(child.id());
        // Writing the input, reading both outputs and waiting all happen together, and the time limit covers all of
        // them: a hook that doesn't read a large input, or prints a lot before it reads, would otherwise wait on Betty
        // while Betty waits on it, for ever.
        let stdout = tokio::spawn(capture(child.stdout.take()));
        let stderr = tokio::spawn(capture(child.stderr.take()));
        let stdin = child.stdin.take();
        let input = input.to_string();
        let work = async {
            let feed = async move {
                if let Some(mut stdin) = stdin {
                    // A hook that exits without reading closes the pipe; that is its choice, not a failure.
                    let _ = stdin.write_all(input.as_bytes()).await;
                }
            };
            tokio::join!(feed, child.wait()).1
        };
        let result = tokio::time::timeout(Duration::from_secs(hook.timeout.max(1)), work).await;
        if matches!(result, Ok(Ok(_))) {
            // The shell finished and has been reaped, so its id may already be someone else's: leave the group be.
            group.disarm();
        } else {
            // Still running after the time limit: stop the whole group, so nothing the hook started keeps running.
            group.stop();
        }
        // The rest of the output. Something the hook left running in the background may hold the pipes open, so
        // don't wait long for the end.
        let mut outputs = Vec::new();
        for task in [stdout, stderr] {
            let abort = task.abort_handle();
            match tokio::time::timeout(Duration::from_secs(1), task).await {
                Ok(Ok(bytes)) => outputs.push(bytes),
                _ => {
                    abort.abort();
                    outputs.push(Vec::new());
                }
            }
        }
        let err = outputs.pop().unwrap_or_default();
        let out = outputs.pop().unwrap_or_default();
        match result.map(|r| r.map(|status| (status, out, err))) {
            Ok(Ok((status, out, err))) => {
                let ran = Ran {
                    code: status.code(),
                    stdout: String::from_utf8_lossy(&out).trim().to_string(),
                    stderr: String::from_utf8_lossy(&err).trim().to_string(),
                };
                if !matches!(ran.code, Some(0) | Some(2)) {
                    let detail = if ran.stderr.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", betty_core::tool::clip_middle(&ran.stderr, 300))
                    };
                    self.sink.emit(Event::Notice {
                        message: format!(
                            "The {} hook `{}` failed ({}){detail}; carrying on without it",
                            hook.event,
                            hook.command,
                            ran.code
                                .map_or("stopped by a signal".into(), |c| format!("exit code {c}"))
                        ),
                    });
                }
                Some(ran)
            }
            Ok(Err(e)) => {
                self.sink.emit(Event::Notice {
                    message: format!("The {} hook `{}` failed: {e}", hook.event, hook.command),
                });
                None
            }
            Err(_) => {
                self.sink.emit(Event::Notice {
                    message: format!(
                        "The {} hook `{}` was still running after {} seconds and was stopped",
                        hook.event, hook.command, hook.timeout
                    ),
                });
                None
            }
        }
    }
}

/// Read a hook's output to the end, keeping the first [`MAX_HOOK_OUTPUT`] bytes.
async fn capture(from: Option<impl AsyncRead + Unpin>) -> Vec<u8> {
    let mut kept = Vec::new();
    let Some(mut from) = from else {
        return kept;
    };
    let mut buf = [0u8; 8_192];
    loop {
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = MAX_HOOK_OUTPUT.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
    kept
}

/// A hook's process group, stopped after the time limit or when dropped (the turn was cancelled while the hook ran).
///
/// The group's id is the shell's process id. It is only ever signalled while the shell hasn't been reaped: a process
/// that hasn't been reaped keeps its id, so the id can't belong to anyone else yet. Once the shell has finished and
/// been reaped the guard is disarmed, because from then on the id may be given to a new process.
struct HookGroup(Option<u32>);

impl HookGroup {
    fn disarm(&mut self) {
        self.0 = None;
    }

    fn stop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.0.take() {
            use nix::{sys::signal, unistd::Pid};
            let _ = signal::killpg(Pid::from_raw(pgid as i32), signal::Signal::SIGKILL);
        }
        #[cfg(not(unix))]
        {
            self.0 = None;
        }
    }
}

impl Drop for HookGroup {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Hooks for CommandHooks {
    fn before_tool<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, HookVerdict> {
        Box::pin(async move {
            for hook in self.matching("before_tool", Some(&call.name)) {
                let input = json!({"event": "before_tool", "tool": call.name, "args": call.args});
                if let Some(ran) = self.run(hook, input).await
                    && ran.code == Some(2)
                {
                    let why = if ran.stderr.is_empty() { ran.stdout } else { ran.stderr };
                    return HookVerdict::Block(why);
                }
            }
            HookVerdict::Continue
        })
    }

    fn after_tool<'a>(&'a self, call: &'a ToolCall, output: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let mut notes = Vec::new();
            for hook in self.matching("after_tool", Some(&call.name)) {
                let input = json!({
                    "event": "after_tool", "tool": call.name, "args": call.args,
                    "output": output.text, "is_error": output.is_error,
                });
                if let Some(ran) = self.run(hook, input).await {
                    let said = match ran.code {
                        Some(0) => ran.stdout,
                        Some(2) => ran.stderr,
                        _ => String::new(),
                    };
                    if !said.is_empty() {
                        notes.push(said);
                    }
                }
            }
            (!notes.is_empty()).then(|| notes.join("\n"))
        })
    }

    fn on_finish<'a>(&'a self, final_text: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            for hook in self.matching("finish", None) {
                let input = json!({"event": "finish", "final_text": final_text});
                if let Some(ran) = self.run(hook, input).await
                    && ran.code == Some(2)
                {
                    let why = if ran.stderr.is_empty() { ran.stdout } else { ran.stderr };
                    if !why.is_empty() {
                        return Some(why);
                    }
                }
            }
            None
        })
    }

    fn on_compact<'a>(&'a self, summary: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for hook in self.matching("compact", None) {
                let _ = self.run(hook, json!({"event": "compact", "summary": summary})).await;
            }
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    fn hooks(dir: &std::path::Path, event: &str, command: &str, timeout: u64) -> CommandHooks {
        CommandHooks::new(
            vec![HookDef {
                event: event.into(),
                tools: String::new(),
                command: command.into(),
                timeout,
            }],
            dir.to_path_buf(),
            "test".into(),
            Arc::new(betty_core::event::Discard),
        )
    }

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("betty-hooks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn a_hook_that_never_reads_a_large_input_doesnt_hang_the_turn() {
        let d = folder("stdin");
        // The hook neither reads its input nor ends: only the time limit can stop it, so it must cover the input.
        let h = hooks(&d, "before_tool", "sleep 30", 1);
        let call = ToolCall::new(
            "c",
            "write",
            json!({"path": "a", "content": "x".repeat(4 * 1024 * 1024)}),
        );
        let started = Instant::now();
        let verdict = h.before_tool(&call).await;
        assert!(matches!(verdict, HookVerdict::Continue));
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_hook_that_prints_a_lot_before_reading_is_read_and_its_output_capped() {
        let d = folder("stdout");
        let h = hooks(
            &d,
            "after_tool",
            "head -c 300000 /dev/zero | tr '\\0' a; cat >/dev/null",
            10,
        );
        let call = ToolCall::new("c", "write", json!({"content": "y".repeat(1024 * 1024)}));
        let started = Instant::now();
        let note = h.after_tool(&call, &ToolOutput::ok("done")).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(8));
        assert_eq!(note.len(), MAX_HOOK_OUTPUT);
        let _ = std::fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn a_hook_past_its_time_limit_is_stopped_with_everything_it_started() {
        let d = folder("timeout");
        let h = hooks(&d, "compact", "sleep 30 & echo $! > child.pid; wait", 1);
        let started = Instant::now();
        h.on_compact("summary").await;
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(d.join("child.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The child is killed with its group; give the system a moment to reap it.
        let mut gone = false;
        for _ in 0..50 {
            if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(gone, "the hook's child {pid} was still running");
        let _ = std::fs::remove_dir_all(d);
    }
}
