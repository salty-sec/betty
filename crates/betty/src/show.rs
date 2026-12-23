//! How events are shown: as text for a person at a terminal, or as JSON lines for an app.
//!
//! For people, the model's words go to standard output and everything else (tool calls, results, costs) goes to
//! standard error, so `betty script demo.json > answer.txt` keeps just the answer.

use betty_core::{Event, Sink, tool::clip_middle};
use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
};

/// One JSON object per event, one per line, on standard output.
pub struct JsonLines;

impl Sink for JsonLines {
    fn emit(&self, event: Event) {
        if let Ok(line) = serde_json::to_string(&event) {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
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
            Event::TurnStart { .. } => {}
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
            } => {
                eprintln!("[went back to before request {request}; {messages_removed} message(s) removed]");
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
