//! The page tools with a real Chromium-family browser: a project page and a small server on this computer. Skipped,
//! with a note, when no browser is found (set BETTY_BROWSER to point at one). CI's Ubuntu runners have Google Chrome.
//!
//! The browser's own sandbox is turned off here: the tests are about the tools, and the sandbox depends on how the
//! machine is set up (user namespaces, a setuid helper) more than on anything in this crate.

#![cfg(unix)]

use betty_core::{ToolCtx, ToolOutput};
use betty_page::{PageConfig, Pages};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PAGE: &str = r#"<!doctype html>
<html><head><title>Greeter</title>
<script src="https://example.com/outside.js"></script>
</head><body>
<h1>Greeter</h1>
<p id="out">Nobody yet.</p>
<label>Name <input id="name"></label>
<button id="add" onclick="document.getElementById('out').textContent = 'Hello, ' + document.getElementById('name').value">Add</button>
<select id="color"><option>Red</option><option>Blue</option></select>
<a href="https://example.com/">Away</a>
<script>console.error('on purpose'); setTimeout(() => { throw new Error('late failure'); }, 10);</script>
</body></html>"#;

fn browser_or_skip() -> Option<PathBuf> {
    match betty_page::find_browser(None) {
        Ok(path) => Some(path),
        Err(_) => {
            eprintln!("skipped: no Chromium-family browser found (set BETTY_BROWSER to run these tests)");
            None
        }
    }
}

fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "page-browser-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.html"), PAGE).unwrap();
    std::fs::write(
        dir.join("clean.html"),
        "<!doctype html><title>Clean</title><p>Fine.</p>",
    )
    .unwrap();
    dir
}

fn pages(project: &PathBuf, browser: PathBuf) -> Arc<Pages> {
    let mut config = PageConfig::new(project);
    config.browser = Some(browser);
    config.sandbox = Some(false);
    Arc::new(Pages::new(config))
}

async fn call(pages: &Arc<Pages>, tool: &str, args: Value) -> ToolOutput {
    let tools = betty_page::tools(pages.clone());
    let tool = tools.iter().find(|t| t.spec().name == tool).unwrap();
    let ctx = ToolCtx {
        timeout: Duration::from_secs(60),
        ..ToolCtx::default()
    };
    tokio::time::timeout(Duration::from_secs(60), tool.call(&args, &ctx))
        .await
        .expect("a page tool hung")
}

/// The number read_page gave the element whose line contains `text`.
fn number_of(reading: &str, text: &str) -> u64 {
    let line = reading
        .lines()
        .find(|l| l.contains(text))
        .unwrap_or_else(|| panic!("no line with {text:?} in:\n{reading}"));
    let start = line.find('[').unwrap() + 1;
    let end = line[start..].find(']').unwrap() + start;
    line[start..end].parse().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_page_can_be_looked_at_read_and_used() {
    let Some(browser) = browser_or_skip() else { return };
    let dir = project("flow");
    let pages = pages(&dir, browser);

    let out = call(&pages, "look_at_page", json!({"url": "index.html"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.starts_with("Page: index.html \"Greeter\""), "{}", out.text);
    assert!(out.text.contains("error: on purpose"), "{}", out.text);
    assert!(out.text.contains("late failure"), "{}", out.text);
    assert!(
        out.text.contains("blocked (not local): https://example.com/outside.js"),
        "{}",
        out.text
    );
    assert_eq!(out.images.len(), 1);
    assert!(out.images[0].data.starts_with("iVBOR"), "not a PNG");

    let reading = call(&pages, "read_page", json!({})).await;
    assert!(!reading.is_error, "{}", reading.text);
    assert!(reading.text.contains("# Greeter"), "{}", reading.text);
    assert!(reading.text.contains("Nobody yet."), "{}", reading.text);
    assert!(
        reading.text.contains("select \"\" = \"Red\"") || reading.text.contains("select = \"Red\""),
        "{}",
        reading.text
    );
    let name = number_of(&reading.text, "textbox \"Name\"");
    let add = number_of(&reading.text, "button \"Add\"");
    let color = number_of(&reading.text, "select");

    let out = call(&pages, "type", json!({"ref": name, "text": "Ada"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("now holds \"Ada\""), "{}", out.text);

    let out = call(&pages, "click", json!({"ref": add})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        out.text.contains("Clicked [") && out.text.contains("The page's text changed."),
        "{}",
        out.text
    );

    let out = call(&pages, "type", json!({"ref": color, "text": "blue"})).await;
    assert!(out.text.contains("now shows \"Blue\""), "{}", out.text);

    let reading = call(&pages, "read_page", json!({})).await;
    assert!(reading.text.contains("Hello, Ada"), "{}", reading.text);

    // A link to the internet is refused when clicked, and the click says so.
    let away = number_of(&reading.text, "link \"Away\"");
    let out = call(&pages, "click", json!({"ref": away})).await;
    assert!(
        out.text.contains("blocked (not local): https://example.com/"),
        "{}",
        out.text
    );

    let out = call(&pages, "click", json!({"selector": "#nothing-here"})).await;
    assert!(
        out.is_error && out.text.contains("Nothing on the page matches"),
        "{}",
        out.text
    );

    let problems = pages.page_errors(&dir.join("clean.html")).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let problems = pages.page_errors(&dir.join("index.html")).await.unwrap();
    assert!(problems.iter().any(|p| p.contains("on purpose")), "{problems:?}");

    pages.shutdown().await;
    assert!(!pages.is_running().await);
}

/// A tiny server on this computer: `/` has a form that goes to `/done`.
async fn serve() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, body) = if path == "/" {
                    (
                        "200 OK",
                        "<!doctype html><title>Form</title><form action=/done><input name=q placeholder=Search></form>",
                    )
                } else if path.starts_with("/done") {
                    ("200 OK", "<!doctype html><title>Done</title><p>Searched.</p>")
                } else {
                    ("404 Not Found", "nothing here")
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn a_local_server_can_be_used() {
    let Some(browser) = browser_or_skip() else { return };
    let dir = project("server");
    let pages = pages(&dir, browser);
    let port = serve().await;

    let reading = call(&pages, "read_page", json!({"url": format!("localhost:{port}")})).await;
    assert!(!reading.is_error, "{}", reading.text);
    assert!(reading.text.contains("\"Form\""), "{}", reading.text);
    let field = number_of(&reading.text, "textbox \"Search\"");
    let out = call(&pages, "type", json!({"ref": field, "text": "cats", "submit": true})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("Pressed Enter."), "{}", out.text);
    assert!(
        out.text.contains("moved to") && out.text.contains("/done?q=cats"),
        "{}",
        out.text
    );

    let out = call(
        &pages,
        "look_at_page",
        json!({"url": format!("http://127.0.0.1:{port}/missing")}),
    )
    .await;
    assert!(out.text.contains("The server answered 404"), "{}", out.text);

    // Nothing listening: the model is told to start the server.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let out = call(
        &pages,
        "read_page",
        json!({"url": format!("http://127.0.0.1:{closed}/")}),
    )
    .await;
    assert!(out.is_error && out.text.contains("Start the server"), "{}", out.text);
    pages.shutdown().await;
}
