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
        // The order folders come off the disk differs from one machine to the next, and a search that stops at its
        // limit would find different things.
        .sort_by_file_name(|a, b| a.cmp(b))
        .build()
}

/// A glob pattern, matched against a path relative to the folder searched. `*` and `?` stay within one folder and
/// `**` crosses folders, so `src/*.rs` finds `src/main.rs` but not `src/a/b.rs`. A pattern with no folder part
/// (`*.rs`) matches at any depth, as people expect.
fn glob_matcher(pattern: &str) -> Result<GlobMatcher, ToolOutput> {
    let pattern = pattern.trim_start_matches("./");
    if pattern.contains('/') {
        compile(pattern)
    } else {
        compile(&format!("**/{pattern}"))
    }
}

fn compile(pattern: &str) -> Result<GlobMatcher, ToolOutput> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| ToolOutput::err(format!("{pattern:?} isn't a valid glob pattern: {e}")))
}

/// A pattern that says where it starts (`/work/src/**/*.rs`, `~/notes/*.md`, `../other/*`), as that folder and the
/// rest of the pattern. None for one that starts from the folder searched.
fn rooted(root: &Path, pattern: &str) -> Option<(PathBuf, String)> {
    if !["/", "~/", "../"].iter().any(|start| pattern.starts_with(start)) {
        return None;
    }
    let parts: Vec<&str> = pattern.split('/').collect();
    let plain = parts
        .iter()
        .take(parts.len() - 1)
        .take_while(|p| !p.contains(['*', '?', '[', '{']))
        .count();
    let folder = format!("{}/", parts[..plain].join("/"));
    Some((paths::resolve(root, &folder), parts[plain..].join("/")))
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
    let pattern = args::text(args, "pattern")?.trim();
    let shown_root = args::only_text(args, "path")?.unwrap_or(".");
    let root = paths::resolve(cwd, shown_root);
    if !root.is_dir() {
        return Err(ToolOutput::err(format!("{shown_root} isn't a folder.")));
    }
    let (root, matcher) = match rooted(&root, pattern) {
        Some((folder, rest)) => (folder, compile(&rest)?),
        None => (root, glob_matcher(pattern)?),
    };
    // For saying why nothing was found.
    let folders = glob_matcher(pattern.trim_end_matches('/')).ok();
    let mut folder = None;
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in walker(&root).flatten() {
        let Ok(rel) = entry.path().strip_prefix(&root) else {
            continue;
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            if folder.is_none()
                && !rel.as_os_str().is_empty()
                && entry.file_type().is_some_and(|t| t.is_dir())
                && (matcher.is_match(rel) || folders.as_ref().is_some_and(|m| m.is_match(rel)))
            {
                folder = Some(shown_path(cwd, entry.path()));
            }
            continue;
        }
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
        let hint = match folder {
            Some(f) => format!("{f} is a folder, and only files are listed: {f}/** finds what is in it."),
            None => {
                "The pattern starts from the folder searched, and files .gitignore leaves out aren't listed.".into()
            }
        };
        return Ok(ToolOutput::ok(format!(
            "No files match {pattern} in {shown_root}. {hint}"
        )));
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
    fn other_names(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("output_mode", "output"),
            ("include", "glob"),
            ("case_insensitive", "ignore_case"),
        ]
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
    let shown_root = args::only_text(args, "path")?.unwrap_or(".");
    let root = paths::resolve(cwd, shown_root);
    if !root.exists() {
        return Err(ToolOutput::err(format!("{shown_root} doesn't exist.")));
    }
    // The glob, and the folder its paths are taken from.
    let filter = match args::only_text(args, "glob")?.map(str::trim) {
        None => None,
        Some(glob) => Some(match rooted(&root, glob) {
            Some((folder, rest)) => (folder, compile(&rest)?),
            None => (root.clone(), glob_matcher(glob)?),
        }),
    };
    let mode = match args::only_text(args, "output")? {
        None | Some("lines" | "content") => Mode::Lines,
        Some("files" | "files_with_matches") => Mode::Files,
        Some("count") => Mode::Count,
        Some(other) => {
            return Err(ToolOutput::err(format!(
                "output is {other:?}, but it must be lines, files or count."
            )));
        }
    };
    let context = args::opt_u64(args, "context").unwrap_or(0).min(20) as usize;
    let limit = args::opt_u64(args, "limit").map_or(MAX_RESULTS, |l| (l as usize).clamp(1, 2_000));

    let mut too_big: Vec<String> = Vec::new();
    let files: Vec<PathBuf> = if root.is_file() {
        vec![root.clone()]
    } else {
        walker(&root)
            .flatten()
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .filter(|e| {
                filter
                    .as_ref()
                    .is_none_or(|(from, m)| e.path().strip_prefix(from).is_ok_and(|rel| m.is_match(rel)))
            })
            .filter(|e| {
                let small = e.metadata().is_ok_and(|m| m.len() <= MAX_GREP_FILE);
                if !small {
                    too_big.push(shown_path(cwd, e.path()));
                }
                small
            })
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
                if context > 0 && !out.is_empty() {
                    out.push("--".into());
                }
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
                        // A match close after another is shown with it, and counted when its turn comes.
                        let sep = if hits.binary_search(&i).is_ok() { ':' } else { '-' };
                        out.push(format!("{name}{sep}{}{sep}{}", i + 1, around(line, &re)));
                        last_shown = Some(i);
                    }
                }
            }
        }
    }
    let skipped = match too_big.len() {
        0 => String::new(),
        n => {
            let some = too_big.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            let more = if n > 5 {
                format!(" and {} more", n - 5)
            } else {
                String::new()
            };
            format!(
                "\n[not searched, being over {} MB: {some}{more}. Give one as path to search it]",
                MAX_GREP_FILE / (1024 * 1024)
            )
        }
    };
    if out.is_empty() {
        let hint = if pattern.contains("\\n") {
            " Lines are searched one at a time, so a pattern can't reach across a line break."
        } else if root.is_dir() {
            " Files .gitignore leaves out aren't searched; give one as path to search it."
        } else {
            ""
        };
        return Ok(ToolOutput::ok(format!(
            "No matches for {pattern:?} in {shown_root}.{hint}{skipped}"
        )));
    }
    let mut text = out.join("\n");
    if truncated {
        text.push_str(&format!(
            "\n[stopped at {limit} results; narrow the search (path, glob) or raise limit to see more]"
        ));
    } else if mode == Mode::Lines {
        text.push_str(&format!("\n[{results} matching lines in {matched_files} files]"));
    }
    text.push_str(&skipped);
    Ok(ToolOutput::ok(text))
}

/// The most of one line `grep` shows, in characters.
const MAX_SHOWN: usize = 500;

/// A line as `grep` shows it: whole when it is short, and otherwise the part around the first match in it, with what
/// was left out marked.
fn around(line: &str, re: &Regex) -> String {
    let total = line.chars().count();
    if total <= MAX_SHOWN {
        return line.to_string();
    }
    let at = re.find(line).map_or(0, |m| line[..m.start()].chars().count());
    // A little of what comes before the match, and no less than a full measure at the end of the line.
    let from = at.saturating_sub(MAX_SHOWN / 5).min(total - MAX_SHOWN);
    let part: String = line.chars().skip(from).take(MAX_SHOWN).collect();
    let before = if from > 0 { "[...]" } else { "" };
    let after = if from + MAX_SHOWN < total { "[...]" } else { "" };
    format!("{before}{part}{after}")
}
