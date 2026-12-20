//! The HTTP side of the web tools: one client that goes through the environment's proxy and one that doesn't (for
//! this machine's and the local network's own servers), following redirects by hand so each hop can be checked,
//! reading bodies up to a size cap, and decoding text in the charset the page declares.

use crate::WebConfig;
use reqwest::{
    Client, Response, StatusCode, Url,
    header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION},
    redirect,
};
use std::{
    error::Error,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    time::Duration,
};

/// The User-Agent the tools send: plain and honest, so a site can tell what is asking. It doesn't pretend to be a
/// browser.
pub const USER_AGENT: &str = concat!("betty-web/", env!("CARGO_PKG_VERSION"));

/// The most redirects followed for one request.
pub const MAX_REDIRECTS: usize = 5;

/// The two HTTP clients and the limits they work under.
pub(crate) struct Http {
    proxied: Result<Client, String>,
    direct: Result<Client, String>,
    pub max_bytes: u64,
    pub timeout: Duration,
}

impl Http {
    pub fn new(config: &WebConfig) -> Http {
        let build = |no_proxy: bool| {
            let mut b = Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(config.connect_timeout)
                .timeout(config.timeout)
                // Redirects are followed by hand (see `open`), so that every hop is checked.
                .redirect(redirect::Policy::none());
            if no_proxy {
                b = b.no_proxy();
            }
            b.build()
                .map_err(|e| format!("The HTTP client couldn't be set up: {}.", describe(&e)))
        };
        Http {
            proxied: build(false),
            direct: build(true),
            max_bytes: config.max_bytes,
            timeout: config.timeout,
        }
    }

    /// The client for this address: requests to this machine or the local network skip any proxy set in the
    /// environment, because a proxy can't reach them.
    pub fn client_for(&self, url: &Url) -> Result<&Client, String> {
        let client = if is_local(url) { &self.direct } else { &self.proxied };
        client.as_ref().map_err(Clone::clone)
    }

    /// Send a GET request and follow redirects, up to [`MAX_REDIRECTS`]. A redirect to another site (or from https
    /// down to plain http) is not followed: the caller is told where it leads instead, so that the person's rules,
    /// which are written per address, judge the new address before anything is fetched from it.
    pub async fn open(&self, url: &Url, accept: &str) -> Result<Opened, FetchError> {
        let mut current = url.clone();
        for _ in 0..=MAX_REDIRECTS {
            let client = self.client_for(&current).map_err(FetchError::Setup)?;
            let response = client
                .get(current.clone())
                .header(reqwest::header::ACCEPT, accept)
                .send()
                .await
                .map_err(|e| FetchError::from_reqwest(&current, &e))?;
            let status = response.status();
            let location = response.headers().get(LOCATION).and_then(|l| l.to_str().ok());
            let Some(location) = location.filter(|_| status.is_redirection()) else {
                return Ok(Opened { url: current, response });
            };
            let next = current
                .join(location.trim())
                .map_err(|_| FetchError::BadRedirect(current.clone(), location.to_string()))?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(FetchError::BadRedirect(current, next.to_string()));
            }
            // Another site, or the same site moving from https down to plain http, is the caller's to decide on.
            if !same_site(&current, &next) || (current.scheme() == "https" && next.scheme() == "http") {
                return Err(FetchError::OtherSite {
                    from: current,
                    to: next,
                    status,
                });
            }
            current = next;
        }
        Err(FetchError::TooManyRedirects(current))
    }
}

/// What `open` found at the end of the redirects.
pub(crate) struct Opened {
    /// The final address, after redirects.
    pub url: Url,
    pub response: Response,
}

impl Opened {
    pub fn status(&self) -> StatusCode {
        self.response.status()
    }
    /// The Content-Type header, if any.
    pub fn content_type(&self) -> Option<String> {
        self.response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }
    /// The Content-Length header, if any.
    pub fn content_length(&self) -> Option<u64> {
        self.response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
    }

    /// Read the body, refusing one larger than `max` bytes (by its declared length when given, and in any case
    /// before more than `max` bytes are held in memory).
    pub async fn read(mut self, max: u64) -> Result<(Url, Vec<u8>), FetchError> {
        if let Some(len) = self.content_length()
            && len > max
        {
            return Err(FetchError::TooLarge {
                url: self.url,
                max,
                size: Some(len),
            });
        }
        let mut body = Vec::new();
        loop {
            match self.response.chunk().await {
                Ok(Some(chunk)) => {
                    if body.len() as u64 + chunk.len() as u64 > max {
                        return Err(FetchError::TooLarge {
                            url: self.url,
                            max,
                            size: None,
                        });
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(None) => return Ok((self.url, body)),
                Err(e) => return Err(FetchError::from_reqwest(&self.url, &e)),
            }
        }
    }
}

/// Two addresses belong to the same site: the same host, or hosts that differ only by a leading `www.` (the most
/// common redirect of all, `example.com` to `www.example.com`).
pub fn same_site(a: &Url, b: &Url) -> bool {
    let host = |u: &Url| {
        let h = u.host_str().unwrap_or("").to_ascii_lowercase();
        h.strip_prefix("www.").map(str::to_string).unwrap_or(h)
    };
    // A move between http and https on their usual ports keeps the site; a move to another port is another server.
    let port = |u: &Url| match (u.scheme(), u.port()) {
        ("http", None | Some(80)) | ("https", None | Some(443)) => None,
        (_, p) => p,
    };
    host(a) == host(b) && port(a) == port(b)
}

/// The address is on this machine or the local network: `localhost` (and names under it), `*.local` (mDNS), the
/// loopback, private and link-local IPv4 ranges, and the IPv6 loopback, unique-local and link-local ranges.
pub fn is_local(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("");
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => local_v4(ip),
        Ok(IpAddr::V6(ip)) => local_v6(ip),
        Err(_) => {
            let d = host.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local")
        }
    }
}

fn local_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
}

fn local_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return local_v4(v4);
    }
    let first = ip.segments()[0];
    ip.is_loopback() || ip.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// Why a fetch failed. `Display` gives a sentence for the model that says what went wrong and what to do next.
#[derive(Debug)]
pub(crate) enum FetchError {
    Setup(String),
    Timeout(Url),
    Connect(Url, String),
    Other(Url, String),
    TooManyRedirects(Url),
    BadRedirect(Url, String),
    OtherSite { from: Url, to: Url, status: StatusCode },
    TooLarge { url: Url, max: u64, size: Option<u64> },
}

impl FetchError {
    fn from_reqwest(url: &Url, e: &reqwest::Error) -> FetchError {
        if e.is_timeout() {
            FetchError::Timeout(url.clone())
        } else if e.is_connect() {
            FetchError::Connect(url.clone(), describe(e))
        } else {
            FetchError::Other(url.clone(), describe(e))
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Setup(why) => write!(f, "{why}"),
            FetchError::Timeout(url) => write!(
                f,
                "{} took too long to answer, so the request was given up. Try again later, or try another source.",
                shown(url)
            ),
            FetchError::Connect(url, why) => write!(
                f,
                "Couldn't connect to {}: {why}. Check the address; the site may be down or unreachable from here.",
                shown(url)
            ),
            FetchError::Other(url, why) => write!(f, "The request to {} failed: {why}.", shown(url)),
            FetchError::TooManyRedirects(url) => write!(
                f,
                "{} redirected more than {MAX_REDIRECTS} times, so the redirects weren't followed further.",
                shown(url)
            ),
            FetchError::BadRedirect(url, to) => write!(
                f,
                "{} redirected to {to:?}, which isn't an http or https address, so it wasn't followed.",
                shown(url)
            ),
            FetchError::OtherSite { from, to, status } => write!(
                f,
                "{} redirected ({}) to {}, on another site or without https. It wasn't followed; call again with \
                 that address to read it.",
                shown(from),
                status.as_u16(),
                shown(to)
            ),
            FetchError::TooLarge { url, max, size } => match size {
                Some(size) => write!(
                    f,
                    "{} is {}, larger than the {} limit, so it wasn't read.",
                    shown(url),
                    human_size(*size),
                    human_size(*max)
                ),
                None => write!(
                    f,
                    "{} is larger than the {} limit, so it wasn't read.",
                    shown(url),
                    human_size(*max)
                ),
            },
        }
    }
}

/// An error and its causes, as one line ("error sending request: connection refused").
pub fn describe(e: &(dyn Error + 'static)) -> String {
    let mut parts = vec![e.to_string()];
    let mut source = e.source();
    while let Some(s) = source {
        let text = s.to_string();
        if !parts.iter().any(|p| p.contains(&text)) {
            parts.push(text);
        }
        source = s.source();
    }
    // reqwest repeats the address in its own message; it's said elsewhere, so take it out.
    parts
        .iter()
        .map(|p| p.split(" for url (").next().unwrap_or(p).to_string())
        .collect::<Vec<_>>()
        .join(": ")
}

/// An address as shown to the model: without a password, if it holds one.
pub fn shown(url: &Url) -> String {
    if url.password().is_some() {
        let mut u = url.clone();
        let _ = u.set_password(Some("***"));
        u.to_string()
    } else {
        url.to_string()
    }
}

/// A size in bytes, for people: "512 bytes", "3.4 KB", "2.1 MB".
pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1000.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} bytes")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else if b < KB * KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else {
        format!("{:.1} GB", b / (KB * KB * KB))
    }
}

/// The media type of a Content-Type header, lowercased ("text/html; charset=utf-8" gives "text/html").
pub fn media_type(content_type: &str) -> String {
    content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// The charset parameter of a Content-Type header, if any.
pub fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| v.trim().trim_matches(['"', '\'']).to_string())
    })
}

/// The charset an HTML page declares in a `<meta>` tag near its start (`<meta charset="...">` or
/// `<meta http-equiv="Content-Type" content="text/html; charset=...">`).
pub fn meta_charset(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(4096)];
    let head = String::from_utf8_lossy(head).to_ascii_lowercase();
    let mut rest = head.as_str();
    while let Some(i) = rest.find("<meta") {
        rest = &rest[i + 5..];
        let tag = &rest[..rest.find('>').unwrap_or(rest.len())];
        if let Some(j) = tag.find("charset=") {
            let value = tag[j + 8..].trim_start_matches(['"', '\'', ' ']);
            let end = value.find(['"', '\'', ' ', ';', '/', '>']).unwrap_or(value.len());
            let value = &value[..end];
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Decode a body to text. The charset comes from a byte order mark, then the Content-Type header, then (for HTML) a
/// `<meta>` tag; without any of those the text is read as UTF-8 if it is valid UTF-8, and otherwise as Windows-1252
/// (the superset of Latin-1 that browsers use for unlabelled pages). Bytes that don't decode become U+FFFD rather
/// than failing the call.
pub fn decode(bytes: &[u8], content_type: Option<&str>, html: bool) -> String {
    let declared = content_type
        .and_then(charset_param)
        .or_else(|| if html { meta_charset(bytes) } else { None })
        .and_then(|label| encoding_rs::Encoding::for_label(label.trim().as_bytes()));
    let encoding = match declared {
        Some(e) => e,
        None if std::str::from_utf8(bytes).is_ok() => encoding_rs::UTF_8,
        None => encoding_rs::WINDOWS_1252,
    };
    // `decode` also honours a byte order mark, which wins over any label.
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn local_addresses_are_recognised() {
        for local in [
            "http://localhost:8888/",
            "http://127.0.0.1/",
            "http://[::1]:80/",
            "http://searx.local/",
            "http://192.168.1.20:8080/",
            "http://10.0.0.5/",
            "http://api.localhost/",
        ] {
            assert!(is_local(&u(local)), "{local}");
        }
        for remote in [
            "https://docs.rs/",
            "http://8.8.8.8/",
            "https://[2001:db8::1]/",
            "https://local.example.com/",
        ] {
            assert!(!is_local(&u(remote)), "{remote}");
        }
    }

    #[test]
    fn same_site_allows_www_and_scheme_changes_only() {
        assert!(same_site(&u("http://example.com/a"), &u("https://www.example.com/b")));
        assert!(same_site(&u("https://example.com/a"), &u("https://example.com:443/b")));
        assert!(!same_site(&u("https://example.com/"), &u("https://evil.com/")));
        assert!(!same_site(&u("http://localhost:1/"), &u("http://localhost:2/")));
    }

    #[test]
    fn charsets_are_found_and_decoded() {
        assert_eq!(
            charset_param("text/html; charset=\"ISO-8859-1\""),
            Some("ISO-8859-1".into())
        );
        assert_eq!(
            meta_charset(b"<html><head><meta charset='windows-1251'>"),
            Some("windows-1251".into())
        );
        assert_eq!(
            meta_charset(b"<META http-equiv=Content-Type content=\"text/html; charset=latin1\">"),
            Some("latin1".into())
        );
        assert_eq!(decode(b"caf\xe9", Some("text/plain; charset=latin1"), false), "café");
        assert_eq!(decode(b"caf\xe9", None, false), "café");
        assert_eq!(decode("café".as_bytes(), None, false), "café");
        assert_eq!(
            decode(b"\xef\xbb\xbfhi", Some("text/plain; charset=latin1"), false),
            "hi"
        );
    }

    #[test]
    fn passwords_are_not_shown() {
        assert_eq!(
            shown(&u("https://me:secret@example.com/")),
            "https://me:***@example.com/"
        );
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(human_size(512), "512 bytes");
        assert_eq!(human_size(2_300_000), "2.3 MB");
    }
}
