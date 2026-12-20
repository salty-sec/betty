//! Putting the system prompt together.
//!
//! The prompt is plain text kept in files, so it can be changed and experimented with without rebuilding Betty. It
//! is made of three parts, in this order:
//!
//! 1. Every `.md` and `.txt` file in the prompt folder, in name order, joined with blank lines. A file whose name
//!    starts with `_` or `.` is skipped, so renaming a file switches it off. With no folder, or nothing in it, the
//!    prompt Betty ships with (`prompts/00-base.md`) is used.
//! 2. The project's own notes: its `AGENTS.md`, or its `CLAUDE.md` when it has no `AGENTS.md`.
//! 3. A few facts about where the work happens: the working folder, the system, the date.
//!
//! What the prompt never holds is the name of the model, its maker or the harness. A model told a name tends to
//! start claiming to be it (lab finding, 2026-11-29), and a model's name is no help to its work.

use std::path::{Path, PathBuf};

/// The prompt Betty ships with.
pub const BUILT_IN: &str = include_str!("../../../prompts/00-base.md");

/// Where the prompt comes from.
#[derive(Clone, Debug, Default)]
pub struct PromptSources {
    /// The prompt folder. None: the built-in prompt.
    pub folder: Option<PathBuf>,
    /// The working folder, where the project's notes are looked for.
    pub cwd: PathBuf,
    /// Today's date, as `YYYY-MM-DD`.
    pub date: String,
}

/// The whole system prompt.
pub fn assemble(sources: &PromptSources) -> String {
    let mut out = base(sources.folder.as_deref());
    if let Some((file, notes)) = project_notes(&sources.cwd) {
        out.push_str(&format!("\n\nNotes for this project, from its {file}:\n\n{notes}"));
    }
    out.push_str(&format!(
        "\n\nWorking folder: {}\nSystem: {} on {}\nToday's date: {}",
        sources.cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        sources.date
    ));
    out
}

/// The prompt folder's files joined, or the built-in prompt when there are none.
pub fn base(folder: Option<&Path>) -> String {
    let mut files: Vec<PathBuf> = folder
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !name.starts_with(['_', '.']) && (name.ends_with(".md") || name.ends_with(".txt")) && p.is_file()
        })
        .collect();
    files.sort();
    let parts: Vec<String> = files
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        BUILT_IN.trim().to_string()
    } else {
        parts.join("\n\n")
    }
}

/// The project's notes and which file they came from: `AGENTS.md` first, `CLAUDE.md` when there is no `AGENTS.md`.
pub fn project_notes(cwd: &Path) -> Option<(&'static str, String)> {
    for file in ["AGENTS.md", "CLAUDE.md"] {
        if let Ok(text) = std::fs::read_to_string(cwd.join(file)) {
            let text = text.trim();
            if !text.is_empty() {
                return Some((file, text.to_string()));
            }
        }
    }
    None
}

/// A rough token count: about four characters a token. Good enough to size replies and report the opening prompt
/// before the server has counted anything.
pub fn rough_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}
