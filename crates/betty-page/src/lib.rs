//! The page tools: `look_at_page`, `read_page`, `click` and `type`, on the project's own files and on servers
//! running on this computer, in a headless Chromium-family browser.
//!
//! The browser is started the first time a page tool (or [`Pages::page_errors`]) needs it, and runs until the
//! session ends: one browser per session, with one tab that every tool call shares, so `read_page` after `click`
//! sees the page the click led to. It talks to Betty over two pipes with the DevTools protocol (`cdp.rs`), runs in
//! a process group of its own with a temporary profile (`browser.rs`), and may only open local addresses
//! (`rules.rs`). `docs/pages.md` explains the tools for people.

mod act;
mod browser;
mod cdp;
mod find;
mod rules;
mod snapshot;
mod tab;
mod tools;

pub use find::{BROWSER_ENV, find_browser};
pub use tools::{ClickTool, LookAtPageTool, ReadPageTool, TypeTool};

use betty_core::Tool;
use browser::Process;
use cdp::Conn;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tab::{Kind, Policy, Tab};
use tokio::task::JoinHandle;

/// How long the browser may take to start and answer its first command.
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// How the page tools work. [`PageConfig::new`] gives the documented defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct PageConfig {
    /// The project folder. Relative paths are taken from here, and only files inside it may be opened.
    pub project: PathBuf,
    /// The browser to use (settings key `[pages] browser`). None looks for one: the `BETTY_BROWSER` environment
    /// variable, then the usual names on `PATH`, then Playwright's download cache.
    pub browser: Option<PathBuf>,
    /// Let pages load things from other computers (settings key `[pages] allow_external`, default false). Off, a
    /// page may only load files from the project and addresses on this computer, so a page can't send anything
    /// away or pull in script from elsewhere.
    pub allow_external: bool,
    /// Run the browser inside its own sandbox (settings key `[pages] sandbox`). None, the default, turns it off
    /// only when Betty runs as root, where the browser refuses to start with it.
    pub sandbox: Option<bool>,
    /// The page's window size in CSS pixels, unless a call asks for another (settings keys `[pages] width` and
    /// `[pages] height`, default 1280 by 800).
    pub width: u32,
    pub height: u32,
    /// How long to wait for a page to load before going on with what it shows.
    pub load_timeout: Duration,
    /// The tallest full-page picture, in pixels; taller pages are cut there.
    pub max_picture_height: u32,
    /// The most characters `read_page` returns.
    pub max_text: usize,
}

impl PageConfig {
    pub fn new(project: impl Into<PathBuf>) -> Self {
        PageConfig {
            project: project.into(),
            browser: None,
            allow_external: false,
            sandbox: None,
            width: 1280,
            height: 800,
            load_timeout: Duration::from_secs(15),
            max_picture_height: 4000,
            max_text: 12_000,
        }
    }
}

/// The browser for one session, started when first needed. Shared by the page tools (hand each an `Arc`), and
/// stopped when the last `Arc` is dropped or with [`Pages::shutdown`].
pub struct Pages {
    config: PageConfig,
    /// The project folder with links resolved, for comparing paths.
    project: PathBuf,
    session: tokio::sync::Mutex<Option<Session>>,
    /// The address of the page open in the tab, as shown to the model, for permission rules (see `subject`).
    current: Mutex<String>,
}

/// A running browser and its tab.
struct Session {
    // Dropped in this order: the tab's event handler stops, the reader stops, then the browser is killed.
    tab: Tab,
    conn: Arc<Conn>,
    reader: AbortOnDrop,
    process: Process,
    /// What the tools have already reported from the tab's log.
    reported: u64,
    /// The tab's current window size.
    size: (u32, u32),
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Pages {
    pub fn new(config: PageConfig) -> Self {
        let project = std::fs::canonicalize(&config.project).unwrap_or_else(|_| config.project.clone());
        Pages {
            config,
            project,
            session: tokio::sync::Mutex::new(None),
            current: Mutex::new(String::new()),
        }
    }

    pub fn config(&self) -> &PageConfig {
        &self.config
    }

    /// Whether the browser is running now.
    pub async fn is_running(&self) -> bool {
        self.session.lock().await.is_some()
    }

    /// Close the browser now (it starts again if a tool needs it). Asks it to close, waits a moment, then makes
    /// sure every process it started has stopped and removes its temporary profile.
    pub async fn shutdown(&self) {
        let session = self.session.lock().await.take();
        if let Some(session) = session {
            session.close().await;
        }
    }

    /// Load a file of the project in a tab of its own and report what went wrong on it: console errors, uncaught
    /// exceptions, and requests that failed or were refused. Empty when the page loaded cleanly. `Err` when it
    /// couldn't be checked (no browser installed, the file outside the project), with the reason for the person.
    ///
    /// For the checks after an edit; the model's own tab is left as it was.
    pub async fn page_errors(&self, file: &Path) -> Result<Vec<String>, String> {
        let url = rules::resolve(&file.to_string_lossy(), &self.project)?;
        if url.scheme() != "file" {
            return Err(format!("{} isn't a file in the project.", file.display()));
        }
        let mut guard = self.session.lock().await;
        self.ensure(&mut guard).await?;
        let session = guard.as_mut().ok_or("The browser isn't running.")?;
        let tab = Tab::open(
            session.conn.clone(),
            self.policy(),
            self.config.width,
            self.config.height,
        )
        .await?;
        // The page's scripts run, so it is kept to the project's files: no local port, whatever the settings say
        // about the internet (see rules::Scope).
        tab.policy.set_scope(Some(rules::Scope::File));
        let result = tab.navigate(url.as_str(), self.config.load_timeout).await;
        // Scripts that run a moment after loading (a timer, a framework starting up) get a short while to fail.
        tab.settle(Duration::from_millis(500)).await;
        let moved = tab.check_page().await.err();
        let log = tab.snapshot(|s| s.since(0));
        let status = tab.snapshot(|s| s.document_status.clone());
        tab.close().await;
        result?;
        let mut problems: Vec<String> = log
            .into_iter()
            .filter_map(|e| {
                let kind = match e.kind {
                    Kind::Error => "error",
                    Kind::Exception => "exception",
                    Kind::Failed => "failed request",
                    Kind::Blocked => "blocked request (not local)",
                    Kind::OffSite => "blocked request (not this page's own files or server)",
                    Kind::Warning | Kind::Dialog => return None,
                };
                Some(format!("{kind}: {}", e.text))
            })
            .collect();
        if let Some((code, text)) = status {
            problems.insert(0, format!("the page itself answered {code} {text}").trim().to_string());
        }
        if moved.is_some() {
            problems.push("the page moved itself somewhere the page tools may not show (outside the project)".into());
        }
        if problems.iter().any(|p| p.contains("CORS")) {
            problems.push(tools::FILE_CORS_HINT.trim().to_string());
        }
        Ok(problems)
    }

    fn policy(&self) -> Policy {
        Policy::new(self.project.clone(), self.config.allow_external)
    }

    /// Make sure the browser is running, starting it (again) if it isn't. Returns a note when it had stopped and was
    /// started again, so the model knows the page it had open is gone.
    async fn ensure(&self, guard: &mut Option<Session>) -> Result<Option<&'static str>, String> {
        let mut note = None;
        if let Some(session) = guard.as_mut()
            && (session.conn.is_closed() || session.process.has_exited())
        {
            *guard = None;
            note = Some("The browser had stopped, so it was started again; any page open before is gone.");
            self.set_current(String::new());
        }
        if guard.is_none() {
            *guard = Some(self.start().await?);
        }
        Ok(note)
    }

    async fn start(&self) -> Result<Session, String> {
        let exe = find::find_browser(self.config.browser.as_deref())?;
        let (mut process, pipes) = Process::spawn(&self.config, &exe)?;
        let (conn, reader) = connect(pipes)?;
        let reader = AbortOnDrop(reader);
        if let Err(e) = conn
            .call_for(None, "Browser.getVersion", json!({}), START_TIMEOUT)
            .await
        {
            // Give the thread reading the browser's error output a moment to catch up with its last words.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let why = if process.has_exited() {
                "it exited straight away.".to_string()
            } else {
                e
            };
            return Err(browser::start_failure(&exe, &why, &process.stderr_tail()));
        }
        let tab = Tab::open(conn.clone(), self.policy(), self.config.width, self.config.height)
            .await
            .map_err(|e| browser::start_failure(&exe, &e, &process.stderr_tail()))?;
        Ok(Session {
            tab,
            conn,
            reader,
            process,
            reported: 0,
            size: (self.config.width, self.config.height),
        })
    }

    fn set_current(&self, url: String) {
        if let Ok(mut current) = self.current.lock() {
            *current = url;
        }
    }

    /// The address of the page open in the tab, as the model sees it (empty when none is open).
    pub fn current_page(&self) -> String {
        self.current.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

impl Session {
    async fn close(self) {
        let Session {
            tab,
            conn,
            reader,
            process,
            ..
        } = self;
        drop(tab);
        // Browser.close lets the browser shut down cleanly; whatever is left is killed when `process` is dropped.
        let _ = conn
            .call_for(None, "Browser.close", json!({}), Duration::from_secs(2))
            .await;
        process.stop(Duration::from_secs(3)).await;
        drop(reader);
    }
}

/// Wrap the pipes for tokio and start reading.
#[cfg(unix)]
fn connect(pipes: browser::Pipes) -> Result<(Arc<Conn>, JoinHandle<()>), String> {
    use std::os::fd::OwnedFd;
    use tokio::net::unix::pipe;
    let writer = pipe::Sender::from_owned_fd(OwnedFd::from(pipes.to_browser))
        .map_err(|e| format!("Couldn't use the pipe to the browser: {e}."))?;
    let reader = pipe::Receiver::from_owned_fd(OwnedFd::from(pipes.from_browser))
        .map_err(|e| format!("Couldn't use the pipe from the browser: {e}."))?;
    Ok(Conn::start(reader, writer))
}

#[cfg(not(unix))]
fn connect(_pipes: browser::Pipes) -> Result<(Arc<Conn>, JoinHandle<()>), String> {
    Err("The page tools work on Linux and macOS only.".into())
}

/// The page tools, in the order the model should see them: `look_at_page`, `read_page`, `click`, `type`.
pub fn tools(pages: Arc<Pages>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(LookAtPageTool::new(pages.clone())),
        Arc::new(ReadPageTool::new(pages.clone())),
        Arc::new(ClickTool::new(pages.clone())),
        Arc::new(TypeTool::new(pages)),
    ]
}

#[cfg(test)]
mod tests {
    /// Every piece of script the tools run in a page, for checking that it parses.
    fn scripts() -> Vec<(&'static str, String)> {
        let function = |s: &str| format!("({s});");
        vec![
            ("read", snapshot::READ_SCRIPT.to_string()),
            ("same tab", tab::SAME_TAB_SCRIPT.to_string()),
            ("digest", tools::TEXT_DIGEST.to_string()),
            ("label", function(act::LABEL_FN)),
            ("click point", function(act::CLICK_POINT_FN)),
            ("prepare type", function(act::PREPARE_TYPE_FN)),
            ("after type", function(act::AFTER_TYPE_FN)),
            ("value", function(act::VALUE_FN)),
        ]
    }

    use super::*;

    /// A mistake in the script would only show in a browser, which CI may not have; Node can at least check that
    /// it parses. Skipped when Node isn't installed.
    #[test]
    fn page_scripts_parse() {
        if std::process::Command::new("node").arg("--version").output().is_err() {
            eprintln!("skipped: node isn't installed, so the page scripts weren't syntax-checked");
            return;
        }
        let dir = std::env::temp_dir().join(format!("page-scripts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, script) in scripts() {
            let file = dir.join(format!("{}.js", name.replace(' ', "-")));
            std::fs::write(&file, &script).unwrap();
            let out = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "the {name} script doesn't parse:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
