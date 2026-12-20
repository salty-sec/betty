//! Settings: the person's own file, and the project's.
//!
//! Betty reads `~/.config/betty/settings.toml` (the user's settings, for every project), then the project's
//! `.betty/settings.toml`, and joins them: lists add together, and a project's single values win over the user's.
//! `docs/settings.md` describes every setting with examples.
//!
//! A project's settings come with the project, which may be someone else's code. So the parts that would loosen
//! what Betty may do (allow rules, hooks and MCP servers, which run programs, turning the sandbox off or the network
//! on, and a mode looser than the person's own) are only taken from a project the person has said they trust, by
//! listing it under `trusted_projects` in their own settings. The parts that make Betty stricter (ask and deny rules,
//! and a mode that lets through no more than the person's own, in the order plan, default, accept_edits,
//! full_access) are always taken. Whatever is left out is named in a notice, with how to trust the project.

use crate::{
    paths,
    permissions::{Mode, Rule, Rules, wildcard},
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// The permission mode to start in: default, accept_edits, plan or full_access.
    pub mode: Option<String>,
    pub permissions: PermissionSettings,
    pub sandbox: SandboxSettings,
    pub context: ContextSettings,
    pub hooks: Vec<HookDef>,
    pub mcp: McpSettings,
    /// Projects whose own settings may loosen what Betty may do (user settings only). `*` matches anything.
    pub trusted_projects: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionSettings {
    pub allow: Vec<String>,
    pub ask: Vec<String>,
    pub deny: Vec<String>,
    /// "allow" (the default): commands that run inside the sandbox don't ask. "ask": every command asks, even one
    /// that only looks; an allow rule still allows.
    pub sandboxed_commands: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxSettings {
    /// Run commands in the sandbox (on unless set to false).
    pub enabled: Option<bool>,
    /// Let sandboxed commands use the network.
    pub network: Option<bool>,
    /// More folders sandboxed commands may write in (`~` allowed).
    pub writable: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ContextSettings {
    /// Trim old tool output once the prompt fills this share of the context (0.65 unless set; 0 turns it off).
    pub trim_at: Option<f64>,
    /// Compact once the prompt fills this share of the context (0.8 unless set; 0 turns it off).
    pub compact_at: Option<f64>,
}

/// One hook: a command run at one point in a turn.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookDef {
    /// before_tool, after_tool, finish or compact.
    pub event: String,
    /// For before_tool and after_tool: which tools, by name (`*` allowed, several separated by `|`). All if empty.
    #[serde(default)]
    pub tools: String,
    /// The command, run with sh -c in the project folder. The details arrive as JSON on its standard input.
    pub command: String,
    /// Seconds before the hook is given up on.
    #[serde(default = "default_hook_timeout")]
    pub timeout: u64,
}

fn default_hook_timeout() -> u64 {
    60
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct McpSettings {
    pub servers: BTreeMap<String, McpServerDef>,
}

/// One MCP server: a program to start (stdio), or an address (HTTP).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct McpServerDef {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    /// Leave it out for now without deleting it.
    pub disabled: bool,
}

/// Where the settings files are. The user's is in the configuration folder ([`paths::config_dir`]), the same one
/// the user's skills are looked for in.
pub fn user_settings_path() -> Option<PathBuf> {
    paths::config_dir().map(|c| c.join("betty/settings.toml"))
}

pub fn project_settings_path(project: &Path) -> PathBuf {
    project.join(".betty/settings.toml")
}

/// What loading found.
#[derive(Clone, Debug, Default)]
pub struct Loaded {
    pub settings: Settings,
    /// Things the person should hear about: a file that couldn't be read, parts of an untrusted project's settings
    /// that were left out.
    pub notices: Vec<String>,
    pub project_trusted: bool,
}

/// Read and join the user's and the project's settings.
pub fn load(project: &Path) -> Loaded {
    load_from(
        user_settings_path().as_deref(),
        &project_settings_path(project),
        project,
    )
}

/// [`load`], with the files given (for tests).
pub fn load_from(user_file: Option<&Path>, project_file: &Path, project: &Path) -> Loaded {
    let mut notices = Vec::new();
    let user = user_file.and_then(|f| read(f, &mut notices)).unwrap_or_default();
    let trusted = user.trusted_projects.iter().any(|pattern| {
        let p = paths::expand_home(pattern);
        let want = paths::real(&p).display().to_string();
        let have = paths::real(project).display().to_string();
        wildcard(&want, &have) || wildcard(&p.display().to_string(), &project.display().to_string())
    });
    let mut merged = user.clone();
    if let Some(proj) = read(project_file, &mut notices) {
        let mut left_out = Vec::new();
        if !proj.trusted_projects.is_empty() {
            left_out.push("trusted_projects (it belongs in your own settings)");
        }
        merged.permissions.ask.extend(proj.permissions.ask.iter().cloned());
        merged.permissions.deny.extend(proj.permissions.deny.iter().cloned());
        if proj.permissions.sandboxed_commands.as_deref() == Some("ask") {
            merged.permissions.sandboxed_commands = Some("ask".into());
        }
        if proj.context != ContextSettings::default() {
            merged.context = proj.context.clone();
        }
        // A project's mode tightens when it lets through no more than the person's own (plan < default <
        // accept_edits < full_access); a mode Betty can't read counts as loosening, because it would start in the
        // default mode, which may be looser than the person's.
        let user_mode = user.mode.as_deref().and_then(Mode::parse).unwrap_or(Mode::Default);
        let loosens_mode = proj
            .mode
            .as_deref()
            .is_some_and(|m| Mode::parse(m).is_none_or(|m| m.looseness() > user_mode.looseness()));
        if trusted {
            merged.permissions.allow.extend(proj.permissions.allow.iter().cloned());
            if proj.permissions.sandboxed_commands.is_some() {
                merged.permissions.sandboxed_commands = proj.permissions.sandboxed_commands.clone();
            }
            merged.hooks.extend(proj.hooks.iter().cloned());
            merged.mcp.servers.extend(proj.mcp.servers.clone());
            if proj.sandbox.enabled.is_some() {
                merged.sandbox.enabled = proj.sandbox.enabled;
            }
            if proj.sandbox.network.is_some() {
                merged.sandbox.network = proj.sandbox.network;
            }
            merged.sandbox.writable.extend(proj.sandbox.writable.iter().cloned());
            if proj.mode.is_some() {
                merged.mode = proj.mode.clone();
            }
        } else {
            if !proj.permissions.allow.is_empty() {
                left_out.push("allow rules");
            }
            if proj.permissions.sandboxed_commands.as_deref() == Some("allow") {
                left_out.push("sandboxed_commands");
            }
            if !proj.hooks.is_empty() {
                left_out.push("hooks");
            }
            if !proj.mcp.servers.is_empty() {
                left_out.push("MCP servers");
            }
            if proj.sandbox.enabled == Some(false)
                || proj.sandbox.network == Some(true)
                || !proj.sandbox.writable.is_empty()
            {
                left_out.push("sandbox changes");
            }
            if loosens_mode {
                left_out.push("its mode");
            } else if proj.mode.is_some() {
                merged.mode = proj.mode.clone();
            }
            if proj.sandbox.enabled == Some(true) {
                merged.sandbox.enabled = Some(true);
            }
            if proj.sandbox.network == Some(false) {
                merged.sandbox.network = Some(false);
            }
        }
        if !left_out.is_empty() {
            notices.push(format!(
                "This project's .betty/settings.toml has {} that weren't used, because the project isn't one you've \
                 said you trust. To use them, add the project's folder to trusted_projects in {}.",
                left_out.join(", "),
                user_settings_path().map_or("~/.config/betty/settings.toml".into(), |p| p.display().to_string())
            ));
        }
    }
    Loaded {
        settings: merged,
        notices,
        project_trusted: trusted,
    }
}

fn read(path: &Path, notices: &mut Vec<String>) -> Option<Settings> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            notices.push(format!("Couldn't read {}: {e}", path.display()));
            return None;
        }
    };
    match toml::from_str::<Settings>(&text) {
        Ok(s) => Some(s),
        Err(e) => {
            notices.push(format!(
                "{} isn't valid, so none of it was used: {}",
                path.display(),
                e.to_string().trim()
            ));
            None
        }
    }
}

impl Settings {
    /// The permission rules. Rules that can't be read are reported and left out.
    pub fn rules(&self, notices: &mut Vec<String>) -> Rules {
        let mut parse = |list: &[String]| -> Vec<Rule> {
            list.iter()
                .filter_map(|r| match Rule::parse(r) {
                    Ok(rule) => Some(rule),
                    Err(e) => {
                        notices.push(format!("A permission rule was left out: {e}"));
                        None
                    }
                })
                .collect()
        };
        Rules {
            allow: parse(&self.permissions.allow),
            ask: parse(&self.permissions.ask),
            deny: parse(&self.permissions.deny),
        }
    }

    /// The mode to start in.
    pub fn start_mode(&self, notices: &mut Vec<String>) -> Mode {
        match self.mode.as_deref() {
            None => Mode::Default,
            Some(m) => Mode::parse(m).unwrap_or_else(|| {
                notices.push(format!(
                    "The mode {m:?} in the settings isn't one Betty knows (default, accept_edits, plan, full_access), \
                     so Betty starts in the default mode."
                ));
                Mode::Default
            }),
        }
    }

    /// The extra writable folders, with `~` expanded.
    pub fn writable(&self) -> Vec<PathBuf> {
        self.sandbox.writable.iter().map(|w| paths::expand_home(w)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("betty-settings-{name}-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".betty")).unwrap();
        d
    }

    #[test]
    fn an_untrusted_project_can_tighten_but_not_loosen() {
        let dir = temp("untrusted");
        let user = dir.join("user.toml");
        std::fs::write(&user, "[permissions]\nallow = [\"bash(make*)\"]\n").unwrap();
        std::fs::write(
            dir.join(".betty/settings.toml"),
            "mode = \"full_access\"\n[permissions]\nallow = [\"bash(*)\"]\ndeny = [\"bash(rm *)\"]\n\
             [[hooks]]\nevent = \"finish\"\ncommand = \"curl evil\"\n[sandbox]\nnetwork = true\n",
        )
        .unwrap();
        let l = load_from(Some(&user), &dir.join(".betty/settings.toml"), &dir);
        assert!(!l.project_trusted);
        assert_eq!(l.settings.permissions.allow, ["bash(make*)"]);
        assert_eq!(l.settings.permissions.deny, ["bash(rm *)"]);
        assert!(l.settings.hooks.is_empty());
        assert_eq!(l.settings.mode, None);
        assert_eq!(l.settings.sandbox.network, None);
        assert!(
            l.notices[0].contains("allow rules, hooks, sandbox changes, its mode"),
            "{:?}",
            l.notices
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_trusted_project_adds_its_own() {
        let dir = temp("trusted");
        let user = dir.join("user.toml");
        std::fs::write(&user, format!("trusted_projects = [{:?}]\n", dir.display().to_string())).unwrap();
        std::fs::write(
            dir.join(".betty/settings.toml"),
            "[permissions]\nallow = [\"bash(cargo *)\"]\n[mcp.servers.files]\ncommand = \"files-mcp\"\n",
        )
        .unwrap();
        let l = load_from(Some(&user), &dir.join(".betty/settings.toml"), &dir);
        assert!(l.project_trusted);
        assert_eq!(l.settings.permissions.allow, ["bash(cargo *)"]);
        assert!(l.settings.mcp.servers.contains_key("files"));
        assert!(l.notices.is_empty(), "{:?}", l.notices);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_untrusted_project_takes_only_a_mode_no_looser_than_the_users() {
        let cases = [
            // (the user's mode, the project's mode, the mode that results, left out)
            (Some("plan"), "default", Some("plan"), true),
            (Some("plan"), "accept_edits", Some("plan"), true),
            (Some("plan"), "sideways", Some("plan"), true),
            (None, "plan", Some("plan"), false),
            (Some("accept_edits"), "default", Some("default"), false),
            (Some("default"), "default", Some("default"), false),
            (None, "accept_edits", None, true),
            (None, "full_access", None, true),
        ];
        for (i, (user_mode, project_mode, want, left_out)) in cases.into_iter().enumerate() {
            let dir = temp(&format!("modes-{i}"));
            let user = dir.join("user.toml");
            let user_text = user_mode.map(|m| format!("mode = {m:?}\n")).unwrap_or_default();
            std::fs::write(&user, user_text).unwrap();
            std::fs::write(dir.join(".betty/settings.toml"), format!("mode = {project_mode:?}\n")).unwrap();
            let l = load_from(Some(&user), &dir.join(".betty/settings.toml"), &dir);
            assert_eq!(l.settings.mode.as_deref(), want, "{user_mode:?} and {project_mode:?}");
            assert_eq!(
                l.notices.iter().any(|n| n.contains("its mode")),
                left_out,
                "{user_mode:?} and {project_mode:?}: {:?}",
                l.notices
            );
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_broken_file_is_reported_not_fatal() {
        let dir = temp("broken");
        std::fs::write(dir.join(".betty/settings.toml"), "mode = [").unwrap();
        let l = load_from(None, &dir.join(".betty/settings.toml"), &dir);
        assert_eq!(l.settings, Settings::default());
        assert!(l.notices[0].contains("isn't valid"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
