//! `betty mcp search`, `add`, `list`, `test` and `remove` as commands, against a stand-in registry, with a stand-in
//! `npx` that runs a small MCP server instead of downloading one.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Stdio},
};

/// A registry that has the same entry for every question.
fn registry(entry: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let first = lines.next().and_then(Result::ok).unwrap_or_default();
            while lines.next().and_then(Result::ok).is_some_and(|l| !l.is_empty()) {}
            let body = if first.contains("/versions/") {
                entry.clone()
            } else {
                json!({"servers": [entry], "metadata": {"count": 1}})
            }
            .to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

struct Place {
    root: PathBuf,
}

impl Place {
    fn new(name: &str, registry: &str) -> Place {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("mcp-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["project", "config/betty", "bin"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let settings = format!("# Mine\n[mcp]\nregistry = \"{registry}\"\n");
        std::fs::write(root.join("config/betty/settings.toml"), settings).unwrap();
        let npx = root.join("bin/npx");
        let server = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../betty-mcp/tests/fixtures/fake_server.py"
        );
        // It starts only with the key and the arguments it should have been given.
        std::fs::write(
            &npx,
            format!(
                "#!/bin/sh\n[ \"$THING_KEY\" = 's3cret' ] || {{ echo no key >&2; exit 1; }}\n\
                 [ \"$*\" = '-y thing-mcp@1.2.0 --folder /a b' ] || {{ echo \"got $*\" >&2; exit 1; }}\n\
                 exec python3 -I '{server}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&npx, std::fs::Permissions::from_mode(0o755)).unwrap();
        Place { root }
    }
    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join("config/betty").join(name)).unwrap_or_default()
    }
    fn betty(&self, args: &[&str], stdin: &str) -> (String, String, bool) {
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut child = Command::new(env!("CARGO_BIN_EXE_betty"))
            .args(args)
            .current_dir(self.root.join("project"))
            .env("PATH", path)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        (text(&out.stdout), text(&out.stderr), out.status.success())
    }
    fn json(&self, args: &[&str], stdin: &str) -> Value {
        let (out, err, ok) = self.betty(args, stdin);
        assert!(ok, "{args:?}: {err}");
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?} said {out:?}: {e}"))
    }
}

fn thing() -> Value {
    json!({"server": {
        "name": "io.github.someone/thing-mcp", "title": "Thing", "description": "Does things", "version": "1.2.0",
        "packages": [{
            "registryType": "npm", "identifier": "thing-mcp", "version": "1.2.0", "transport": {"type": "stdio"},
            "environmentVariables": [{"name": "THING_KEY", "isRequired": true, "isSecret": true}],
            "packageArguments": [{"type": "named", "name": "--folder", "description": "Where", "isRequired": true}],
        }],
    }})
}

#[test]
fn a_server_is_found_added_tried_switched_off_and_removed() {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipped: no python to run the fake server");
        return;
    }
    let p = Place::new("whole", &registry(thing()));
    let before = p.file("settings.toml");

    let found = p.json(&["mcp", "search", "thing", "--json"], "");
    let s = &found["servers"][0];
    assert_eq!(
        (&s["usable"], &s["added"], &s["short"]),
        (&json!(true), &Value::Null, &json!("thing"))
    );
    let inputs = s["ways"][0]["inputs"].as_array().unwrap();
    assert!(inputs.iter().any(|i| i["id"] == "THING_KEY" && i["secret"] == true));

    // What is missing is said, and nothing is changed.
    let add = ["mcp", "add", "io.github.someone/thing-mcp", "--json"];
    let (_, err, ok) = p.betty(&add, r#"{"folder": "/a b"}"#);
    assert!(!ok && err.contains("It needs THING_KEY"), "{err}");
    assert_eq!(p.file("settings.toml"), before);
    // Without a terminal and without --yes, nobody agreed to anything.
    let (_, err, ok) = p.betty(&add[..3], "");
    assert!(!ok && err.contains("--yes"), "{err}");

    let answers = r#"{"folder": "/a b", "THING_KEY": "s3cret"}"#;
    let added = p.json(&add, answers);
    assert_eq!((&added["name"], &added["version"]), (&json!("thing"), &json!("1.2.0")));
    let settings = p.file("settings.toml");
    assert!(
        settings.starts_with(&before) && !settings.contains("s3cret"),
        "{settings}"
    );
    assert!(p.file("keys.toml").contains("s3cret"));

    let tried = p.json(&["mcp", "test", "thing", "--json"], "");
    assert_eq!(tried["ok"], true, "{tried}");
    assert_eq!(tried["tools"][0]["name"], "echo");
    assert_eq!(
        p.json(&["mcp", "search", "thing", "--json"], "")["servers"][0]["added"],
        "thing"
    );

    let (_, _, ok) = p.betty(&["mcp", "off", "thing"], "");
    assert!(ok);
    let list = p.json(&["mcp", "list", "--json"], "");
    assert_eq!(list["servers"][0]["on"], false);
    assert_eq!(list["servers"][0]["from"], "io.github.someone/thing-mcp");
    assert!(!list.to_string().contains("s3cret"));

    // A second one gets a name of its own, and goes without taking the first one's key along.
    assert_eq!(p.json(&add, answers)["name"], "thing-2");
    let (_, _, ok) = p.betty(&["mcp", "remove", "thing-2"], "");
    assert!(ok && p.file("keys.toml").contains("s3cret"));
    let (_, _, ok) = p.betty(&["mcp", "remove", "thing"], "");
    assert!(ok);
    assert_eq!(p.file("settings.toml"), before);
    assert_eq!(p.file("keys.toml"), "");
}

#[test]
fn a_command_in_the_sandbox_does_not_see_the_keys() {
    let p = Place::new("hidden", &registry(thing()));
    std::fs::write(
        p.root.join("config/betty/keys.toml"),
        "[thing]\nTHING_KEY = \"s3cret\"\n",
    )
    .unwrap();
    let keys = p.root.join("config/betty/keys.toml").display().to_string();
    let (_, how, _) = p.betty(&["sandbox"], "");
    let (out, err, _) = p.betty(&["sandbox", "--", "cat", &keys], "");
    if how.contains("doesn't work")
        || err.contains("doesn't")
        || !Command::new("unshare")
            .args(["-Um", "true"])
            .status()
            .is_ok_and(|s| s.success())
    {
        eprintln!("skipped: no sandbox with mounts of its own here");
        return;
    }
    let beside = keys.replace("keys.toml", "settings.toml");
    let (seen, _, _) = p.betty(&["sandbox", "--", "cat", &beside], "");
    assert!(seen.contains("# Mine"), "the file beside it can be read: {seen}");
    assert!(!out.contains("s3cret"), "{out} {err}");
}
