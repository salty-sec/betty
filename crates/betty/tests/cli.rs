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
    assert_eq!(server("both"), serde_json::json!({"start": true, "stop": true}));
    assert_eq!(server("waits"), serde_json::json!({"start": false, "stop": false}));
    assert_eq!(server("plain"), Value::Null);
    assert_eq!(server("ollama"), Value::Null);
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
