//! Driving a Chromium-family browser: the commands and events of the DevTools protocol, behind what `tab.rs` offers.

use crate::{
    conn::{Conn, Event},
    rules,
    tab::{Kind, Policy, SAME_TAB_SCRIPT, Shot, State, Tab, location, navigation_error},
};
use serde_json::{Value, json};
use std::time::Duration;

/// Open a new tab and attach to it. Returns its target and the session its commands and events carry.
pub(crate) async fn new_tab(conn: &Conn) -> Result<(String, String), String> {
    let created = conn
        .call(None, "Target.createTarget", json!({"url": "about:blank"}))
        .await?;
    let target = created["targetId"].as_str().unwrap_or_default().to_string();
    let attached = conn
        .call(
            None,
            "Target.attachToTarget",
            json!({"targetId": target, "flatten": true}),
        )
        .await?;
    let session = attached["sessionId"].as_str().unwrap_or_default().to_string();
    Ok((target, session))
}

/// Switch on what the tools need in a new tab.
pub(crate) async fn prepare(tab: &Tab) -> Result<(), String> {
    // Every request stops for a check before it goes out (see [`apply`]), outside requests allowed or not: files
    // outside the project and other local ports are refused either way.
    call(
        tab,
        "Fetch.enable",
        json!({"patterns": [{"urlPattern": "*", "requestStage": "Request"}]}),
    )
    .await?;
    for method in ["Page.enable", "Runtime.enable", "Network.enable", "Log.enable"] {
        call(tab, method, json!({})).await?;
    }
    // Pages being worked on change all the time; a cached copy would show the old version.
    call(tab, "Network.setCacheDisabled", json!({"cacheDisabled": true})).await?;
    call(
        tab,
        "Page.addScriptToEvaluateOnNewDocument",
        json!({"source": SAME_TAB_SCRIPT}),
    )
    .await?;
    Ok(())
}

async fn call(tab: &Tab, method: &str, params: Value) -> Result<Value, String> {
    tab.conn.call(Some(&tab.session), method, params).await
}

pub(crate) async fn close(tab: &Tab) {
    let _ = tab
        .conn
        .call_for(
            None,
            "Target.closeTarget",
            json!({"targetId": tab.target}),
            Duration::from_secs(5),
        )
        .await;
}

pub(crate) async fn set_size(tab: &Tab, width: u32, height: u32) -> Result<(), String> {
    call(
        tab,
        "Emulation.setDeviceMetricsOverride",
        json!({"width": width, "height": height, "deviceScaleFactor": 1, "mobile": false}),
    )
    .await
    .map(|_| ())
}

/// Go to `url`. Returns whether that loads a page (a move within the open one doesn't).
pub(crate) async fn navigate(tab: &Tab, url: &str) -> Result<bool, String> {
    let answer = call(tab, "Page.navigate", json!({"url": url})).await?;
    if let Some(error) = answer["errorText"].as_str().filter(|e| !e.is_empty()) {
        return Err(navigation_error(&rules::display_url(url, &tab.policy.project), error));
    }
    Ok(answer.get("loaderId").and_then(Value::as_str).is_some())
}

/// Leave the page for an empty one.
pub(crate) async fn go_blank(tab: &Tab) {
    let _ = tab
        .conn
        .call_for(
            Some(&tab.session),
            "Page.navigate",
            json!({"url": "about:blank"}),
            Duration::from_secs(5),
        )
        .await;
}

pub(crate) async fn current_url(tab: &Tab) -> Option<String> {
    let tree = call(tab, "Page.getFrameTree", json!({})).await.ok()?;
    let frame = &tree["frameTree"]["frame"];
    let mut url = frame["url"].as_str()?.to_string();
    if let Some(fragment) = frame["urlFragment"].as_str() {
        url.push_str(fragment);
    }
    Some(url)
}

pub(crate) async fn eval(tab: &Tab, expression: &str) -> Result<Value, String> {
    let answer = call(
        tab,
        "Runtime.evaluate",
        json!({"expression": expression, "returnByValue": true, "awaitPromise": true}),
    )
    .await?;
    result_value(answer)
}

pub(crate) async fn eval_handle(tab: &Tab, expression: &str) -> Result<Option<String>, String> {
    let answer = call(
        tab,
        "Runtime.evaluate",
        json!({"expression": expression, "returnByValue": false}),
    )
    .await?;
    if let Some(details) = answer.get("exceptionDetails") {
        return Err(exception_text(details));
    }
    Ok(answer["result"]["objectId"].as_str().map(str::to_string))
}

pub(crate) async fn call_on(tab: &Tab, handle: &str, function: &str, args: &[Value]) -> Result<Value, String> {
    let arguments: Vec<Value> = args.iter().map(|a| json!({"value": a})).collect();
    let answer = call(
        tab,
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

pub(crate) async fn click_at(tab: &Tab, x: f64, y: f64) -> Result<(), String> {
    call(
        tab,
        "Input.dispatchMouseEvent",
        json!({"type": "mouseMoved", "x": x, "y": y}),
    )
    .await?;
    for kind in ["mousePressed", "mouseReleased"] {
        call(
            tab,
            "Input.dispatchMouseEvent",
            json!({"type": kind, "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1}),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn insert_text(tab: &Tab, text: &str) -> Result<(), String> {
    call(tab, "Input.insertText", json!({"text": text})).await.map(|_| ())
}

pub(crate) async fn press_enter(tab: &Tab) -> Result<(), String> {
    let key = json!({"key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "nativeVirtualKeyCode": 13});
    let mut down = key.clone();
    down["type"] = json!("keyDown");
    down["text"] = json!("\r");
    let mut up = key;
    up["type"] = json!("keyUp");
    call(tab, "Input.dispatchKeyEvent", down).await?;
    call(tab, "Input.dispatchKeyEvent", up).await?;
    Ok(())
}

pub(crate) async fn screenshot(tab: &Tab, full_page: bool, max_height: u32, jpeg: bool) -> Result<Shot, String> {
    let metrics = call(tab, "Page.getLayoutMetrics", json!({})).await?;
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
    let answer = call(tab, "Page.captureScreenshot", params).await?;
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
            let text = |v: &Value, or: &str| v.as_str().unwrap_or(or).to_string();
            let kind = p["type"].as_str().unwrap_or("");
            s.begin(
                text(&p["requestId"], ""),
                text(&p["request"]["url"], ""),
                text(&p["request"]["method"], "GET"),
                !matches!(kind, "EventSource" | "WebSocket" | "Ping" | "Prefetch"),
            );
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
            s.finish(p["requestId"].as_str().unwrap_or_default());
        }
        "Network.loadingFailed" => {
            let request = s.finish(p["requestId"].as_str().unwrap_or_default());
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
}
