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
use tokio::io::AsyncWriteExt;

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
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.sink.emit(Event::Notice {
                    message: format!("The {} hook `{}` couldn't start: {e}", hook.event, hook.command),
                });
                return None;
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.to_string().as_bytes()).await;
        }
        match tokio::time::timeout(Duration::from_secs(hook.timeout.max(1)), child.wait_with_output()).await {
            Ok(Ok(out)) => {
                let ran = Ran {
                    code: out.status.code(),
                    stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
                    stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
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
