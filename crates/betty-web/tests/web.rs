//! The web tools against a small HTTP server on this machine that serves canned answers. No test reaches the real
//! network: every address is 127.0.0.1 (or `localhost`, for the redirect to another site).

use betty_core::{Tool, ToolCtx, ToolKind, ToolOutput};
use betty_web::{WebConfig, WebGetTool, WebSearchTool, tools};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// One canned answer: the status line's code and reason, the headers, and the body. `length: false` leaves out the
/// Content-Length header, so the body ends when the connection closes.
#[derive(Clone)]
struct Reply {
    status: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    length: bool,
    /// Never answer: hold the connection open (for the timeout test).
    hang: bool,
}

impl Reply {
    fn ok(content_type: &str, body: impl Into<Vec<u8>>) -> Reply {
        Reply {
            status: "200 OK",
            headers: vec![("Content-Type".into(), content_type.into())],
            body: body.into(),
            length: true,
            hang: false,
        }
    }
    fn status(mut self, status: &'static str) -> Reply {
        self.status = status;
        self
    }
    fn redirect(to: &str) -> Reply {
        Reply {
            status: "302 Found",
            headers: vec![("Location".into(), to.into())],
            body: Vec::new(),
            length: true,
            hang: false,
        }
    }
    fn without_length(mut self) -> Reply {
        self.length = false;
        self
    }
}

type Handler = Arc<dyn Fn(&str) -> Reply + Send + Sync>;

/// A server on a free port of 127.0.0.1 that answers every request with `handler(path and query)`. It records the
/// request lines it saw. It runs until the test's runtime ends.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    async fn start(handler: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let handler: Handler = Arc::new(handler);
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let log = log.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).to_string();
                    let request_line = head.lines().next().unwrap_or("").to_string();
                    let target = request_line.split(' ').nth(1).unwrap_or("/").to_string();
                    log.lock().unwrap().push(head.clone());
                    let reply = handler(&target);
                    if reply.hang {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                    let mut out = format!("HTTP/1.1 {}\r\nConnection: close\r\n", reply.status);
                    for (k, v) in &reply.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    if reply.length {
                        out.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
                    }
                    out.push_str("\r\n");
                    let _ = socket.write_all(out.as_bytes()).await;
                    let _ = socket.write_all(&reply.body).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Server { port, seen }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

async fn get(tool: &WebGetTool, args: Value) -> ToolOutput {
    tool.call(&args, &ToolCtx::default()).await
}

fn web_get() -> WebGetTool {
    WebGetTool::new(&WebConfig::default())
}

#[tokio::test]
async fn a_page_is_read_as_marked_text() {
    let server = Server::start(|_| {
        Reply::ok(
            "text/html; charset=utf-8",
            "<html><head><title>Docs</title><script>var x = 1;</script></head><body><nav>Home | About</nav>\
             <main><h1>Getting started</h1><p>Install it with <code>cargo add x</code>, then read the \
             <a href=\"/guide\">guide</a>.</p><ul><li>One</li><li>Two</li></ul></main><footer>(c) 2026</footer>\
             </body></html>",
        )
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/start")})).await;
    assert!(!out.is_error, "{}", out.text);
    let url = server.url("/start");
    assert!(out.text.starts_with(&format!("URL: {url}\n")), "{}", out.text);
    let page = format!(
        "Page text from {url}:\n\nTitle: Docs\n\n# Getting started\n\nInstall it with `cargo add x`, then read the \
         [guide]({}).\n\n- One\n- Two\n\n[End of page text.]",
        server.url("/guide")
    );
    assert!(out.text.ends_with(&page), "{}", out.text);
    assert!(!out.text.contains("var x") && !out.text.contains("Home") && !out.text.contains("(c)"));
    let request = &server.requests()[0];
    assert!(request.contains("user-agent: betty-web/"), "{request}");
}

#[tokio::test]
async fn text_and_json_come_back_as_they_are() {
    let server = Server::start(|path| match path {
        "/data.json" => Reply::ok("application/json", "{\"a\": [1, 2]}"),
        _ => Reply::ok("text/markdown", "# Title\r\n\r\n*Some* markdown <b>kept</b>."),
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/data.json")})).await;
    assert!(
        out.text.contains(":\n\n{\"a\": [1, 2]}\n\n[End of page text.]"),
        "{}",
        out.text
    );
    let out = get(&web_get(), json!({"url": server.url("/README.md")})).await;
    assert!(
        out.text.contains("# Title\n\n*Some* markdown <b>kept</b>."),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn redirects_on_the_same_site_are_followed_and_shown() {
    let server = Server::start(|path| match path {
        "/old" => Reply::redirect("/middle"),
        "/middle" => Reply::redirect("new?x=1"),
        _ => Reply::ok("text/plain", "moved here"),
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/old")})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.starts_with(&format!(
        "URL: {}\nRedirected from: {}\n",
        server.url("/new?x=1"),
        server.url("/old")
    )));
    assert!(out.text.contains("moved here"));
}

#[tokio::test]
async fn endless_redirects_stop() {
    let server = Server::start(|path| {
        let n: u32 = path.trim_start_matches("/r").parse().unwrap_or(0);
        Reply::redirect(&format!("/r{}", n + 1))
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/r0")})).await;
    assert!(out.is_error);
    assert!(out.text.contains("redirected more than 5 times"), "{}", out.text);
    assert_eq!(server.requests().len(), 6, "the first request and five redirects");
}

#[tokio::test]
async fn a_redirect_to_another_site_is_not_followed() {
    let server = Server::start(|path| match path {
        "/go" => Reply::redirect("http://localhost:9/elsewhere"),
        _ => Reply::ok("text/plain", "should not be read"),
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/go")})).await;
    assert!(out.is_error);
    assert!(out.text.contains("http://localhost:9/elsewhere"), "{}", out.text);
    assert!(out.text.contains("call again with that address"), "{}", out.text);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn large_responses_are_refused() {
    let server = Server::start(|path| {
        let reply = Reply::ok("text/plain", vec![b'a'; 5_000]);
        if path == "/chunked" {
            reply.without_length()
        } else {
            reply
        }
    })
    .await;
    let tool = WebGetTool::new(&WebConfig {
        max_bytes: 1_000,
        ..WebConfig::default()
    });
    let out = get(&tool, json!({"url": server.url("/sized")})).await;
    assert!(out.is_error);
    assert!(
        out.text.contains("is 5.0 KB, larger than the 1.0 KB limit"),
        "{}",
        out.text
    );
    let out = get(&tool, json!({"url": server.url("/chunked")})).await;
    assert!(out.is_error);
    assert!(out.text.contains("larger than the 1.0 KB limit"), "{}", out.text);
}

#[tokio::test]
async fn binary_files_are_refused_with_their_type_and_size() {
    let server = Server::start(|path| match path {
        "/logo.png" => Reply::ok("image/png", vec![0x89, b'P', b'N', b'G', 0, 0, 0, 0]),
        "/paper" => Reply::ok("application/octet-stream", b"%PDF-1.7\n\0\0binary".to_vec()),
        _ => Reply::ok("application/pdf", vec![0u8; 2_500]),
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/logo.png")})).await;
    assert!(out.is_error);
    assert!(out.text.contains("is a picture (image/png, 8 bytes)"), "{}", out.text);
    let out = get(&web_get(), json!({"url": server.url("/doc.pdf")})).await;
    assert!(out.text.contains("is a PDF (application/pdf, 2.5 KB)"), "{}", out.text);
    let out = get(&web_get(), json!({"url": server.url("/paper")})).await;
    assert!(
        out.text.contains("is a PDF (application/octet-stream, 17 bytes)"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn charsets_are_decoded() {
    let server = Server::start(|path| match path {
        "/latin1" => Reply::ok("text/plain; charset=ISO-8859-1", b"caf\xe9 cr\xe8me".to_vec()),
        "/cyrillic" => Reply::ok(
            "text/html",
            b"<html><head><meta charset=\"windows-1251\"></head><body><p>\xcf\xf0\xe8\xe2\xe5\xf2</p></body></html>"
                .to_vec(),
        ),
        _ => {
            // UTF-16 with its byte order mark, and no charset in the header.
            let mut body = vec![0xFF, 0xFE];
            body.extend("héllo".encode_utf16().flat_map(u16::to_le_bytes));
            Reply::ok("text/plain", body)
        }
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/latin1")})).await;
    assert!(out.text.contains("café crème"), "{}", out.text);
    let out = get(&web_get(), json!({"url": server.url("/cyrillic")})).await;
    assert!(out.text.contains("Привет"), "{}", out.text);
    let out = get(&web_get(), json!({"url": server.url("/utf16")})).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("héllo"), "{}", out.text);
}

#[tokio::test]
async fn long_pages_are_read_in_parts() {
    let body: String = (0..400)
        .map(|i| format!("Line {i:03} of the long text file.\n"))
        .collect();
    let server = Server::start(move |_| Reply::ok("text/plain", body.clone())).await;
    let out = get(&web_get(), json!({"url": server.url("/long"), "max_chars": 1000})).await;
    assert!(out.text.contains("Characters 0 to "), "{}", out.text);
    let next = out.text.split("start=").nth(1).unwrap();
    let next: u64 = next.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().unwrap();
    let out2 = get(
        &web_get(),
        json!({"url": server.url("/long"), "start": next, "max_chars": "1000"}),
    )
    .await;
    let first_line = out2.text.split(":\n\n").nth(1).unwrap().lines().next().unwrap();
    assert!(
        first_line.starts_with("Line "),
        "parts start on a fresh line: {}",
        out2.text
    );
    let past = get(&web_get(), json!({"url": server.url("/long"), "start": 1_000_000})).await;
    assert!(past.is_error && past.text.contains("past the end"), "{}", past.text);
}

#[tokio::test]
async fn error_pages_are_errors_with_an_excerpt() {
    let server = Server::start(|_| {
        Reply::ok(
            "text/html",
            "<html><body><h1>Not here</h1><p>No such page.</p></body></html>",
        )
        .status("404 Not Found")
    })
    .await;
    let out = get(&web_get(), json!({"url": server.url("/missing")})).await;
    assert!(out.is_error);
    assert!(
        out.text.starts_with("The server answered 404 Not Found"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("Page text from") && out.text.contains("No such page."),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn a_server_that_never_answers_times_out() {
    let server = Server::start(|_| Reply {
        hang: true,
        ..Reply::ok("text/plain", "")
    })
    .await;
    let tool = WebGetTool::new(&WebConfig {
        timeout: Duration::from_millis(500),
        ..WebConfig::default()
    });
    let started = std::time::Instant::now();
    let out = get(&tool, json!({"url": server.url("/slow")})).await;
    assert!(out.is_error);
    assert!(out.text.contains("took too long"), "{}", out.text);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn bad_addresses_are_refused_before_any_request() {
    for (url, says) in [
        ("file:///etc/passwd", "isn't an http or https address"),
        ("ftp://example.com/x", "isn't an http or https address"),
        ("http://", "isn't a valid web address"),
    ] {
        let out = get(&web_get(), json!({"url": url})).await;
        assert!(out.is_error && out.text.contains(says), "{url}: {}", out.text);
    }
    let out = get(&web_get(), json!({})).await;
    assert!(out.is_error && out.text.contains("\"url\" argument is missing"));
}

fn searxng_answer() -> String {
    json!({
        "query": "rust",
        "results": [
            {"title": "The Rust Programming Language", "url": "https://www.rust-lang.org/", "content": "A language empowering everyone."},
            {"title": "Rust (video game)", "url": "https://rust.facepunch.com/", "content": "Survive."}
        ],
        "answers": [],
        "suggestions": ["rust book"],
        "unresponsive_engines": []
    })
    .to_string()
}

#[tokio::test]
async fn search_asks_searxng_for_json_and_lists_results() {
    let server = Server::start(|_| Reply::ok("application/json", searxng_answer())).await;
    let tool = WebSearchTool::new(&server.url(""), &WebConfig::default());
    let out = tool
        .call(
            &json!({"query": "rust", "count": 1, "categories": "it", "language": "en"}),
            &ToolCtx::default(),
        )
        .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        out.text,
        "Search results for \"rust\":\n\n1. The Rust Programming Language\n   https://www.rust-lang.org/\n   A \
         language empowering everyone.\n\nRelated searches: rust book"
    );
    let request = &server.requests()[0];
    assert!(
        request.starts_with("GET /search?q=rust&format=json&categories=it&language=en HTTP/1.1"),
        "{request}"
    );
}

#[tokio::test]
async fn search_explains_a_searxng_without_json() {
    let server = Server::start(|path| {
        if path.contains("html-instead") {
            Reply::ok("text/html", "<!DOCTYPE html><html><body>SearXNG</body></html>")
        } else {
            Reply::ok("text/html", "Forbidden").status("403 Forbidden")
        }
    })
    .await;
    let tool = WebSearchTool::new(&server.url(""), &WebConfig::default());
    let out = tool.call(&json!({"query": "x"}), &ToolCtx::default()).await;
    assert!(out.is_error);
    assert!(out.text.contains("search.formats"), "{}", out.text);
    let out = tool.call(&json!({"query": "html-instead"}), &ToolCtx::default()).await;
    assert!(out.is_error);
    assert!(out.text.contains("search.formats"), "{}", out.text);
}

#[tokio::test]
async fn search_explains_an_unreachable_searxng() {
    // Bind a port and drop it again, so nothing listens there.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let tool = WebSearchTool::new(&format!("http://127.0.0.1:{port}"), &WebConfig::default());
    let out = tool.call(&json!({"query": "x"}), &ToolCtx::default()).await;
    assert!(out.is_error);
    assert!(
        out.text.starts_with("Couldn't reach the search service"),
        "{}",
        out.text
    );
    assert!(out.text.contains("settings"), "{}", out.text);
}

#[test]
fn both_tools_ask_first_and_match_rules_by_address_or_query() {
    let config = WebConfig {
        searxng: Some("http://localhost:8888".into()),
        ..WebConfig::default()
    };
    let list = tools(&config);
    let names: Vec<String> = list.iter().map(|t| t.spec().name).collect();
    assert_eq!(names, ["web_search", "web_get"]);
    for tool in &list {
        assert!(tool.changes_things());
        assert_eq!(tool.kind(), ToolKind::Network);
    }
    assert_eq!(list[0].subject(&json!({"query": "rust"})).as_deref(), Some("rust"));
    assert_eq!(
        list[1].subject(&json!({"url": "https://docs.rs/serde"})).as_deref(),
        Some("https://docs.rs/serde")
    );

    if std::env::var_os(betty_web::SEARXNG_ENV).is_some() {
        println!(
            "skipping the no-search check: {} is set in this environment",
            betty_web::SEARXNG_ENV
        );
        return;
    }
    let names: Vec<String> = tools(&WebConfig::default()).iter().map(|t| t.spec().name).collect();
    assert_eq!(names, ["web_get"]);
}
