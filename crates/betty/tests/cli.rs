//! The betty command, run as a program, with the example scripts.

use serde_json::Value;
use std::{path::PathBuf, process::Command};

fn betty() -> Command {
    Command::new(env!("CARGO_BIN_EXE_betty"))
}

fn example(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/scripts")
        .join(name)
}

fn json_lines(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|l| serde_json::from_str(l).expect("every line is JSON"))
        .collect()
}

#[test]
fn hello_prints_the_answer_on_stdout() {
    let out = betty().arg("script").arg(example("hello.json")).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Hello! I'm running on a scripted model"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("turn over after 1 model call(s): Done"));
}

#[test]
fn read_and_fix_runs_every_step_with_yes() {
    let out = betty()
        .arg("script")
        .arg(example("read-and-fix.json"))
        .args(["--yes", "--jsonl"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let events = json_lines(&out.stdout);
    assert_eq!(events[0]["type"], "ready");
    assert_eq!(events[0]["protocol"], 1);
    let results: Vec<&Value> = events.iter().filter(|e| e["type"] == "tool_result").collect();
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|r| r["ok"] == true));
    let last = events.last().unwrap();
    assert_eq!(last["type"], "turn_end");
    assert_eq!(last["reason"], "done");
    assert_eq!(last["steps"], 4);
}

#[test]
fn without_yes_and_without_a_terminal_changes_are_refused() {
    // Standard input is not a terminal here, so nobody can be asked; the edit is refused and the model is told why.
    let out = betty()
        .arg("script")
        .arg(example("read-and-fix.json"))
        .arg("--jsonl")
        .output()
        .unwrap();
    let events = json_lines(&out.stdout);
    let refused: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "approval_given" && e["allowed"] == false)
        .collect();
    assert!(!refused.is_empty());
    let edit = events
        .iter()
        .find(|e| e["type"] == "tool_result" && e["name"] == "edit_file")
        .unwrap();
    assert_eq!(edit["ok"], false);
    assert!(edit["output"].as_str().unwrap().contains("--yes"));
}

#[test]
fn a_session_log_is_written_when_asked() {
    let dir = std::env::temp_dir().join(format!("betty-cli-log-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out = betty()
        .arg("script")
        .arg(example("hello.json"))
        .arg("--log-dir")
        .arg(&dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    let logs: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
    assert_eq!(logs.len(), 1);
    let text = std::fs::read_to_string(logs[0].path()).unwrap();
    assert!(text.lines().next().unwrap().contains("\"session\""));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bad_script_is_reported_plainly() {
    let dir = std::env::temp_dir().join(format!("betty-cli-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bad.json");
    std::fs::write(&file, "{\"replies\": [{\"txt\": \"typo\"}]}").unwrap();
    let out = betty().arg("script").arg(&file).arg("hi").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("isn't a valid script"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prompt_prints_the_prompt_and_its_size() {
    let out = betty().arg("prompt").output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Today's date:"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("tokens"));
}

#[test]
fn profiles_lists_the_built_in_ones() {
    let out = betty().arg("profiles").output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    for name in ["llama-cpp", "strata", "ollama", "vllm", "anthropic", "openai"] {
        assert!(text.contains(name), "{name} is missing from:\n{text}");
    }
}

#[test]
fn profiles_as_json_say_which_servers_can_be_started_and_stopped() {
    let home = std::env::temp_dir().join(format!("betty-cli-profiles-{}", std::process::id()));
    let folder = home.join("betty/profiles");
    std::fs::create_dir_all(&folder).unwrap();
    let base = "api = \"chat\"\nbase_url = \"http://127.0.0.1:9/v1\"\n";
    for (name, server) in [
        ("both", "[server]\nstart = \"exec my-server\"\n"),
        ("waits", "[server]\nhold = 5\n"),
        ("plain", ""),
    ] {
        std::fs::write(folder.join(format!("{name}.toml")), format!("{base}{server}")).unwrap();
    }
    let out = betty()
        .args(["profiles", "--json"])
        .env("XDG_CONFIG_HOME", &home)
        .current_dir(&home)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&home).ok();
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    let server = |name: &str| {
        let p = list.as_array().unwrap().iter().find(|p| p["name"] == name);
        p.unwrap_or_else(|| panic!("{name} is missing from {list}"))["server"].clone()
    };
    let can = |name: &str| (server(name)["start"].clone(), server(name)["stop"].clone());
    assert_eq!(can("both"), (Value::Bool(true), Value::Bool(true)));
    assert_eq!(server("both")["start_command"], "exec my-server");
    assert_eq!(can("waits"), (Value::Bool(false), Value::Bool(false)));
    assert_eq!(server("plain"), Value::Null);
    assert_eq!(server("ollama"), Value::Null);
}

/// A profile nobody has told Betty how to start is told, started, asked and stopped, all from the command line.
#[test]
fn a_server_is_set_up_started_asked_and_stopped() {
    if Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipped: python3 isn't installed, and the stand-in model server is a Python script");
        return;
    }
    let home = std::env::temp_dir().join(format!("betty-cli-server-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("betty/profiles")).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        home.join("serve.py"),
        r#"import json, sys, time
from http.server import BaseHTTPRequestHandler, HTTPServer
time.sleep(1.2)
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, o):
        b = json.dumps(o).encode()
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self): self.reply({"data": []})
    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.reply({"choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}]})
HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
"#,
    )
    .unwrap();
    let profile = home.join("betty/profiles/mine.toml");
    std::fs::write(
        &profile,
        format!("# my model\napi = \"chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nretries = 0\n"),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = betty()
            .args(args)
            .env("XDG_CONFIG_HOME", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .current_dir(&home)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let status = || -> Value { serde_json::from_str(&run(&["server", "status", "-p", "mine", "--json"]).1).unwrap() };

    // Nobody has said how to start it, and Betty says what to do about that.
    let (ok, _, said) = run(&["server", "start", "-p", "mine"]);
    assert!(
        !ok && said.contains("started by hand") && said.contains("betty server setup"),
        "{said}"
    );
    assert_eq!(status()["can_start"], false);
    let ask = ["ask", "-p", "mine", "--jsonl", "--no-log", "--start-server", "hi"];
    let (_, out, _) = run(&ask);
    let events = json_lines(out.as_bytes());
    assert_eq!(events[0]["type"], "server", "{out}");
    assert_eq!(events[0]["state"], "failed");
    assert!(
        events.iter().any(|e| e["type"] == "error" && e["unreachable"] == true),
        "{out}"
    );

    let start = format!("exec python3 '{}' {port}", home.join("serve.py").display());
    let (ok, _, said) = run(&["server", "setup", "-p", "mine", "--start", &start]);
    assert!(ok, "{said}");
    assert!(std::fs::read_to_string(&profile).unwrap().starts_with("# my model\n"));
    assert_eq!(status()["can_start"], true);

    // A session starts it, says how that goes before it is ready for requests, and leaves it running.
    let (ok, out, _) = run(&ask);
    assert!(ok, "{out}");
    let events = json_lines(out.as_bytes());
    let states: Vec<&str> = events
        .iter()
        .take_while(|e| e["type"] != "ready")
        .filter_map(|e| e["state"].as_str())
        .collect();
    assert_eq!(states, ["starting", "ready"], "{out}");
    let s = status();
    assert!(
        s["answering"] == true && s["running"] == true && s["can_stop"] == true,
        "{s}"
    );
    assert!(run(&["server", "stop", "-p", "mine"]).0);
    let s = status();
    assert!(s["answering"] == false && s["stopped"] == true, "{s}");
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn ask_says_plainly_when_the_server_cant_be_reached() {
    // Nothing listens on port 9 here, so the connection is refused at once (after Betty's two retries).
    let out = betty()
        .args(["ask", "--no-log", "--url", "http://127.0.0.1:9/v1", "hello"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("couldn't reach the model server"));
}

#[test]
fn check_refuses_an_unknown_check() {
    let out = betty()
        .args(["check", "--only", "nonsense", "--url", "http://127.0.0.1:9/v1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("there is no check called nonsense"));
}
