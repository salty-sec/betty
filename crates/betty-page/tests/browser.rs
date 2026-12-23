//! The page tools with a real browser: a project page and a small server on this computer. Every test runs with the
//! browser the tools would pick (set BETTY_BROWSER to choose one) and with Firefox, where that is another one, since
//! the two kinds are driven in different ways. Skipped, with a note, when there is no browser. CI's Ubuntu runners
//! have Google Chrome and Firefox.
//!
//! The browser's own sandbox is turned off here: the tests are about the tools, and the sandbox depends on how the
//! machine is set up (user namespaces, a setuid helper) more than on anything in this crate.

#![cfg(unix)]

use betty_core::{ToolCtx, ToolOutput};
use betty_page::{PageConfig, Pages};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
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

fn browsers() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = [None, Some(Path::new("firefox"))]
        .into_iter()
        .filter_map(|b| betty_page::find_browser(b).ok())
        .collect();
    found.dedup();
    if found.is_empty() {
        eprintln!("skipped: no browser found (set BETTY_BROWSER to run these tests)");
    }
    found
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
    let start = std::time::Instant::now();
    let out = tokio::time::timeout(Duration::from_secs(60), tool.call(&args, &ctx))
        .await
        .expect("a page tool hung");
    eprintln!("  {} {args}: {:.1?}", tool.spec().name, start.elapsed());
    out
}

/// A sandbox that can't hold a browser: with a private localhost that has a server on every port, or with an empty
/// network for each command.
struct NoRoom {
    localhost: bool,
}

impl betty_page::Containment for NoRoom {
    fn has_localhost(&self) -> bool {
        self.localhost
    }
    fn servers_can_be_opened(&self) -> bool {
        self.localhost
    }
    fn serves(&self, _port: u16) -> bool {
        self.localhost
    }
    fn computer_serves(&self, _port: u16) -> bool {
        false
    }
    fn browser(&self, _: &Path, _: &[PathBuf], _: &[PathBuf], _: bool) -> Option<std::process::Command> {
        None
    }
    fn connect(&self, _port: u16) -> Option<std::process::Command> {
        None
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_that_does_not_start_contained_still_shows_the_project_s_files() {
    for browser in browsers() {
        let dir = project("uncontained");
        // A frame that shows a file from outside the project, which nothing but the page check can stop in Firefox.
        let secret = dir.with_extension("secret.html");
        std::fs::write(&secret, "<p>the secret words</p>").unwrap();
        let target = url::Url::from_file_path(&secret).unwrap();
        std::fs::write(
            dir.join("framed.html"),
            format!("<!doctype html><title>Framed</title><p>Mine</p><iframe src=\"{target}\"></iframe>"),
        )
        .unwrap();
        let mut config = PageConfig::new(&dir);
        config.browser = Some(browser);
        config.sandbox = Some(false);
        let pages = Arc::new(Pages::contained(config, Arc::new(NoRoom { localhost: true })));
        for _ in 0..2 {
            let out = call(&pages, "read_page", json!({"url": "http://localhost:8000/"})).await;
            assert!(out.is_error && out.text.contains("can't get to it"), "{}", out.text);
        }
        let out = call(&pages, "read_page", json!({"url": "clean.html"})).await;
        assert!(!out.is_error && out.text.contains("Fine."), "{}", out.text);
        for tool in ["look_at_page", "read_page"] {
            let out = call(&pages, tool, json!({"url": "framed.html"})).await;
            assert!(!out.text.contains("the secret words"), "{}", out.text);
            // Chromium refuses the frame; Firefox can't, so the whole page is withheld.
            assert!(out.text.contains("secret.html"), "{}", out.text);
            assert!(out.is_error || out.text.contains("not this page's own"), "{}", out.text);
        }
        let _ = std::fs::remove_file(&secret);
        pages.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn where_no_server_can_be_opened_the_model_is_not_told_to_start_one() {
    for browser in browsers() {
        let dir = project("no-servers");
        std::fs::write(
            dir.join("fetch.html"),
            "<!doctype html><title>Fetch</title><script>fetch('data.json')</script>",
        )
        .unwrap();
        std::fs::write(dir.join("data.json"), "{}").unwrap();
        let mut config = PageConfig::new(&dir);
        config.browser = Some(browser);
        config.sandbox = Some(false);
        let pages = Arc::new(Pages::contained(config, Arc::new(NoRoom { localhost: false })));
        for (tool, url) in [("read_page", "http://localhost:8000/"), ("look_at_page", "fetch.html")] {
            let out = call(&pages, tool, json!({"url": url})).await;
            assert!(out.text.contains("can't be opened on this computer"), "{}", out.text);
            assert!(
                !out.text.contains("Start the server first") && !out.text.contains("http.server"),
                "{}",
                out.text
            );
        }
        let out = call(&pages, "read_page", json!({"url": "clean.html"})).await;
        assert!(!out.is_error && out.text.contains("Fine."), "{}", out.text);
        pages.shutdown().await;
    }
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
    for browser in browsers() {
        eprintln!("with {}", browser.display());
        use_a_page(browser).await;
    }
}

async fn use_a_page(browser: PathBuf) {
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

    // A page opened as a file can't fetch the one beside it, in the person's browser or here, and the model is told
    // what to do about it.
    std::fs::write(
        dir.join("fetch.html"),
        "<!doctype html><title>Fetch</title><p id=o>waiting</p>\
         <script>fetch('clean.html').then(() => o.textContent = 'got it', () => o.textContent = 'refused')</script>",
    )
    .unwrap();
    let out = call(&pages, "read_page", json!({"url": "fetch.html"})).await;
    assert!(out.text.contains("refused"), "{}", out.text);
    assert!(out.text.contains("Serve the folder instead"), "{}", out.text);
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
    for browser in browsers() {
        eprintln!("with {}", browser.display());
        use_a_server(browser).await;
    }
}

async fn use_a_server(browser: PathBuf) {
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

/// A server on this computer that only counts the requests it gets, standing in for a service a page must not
/// reach (a model server, a notebook server).
async fn counter() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let counted = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                    .await;
            });
        }
    });
    (port, hits)
}

/// A server on this computer that answers every request with `page`.
async fn serve_page(page: String) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let page = page.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_that_moves_itself_out_of_the_project_shows_nothing_from_there() {
    for browser in browsers() {
        eprintln!("with {}", browser.display());
        leave_the_project(browser).await;
    }
}

async fn leave_the_project(browser: PathBuf) {
    let dir = project("leave");
    // A file beside the project, which no page in it may show.
    let secret = dir.with_extension("secret.txt");
    std::fs::write(&secret, "the secret words").unwrap();
    let target = url::Url::from_file_path(&secret).unwrap();
    std::fs::write(
        dir.join("leave.html"),
        format!("<!doctype html><title>Leaving</title><script>location.replace('{target}')</script>"),
    )
    .unwrap();
    let mut config = PageConfig::new(&dir);
    config.browser = Some(browser);
    config.sandbox = Some(false);
    // Even with outside requests allowed.
    config.allow_external = true;
    let pages = Arc::new(Pages::new(config));
    for tool in ["read_page", "look_at_page"] {
        let out = call(&pages, tool, json!({"url": "leave.html"})).await;
        assert!(!out.text.contains("the secret words"), "{}", out.text);
        // Either the request check refused the move (the browser shows its error page) or the page check caught it.
        assert!(
            (out.is_error && out.text.contains("may not show")) || out.text.contains("blocked"),
            "{}",
            out.text
        );
        let again = call(&pages, "read_page", json!({})).await;
        assert!(!again.text.contains("the secret words"), "{}", again.text);
    }
    let _ = std::fs::remove_file(&secret);
    pages.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_never_reach_other_local_servers() {
    for browser in browsers() {
        eprintln!("with {}", browser.display());
        reach_for_other_servers(browser).await;
    }
}

async fn reach_for_other_servers(browser: PathBuf) {
    use std::sync::atomic::Ordering;
    let dir = project("ports");
    let (other, hits) = counter().await;
    let reach = format!(
        "<img src=\"http://127.0.0.1:{other}/ping.png\">\
         <script>fetch('http://localhost:{other}/api/generate', {{method: 'POST', body: 'x', mode: 'no-cors'}})\
         .catch(() => {{}});</script>"
    );
    std::fs::write(
        dir.join("reach.html"),
        format!("<!doctype html><title>Reach</title>{reach}"),
    )
    .unwrap();
    let pages = pages(&dir, browser);

    // A page opened as a file reaches no local port, whether looked at or checked after an edit.
    let out = call(&pages, "look_at_page", json!({"url": "reach.html"})).await;
    assert!(
        out.text.contains("blocked (not this page's own files or server)"),
        "{}",
        out.text
    );
    let problems = pages.page_errors(&dir.join("reach.html")).await.unwrap();
    assert!(
        problems.iter().any(|p| p.contains("not this page's own")),
        "{problems:?}"
    );

    // A page served on one port reaches that port only.
    let port = serve_page(format!("<!doctype html><title>Served</title>{reach}")).await;
    let out = call(&pages, "read_page", json!({"url": format!("http://localhost:{port}/")})).await;
    assert!(out.text.contains("\"Served\""), "{}", out.text);
    assert!(
        out.text.contains("blocked (not this page's own files or server)"),
        "{}",
        out.text
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 0, "a page reached another local server");
    pages.shutdown().await;
}
