//! The `python` and `serial` tools against the real thing: a `python3` interpreter (skipped, with a note, when there is
//! none) and a pseudo-terminal pair standing in for a serial port.

use betty_core::{Tool, ToolCtx, ToolOutput};
use betty_tools::{
    python::{Python, PythonTool},
    sandbox::{Sandbox, SandboxPolicy},
    serial::{Serial, SerialTool},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("betty-pyserial-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ctx(dir: &Path) -> ToolCtx {
    ToolCtx {
        cwd: dir.to_path_buf(),
        turn: 1,
        call_id: "c1".into(),
        ..ToolCtx::default()
    }
}

/// A `python` tool with the sandbox off, or None (and a note saying why) when there is no `python3` to test with.
fn python(dir: &Path) -> Option<(Arc<Python>, PythonTool)> {
    if betty_tools::sandbox::which("python3").is_none() {
        eprintln!("skipped: python3 isn't installed");
        return None;
    }
    let sandbox = Arc::new(Sandbox::new(SandboxPolicy::for_project(dir), None, false));
    let py = Arc::new(Python::new(sandbox));
    Some((py.clone(), PythonTool(py)))
}

async fn run(tool: &PythonTool, args: Value, ctx: &ToolCtx) -> ToolOutput {
    tool.call(&args, ctx).await
}

#[tokio::test]
async fn python_keeps_state_and_shows_a_final_expression() {
    let d = Dir::new("state");
    let Some((_py, tool)) = python(d.path()) else { return };
    let c = ctx(d.path());
    let out = run(&tool, json!({"code": "x = 40\nimport math"}), &c).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text, "(no output)");
    let out = run(&tool, json!({"code": "print('hello')\nx + 2"}), &c).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text, "hello\n42");
    // Definitions made in one call are there in the next, and `_` holds the last value.
    let out = run(&tool, json!({"code": "def twice(v):\n    return 2 * v"}), &c).await;
    assert!(!out.is_error, "{}", out.text);
    let out = run(&tool, json!({"code": "twice(_), math.floor(2.5)"}), &c).await;
    assert_eq!(out.text, "(84, 2)");
    // A final expression that is None shows nothing, as at an interactive prompt.
    let out = run(&tool, json!({"code": "None"}), &c).await;
    assert_eq!(out.text, "(no output)");
    // The working folder is the one the call gives.
    let out = run(&tool, json!({"code": "import os; os.getcwd()"}), &c).await;
    assert!(out.text.contains("betty-pyserial-state"), "{}", out.text);
}

#[tokio::test]
async fn python_reports_errors_and_keeps_going() {
    let d = Dir::new("errors");
    let Some((_py, tool)) = python(d.path()) else { return };
    let c = ctx(d.path());
    let out = run(&tool, json!({"code": "y = 1\nprint('before')\n1 / 0"}), &c).await;
    assert!(out.is_error);
    assert!(out.text.starts_with("before\n"), "{}", out.text);
    assert!(out.text.contains("ZeroDivisionError"), "{}", out.text);
    assert!(out.text.contains("<cell 1>"), "{}", out.text);
    // The driver's own frames are left out of the traceback.
    assert!(!out.text.contains("_repl"), "{}", out.text);
    let out = run(&tool, json!({"code": "def f(:\n    pass"}), &c).await;
    assert!(out.is_error);
    assert!(out.text.contains("SyntaxError"), "{}", out.text);
    // What ran before the error is kept.
    let out = run(&tool, json!({"code": "y"}), &c).await;
    assert!(!out.is_error);
    assert_eq!(out.text, "1");
    // SystemExit doesn't end the interpreter.
    let out = run(&tool, json!({"code": "import sys; sys.exit(3)"}), &c).await;
    assert!(out.is_error && out.text.contains("SystemExit"), "{}", out.text);
    let out = run(&tool, json!({"code": "y + 1"}), &c).await;
    assert_eq!(out.text, "2");
}

#[tokio::test]
async fn python_output_is_capped() {
    let d = Dir::new("cap");
    let Some((_py, tool)) = python(d.path()) else { return };
    let c = ToolCtx {
        max_output: 10_000,
        ..ctx(d.path())
    };
    let started = Instant::now();
    let code = "for i in range(200000):\n    print('line', i)\nraise ValueError('the end')";
    let out = run(&tool, json!({"code": code}), &c).await;
    assert!(out.is_error);
    assert!(out.text.starts_with("line 0\n"), "{}", &out.text[..100]);
    assert!(out.text.contains("characters cut"), "the middle should be cut");
    assert!(out.text.trim_end().ends_with("ValueError: the end"), "{}", out.text);
    assert!(out.text.chars().count() <= 10_000, "{}", out.text.chars().count());
    // A long value is clipped by the driver too.
    let out = run(&tool, json!({"code": "'x' * 100000"}), &c).await;
    assert!(out.text.contains("characters cut"));
    assert!(out.text.len() < 12_000);
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[tokio::test]
async fn python_recovers_from_a_time_limit() {
    let d = Dir::new("timeout");
    let Some((_py, tool)) = python(d.path()) else { return };
    let c = ctx(d.path());
    run(&tool, json!({"code": "kept = 'yes'"}), &c).await;
    let started = Instant::now();
    let out = run(
        &tool,
        json!({"code": "print('looping')\nwhile True: pass", "timeout": 2}),
        &c,
    )
    .await;
    let took = started.elapsed();
    assert!(out.is_error);
    assert!(out.text.contains("Stopped after 2 seconds"), "{}", out.text);
    assert!(out.text.contains("KeyboardInterrupt"), "{}", out.text);
    assert!(out.text.contains("looping"), "{}", out.text);
    assert!(out.text.contains("<cell"), "{}", out.text);
    assert!(!out.text.contains("on_interrupt"), "{}", out.text);
    assert!(took < Duration::from_secs(6), "took {took:?}");
    // Interrupted, not killed: the variables are still there.
    let out = run(&tool, json!({"code": "kept"}), &c).await;
    assert_eq!(out.text, "'yes'");

    // Code that ignores the interrupt is killed, and the next call starts afresh and says so.
    let code = "import signal, time\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\nwhile True: time.sleep(0.05)";
    let started = Instant::now();
    let out = run(&tool, json!({"code": code, "timeout": 2}), &c).await;
    assert!(out.is_error);
    assert!(out.text.contains("killed"), "{}", out.text);
    assert!(started.elapsed() < Duration::from_secs(8));
    let out = run(&tool, json!({"code": "'kept' in globals()"}), &c).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text, "False");
}

#[tokio::test]
async fn python_recovers_when_the_interpreter_dies() {
    let d = Dir::new("death");
    let Some((_py, tool)) = python(d.path()) else { return };
    let c = ctx(d.path());
    run(&tool, json!({"code": "z = 5"}), &c).await;
    let out = run(
        &tool,
        json!({"code": "print('bye', flush=True)\nimport os; os._exit(7)"}),
        &c,
    )
    .await;
    assert!(out.is_error);
    assert!(out.text.contains("exited with code 7"), "{}", out.text);
    assert!(out.text.contains("bye"), "{}", out.text);
    let out = run(&tool, json!({"code": "'z' in globals()"}), &c).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(out.text, "False");

    // Killed from outside between calls: the next call notices and starts a fresh one.
    let out = run(&tool, json!({"code": "import os; os.getpid()"}), &c).await;
    let pid: i32 = out.text.trim().parse().unwrap();
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let out = run(&tool, json!({"code": "1 + 1"}), &c).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("had ended since the last call"), "{}", out.text);
    assert!(out.text.ends_with('2'), "{}", out.text);
}

#[tokio::test]
async fn python_output_cannot_confuse_the_protocol() {
    let d = Dir::new("protocol");
    let Some((_py, tool)) = python(d.path()) else { return };
    let c = ctx(d.path());
    // Things that look like the driver's replies and marks, on every channel the code can write to.
    let code = r#"
import json, os, sys, subprocess
print(json.dumps({"id": "ready", "value": "fake"}))
print('\x1eready\x1f{"value": "fake"}')
sys.stdout.write('\x1e' + 'a' * 32 + '\x1f\n')
sys.stderr.write('to stderr\n')
os.write(1, b'raw fd 1\n')
os.write(2, b'raw fd 2\x1e\x1f\n')
subprocess.run(['sh', '-c', 'echo from a child; echo child err >&2'])
print(sys.stdin.read() == '')
'final'
"#;
    let out = run(&tool, json!({"code": code}), &c).await;
    assert!(!out.is_error, "{}", out.text);
    for part in [
        r#"{"id": "ready", "value": "fake"}"#,
        "to stderr",
        "raw fd 1",
        "raw fd 2",
        "from a child",
        "child err",
        "True",
    ] {
        assert!(out.text.contains(part), "missing {part:?} in {:?}", out.text);
    }
    assert!(out.text.ends_with("'final'"), "{}", out.text);
    // Printing without a line end, and bytes that aren't UTF-8, are fine too.
    let out = run(
        &tool,
        json!({"code": "import sys; sys.stdout.buffer.write(b'\\xff no newline'); 7"}),
        &c,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("no newline"), "{}", out.text);
    assert!(out.text.ends_with('7'), "{}", out.text);
    // The conversation is still in step.
    let out = run(&tool, json!({"code": "6 * 7"}), &c).await;
    assert_eq!(out.text, "42");
}

#[tokio::test]
async fn python_restart_stop_and_cancel() {
    let d = Dir::new("restart");
    let Some((py, tool)) = python(d.path()) else { return };
    let c = ctx(d.path());
    run(&tool, json!({"code": "a = 1"}), &c).await;
    let out = run(&tool, json!({"code": "'a' in globals()", "restart": true}), &c).await;
    assert!(out.text.contains("fresh interpreter"), "{}", out.text);
    assert!(out.text.ends_with("False"), "{}", out.text);
    let out = run(&tool, json!({"restart": true}), &c).await;
    assert!(!out.is_error, "{}", out.text);

    // A call that is cancelled leaves its code running; the next call interrupts it and keeps the state.
    run(&tool, json!({"code": "b = 2"}), &c).await;
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        run(&tool, json!({"code": "import time\ntime.sleep(30)"}), &c),
    )
    .await;
    assert!(cancelled.is_err());
    let out = run(&tool, json!({"code": "b"}), &c).await;
    assert!(out.text.contains("was interrupted"), "{}", out.text);
    assert!(out.text.ends_with('2'), "{}", out.text);

    // Stopping ends the interpreter; the next call starts a fresh one.
    py.stop();
    py.stop();
    let out = run(&tool, json!({"code": "'b' in globals()"}), &c).await;
    assert!(out.text.ends_with("False"), "{}", out.text);
}

#[tokio::test]
async fn python_says_when_it_isnt_installed() {
    let d = Dir::new("missing");
    let sandbox = Arc::new(Sandbox::new(SandboxPolicy::for_project(d.path()), None, false));
    let tool = PythonTool(Arc::new(Python::with_program(sandbox, "python3-that-isnt-there")));
    let out = run(&tool, json!({"code": "1"}), &ctx(d.path())).await;
    assert!(out.is_error);
    assert!(out.text.contains("isn't installed"), "{}", out.text);
}

#[test]
fn python_and_serial_specs() {
    let d = Dir::new("specs");
    let sandbox = Arc::new(Sandbox::new(SandboxPolicy::for_project(d.path()), None, false));
    let py = PythonTool(Arc::new(Python::new(sandbox)));
    assert_eq!(py.spec().name, "python");
    assert!(py.changes_things());
    assert_eq!(py.kind(), betty_core::ToolKind::Execute);
    assert_eq!(py.subject(&json!({"code": "1"})), None);
    let serial = SerialTool(Arc::new(Serial::new(Some(d.path().to_path_buf()))));
    assert_eq!(serial.spec().name, "serial");
    assert!(serial.changes_things());
    assert_eq!(serial.kind(), betty_core::ToolKind::Other);
    assert_eq!(
        serial.subject(&json!({"action": "read", "port": "ttyUSB0"})).as_deref(),
        Some("/dev/ttyUSB0")
    );
}

#[cfg(target_os = "linux")]
mod serial_with_a_pty {
    use super::*;
    use nix::{
        fcntl::{FcntlArg, OFlag, fcntl},
        poll::{PollFd, PollFlags, PollTimeout, poll},
        pty::openpty,
    };
    use std::{
        io::{Read, Write},
        os::fd::{AsFd, AsRawFd, OwnedFd},
    };

    /// A pseudo-terminal pair: the test plays the device on the controlling side, the tool opens the other side.
    struct Pty {
        master: std::fs::File,
        /// Kept open, so the port doesn't hang up between the tool's calls.
        _slave: OwnedFd,
        path: String,
    }

    fn pty() -> Pty {
        let p = openpty(None, None).unwrap();
        let path = std::fs::read_link(format!("/proc/self/fd/{}", p.slave.as_raw_fd()))
            .unwrap()
            .display()
            .to_string();
        fcntl(p.master.as_fd(), FcntlArg::F_SETFL(OFlag::O_NONBLOCK)).unwrap();
        Pty {
            master: std::fs::File::from(p.master),
            _slave: p.slave,
            path,
        }
    }

    impl Pty {
        /// What the tool sent, waiting up to two seconds for at least `want` bytes.
        fn received(&mut self, want: usize) -> Vec<u8> {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while got.len() < want && Instant::now() < deadline {
                let mut fds = [PollFd::new(self.master.as_fd(), PollFlags::POLLIN)];
                let _ = poll(&mut fds, PollTimeout::from(100u16));
                match self.master.read(&mut buf) {
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("reading the pty failed: {e}"),
                }
            }
            got
        }
    }

    async fn serial(tool: &SerialTool, args: Value) -> ToolOutput {
        tool.call(&args, &ToolCtx::default()).await
    }

    /// A serial tool that also opens pseudo-terminals, which stand in for ports here.
    fn pty_tool(log_dir: &Path) -> SerialTool {
        SerialTool(Arc::new(
            Serial::new(Some(log_dir.to_path_buf())).allowing_any_terminal(),
        ))
    }

    #[tokio::test]
    async fn serial_opens_sends_reads_and_logs() {
        let d = Dir::new("serial");
        let mut dev = pty();
        let tool = pty_tool(d.path());

        let out = serial(&tool, json!({"action": "list"})).await;
        assert!(!out.is_error, "{}", out.text);

        let out = serial(&tool, json!({"action": "open", "port": dev.path, "baud": 9600})).await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("9600 baud"), "{}", out.text);
        // The log is named by its file alone: its folder's path isn't shown to the model.
        assert!(out.text.contains("logged to pts_"), "{}", out.text);
        assert!(!out.text.contains(&d.path().display().to_string()), "{}", out.text);
        let again = serial(&tool, json!({"action": "open", "port": dev.path, "baud": 9600})).await;
        assert!(again.text.contains("already open"), "{}", again.text);
        // Asking for a speed that doesn't exist leaves the open port as it was.
        let bad = serial(&tool, json!({"action": "open", "port": dev.path, "baud": 12345})).await;
        assert!(bad.is_error && bad.text.contains("standard speed"), "{}", bad.text);
        let again = serial(&tool, json!({"action": "open", "port": dev.path, "baud": 9600})).await;
        assert!(again.text.contains("already open at 9600"), "{}", again.text);

        // Sending: text with a line ending; the port is raw, so the bytes arrive exactly as sent.
        let out = serial(
            &tool,
            json!({"action": "send", "port": dev.path, "data": "AT+GMR", "newline": "\r\n"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("Sent 8 bytes"), "{}", out.text);
        assert_eq!(dev.received(8), b"AT+GMR\r\n");

        // Reading: text with control bytes escaped and `\r\n` shown as a line break.
        dev.master.write_all(b"OK v1.2\r\n\x07\x00ready\r\n").unwrap();
        let out = serial(&tool, json!({"action": "read", "port": dev.path, "wait_ms": 1000})).await;
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("Received 18 bytes"), "{}", out.text);
        assert!(out.text.contains("OK v1.2\n\\x07\\x00ready\n"), "{}", out.text);

        // Nothing waiting: the read says so after its wait.
        let started = Instant::now();
        let out = serial(&tool, json!({"action": "read", "port": dev.path, "wait_ms": 200})).await;
        assert!(out.text.contains("Nothing received"), "{}", out.text);
        assert!(started.elapsed() >= Duration::from_millis(190));

        // Hex both ways, and a send that waits for the reply.
        let reply = std::thread::spawn({
            let mut master = dev.master.try_clone().unwrap();
            move || {
                std::thread::sleep(Duration::from_millis(150));
                master.write_all(&[0xde, 0xad, 0xbe, 0xef]).unwrap();
            }
        });
        let out = serial(
            &tool,
            json!({"action": "send", "port": dev.path, "data": "01 02 ff", "hex": true, "wait_ms": 1000}),
        )
        .await;
        reply.join().unwrap();
        assert!(!out.is_error, "{}", out.text);
        assert!(out.text.contains("Sent 3 bytes"), "{}", out.text);
        assert!(out.text.contains("de ad be ef"), "{}", out.text);
        assert_eq!(dev.received(3), [0x01, 0x02, 0xff]);

        // max_bytes limits one read; the rest waits for the next.
        dev.master.write_all(b"0123456789").unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let out = serial(&tool, json!({"action": "read", "port": dev.path, "max_bytes": 4})).await;
        assert!(out.text.contains("Received 4 bytes (the limit"), "{}", out.text);
        assert!(out.text.ends_with("0123"), "{}", out.text);
        let out = serial(&tool, json!({"action": "read", "port": dev.path})).await;
        assert!(out.text.ends_with("456789"), "{}", out.text);

        let out = serial(&tool, json!({"action": "close", "port": dev.path})).await;
        assert!(out.text.contains("Closed"), "{}", out.text);
        let out = serial(&tool, json!({"action": "close", "port": dev.path})).await;
        assert!(out.text.contains("wasn't open"), "{}", out.text);

        // The log has every byte, with times and directions, and anything unprintable escaped.
        let logs: Vec<_> = std::fs::read_dir(d.path()).unwrap().flatten().collect();
        assert_eq!(logs.len(), 1, "one log for one port in one session");
        let log = std::fs::read_to_string(logs[0].path()).unwrap();
        assert!(logs[0].file_name().to_string_lossy().starts_with("pts_"), "{log}");
        let lines: Vec<&str> = log.lines().collect();
        assert!(lines.iter().any(|l| l.contains(" # opened ")), "{log}");
        assert!(lines.iter().any(|l| l.ends_with(" > AT+GMR\\r\\n")), "{log}");
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with(" < OK v1.2\\r\\n\\x07\\x00ready\\r\\n")),
            "{log}"
        );
        assert!(lines.iter().any(|l| l.ends_with(" > \\x01\\x02\\xff")), "{log}");
        assert!(lines.iter().any(|l| l.ends_with(" < \\xde\\xad\\xbe\\xef")), "{log}");
        assert!(lines.iter().any(|l| l.ends_with(" # closed")), "{log}");
        // Each line starts with a UTC time stamp.
        assert!(
            lines
                .iter()
                .all(|l| l.len() > 25 && &l[10..11] == "T" && &l[23..24] == "Z"),
            "{log}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = logs[0].metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "the log is the owner's alone");
        }
    }

    #[tokio::test]
    async fn serial_refuses_what_it_should() {
        let d = Dir::new("serial-errors");
        let dev = pty();
        let tool = pty_tool(d.path());
        let out = serial(&tool, json!({"action": "open", "port": "/dev/ttyUSB-not-there"})).await;
        assert!(out.is_error && out.text.contains("There is no"), "{}", out.text);
        let out = serial(&tool, json!({"action": "open", "port": dev.path, "baud": 12345})).await;
        assert!(out.is_error && out.text.contains("standard speed"), "{}", out.text);
        let out = serial(&tool, json!({"action": "open", "port": d.path().display().to_string()})).await;
        assert!(out.is_error, "{}", out.text);
        let out = serial(
            &tool,
            json!({"action": "send", "port": dev.path, "data": "zz", "hex": true}),
        )
        .await;
        assert!(out.is_error && out.text.contains("isn't hex"), "{}", out.text);
        let out = serial(&tool, json!({"action": "send", "port": dev.path})).await;
        assert!(out.is_error, "{}", out.text);
        let out = serial(&tool, json!({"action": "dance", "port": dev.path})).await;
        assert!(out.is_error && out.text.contains("no action"), "{}", out.text);
        let out = serial(&tool, json!({"action": "read"})).await;
        assert!(out.is_error && out.text.contains("Give the port"), "{}", out.text);

        // A second session can't open a port this one has open (the lock).
        let first = serial(&tool, json!({"action": "open", "port": dev.path})).await;
        assert!(!first.is_error, "{}", first.text);
        let other = pty_tool(d.path());
        let out = serial(&other, json!({"action": "open", "port": dev.path})).await;
        assert!(out.is_error && out.text.contains("in use"), "{}", out.text);
        // Once the first session ends, it can.
        tool.0.close_all();
        let out = serial(&other, json!({"action": "open", "port": dev.path})).await;
        assert!(!out.is_error, "{}", out.text);
    }

    /// Without the tests' allowance, only serial hardware is opened: never a pseudo-terminal, the person's own
    /// terminal, the console or a device that isn't a terminal, and the refusal comes before anything is opened.
    #[tokio::test]
    async fn serial_opens_only_serial_devices() {
        let d = Dir::new("serial-only");
        let mut dev = pty();
        let tool = SerialTool(Arc::new(Serial::new(Some(d.path().to_path_buf()))));
        for port in [
            dev.path.as_str(),
            "/dev/tty",
            "/dev/console",
            "/dev/ptmx",
            "/dev/null",
            "/dev/zero",
        ] {
            if !Path::new(port).exists() {
                continue;
            }
            for action in ["open", "read", "send"] {
                let out = serial(&tool, json!({"action": action, "port": port, "data": "x"})).await;
                assert!(
                    out.is_error && out.text.contains("isn't a serial port"),
                    "{port}: {}",
                    out.text
                );
            }
        }
        // Nothing reached the pseudo-terminal, and no log was started.
        assert!(dev.received(1).is_empty());
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
        // Its far end, opened, would have been put in raw mode; it is still a cooked terminal.
        let tio = nix::sys::termios::tcgetattr(dev._slave.as_fd()).unwrap();
        assert!(tio.local_flags.contains(nix::sys::termios::LocalFlags::ICANON));
    }
}
