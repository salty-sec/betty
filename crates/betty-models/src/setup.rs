//! Telling a profile how its model server is started, without editing the file by hand: `betty server setup`, and the
//! apps that offer it as a form.
//!
//! The commands go in the `[server]` table of the person's own profile. The rest of the file stays as it was, comments
//! included, which is why this works on the text line by line; the result is read back and compared before it is
//! saved, so a file laid out in a way this doesn't expect is left alone rather than damaged.

use crate::profile::{Profile, builtin_text, user_profile_folder};
use std::path::{Path, PathBuf};

/// Set the commands that start and stop the model server of the person's profile `name`. An empty `stop` means that
/// Betty ends what it started. A built-in profile gets a file of its own first. Returns the file that was changed.
pub fn set_server_commands(name: &str, start: &str, stop: &str) -> Result<PathBuf, String> {
    let folder = user_profile_folder().ok_or("There is no home folder to keep profiles in.")?;
    set_in(&folder, name, start, stop)
}

fn set_in(folder: &Path, name: &str, start: &str, stop: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') || name.ends_with(".toml") {
        return Err("Give the profile's name, as `betty profiles` lists it.".into());
    }
    if start.trim().is_empty() {
        return Err("Say which command starts the server.".into());
    }
    let path = folder.join(format!("{name}.toml"));
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => builtin_text(name)
            .ok_or_else(|| format!("There is no profile called {name} in {}.", folder.display()))?
            .to_string(),
        Err(e) => return Err(format!("Couldn't read {}: {e}.", path.display())),
    };
    let new = with_commands(&text, start.trim(), stop.trim()).ok_or_else(|| {
        format!(
            "Couldn't change {} safely. Add this to its [server] table by hand:\nstart = {}",
            path.display(),
            quoted(start.trim())
        )
    })?;
    std::fs::create_dir_all(folder).map_err(|e| format!("Couldn't make {}: {e}.", folder.display()))?;
    std::fs::write(&path, new).map_err(|e| format!("Couldn't write {}: {e}.", path.display()))?;
    Ok(path)
}

/// `text` with the two commands in its `[server]` table, or `None` when that can't be done without a doubt.
fn with_commands(text: &str, start: &str, stop: &str) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    let header = |l: &str| l.split('#').next().unwrap_or("").trim() == "[server]";
    let mut new = vec![format!("start = {}", quoted(start))];
    if !stop.is_empty() {
        new.push(format!("stop = {}", quoted(stop)));
    }
    if let Some(at) = lines.iter().position(|l| header(l)) {
        let end = lines[at + 1..]
            .iter()
            .position(|l| l.trim_start().starts_with('['))
            .map_or(lines.len(), |n| at + 1 + n);
        let sets = |l: &str, key: &str| {
            l.trim_start()
                .strip_prefix(key)
                .is_some_and(|r| r.trim_start().starts_with('='))
        };
        let kept: Vec<String> = lines[at + 1..end]
            .iter()
            .filter(|l| !sets(l, "start") && !sets(l, "stop"))
            .cloned()
            .collect();
        new.extend(kept);
        lines.splice(at + 1..end, new);
    } else {
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        lines.push(String::new());
        lines.push("[server]".into());
        lines.extend(new);
    }
    let new = lines.join("\n") + "\n";
    // Everything else must read as it did, and the commands as they were given.
    let without = |t: &str| -> Option<toml::Table> {
        let mut table: toml::Table = t.parse().ok()?;
        if let Some(s) = table.get_mut("server").and_then(toml::Value::as_table_mut) {
            s.remove("start");
            s.remove("stop");
            if s.is_empty() {
                table.remove("server");
            }
        }
        Some(table)
    };
    let server = Profile::from_toml(&new, "the changed profile").ok()?.server?;
    (without(text)? == without(&new)? && server.start == start && server.stop == stop).then_some(new)
}

/// A TOML string, written the way a person would: without escapes when it can be.
fn quoted(s: &str) -> String {
    if !s.contains(['"', '\\']) && !s.contains(char::is_control) {
        return format!("\"{s}\"");
    }
    if !s.contains('\'') && !s.contains(char::is_control) {
        return format!("'{s}'");
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "# Mine\nname = \"Big\"\napi = \"chat\"\nbase_url = \"http://127.0.0.1:8080/v1\"\n";

    fn server(text: &str) -> crate::ServerConfig {
        Profile::from_toml(text, "t").unwrap().server.unwrap()
    }

    #[test]
    fn a_profile_without_a_table_gets_one_at_its_end() {
        let new = with_commands(PLAIN, "llama-server -m ~/m.gguf --port 8080", "").unwrap();
        assert!(new.starts_with(PLAIN), "{new}");
        assert!(
            new.ends_with("\n[server]\nstart = \"llama-server -m ~/m.gguf --port 8080\"\n"),
            "{new}"
        );
        assert_eq!(server(&new).stop, "");
    }

    #[test]
    fn the_rest_of_a_table_stays_as_it_was() {
        let text = format!(
            "{PLAIN}\n[server]   # looked after by Betty\n# the old way\nstart = \"old\"\nhealth = \"/health\"\n\
             stop = 'old stop'\nstart_timeout = 600\n\n[effort]\nlevels = {{}}\n"
        );
        let new = with_commands(&text, "new", "new stop").unwrap();
        let s = server(&new);
        assert_eq!((s.start.as_str(), s.stop.as_str()), ("new", "new stop"));
        assert_eq!((s.health.as_str(), s.start_timeout), ("/health", 600));
        assert!(
            new.contains("# the old way\n") && new.contains("\n\n[effort]\n"),
            "{new}"
        );
        // Taking the stop command away again.
        assert_eq!(server(&with_commands(&new, "new", "").unwrap()).stop, "");
    }

    #[test]
    fn every_command_comes_back_as_it_was_typed() {
        for start in [
            r#"FOO="a b" exec serve --name 'x y'"#,
            r"serve --path C:\models",
            r#"sh -c "echo \"hi\"" # not a comment"#,
            "serve \\\n  --port 8080\t--fast",
        ] {
            assert_eq!(server(&with_commands(PLAIN, start, "").unwrap()).start, start);
        }
    }

    #[test]
    fn a_file_it_does_not_understand_is_left_alone() {
        let inline = format!("{PLAIN}server = {{ start = \"old\" }}\n");
        assert!(with_commands(&inline, "new", "").is_none());
        let long = format!("{PLAIN}[server]\nstart = \"\"\"\nold\n[more]\n\"\"\"\n");
        assert!(with_commands(&long, "new", "").is_none());
    }

    #[test]
    fn a_built_in_profile_gets_a_file_of_its_own() {
        let dir = std::env::temp_dir().join(format!("betty-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = set_in(&dir, "llama-cpp", "llama-server -m m.gguf", "").unwrap();
        let p = Profile::from_file(&path).unwrap();
        assert_eq!(p.name, Profile::builtin("llama-cpp").unwrap().name);
        assert_eq!(p.server.unwrap().start, "llama-server -m m.gguf");
        assert!(
            set_in(&dir, "nobody", "x", "")
                .unwrap_err()
                .contains("no profile called")
        );
        assert!(set_in(&dir, "../llama-cpp", "x", "").is_err());
        assert!(set_in(&dir, "llama-cpp", " ", "").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
