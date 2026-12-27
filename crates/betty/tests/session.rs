//! `betty ask` from end to end: the real command, Betty's real tools, the sandbox, the permission modes, hooks,
//! MCP, rewind and resume, against a fake chat-completions server that plays back scripted replies.

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

/// One scripted reply: text, or tool calls (name, arguments).
enum Reply {
    Says(&'static str),
    Calls(Vec<(&'static str, Value)>),
    /// The server turns the request down, once there is a file here.
    Refuses(PathBuf),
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
                Reply::Refuses(when) => {
                    while !when.exists() {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    let _ = write!(
                        stream,
                        "HTTP/1.1 400 Bad Request\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno"
                    );
                    continue;
                }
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
            .flatten()
            .filter(|f| f.path().extension().is_some_and(|e| e == "jsonl"))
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
    assert_eq!(
        of_type(&events, "files_put_back")[0]["files"],
        json!([{"path": "keep.txt", "how": "put_back"}])
    );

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
fn sessions_started_in_the_same_second_are_kept_apart() {
    let place = Place::new("same-second");
    let logs = place.root.join("data/betty/sessions");
    let read = |name: String| std::fs::read_to_string(logs.join(&name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    // Started together just after a second begins, they nearly always share it. On a slow machine they may not, so
    // that is tried again until two did.
    for round in 0..20 {
        let words: Vec<String> = ["giraffe", "walrus", "pelican"]
            .iter()
            .map(|w| format!("{w}{round}"))
            .collect();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_nanos(
            1_000_000_000 - u64::from(now.subsec_nanos()),
        ));
        let ids: Vec<String> = std::thread::scope(|s| {
            let sessions: Vec<_> = words
                .iter()
                .map(|word| {
                    let place = &place;
                    s.spawn(move || {
                        let (url, _) = fake_server(vec![
                            Reply::Calls(vec![
                                ("notebook", json!({"action": "write", "text": word})),
                                ("write", json!({"path": format!("{word}.txt"), "content": word})),
                            ]),
                            Reply::Says("Noted."),
                        ]);
                        let (events, err, code) =
                            place.ask(&url, &["--yes"], &[request(&format!("the word is {word}"))]);
                        assert_eq!(code, Some(0), "{err}");
                        of_type(&events, "ready")[0]["session"].as_str().unwrap().to_string()
                    })
                })
                .collect();
            sessions.into_iter().map(|t| t.join().unwrap()).collect()
        });

        // The log, the notebook and the record of changes each hold one session's words and nobody else's.
        for (id, word) in ids.iter().zip(&words) {
            let log = read(format!("{id}.jsonl"));
            assert_eq!(log.matches("\"session\":{").count(), 1, "{log}");
            assert!(log.contains(&format!("the word is {word}")), "{log}");
            assert!(words.iter().all(|w| w == word || !log.contains(w.as_str())), "{log}");
            assert_eq!(read(format!("{id}.notebook.md")).trim(), word);
            let changes = read(format!("{id}.changes"));
            assert_eq!(changes.matches("\"request\"").count(), 1, "{changes}");
        }
        let second = |id: &str| id[.."YYYYMMDD-HHMMSS".len()].to_string();
        let Some(n) = (0..3).find(|&n| ids[n].len() > second(&ids[n]).len()) else {
            continue;
        };

        // One whose name had to be told apart is carried on by its id, and it is that conversation.
        let (url, seen) = fake_server(vec![Reply::Says("It is what you said.")]);
        let (events, err, code) = place.ask(&url, &["--resume", &ids[n]], &[request("what was the word?")]);
        assert_eq!(code, Some(0), "{err}");
        assert_eq!(of_type(&events, "ready")[0]["session"], ids[n].as_str());
        let sent = seen.lock().unwrap()[0]["messages"].to_string();
        for w in &words {
            assert_eq!(sent.contains(&format!("the word is {w}")), *w == words[n], "{sent}");
        }
        // That made it the newest, so `last` is that one too.
        let (url, _) = fake_server(vec![Reply::Says("Still.")]);
        let (events, err, code) = place.ask(&url, &["--resume", "last"], &[request("sure?")]);
        assert_eq!(code, Some(0), "{err}");
        assert_eq!(of_type(&events, "ready")[0]["session"], ids[n].as_str());
        return;
    }
    panic!("no two sessions started in the same second in twenty tries");
}

#[test]
fn a_log_with_an_old_name_is_carried_on() {
    let place = Place::new("old-name");
    let logs = place.root.join("data/betty/sessions");
    std::fs::create_dir_all(&logs).unwrap();
    // Two logs from the same second: one named as Betty always has, and one that found that name taken.
    let write = |id: &str, word: &str, age: u64| {
        let path = logs.join(format!("{id}.jsonl"));
        let records = [
            json!({"t": 0, "session": {"format": 2, "id": id, "cwd": place.project(), "model": "m",
                                       "started": "20261220-035650"}}),
            json!({"t": 1, "message": {"role": "user", "content": [{"type": "text", "text": word}]}}),
            json!({"t": 2, "message": {"role": "assistant", "text": "Noted."}}),
        ];
        std::fs::write(&path, records.map(|r| format!("{r}\n")).concat()).unwrap();
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        std::fs::File::options()
            .append(true)
            .open(&path)
            .unwrap()
            .set_modified(when)
            .unwrap();
        path
    };
    let old = write("20261220-035650", "giraffe", 60);
    write("20261220-035650-2", "walrus", 120);

    // By its id, as the newest, and by its path.
    for (n, which) in ["20261220-035650", "last", old.to_str().unwrap()].iter().enumerate() {
        let (url, seen) = fake_server(vec![Reply::Says("Giraffe.")]);
        let (events, err, code) = place.ask(&url, &["--resume", which], &[request("what was the word?")]);
        assert_eq!(code, Some(0), "{which}: {err}");
        assert_eq!(of_type(&events, "ready")[0]["session"], "20261220-035650", "{which}");
        let sent = seen.lock().unwrap()[0]["messages"].to_string();
        assert!(sent.contains("giraffe") && !sent.contains("walrus"), "{which}: {sent}");
        // It went on in the same file.
        let log = std::fs::read_to_string(&old).unwrap();
        assert_eq!(log.matches("what was the word?").count(), n + 1, "{which}");
    }
    let count = std::fs::read_dir(&logs)
        .unwrap()
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "jsonl"))
        .count();
    assert_eq!(count, 2, "no new log was started");
}

#[test]
fn a_session_carried_on_goes_back_to_before_what_its_commands_did() {
    let place = Place::new("rewind-commands");
    let file = |name: &str| std::fs::read_to_string(place.project().join(name)).ok();
    std::fs::write(place.project().join("a.txt"), "0\n").unwrap();
    std::fs::write(place.project().join("b.txt"), "0\n").unwrap();
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![(
            "bash",
            json!({"command": "echo 1 | tee -a a.txt b.txt; echo new > c.txt"}),
        )]),
        Reply::Says("Done."),
        Reply::Calls(vec![("bash", json!({"command": "echo 2 >> a.txt; rm b.txt"}))]),
        Reply::Says("Done again."),
    ]);
    let (_, err, code) = place.ask(&url, &["--yes"], &[request("one"), request("two")]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!((file("a.txt").unwrap().as_str(), file("b.txt")), ("0\n1\n2\n", None));

    // Another process, later. The person has written in one of the files since.
    std::fs::write(place.project().join("c.txt"), "new\nmine\n").unwrap();
    let (url, seen) = fake_server(vec![Reply::Says("Hello.")]);
    let command = |text: &str| json!({"type": "command", "text": text});
    let (events, err, code) = place.ask(
        &url,
        &["--resume", "last"],
        &[
            command("/rewind -2 --look"),
            command("/rewind -1"),
            command("/redo"),
            command("/rewind 1"),
            request("three"),
            command("/redo"),
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    let plan = of_type(&events, "rewind_plan")[0];
    assert_eq!(
        (&plan["request"], &plan["requests_removed"], &plan["text"]),
        (&json!(1), &json!(2), &json!("one"))
    );
    assert_eq!(
        plan["files"],
        json!([{"path": "a.txt", "how": "put_back"}, {"path": "b.txt", "how": "brought_back"}])
    );
    assert_eq!(plan["left"][0]["path"], "c.txt");
    assert_eq!(of_type(&events, "files_put_back").len(), 2);
    assert_eq!(of_type(&events, "redone")[0]["requests"], 1);
    assert!(
        said(&events).iter().any(|s| s.contains("no rewind to take back")),
        "{events:?}"
    );
    assert_eq!(
        (file("a.txt").unwrap(), file("b.txt").unwrap()),
        ("0\n".into(), "0\n".into())
    );
    assert_eq!(file("c.txt").unwrap(), "new\nmine\n");
    let sent = seen.lock().unwrap()[0]["messages"].to_string();
    assert!(sent.contains("three") && !sent.contains("Done again"), "{sent}");
}

/// The project of a [`Place`] as a git repository with one commit.
fn with_git(place: &Place) {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(place.project())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.name", "Sam"]);
    git(&["config", "user.email", "sam@example.com"]);
    git(&["config", "commit.gpgsign", "false"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "Start", "--allow-empty"]);
}

fn said(events: &[Value]) -> Vec<String> {
    of_type(events, "notice")
        .iter()
        .filter_map(|n| n["message"].as_str().map(str::to_string))
        .collect()
}

#[test]
fn a_session_in_a_worktree_leaves_the_project_alone_and_is_carried_on_there() {
    let place = Place::new("worktree");
    std::fs::write(place.project().join("a.txt"), "one\n").unwrap();
    // The project's own settings hold in its worktrees, trust included.
    std::fs::create_dir_all(place.project().join(".betty")).unwrap();
    std::fs::write(
        place.project().join(".betty/settings.toml"),
        "[permissions]\nallow = [\"write(b.txt)\"]\n",
    )
    .unwrap();
    with_git(&place);
    let project = place.project().canonicalize().unwrap();
    place.user_settings(&format!(
        "trusted_projects = [{:?}]\n",
        place.project().display().to_string()
    ));
    let (url, seen) = fake_server(vec![
        Reply::Calls(vec![("write", json!({"path": "b.txt", "content": "bee\n"}))]),
        Reply::Calls(vec![("git", json!({"command": "add -A && commit -m 'Add b'"}))]),
        Reply::Says("Done."),
    ]);
    let (events, err, code) = place.ask(
        &url,
        &["--worktree=add-b", "--mode", "accept_edits"],
        &[request("add b.txt")],
    );
    assert_eq!(code, Some(0), "{err}");
    let ready = &of_type(&events, "ready")[0];
    assert_eq!(ready["worktree"]["branch"], "agent/add-b");
    assert_eq!(ready["worktree"]["of"], project.display().to_string());
    // Nobody was asked: the write is allowed by the project's rule, and the commit is on a branch of its own.
    assert!(of_type(&events, "approval_request").is_empty(), "{events:?}");
    assert!(
        of_type(&events, "tool_result").iter().all(|r| r["ok"] == true),
        "{events:?}"
    );
    assert!(!place.project().join("b.txt").exists());
    let system = seen.lock().unwrap()[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(system.contains("on a branch of its own, agent/add-b"), "{system}");
    assert!(
        said(&events).iter().any(|s| s.contains("betty worktree bring add-b")),
        "{:?}",
        said(&events)
    );

    // Carried on from the project's folder, it goes back to its worktree.
    let id = ready["session"].as_str().unwrap().to_string();
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![("read", json!({"path": "b.txt"}))]),
        Reply::Says("Still there."),
    ]);
    let (events, err, code) = place.ask(&url, &["--resume", &id], &[request("look at b.txt")]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(of_type(&events, "ready")[0]["worktree"]["name"], "add-b");
    assert!(
        of_type(&events, "tool_result")[0]["output"]
            .as_str()
            .unwrap()
            .contains("bee")
    );

    // The app's side: how it stands, and bringing it in.
    let app = |args: &[&str]| -> Value {
        let out = place.betty().args(args).output().unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)))
    };
    let list = app(&["worktree", "list", "--json"]);
    assert_eq!(list["worktrees"][0]["ahead"], 1, "{list}");
    assert_eq!(
        app(&["worktree", "bring", "add-b", "--json"])["brought"]["into"],
        "main"
    );
    assert_eq!(std::fs::read_to_string(place.project().join("b.txt")).unwrap(), "bee\n");
    assert_eq!(app(&["git", "state", "--json"])["state"]["uncommitted"], 0);
    let nothing = app(&["worktree", "bring", "add-b", "--json"]);
    assert!(
        nothing["error"]["why"].as_str().unwrap().contains("has all of it"),
        "{nothing}"
    );

    // Now that it was brought in, the worktree goes with the next session that ends in it.
    let (url, _) = fake_server(vec![Reply::Says("Bye.")]);
    let (events, _, _) = place.ask(&url, &["--resume", &id], &[request("thanks")]);
    assert!(
        said(&events).iter().any(|s| s.contains("was removed")),
        "{:?}",
        said(&events)
    );
    assert_eq!(app(&["worktree", "list", "--json"])["worktrees"], json!([]));
}

#[test]
fn git_commands_that_change_the_repository_ask_and_the_persons_rules_hold() {
    let place = Place::new("git-rules");
    with_git(&place);
    place.user_settings("[permissions]\ndeny = [\"bash(git push*)\"]\nallow = [\"git(switch *)\"]\n");
    let (url, _) = fake_server(vec![
        Reply::Calls(vec![("git", json!({"command": "status"}))]),
        Reply::Calls(vec![("git", json!({"command": "switch -c topic"}))]),
        Reply::Calls(vec![("git", json!({"command": "commit --allow-empty -m x"}))]),
        Reply::Calls(vec![("git", json!({"command": "commit --allow-empty -m y"}))]),
        Reply::Calls(vec![("git", json!({"command": "reset --hard HEAD~1"}))]),
        Reply::Calls(vec![("git", json!({"command": "push origin topic"}))]),
        Reply::Says("Done."),
    ]);
    let (events, err, code) = place.ask(
        &url,
        &["--no-log"],
        &[
            request("go"),
            json!({"type": "approval", "id": "call_3_0", "answer": "session"}),
            json!({"type": "approval", "id": "call_5_0", "answer": "no"}),
        ],
    );
    assert_eq!(code, Some(0), "{err}");
    let asked = of_type(&events, "approval_request");
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!(asked[0]["summary"], "run: git commit --allow-empty -m x");
    assert!(asked[0]["session"].as_str().unwrap().contains("`git commit`"));
    assert!(
        asked[1]["why"].as_str().unwrap().contains("throw away changes"),
        "{}",
        asked[1]
    );
    let ok: Vec<bool> = of_type(&events, "tool_result")
        .iter()
        .map(|r| r["ok"] == true)
        .collect();
    assert_eq!(ok, [true, true, true, true, false, false]);
    assert!(
        of_type(&events, "tool_result")[5]["output"]
            .as_str()
            .unwrap()
            .contains("git push*")
    );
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

/// `betty ask --jsonl` kept open: lines go in one at a time, and events are read as they come.
struct Live {
    child: std::process::Child,
    input: std::process::ChildStdin,
    lines: mpsc::Receiver<Value>,
    events: Vec<Value>,
}

/// How long a test waits for Betty's next event before it fails. Betty waits for as long as she has nothing to do, so
/// a test that waited for an event that never comes would wait with her for ever.
const PATIENCE: Duration = Duration::from_secs(60);

impl Live {
    fn start(place: &Place, url: &str) -> Live {
        let mut child = place
            .betty()
            .args(["ask", "--url", url, "--model", "m", "--jsonl", "--yes", "--no-sandbox"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines() {
                let _ = send.send(serde_json::from_str(&line.unwrap()).unwrap());
            }
        });
        Live {
            input: child.stdin.take().unwrap(),
            lines,
            child,
            events: Vec::new(),
        }
    }
    fn send(&mut self, line: Value) {
        writeln!(self.input, "{line}").unwrap();
    }
    fn until(&mut self, kind: &str) -> Value {
        while let Ok(v) = self.lines.recv_timeout(PATIENCE) {
            self.events.push(v.clone());
            if v["type"] == kind {
                return v;
            }
        }
        let _ = self.child.kill();
        panic!("no {kind} came: {:#?}", self.events);
    }
    fn end(mut self) -> Vec<Value> {
        drop(self.input);
        loop {
            match self.lines.recv_timeout(PATIENCE) {
                Ok(v) => self.events.push(v),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = self.child.kill();
                    panic!("Betty didn't end with her input: {:#?}", self.events);
                }
            }
        }
        self.child.wait().unwrap();
        self.events
    }
}

fn message(id: &str, text: &str) -> Value {
    json!({"type": "message", "id": id, "text": text})
}

#[test]
fn a_message_reaches_the_model_while_it_works() {
    let place = Place::new("message-mid-turn");
    let (url, seen) = fake_server(vec![
        Reply::Calls(vec![(
            "bash",
            json!({"command": "until [ -e go ]; do sleep 0.05; done; echo worked"}),
        )]),
        Reply::Says("Handed over."),
        Reply::Says("Blue it is."),
    ]);
    let mut live = Live::start(&place, &url);
    live.send(request("build it"));
    assert_eq!(live.until("ready")["takes_messages"], true);
    live.until("tool_call");
    // The command runs until there is a file called go, so this comes in the middle of it.
    live.send(message("8", "stop there and hand it over"));
    std::thread::sleep(std::time::Duration::from_millis(200));
    std::fs::write(place.project().join("go"), "").unwrap();
    let read = live.until("message_read");
    assert_eq!(
        (read["id"].as_str(), read["while_working"].as_bool()),
        (Some("8"), Some(true))
    );
    assert_eq!(live.until("turn_end")["steps"], 2);

    // With no turn running, messages start one: together, when there are several.
    live.send(message("9", "/make it blue"));
    let read = live.until("message_read");
    assert_eq!(
        (read["id"].as_str(), read["while_working"].as_bool()),
        (Some("9"), Some(false))
    );
    assert_eq!(live.until("turn_start")["text"], "/make it blue");
    live.until("turn_end");
    let events = live.end();
    assert_eq!(of_type(&events, "turn_start").len(), 2);
    assert!(of_type(&events, "error").is_empty(), "{events:#?}");

    let seen = seen.lock().unwrap();
    let second = seen[1]["messages"].as_array().unwrap();
    let result = second.last().unwrap();
    assert_eq!(result["role"], "tool");
    let text = result["content"].as_str().unwrap();
    assert!(
        text.contains("worked") && text.contains("stop there and hand it over"),
        "{text}"
    );
    // What the server had read is what it is sent again.
    let first = seen[0]["messages"].as_array().unwrap();
    assert_eq!(second[..first.len()], first[..]);
    // The model is told beforehand whose words those are. It would take them for the tool's otherwise, and ignore them.
    let system = first[0]["content"].as_str().unwrap();
    let mark = text.lines().find(|l| l.starts_with('<')).unwrap();
    assert!(system.contains(mark), "{mark} isn't explained in {system}");
}

#[cfg(unix)]
#[test]
fn a_session_told_to_end_does_so_while_its_input_is_open() {
    let place = Place::new("told-to-end");
    let mut child = place
        .betty()
        .args(["ask", "--url", "http://127.0.0.1:9/v1", "--model", "m", "--jsonl"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut events = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(events.any(|l| l.unwrap().contains("\"ready\"")));
    let told = Command::new("kill").arg(child.id().to_string()).status().unwrap();
    assert!(told.success());
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < PATIENCE, "it waits for more input");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn an_app_that_is_gone_ends_the_session_and_what_it_runs() {
    let place = Place::new("app-gone");
    let work = json!({"command": "while :; do echo step >> steps.txt; sleep 0.05; done", "timeout": 60});
    let (url, seen) = fake_server(vec![Reply::Calls(vec![("bash", work)]), Reply::Says("Done.")]);
    let mut child = place
        .betty()
        .args(["ask", "--url", &url, "--model", "m", "--jsonl", "--yes"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Its input stays open: over a lost connection nothing says that no more is coming.
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{}", request("work")).unwrap();
    let mut events = BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(events.any(|l| l.unwrap().contains("\"tool_call\"")));
    drop(events);

    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < PATIENCE, "it went on without its app");
        std::thread::sleep(Duration::from_millis(50));
    }
    let steps = || std::fs::read_to_string(place.project().join("steps.txt")).unwrap_or_default();
    let then = steps();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(steps(), then, "the command went on");
    assert_eq!(seen.lock().unwrap().len(), 1, "the model was asked again");
}

#[test]
fn in_the_terminal_nothing_is_said_of_messages_that_cannot_come() {
    let place = Place::new("no-messages");
    let (url, seen) = fake_server(vec![Reply::Says("Hello.")]);
    let out = place
        .betty()
        .args(["ask", "--url", &url, "--model", "m", "--yes", "--no-sandbox", "hello"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let seen = seen.lock().unwrap();
    let system = seen[0]["messages"][0]["content"].as_str().unwrap();
    assert!(!system.contains("message-while-you-work"), "{system}");
}

#[test]
fn messages_sent_just_before_input_ends_are_not_lost() {
    let place = Place::new("message-at-the-end");
    let (url, seen) = fake_server(vec![Reply::Says("One."), Reply::Says("Two.")]);
    let lines = [message("1", "first"), message("2", "second")];
    let (events, err, code) = place.ask(&url, &["--yes"], &lines);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(of_type(&events, "message_read").len(), 2, "{events:#?}");
    let all = serde_json::to_string(&*seen.lock().unwrap()).unwrap();
    assert!(all.contains("first") && all.contains("second"));
}

#[test]
fn a_message_that_came_during_a_failed_turn_goes_with_the_next_thing_sent() {
    let place = Place::new("message-and-an-error");
    let go = place.root.join("go");
    let (url, seen) = fake_server(vec![Reply::Refuses(go.clone()), Reply::Says("Going on.")]);
    let mut live = Live::start(&place, &url);
    live.send(request("build it"));
    // Betty looks for messages before each request to the model. Only once the server has this one can a message come
    // too late to be part of it.
    live.until("turn_start");
    let started = Instant::now();
    while seen.lock().unwrap().is_empty() {
        assert!(started.elapsed() < PATIENCE, "the model server was never asked");
        std::thread::sleep(Duration::from_millis(10));
    }
    live.send(message("1", "and in blue"));
    std::thread::sleep(std::time::Duration::from_millis(300));
    std::fs::write(&go, "").unwrap();
    assert_eq!(live.until("turn_end")["reason"], "error");
    // It starts no turn, which would only fail too.
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(seen.lock().unwrap().len(), 1);
    live.send(request("carry on"));
    assert_eq!(live.until("message_read")["id"], "1");
    assert_eq!(live.until("turn_end")["reason"], "done");
    let events = live.end();
    assert_eq!(of_type(&events, "turn_start").len(), 2);
    let all = seen.lock().unwrap()[1]["messages"].to_string();
    assert!(
        all.find("carry on").unwrap() < all.find("and in blue").unwrap(),
        "{all}"
    );
}
