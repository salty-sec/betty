//! The sandbox on this machine, through Betty's own helper (the `betty` program cargo built next to these tests, or
//! the one `BETTY_BIN` names). Each test is skipped, saying so, where there is no `betty` program or the sandbox
//! can't fully start (CI runners may not allow the namespaces it needs).

#![cfg(target_os = "linux")]

use betty_core::{NoOneToAsk, ToolCtx};
use betty_tools::{
    ToolboxOptions,
    permissions::Mode,
    sandbox::{Sandbox, SandboxPolicy, Status},
    talk::{PlanAnswer, PlanReviewer},
    toolbox,
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("betty-sandbox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d.canonicalize().unwrap())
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

/// The `betty` program: `BETTY_BIN`, or the one in the folder above this test's own (`target/debug/betty`).
fn betty() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BETTY_BIN") {
        return Some(PathBuf::from(p));
    }
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.parent()?.join("betty");
    p.is_file().then_some(p)
}

/// A sandbox for `project` that fully works, or None (and the test is skipped) where there is none here.
async fn sandbox(project: &Path) -> Option<Sandbox> {
    let Some(helper) = betty() else {
        eprintln!("skipped: no betty program was built next to the tests");
        return None;
    };
    let sb = Sandbox::new(SandboxPolicy::for_project(project), Some(helper), true);
    match sb.start().await {
        Status::Ready { how } if how.starts_with("Betty's own sandbox") => Some(sb),
        other => {
            eprintln!("skipped: Betty's own sandbox doesn't fully work here: {other:?}");
            None
        }
    }
}

/// Run a script inside the sandbox; returns its exit code and output.
async fn run(sb: &Sandbox, cwd: &Path, script: &str, env: &[(&str, &str)]) -> (i32, String) {
    let mut c = sb.command(script, cwd);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.stdin(Stdio::null()).output().await.unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap_or(-1), text)
}

#[tokio::test]
async fn git_betty_and_claude_folders_are_read_only_and_the_rest_of_the_project_is_not() {
    let d = Dir::new("protected");
    for p in [".git/hooks", ".betty", ".claude", "vendor/lib/.git", "src"] {
        std::fs::create_dir_all(d.path().join(p)).unwrap();
    }
    std::fs::write(d.path().join(".git/config"), "[core]\n").unwrap();
    let Some(sb) = sandbox(d.path()).await else { return };
    let (code, out) = run(
        &sb,
        d.path(),
        "echo x > src/new.rs && echo wrote-src; \
         echo x > .git/hooks/pre-commit && echo HOOK; \
         echo '[core] fsmonitor = x' >> .git/config && echo CONFIG; \
         echo x > .betty/settings.toml && echo BETTY; \
         echo x > .claude/settings.json && echo CLAUDE; \
         echo x > vendor/lib/.git/config && echo NESTED; \
         mv .git moved && echo MOVED; \
         echo x > new-top-level-file && echo wrote-top",
        &[],
    )
    .await;
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("wrote-src") && out.contains("wrote-top"), "{out}");
    for planted in ["HOOK", "CONFIG", "BETTY", "CLAUDE", "NESTED", "MOVED"] {
        assert!(!out.contains(planted), "{planted}: {out}");
    }
    assert!(!d.path().join(".git/hooks/pre-commit").exists());
    assert_eq!(
        std::fs::read_to_string(d.path().join(".git/config")).unwrap(),
        "[core]\n"
    );
    assert!(d.path().join("src/new.rs").exists());
}

#[tokio::test]
async fn the_sockets_of_the_session_are_hidden_and_their_variables_cleared() {
    let d = Dir::new("sockets");
    let run_dir = d.path().join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let project = d.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let _bus = std::os::unix::net::UnixListener::bind(run_dir.join("bus")).unwrap();
    // An ssh-agent's socket somewhere the command may write (the temporary folder).
    let agent_path = d.path().join("agent.sock");
    let _agent = std::os::unix::net::UnixListener::bind(&agent_path).unwrap();
    let Some(sb) = sandbox(&project).await else { return };
    let agent = agent_path.display().to_string();
    let runtime = run_dir.display().to_string();
    let (_, out) = run(
        &sb,
        &project,
        &format!(
            "ls -A {runtime}; echo end-of-list; [ -S {agent} ] && echo AGENT-SOCKET; [ -c {agent} ] && echo agent-hidden; \
             echo \"auth=${{SSH_AUTH_SOCK:-unset}} bus=${{DBUS_SESSION_BUS_ADDRESS:-unset}} display=${{DISPLAY:-unset}}\""
        ),
        &[
            ("XDG_RUNTIME_DIR", runtime.as_str()),
            ("SSH_AUTH_SOCK", agent.as_str()),
            ("DBUS_SESSION_BUS_ADDRESS", &format!("unix:path={runtime}/bus")),
            ("DISPLAY", ":0"),
        ],
    )
    .await;
    assert!(out.starts_with("end-of-list"), "{out}");
    assert!(out.contains("agent-hidden") && !out.contains("AGENT-SOCKET"), "{out}");
    assert!(out.contains("auth=unset bus=unset display=unset"), "{out}");
}

#[tokio::test]
async fn what_a_command_starts_ends_with_it_and_its_exit_code_and_input_come_through() {
    let d = Dir::new("pid");
    let Some(sb) = sandbox(d.path()).await else { return };
    // Something that leaves its session and keeps writing: it must end when the command does.
    let (code, out) = run(
        &sb,
        d.path(),
        "setsid sh -c 'while :; do echo x >> ticks; sleep 0.05; done' & sleep 0.3; exit 7",
        &[],
    )
    .await;
    assert_eq!(code, 7, "{out}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let size = std::fs::metadata(d.path().join("ticks")).unwrap().len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(std::fs::metadata(d.path().join("ticks")).unwrap().len(), size);

    let mut c = sb.command("read line; echo \"got $line\"; exit 3", d.path());
    c.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = c.spawn().unwrap();
    use tokio::io::AsyncWriteExt;
    child.stdin.take().unwrap().write_all(b"hello\n").await.unwrap();
    let out = child.wait_with_output().await.unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "got hello\n");

    let (code, _) = run(&sb, d.path(), "kill -TERM $$", &[]).await;
    assert_eq!(code, 128 + 15);
}

#[tokio::test]
async fn refused_system_calls_and_the_network_are_refused() {
    let d = Dir::new("calls");
    let Some(sb) = sandbox(d.path()).await else { return };
    let (_, out) = run(
        &sb,
        d.path(),
        "unshare -U true 2>/dev/null && echo NEW-USER-NAMESPACE; \
         (exec 3<>/dev/tcp/127.0.0.1/1) 2>&1 | grep -qi 'not permitted' && echo no-network; \
         [ -e /dev/tty ] && (exec 3</dev/tty) 2>/dev/null && echo HAS-TERMINAL; echo done",
        &[],
    )
    .await;
    assert!(!out.contains("NEW-USER-NAMESPACE"), "{out}");
    assert!(out.contains("no-network"), "{out}");
    assert!(!out.contains("HAS-TERMINAL"), "{out}");
    assert!(out.contains("done"), "{out}");
}

struct Plan;
impl PlanReviewer for Plan {
    fn review<'a>(&'a self, _plan: &'a str) -> betty_core::BoxFuture<'a, PlanAnswer> {
        Box::pin(async { PlanAnswer::Go(Mode::Default) })
    }
}

#[tokio::test]
async fn a_background_command_and_everything_it_started_stop_when_asked() {
    let d = Dir::new("job");
    if sandbox(d.path()).await.is_none() {
        return;
    }
    let k = toolbox(ToolboxOptions {
        project: d.path().to_path_buf(),
        sandbox: SandboxPolicy::for_project(d.path()),
        sandbox_enabled: true,
        helper: betty(),
        mode: Mode::Default,
        questioner: Arc::new(NoOneToAsk),
        plan_reviewer: Arc::new(Plan),
        skill_folders: vec![],
    });
    assert!(matches!(k.sandbox.start().await, Status::Ready { .. }));
    let c = ToolCtx {
        cwd: d.path().to_path_buf(),
        turn: 1,
        call_id: "c1".into(),
        ..ToolCtx::default()
    };
    let bash = k.tools.iter().find(|t| t.spec().name == "bash").unwrap();
    let stop = k.tools.iter().find(|t| t.spec().name == "bash_stop").unwrap();
    let started = bash
        .call(
            &json!({"command": "setsid sh -c 'while :; do echo x >> ticks; sleep 0.05; done' & \
                     while :; do echo y >> ticks2; sleep 0.05; done", "background": true}),
            &c,
        )
        .await;
    assert!(started.text.contains("job1"), "{}", started.text);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let stopped = stop.call(&json!({"id": "job1"}), &c).await;
    assert!(stopped.text.contains("Stopped job1"), "{}", stopped.text);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let sizes = || ["ticks", "ticks2"].map(|f| std::fs::metadata(d.path().join(f)).map(|m| m.len()).unwrap_or(0));
    let before = sizes();
    assert!(before.iter().all(|s| *s > 0), "{before:?}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(sizes(), before);
}

#[tokio::test]
async fn starting_in_full_access_and_leaving_it_finds_the_sandbox_working() {
    let d = Dir::new("full");
    let Some(helper) = betty() else {
        eprintln!("skipped: no betty program was built next to the tests");
        return;
    };
    let k = toolbox(ToolboxOptions {
        project: d.path().to_path_buf(),
        sandbox: SandboxPolicy::for_project(d.path()),
        sandbox_enabled: true,
        helper: Some(helper),
        mode: Mode::FullAccess,
        questioner: Arc::new(NoOneToAsk),
        plan_reviewer: Arc::new(Plan),
        skill_folders: vec![],
    });
    assert_eq!(k.sandbox.start().await, Status::Off);
    k.mode.set(Mode::Default);
    match k.sandbox.status() {
        Status::Ready { .. } => assert!(k.sandbox.active()),
        Status::Unavailable { .. } => assert!(!k.sandbox.active()),
        other => panic!("the sandbox wasn't checked: {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bubblewrap_takes_over_with_the_same_protections_and_filter_when_the_helper_cannot() {
    use std::os::unix::fs::PermissionsExt;
    let d = Dir::new("bwrap");
    let (Some(betty), Some(_)) = (betty(), betty_tools::sandbox::which("bwrap")) else {
        eprintln!("skipped: no betty program, or no bubblewrap");
        return;
    };
    let project = d.path().join("project");
    std::fs::create_dir_all(project.join(".git/hooks")).unwrap();
    // A stand-in for the helper whose first stage always fails, as on a kernel without Landlock, but which still
    // installs the seccomp filter inside bubblewrap.
    let fake = d.path().join("helper");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\n[ \"$2\" = --filter-only ] && exec {} \"$@\"\necho 'no Landlock here' >&2\nexit 125\n",
            betty.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sb = Sandbox::new(SandboxPolicy::for_project(&project), Some(fake), true);
    match sb.start().await {
        Status::Ready { how } if how.starts_with("bubblewrap") => {
            assert!(how.contains("with the system-call filter"), "{how}");
        }
        other => {
            eprintln!("skipped: bubblewrap can't start here: {other:?}");
            return;
        }
    }
    let (code, out) = run(
        &sb,
        &project,
        "echo x > .git/hooks/pre-commit && echo HOOK; echo x > ok && echo wrote; \
         unshare -U true 2>/dev/null && echo NEW-USER-NAMESPACE; \
         (exec 3<>/dev/tcp/127.0.0.1/1) 2>/dev/null || echo no-network; \
         [ -e /dev/tty ] && (exec 3</dev/tty) 2>/dev/null && echo HAS-TERMINAL; \
         echo \"auth=${SSH_AUTH_SOCK:-unset}\"; exit 4",
        &[("SSH_AUTH_SOCK", "/nowhere")],
    )
    .await;
    assert_eq!(code, 4, "{out}");
    assert!(out.contains("wrote") && out.contains("no-network"), "{out}");
    for bad in ["HOOK", "NEW-USER-NAMESPACE", "HAS-TERMINAL"] {
        assert!(!out.contains(bad), "{bad}: {out}");
    }
    assert!(out.contains("auth=unset"), "{out}");
}

#[cfg(unix)]
#[tokio::test]
async fn without_namespaces_commands_ask_but_still_run_inside_landlock() {
    use std::os::unix::fs::PermissionsExt;
    let d = Dir::new("no-namespaces");
    let Some(betty) = betty() else {
        eprintln!("skipped: no betty program was built next to the tests");
        return;
    };
    if sandbox(d.path()).await.is_none() {
        return;
    }
    let project = d.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    // A stand-in for the helper that runs it under the helper's own seccomp filter, which refuses new user
    // namespaces: as on a system that doesn't allow them.
    let fake = d.path().join("helper");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\n[ -n \"$BETTY_SANDBOX_REPORT\" ] && r='env BETTY_SANDBOX_REPORT=1'\n\
             exec {0} sandbox-exec --filter-only -- $r {0} \"$@\"\n",
            betty.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Without bubblewrap on the PATH, so that it can't take over.
    let sb = Sandbox::new(SandboxPolicy::for_project(&project), Some(fake), true);
    let status = sb.start().await;
    if matches!(&status, Status::Ready { how } if how.starts_with("bubblewrap")) {
        eprintln!("skipped: bubblewrap took over");
        return;
    }
    let Status::Unavailable { why } = status else {
        panic!("{status:?}");
    };
    assert!(why.contains("only partly") && why.contains(".git"), "{why}");
    assert!(!sb.active());
    // Outside every folder the command may write (the temporary folder is one of them).
    let outside = PathBuf::from(format!("/var/tmp/betty-sandbox-outside-{}", std::process::id()));
    let (_, out) = run(
        &sb,
        &project,
        &format!(
            "echo x > inside && echo wrote-inside; echo x > {} && echo WROTE-OUTSIDE",
            outside.display()
        ),
        &[],
    )
    .await;
    assert!(out.contains("wrote-inside") && !out.contains("WROTE-OUTSIDE"), "{out}");
    assert!(!outside.exists());
}

/// Python inside the sandbox reports the process id it has in the sandbox's own namespace, so a time limit has to
/// reach it through the helper: the code is interrupted and the interpreter's state is kept.
#[tokio::test]
async fn python_in_the_sandbox_is_interrupted_and_keeps_its_state() {
    use betty_core::Tool;
    use betty_tools::python::{Python, PythonTool};
    let dir = Dir::new("python-interrupt");
    let Some(sb) = sandbox(dir.path()).await else {
        return;
    };
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipped: python3 isn't installed");
        return;
    }
    let py = Arc::new(Python::new(Arc::new(sb)));
    let tool = PythonTool(py.clone());
    let ctx = ToolCtx {
        cwd: dir.path().to_path_buf(),
        timeout: Duration::from_secs(60),
        ..ToolCtx::default()
    };
    let out = tool.call(&json!({"code": "x = 41"}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    let out = tool
        .call(&json!({"code": "while True: pass", "timeout": 2}), &ctx)
        .await;
    assert!(out.is_error, "{}", out.text);
    assert!(
        out.text.contains("KeyboardInterrupt") || out.text.contains("interrupt"),
        "{}",
        out.text
    );
    let out = tool.call(&json!({"code": "x + 1"}), &ctx).await;
    assert!(
        out.text.contains("42"),
        "the state should survive the interrupt: {}",
        out.text
    );
    py.stop();
}
