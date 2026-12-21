//! `web_get`: read a web page as text.

use crate::{
    WebConfig, args, html,
    http::{self, FetchError, Http, human_size, shown},
};
use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use reqwest::Url;
use serde_json::{Value, json};

/// What the tool asks servers for: web pages first, then any text.
const ACCEPT: &str = "text/html,application/xhtml+xml,text/plain;q=0.9,text/*;q=0.8,application/json;q=0.8,*/*;q=0.5";

/// The fewest characters one call returns when the model asks for less (a smaller page of text isn't worth a call).
const MIN_CHARS: usize = 1_000;

/// How much of the page's text an error page shows, so the model can see what the server said.
const ERROR_EXCERPT: usize = 1_500;

/// `web_get`: fetch an http or https address and return its readable text. HTML is turned into Markdown-like text
/// (see [`html`]); plain text, JSON, Markdown and XML come back as they are; PDFs, pictures and other binary files are
/// refused with their type and size. Long pages are read in parts with `start`.
pub struct WebGetTool {
    http: Http,
    max_chars: usize,
}

impl WebGetTool {
    pub fn new(config: &WebConfig) -> Self {
        WebGetTool {
            http: Http::new(config),
            max_chars: config.max_chars.max(MIN_CHARS),
        }
    }
}

impl Tool for WebGetTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_get".into(),
            description: "Read a web page (http or https) as plain text with links. Long pages come in parts: call \
                          again with start to read on."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string"},
                    "start": {"type": "integer", "description": "Character offset to start from (default 0)."},
                    "max_chars": {"type": "integer", "description": format!("Most characters to return (default {}).", self.max_chars)}
                },
                "required": ["url"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Network
    }
    /// The address, written the way the tool will fetch it (`docs.rs/serde` becomes `https://docs.rs/serde`), so a
    /// rule such as `web_get(https://docs.rs/*)` matches however the model wrote it.
    fn subject(&self, args: &Value) -> Option<String> {
        let raw = args::text(args, "url")?;
        Some(
            parse_address(raw)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| raw.to_string()),
        )
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.get(args, ctx).await {
                Ok(out) | Err(out) => out,
            }
        })
    }
}

/// Read the address the model gave. An address without a scheme gets `https://` (or `http://` for this machine and
/// the local network), since models often leave it off; any scheme other than http and https is refused.
pub(crate) fn parse_address(raw: &str) -> Result<Url, String> {
    let raw = raw.trim();
    let lower = raw.to_ascii_lowercase();
    let has_scheme = lower.starts_with("http://") || lower.starts_with("https://");
    let with_scheme = if has_scheme {
        raw.to_string()
    } else if raw.contains("://")
        || ["file:", "data:", "javascript:", "mailto:", "about:"]
            .iter()
            .any(|s| lower.starts_with(s))
    {
        return Err(format!(
            "{raw:?} isn't an http or https address; only web pages can be read."
        ));
    } else {
        format!("https://{raw}")
    };
    let mut url = Url::parse(&with_scheme).map_err(|e| format!("{raw:?} isn't a valid web address ({e})."))?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err(format!("{raw:?} has no host name."));
    }
    // Servers on this machine and the local network (a dev server on localhost:3000, say) nearly always speak plain
    // http, so an address for one without a scheme gets http:// instead.
    if !has_scheme && http::is_local(&url) {
        let _ = url.set_scheme("http");
    }
    Ok(url)
}

/// What a response's type says about how to read it.
#[derive(Debug, PartialEq)]
enum Kind {
    Html,
    Text,
    /// No useful type given: look at the bytes.
    Sniff,
    /// Not text; the words describe it ("a PDF").
    Binary(&'static str),
}

fn classify(media: &str) -> Kind {
    match media {
        "" | "application/octet-stream" | "binary/octet-stream" | "application/unknown" => Kind::Sniff,
        "text/html" | "application/xhtml+xml" => Kind::Html,
        "application/pdf" => Kind::Binary("a PDF"),
        m if m.starts_with("text/") || m.ends_with("+json") || m.ends_with("+xml") => Kind::Text,
        "application/json"
        | "application/xml"
        | "application/javascript"
        | "application/x-javascript"
        | "application/ecmascript"
        | "application/yaml"
        | "application/x-yaml"
        | "application/toml"
        | "application/x-sh"
        | "application/sql"
        | "application/x-ndjson"
        | "application/graphql" => Kind::Text,
        m if m.starts_with("image/") => Kind::Binary("a picture"),
        m if m.starts_with("audio/") => Kind::Binary("an audio file"),
        m if m.starts_with("video/") => Kind::Binary("a video"),
        m if m.starts_with("font/") => Kind::Binary("a font"),
        "application/zip"
        | "application/gzip"
        | "application/x-gzip"
        | "application/x-tar"
        | "application/x-xz"
        | "application/x-bzip2"
        | "application/x-7z-compressed"
        | "application/zstd"
        | "application/x-rar-compressed"
        | "application/vnd.rar" => Kind::Binary("an archive"),
        m if m.starts_with("application/vnd.openxmlformats")
            || m.starts_with("application/vnd.ms-")
            || m.starts_with("application/vnd.oasis.opendocument")
            || m == "application/msword" =>
        {
            Kind::Binary("an office document")
        }
        _ => Kind::Binary("a binary file"),
    }
}

/// The bytes are not text: a NUL byte near the start is the surest sign.
/// UTF-16 text is full of NUL bytes too, so text that starts with a UTF-16 byte order mark is let through (and
/// decoded by its mark).
fn looks_binary(bytes: &[u8]) -> bool {
    !bytes.starts_with(&[0xFF, 0xFE])
        && !bytes.starts_with(&[0xFE, 0xFF])
        && bytes[..bytes.len().min(8192)].contains(&0)
}

/// Bytes with no useful type that look like an HTML page.
fn looks_like_html(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).to_ascii_lowercase();
    let head = head.trim_start_matches('\u{feff}').trim_start();
    head.starts_with("<!doctype html") || head.starts_with("<html") || head.contains("<body") || head.contains("<head")
}

impl WebGetTool {
    async fn get(&self, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolOutput> {
        let raw = args::text(args, "url").ok_or_else(|| ToolOutput::err("The \"url\" argument is missing."))?;
        let url = parse_address(raw).map_err(ToolOutput::err)?;
        let start = args::number(args, "start").unwrap_or(0) as usize;
        // Never return more than the loop would pass on whole, so a long page is paged rather than cut in the middle.
        let ceiling = ctx.max_output.saturating_sub(1_000).max(MIN_CHARS);
        let max_chars = args::number(args, "max_chars")
            .map(|n| n as usize)
            .unwrap_or(self.max_chars)
            .clamp(MIN_CHARS, ceiling);

        let fetched = tokio::time::timeout(self.http.timeout, self.fetch(&url))
            .await
            .map_err(|_| ToolOutput::err(FetchError::Timeout(url.clone()).to_string()))??;
        let Fetched {
            final_url,
            status,
            kind,
            body,
            content_type,
        } = fetched;

        let text = match kind {
            Kind::Html => {
                let page_url = final_url.clone();
                let decoded = http::decode(&body, content_type.as_deref(), true);
                tokio::task::spawn_blocking(move || html::to_text(&decoded, &page_url))
                    .await
                    .map_err(|_| {
                        ToolOutput::err(format!(
                            "The page at {} couldn't be turned into text.",
                            shown(&final_url)
                        ))
                    })?
            }
            _ => html::Page {
                title: None,
                text: http::decode(&body, content_type.as_deref(), false).replace("\r\n", "\n"),
            },
        };

        if !status.is_success() {
            let mut msg = format!(
                "The server answered {} {} for {}.",
                status.as_u16(),
                status.canonical_reason().unwrap_or(""),
                shown(&final_url)
            );
            let excerpt: String = text.text.chars().take(ERROR_EXCERPT).collect();
            if !excerpt.trim().is_empty() {
                msg.push_str(&format!("\n\nPage text from {}:\n\n{excerpt}", shown(&final_url)));
            }
            return Err(ToolOutput::err(msg));
        }
        page_output(&url, &final_url, &text, start, max_chars)
    }

    async fn fetch(&self, url: &Url) -> Result<Fetched, ToolOutput> {
        let opened = self
            .http
            .open(url, ACCEPT)
            .await
            .map_err(|e| ToolOutput::err(e.to_string()))?;
        let content_type = opened.content_type();
        let media = content_type.as_deref().map(http::media_type).unwrap_or_default();
        let status = opened.status();
        let mut kind = classify(&media);
        if let Kind::Binary(what) = kind {
            let size = opened
                .content_length()
                .map(human_size)
                .unwrap_or_else(|| "size not given".into());
            let final_url = opened.url.clone();
            if !status.is_success() {
                return Err(ToolOutput::err(format!(
                    "The server answered {} {} for {}.",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or(""),
                    shown(&final_url)
                )));
            }
            return Err(binary_refusal(&final_url, what, &media, &size));
        }
        let (final_url, body) = opened
            .read(self.http.max_bytes)
            .await
            .map_err(|e| ToolOutput::err(e.to_string()))?;
        let utf16 = content_type
            .as_deref()
            .and_then(http::charset_param)
            .is_some_and(|c| c.to_ascii_lowercase().starts_with("utf-16"));
        if !utf16 && looks_binary(&body) {
            let what = if body.starts_with(b"%PDF") {
                "a PDF"
            } else {
                "a binary file"
            };
            let media = if media.is_empty() {
                "no type given".to_string()
            } else {
                media
            };
            return Err(binary_refusal(&final_url, what, &media, &human_size(body.len() as u64)));
        }
        if kind == Kind::Sniff {
            kind = if looks_like_html(&body) { Kind::Html } else { Kind::Text };
        }
        Ok(Fetched {
            final_url,
            status,
            kind,
            body,
            content_type,
        })
    }
}

struct Fetched {
    final_url: Url,
    status: reqwest::StatusCode,
    kind: Kind,
    body: Vec<u8>,
    content_type: Option<String>,
}

fn binary_refusal(url: &Url, what: &str, media: &str, size: &str) -> ToolOutput {
    ToolOutput::err(format!(
        "{} is {what} ({media}, {size}), not a web page or text, so it wasn't read. Only HTML and text can be read \
         this way.",
        shown(url)
    ))
}

/// The byte offset of the `n`th character of `text` (its length when `n` is past the end).
fn byte_at(text: &str, n: usize) -> usize {
    text.char_indices().nth(n).map(|(i, _)| i).unwrap_or(text.len())
}

/// The output for a page: where it came from, its title, which part this is, and the text itself after a line that
/// marks where the page's own words begin.
fn page_output(
    requested: &Url,
    final_url: &Url,
    page: &html::Page,
    start: usize,
    max_chars: usize,
) -> Result<ToolOutput, ToolOutput> {
    let text = page.text.trim_end();
    let total = text.chars().count();
    let mut out = format!("URL: {}\n", shown(final_url));
    if final_url != requested {
        out.push_str(&format!("Redirected from: {}\n", shown(requested)));
    }
    // The title is the page's own words, so it goes after the line that marks where those begin.
    let title = page.title.as_deref().map(|t| t.chars().take(200).collect::<String>());
    if total == 0 {
        out.push_str(
            "\nThe page has no readable text. It may build its content with JavaScript, which isn't run here; look \
             for another source or a plain version of the page.",
        );
        if let Some(title) = title {
            out.push_str(&format!("\n\nPage text from {}:\n\nTitle: {title}", shown(final_url)));
        }
        return Ok(ToolOutput::ok(out));
    }
    if start >= total {
        return Err(ToolOutput::err(format!(
            "start={start} is past the end: the text of {} has {total} characters.",
            shown(final_url)
        )));
    }
    let from = byte_at(text, start);
    let mut to = from + byte_at(&text[from..], max_chars);
    let mut end = (start + max_chars).min(total);
    if end < total {
        // End the part at a line break when there is one near the end, so the next part starts on a fresh line.
        let part = &text[from..to];
        if let Some(nl) = part.rfind('\n') {
            let kept = part[..=nl].chars().count();
            if kept * 5 >= max_chars * 4 {
                to = from + nl + 1;
                end = start + kept;
            }
        }
    }
    if start > 0 || end < total {
        out.push_str(&format!("Characters {start} to {end} of {total}.\n"));
    }
    out.push_str(&format!("\nPage text from {}:\n\n", shown(final_url)));
    if let Some(title) = title.filter(|_| start == 0) {
        out.push_str(&format!("Title: {title}\n\n"));
    }
    out.push_str(text[from..to].trim_end());
    if end < total {
        out.push_str(&format!(
            "\n\n[The page text goes on for {} more characters. Call again with start={end} to read on.]",
            total - end
        ));
    } else {
        out.push_str("\n\n[End of page text.]");
    }
    Ok(ToolOutput::ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_get_a_scheme_and_others_are_refused() {
        assert_eq!(
            parse_address("docs.rs/serde").unwrap().as_str(),
            "https://docs.rs/serde"
        );
        assert_eq!(
            parse_address("HTTP://Example.COM").unwrap().as_str(),
            "http://example.com/"
        );
        assert_eq!(
            parse_address("localhost:8080/x").unwrap().as_str(),
            "http://localhost:8080/x"
        );
        assert!(parse_address("file:///etc/passwd").is_err());
        assert!(parse_address("ftp://example.com/").is_err());
        assert!(parse_address("javascript:alert(1)").is_err());
    }

    #[test]
    fn types_are_classified() {
        assert_eq!(classify("text/html"), Kind::Html);
        assert_eq!(classify("text/markdown"), Kind::Text);
        assert_eq!(classify("application/json"), Kind::Text);
        assert_eq!(classify("application/feed+json"), Kind::Text);
        assert_eq!(classify("application/pdf"), Kind::Binary("a PDF"));
        assert_eq!(classify("image/png"), Kind::Binary("a picture"));
        assert_eq!(classify(""), Kind::Sniff);
    }

    #[test]
    fn subject_is_the_normalised_address() {
        let tool = WebGetTool::new(&WebConfig::default());
        assert_eq!(
            tool.subject(&json!({"url": "docs.rs/serde"})).as_deref(),
            Some("https://docs.rs/serde")
        );
        assert_eq!(tool.subject(&json!({})), None);
        assert_eq!(tool.kind(), ToolKind::Network);
        assert!(tool.changes_things());
    }

    #[test]
    fn long_pages_are_paged_at_line_breaks() {
        let url = Url::parse("https://example.com/").unwrap();
        let line = "x".repeat(99);
        let text = (0..50).map(|_| line.clone()).collect::<Vec<_>>().join("\n");
        let page = html::Page {
            title: Some("T".into()),
            text,
        };
        let out = page_output(&url, &url, &page, 0, 1_050).unwrap().text;
        assert!(out.contains("Characters 0 to 1000 of 4999."), "{out}");
        assert!(out.contains("Call again with start=1000"), "{out}");
        let out = page_output(&url, &url, &page, 4_900, 1_050).unwrap().text;
        assert!(out.ends_with("[End of page text.]"), "{out}");
        assert!(page_output(&url, &url, &page, 5_000, 1_000).is_err());
    }
}
