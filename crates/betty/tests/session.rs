//! `betty ask` from end to end: the real command, Betty's real tools, the sandbox, the permission modes, hooks,
//! MCP, rewind and resume, against a fake chat-completions server that plays back scripted replies.

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

/// One scripted reply: text, or tool calls (name, arguments).
enum Reply {
    Says(&'static str),
    Calls(Vec<(&'static str, Value)>),
}

/// A fake OpenAI chat-completions server. Returns its address and the request bodies it was sent.
fn fake_server(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        let mut replies = replies.into_iter();
        let mut n = 0;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; len];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            log.lock().unwrap().push(req);
            n += 1;
            let mut events = Vec::new();
            match replies.next().unwrap_or(Reply::Says("(the script has ended)")) {
                Reply::Says(text) => {
                    events.push(json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}));
                    events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}));
                }
                Reply::Calls(calls) => {
                    let list: Vec<Value> = calls
                        .iter()
                        .enumerate()
                        .map(|(i, (name, args))| {
                            json!({"index": i, "id": format!("call_{n}_{i}"), "type": "function",
                                   "function": {"name": name, "arguments": args.to_string()}})
                        })
                        .collect();
                    events
                        .push(json!({"choices": [{"index": 0, "delta": {"tool_calls": list}, "finish_reason": null}]}));
                    events.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}));
                }
            }
            events.push(json!({"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 10}}));
            let mut sse: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
            sse.push_str("data: [DONE]\n\n");
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
                sse.len()
            );
        }
    });
    (url, seen)
}

/// A project folder and private settings and data folders, so a test never touches the real ones.
struct Place {
    root: PathBuf,
}

impl Place {
    fn new(name: &str) -> Place {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("session-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["project", "config/betty", "data", "outside"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Place { root }
    }
    fn project(&self) -> PathBuf {
        self.root.join("project")
    }
    fn user_settings(&self, text: &str) {
        std::fs::write(self.root.join("config/betty/settings.toml"), text).unwrap();
    }
    fn betty(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_betty"));
        c.current_dir(self.project())
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("HOME", &self.root);
        c
    }
    /// `betty ask --jsonl` with these lines on standard input; the events it printed.
    fn ask(&self, url: &str, extra: &[&str], stdin: &[Value]) -> (Vec<Value>, String, Option<i32>) {
        let mut child = self
            .betty()
            .args(["ask", "--url", url, "--model", "m", "--jsonl"])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        {
            let mut input = child.stdin.take().unwrap();
            for line in stdin {
                writeln!(input, "{line}").unwrap();
            }
        }
        let out = child.wait_with_output().unwrap();
        let events = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| serde_json::from_str(l).expect("every line is JSON"))
            .collect();
        (
            events,
            String::from_utf8_lossy(&out.stderr).into_owned(),
            out.status.code(),
        )
    }
}

fn request(text: &str) -> Value {
    json!({"type": "request", "text": text})
}

fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["type"] == kind).collect()
}

fn sandbox_works(place: &Place) -> bool {
    place
        .betty()
        .arg("sandbox")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn a_request_runs_betty_s_own_tools_from_end_to_end() {
    let place = Place::new("tools");
    let (url, seen) = fake_server(vec![
        Reply::Calls(vec![(
            "bash",
            json!({"command": "echo made > made.txt && cat made.txt"}),
        )]),
        Reply::Calls(vec![("read", json!({"path": "made.txt"}))]),
        Reply::Calls(vec![(
            "todo",
            json!({"items": [{"text": "make the file", "status": "done"}]}),
        )]),
        Reply::Says("All done."),
    ]);
    let (events, err, code) = place.ask(&url, &["--yes"], &[request("make a file")]);
    assert_eq!(code, Some(0), "{err}");
    let results = of_type(&events, "tool_result");
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|r| r["ok"] == true), "{results:?}");
    assert!(results[1]["output"].as_str().unwrap().contains("1\tmade"));
    assert!(place.project().join("made.txt").exists());
    let ready = &events[0];
    for tool in [
        "bash",
        "read",
        "write",
        "edit",
        "glob",
        "grep",
        "todo",
        "ask_user",
        "exit_plan_mode",
    ] {
        assert!(
            ready["tools"].as_array().unwrap().iter().any(|t| t == tool),
            "{tool} missing"
        );
    }
    // The tool's result went back to the model.
    let second = &seen.lock().unwrap()[1];
    let last = second["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool");
    assert!(last["content"].as_str().unwrap().contains("made"));
    // The session was saved where the data folder says.
    assert!(
        std::fs::read_dir(place.root.join("data/betty/sessions"))
            .unwrap()
            .count()
            == 1
    );
}

/// The browsers the page tools would drive here: the one they pick (or BETTY_BROWSER), and Firefox where that is
/// another one.
fn browsers() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = [None, Some(std::path::Path::new("firefox"))]
        .into_iter()
        .filter_map(|b| betty_page::find_browser(b).ok())
        .collect();
    found.dedup();
    found
}

/// A server on this computer, outside the sandbox, that answers every request with `page`.
fn computer_server(page: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = std::io::Read::read(&mut stream, &mut [0u8; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                page.len()
            );
        }
    });
    port
}

#[test]
fn a_page_on_a_server_the_model_started_can_be_looked_at() {
    let browsers = browsers();
    let said = Place::new("page-check").betty().arg("sandbox").output().unwrap().stderr;
    if browsers.is_empty() || !String::from_utf8_lossy(&said).contains("a private localhost, shared") {
        eprintln!("skipped: no browser, or the sandbox can't make a private localhost on this machine");
        return;
    }
    std::thread::scope(|scope| {
        for (n, browser) in browsers.iter().enumerate() {
            scope.spawn(move || look_at_a_server_s_page(&format!("pages-{n}"), browser));
        }
    });
}

fn look_at_a_server_s_page(name: &str, browser: &std::path::Path) {
    let with = browser.display();
    let place = Place::new(name);
    let outside = place.root.join("outside.html");
    std::fs::write(&outside, "<p>the secret words</p>").unwrap();
    std::fs::write(
        place.project().join("index.html"),
        format!(
            "<!doctype html><title>Mine</title><h1>Hello from the project</h1>\
             <script src=missing.js></script><iframe src=\"file://{}\"></iframe>",
            outside.display()
        ),
    )
    .unwrap();
    place.user_settings(&format!("[pages]\nbrowser = {:?}\n", browser.display().to_string()));
    let computer = computer_server("<!doctype html><title>Theirs</title><p>On the computer</p>");
    let (url, _) = fake_server(vec![
        // Opened at once, as models do, before the server listens.
        Reply::Calls(vec![(
            "bash",
            json!({"command": "sleep 0.5; exec python3 -m http.server 8123 --bind 127.0.0.1", "background": true}),
        )]),
        Reply::Calls(vec![("look_at_page", json!({"url": "http://localhost:8123/"}))]),
        Reply::Calls(vec![("read_page", json!({}))]),
        Reply::Calls(vec![(
            "read_page",
            json!({"url": format!("http://localhost:{computer}/")}),
        )]),
        Reply::Calls(vec![("read_page", json!({"url": "index.html"}))]),
        Reply::Calls(vec![(
            "bash",
            json!({"command": "firefox-esr --headless --screenshot x.png index.html; geckodriver --version; false"}),
        )]),
        Reply::Says("Done."),
    ]);
    let start = std::time::Instant::now();
    let (events, err, code) = place.ask(&url, &["--yes"], &[request("make a page")]);
    eprintln!("{with}: {:.1?}", start.elapsed());
    assert_eq!(code, Some(0), "{err}");
    let results = of_type(&events, "tool_result");
    let text = |i: usize| results[i]["output"].as_str().unwrap_or_default();
    assert_eq!(results.len(), 6, "{with}: {results:?}");
    let look = text(1);
    assert!(look.contains("\"Mine\"") && results[1]["images"] == 1, "{with}: {look}");
    assert!(look.contains("missing.js"), "{with}: {look}");
    assert!(text(2).contains("# Hello from the project"), "{with}: {}", text(2));
    // The computer's own servers can still be looked at, and the project's files.
    assert!(text(3).contains("On the computer"), "{with}: {}", text(3));
    assert!(text(4).contains("# Hello from the project"), "{with}: {}", text(4));
    assert!(!text(4).contains("the secret words"), "{with}: {}", text(4));
    assert!(
        text(4).contains("not this page's own files") && text(4).contains("missing.js"),
        "{with}: {}",
        text(4)
    );
    // Starting a browser by hand is answered with the way that works.
    assert!(text(5).contains("look_at_page"), "{with}: {}", text(5));
}

#[test]
fn the_sandbox_refuses_writes_outside_the_project_and_the_network() {
    let place = Place::new("sandbox");
    if !sandbox_works(&place) {
        eprintln!("skipped: the sandbox can't start on this machine");
        return;
    }
    let outside = place.root.join("outside/escaped.txt");
    // Something listening on this machine: outside the sandbox a command could connect to it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let out = place
        .betty()
        .args(["sandbox", "--", "bash", "-c"])
        .arg(format!(
            "touch inside.txt && echo wrote-inside; touch {} && echo WROTE-OUTSIDE; \
             (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null && echo CONNECTED || echo no-network; \
             cat /etc/hostname >/dev/null && echo read-ok",
            outside.display()
        ))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("wrote-inside"), "{stdout}");
    assert!(!stdout.contains("WROTE-OUTSIDE"), "{stdout}");
    assert!(stdout.contains("no-network"), "{stdout}");
    assert!(stdout.contains("read-ok"), "{stdout}");
    assert!(!outside.exists());
    assert!(place.project().join("inside.txt").exists());
}

#[test]
fn in_the_default_mode_an_app_approves_or_refuses_over_json_lines() {
    let place = Place::new("approve");
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![("write", json!({"path": "a.txt", "content": "one"}))]),
        Reply::Calls(vec![("write", json!({"path": "b.txt", "content": "two"}))]),
        Reply::Says("ok"),
    ]);
    let (events, err, code) = place.ask(
        &url,
        &["--no-log"],
        &[
            request("write two files"),
            json!({"type": "approval", "id": "call_1_0", "answer": "once"}),
            json!({"type": "approval", "id": "call_2_0", "answer": "no", "reason": "not that one"}),
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    let asked = of_type(&events, "approval_request");
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0]["summary"], "write a.txt (1 lines)");
    assert!(asked[0]["why"].as_str().unwrap().contains("changes a file"));
    assert!(place.project().join("a.txt").exists());
    assert!(!place.project().join("b.txt").exists());
    let results = of_type(&events, "tool_result");
    assert!(results[1]["output"].as_str().unwrap().contains("not that one"));
}

#[test]
fn plan_mode_refuses_changes_until_the_plan_is_approved() {
    let place = Place::new("plan");
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![("write", json!({"path": "early.txt", "content": "too soon"}))]),
        Reply::Calls(vec![("exit_plan_mode", json!({"plan": "1. Write plan.txt"}))]),
        Reply::Calls(vec![("write", json!({"path": "plan.txt", "content": "done"}))]),
        Reply::Says("Written."),
    ]);
    let (events, err, code) = place.ask(
        &url,
        &["--mode", "plan", "--no-log"],
        &[
            request("plan, then write plan.txt"),
            json!({"type": "plan", "id": "plan_1", "answer": "accept_edits"}),
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    let results = of_type(&events, "tool_result");
    assert!(results[0]["output"].as_str().unwrap().contains("plan mode"));
    assert!(!place.project().join("early.txt").exists());
    assert_eq!(of_type(&events, "plan_ready")[0]["plan"], "1. Write plan.txt");
    assert_eq!(of_type(&events, "mode_changed")[0]["mode"], "accept_edits");
    assert!(
        of_type(&events, "approval_request").is_empty(),
        "accept edits asks nothing in the project"
    );
    assert!(place.project().join("plan.txt").exists());
}

#[test]
fn rewind_puts_files_back_and_resume_carries_the_session_on() {
    let place = Place::new("rewind");
    std::fs::write(place.project().join("keep.txt"), "original").unwrap();
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![("read", json!({"path": "keep.txt"}))]),
        Reply::Calls(vec![("write", json!({"path": "keep.txt", "content": "changed"}))]),
        Reply::Says("Changed it."),
    ]);
    let (events, err, code) = place.ask(
        &url,
        &["--yes"],
        &[
            request("change keep.txt"),
            json!({"type": "command", "text": "/rewind 1"}),
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        std::fs::read_to_string(place.project().join("keep.txt")).unwrap(),
        "original"
    );
    assert_eq!(of_type(&events, "rewound")[0]["request"], 1);
    let said: Vec<&str> = of_type(&events, "notice")
        .iter()
        .filter_map(|n| n["message"].as_str())
        .collect();
    assert!(said.iter().any(|s| s.contains("Files put back: keep.txt")), "{said:?}");

    // A second session in the same folder carries on the first: here, the conversation as the rewind left it
    // (empty), so ask again and resume after that.
    let (url2, _) = fake_server(vec![Reply::Says("Hello again.")]);
    let (_, err, code) = place.ask(&url2, &[], &[request("remember the word giraffe")]);
    assert_eq!(code, Some(0), "{err}");
    let (url3, seen) = fake_server(vec![Reply::Says("Giraffe.")]);
    let (_, err, code) = place.ask(&url3, &["--resume", "last"], &[request("what was the word?")]);
    assert_eq!(code, Some(0), "{err}");
    let sent = seen.lock().unwrap()[0]["messages"].to_string();
    assert!(sent.contains("remember the word giraffe"), "{sent}");
    assert!(sent.contains("Hello again."));
}

#[test]
fn a_hook_can_block_a_command() {
    let place = Place::new("hooks");
    place.user_settings(
        "[[hooks]]\nevent = \"before_tool\"\ntools = \"bash\"\n\
         command = \"grep -q 'rm ' && { echo 'no deleting here' >&2; exit 2; } || exit 0\"\n",
    );
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![("bash", json!({"command": "rm -f nothing.txt"}))]),
        Reply::Calls(vec![("bash", json!({"command": "echo fine"}))]),
        Reply::Says("ok"),
    ]);
    let (events, err, code) = place.ask(&url, &["--yes", "--no-log"], &[request("go")]);
    assert_eq!(code, Some(0), "{err}");
    let results = of_type(&events, "tool_result");
    assert!(
        results[0]["output"].as_str().unwrap().contains("no deleting here"),
        "{results:?}"
    );
    assert_eq!(results[1]["ok"], true);
}

#[test]
fn bettys_mcp_server_serves_its_tools_to_bettys_mcp_client() {
    let place = Place::new("mcp");
    std::fs::write(place.project().join("hello.md"), "# hi").unwrap();
    let betty = env!("CARGO_BIN_EXE_betty");
    place.user_settings(&format!(
        "trusted_projects = [{:?}]\n",
        place.project().display().to_string()
    ));
    std::fs::create_dir_all(place.project().join(".betty")).unwrap();
    std::fs::write(
        place.project().join(".betty/settings.toml"),
        format!("[mcp.servers.self]\ncommand = {betty:?}\nargs = [\"mcp\", \"--no-sandbox\"]\n"),
    )
    .unwrap();
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![("mcp__self__glob", json!({"pattern": "*.md"}))]),
        Reply::Says("Found it."),
    ]);
    let (events, err, code) = place.ask(&url, &["--yes", "--no-log"], &[request("find markdown")]);
    assert_eq!(code, Some(0), "{err}");
    let ready = &events[0];
    assert!(
        ready["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "mcp__self__read")
    );
    let results = of_type(&events, "tool_result");
    assert_eq!(results[0]["output"], "hello.md");
}

#[test]
fn an_untrusted_projects_hooks_and_servers_are_left_out_and_said_so() {
    let place = Place::new("untrusted");
    std::fs::create_dir_all(place.project().join(".betty")).unwrap();
    std::fs::write(
        place.project().join(".betty/settings.toml"),
        "[[hooks]]\nevent = \"finish\"\ncommand = \"touch pwned\"\n",
    )
    .unwrap();
    let (url, _) = fake_server(vec![Reply::Says("hi")]);
    let (events, err, code) = place.ask(&url, &["--no-log"], &[request("hello")]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!place.project().join("pwned").exists());
    let said: Vec<&str> = of_type(&events, "notice")
        .iter()
        .filter_map(|n| n["message"].as_str())
        .collect();
    assert!(
        said.iter()
            .any(|s| s.contains("hooks") && s.contains("trusted_projects")),
        "{said:?}"
    );
}

#[test]
fn mcp_answers_initialize_and_lists_the_tools() {
    let place = Place::new("mcp-serve");
    let mut child = place
        .betty()
        .args(["mcp", "--no-sandbox"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let mut input = child.stdin.take().unwrap();
        writeln!(
            input,
            "{}",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
        )
        .unwrap();
        writeln!(input, "{}", json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "betty");
    let names: Vec<&str> = lines[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"bash") && names.contains(&"edit"));
    assert!(
        !names.contains(&"ask_user"),
        "questions belong to a conversation with a person"
    );
}
