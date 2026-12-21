//! `web_search`: search the web through a SearXNG instance's JSON API.
//!
//! SearXNG is a self-hosted search service that asks many search engines at once and merges what they find. It
//! needs no account or key, which suits a local-first harness. Its JSON API is `GET /search?q=...&format=json`; the
//! instance must allow the `json` format in its `settings.yml` (`docs/web.md` shows how).

use crate::{
    WebConfig, args,
    http::{FetchError, Http},
};
use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use reqwest::{StatusCode, Url};
use serde_json::{Value, json};

/// How many results come back when the model doesn't say.
const DEFAULT_COUNT: usize = 8;
/// The most results one call returns.
const MAX_COUNT: usize = 20;
/// The longest snippet shown for one result, in characters.
const SNIPPET_CHARS: usize = 300;
/// The largest answer read from the search service.
const MAX_BODY: u64 = 4 * 1024 * 1024;

/// `web_search`: search through SearXNG and return the top results as compact text.
pub struct WebSearchTool {
    /// The instance's address as configured, without a trailing slash (or a trailing `/search`).
    base: String,
    http: Http,
}

impl WebSearchTool {
    /// A search tool for the SearXNG instance at `address` (such as `http://localhost:8888`).
    pub fn new(address: &str, config: &WebConfig) -> Self {
        let base = address.trim().trim_end_matches('/');
        let base = base.strip_suffix("/search").unwrap_or(base).to_string();
        WebSearchTool {
            base,
            // The address is the person's own setting, often a name on their own network, so it isn't held to the
            // check that a public name doesn't lead somewhere local.
            http: Http::for_configured_server(config),
        }
    }

    /// The address searched, as configured.
    pub fn address(&self) -> &str {
        &self.base
    }
}

impl Tool for WebSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".into(),
            description: "Search the web. Returns titles, addresses and snippets; read a page with web_get.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "count": {"type": "integer", "description": format!("Results to return (default {DEFAULT_COUNT}, at most {MAX_COUNT}).")},
                    "categories": {"type": "string", "description": "Such as general, news, it, science."},
                    "language": {"type": "string", "description": "Such as en or de."},
                    "page": {"type": "integer"},
                    "time_range": {"type": "string", "enum": ["day", "week", "month", "year"]}
                },
                "required": ["query"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Network
    }
    /// The query, so a person can write rules about what may be searched for.
    fn subject(&self, args: &Value) -> Option<String> {
        args::text(args, "query").map(str::to_string)
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.search(args).await {
                Ok(out) | Err(out) => out,
            }
        })
    }
}

impl WebSearchTool {
    /// The request address for these arguments.
    fn request_url(&self, args: &Value) -> Result<Url, ToolOutput> {
        let query = args::text(args, "query").ok_or_else(|| ToolOutput::err("The \"query\" argument is missing."))?;
        let mut url = Url::parse(&format!("{}/search", self.base)).map_err(|e| {
            ToolOutput::err(format!(
                "The search service's address, {:?}, isn't a valid web address ({e}). Ask the person to fix the web \
                 search address in their settings.",
                self.base
            ))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ToolOutput::err(format!(
                "The search service's address, {:?}, must start with http:// or https://. Ask the person to fix it \
                 in their settings.",
                self.base
            )));
        }
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("q", query).append_pair("format", "json");
            for key in ["categories", "language", "time_range"] {
                if let Some(v) = args::text(args, key) {
                    q.append_pair(key, v);
                }
            }
            if let Some(page) = args::number(args, "page").filter(|p| *p > 1) {
                q.append_pair("pageno", &page.to_string());
            }
        }
        Ok(url)
    }

    async fn search(&self, args: &Value) -> Result<ToolOutput, ToolOutput> {
        let url = self.request_url(args)?;
        let query = args::text(args, "query").unwrap_or_default();
        let count = args::number(args, "count")
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_COUNT)
            .clamp(1, MAX_COUNT);
        let page = args::number(args, "page").unwrap_or(1).max(1);

        let body = tokio::time::timeout(self.http.timeout, self.fetch(&url))
            .await
            .map_err(|_| ToolOutput::err(self.unreachable("it took too long to answer")))??;
        let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
            let start = String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
            if start.contains("<html") || start.contains("<!doctype") {
                ToolOutput::err(self.json_not_enabled("it answered with a web page instead of JSON"))
            } else {
                ToolOutput::err(format!(
                    "The search service at {} answered with something that isn't JSON. Check that the address in \
                     the settings points to a SearXNG instance.",
                    self.base
                ))
            }
        })?;
        Ok(ToolOutput::ok(format_results(query, page, count, &parsed)))
    }

    async fn fetch(&self, url: &Url) -> Result<Vec<u8>, ToolOutput> {
        let opened = self
            .http
            .open(url, "application/json")
            .await
            .map_err(|e| ToolOutput::err(self.explain(&e)))?;
        let status = opened.status();
        match status {
            s if s.is_success() => {}
            StatusCode::FORBIDDEN => {
                return Err(ToolOutput::err(
                    self.json_not_enabled("it refused the request (403 Forbidden)"),
                ));
            }
            StatusCode::TOO_MANY_REQUESTS => {
                return Err(ToolOutput::err(format!(
                    "The search service at {} is limiting requests (429 Too Many Requests). Wait a little and try \
                     again; for a private instance, the person can turn off SearXNG's limiter (server.limiter: false \
                     in settings.yml).",
                    self.base
                )));
            }
            s => {
                return Err(ToolOutput::err(format!(
                    "The search service at {} answered {} {}. Try again later, or ask the person to check it.",
                    self.base,
                    s.as_u16(),
                    s.canonical_reason().unwrap_or("")
                )));
            }
        }
        opened
            .read(MAX_BODY)
            .await
            .map(|(_, body)| body)
            .map_err(|e| ToolOutput::err(self.explain(&e)))
    }

    fn explain(&self, e: &FetchError) -> String {
        match e {
            FetchError::Connect(_, why) => self.unreachable(why),
            FetchError::Timeout(_) => self.unreachable("it took too long to answer"),
            FetchError::Setup(why) => why.clone(),
            other => format!("Searching failed: {other}"),
        }
    }

    fn unreachable(&self, why: &str) -> String {
        format!(
            "Couldn't reach the search service (SearXNG) at {}: {why}. It may not be running. Ask the person to \
             start it or to fix the web search address in their settings.",
            self.base
        )
    }

    fn json_not_enabled(&self, what: &str) -> String {
        format!(
            "The search service at {} doesn't give JSON results: {what}. SearXNG answers in JSON only when json is \
             listed under search.formats in its settings.yml; ask the person to add it and restart SearXNG.",
            self.base
        )
    }
}

/// Text with whitespace collapsed and cut to at most `max` characters (with an ellipsis when cut).
fn tidy(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= max {
        text
    } else {
        let cut: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

/// The search results as compact, numbered text.
fn format_results(query: &str, page: u64, count: usize, parsed: &Value) -> String {
    let empty = Vec::new();
    let results = parsed.get("results").and_then(Value::as_array).unwrap_or(&empty);
    let mut out = format!("Search results for {query:?}");
    if page > 1 {
        out.push_str(&format!(" (page {page})"));
    }
    out.push_str(":\n");

    for answer in parsed
        .get("answers")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
        .iter()
        .take(3)
    {
        let text = answer.as_str().unwrap_or_else(|| str_field(answer, "answer"));
        if !text.is_empty() {
            out.push_str(&format!("\nAnswer: {}\n", tidy(text, 500)));
        }
    }
    for infobox in parsed
        .get("infoboxes")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
        .iter()
        .take(1)
    {
        let title = str_field(infobox, "infobox");
        let content = str_field(infobox, "content");
        if !title.is_empty() || !content.is_empty() {
            out.push_str(&format!("\nInfobox: {}: {}\n", tidy(title, 100), tidy(content, 500)));
        }
    }

    let mut shown_count = 0;
    for r in results {
        let url = str_field(r, "url");
        if url.is_empty() {
            continue;
        }
        shown_count += 1;
        let title = match tidy(str_field(r, "title"), 200) {
            t if t.is_empty() => url.to_string(),
            t => t,
        };
        let date = str_field(r, "publishedDate");
        let date = date.get(..10).filter(|d| d.as_bytes().get(4) == Some(&b'-'));
        out.push_str(&format!("\n{shown_count}. {title}"));
        if let Some(date) = date {
            out.push_str(&format!(" ({date})"));
        }
        out.push_str(&format!("\n   {url}\n"));
        let snippet = tidy(str_field(r, "content"), SNIPPET_CHARS);
        if !snippet.is_empty() {
            out.push_str(&format!("   {snippet}\n"));
        }
        if shown_count == count {
            break;
        }
    }

    if shown_count == 0 {
        out.push_str("\nNo results.");
        let failed: Vec<String> = parsed
            .get("unresponsive_engines")
            .and_then(Value::as_array)
            .unwrap_or(&empty)
            .iter()
            .filter_map(|e| {
                let pair = e.as_array()?;
                let name = pair.first()?.as_str()?;
                let why = pair.get(1).and_then(Value::as_str).unwrap_or("no answer");
                Some(format!("{name} ({why})"))
            })
            .take(8)
            .collect();
        if !failed.is_empty() {
            out.push_str(&format!(" These search engines failed: {}.", failed.join(", ")));
        }
        out.push_str(" Try other words, or try again later.\n");
    }

    let suggestions: Vec<&str> = parsed
        .get("suggestions")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
        .iter()
        .filter_map(Value::as_str)
        .take(5)
        .collect();
    if !suggestions.is_empty() {
        out.push_str(&format!("\nRelated searches: {}\n", suggestions.join("; ")));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_are_numbered_and_trimmed() {
        let parsed = json!({
            "results": [
                {"title": "First  result", "url": "https://a.example/", "content": "x".repeat(400), "publishedDate": "2026-12-01T10:00:00"},
                {"title": "", "url": "https://b.example/", "content": "short"},
                {"title": "Third", "url": "https://c.example/"}
            ],
            "answers": ["42"],
            "suggestions": ["more", "other"]
        });
        let out = format_results("q", 1, 2, &parsed);
        assert!(out.starts_with("Search results for \"q\":"), "{out}");
        assert!(out.contains("Answer: 42"), "{out}");
        assert!(
            out.contains("1. First result (2026-12-01)\n   https://a.example/\n   xxx"),
            "{out}"
        );
        assert!(out.contains("…"), "{out}");
        assert!(
            out.contains("2. https://b.example/\n   https://b.example/\n   short"),
            "{out}"
        );
        assert!(!out.contains("Third"), "{out}");
        assert!(out.ends_with("Related searches: more; other"), "{out}");
    }

    #[test]
    fn no_results_names_the_failed_engines() {
        let parsed = json!({"results": [], "unresponsive_engines": [["google", "timeout"], ["bing", "CAPTCHA"]]});
        let out = format_results("q", 2, 8, &parsed);
        assert!(out.contains("(page 2)"), "{out}");
        assert!(
            out.contains("These search engines failed: google (timeout), bing (CAPTCHA)."),
            "{out}"
        );
    }

    #[test]
    fn the_request_carries_the_options() {
        let tool = WebSearchTool::new("http://localhost:8888/search/", &WebConfig::default());
        assert_eq!(tool.address(), "http://localhost:8888");
        let url = tool
            .request_url(&json!({"query": "rust async", "categories": "it", "page": "2", "time_range": "week"}))
            .unwrap();
        assert_eq!(
            url.as_str(),
            "http://localhost:8888/search?q=rust+async&format=json&categories=it&time_range=week&pageno=2"
        );
        assert_eq!(tool.subject(&json!({"query": " rust "})).as_deref(), Some("rust"));
    }
}
