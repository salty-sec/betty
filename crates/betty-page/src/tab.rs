//! One browser tab: what happened on it (console messages, errors, failed and blocked requests, dialogs), loading
//! pages and waiting for them to settle, running script in the page, and pictures.
//!
//! Each tab has a task that handles its events as they come. It must answer some at once: a request paused for
//! checking waits until it is let through or refused, and a dialog (`alert()`) stops the page until it is closed.

use crate::{
    cdp::{Conn, Event},
    rules,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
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
struct Request {
    url: String,
    method: String,
    /// Counts toward "the page is still loading" (long-lived streams don't).
    counted: bool,
}

/// What has happened on a tab.
#[derive(Debug, Default)]
pub(crate) struct State {
    pub seq: u64,
    pub log: VecDeque<Entry>,
    /// Entries dropped from the front of the log.
    pub dropped: u64,
    requests: HashMap<String, Request>,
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
}

impl State {
    fn push(&mut self, kind: Kind, text: String) {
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
}

impl Policy {
    pub(crate) fn new(project: PathBuf, allow_external: bool) -> Policy {
        Policy {
            project,
            allow_external,
            scope: Arc::new(Mutex::new(None)),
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

pub(crate) struct Tab {
    pub conn: Arc<Conn>,
    pub target: String,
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
    /// Open a new tab, attach to it and switch on what the tools need.
    pub(crate) async fn open(conn: Arc<Conn>, policy: Policy, width: u32, height: u32) -> Result<Tab, String> {
        let created = conn
            .call(None, "Target.createTarget", json!({"url": "about:blank"}))
            .await
            .map_err(|e| format!("Couldn't open a tab in the browser: {e}"))?;
        let target = created["targetId"].as_str().unwrap_or_default().to_string();
        let attached = conn
            .call(
                None,
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
            )
            .await
            .map_err(|e| format!("Couldn't attach to the browser's tab: {e}"))?;
        let session = attached["sessionId"].as_str().unwrap_or_default().to_string();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        conn.route(&session, events_tx);
        let state = Arc::new(Mutex::new(State::default()));
        let (changes_tx, changes) = watch::channel(0u64);
        let handler = tokio::spawn(handle_events(
            conn.clone(),
            session.clone(),
            state.clone(),
            changes_tx,
            events_rx,
            policy.clone(),
        ));
        let tab = Tab {
            conn,
            target,
            session,
            state,
            changes,
            handler,
            policy,
        };
        let s = Some(tab.session.as_str());
        let c = &tab.conn;
        // Every request stops for a check before it goes out (see handle_events), outside requests allowed or not:
        // files outside the project and other local ports are refused either way.
        c.call(
            s,
            "Fetch.enable",
            json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]}),
        )
        .await?;
        for method in ["Page.enable", "Runtime.enable", "Network.enable", "Log.enable"] {
            c.call(s, method, json!({})).await?;
        }
        // Pages being worked on change all the time; a cached copy would show the old version.
        c.call(s, "Network.setCacheDisabled", json!({"cacheDisabled": true}))
            .await?;
        c.call(
            s,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": SAME_TAB_SCRIPT}),
        )
        .await?;
        tab.set_size(width, height).await?;
        Ok(tab)
    }

    /// Close the tab.
    pub(crate) async fn close(self) {
        let _ = self
            .conn
            .call_for(
                None,
                "Target.closeTarget",
                json!({"targetId": self.target}),
                Duration::from_secs(5),
            )
            .await;
    }

    pub(crate) async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        self.conn.call(Some(&self.session), method, params).await
    }

    /// The size of the page's window, in CSS pixels.
    pub(crate) async fn set_size(&self, width: u32, height: u32) -> Result<(), String> {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": false}),
        )
        .await
        .map(|_| ())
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
        }
        let answer = self.call("Page.navigate", json!({"url": url})).await?;
        if let Some(error) = answer["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(navigation_error(&rules::display_url(url, &self.policy.project), error));
        }
        let mut in_time = true;
        if answer.get("loaderId").and_then(Value::as_str).is_some() {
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
        let tree = self.call("Page.getFrameTree", json!({})).await.ok()?;
        let frame = &tree["frameTree"]["frame"];
        let mut url = frame["url"].as_str()?.to_string();
        if let Some(fragment) = frame["urlFragment"].as_str() {
            url.push_str(fragment);
        }
        Some(url)
    }

    /// Check that the page the tab shows is one it may show (a file in the project, or the local server it was
    /// opened on; [`rules::page_allowed`]). A page can move itself, by script or a link, and the browser may load a
    /// file without letting the request check see it, so this runs after every load and action, before anything
    /// from the page is reported. When the page is somewhere it may not be, the tab is sent to an empty page and the
    /// error says where the page went, and nothing from it is returned.
    pub(crate) async fn check_page(&self) -> Result<(), String> {
        let seen = self.snapshot(|s| s.url.clone());
        let now = self.current_url().await;
        let scope = self.policy.scope();
        let project = &self.policy.project;
        let allowed = |url: &str| rules::page_allowed(url, project, self.policy.allow_external, scope);
        let Some(bad) = [Some(seen), now].into_iter().flatten().find(|u| !allowed(u)) else {
            return Ok(());
        };
        let _ = self
            .conn
            .call_for(
                Some(&self.session),
                "Page.navigate",
                json!({"url": "about:blank"}),
                Duration::from_secs(5),
            )
            .await;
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
        let answer = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
            )
            .await?;
        result_value(answer)
    }

    /// Run `expression` and return a handle to the object it gives (None for null or undefined).
    pub(crate) async fn eval_handle(&self, expression: &str) -> Result<Option<String>, String> {
        let answer = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": false}),
            )
            .await?;
        if let Some(details) = answer.get("exceptionDetails") {
            return Err(exception_text(details));
        }
        Ok(answer["result"]["objectId"].as_str().map(str::to_string))
    }

    /// Call `function` with `this` set to the object behind `handle`.
    pub(crate) async fn call_on(&self, handle: &str, function: &str, args: &[Value]) -> Result<Value, String> {
        let arguments: Vec<Value> = args.iter().map(|a| json!({"value": a})).collect();
        let answer = self
            .call(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": handle,
                    "functionDeclaration": function,
                    "arguments": arguments,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
            )
            .await?;
        result_value(answer)
    }

    /// A picture of the page: what fits the window, or the whole page up to `max_height` pixels tall, as a PNG (or a
    /// JPEG, which is much smaller for photographs). Returns the picture as base64, its media type, its size, and
    /// whether the page was taller than the picture.
    pub(crate) async fn screenshot(&self, full_page: bool, max_height: u32, jpeg: bool) -> Result<Shot, String> {
        let metrics = self.call("Page.getLayoutMetrics", json!({})).await?;
        let viewport = &metrics["cssLayoutViewport"];
        let width = viewport["clientWidth"].as_f64().unwrap_or(1280.0).max(1.0);
        let view_height = viewport["clientHeight"].as_f64().unwrap_or(800.0).max(1.0);
        let content_height = metrics["cssContentSize"]["height"].as_f64().unwrap_or(view_height);
        let mut params = if jpeg {
            json!({"format": "jpeg", "quality": 75, "fromSurface": true})
        } else {
            json!({"format": "png", "fromSurface": true})
        };
        let (height, cut) = if full_page {
            let h = content_height.max(view_height);
            let shown = h.min(f64::from(max_height));
            params["captureBeyondViewport"] = json!(true);
            params["clip"] = json!({"x": 0, "y": 0, "width": width, "height": shown, "scale": 1});
            (shown, h > shown)
        } else {
            (view_height, false)
        };
        let answer = self.call("Page.captureScreenshot", params).await?;
        let data = answer["data"].as_str().unwrap_or_default().to_string();
        if data.is_empty() {
            return Err("The browser returned an empty picture.".into());
        }
        Ok(Shot {
            media_type: if jpeg { "image/jpeg" } else { "image/png" },
            data,
            width: width as u32,
            height: height as u32,
            taller: cut || (!full_page && content_height > view_height + 1.0),
        })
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

fn result_value(answer: Value) -> Result<Value, String> {
    if let Some(details) = answer.get("exceptionDetails") {
        return Err(exception_text(details));
    }
    Ok(answer["result"].get("value").cloned().unwrap_or(Value::Null))
}

/// An exception's message: the first line of its description ("TypeError: x is undefined") or the browser's text.
pub(crate) fn exception_text(details: &Value) -> String {
    let description = details["exception"]["description"]
        .as_str()
        .and_then(|d| d.lines().next())
        .or_else(|| details["exception"]["value"].as_str())
        .unwrap_or("");
    let text = details["text"].as_str().unwrap_or("Uncaught");
    if description.is_empty() {
        text.to_string()
    } else if text == "Uncaught" || text == "Uncaught (in promise)" {
        format!("{text} {description}")
    } else {
        format!("{text}: {description}")
    }
}

/// What the model is told when a page didn't load at all.
pub(crate) fn navigation_error(shown: &str, error: &str) -> String {
    match error {
        "net::ERR_CONNECTION_REFUSED" => format!(
            "Nothing is answering at {shown} ({error}). Start the server first (a command left running in the \
             background works) and try again."
        ),
        "net::ERR_BLOCKED_BY_CLIENT" => format!("{shown} was blocked: {}", rules::NOT_LOCAL),
        "net::ERR_FILE_NOT_FOUND" => format!("There is no file at {shown}."),
        "net::ERR_EMPTY_RESPONSE" | "net::ERR_CONNECTION_RESET" | "net::ERR_CONNECTION_CLOSED" => format!(
            "The server at {shown} closed the connection without answering ({error}). Check that it is an HTTP \
             server and look at its output."
        ),
        _ => format!("{shown} didn't load: {error}."),
    }
}

/// Handle a tab's events until the tab goes away.
async fn handle_events(
    conn: Arc<Conn>,
    session: String,
    state: Arc<Mutex<State>>,
    changes: watch::Sender<u64>,
    mut events: mpsc::UnboundedReceiver<Event>,
    policy: Policy,
) {
    while let Some(event) = events.recv().await {
        let reply = match state.lock() {
            Ok(mut s) => apply(&mut s, &event, &policy),
            Err(_) => None,
        };
        if let Some((method, params)) = reply {
            conn.notify(Some(&session), method, params).await;
        }
        changes.send_modify(|n| *n += 1);
    }
    // The connection closed: anyone waiting sees the change and finds nothing more will happen.
    changes.send_modify(|n| *n += 1);
}

/// Record one event, and say what to answer the browser, if anything.
pub(crate) fn apply(s: &mut State, event: &Event, policy: &Policy) -> Option<(&'static str, Value)> {
    let p = &event.params;
    match event.method.as_str() {
        "Fetch.requestPaused" => {
            let id = p["requestId"].clone();
            let url = p["request"]["url"].as_str().unwrap_or_default();
            let kind = match rules::judge(url, &policy.project, policy.allow_external, policy.scope()) {
                rules::Verdict::Allow => return Some(("Fetch.continueRequest", json!({"requestId": id}))),
                rules::Verdict::NotLocal => Kind::Blocked,
                rules::Verdict::OffSite => Kind::OffSite,
            };
            s.push(kind, rules::display_url(url, &policy.project));
            return Some((
                "Fetch.failRequest",
                json!({"requestId": id, "errorReason": "BlockedByClient"}),
            ));
        }
        "Page.javascriptDialogOpening" => {
            let kind = p["type"].as_str().unwrap_or("alert");
            let message = p["message"].as_str().unwrap_or_default();
            // An alert or a "leave this page?" question is accepted so the page can go on; a confirm or prompt is
            // dismissed, which is the cautious answer.
            let accept = kind == "alert" || kind == "beforeunload";
            let answer = if accept { "accepted" } else { "dismissed" };
            s.push(Kind::Dialog, format!("{kind}({message:?}), {answer}"));
            return Some(("Page.handleJavaScriptDialog", json!({"accept": accept})));
        }
        "Page.loadEventFired" => s.loads += 1,
        // frameRequestedNavigation comes as soon as a click or a script asks to go elsewhere, before the server
        // answers; frameStartedLoading once loading begins. Either says a new page is on its way.
        "Page.frameStartedLoading" | "Page.frameRequestedNavigation" => {
            if s.main_frame.is_none() || s.main_frame.as_deref() == p["frameId"].as_str() {
                s.navigations += 1;
            }
        }
        "Page.frameStoppedLoading" => {
            if s.main_frame.is_none() || s.main_frame.as_deref() == p["frameId"].as_str() {
                s.stops += 1;
            }
        }
        "Page.frameNavigated" => {
            let frame = &p["frame"];
            if frame.get("parentId").is_none() {
                s.main_frame = frame["id"].as_str().map(str::to_string);
                let mut url = frame["url"].as_str().unwrap_or_default().to_string();
                if let Some(fragment) = frame["urlFragment"].as_str() {
                    url.push_str(fragment);
                }
                s.url = url;
            }
        }
        "Page.navigatedWithinDocument" => {
            if s.main_frame.as_deref() == p["frameId"].as_str()
                && let Some(url) = p["url"].as_str()
            {
                s.url = url.to_string();
                s.same_document += 1;
            }
        }
        "Runtime.consoleAPICalled" => {
            let kind = match p["type"].as_str().unwrap_or("") {
                "error" | "assert" => Kind::Error,
                "warning" => Kind::Warning,
                _ => return None,
            };
            let text = p["args"]
                .as_array()
                .map(|args| args.iter().map(remote_text).collect::<Vec<_>>().join(" "))
                .unwrap_or_default();
            let at = p["stackTrace"]["callFrames"]
                .get(0)
                .map(|f| location(f, &policy.project))
                .unwrap_or_default();
            s.push(kind, format!("{text}{at}"));
        }
        "Runtime.exceptionThrown" => {
            let details = &p["exceptionDetails"];
            let mut at = location(details, &policy.project);
            if at.is_empty()
                && let Some(frame) = details["stackTrace"]["callFrames"].get(0)
            {
                at = location(frame, &policy.project);
            }
            s.push(Kind::Exception, format!("{}{at}", exception_text(details)));
        }
        "Log.entryAdded" => {
            let entry = &p["entry"];
            let source = entry["source"].as_str().unwrap_or("");
            // Network problems come from the Network events, with their status; the rest of these are advice, not
            // problems.
            if matches!(
                source,
                "network" | "violation" | "deprecation" | "recommendation" | "intervention"
            ) {
                return None;
            }
            let kind = match entry["level"].as_str().unwrap_or("") {
                "error" => Kind::Error,
                "warning" => Kind::Warning,
                _ => return None,
            };
            let text = entry["text"].as_str().unwrap_or_default();
            let at = entry["url"]
                .as_str()
                .filter(|u| !u.is_empty())
                .map(|u| format!(" ({})", rules::display_url(u, &policy.project)))
                .unwrap_or_default();
            s.push(kind, format!("{text}{at}"));
        }
        "Network.requestWillBeSent" => {
            let id = p["requestId"].as_str().unwrap_or_default().to_string();
            let kind = p["type"].as_str().unwrap_or("");
            let counted = !matches!(kind, "EventSource" | "WebSocket" | "Ping" | "Prefetch");
            let request = Request {
                url: p["request"]["url"].as_str().unwrap_or_default().to_string(),
                method: p["request"]["method"].as_str().unwrap_or("GET").to_string(),
                counted,
            };
            // A redirect reuses the id; the earlier hop is replaced, not counted twice.
            if let Some(old) = s.requests.insert(id, request)
                && old.counted
            {
                s.inflight = s.inflight.saturating_sub(1);
            }
            if counted {
                s.inflight += 1;
            }
            s.started += 1;
            if s.requests.len() > MAX_REQUESTS {
                // Requests whose end never came (the page went away mid-load): forget them all rather than grow
                // without end. At worst the next wait for a quiet network ends early.
                s.requests.clear();
                s.inflight = 0;
            }
        }
        "Network.responseReceived" => {
            let response = &p["response"];
            let status = response["status"].as_u64().unwrap_or(0);
            let is_document = p["type"].as_str() == Some("Document")
                && (s.main_frame.is_none() || s.main_frame.as_deref() == p["frameId"].as_str());
            if status >= 400 {
                let text = response["statusText"].as_str().unwrap_or_default().to_string();
                let url = response["url"].as_str().unwrap_or_default();
                let method = s
                    .requests
                    .get(p["requestId"].as_str().unwrap_or_default())
                    .map(|r| r.method.clone())
                    .unwrap_or_else(|| "GET".into());
                let line = format!("{status} {text} {method} {}", rules::display_url(url, &policy.project));
                s.push(Kind::Failed, line.replace("  ", " "));
                if is_document {
                    s.document_status = Some((status, text));
                }
            }
        }
        "Network.loadingFinished" => {
            finish(s, p);
        }
        "Network.loadingFailed" => {
            let request = finish(s, p);
            let error = p["errorText"].as_str().unwrap_or("failed");
            let canceled = p["canceled"].as_bool().unwrap_or(false);
            // A cancelled request (the page moved on) isn't a problem, and a blocked one is already in the log.
            if !canceled
                && !error.contains("BLOCKED_BY_CLIENT")
                && let Some(r) = request
            {
                let line = format!("{error} {} {}", r.method, rules::display_url(&r.url, &policy.project));
                s.push(Kind::Failed, line);
            }
        }
        "Inspector.targetCrashed" => {
            s.crashed = true;
            s.push(Kind::Error, "The page crashed (the browser's tab died).".into());
        }
        _ => {}
    }
    None
}

/// A request is over: forget it, and hand it back.
fn finish(s: &mut State, p: &Value) -> Option<Request> {
    let id = p["requestId"].as_str().unwrap_or_default();
    let request = s.requests.remove(id)?;
    if request.counted {
        s.inflight = s.inflight.saturating_sub(1);
    }
    Some(request)
}

/// One argument of a console call as text.
fn remote_text(arg: &Value) -> String {
    if let Some(s) = arg["value"].as_str() {
        return s.to_string();
    }
    if let Some(v) = arg.get("value").filter(|v| !v.is_null()) {
        return v.to_string();
    }
    if let Some(d) = arg["description"].as_str() {
        return d.lines().next().unwrap_or(d).to_string();
    }
    arg["type"].as_str().unwrap_or("?").to_string()
}

/// " (app.js:12:5)" from a stack frame or exception's url and zero-based line and column.
fn location(frame: &Value, project: &std::path::Path) -> String {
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

    fn policy() -> Policy {
        Policy::new(PathBuf::from("/home/me/site"), false)
    }

    fn paused(s: &mut State, p: &Policy, url: &str) -> &'static str {
        let event = ev(
            "Fetch.requestPaused",
            json!({"requestId": "r", "request": {"url": url}}),
        );
        apply(s, &event, p).unwrap().0
    }

    #[test]
    fn requests_are_kept_to_the_page_s_own_place() {
        let mut s = State::default();
        let p = policy();
        p.set_scope(Some(rules::Scope::File));
        assert_eq!(
            paused(&mut s, &p, "http://localhost:11434/api/generate"),
            "Fetch.failRequest"
        );
        assert_eq!(s.log.back().unwrap().kind, Kind::OffSite);
        assert_eq!(
            paused(&mut s, &p, "file:///home/me/.ssh/id_ed25519"),
            "Fetch.failRequest"
        );
        assert_eq!(s.log.back().unwrap().kind, Kind::OffSite);
        // Outside requests allowed: still no local port for a file page.
        let open = Policy::new(PathBuf::from("/home/me/site"), true);
        open.set_scope(Some(rules::Scope::File));
        assert_eq!(paused(&mut s, &open, "http://127.0.0.1:8888/"), "Fetch.failRequest");
        assert_eq!(
            paused(&mut s, &open, "https://cdn.example.com/x.js"),
            "Fetch.continueRequest"
        );
        // A served page reaches its own port only.
        p.set_scope(Some(rules::Scope::Server { port: 3000 }));
        assert_eq!(paused(&mut s, &p, "http://localhost:3000/api"), "Fetch.continueRequest");
        assert_eq!(paused(&mut s, &p, "http://localhost:8888/api"), "Fetch.failRequest");
        assert_eq!(s.log.back().unwrap().text, "http://localhost:8888/api");
        assert_eq!(paused(&mut s, &p, "https://example.com/"), "Fetch.failRequest");
        assert_eq!(s.log.back().unwrap().kind, Kind::Blocked);
    }

    fn ev(method: &str, params: Value) -> Event {
        Event {
            method: method.into(),
            params,
        }
    }

    #[test]
    fn outside_requests_are_refused_and_logged() {
        let mut s = State::default();
        let p = policy();
        let (method, params) = apply(
            &mut s,
            &ev(
                "Fetch.requestPaused",
                json!({"requestId": "r1", "request": {"url": "https://cdn.example.com/x.js"}}),
            ),
            &p,
        )
        .unwrap();
        assert_eq!(method, "Fetch.failRequest");
        assert_eq!(params["requestId"], "r1");
        assert_eq!(s.log[0].kind, Kind::Blocked);
        assert_eq!(s.log[0].text, "https://cdn.example.com/x.js");
        let (method, _) = apply(
            &mut s,
            &ev(
                "Fetch.requestPaused",
                json!({"requestId": "r2", "request": {"url": "http://localhost:3000/a.js"}}),
            ),
            &p,
        )
        .unwrap();
        assert_eq!(method, "Fetch.continueRequest");
        assert_eq!(s.log.len(), 1);
    }

    #[test]
    fn dialogs_are_answered() {
        let mut s = State::default();
        let (_, params) = apply(
            &mut s,
            &ev(
                "Page.javascriptDialogOpening",
                json!({"type": "confirm", "message": "Delete?"}),
            ),
            &policy(),
        )
        .unwrap();
        assert_eq!(params["accept"], false);
        assert_eq!(s.log[0].text, "confirm(\"Delete?\"), dismissed");
        let (_, params) = apply(
            &mut s,
            &ev("Page.javascriptDialogOpening", json!({"type": "alert"})),
            &policy(),
        )
        .unwrap();
        assert_eq!(params["accept"], true);
    }

    #[test]
    fn console_errors_and_exceptions_are_logged_with_their_place() {
        let mut s = State::default();
        let p = policy();
        apply(
            &mut s,
            &ev(
                "Runtime.consoleAPICalled",
                json!({"type": "error", "args": [{"type": "string", "value": "bad"}, {"type": "number", "value": 3}],
                       "stackTrace": {"callFrames": [{"url": "file:///home/me/site/app.js", "lineNumber": 11, "columnNumber": 4}]}}),
            ),
            &p,
        );
        apply(
            &mut s,
            &ev("Runtime.consoleAPICalled", json!({"type": "log", "args": []})),
            &p,
        );
        apply(
            &mut s,
            &ev(
                "Runtime.exceptionThrown",
                json!({"exceptionDetails": {"text": "Uncaught", "url": "http://localhost:3000/main.js", "lineNumber": 0, "columnNumber": 9,
                       "exception": {"description": "TypeError: x is undefined\n    at main.js:1:10"}}}),
            ),
            &p,
        );
        let texts: Vec<_> = s.log.iter().map(|e| (e.kind, e.text.as_str())).collect();
        assert_eq!(
            texts,
            vec![
                (Kind::Error, "bad 3 (app.js:12:5)"),
                (
                    Kind::Exception,
                    "Uncaught TypeError: x is undefined (http://localhost:3000/main.js:1:10)"
                ),
            ]
        );
    }

    #[test]
    fn requests_are_counted_and_failures_logged() {
        let mut s = State::default();
        let p = policy();
        let sent = |id: &str, url: &str, kind: &str| {
            ev(
                "Network.requestWillBeSent",
                json!({"requestId": id, "type": kind, "request": {"url": url, "method": "GET"}}),
            )
        };
        apply(&mut s, &sent("1", "http://localhost/a.css", "Stylesheet"), &p);
        apply(&mut s, &sent("2", "http://localhost/events", "EventSource"), &p);
        apply(&mut s, &sent("3", "http://localhost/gone.js", "Script"), &p);
        assert_eq!(s.inflight, 2);
        apply(&mut s, &sent("1", "http://localhost/b.css", "Stylesheet"), &p); // redirect
        assert_eq!(s.inflight, 2);
        apply(
            &mut s,
            &ev(
                "Network.responseReceived",
                json!({"requestId": "3", "type": "Script",
                       "response": {"status": 404, "statusText": "Not Found", "url": "http://localhost/gone.js"}}),
            ),
            &p,
        );
        apply(&mut s, &ev("Network.loadingFinished", json!({"requestId": "3"})), &p);
        apply(
            &mut s,
            &ev(
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_CONNECTION_REFUSED"}),
            ),
            &p,
        );
        assert_eq!(s.inflight, 0);
        let texts: Vec<_> = s.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "404 Not Found GET http://localhost/gone.js",
                "net::ERR_CONNECTION_REFUSED GET http://localhost/b.css"
            ]
        );
    }

    #[test]
    fn main_frame_navigation_is_tracked() {
        let mut s = State::default();
        let p = policy();
        apply(
            &mut s,
            &ev(
                "Page.frameNavigated",
                json!({"frame": {"id": "F", "url": "http://localhost:3000/"}}),
            ),
            &p,
        );
        apply(
            &mut s,
            &ev(
                "Page.frameNavigated",
                json!({"frame": {"id": "C", "parentId": "F", "url": "http://localhost/ad"}}),
            ),
            &p,
        );
        apply(&mut s, &ev("Page.frameStartedLoading", json!({"frameId": "C"})), &p);
        apply(&mut s, &ev("Page.frameStartedLoading", json!({"frameId": "F"})), &p);
        apply(
            &mut s,
            &ev(
                "Page.navigatedWithinDocument",
                json!({"frameId": "F", "url": "http://localhost:3000/#two"}),
            ),
            &p,
        );
        assert_eq!(s.url, "http://localhost:3000/#two");
        assert_eq!(s.navigations, 1);
        assert_eq!(s.same_document, 1);
        apply(
            &mut s,
            &ev("Page.frameRequestedNavigation", json!({"frameId": "F"})),
            &p,
        );
        apply(&mut s, &ev("Page.frameStoppedLoading", json!({"frameId": "C"})), &p);
        apply(&mut s, &ev("Page.frameStoppedLoading", json!({"frameId": "F"})), &p);
        assert_eq!((s.navigations, s.stops), (2, 1));
    }

    #[test]
    fn unfinished_requests_are_forgotten_before_they_pile_up() {
        let mut s = State::default();
        for i in 0..=MAX_REQUESTS {
            apply(
                &mut s,
                &ev(
                    "Network.requestWillBeSent",
                    json!({"requestId": i.to_string(), "type": "Script", "request": {"url": "http://localhost/", "method": "GET"}}),
                ),
                &policy(),
            );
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
