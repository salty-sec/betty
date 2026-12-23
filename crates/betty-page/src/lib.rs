//! The page tools: `look_at_page`, `read_page`, `click` and `type`, on the project's own files and on servers
//! running on this computer, in a headless browser: Firefox, or one of the Chromium family.
//!
//! The browser is started the first time a page tool (or [`Pages::page_errors`]) needs it, and runs until the
//! session ends: one browser per session, with one tab that every tool call shares, so `read_page` after `click`
//! sees the page the click led to. It talks to Betty over a channel of its own (`conn.rs`; `chrome.rs` and
//! `firefox.rs` hold what each kind of browser says there), runs in a process group of its own with a temporary
//! profile (`browser.rs`), and may only open local addresses (`rules.rs`). `docs/pages.md` explains the tools for
//! people.
//!
//! There can be two places called `localhost`: the computer's, and the private one the session's sandboxed commands
//! share. The browser is in one of them at a time (`Place`), and starts again in the other when the page asked for
//! is there.

mod act;
mod browser;
mod chrome;
mod conn;
mod find;
mod firefox;
mod rules;
mod snapshot;
mod tab;
mod tools;
mod ws;

pub use find::{BROWSER_ENV, find_browser};
pub use tools::{ClickTool, LookAtPageTool, ReadPageTool, TypeTool};

use betty_core::Tool;
use browser::{Launch, Process};
use conn::{Conn, Protocol};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};
use tab::{Engine, Kind, Policy, Tab};
use tokio::task::JoinHandle;
use url::Url;

/// How long the browser may take to start and answer its first command.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for a server that isn't listening yet: a model often starts one and opens its page at once.
const SERVER_TIMEOUT: Duration = Duration::from_secs(3);

/// The sandbox the session's commands run in, as far as the browser has to do with it: it holds the browser, and it
/// knows the session's private `localhost`. Betty's sandbox implements this; without one, the browser runs on its own.
pub trait Containment: Send + Sync {
    /// Whether the session's commands share a private `localhost` now.
    fn has_localhost(&self) -> bool;
    /// Whether a server that a command starts can be opened at all: in the private `localhost`, or in the computer's
    /// where commands have that. Not so where the system lets the sandbox give each command only an empty network.
    fn servers_can_be_opened(&self) -> bool;
    /// Whether a server listens on this port of the private `localhost`.
    fn serves(&self, port: u16) -> bool;
    /// Whether one listens on this port of the computer's own `localhost`.
    fn computer_serves(&self, port: u16) -> bool;
    /// The start of a command that runs `program` with only the system's files and `read` readable, and only `write`
    /// writable: in the private `localhost` with `private`, with the computer's network without. None when that can't
    /// be done here.
    fn browser(&self, program: &Path, read: &[PathBuf], write: &[PathBuf], private: bool) -> Option<Command>;
    /// A command whose standard input and output are a connection to a port of the private `localhost`.
    fn connect(&self, port: u16) -> Option<Command>;
}

/// Which `localhost` the browser is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// The one the session's sandboxed commands share. Nothing else is there.
    Private,
    /// The computer's own.
    Computer,
}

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
    containment: Option<Arc<dyn Containment>>,
    /// Why the browser couldn't run contained, once it has failed to; it isn't tried again.
    uncontained: Mutex<Option<String>>,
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
    /// What carries the bytes to and from a Firefox in the private `localhost`.
    relay: Option<tokio::process::Child>,
    process: Process,
    place: Place,
    contained: bool,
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
            containment: None,
            uncontained: Mutex::new(None),
            project,
            session: tokio::sync::Mutex::new(None),
            current: Mutex::new(String::new()),
        }
    }

    /// The same, with the sandbox the session's commands run in.
    pub fn contained(config: PageConfig, containment: Arc<dyn Containment>) -> Self {
        Pages {
            containment: Some(containment),
            ..Pages::new(config)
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
        // Whichever browser is running: starting another would take the model's page away.
        let place = guard.as_ref().map(|s| s.place);
        self.ensure(&mut guard, place.or(self.place_of(&url, None))).await?;
        let session = guard.as_mut().ok_or("The browser isn't running.")?;
        let tab = Tab::open(
            session.tab.engine,
            session.conn.clone(),
            self.policy(session.place, session.contained),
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
        if problems.iter().any(|p| tools::needs_a_server(p)) {
            problems.push(self.file_hint().trim().to_string());
        }
        Ok(problems)
    }

    fn policy(&self, place: Place, contained: bool) -> Policy {
        // From the private `localhost` there is no way out, whatever the settings allow; refusing the requests says so
        // more plainly than letting them fail.
        let mut policy = Policy::new(
            self.project.clone(),
            self.config.allow_external && place == Place::Computer,
        );
        policy.contained = contained;
        policy
    }

    /// The sandbox, unless the browser has turned out not to run in it.
    fn containment(&self) -> Option<&Arc<dyn Containment>> {
        let failed = self.uncontained.lock().is_ok_and(|u| u.is_some());
        self.containment.as_ref().filter(|_| !failed)
    }

    /// Where the page at `address` is to be opened, with the browser now in `running`. None: anywhere will do.
    fn place_of(&self, address: &Url, running: Option<Place>) -> Option<Place> {
        let Some(c) = self.containment().filter(|c| c.has_localhost()) else {
            return Some(Place::Computer);
        };
        match rules::Scope::of(address) {
            // The session's own servers come first: one was most likely just started to be looked at.
            Some(rules::Scope::Server { port }) if c.serves(port) => Some(Place::Private),
            Some(rules::Scope::Server { port }) if c.computer_serves(port) => Some(Place::Computer),
            Some(rules::Scope::Server { .. }) => None,
            // A file that may load things from the internet needs a way there.
            _ if self.config.allow_external => Some(Place::Computer),
            _ => running.or(Some(Place::Private)),
        }
    }

    /// The same, giving a server that isn't there yet a moment to start listening.
    async fn find_place(&self, address: &Url, running: Option<Place>) -> Option<Place> {
        let deadline = tokio::time::Instant::now() + SERVER_TIMEOUT;
        loop {
            let place = self.place_of(address, running);
            if place.is_some() || tokio::time::Instant::now() >= deadline {
                return place;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether the model can open pages from a server it starts.
    fn servers_can_be_opened(&self) -> bool {
        self.containment.as_ref().is_none_or(|c| c.servers_can_be_opened())
    }

    /// What to add when a page opened as a file needs a server.
    fn file_hint(&self) -> &'static str {
        if self.servers_can_be_opened() {
            tools::FILE_CORS_HINT
        } else {
            tools::FILE_NO_SERVER_HINT
        }
    }

    /// Why the page at `address` can't be opened: no server a command starts can be, or this one is in the private
    /// `localhost`, and the browser turned out not to run there. None when that isn't so. Without this, the page would
    /// seem to have no server, and the model would go on starting it.
    fn out_of_reach(&self, address: &Url) -> Option<String> {
        let c = self.containment.as_ref()?;
        let Some(rules::Scope::Server { port }) = rules::Scope::of(address) else {
            return None;
        };
        if c.computer_serves(port) {
            return None;
        }
        if !c.servers_can_be_opened() {
            return Some(tools::NO_SERVERS.into());
        }
        let why = self.uncontained.lock().ok()?.clone()?;
        c.serves(port).then(|| {
            format!(
                "The server at {address} is running, but the browser can't get to it: it didn't start inside the \
                 sandbox your commands run in. Open the page as a file instead, if it is one. (What went wrong: {why})"
            )
        })
    }

    /// Make sure the browser is running, in `place` when one is given, starting it (again) if it isn't. Returns a note
    /// when it had stopped and was started again, so the model knows the page it had open is gone.
    async fn ensure(&self, guard: &mut Option<Session>, place: Option<Place>) -> Result<Option<&'static str>, String> {
        let mut note = None;
        if let Some(session) = guard.as_mut()
            && (session.conn.is_closed() || session.process.has_exited())
        {
            *guard = None;
            note = Some("The browser had stopped, so it was started again; any page open before is gone.");
            self.set_current(String::new());
        }
        if let Some(place) = place
            && guard.as_ref().is_some_and(|s| s.place != place)
            && let Some(session) = guard.take()
        {
            session.close().await;
            self.set_current(String::new());
        }
        if guard.is_none() {
            let private = self.containment().is_some_and(|c| c.has_localhost());
            let usual = if private { Place::Private } else { Place::Computer };
            *guard = Some(self.start(place.unwrap_or(usual)).await?);
        }
        Ok(note)
    }

    /// Start the browser in `place`.
    ///
    /// In the private `localhost` it is always contained. In the computer's, Firefox is contained too where that
    /// works, because it loads files without asking first; a Chromium-family browser asks, and starts as it is.
    /// A browser that doesn't start contained is started without, unless the page asked for is only reached from
    /// inside.
    async fn start(&self, place: Place) -> Result<Session, String> {
        let exe = find::find_browser(self.config.browser.as_deref())?;
        let engine = find::engine(&exe);
        let containment = self
            .containment()
            .filter(|_| place == Place::Private || engine == Engine::Firefox);
        let Some(c) = containment else {
            return self.launch(&exe, engine, None, Place::Computer).await;
        };
        let why = match self.launch(&exe, engine, Some(c), place).await {
            Ok(session) => return Ok(session),
            Err(why) => why,
        };
        let session = self.launch(&exe, engine, None, Place::Computer).await?;
        // It does start, only not contained.
        if let Ok(mut uncontained) = self.uncontained.lock() {
            *uncontained = Some(why);
        }
        Ok(session)
    }

    async fn launch(
        &self,
        exe: &Path,
        engine: Engine,
        containment: Option<&Arc<dyn Containment>>,
        place: Place,
    ) -> Result<Session, String> {
        let launch = Launch {
            config: &self.config,
            exe,
            engine,
            containment: containment.map(|c| &**c),
            private: place == Place::Private,
        };
        let (mut process, pipes) = Process::spawn(&launch)?;
        let connected = match pipes {
            Some(pipes) => connect_pipes(pipes).map(|(conn, reader)| (conn, reader, None)),
            None => self.connect_port(&mut process, containment, place).await,
        };
        let opened = match connected {
            Ok((conn, reader, relay)) => {
                let reader = AbortOnDrop(reader);
                let policy = self.policy(place, containment.is_some());
                let (width, height) = (self.config.width, self.config.height);
                let ready = match engine {
                    Engine::Chrome => conn
                        .call_for(None, "Browser.getVersion", json!({}), START_TIMEOUT)
                        .await
                        .map(|_| ()),
                    Engine::Firefox => firefox::begin(&conn, START_TIMEOUT).await,
                };
                match ready {
                    Ok(()) => Tab::open(engine, conn.clone(), policy, width, height)
                        .await
                        .map(|tab| (tab, conn, reader, relay)),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        match opened {
            Ok((tab, conn, reader, relay)) => Ok(Session {
                tab,
                conn,
                reader,
                relay,
                process,
                place,
                contained: containment.is_some(),
                reported: 0,
                size: (self.config.width, self.config.height),
            }),
            Err(e) => {
                // Give the thread reading the browser's error output a moment to catch up with its last words.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let why = if process.has_exited() {
                    "it exited straight away.".to_string()
                } else {
                    e
                };
                Err(browser::start_failure(exe, &why, &process.stderr_tail()))
            }
        }
    }

    /// Connect to Firefox once it says on which port: straight away, or by way of a helper that is in the private
    /// `localhost` with it, since Betty isn't.
    async fn connect_port(
        &self,
        process: &mut Process,
        containment: Option<&Arc<dyn Containment>>,
        place: Place,
    ) -> Result<(Arc<Conn>, JoinHandle<()>, Option<tokio::process::Child>), String> {
        let port = process.port(START_TIMEOUT).await?;
        let failed = |e: std::io::Error| format!("couldn't connect to it: {e}");
        if place == Place::Computer {
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(failed)?;
            let _ = stream.set_nodelay(true);
            let (mut from, mut to) = stream.into_split();
            let early = ws::open(&mut from, &mut to, port, "/session").await?;
            let (conn, reader) = Conn::start(Protocol::BiDi, from, to, early);
            return Ok((conn, reader, None));
        }
        let command = containment
            .and_then(|c| c.connect(port))
            .ok_or("the session's private localhost has gone")?;
        let mut relay = tokio::process::Command::from(command)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        let (Some(mut to), Some(mut from)) = (relay.stdin.take(), relay.stdout.take()) else {
            return Err("couldn't connect to it".into());
        };
        let early = ws::open(&mut from, &mut to, port, "/session").await?;
        let (conn, reader) = Conn::start(Protocol::BiDi, from, to, early);
        Ok((conn, reader, Some(relay)))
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
            relay,
            process,
            ..
        } = self;
        // Asking lets the browser shut down cleanly; whatever is left is killed when `process` is dropped.
        let close = match tab.engine {
            Engine::Chrome => "Browser.close",
            Engine::Firefox => "browser.close",
        };
        drop(tab);
        let _ = conn.call_for(None, close, json!({}), Duration::from_secs(2)).await;
        process.stop(Duration::from_secs(3)).await;
        drop(reader);
        drop(relay);
    }
}

/// Wrap the pipes for tokio and start reading.
#[cfg(unix)]
fn connect_pipes(pipes: browser::Pipes) -> Result<(Arc<Conn>, JoinHandle<()>), String> {
    use std::os::fd::OwnedFd;
    use tokio::net::unix::pipe;
    let writer = pipe::Sender::from_owned_fd(OwnedFd::from(pipes.to_browser))
        .map_err(|e| format!("Couldn't use the pipe to the browser: {e}."))?;
    let reader = pipe::Receiver::from_owned_fd(OwnedFd::from(pipes.from_browser))
        .map_err(|e| format!("Couldn't use the pipe from the browser: {e}."))?;
    Ok(Conn::start(Protocol::DevTools, reader, writer, Vec::new()))
}

#[cfg(not(unix))]
fn connect_pipes(_pipes: browser::Pipes) -> Result<(Arc<Conn>, JoinHandle<()>), String> {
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
            ("file errors", function(firefox::FILE_ERRORS_SCRIPT)),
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
