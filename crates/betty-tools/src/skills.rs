//! Skills: folders of instructions the model loads when it needs them, in the open Agent Skills format.
//!
//! A skill is a folder holding a `SKILL.md`, which starts with a short header naming the skill and saying when to
//! use it:
//!
//! ```text
//! ---
//! name: release-notes
//! description: Write release notes from the git log, in the project's own style.
//! ---
//! (the instructions, in Markdown; other files in the folder can be referred to by name)
//! ```
//!
//! Only the names and descriptions go into the opening prompt, inside the `skill` tool's description. The model
//! loads a skill's instructions by calling the tool. The lab found that skills only work this way: instructions that
//! sit in the prompt waiting to be remembered are forgotten, while a tool in the list gets used (2026-11-06). It also
//! keeps the opening short, which is speed on local hardware.
//!
//! Skills are looked for in the user's `~/.config/betty/skills/` and the project's `.betty/skills/`, and also in
//! `~/.claude/skills/` and `.claude/skills/`, which hold skills in the same open format. The user's own skill wins
//! over a project's skill of the same name, and the person is told about the project's skill that was left out: a
//! skill is instructions the model follows, and a cloned repository mustn't be able to swap its own in for the
//! person's under a name they rely on.

use crate::{args, paths};
use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// One skill found on disk.
#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The skill's folder.
    pub dir: PathBuf,
}

/// The folders skills are looked for in, most important first: the user's own before the project's, so a project
/// can't replace a skill of the user's.
pub fn skill_folders(project: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(c) = paths::config_dir() {
        out.push(c.join("betty/skills"));
    }
    if let Some(h) = paths::home() {
        out.push(h.join(".claude/skills"));
    }
    out.push(project.join(".betty/skills"));
    out.push(project.join(".claude/skills"));
    out
}

/// Every skill in the folders, by name; the first folder to have a name wins, and a skill left out because an
/// earlier folder has one of the same name is reported. Problems (a SKILL.md with no name or description, a name
/// already taken) are returned for the person to hear about.
pub fn discover(folders: &[PathBuf]) -> (Vec<Skill>, Vec<String>) {
    let mut skills: Vec<Skill> = Vec::new();
    let mut problems = Vec::new();
    for folder in folders {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        dirs.sort();
        for dir in dirs {
            let file = dir.join("SKILL.md");
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            match header(&text) {
                Some((name, description)) if !description.is_empty() => {
                    let name = if name.is_empty() {
                        dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string()
                    } else {
                        name
                    };
                    match skills.iter().find(|s| s.name.eq_ignore_ascii_case(&name)) {
                        Some(first) => problems.push(format!(
                            "The skill {name:?} in {} was left out: {} has a skill of the same name, which comes \
                             first (your own skills come before a project's)",
                            dir.display(),
                            first.dir.display()
                        )),
                        None => skills.push(Skill { name, description, dir }),
                    }
                }
                _ => problems.push(format!(
                    "{} has no description in its header, so it was left out (see docs/skills-and-hooks.md)",
                    file.display()
                )),
            }
        }
    }
    (skills, problems)
}

/// The name and description from a SKILL.md header.
pub fn header(text: &str) -> Option<(String, String)> {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut name = String::new();
    let mut description = String::new();
    let mut current: Option<&str> = None;
    for line in lines {
        if line.trim() == "---" {
            return Some((name, description));
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented {
            // The continuation of a folded value (`description: >`, or a long description over several lines).
            let target = match current {
                Some("name") => &mut name,
                Some("description") => &mut description,
                _ => continue,
            };
            if !target.is_empty() {
                target.push(' ');
            }
            target.push_str(line.trim());
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            current = None;
            continue;
        };
        let key = key.trim();
        let mut value = value.trim();
        if matches!(value, ">" | "|" | ">-" | "|-") {
            value = "";
        }
        let value = value.trim_matches('"').trim_matches('\'').to_string();
        match key {
            "name" => {
                name = value;
                current = Some("name");
            }
            "description" => {
                description = value;
                current = Some("description");
            }
            _ => current = None,
        }
    }
    None
}

/// The instructions of a SKILL.md, without its header.
fn body(text: &str) -> &str {
    let t = text.trim_start_matches('\u{feff}');
    if let Some(rest) = t.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        let after = &rest[end + 4..];
        return after.trim_start_matches(['\r', '\n']);
    }
    t
}

/// `skill`: load a skill's instructions.
pub struct SkillTool {
    pub skills: Vec<Skill>,
}

impl Tool for SkillTool {
    fn spec(&self) -> ToolSpec {
        let list: Vec<String> = self
            .skills
            .iter()
            .map(|s| format!("- {}: {}", s.name, s.description))
            .collect();
        ToolSpec {
            name: "skill".into(),
            description: format!(
                "Load a skill: instructions for a particular kind of task. When the task matches one of these, \
                 load it first and follow it.\n{}",
                list.join("\n")
            ),
            parameters: json!({
                "type": "object",
                "properties": {"name": {"type": "string", "description": "The skill's name."}},
                "required": ["name"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        false
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        let out = match args::text(args, "name") {
            Err(e) => e,
            Ok(name) => self.load(name.trim()),
        };
        Box::pin(async move { out })
    }
}

impl SkillTool {
    fn load(&self, name: &str) -> ToolOutput {
        let Some(skill) = self.skills.iter().find(|s| s.name.eq_ignore_ascii_case(name)) else {
            let names: Vec<&str> = self.skills.iter().map(|s| s.name.as_str()).collect();
            return ToolOutput::err(format!(
                "There is no skill named {name:?}. The skills are: {}.",
                names.join(", ")
            ));
        };
        let text = match std::fs::read_to_string(skill.dir.join("SKILL.md")) {
            Ok(t) => t,
            Err(e) => return ToolOutput::err(format!("Couldn't read the {name} skill: {e}")),
        };
        let mut files: Vec<String> = ignore::WalkBuilder::new(&skill.dir)
            .max_depth(Some(3))
            .build()
            .flatten()
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .filter_map(|e| e.path().strip_prefix(&skill.dir).ok().map(|p| p.display().to_string()))
            .filter(|p| p != "SKILL.md")
            .collect();
        files.sort();
        let mut out = format!(
            "The {} skill (its folder is {}):\n\n{}",
            skill.name,
            skill.dir.display(),
            body(&text).trim()
        );
        if !files.is_empty() {
            files.truncate(50);
            out.push_str(&format!(
                "\n\nOther files in the skill's folder (read them when the instructions call for them):\n{}",
                files.join("\n")
            ));
        }
        ToolOutput::ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_are_read_with_folded_descriptions() {
        let (n, d) =
            header("---\nname: notes\ndescription: >\n  Write release\n  notes.\nlicense: MIT\n---\nbody").unwrap();
        assert_eq!(n, "notes");
        assert_eq!(d, "Write release notes.");
        let (n, d) = header("---\nname: \"pdf\"\ndescription: 'Read PDFs'\n---\n").unwrap();
        assert_eq!((n.as_str(), d.as_str()), ("pdf", "Read PDFs"));
        assert!(header("no header").is_none());
        assert_eq!(
            body("---\nname: x\ndescription: y\n---\n\n# Steps\n1. go"),
            "# Steps\n1. go"
        );
    }
}
