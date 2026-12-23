//! Finding files by name (`glob`) and by content (`grep`).
//!
//! Both walk the project the way git sees it: files that `.gitignore` leaves out (build output, `node_modules`,
//! downloaded dependencies) are skipped, as is the `.git` folder itself, so a search returns the project's own
//! files and not a flood of generated ones.

use crate::{
    args,
    files::{blocking, is_binary},
    paths,
};
use betty_core::{BoxFuture, Tool, ToolCtx, ToolOutput, ToolSpec};
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

/// The most files `glob` lists, and the most lines `grep` returns, unless asked for fewer.
const MAX_RESULTS: usize = 200;
/// Files larger than this are not searched by `grep`.
const MAX_GREP_FILE: u64 = 4 * 1024 * 1024;

fn walker(root: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build()
}

/// A glob pattern, matched against a path relative to the folder searched. `*` and `?` stay within one folder and
/// `**` crosses folders, so `src/*.rs` finds `src/main.rs` but not `src/a/b.rs`. A pattern with no folder part
/// (`*.rs`) matches at any depth, as people expect.
fn glob_matcher(pattern: &str) -> Result<GlobMatcher, ToolOutput> {
    let pattern = pattern.trim_start_matches("./");
    let pattern = if pattern.contains('/') {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    };
    GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| ToolOutput::err(format!("{pattern:?} isn't a valid glob pattern: {e}")))
}

/// A path found in a search, for the model: relative to the working folder when it is under it, otherwise as it was
/// found (links not followed, so the model sees the path it can use again).
fn shown_path(cwd: &Path, path: &Path) -> String {
    match path.strip_prefix(cwd) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.display().to_string(),
        _ => path.display().to_string(),
    }
}

/// `glob`: files whose path matches a pattern, newest first.
pub struct GlobTool;

impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "Find files by name with a glob pattern such as **/*.rs or src/**/test_*.py. Lists the \
                          newest first and skips files .gitignore leaves out."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "The glob pattern."},
                    "path": {"type": "string", "description": "The folder to search (the working folder if not given)."}
                },
                "required": ["pattern"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let (args, cwd) = (args.clone(), ctx.cwd.clone());
        Box::pin(blocking(move || glob(&args, &cwd)))
    }
}

fn glob(args: &Value, cwd: &Path) -> Result<ToolOutput, ToolOutput> {
    let pattern = args::text(args, "pattern")?;
    let shown_root = args::opt_text(args, "path").unwrap_or(".");
    let root = paths::resolve(cwd, shown_root);
    if !root.is_dir() {
        return Err(ToolOutput::err(format!("{shown_root} isn't a folder.")));
    }
    let matcher = glob_matcher(pattern)?;
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in walker(&root).flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&root) else {
            continue;
        };
        if matcher.is_match(rel) {
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            found.push((mtime, entry.path().to_path_buf()));
        }
    }
    if found.is_empty() {
        return Ok(ToolOutput::ok(format!("No files match {pattern} in {shown_root}.")));
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let total = found.len();
    let list: Vec<String> = found
        .iter()
        .take(MAX_RESULTS)
        .map(|(_, p)| shown_path(cwd, p))
        .collect();
    let mut out = list.join("\n");
    if total > MAX_RESULTS {
        out.push_str(&format!(
            "\n[{total} files match; the newest {MAX_RESULTS} are shown. Narrow the pattern to see the rest.]"
        ));
    }
    Ok(ToolOutput::ok(out))
}

/// `grep`: lines matching a regular expression.
pub struct GrepTool;

impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Search file contents with a regular expression. Shows matching lines with their file and \
                          line number; output \"files\" lists only the files, \"count\" counts matches per file."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "A regular expression (Rust regex syntax)."},
                    "path": {"type": "string", "description": "A file or folder to search (the working folder if not given)."},
                    "glob": {"type": "string", "description": "Only search files matching this glob, such as *.ts."},
                    "ignore_case": {"type": "boolean"},
                    "context": {"type": "integer", "description": "Lines to show before and after each match."},
                    "output": {"type": "string", "enum": ["lines", "files", "count"]},
                    "limit": {"type": "integer", "description": "The most results to show (200 if not given)."}
                },
                "required": ["pattern"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let (args, cwd) = (args.clone(), ctx.cwd.clone());
        Box::pin(blocking(move || grep(&args, &cwd)))
    }
}

#[derive(PartialEq)]
enum Mode {
    Lines,
    Files,
    Count,
}

fn grep(args: &Value, cwd: &Path) -> Result<ToolOutput, ToolOutput> {
    let pattern = args::text(args, "pattern")?;
    let re: Regex = RegexBuilder::new(pattern)
        .case_insensitive(args::opt_bool(args, "ignore_case").unwrap_or(false))
        .size_limit(50 * 1024 * 1024)
        .build()
        .map_err(|e| ToolOutput::err(format!("The pattern isn't a valid regular expression: {e}")))?;
    let shown_root = args::opt_text(args, "path").unwrap_or(".");
    let root = paths::resolve(cwd, shown_root);
    if !root.exists() {
        return Err(ToolOutput::err(format!("{shown_root} doesn't exist.")));
    }
    let filter = args::opt_text(args, "glob").map(glob_matcher).transpose()?;
    let mode = match args::opt_text(args, "output") {
        Some("files") => Mode::Files,
        Some("count") => Mode::Count,
        _ => Mode::Lines,
    };
    let context = args::opt_u64(args, "context").unwrap_or(0).min(20) as usize;
    let limit = args::opt_u64(args, "limit").map_or(MAX_RESULTS, |l| (l as usize).clamp(1, 2_000));

    let files: Vec<PathBuf> = if root.is_file() {
        vec![root.clone()]
    } else {
        walker(&root)
            .flatten()
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .filter(|e| {
                filter
                    .as_ref()
                    .is_none_or(|m| e.path().strip_prefix(&root).is_ok_and(|rel| m.is_match(rel)))
            })
            .filter(|e| e.metadata().is_ok_and(|m| m.len() <= MAX_GREP_FILE))
            .map(|e| e.path().to_path_buf())
            .collect()
    };

    let mut out: Vec<String> = Vec::new();
    let mut results = 0usize;
    let mut matched_files = 0usize;
    let mut truncated = false;
    'files: for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if is_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let hits: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| re.is_match(l))
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() || crate::mcp_servers::is_keys_file(&path) {
            continue;
        }
        matched_files += 1;
        let name = shown_path(cwd, &path);
        match mode {
            Mode::Files | Mode::Count => {
                if results >= limit {
                    truncated = true;
                    break;
                }
                results += 1;
                out.push(if mode == Mode::Count {
                    format!("{name}: {}", hits.len())
                } else {
                    name
                });
            }
            Mode::Lines => {
                let mut last_shown: Option<usize> = None;
                for &hit in &hits {
                    if results >= limit {
                        truncated = true;
                        break 'files;
                    }
                    results += 1;
                    let from = hit.saturating_sub(context);
                    let to = (hit + context).min(lines.len() - 1);
                    if context > 0 && last_shown.is_some_and(|l| from > l + 1) {
                        out.push("--".into());
                    }
                    for (i, line) in lines.iter().enumerate().take(to + 1).skip(from) {
                        if last_shown.is_some_and(|l| i <= l) {
                            continue;
                        }
                        let sep = if i == hit { ':' } else { '-' };
                        let line: String = line.chars().take(500).collect();
                        out.push(format!("{name}{sep}{}{sep}{line}", i + 1));
                        last_shown = Some(i);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        return Ok(ToolOutput::ok(format!("No matches for {pattern:?} in {shown_root}.")));
    }
    let mut text = out.join("\n");
    if truncated {
        text.push_str(&format!(
            "\n[stopped at {limit} results; narrow the search (path, glob) or raise limit to see more]"
        ));
    } else if mode == Mode::Lines {
        text.push_str(&format!("\n[{results} matching lines in {matched_files} files]"));
    }
    Ok(ToolOutput::ok(text))
}
