//! How events are shown: as text for a person at a terminal, or as JSON lines for an app.
//!
//! For people, the model's words go to standard output and everything else (tool calls, results, costs) goes to
//! standard error, so `betty script demo.json > answer.txt` keeps just the answer.

use betty_core::{Event, LeftAlone, PutBack, Sink, tool::clip_middle};
use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

/// One JSON object per event, one per line, on standard output.
#[derive(Default)]
pub struct JsonLines {
    /// Told whenever an event couldn't be written.
    lost: Arc<Notify>,
}

impl JsonLines {
    /// Waits until nobody reads the events any more: the app has ended, or the connection it came over was lost. It
    /// finds out within a second, also while there is nothing to tell the app. Waited for again, it returns again.
    pub fn nobody_reads(&self) -> impl Future<Output = ()> + Send + use<> {
        let lost = self.lost.clone();
        async move {
            loop {
                tokio::select! {
                    () = lost.notified() => return,
                    () = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                if reader_gone() {
                    return;
                }
            }
        }
    }
}

/// Whether the other end of standard output is closed.
#[cfg(unix)]
fn reader_gone() -> bool {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    let out = std::io::stdout();
    // Asked for nothing, poll still tells of an end that is closed.
    let mut fds = [PollFd::new(out.as_fd(), PollFlags::empty())];
    poll(&mut fds, PollTimeout::ZERO).is_ok_and(|n| n > 0)
        && fds[0]
            .revents()
            .is_some_and(|r| r.intersects(PollFlags::POLLERR | PollFlags::POLLHUP))
}

#[cfg(not(unix))]
fn reader_gone() -> bool {
    false
}

impl Sink for JsonLines {
    fn emit(&self, event: Event) {
        if let Ok(line) = serde_json::to_string(&event) {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                self.lost.notify_one();
            }
        }
    }
}

/// Text for a person.
#[derive(Default)]
pub struct Terminal {
    /// The last thing printed was the model's streaming text, with no newline after it yet.
    mid_text: AtomicBool,
    /// The last thing printed was the model's streaming thinking (on standard error), with no newline after it yet.
    mid_thinking: AtomicBool,
}

impl Terminal {
    fn end_text(&self) {
        if self.mid_text.swap(false, Ordering::SeqCst) {
            println!();
        }
        self.end_thinking();
    }

    fn end_thinking(&self) {
        if self.mid_thinking.swap(false, Ordering::SeqCst) {
            eprintln!();
        }
    }
}

impl Sink for Terminal {
    fn emit(&self, event: Event) {
        match event {
            Event::Ready {
                model,
                tools,
                opening_tokens,
                ..
            } => {
                eprintln!(
                    "[betty {} · model: {model} · {} tools · opening prompt about {opening_tokens} tokens]",
                    env!("CARGO_PKG_VERSION"),
                    tools.len()
                );
            }
            // Only an app sends messages while the model works, and an app reads the events themselves.
            Event::TurnStart { .. } | Event::MessageRead { .. } => {}
            Event::Text { delta } => {
                self.end_thinking();
                print!("{delta}");
                let _ = std::io::stdout().flush();
                self.mid_text.store(true, Ordering::SeqCst);
            }
            Event::Thinking { delta } => {
                if self.mid_text.swap(false, Ordering::SeqCst) {
                    println!();
                }
                if !self.mid_thinking.swap(true, Ordering::SeqCst) {
                    eprint!("(thinking) ");
                }
                eprint!("{delta}");
                let _ = std::io::stderr().flush();
            }
            Event::ToolProgress { name, chars, path } => {
                eprintln!("  … {name} {}: {chars} characters so far", path.unwrap_or_default());
            }
            Event::ToolCall { name, args, .. } => {
                self.end_text();
                eprintln!("→ {name} {}", clip_middle(&args.to_string(), 200));
            }
            Event::ApprovalNeeded { .. } => {}
            Event::ApprovalGiven { allowed, reason, .. } => {
                if !allowed {
                    let why = if reason.is_empty() {
                        String::new()
                    } else {
                        format!(": {reason}")
                    };
                    eprintln!("  refused{why}");
                }
            }
            Event::ToolResult {
                ok, output, ms, images, ..
            } => {
                let first = output.lines().next().unwrap_or("");
                let more = output.lines().count().saturating_sub(1);
                let more = if more > 0 {
                    format!(" (+{more} lines)")
                } else {
                    String::new()
                };
                let pictures = match images {
                    0 => String::new(),
                    1 => " (+1 picture)".into(),
                    n => format!(" (+{n} pictures)"),
                };
                eprintln!(
                    "  {} {}{more}{pictures} [{ms} ms]",
                    if ok { "ok" } else { "failed" },
                    clip_middle(first, 160)
                );
            }
            Event::Step {
                n,
                usage,
                stop,
                max_tokens,
                ..
            } => {
                self.end_text();
                let limit = max_tokens.map(|m| format!(", limit {m}")).unwrap_or_default();
                eprintln!(
                    "[call {n}: read {} ({} cached), wrote {}{limit}, stopped: {stop:?}]",
                    usage.prompt_tokens, usage.cached_tokens, usage.completion_tokens
                );
            }
            Event::TurnEnd { steps, reason, .. } => {
                self.end_text();
                eprintln!("[turn over after {steps} model call(s): {reason:?}]");
            }
            Event::Error { message, .. } => {
                self.end_text();
                eprintln!("error: {message}");
            }
            Event::Notice { message } | Event::Server { message, .. } => {
                self.end_text();
                eprintln!("[{message}]");
            }
            Event::Trimmed { results, chars_saved } => {
                self.end_text();
                eprintln!("[trimmed {results} old tool result(s) to make room, about {chars_saved} characters]");
            }
            Event::Compacted {
                before_tokens,
                after_tokens,
                ..
            } => {
                self.end_text();
                eprintln!("[compacted the conversation: about {before_tokens} tokens down to about {after_tokens}]");
            }
            Event::Rewound {
                request,
                messages_removed,
                ..
            } => {
                eprintln!("[went back to before request {request}; {messages_removed} message(s) removed]");
            }
            Event::RewindPlan {
                request,
                text,
                files,
                left,
                cannot,
                error,
                ..
            } => {
                if !error.is_empty() {
                    return eprintln!("{error}");
                }
                let short: String = text.chars().take(100).collect();
                eprintln!("/rewind {request} would take back: {short}");
                show_files("Would put back", &files, &left);
                for c in cannot {
                    eprintln!("{c}");
                }
            }
            Event::FilesPutBack { files, left, cannot } => {
                if files.is_empty() && left.is_empty() {
                    eprintln!("No files had to be put back.");
                }
                show_files("Files put back", &files, &left);
                for c in cannot {
                    eprintln!("{c}");
                }
            }
            Event::Redone { requests, files, left } => {
                eprintln!("[took the rewind back; {requests} request(s) are in the conversation again]");
                show_files("Files changed again", &files, &left);
            }
            Event::EffortChanged { level } => {
                if level.is_empty() {
                    eprintln!("[effort: none]");
                } else {
                    eprintln!("[effort: {level}]");
                }
            }
            Event::ModeChanged { mode } => eprintln!("[mode: {}]", mode.replace('_', " ")),
            // The terminal's prompts print questions, approval requests and plans themselves.
            Event::Question { .. } | Event::ApprovalRequest { .. } | Event::PlanReady { .. } => {}
        }
    }
}

/// What a rewind does to the files, a line for what is put back and one for each file that is left alone.
fn show_files(what: &str, files: &[PutBack], left: &[LeftAlone]) {
    if !files.is_empty() {
        let files: Vec<String> = files
            .iter()
            .map(|f| match f.how.as_str() {
                "removed" => format!("{} (removed)", f.path),
                "brought_back" => format!("{} (brought back)", f.path),
                _ => f.path.clone(),
            })
            .collect();
        eprintln!("{what}: {}.", files.join(", "));
    }
    for l in left {
        eprintln!("Left as it is: {}, because {}.", l.path, l.why);
    }
}
