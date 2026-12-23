//! Driving Firefox: the commands and events of WebDriver BiDi, behind what `tab.rs` offers.
//!
//! BiDi is the standard protocol browsers are automated with. Three things differ from Chromium's here:
//!
//! - **One session at a time.** Firefox takes commands from one session only, and refuses a second. So as long as Betty
//!   has the session, nothing else that reaches the browser's port can use it; and if something got in first, Betty
//!   finds out ([`begin`]) and stops the browser.
//! - **Files are loaded without asking.** Requests to a server stop for a check, as in Chromium, but Firefox neither
//!   asks about a `file:` address nor says whether it could be read. Betty's sandbox keeps the browser from reading
//!   anything outside the project (`browser.rs`), and a small script in each page reports the files that didn't load.
//! - **Values come back described, not as they are.** Script results are sent as JSON text instead.

use crate::{
    conn::{Conn, Event, STRAY},
    rules::{self, Verdict},
    tab::{Kind, Policy, SAME_TAB_SCRIPT, Shot, State, Tab, location, navigation_error},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;
use url::Url;

/// The name the page script's messages come under.
const FILES_CHANNEL: &str = "files";

/// Script that runs in every page before its own, besides [`SAME_TAB_SCRIPT`]: says which files the page asked for
/// (scripts, styles, pictures) didn't load. Those from a server are known from the network's events.
pub(crate) const FILE_ERRORS_SCRIPT: &str = "(say) => addEventListener('error', (e) => { \
     const t = e.target; \
     const url = t && t !== window && (t.src || t.href || t.data); \
     if (typeof url === 'string' && url.startsWith('file:')) say(url); \
     }, true)";

/// Take the browser's one session and switch on what the tools need, for every tab.
pub(crate) async fn begin(conn: &Arc<Conn>, timeout: Duration) -> Result<(), String> {
    // Dialogs are answered by the tab they belong to (see [`apply`]).
    let wanted = json!({"capabilities": {"alwaysMatch": {"unhandledPromptBehavior": {"default": "ignore"}}}});
    let session = conn.call_for(None, "session.new", wanted, timeout).await.map_err(|e| {
        if e.contains("Maximum number of active sessions") {
            "another program on this computer took control of it first, so it was stopped".to_string()
        } else {
            e
        }
    })?;
    let version = session["capabilities"]["browserVersion"].as_str().unwrap_or("?");
    let too_old = |e: String| {
        if e.contains("unknown command") || e.contains("invalid argument") {
            format!("this Firefox ({version}) is too old for the page tools ({e})")
        } else {
            e
        }
    };
    // Windows that a page opens by itself aren't looked at, and their requests are refused.
    let (tx, mut strays) = mpsc::unbounded_channel::<Event>();
    conn.route(STRAY, tx);
    let weak = Arc::downgrade(conn);
    tokio::spawn(async move {
        while let Some(event) = strays.recv().await {
            let Some(conn) = weak.upgrade() else { return };
            if event.method == "network.beforeRequestSent" && event.params["isBlocked"] == Value::Bool(true) {
                let request = &event.params["request"]["request"];
                conn.notify(None, "network.failRequest", json!({"request": request}))
                    .await;
            }
        }
    });
    let events = json!({"events": [
        "browsingContext", "log.entryAdded", "script.message", "network.beforeRequestSent",
        "network.responseStarted", "network.responseCompleted", "network.fetchError",
    ]});
    conn.call(None, "session.subscribe", events).await.map_err(too_old)?;
    // Every request to a server stops for a check before it goes out (see [`apply`]).
    conn.call(None, "network.addIntercept", json!({"phases": ["beforeRequestSent"]}))
        .await
        .map_err(too_old)?;
    let script = format!("(say) => {{ {SAME_TAB_SCRIPT} ({FILE_ERRORS_SCRIPT})(say); }}");
    let channel = json!([{"type": "channel", "value": {"channel": FILES_CHANNEL}}]);
    conn.call(
        None,
        "script.addPreloadScript",
        json!({"functionDeclaration": script, "arguments": channel}),
    )
    .await
    .map_err(too_old)?;
    // Good to have, but newer than the rest. Pages being worked on change all the time, and a cached copy would show
    // the old version; and a link to a download shouldn't leave files anywhere.
    let _ = conn
        .call(None, "network.setCacheBehavior", json!({"cacheBehavior": "bypass"}))
        .await;
    let _ = conn
        .call(
            None,
            "browser.setDownloadBehavior",
            json!({"downloadBehavior": {"type": "denied"}}),
        )
        .await;
    Ok(())
}

/// Open a new tab. Its context names it in commands and in events alike.
pub(crate) async fn new_tab(conn: &Conn) -> Result<(String, String), String> {
    let created = conn
        .call(None, "browsingContext.create", json!({"type": "tab"}))
        .await?;
    let context = created["context"].as_str().unwrap_or_default().to_string();
    Ok((context.clone(), context))
}

/// Send a command about the tab.
async fn call(tab: &Tab, method: &str, mut params: Value) -> Result<Value, String> {
    params["context"] = json!(tab.target);
    tab.conn.call(None, method, params).await
}

pub(crate) async fn close(tab: &Tab) {
    let _ = tab
        .conn
        .call_for(
            None,
            "browsingContext.close",
            json!({"context": tab.target}),
            Duration::from_secs(5),
        )
        .await;
}

pub(crate) async fn set_size(tab: &Tab, width: u32, height: u32) -> Result<(), String> {
    call(
        tab,
        "browsingContext.setViewport",
        json!({"viewport": {"width": width, "height": height}, "devicePixelRatio": 1.0}),
    )
    .await
    .map(|_| ())
}

/// Go to `url`. Returns whether that loads a page (a move within the open one doesn't).
pub(crate) async fn navigate(tab: &Tab, url: &str) -> Result<bool, String> {
    let (here, stops) = tab.snapshot(|s| (s.url.clone(), s.stops));
    // Answered once the page starts to come in, or fails to.
    let answer = call(tab, "browsingContext.navigate", json!({"url": url, "wait": "none"})).await;
    match answer {
        Ok(_) => Ok(!within_page(&here, url)),
        Err(e) => {
            // Firefox shows a page of its own about the error next. Wait for it, so that its events don't pass for
            // the next page's.
            tab.wait_until(Duration::from_secs(1), |s| s.stops > stops).await;
            Err(navigation_error(&rules::display_url(url, &tab.policy.project), &e))
        }
    }
}

/// Whether going from `here` to `to` stays on the page and only moves to a `#fragment`.
fn within_page(here: &str, to: &str) -> bool {
    match to.split_once('#') {
        Some((page, _)) => page == here.split('#').next().unwrap_or_default(),
        None => false,
    }
}

/// Leave the page for an empty one.
pub(crate) async fn go_blank(tab: &Tab) {
    let _ = tab
        .conn
        .call_for(
            None,
            "browsingContext.navigate",
            json!({"context": tab.target, "url": "about:blank", "wait": "complete"}),
            Duration::from_secs(5),
        )
        .await;
}

pub(crate) async fn current_url(tab: &Tab) -> Option<String> {
    let ask = json!({"root": tab.target, "maxDepth": 0});
    let tree = tab.conn.call(None, "browsingContext.getTree", ask).await.ok()?;
    tree["contexts"][0]["url"].as_str().map(str::to_string)
}

/// Call a function in the page, with `this` set to the element `on` names, and return what it gives as a value.
async fn run(tab: &Tab, on: Option<&str>, function: &str, args: &[Value]) -> Result<Value, String> {
    let args = serde_json::to_string(args).unwrap_or_default();
    let declaration = format!(
        "async function(args) {{ const r = await ({function}).apply(this, JSON.parse(args)); \
         return JSON.stringify(r === undefined ? null : r); }}"
    );
    let mut params = json!({
        "functionDeclaration": declaration,
        "arguments": [{"type": "string", "value": args}],
        "target": {"context": tab.target},
        "awaitPromise": true,
    });
    if let Some(element) = on {
        params["this"] = json!({"sharedId": element});
    }
    let answer = tab.conn.call(None, "script.callFunction", params).await?;
    let result = result(&answer)?;
    let text = result["value"].as_str().unwrap_or("null");
    serde_json::from_str(text).map_err(|e| format!("the page's answer couldn't be read ({e})"))
}

/// What a script gave, or the exception it ended with.
fn result(answer: &Value) -> Result<&Value, String> {
    match answer["type"].as_str() {
        Some("exception") => Err(answer["exceptionDetails"]["text"]
            .as_str()
            .unwrap_or("the script failed")
            .to_string()),
        _ => Ok(&answer["result"]),
    }
}

pub(crate) async fn eval(tab: &Tab, expression: &str) -> Result<Value, String> {
    let expression = expression.trim().trim_end_matches(';');
    run(tab, None, &format!("() => ({expression})"), &[]).await
}

pub(crate) async fn eval_handle(tab: &Tab, expression: &str) -> Result<Option<String>, String> {
    let answer = tab
        .conn
        .call(
            None,
            "script.evaluate",
            json!({
                "expression": expression,
                "target": {"context": tab.target},
                "awaitPromise": false,
                "serializationOptions": {"maxDomDepth": 0},
            }),
        )
        .await?;
    Ok(result(&answer)?["sharedId"].as_str().map(str::to_string))
}

pub(crate) async fn call_on(tab: &Tab, handle: &str, function: &str, args: &[Value]) -> Result<Value, String> {
    run(tab, Some(handle), function, args).await
}

pub(crate) async fn click_at(tab: &Tab, x: f64, y: f64) -> Result<(), String> {
    let actions = json!([{
        "type": "pointer",
        "id": "mouse",
        "actions": [
            {"type": "pointerMove", "x": x.floor() as i64, "y": y.floor() as i64},
            {"type": "pointerDown", "button": 0},
            {"type": "pointerUp", "button": 0},
        ],
    }]);
    call(tab, "input.performActions", json!({"actions": actions}))
        .await
        .map(|_| ())
}

/// Press and release keys, one after the other. Keys that aren't characters have codes of their own (U+E007: Enter).
async fn press(tab: &Tab, keys: &str) -> Result<(), String> {
    let actions: Vec<Value> = keys
        .chars()
        .flat_map(|c| {
            [
                json!({"type": "keyDown", "value": c}),
                json!({"type": "keyUp", "value": c}),
            ]
        })
        .collect();
    let actions = json!([{"type": "key", "id": "keyboard", "actions": actions}]);
    call(tab, "input.performActions", json!({"actions": actions}))
        .await
        .map(|_| ())
}

/// Through the editor's own command, which puts all of the text in at once and tells the page, as Chromium's does;
/// a field that doesn't take that gets the keys instead.
pub(crate) async fn insert_text(tab: &Tab, handle: &str, text: &str) -> Result<(), String> {
    let done = call_on(
        tab,
        handle,
        "function(text) { return document.execCommand('insertText', false, text); }",
        &[json!(text)],
    )
    .await?;
    if done == Value::Bool(true) {
        return Ok(());
    }
    press(tab, &text.replace('\n', "\u{E007}")).await
}

pub(crate) async fn press_enter(tab: &Tab) -> Result<(), String> {
    press(tab, "\u{E007}").await
}

pub(crate) async fn screenshot(tab: &Tab, full_page: bool, max_height: u32, jpeg: bool) -> Result<Shot, String> {
    let size = eval(
        tab,
        "[document.documentElement.clientWidth || innerWidth, innerHeight, \
         Math.max(document.documentElement.scrollHeight, document.body ? document.body.scrollHeight : 0)]",
    )
    .await?;
    let number = |i: usize, or: f64| size[i].as_f64().unwrap_or(or).max(1.0);
    let (width, view_height) = (number(0, 1280.0), number(1, 800.0));
    let content_height = number(2, view_height);
    let format = if jpeg {
        json!({"type": "image/jpeg", "quality": 0.75})
    } else {
        json!({"type": "image/png"})
    };
    let mut params = json!({"format": format, "origin": "viewport"});
    let (height, cut) = if full_page {
        let h = content_height.max(view_height);
        let shown = h.min(f64::from(max_height));
        params["origin"] = json!("document");
        params["clip"] = json!({"type": "box", "x": 0, "y": 0, "width": width, "height": shown});
        (shown, h > shown)
    } else {
        (view_height, false)
    };
    let answer = call(tab, "browsingContext.captureScreenshot", params).await?;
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

/// Record one event, and say what to answer the browser, if anything.
pub(crate) fn apply(s: &mut State, event: &Event, policy: &Policy) -> Option<(&'static str, Value)> {
    let p = &event.params;
    let main = p["context"].as_str().is_some() && p["context"].as_str() == s.main_frame.as_deref();
    let url = p["url"].as_str().unwrap_or_default();
    match event.method.as_str() {
        "network.beforeRequestSent" => {
            let request = &p["request"];
            let id = request["request"].as_str().unwrap_or_default().to_string();
            let url = request["url"].as_str().unwrap_or_default().to_string();
            let answer = |method| {
                p["isBlocked"]
                    .as_bool()
                    .unwrap_or(false)
                    .then(|| (method, json!({"request": id})))
            };
            let kind = match rules::judge(&url, &policy.project, policy.allow_external, policy.scope()) {
                Verdict::Allow => {
                    let method = request["method"].as_str().unwrap_or("GET").to_string();
                    let answer = answer("network.continueRequest");
                    let counted = url.starts_with("http");
                    s.begin(id, url, method, counted);
                    return answer;
                }
                Verdict::NotLocal => Kind::Blocked,
                Verdict::OffSite => Kind::OffSite,
            };
            s.push(kind, rules::display_url(&url, &policy.project));
            let answer = answer("network.failRequest");
            // A redirect to somewhere refused: the hop before it is over too.
            s.finish(&id);
            s.refused.insert(id);
            return answer;
        }
        "network.responseStarted" => {
            let id = p["request"]["request"].as_str().unwrap_or_default();
            let response = &p["response"];
            let status = response["status"].as_u64().unwrap_or(0);
            let stream = response["mimeType"]
                .as_str()
                .is_some_and(|m| m.starts_with("text/event-stream"));
            if stream || status == 101 {
                s.uncount(id);
            }
            if status >= 400 {
                let text = response["statusText"].as_str().unwrap_or_default().to_string();
                let method = p["request"]["method"].as_str().unwrap_or("GET");
                let url = p["request"]["url"].as_str().unwrap_or_default();
                let line = format!("{status} {text} {method} {}", rules::display_url(url, &policy.project));
                s.push(Kind::Failed, line.replace("  ", " "));
                if main && p["navigation"].is_string() {
                    s.document_status = Some((status, text));
                }
            }
        }
        "network.responseCompleted" => {
            s.finish(p["request"]["request"].as_str().unwrap_or_default());
        }
        "network.fetchError" => {
            let id = p["request"]["request"].as_str().unwrap_or_default();
            let refused = s.refused.remove(id);
            let request = s.finish(id);
            let error = p["errorText"].as_str().unwrap_or("failed");
            // A page that was refused ends here: Firefox stays on the page before, and says nothing else about it.
            if refused && main && p["navigation"].is_string() {
                s.stops += 1;
            }
            // A request cut short because the page moved on isn't a problem, and a refused one is already in the log.
            let cut_short = matches!(error, "NS_BINDING_ABORTED" | "NS_ERROR_ABORT");
            if !refused
                && !cut_short
                && let Some(r) = request
            {
                let line = format!("{error} {} {}", r.method, rules::display_url(&r.url, &policy.project));
                s.push(Kind::Failed, line);
            }
        }
        "browsingContext.navigationStarted" if main => s.navigations += 1,
        // A frame inside the page. One that goes to a file is only known from this.
        "browsingContext.navigationStarted" if url.starts_with("file:") => {
            if judge(url, policy) == Verdict::OffSite {
                s.push(Kind::OffSite, rules::display_url(url, &policy.project));
                if !policy.contained {
                    s.escaped = Some(url.to_string());
                }
            }
        }
        "browsingContext.navigationCommitted" if main => {
            s.url = url.to_string();
            s.escaped = None;
        }
        "browsingContext.navigationCommitted" => {
            if let Some(file) = failed_file(url)
                && judge(&file, policy) == Verdict::Allow
            {
                s.push(Kind::Failed, not_loaded(&file, policy));
            }
        }
        "browsingContext.load" if main => {
            s.loads += 1;
            s.stops += 1;
        }
        // Firefox's page about an error never says it has loaded, only that its text is there.
        "browsingContext.domContentLoaded" if main && rules::is_error_page(url) => s.stops += 1,
        "browsingContext.navigationFailed"
        | "browsingContext.navigationAborted"
        | "browsingContext.downloadWillBegin"
            if main =>
        {
            s.stops += 1;
        }
        "browsingContext.fragmentNavigated" | "browsingContext.historyUpdated" if main => {
            s.url = url.to_string();
            s.same_document += 1;
        }
        "browsingContext.contextDestroyed" if main => {
            s.crashed = true;
            s.push(Kind::Error, "The page crashed (the browser's tab died).".into());
        }
        "browsingContext.userPromptOpened" => {
            let kind = p["type"].as_str().unwrap_or("alert");
            let message = p["message"].as_str().unwrap_or_default();
            // An alert or a "leave this page?" question is accepted so the page can go on; a confirm or prompt is
            // dismissed, which is the cautious answer.
            let accept = kind == "alert" || kind == "beforeunload";
            let answer = if accept { "accepted" } else { "dismissed" };
            s.push(Kind::Dialog, format!("{kind}({message:?}), {answer}"));
            return Some((
                "browsingContext.handleUserPrompt",
                json!({"context": p["context"], "accept": accept}),
            ));
        }
        "script.message" if p["channel"] == json!(FILES_CHANNEL) => {
            let file = p["data"]["value"].as_str().unwrap_or_default();
            if judge(file, policy) == Verdict::Allow {
                s.push(Kind::Failed, not_loaded(file, policy));
            } else {
                s.push(Kind::OffSite, rules::display_url(file, &policy.project));
            }
        }
        "log.entryAdded" => {
            let text = p["text"].as_str().unwrap_or_default();
            let at = location(&p["stackTrace"]["callFrames"][0], &policy.project);
            let level = p["level"].as_str().unwrap_or("");
            let (kind, text) = match (p["type"].as_str().unwrap_or(""), level) {
                ("javascript", "error") if is_exception(text) => (
                    Kind::Exception,
                    format!("Uncaught {}", text.trim_start_matches("uncaught exception: ")),
                ),
                (_, "error") => (Kind::Error, text.to_string()),
                (_, "warn") => (Kind::Warning, text.to_string()),
                _ => return None,
            };
            s.push(kind, format!("{text}{at}"));
        }
        _ => {}
    }
    None
}

/// The rules for a file the page loads.
fn judge(address: &str, policy: &Policy) -> Verdict {
    rules::judge(address, &policy.project, policy.allow_external, policy.scope())
}

fn not_loaded(file: &str, policy: &Policy) -> String {
    format!("{} couldn't be loaded", rules::display_url(file, &policy.project))
}

/// The file a frame couldn't show, from the address of Firefox's page about the error
/// (`about:neterror?e=fileNotFound&u=file%3A///...`).
fn failed_file(address: &str) -> Option<String> {
    if !rules::is_error_page(address) {
        return None;
    }
    let url = Url::parse(address).ok()?;
    let (_, file) = url.query_pairs().find(|(k, _)| k == "u")?;
    file.starts_with("file:").then(|| file.into_owned())
}

/// Whether an error in the log is an exception nothing caught ("TypeError: x is undefined"), rather than something
/// the browser itself has to say.
fn is_exception(text: &str) -> bool {
    let name = text.split(':').next().unwrap_or_default();
    text.starts_with("uncaught exception")
        || (!name.contains(' ') && (name.ends_with("Error") || name.ends_with("Exception")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const PROJECT: &str = "/home/me/site";

    fn policy(scope: rules::Scope) -> Policy {
        let p = Policy::new(PathBuf::from(PROJECT), false);
        p.set_scope(Some(scope));
        p
    }

    fn state() -> State {
        State {
            main_frame: Some("T".into()),
            ..State::default()
        }
    }

    fn ev(method: &str, params: Value) -> Event {
        Event {
            method: method.into(),
            params,
        }
    }

    fn sent(id: &str, url: &str) -> Event {
        ev(
            "network.beforeRequestSent",
            json!({"context": "T", "isBlocked": true, "request": {"request": id, "url": url, "method": "GET"}}),
        )
    }

    fn log(s: &State) -> Vec<(Kind, &str)> {
        s.log.iter().map(|e| (e.kind, e.text.as_str())).collect()
    }

    #[test]
    fn requests_are_checked_counted_and_answered() {
        let mut s = state();
        let p = policy(rules::Scope::Server { port: 3000 });
        let (method, params) = apply(&mut s, &sent("1", "http://localhost:3000/a.js"), &p).unwrap();
        assert_eq!((method, &params["request"]), ("network.continueRequest", &json!("1")));
        assert_eq!(s.inflight, 1);
        for (id, url) in [
            ("2", "https://cdn.example.com/x.js"),
            ("3", "http://localhost:8888/api"),
        ] {
            assert_eq!(apply(&mut s, &sent(id, url), &p).unwrap().0, "network.failRequest");
        }
        // The failure of a refused request isn't a second problem; a real one is.
        let failed = |id: &str, error: &str| {
            ev(
                "network.fetchError",
                json!({"context": "T", "errorText": error, "request": {"request": id}}),
            )
        };
        apply(&mut s, &failed("2", "NS_ERROR_ABORT"), &p);
        apply(&mut s, &failed("1", "NS_ERROR_CONNECTION_REFUSED"), &p);
        assert_eq!(s.inflight, 0);
        assert_eq!(s.stops, 0);
        assert_eq!(
            log(&s),
            [
                (Kind::Blocked, "https://cdn.example.com/x.js"),
                (Kind::OffSite, "http://localhost:8888/api"),
                (
                    Kind::Failed,
                    "NS_ERROR_CONNECTION_REFUSED GET http://localhost:3000/a.js"
                ),
            ]
        );
        // When the page itself was refused, nothing more comes to say that loading is over.
        apply(&mut s, &sent("4", "https://example.com/"), &p);
        let mut page = failed("4", "NS_ERROR_ABORT");
        page.params["navigation"] = json!("N");
        apply(&mut s, &page, &p);
        assert_eq!(s.stops, 1);
    }

    #[test]
    fn answers_streams_and_error_statuses_are_followed() {
        let mut s = state();
        let p = policy(rules::Scope::Server { port: 3000 });
        let started = |id: &str, status: u64, kind: &str, navigation: Value| {
            ev(
                "network.responseStarted",
                json!({"context": "T", "navigation": navigation,
                       "request": {"request": id, "method": "GET", "url": "http://localhost:3000/x"},
                       "response": {"status": status, "statusText": "Not Found", "mimeType": kind}}),
            )
        };
        for id in ["1", "2", "3"] {
            apply(&mut s, &sent(id, "http://localhost:3000/x"), &p);
        }
        apply(&mut s, &started("1", 200, "text/event-stream", Value::Null), &p);
        assert_eq!(s.inflight, 2);
        apply(&mut s, &started("2", 404, "text/html", Value::Null), &p);
        assert_eq!(s.document_status, None);
        apply(&mut s, &started("3", 404, "text/html", json!("N")), &p);
        assert_eq!(s.document_status, Some((404, "Not Found".into())));
        for id in ["1", "2", "3"] {
            apply(
                &mut s,
                &ev(
                    "network.responseCompleted",
                    json!({"context": "T", "request": {"request": id}}),
                ),
                &p,
            );
        }
        assert_eq!(s.inflight, 0);
        assert_eq!(s.log.len(), 2);
        assert_eq!(s.log[0].text, "404 Not Found GET http://localhost:3000/x");
    }

    #[test]
    fn files_that_do_not_load_are_reported_and_those_outside_the_project_told_apart() {
        let mut s = state();
        let mut p = policy(rules::Scope::File);
        p.contained = true;
        let message = |url: &str| {
            ev(
                "script.message",
                json!({"channel": "files", "data": {"type": "string", "value": url}, "source": {"context": "T"}}),
            )
        };
        apply(&mut s, &message("file:///home/me/site/missing.js"), &p);
        apply(&mut s, &message("file:///home/me/other/pic.png"), &p);
        // A frame: one outside the project, and one that isn't there.
        let frame = |method: &str, url: &str| ev(method, json!({"context": "F", "url": url}));
        let outside = "file:///home/me/.ssh/id_ed25519";
        apply(&mut s, &frame("browsingContext.navigationStarted", outside), &p);
        apply(
            &mut s,
            &frame(
                "browsingContext.navigationCommitted",
                "about:neterror?e=fileAccessDenied&u=file%3A///home/me/.ssh/id_ed25519&d=x",
            ),
            &p,
        );
        apply(
            &mut s,
            &frame(
                "browsingContext.navigationCommitted",
                "about:neterror?e=fileNotFound&u=file%3A///home/me/site/gone.html&d=x",
            ),
            &p,
        );
        assert_eq!(
            log(&s),
            [
                (Kind::Failed, "missing.js couldn't be loaded"),
                (Kind::OffSite, "file:///home/me/other/pic.png"),
                (Kind::OffSite, outside),
                (Kind::Failed, "gone.html couldn't be loaded"),
            ]
        );
        assert_eq!(s.escaped, None);
        // Where the sandbox doesn't keep the browser from it, the page may be showing it by now.
        p.contained = false;
        apply(&mut s, &frame("browsingContext.navigationStarted", outside), &p);
        assert_eq!(s.escaped.as_deref(), Some(outside));
    }

    #[test]
    fn loading_moving_and_error_pages_are_told_apart() {
        let mut s = state();
        let p = policy(rules::Scope::Server { port: 3000 });
        let page = |method: &str, url: &str| ev(method, json!({"context": "T", "url": url}));
        let frame = ev(
            "browsingContext.load",
            json!({"context": "F", "url": "http://localhost:3000/ad"}),
        );
        apply(
            &mut s,
            &page("browsingContext.navigationStarted", "http://localhost:3000/"),
            &p,
        );
        apply(
            &mut s,
            &page("browsingContext.navigationCommitted", "http://localhost:3000/"),
            &p,
        );
        apply(&mut s, &frame, &p);
        assert_eq!((s.navigations, s.loads, s.stops), (1, 0, 0));
        apply(&mut s, &page("browsingContext.load", "http://localhost:3000/"), &p);
        assert_eq!((s.loads, s.stops), (1, 1));
        apply(
            &mut s,
            &page("browsingContext.fragmentNavigated", "http://localhost:3000/#two"),
            &p,
        );
        assert_eq!((s.url.as_str(), s.same_document), ("http://localhost:3000/#two", 1));
        let error = "about:neterror?e=connectionFailure&u=http%3A//localhost%3A3000/";
        apply(&mut s, &page("browsingContext.domContentLoaded", error), &p);
        assert_eq!((s.loads, s.stops), (1, 2));
        assert!(within_page("http://localhost:3000/#two", "http://localhost:3000/#one"));
        assert!(!within_page("http://localhost:3000/", "http://localhost:3000/"));
        assert!(!within_page("http://localhost:3000/a", "http://localhost:3000/b#one"));
    }

    #[test]
    fn the_log_tells_exceptions_from_the_browser_s_own_words() {
        let mut s = state();
        let p = policy(rules::Scope::File);
        let entry = |kind: &str, level: &str, text: &str| {
            ev(
                "log.entryAdded",
                json!({"type": kind, "level": level, "text": text, "source": {"context": "T"},
                       "stackTrace": {"callFrames": [{"url": "file:///home/me/site/app.js", "lineNumber": 2, "columnNumber": 4}]}}),
            )
        };
        apply(&mut s, &entry("javascript", "error", "TypeError: x is undefined"), &p);
        apply(&mut s, &entry("javascript", "error", "uncaught exception: 42"), &p);
        apply(
            &mut s,
            &entry("javascript", "error", "Firefox can’t reach: the server"),
            &p,
        );
        apply(&mut s, &entry("console", "error", "bad 3"), &p);
        apply(&mut s, &entry("console", "warn", "careful"), &p);
        apply(&mut s, &entry("console", "info", "hello"), &p);
        let at = " (app.js:3:5)";
        let want = [
            (Kind::Exception, format!("Uncaught TypeError: x is undefined{at}")),
            (Kind::Exception, format!("Uncaught 42{at}")),
            (Kind::Error, format!("Firefox can’t reach: the server{at}")),
            (Kind::Error, format!("bad 3{at}")),
            (Kind::Warning, format!("careful{at}")),
        ];
        let got: Vec<(Kind, String)> = s.log.iter().map(|e| (e.kind, e.text.clone())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn dialogs_are_answered_in_the_page_they_belong_to() {
        let mut s = state();
        let p = policy(rules::Scope::File);
        let ask = |kind: &str| {
            ev(
                "browsingContext.userPromptOpened",
                json!({"context": "F", "type": kind, "message": "Delete?"}),
            )
        };
        let (method, params) = apply(&mut s, &ask("confirm"), &p).unwrap();
        assert_eq!(method, "browsingContext.handleUserPrompt");
        assert_eq!(params, json!({"context": "F", "accept": false}));
        assert_eq!(apply(&mut s, &ask("alert"), &p).unwrap().1["accept"], true);
        assert_eq!(s.log[0].text, "confirm(\"Delete?\"), dismissed");
    }
}
