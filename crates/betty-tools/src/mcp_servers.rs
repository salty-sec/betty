//! Adding, removing and switching off MCP servers in the person's own settings, without editing the file by hand:
//! `betty mcp add` and its siblings, and the apps that offer them as a screen.
//!
//! The rest of the file stays as it was, comments included, which is why this works on the text line by line. The
//! result is read back and compared before it is saved, so a file laid out in a way this doesn't expect is left alone
//! rather than damaged.
//!
//! Keys don't go into the settings, which people show each other and keep in their dotfiles. They are in a file of
//! their own beside them, `keys.toml`, that only the person can read, and the settings say `${key:NAME}` where one
//! goes. Each server has its own table there and can be given only what is in it. The model can't read that file:
//! the file tools refuse it, and sandboxed commands find it empty.

use crate::{
    paths,
    settings::{McpServerDef, Settings, user_settings_path},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Where keys are kept.
pub fn keys_path() -> Option<PathBuf> {
    user_settings_path().map(|p| p.with_file_name("keys.toml"))
}

/// Whether this is the file of keys, however its path is written.
pub fn is_keys_file(path: &Path) -> bool {
    keys_path().is_some_and(|k| path == k || paths::real(path) == paths::real(&k))
}

type Keys = BTreeMap<String, BTreeMap<String, String>>;

/// The person's settings and keys files, for changing the MCP servers in them.
pub struct Servers {
    settings: PathBuf,
    keys: PathBuf,
}

impl Servers {
    pub fn of_the_person() -> Result<Servers, String> {
        let settings = user_settings_path().ok_or("There is no home folder to keep settings in.")?;
        Ok(Servers {
            keys: settings.with_file_name("keys.toml"),
            settings,
        })
    }

    pub fn settings_file(&self) -> &Path {
        &self.settings
    }

    /// The settings as they are now. A file that can't be read is an error here, since it can't be changed safely.
    pub fn read(&self) -> Result<Settings, String> {
        self.text().and_then(|t| self.parse(&t))
    }

    fn text(&self) -> Result<String, String> {
        match std::fs::read_to_string(&self.settings) {
            Ok(t) => Ok(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(format!("Couldn't read {}: {e}.", self.settings.display())),
        }
    }

    fn parse(&self, text: &str) -> Result<Settings, String> {
        toml::from_str(text).map_err(|e| {
            format!(
                "Your settings have a mistake in them, so nothing was changed. Put it right first, in {}:\n{}",
                self.settings.display(),
                e.to_string().trim()
            )
        })
    }

    /// Add a server, with the keys its `${key:NAME}`s stand for.
    pub fn add(&self, name: &str, def: &McpServerDef, keys: &BTreeMap<String, String>) -> Result<(), String> {
        let text = self.text()?;
        let mut want = self.parse(&text)?;
        if want.mcp.servers.contains_key(name) {
            return Err(format!("There is a server called {name} already."));
        }
        want.mcp.servers.insert(name.into(), def.clone());
        let mut new = text.trim_end().to_string();
        if !new.is_empty() {
            new.push_str("\n\n");
        }
        new.push_str(&table(name, def));
        // The keys go first: a server without its key would be worse than a key without its server.
        let mut all = self.keys()?;
        if keys.is_empty() {
            all.remove(name);
        } else {
            all.insert(name.into(), keys.clone());
        }
        let checked = self.checked(new, &want)?;
        self.write_keys(&all)?;
        self.write_settings(&checked)
    }

    /// Take a server out, and its keys.
    pub fn remove(&self, name: &str) -> Result<(), String> {
        let text = self.text()?;
        let mut want = self.parse(&text)?;
        if want.mcp.servers.remove(name).is_none() {
            return Err(self.unknown(name));
        }
        let mut lines: Vec<&str> = Vec::new();
        let mut inside = false;
        for (at, line) in text.lines().enumerate() {
            if let Some(path) = header(line) {
                let was = inside;
                inside = path.len() >= 3 && path[..2] == ["mcp", "servers"] && path[2] == name;
                if was && !inside {
                    // What stands right above the next table belongs to that one.
                    let above = text.lines().take(at).collect::<Vec<_>>();
                    let from = above
                        .iter()
                        .rposition(|l| !l.trim_start().starts_with('#'))
                        .map_or(0, |n| n + 1);
                    lines.extend(&above[from..]);
                }
            }
            if !inside {
                lines.push(line);
            }
        }
        let mut new = lines.join("\n").trim_end().to_string();
        if !new.is_empty() {
            new.push('\n');
        }
        let checked = self.checked(new, &want)?;
        self.write_settings(&checked)?;
        let mut all = self.keys()?;
        if all.remove(name).is_some() {
            self.write_keys(&all)?;
        }
        Ok(())
    }

    /// Switch a server off without forgetting it, or on again.
    pub fn switch(&self, name: &str, on: bool) -> Result<(), String> {
        let text = self.text()?;
        let mut want = self.parse(&text)?;
        let Some(def) = want.mcp.servers.get_mut(name) else {
            return Err(self.unknown(name));
        };
        if def.disabled != on {
            return Ok(());
        }
        def.disabled = !on;
        let mut lines: Vec<String> = Vec::new();
        let mut inside = false;
        for line in text.lines() {
            if let Some(path) = header(line) {
                inside = path == ["mcp", "servers", name];
                lines.push(line.into());
                if inside && !on {
                    lines.push("disabled = true".into());
                }
                continue;
            }
            let sets = line
                .trim_start()
                .strip_prefix("disabled")
                .is_some_and(|rest| rest.trim_start().starts_with('='));
            if !(inside && sets) {
                lines.push(line.into());
            }
        }
        let checked = self.checked(lines.join("\n") + "\n", &want)?;
        self.write_settings(&checked)
    }

    fn unknown(&self, name: &str) -> String {
        format!(
            "There is no MCP server called {name} in {}. `betty mcp list` shows them.",
            self.settings.display()
        )
    }

    /// `new`, if it says exactly what is wanted.
    fn checked(&self, new: String, want: &Settings) -> Result<String, String> {
        if toml::from_str::<Settings>(&new).is_ok_and(|s| s == *want) {
            return Ok(new);
        }
        Err(format!(
            "The settings are laid out in a way that can't be changed safely from here, so nothing was changed. Do it by \
             hand, in {}; docs/mcp.md shows how.",
            self.settings.display()
        ))
    }

    fn write_settings(&self, text: &str) -> Result<(), String> {
        replace(&self.settings, text, false)
    }

    fn keys(&self) -> Result<Keys, String> {
        match std::fs::read_to_string(&self.keys) {
            // The message can quote the line it is about, so only where it is goes on.
            Ok(t) => {
                toml::from_str(&t).map_err(|_| format!("The file of keys, {}, can't be read.", self.keys.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Keys::new()),
            Err(e) => Err(format!("Couldn't read {}: {e}.", self.keys.display())),
        }
    }

    fn write_keys(&self, all: &Keys) -> Result<(), String> {
        if all.is_empty() {
            return match std::fs::remove_file(&self.keys) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(format!("Couldn't remove {}: {e}.", self.keys.display()))
                }
                _ => Ok(()),
            };
        }
        let mut text = String::from(
            "# Keys for the MCP servers in settings.toml, which say ${key:NAME} where one of these goes.\n\
             # Betty keeps this file so that only you can read it. Don't share it.\n",
        );
        for (server, keys) in all {
            text.push_str(&format!("\n[{}]\n", key(server)));
            for (name, value) in keys {
                text.push_str(&format!("{} = {}\n", key(name), string(value)));
            }
        }
        if toml::from_str::<Keys>(&text).ok().as_ref() != Some(all) {
            return Err("One of the keys can't be written down.".into());
        }
        replace(&self.keys, &text, true)
    }

    /// The server with its keys in place of each `${key:NAME}`.
    pub fn with_keys(&self, name: &str, def: &McpServerDef) -> Result<McpServerDef, String> {
        if !names_keys(def) {
            return Ok(def.clone());
        }
        let all = self.keys()?;
        let mine = all.get(name);
        let put = |text: &str| -> Result<String, String> {
            let mut out = String::new();
            let mut rest = text;
            while let Some((before, after)) = rest.split_once(KEY) {
                let (wanted, tail) = after
                    .split_once('}')
                    .ok_or("a ${key: in its settings has no } after it")?;
                out.push_str(before);
                out.push_str(mine.and_then(|k| k.get(wanted)).ok_or_else(|| {
                    format!(
                        "its key {wanted} isn't in {} (add the server again)",
                        self.keys.display()
                    )
                })?);
                rest = tail;
            }
            out.push_str(rest);
            Ok(out)
        };
        let puts = |all: &BTreeMap<String, String>| -> Result<BTreeMap<String, String>, String> {
            all.iter().map(|(k, v)| Ok((k.clone(), put(v)?))).collect()
        };
        Ok(McpServerDef {
            args: def.args.iter().map(|a| put(a)).collect::<Result<_, _>>()?,
            env: puts(&def.env)?,
            url: put(&def.url)?,
            headers: puts(&def.headers)?,
            ..def.clone()
        })
    }
}

const KEY: &str = "${key:";

fn names_keys(def: &McpServerDef) -> bool {
    def.url.contains(KEY)
        || def.args.iter().any(|a| a.contains(KEY))
        || def.env.values().chain(def.headers.values()).any(|v| v.contains(KEY))
}

/// The path a table's header names (`[mcp.servers.x]`), or None for any other line.
fn header(line: &str) -> Option<Vec<String>> {
    let line = line.trim_start();
    if !line.starts_with('[') {
        return None;
    }
    let mut table: toml::Table = line.parse().ok()?;
    let mut path = Vec::new();
    while table.len() == 1 {
        let (key, value) = table.into_iter().next()?;
        path.push(key);
        table = match value {
            toml::Value::Table(t) => t,
            toml::Value::Array(_) => break,
            _ => return None,
        };
    }
    (!path.is_empty()).then_some(path)
}

/// A server's table, the way a person would write it.
fn table(name: &str, def: &McpServerDef) -> String {
    let map = |m: &BTreeMap<String, String>| -> String {
        let all: Vec<String> = m.iter().map(|(k, v)| format!("{} = {}", key(k), string(v))).collect();
        format!("{{ {} }}", all.join(", "))
    };
    let mut out = format!("[mcp.servers.{}]\n", key(name));
    if !def.from.is_empty() {
        out.push_str(&format!("from = {}\n", string(&def.from)));
    }
    if !def.command.is_empty() {
        out.push_str(&format!("command = {}\n", string(&def.command)));
    }
    if !def.args.is_empty() {
        let args: Vec<String> = def.args.iter().map(|a| string(a)).collect();
        out.push_str(&format!("args = [{}]\n", args.join(", ")));
    }
    if !def.env.is_empty() {
        out.push_str(&format!("env = {}\n", map(&def.env)));
    }
    if !def.url.is_empty() {
        out.push_str(&format!("url = {}\n", string(&def.url)));
    }
    if !def.headers.is_empty() {
        out.push_str(&format!("headers = {}\n", map(&def.headers)));
    }
    if def.disabled {
        out.push_str("disabled = true\n");
    }
    out
}

/// A TOML key, without quotes when it can be.
fn key(name: &str) -> String {
    let bare = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare { name.into() } else { string(name) }
}

fn string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out + "\""
}

/// Write a file whole or not at all: beside it first, then in its place. A link (as dotfiles often are) stays one, and
/// what it points to is replaced. A `private` file can be read by nobody else from its first moment.
fn replace(path: &Path, text: &str, private: bool) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("Couldn't write {}: {e}.", path.display());
    let path = paths::real(path);
    let folder = path.parent().ok_or("There is no folder to write it in.")?;
    std::fs::create_dir_all(folder).map_err(failed)?;
    let beside = path.with_extension(format!("toml.{}", std::process::id()));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(if private { 0o600 } else { 0o644 });
    }
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut file = open.open(&beside)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        if !private && let Ok(have) = std::fs::metadata(&path) {
            std::fs::set_permissions(&beside, have.permissions())?;
        }
        std::fs::rename(&beside, &path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&beside);
        failed(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(name: &str, text: &str) -> Servers {
        let dir = std::env::temp_dir().join(format!("betty-mcp-servers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.toml");
        if !text.is_empty() {
            std::fs::write(&settings, text).unwrap();
        }
        Servers {
            keys: dir.join("keys.toml"),
            settings,
        }
    }

    fn map(all: &[(&str, &str)]) -> BTreeMap<String, String> {
        all.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn weather() -> McpServerDef {
        McpServerDef {
            from: "io.github.someone/weather".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "weather@1.0.0".into(), r#"a "b" \c"#.into()],
            env: map(&[("KEY", "${key:KEY}"), ("UNITS", "metric")]),
            ..McpServerDef::default()
        }
    }

    const MINE: &str = "# My settings\nmode = \"default\"   # careful\n\n[mcp.servers.files]\ncommand = \"files\"\n\n\
                        # Only in the lab\n[mcp.servers.\"my lab\"]\nurl = \"https://lab.example/mcp\"\n\
                        [mcp.servers.\"my lab\".headers]\nX = \"1\"\n\n# Hooks\n[[hooks]]\nevent = \"finish\"\n\
                        command = \"true\"\n";

    #[test]
    fn a_server_is_added_and_the_rest_stays_as_it_was() {
        let s = place("add", MINE);
        s.add("weather", &weather(), &map(&[("KEY", "s3\"cret")])).unwrap();
        let text = std::fs::read_to_string(&s.settings).unwrap();
        assert!(text.starts_with(MINE), "{text}");
        assert!(!text.contains("cret"), "the key isn't in the settings");
        assert_eq!(s.read().unwrap().mcp.servers["weather"], weather());
        let filled = s.with_keys("weather", &weather()).unwrap();
        assert_eq!(filled.env, map(&[("KEY", "s3\"cret"), ("UNITS", "metric")]));
        // Another server can't have it.
        assert!(s.with_keys("files", &weather()).unwrap_err().contains("KEY"));
        assert!(s.add("weather", &weather(), &map(&[])).unwrap_err().contains("already"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&s.keys).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        s.remove("weather").unwrap();
        assert_eq!(std::fs::read_to_string(&s.settings).unwrap(), MINE);
        assert!(!s.keys.exists(), "its key went with it");
    }

    #[test]
    fn the_first_server_makes_the_file() {
        let s = place("first", "");
        s.add("weather", &weather(), &map(&[("KEY", "k")])).unwrap();
        assert_eq!(s.read().unwrap().mcp.servers.len(), 1);
    }

    #[test]
    fn a_server_goes_with_its_own_tables_and_leaves_the_others() {
        let s = place("remove", MINE);
        s.remove("my lab").unwrap();
        let text = std::fs::read_to_string(&s.settings).unwrap();
        assert!(
            text.contains("# My settings\nmode = \"default\"   # careful\n"),
            "{text}"
        );
        assert!(text.contains("# Hooks\n[[hooks]]"), "{text}");
        assert!(!text.contains("lab.example") && !text.contains("X = "), "{text}");
        s.remove("files").unwrap();
        assert!(s.remove("files").unwrap_err().contains("no MCP server called files"));
        assert_eq!(s.read().unwrap().hooks.len(), 1);
    }

    #[test]
    fn a_server_is_switched_off_and_on() {
        let s = place("switch", MINE);
        s.switch("my lab", false).unwrap();
        assert!(s.read().unwrap().mcp.servers["my lab"].disabled);
        s.switch("my lab", false).unwrap();
        s.switch("my lab", true).unwrap();
        assert_eq!(std::fs::read_to_string(&s.settings).unwrap(), MINE);
        assert!(s.switch("nobody", true).is_err());
    }

    #[test]
    fn a_file_it_does_not_understand_is_left_alone() {
        let inline = "[mcp]\nservers = { files = { command = \"files\" } }\n";
        let s = place("inline", inline);
        for went in [
            s.add("weather", &weather(), &map(&[("KEY", "k")])),
            s.remove("files"),
            s.switch("files", false),
        ] {
            assert!(went.unwrap_err().contains("nothing was changed"));
        }
        assert_eq!(std::fs::read_to_string(&s.settings).unwrap(), inline);
        assert!(!s.keys.exists());
        let s = place("mistake", "mode = \n");
        assert!(
            s.add("weather", &weather(), &map(&[]))
                .unwrap_err()
                .contains("a mistake in them")
        );
    }

    #[cfg(unix)]
    #[test]
    fn settings_that_are_a_link_stay_one() {
        let s = place("link", "");
        let real = s.settings.with_file_name("dotfiles.toml");
        std::fs::write(&real, MINE).unwrap();
        std::os::unix::fs::symlink(&real, &s.settings).unwrap();
        s.add("weather", &weather(), &map(&[])).unwrap();
        assert!(s.settings.symlink_metadata().unwrap().is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("weather@1.0.0"));
    }
}
