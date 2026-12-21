//! The page tools against a stand-in browser (`fake_browser.py`), which speaks enough of the DevTools protocol to
//! test what doesn't need a real one: starting the browser with its pipes, the tool calls' flow and reports, a
//! separate tab for page checks, starting again after the browser dies, and that stopping leaves nothing behind (no
//! process, no temporary profile). Skipped when python3 isn't installed.

#![cfg(unix)]

use betty_core::{ToolCtx, ToolOutput};
use betty_page::{PageConfig, Pages};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const FAKE: &str = include_str!("fake_browser.py");

struct Setup {
    pages: Arc<Pages>,
    project: PathBuf,
    notes: PathBuf,
    /// Every method the stand-in was sent, one per line.
    calls: PathBuf,
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "page-fake-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A project with a page in it, the stand-in browser, and the page tools set up to use it. None (with a note) when
/// python3 isn't installed.
fn setup(name: &str) -> Option<Setup> {
    setup_with(name, false)
}

fn setup_with(name: &str, allow_external: bool) -> Option<Setup> {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        eprintln!("skipped: python3 isn't installed, so the stand-in browser can't run");
        return None;
    }
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir(name);
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("index.html"), "<button>Save</button>").unwrap();
    std::fs::write(project.join("broken.html"), "<script src=missing.js></script>").unwrap();
    std::fs::write(
        project.join("leave.html"),
        "<script>location = 'file:///etc/hostname'</script>",
    )
    .unwrap();
    let browser = dir.join("fake-browser");
    std::fs::write(&browser, FAKE).unwrap();
    std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o755)).unwrap();
    let notes = dir.join("notes.json");
    let mut config = PageConfig::new(&project);
    config.browser = Some(browser);
    config.load_timeout = Duration::from_secs(5);
    config.allow_external = allow_external;
    // The stand-in writes its notes beside itself, in this test's own folder.
    Some(Setup {
        pages: Arc::new(Pages::new(config)),
        project,
        notes,
        calls: dir.join("calls.txt"),
    })
}

fn notes(path: &Path) -> Value {
    for _ in 0..50 {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(v) = serde_json::from_str(&text)
        {
            return v;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the stand-in browser wrote no notes");
}

fn alive(pid: i64) -> bool {
    // A process that has exited but not been reaped yet (a zombie, state Z) counts as gone.
    let status = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    !status.is_empty() && !status.contains(") Z ")
}

async fn wait_gone(pid: i64) -> bool {
    for _ in 0..60 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

async fn call(pages: &Arc<Pages>, tool: usize, args: Value) -> ToolOutput {
    let tools = betty_page::tools(pages.clone());
    tools[tool].call(&args, &ToolCtx::default()).await
}

fn profile_of(notes: &Value) -> PathBuf {
    let arg = notes["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find_map(|a| a.strip_prefix("--user-data-dir="))
        .expect("the browser was given a profile folder");
    PathBuf::from(arg)
}

#[tokio::test]
async fn tools_report_on_the_page_and_stopping_leaves_nothing_behind() {
    let Some(s) = setup("flow") else { return };

    let out = call(&s.pages, 0, json!({"url": "index.html"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.starts_with("Page: index.html \"Fake page\""), "{}", out.text);
    assert!(
        out.text.contains("Picture: 1280x800 (the page goes on below"),
        "{}",
        out.text
    );
    assert!(out.text.contains("No console errors"), "{}", out.text);
    assert_eq!(out.images.len(), 1);
    assert_eq!(out.images[0].media_type, "image/png");
    assert_eq!(s.pages.current_page(), "index.html");

    let n = notes(&s.notes);
    let args: Vec<&str> = n["args"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(args.contains(&"--remote-debugging-pipe"));
    assert!(args.iter().any(|a| a.starts_with("--proxy-server=")));
    let profile = profile_of(&n);
    assert!(profile.is_dir());

    let out = call(&s.pages, 1, json!({})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text
            .contains("# Fake page\n[1] button \"Save\"\n[2] textbox \"Email\" (empty)"),
        "{}",
        out.text
    );

    // A page outside the project is refused before the browser is asked.
    let out = call(&s.pages, 1, json!({"url": "https://example.com/"})).await;
    assert!(out.is_error && out.text.contains("web tools"), "{}", out.text);

    // Page checks use a tab of their own and report errors and failed requests.
    let problems = s.pages.page_errors(&s.project.join("broken.html")).await.unwrap();
    assert_eq!(
        problems,
        [
            "error: boom",
            "failed request: 404 Not Found GET http://localhost/missing.js"
        ],
        "{problems:?}"
    );
    assert!(s.pages.page_errors(Path::new("/etc/hostname")).await.is_err());
    assert_eq!(s.pages.current_page(), "index.html");

    s.pages.shutdown().await;
    assert!(!s.pages.is_running().await);
    let pid = n["pid"].as_i64().unwrap();
    let helper = n["helper"].as_i64().unwrap();
    assert!(wait_gone(pid).await, "the browser is still running");
    assert!(
        wait_gone(helper).await,
        "a process the browser started is still running"
    );
    assert!(!profile.exists(), "the temporary profile was left behind");
}

#[tokio::test]
async fn a_browser_that_dies_is_started_again_and_dropping_stops_it() {
    let Some(s) = setup("restart") else { return };

    let out = call(&s.pages, 1, json!({"url": "index.html"})).await;
    assert!(!out.is_error, "{}", out.text);
    let first = notes(&s.notes);
    std::fs::remove_file(&s.notes).unwrap();
    let pid = first["pid"].as_i64().unwrap();
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(wait_gone(pid).await);
    // Give the reader a moment to see the pipe close.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let out = call(&s.pages, 0, json!({"url": "index.html"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("started again"), "{}", out.text);
    // The first browser's helper went with it, and its profile was removed.
    assert!(wait_gone(first["helper"].as_i64().unwrap()).await);
    assert!(!profile_of(&first).exists());

    let second = notes(&s.notes);
    let profile = profile_of(&second);
    drop(s.pages);
    assert!(
        wait_gone(second["pid"].as_i64().unwrap()).await,
        "dropping didn't stop the browser"
    );
    assert!(wait_gone(second["helper"].as_i64().unwrap()).await);
    assert!(!profile.exists());
}

#[tokio::test]
async fn tools_need_an_open_page_or_a_url() {
    let Some(s) = setup("nopage") else { return };
    let out = call(&s.pages, 1, json!({})).await;
    assert!(out.is_error && out.text.contains("No page is open"), "{}", out.text);
    let out = call(&s.pages, 3, json!({"ref": 1, "text": "x"})).await;
    assert!(out.is_error && out.text.contains("No page is open"), "{}", out.text);
    s.pages.shutdown().await;
}

#[tokio::test]
async fn a_page_that_moves_itself_out_of_the_project_is_closed_unseen() {
    // Outside requests allowed: request checks still run, and the page still may not leave the project.
    let Some(s) = setup_with("leave", true) else { return };
    for tool in [0, 1] {
        let out = call(&s.pages, tool, json!({"url": "leave.html"})).await;
        assert!(out.is_error, "{}", out.text);
        assert!(
            out.text.contains("/etc/hostname") && out.text.contains("may not show"),
            "{}",
            out.text
        );
        assert!(out.images.is_empty());
        assert_eq!(s.pages.current_page(), "");
        // The tab was emptied, so there is no page to look at again.
        let out = call(&s.pages, 1, json!({})).await;
        assert!(out.is_error && out.text.contains("No page is open"), "{}", out.text);
    }
    let problems = s.pages.page_errors(&s.project.join("leave.html")).await.unwrap();
    assert!(problems.iter().any(|p| p.contains("moved itself")), "{problems:?}");
    // A page that stays put is fine.
    let out = call(&s.pages, 1, json!({"url": "index.html"})).await;
    assert!(!out.is_error, "{}", out.text);
    let calls = std::fs::read_to_string(&s.calls).unwrap();
    assert!(calls.contains("Fetch.enable"), "{calls}");
    assert!(calls.contains("Page.navigate"), "{calls}");
    s.pages.shutdown().await;
}
