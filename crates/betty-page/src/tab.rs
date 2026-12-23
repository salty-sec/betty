//! One browser tab: what happened on it (console messages, errors, failed and blocked requests, dialogs), loading
//! pages and waiting for them to settle, running script in the page, and pictures.
//!
//! Each tab has a task that handles its events as they come. It must answer some at once: a request paused for
//! checking waits until it is let through or refused, and a dialog (`alert()`) stops the page until it is closed.
//!
//! What is the same for every browser is here: what is remembered about a tab, waiting, and the check of where a page
//! may be. How each kind of browser is asked to do something, and what its events mean, is in `chrome.rs` (the
//! Chromium family) and `firefox.rs`.

use crate::{
    chrome,
    conn::{Conn, Event},
    firefox, rules,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::Instant,
};

/// How many log entries a tab keeps; older ones are dropped first.
const KEEP_ENTRIES: usize = 300;
/// The longest a single log line may be.
const MAX_LINE: usize = 400;
/// The most unfinished requests remembered.
const MAX_REQUESTS: usize = 2000;
/// How long the network must be quiet for a page to count as settled.
const QUIET: Duration = Duration::from_millis(300);

/// Script that runs in every page before its own: links and forms that would open a new tab open in this one, and
/// `window.open` navigates this tab, since the tools look at one tab only.
pub(crate) const SAME_TAB_SCRIPT: &str = r#"(() => {
  const same = (e) => {
    const el = e.target && e.target.closest ? e.target.closest('a[target], area[target], form[target]') : null;
    if (el) el.target = '_self';
  };
  addEventListener('click', same, true);
  addEventListener('submit', same, true);
  window.open = function (u) { if (u) location.href = u; return window; };
})();"#;

/// What kind of thing a log entry records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `console.error`, or an error the browser reported.
    Error,
    /// `console.warn`, or a warning the browser reported.
    Warning,
    /// An uncaught exception or rejected promise.
    Exception,
    /// A request that failed or got an error status (404, 500).
    Failed,
    /// A request refused because it would have left the computer.
    Blocked,
    /// A request refused because it would have left the page's own place on this computer: a file outside the
    /// project, a local port from a page opened as a file, another local port from a served page.
    OffSite,
    /// A dialog the page opened (`alert`, `confirm`, `prompt`).
    Dialog,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub seq: u64,
    pub kind: Kind,
    pub text: String,
}

/// A request that hasn't finished yet.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub url: String,
    pub method: String,
    /// Counts toward "the page is still loading" (long-lived streams don't).
    pub counted: bool,
}

/// What has happened on a tab.
#[derive(Debug, Default)]
pub(crate) struct State {
    pub seq: u64,
    pub log: VecDeque<Entry>,
    /// Entries dropped from the front of the log.
    pub dropped: u64,
    pub requests: HashMap<String, Request>,
    /// Requests the check refused, whose failure needs no second mention (Firefox gives each the same error as any
    /// other request that was cut short).
    pub refused: HashSet<String>,
    pub inflight: usize,
    /// Requests started, ever (a quiet network must stay quiet).
    pub started: u64,
    /// Load events of the main frame.
    pub loads: u64,
    /// Times the main frame was asked to go to a new document or started loading one.
    pub navigations: u64,
    /// Times the main frame stopped loading, whether the load finished or failed (a refused or broken address
    /// fires no load event).
    pub stops: u64,
    /// Moves within the same document (a `#fragment` link, `history.pushState`), which load nothing.
    pub same_document: u64,
    pub main_frame: Option<String>,
    pub url: String,
    /// The main document's status and status text, when the server answered with an error.
    pub document_status: Option<(u64, String)>,
    pub crashed: bool,
    /// An address a frame inside the page went to that the page may not show, when the browser could not be stopped
    /// from loading it (see [`Policy::contained`]).
    pub escaped: Option<String>,
}

impl State {
    pub(crate) fn push(&mut self, kind: Kind, text: String) {
        self.seq += 1;
        let text = clip(&text, MAX_LINE);
        self.log.push_back(Entry {
            seq: self.seq,
            kind,
            text,
        });
        while self.log.len() > KEEP_ENTRIES {
            self.log.pop_front();
            self.dropped += 1;
        }
    }

    /// A request has started. A redirect keeps its number, and the earlier hop is replaced, not counted twice.
    pub(crate) fn begin(&mut self, id: String, url: String, method: String, counted: bool) {
        let request = Request { url, method, counted };
        if let Some(old) = self.requests.insert(id, request)
            && old.counted
        {
            self.inflight = self.inflight.saturating_sub(1);
        }
        if counted {
            self.inflight += 1;
        }
        self.started += 1;
        if self.requests.len() > MAX_REQUESTS {
            // Requests whose end never came (the page went away mid-load): forget them all rather than grow
            // without end. At worst the next wait for a quiet network ends early.
            self.requests.clear();
            self.refused.clear();
            self.inflight = 0;
        }
    }

    /// A request turned out to be a stream that stays open, so the page doesn't wait for it.
    pub(crate) fn uncount(&mut self, id: &str) {
        if let Some(request) = self.requests.get_mut(id)
            && request.counted
        {
            request.counted = false;
            self.inflight = self.inflight.saturating_sub(1);
        }
    }

    /// A request is over: forget it, and hand it back.
    pub(crate) fn finish(&mut self, id: &str) -> Option<Request> {
        let request = self.requests.remove(id)?;
        if request.counted {
            self.inflight = self.inflight.saturating_sub(1);
        }
        Some(request)
    }

    /// The entries after `mark`.
    pub(crate) fn since(&self, mark: u64) -> Vec<Entry> {
        self.log.iter().filter(|e| e.seq > mark).cloned().collect()
    }
}

/// What the event handler needs to decide about requests.
#[derive(Clone)]
pub(crate) struct Policy {
    pub project: PathBuf,
    pub allow_external: bool,
    /// The place the tab was last asked to open ([`rules::Scope`]), shared with the tab's event handler, so each
    /// request is judged against the page it comes from. Set before every load the tools start.
    pub scope: Arc<Mutex<Option<rules::Scope>>>,
    /// The sandbox keeps the browser from reading files outside the project. That matters for Firefox, which doesn't
    /// ask before loading a file.
    pub contained: bool,
}

impl Policy {
    pub(crate) fn new(project: PathBuf, allow_external: bool) -> Policy {
        Policy {
            project,
            allow_external,
            scope: Arc::new(Mutex::new(None)),
            contained: false,
        }
    }

    pub(crate) fn scope(&self) -> Option<rules::Scope> {
        match self.scope.lock() {
            Ok(s) => *s,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    pub(crate) fn set_scope(&self, scope: Option<rules::Scope>) {
        match self.scope.lock() {
            Ok(mut s) => *s = scope,
            Err(poisoned) => *poisoned.into_inner() = scope,
        }
    }
}

/// Which kind of browser a tab is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Engine {
    Chrome,
    Firefox,
}

pub(crate) struct Tab {
    pub engine: Engine,
    pub conn: Arc<Conn>,
    /// The tab's name in the browser.
    pub target: String,
    /// What the tab's events carry, and in Chromium its commands too. In Firefox, the same as `target`.
    pub session: String,
    pub state: Arc<Mutex<State>>,
    changes: watch::Receiver<u64>,
    handler: JoinHandle<()>,
    pub policy: Policy,
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.handler.abort();
        self.conn.unroute(&self.session);
    }
}

impl Tab {
    /// Open a new tab and switch on what the tools need.
    pub(crate) async fn open(
        engine: Engine,
        conn: Arc<Conn>,
        policy: Policy,
        width: u32,
        height: u32,
    ) -> Result<Tab, String> {
        let (target, session) = match engine {
            Engine::Chrome => chrome::new_tab(&conn).await,
            Engine::Firefox => firefox::new_tab(&conn).await,
        }
        .map_err(|e| format!("Couldn't open a tab in the browser: {e}"))?;
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        conn.route(&session, events_tx);
        let state = State {
            // Firefox's events name the tab itself for its main page, and that never changes.
            main_frame: (engine == Engine::Firefox).then(|| target.clone()),
            ..State::default()
        };
        let state = Arc::new(Mutex::new(state));
        let (changes_tx, changes) = watch::channel(0u64);
        let handler = tokio::spawn(handle_events(
            engine,
            conn.clone(),
            session.clone(),
            state.clone(),
            changes_tx,
            events_rx,
            policy.clone(),
        ));
        let tab = Tab {
            engine,
            conn,
            target,
            session,
            state,
            changes,
            handler,
            policy,
        };
        if engine == Engine::Chrome {
            chrome::prepare(&tab).await?;
        }
        tab.set_size(width, height).await?;
        Ok(tab)
    }

    /// Close the tab.
    pub(crate) async fn close(self) {
        match self.engine {
            Engine::Chrome => chrome::close(&self).await,
            Engine::Firefox => firefox::close(&self).await,
        }
    }

    /// The size of the page's window, in CSS pixels.
    pub(crate) async fn set_size(&self, width: u32, height: u32) -> Result<(), String> {
        match self.engine {
            Engine::Chrome => chrome::set_size(self, width, height).await,
            Engine::Firefox => firefox::set_size(self, width, height).await,
        }
    }

    pub(crate) fn mark(&self) -> u64 {
        self.state.lock().map(|s| s.seq).unwrap_or(0)
    }

    pub(crate) fn snapshot<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        match self.state.lock() {
            Ok(s) => f(&s),
            Err(poisoned) => f(&poisoned.into_inner()),
        }
    }

    /// Wait until `done` holds, or `timeout` passes. Returns whether it holds.
    pub(crate) async fn wait_until(&self, timeout: Duration, done: impl Fn(&State) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut changes = self.changes.clone();
        loop {
            if self.snapshot(&done) {
                return true;
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => return self.snapshot(&done),
            }
        }
    }

    /// Wait for the network to be quiet for a moment, at most `max`. Long-lived streams (server-sent events,
    /// WebSockets) don't count, so a page with a live connection still settles.
    pub(crate) async fn settle(&self, max: Duration) {
        let deadline = Instant::now() + max;
        while Instant::now() < deadline {
            let left = deadline - Instant::now();
            if !self.wait_until(left, |s| s.inflight == 0).await {
                return;
            }
            let started = self.snapshot(|s| s.started);
            tokio::time::sleep(QUIET.min(deadline.saturating_duration_since(Instant::now()))).await;
            if self.snapshot(|s| s.inflight == 0 && s.started == started) {
                return;
            }
        }
    }

    /// Load `url` and wait for it to load and settle. A same-page move (only the `#fragment` changes) doesn't load
    /// anything, so there is nothing to wait for. Returns whether the load event came in time.
    pub(crate) async fn navigate(&self, url: &str, load_timeout: Duration) -> Result<bool, String> {
        let (loads, stops) = self.snapshot(|s| (s.loads, s.stops));
        if let Ok(mut s) = self.state.lock() {
            s.document_status = None;
            s.escaped = None;
        }
        let loading = match self.engine {
            Engine::Chrome => chrome::navigate(self, url).await?,
            Engine::Firefox => firefox::navigate(self, url).await?,
        };
        let mut in_time = true;
        if loading {
            in_time = self
                .wait_until(load_timeout, |s| s.loads > loads || s.stops > stops || s.crashed)
                .await;
        }
        self.settle(Duration::from_secs(3)).await;
        Ok(in_time)
    }

    /// The address of the page the tab shows now, asked of the browser itself, so a page that has only just moved
    /// is caught before its event has been handled. None when the browser didn't say.
    pub(crate) async fn current_url(&self) -> Option<String> {
        match self.engine {
            Engine::Chrome => chrome::current_url(self).await,
            Engine::Firefox => firefox::current_url(self).await,
        }
    }

    /// Check that the page the tab shows is one it may show (a file in the project, or the local server it was
    /// opened on; [`rules::page_allowed`]). A page can move itself, by script or a link, and the browser may load a
    /// file without letting the request check see it, so this runs after every load and action, before anything
    /// from the page is reported. When the page is somewhere it may not be, the tab is sent to an empty page and the
    /// error says where the page went, and nothing from it is returned.
    pub(crate) async fn check_page(&self) -> Result<(), String> {
        let now = self.current_url().await;
        let (seen, escaped) = self.snapshot(|s| (s.url.clone(), s.escaped.clone()));
        let scope = self.policy.scope();
        let project = &self.policy.project;
        let allowed = |url: &str| rules::page_allowed(url, project, self.policy.allow_external, scope);
        let Some(bad) = [Some(seen), now, escaped].into_iter().flatten().find(|u| !allowed(u)) else {
            return Ok(());
        };
        match self.engine {
            Engine::Chrome => chrome::go_blank(self).await,
            Engine::Firefox => firefox::go_blank(self).await,
        }
        self.wait_until(Duration::from_secs(2), |s| s.url == "about:blank")
            .await;
        Err(format!(
            "The page went to {}, which the page tools may not show (only files in the project, or the local server \
             the page was opened from), so it was closed and nothing from it is reported. Open the page again with url.",
            rules::display_url(&bad, project)
        ))
    }

    /// The tab's navigation counts now, to compare with after an action.
    pub(crate) fn counts(&self) -> Counts {
        self.snapshot(|s| Counts {
            navigations: s.navigations,
            loads: s.loads,
            stops: s.stops,
            same_document: s.same_document,
        })
    }

    /// After an action that may start a navigation (a click, pressing Enter): if one starts soon, wait for it to load
    /// (or fail, or turn out to be a move within the page), then let the page settle. `before` is from before the
    /// action.
    pub(crate) async fn after_action(&self, before: Counts, load_timeout: Duration) -> bool {
        let started = self
            .wait_until(Duration::from_millis(250), |s| {
                s.navigations > before.navigations || s.loads > before.loads
            })
            .await;
        let mut in_time = true;
        if started {
            in_time = self
                .wait_until(load_timeout, |s| {
                    s.loads > before.loads
                        || s.stops > before.stops
                        || s.same_document > before.same_document
                        || s.crashed
                })
                .await;
        }
        self.settle(Duration::from_secs(2)).await;
        in_time
    }

    /// Run `expression` in the page and return its value (which must be JSON).
    pub(crate) async fn eval(&self, expression: &str) -> Result<Value, String> {
        match self.engine {
            Engine::Chrome => chrome::eval(self, expression).await,
            Engine::Firefox => firefox::eval(self, expression).await,
        }
    }

    /// Run `expression` and return a handle to the element it gives (None for null or undefined).
    pub(crate) async fn eval_handle(&self, expression: &str) -> Result<Option<String>, String> {
        match self.engine {
            Engine::Chrome => chrome::eval_handle(self, expression).await,
            Engine::Firefox => firefox::eval_handle(self, expression).await,
        }
    }

    /// Call `function` with `this` set to the element behind `handle`.
    pub(crate) async fn call_on(&self, handle: &str, function: &str, args: &[Value]) -> Result<Value, String> {
        match self.engine {
            Engine::Chrome => chrome::call_on(self, handle, function, args).await,
            Engine::Firefox => firefox::call_on(self, handle, function, args).await,
        }
    }

    /// Move the mouse to a point of the window, then press and release its left button there.
    pub(crate) async fn click_at(&self, x: f64, y: f64) -> Result<(), String> {
        match self.engine {
            Engine::Chrome => chrome::click_at(self, x, y).await,
            Engine::Firefox => firefox::click_at(self, x, y).await,
        }
    }

    /// Put text into the field that has the focus (the one behind `handle`), in place of what is selected there.
    pub(crate) async fn insert_text(&self, handle: &str, text: &str) -> Result<(), String> {
        match self.engine {
            Engine::Chrome => chrome::insert_text(self, text).await,
            Engine::Firefox => firefox::insert_text(self, handle, text).await,
        }
    }

    /// Press Enter in the element that has the focus.
    pub(crate) async fn press_enter(&self) -> Result<(), String> {
        match self.engine {
            Engine::Chrome => chrome::press_enter(self).await,
            Engine::Firefox => firefox::press_enter(self).await,
        }
    }

    /// A picture of the page: what fits the window, or the whole page up to `max_height` pixels tall, as a PNG (or a
    /// JPEG, which is much smaller for photographs). Returns the picture as base64, its media type, its size, and
    /// whether the page was taller than the picture.
    pub(crate) async fn screenshot(&self, full_page: bool, max_height: u32, jpeg: bool) -> Result<Shot, String> {
        match self.engine {
            Engine::Chrome => chrome::screenshot(self, full_page, max_height, jpeg).await,
            Engine::Firefox => firefox::screenshot(self, full_page, max_height, jpeg).await,
        }
    }
}

/// How many navigations of each kind a tab has seen.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Counts {
    pub navigations: u64,
    pub loads: u64,
    pub stops: u64,
    pub same_document: u64,
}

pub(crate) struct Shot {
    pub media_type: &'static str,
    /// The picture, base64.
    pub data: String,
    pub width: u32,
    pub height: u32,
    /// The page goes on below the picture.
    pub taller: bool,
}

/// What the model is told when a page didn't load at all.
pub(crate) fn navigation_error(shown: &str, error: &str) -> String {
    match error {
        "net::ERR_CONNECTION_REFUSED" | "NS_ERROR_CONNECTION_REFUSED" => format!(
            "Nothing is answering at {shown} ({error}). Start the server first (a command left running in the \
             background works) and try again."
        ),
        "net::ERR_BLOCKED_BY_CLIENT" | "NS_ERROR_ABORT" => format!("{shown} was blocked: {}", rules::NOT_LOCAL),
        "net::ERR_FILE_NOT_FOUND" | "NS_ERROR_FILE_NOT_FOUND" => format!("There is no file at {shown}."),
        "net::ERR_EMPTY_RESPONSE"
        | "net::ERR_CONNECTION_RESET"
        | "net::ERR_CONNECTION_CLOSED"
        | "NS_ERROR_NET_RESET"
        | "NS_ERROR_NET_EMPTY_RESPONSE" => format!(
            "The server at {shown} closed the connection without answering ({error}). Check that it is an HTTP \
             server and look at its output."
        ),
        _ => format!("{shown} didn't load: {error}."),
    }
}

/// Handle a tab's events until the tab goes away.
async fn handle_events(
    engine: Engine,
    conn: Arc<Conn>,
    session: String,
    state: Arc<Mutex<State>>,
    changes: watch::Sender<u64>,
    mut events: mpsc::UnboundedReceiver<Event>,
    policy: Policy,
) {
    while let Some(event) = events.recv().await {
        let reply = match state.lock() {
            Ok(mut s) => match engine {
                Engine::Chrome => chrome::apply(&mut s, &event, &policy),
                Engine::Firefox => firefox::apply(&mut s, &event, &policy),
            },
            Err(_) => None,
        };
        if let Some((method, params)) = reply {
            let session = (engine == Engine::Chrome).then_some(session.as_str());
            conn.notify(session, method, params).await;
        }
        changes.send_modify(|n| *n += 1);
    }
    // The connection closed: anyone waiting sees the change and finds nothing more will happen.
    changes.send_modify(|n| *n += 1);
}

/// " (app.js:12:5)" from a stack frame or exception's url and zero-based line and column.
pub(crate) fn location(frame: &Value, project: &std::path::Path) -> String {
    let url = frame["url"].as_str().unwrap_or("");
    if url.is_empty() {
        return String::new();
    }
    let line = frame["lineNumber"].as_u64().map(|l| l + 1);
    let column = frame["columnNumber"].as_u64().map(|c| c + 1);
    let shown = rules::display_url(url, project);
    match (line, column) {
        (Some(l), Some(c)) => format!(" ({shown}:{l}:{c})"),
        (Some(l), None) => format!(" ({shown}:{l})"),
        _ => format!(" ({shown})"),
    }
}

/// Cut text to at most `max` characters, marking the cut.
pub(crate) fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unfinished_requests_are_forgotten_before_they_pile_up() {
        let mut s = State::default();
        for i in 0..=MAX_REQUESTS {
            s.begin(i.to_string(), "http://localhost/".into(), "GET".into(), true);
        }
        assert!(s.requests.is_empty());
        assert_eq!(s.inflight, 0);
    }

    #[test]
    fn the_log_is_bounded() {
        let mut s = State::default();
        for i in 0..(KEEP_ENTRIES + 10) {
            s.push(Kind::Warning, format!("w{i}"));
        }
        assert_eq!(s.log.len(), KEEP_ENTRIES);
        assert_eq!(s.dropped, 10);
        assert_eq!(s.since(s.seq - 2).len(), 2);
        let long = "x".repeat(MAX_LINE * 2);
        s.push(Kind::Error, long);
        assert_eq!(s.log.back().unwrap().text.chars().count(), MAX_LINE);
    }

    #[test]
    fn navigation_errors_say_what_to_do() {
        assert!(navigation_error("http://localhost:3000/", "net::ERR_CONNECTION_REFUSED").contains("Start the server"));
        assert!(navigation_error("x", "net::ERR_BLOCKED_BY_CLIENT").contains("web tools"));
    }
}
