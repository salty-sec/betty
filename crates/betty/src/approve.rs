//! Asking the person at the terminal before a tool changes anything.

use betty_core::{Approver, BoxFuture, Decision, ToolCall, tool::clip_middle};
use std::io::{BufRead, IsTerminal, Write};

/// Asks on the terminal. When nobody is there to ask (input isn't a terminal), the answer is no, and the model is
/// told how the person can allow changes.
pub struct Ask;

impl Approver for Ask {
    fn decide<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, Decision> {
        let question = format!(
            "Allow {} {}? [y/N] ",
            call.name,
            clip_middle(&call.args.to_string(), 300)
        );
        Box::pin(async move {
            if !std::io::stdin().is_terminal() {
                return Decision::Deny("no one was at the terminal to approve it (betty was run without --yes)".into());
            }
            let answer = tokio::task::spawn_blocking(move || {
                eprint!("{question}");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                let _ = std::io::stdin().lock().read_line(&mut line);
                line
            })
            .await
            .unwrap_or_default();
            match answer.trim().to_lowercase().as_str() {
                "y" | "yes" => Decision::Allow,
                _ => Decision::Deny(String::new()),
            }
        })
    }
}
