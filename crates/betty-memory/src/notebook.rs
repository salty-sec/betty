//! The notebook: the model's own short working notes for one conversation.
//!
//! A long piece of work outgrows the model's context, and compaction then replaces the older messages with a
//! summary. A summary loses detail: the plan, the finding that took twenty minutes, the list of what is left. The
//! notebook is where the model keeps those, in its own words, and it survives compaction word for word: the
//! [`Hooks`] implementation hands it to the core, which adds it after the summary.
//!
//! The notebook is kept in memory for the session and, when the front end gives it a file (next to the session's
//! log, say), mirrored there after every change, so a resumed session gets it back and the person can read it. It
//! is capped at [`NOTEBOOK_MAX`] characters: a notebook is useful because it is short, and a write that would make it
//! longer is refused with a message asking the model to condense it.

use betty_core::{BoxFuture, Hooks, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use betty_tools::args;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// The most the notebook holds, in characters.
pub const NOTEBOOK_MAX: usize = 4_000;

/// The heading the notebook carries when it is added to a compaction summary.
pub const KEPT_HEADING: &str = "Your notebook (kept through compaction):";

/// The model's working notes for one conversation.
pub struct Notebook {
    text: Mutex<String>,
    save_to: Option<PathBuf>,
}

impl Notebook {
    /// A notebook, mirrored to `save_to` after every change when a path is given. If that file already exists (a
    /// resumed session), the notebook starts with what it holds, cut to the cap if someone made it longer by hand.
    pub fn new(save_to: Option<PathBuf>) -> Notebook {
        let start = save_to
            .as_deref()
            .and_then(read_small_file)
            .map(|t| t.trim().chars().take(NOTEBOOK_MAX).collect())
            .unwrap_or_default();
        Notebook {
            text: Mutex::new(start),
            save_to,
        }
    }

    /// What the notebook holds now, for the front end to show. Empty when nothing has been written.
    pub fn content(&self) -> String {
        self.text.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// The file the notebook is mirrored to, if any.
    pub fn file(&self) -> Option<&Path> {
        self.save_to.as_deref()
    }

    /// Carry out one action and say what happened, in words for the model.
    fn act(&self, args: &Value) -> ToolOutput {
        let action = args::opt_text(args, "action").unwrap_or("read").trim().to_lowercase();
        let Ok(mut text) = self.text.lock() else {
            return ToolOutput::err("The notebook can't be used just now. Carry on without it.");
        };
        let new_text = match action.as_str() {
            "read" => {
                return ToolOutput::ok(if text.is_empty() {
                    "The notebook is empty.".to_string()
                } else {
                    text.clone()
                });
            }
            "clear" => String::new(),
            "write" | "append" => {
                let Some(given) = args::opt_text(args, "text").map(str::trim).filter(|t| !t.is_empty()) else {
                    return ToolOutput::err(format!("The \"text\" argument is missing: give the text to {action}."));
                };
                if action == "write" || text.is_empty() {
                    given.to_string()
                } else {
                    format!("{}\n{given}", text.trim_end())
                }
            }
            other => {
                return ToolOutput::err(format!(
                    "There is no {other:?} action. Use read, write (replace the notes), append (add to them) or \
                     clear."
                ));
            }
        };
        let size = new_text.chars().count();
        if size > NOTEBOOK_MAX {
            return ToolOutput::err(format!(
                "Not saved: the notebook holds at most {NOTEBOOK_MAX} characters, and this would make it {size}. \
                 Condense it: write a shorter version that keeps only what still matters."
            ));
        }
        *text = new_text;
        let mut out = if text.is_empty() {
            "The notebook is now empty.".to_string()
        } else {
            format!("Saved. The notebook holds {size} of {NOTEBOOK_MAX} characters.")
        };
        if let Some(path) = &self.save_to
            && let Err(e) = save(path, &text)
        {
            out.push_str(&format!(
                " (It couldn't be saved to disk, so it lasts for this conversation only: {e}.)"
            ));
        }
        ToolOutput::ok(out)
    }
}

/// Read a file of a sensible size, or nothing. The notebook's file is tiny; anything else there is not the notebook.
fn read_small_file(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 1_000_000 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// Write the notebook's file whole, through a temporary file and a rename, so a crash never leaves half a notebook.
fn save(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("md.tmp");
    std::fs::write(
        &tmp,
        if text.is_empty() {
            String::new()
        } else {
            format!("{text}\n")
        },
    )?;
    std::fs::rename(&tmp, path)
}

impl Hooks for Notebook {
    fn keep_through_compaction<'a>(&'a self) -> BoxFuture<'a, Option<String>> {
        let text = self.content();
        Box::pin(async move { (!text.trim().is_empty()).then(|| format!("{KEPT_HEADING}\n\n{}", text.trim())) })
    }
}

/// `notebook`: the tool the model keeps its notes with.
pub struct NotebookTool(pub Arc<Notebook>);

impl Tool for NotebookTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "notebook".into(),
            description: "Your short working notes for this conversation: the plan, findings, what's left. They are \
                          kept word for word when older messages are summarized."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["read", "write", "append", "clear"]},
                    "text": {"type": "string", "description": "For write (replaces the notes) and append."}
                },
                "required": ["action"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Talk
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = self.0.act(args);
        Box::pin(async move { out })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(nb: &Notebook, args: Value) -> ToolOutput {
        nb.act(&args)
    }

    #[test]
    fn write_append_read_and_clear() {
        let nb = Notebook::new(None);
        assert_eq!(call(&nb, json!({"action": "read"})).text, "The notebook is empty.");
        assert!(!call(&nb, json!({"action": "write", "text": "Plan: fix the parser."})).is_error);
        assert!(
            !call(
                &nb,
                json!({"action": "append", "text": "Found: the bug is in split()."})
            )
            .is_error
        );
        assert_eq!(nb.content(), "Plan: fix the parser.\nFound: the bug is in split().");
        assert!(!call(&nb, json!({"action": "write", "text": "Left: tests."})).is_error);
        assert_eq!(call(&nb, json!({"action": "read"})).text, "Left: tests.");
        call(&nb, json!({"action": "clear"}));
        assert_eq!(nb.content(), "");
    }

    #[test]
    fn writes_past_the_cap_are_refused_and_change_nothing() {
        let nb = Notebook::new(None);
        call(&nb, json!({"action": "write", "text": "keep me"}));
        let out = call(&nb, json!({"action": "write", "text": "x".repeat(NOTEBOOK_MAX + 1)}));
        assert!(out.is_error && out.text.contains("Condense"));
        assert_eq!(nb.content(), "keep me");
        let out = call(&nb, json!({"action": "append", "text": "y".repeat(NOTEBOOK_MAX)}));
        assert!(out.is_error);
        assert_eq!(nb.content(), "keep me");
        // Exactly at the cap is fine.
        assert!(!call(&nb, json!({"action": "write", "text": "z".repeat(NOTEBOOK_MAX)})).is_error);
    }

    #[test]
    fn bad_calls_say_what_to_do() {
        let nb = Notebook::new(None);
        assert!(call(&nb, json!({"action": "write"})).is_error);
        let out = call(&nb, json!({"action": "erase"}));
        assert!(out.is_error && out.text.contains("append"));
    }

    #[tokio::test]
    async fn the_notebook_is_kept_through_compaction() {
        let nb = Notebook::new(None);
        assert_eq!(nb.keep_through_compaction().await, None);
        call(&nb, json!({"action": "write", "text": "Left: the docs."}));
        assert_eq!(
            nb.keep_through_compaction().await.unwrap(),
            format!("{KEPT_HEADING}\n\nLeft: the docs.")
        );
    }

    #[test]
    fn the_file_mirrors_the_notebook_and_is_read_back() {
        let dir = std::env::temp_dir().join(format!("betty-notebook-{}", std::process::id()));
        let file = dir.join("sessions/abc.notebook.md");
        let nb = Notebook::new(Some(file.clone()));
        call(&nb, json!({"action": "write", "text": "Plan: one."}));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "Plan: one.\n");
        let again = Notebook::new(Some(file.clone()));
        assert_eq!(again.content(), "Plan: one.");
        call(&again, json!({"action": "clear"}));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_file_that_cannot_be_written_leaves_the_notebook_working() {
        let nb = Notebook::new(Some(PathBuf::from("/proc/no-such-place/notebook.md")));
        let out = call(&nb, json!({"action": "write", "text": "still here"}));
        assert!(!out.is_error && out.text.contains("couldn't be saved"));
        assert_eq!(nb.content(), "still here");
    }
}
