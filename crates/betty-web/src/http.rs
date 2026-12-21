//! The HTTP side of the web tools: one client that goes through the environment's proxy and one that doesn't (for
//! this machine's and the local network's own servers), following redirects by hand so each hop can be checked,
//! reading bodies up to a size cap, and decoding text in the charset the page declares.
//!
//! An address is judged local or not by what it says, and the person's rules judge it the same way. A public name
//! must not lead to this machine or the local network behind their back (a name whose DNS answer is `127.0.0.1`,
//! `169.254.169.254` or a LAN address, which is how DNS rebinding reaches internal services), so for every address
//! that isn't local by its own text the name is looked up first, and refused when any address it leads to is local.
//! The connection itself goes through a resolver that refuses local addresses the same way, so a second, different
//! DNS answer at connect time can't slip past the first look. When the name can't be looked up here (an environment
//! where only the proxy resolves names), the request goes to the proxy, which decides.

use crate::WebConfig;
use betty_core::BoxFuture;
use reqwest::{
    Client, Response, StatusCode, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION},
    redirect,
};
use std::{
    error::Error,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

/// The User-Agent the tools send: plain and honest, so a site can tell what is asking. It doesn't pretend to be a
/// browser.
pub const USER_AGENT: &str = concat!("betty-web/", env!("CARGO_PKG_VERSION"));

/// The most redirects followed for one request.
pub const MAX_REDIRECTS: usize = 5;

/// Looks a host name up, giving every address it leads to.
pub(crate) type Lookup = Arc<dyn Fn(String) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>> + Send + Sync>;

/// The system's resolver, as tokio offers it.
fn system_lookup() -> Lookup {
    Arc::new(|host: String| {
        Box::pin(async move {
            let found = tokio::net::lookup_host((host.as_str(), 0)).await?;
            Ok(found.map(|a| a.ip()).collect())
        })
    })
}

/// The two HTTP clients and the limits they work under.
pub(crate) struct Http {
    proxied: Result<Client, String>,
    direct: Result<Client, String>,
    pub max_bytes: u64,
    pub timeout: Duration,
    connect_timeout: Duration,
    /// Looks names up for the check that a public name doesn't lead somewhere local; None when the address is the
    /// person's own setting (the search service), which may well be a name on their network.
    guard: Option<Lookup>,
}

impl Http {
    /// The client for addresses the model gives: a public name that leads to this machine or the local network is
    /// refused.
    pub fn new(config: &WebConfig) -> Http {
        Http::build(config, Some(system_lookup()), true)
    }

    /// The client for an address from the person's own settings, which may be a name on their own network.
    pub fn for_configured_server(config: &WebConfig) -> Http {
        Http::build(config, None, true)
    }

    /// `guard` looks names up for the local check (None: no check); `env_proxy` uses the proxy set in the
    /// environment for addresses that aren't local (tests turn it off).
    pub(crate) fn build(config: &WebConfig, guard: Option<Lookup>, env_proxy: bool) -> Http {
        let build = |direct: bool| {
            let mut b = Client::builder()
                .user_agent(USER_AGENT)
                .connect_timeout(config.connect_timeout)
                .timeout(config.timeout)
                // Redirects are followed by hand (see `open`), so that every hop is checked.
                .redirect(redirect::Policy::none());
            if direct || !env_proxy {
                b = b.no_proxy();
            }
            // The client for addresses that aren't local connects only to addresses that aren't local either,
            // whatever the name's DNS answer is when it connects. The proxy's own name is let through, since a proxy
            // on the local network is common.
            if !direct && let Some(lookup) = &guard {
                b = b.dns_resolver(Arc::new(GuardedResolver {
                    lookup: lookup.clone(),
                    exempt: proxy_hosts(),
                }));
            }
            b.build()
                .map_err(|e| format!("The HTTP client couldn't be set up: {}.", describe(&e)))
        };
        Http {
            proxied: build(false),
            direct: build(true),
            max_bytes: config.max_bytes,
            timeout: config.timeout,
            connect_timeout: config.connect_timeout,
            guard,
        }
    }

    /// Refuse an address whose name isn't local by its text but leads to a local address. A name that can't be
    /// looked up here is let through: the proxy, if there is one, resolves it and decides.
    async fn check_destination(&self, url: &Url) -> Result<(), FetchError> {
        let Some(lookup) = &self.guard else {
            return Ok(());
        };
        if is_local(url) {
            return Ok(());
        }
        let host = url.host_str().unwrap_or("");
        // An address written as numbers was judged by `is_local` already.
        if host.is_empty() || host.starts_with('[') || host.parse::<IpAddr>().is_ok() {
            return Ok(());
        }
        let found = tokio::time::timeout(self.connect_timeout, lookup(host.to_ascii_lowercase())).await;
        if let Ok(Ok(ips)) = found
            && let Some(ip) = ips.into_iter().find(|ip| local_ip(*ip))
        {
            return Err(FetchError::LeadsHere(url.clone(), ip));
        }
        Ok(())
    }

    /// The client for this address: requests to this machine or the local network skip any proxy set in the
    /// environment, because a proxy can't reach them.
    pub fn client_for(&self, url: &Url) -> Result<&Client, String> {
        let client = if is_local(url) { &self.direct } else { &self.proxied };
        client.as_ref().map_err(Clone::clone)
    }

    /// Send a GET request and follow redirects, up to [`MAX_REDIRECTS`]. A redirect to another host (or from https
    /// down to plain http) is not followed: the caller is told where it leads instead, so that the person's rules,
    /// which are written per address, judge the new address before anything is fetched from it. Every hop is checked
    /// for a public name that leads somewhere local.
    pub async fn open(&self, url: &Url, accept: &str) -> Result<Opened, FetchError> {
        let mut current = url.clone();
        for _ in 0..=MAX_REDIRECTS {
            self.check_destination(&current).await?;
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
            // Another host, or the same host moving from https down to plain http, is the caller's to decide on.
            if !same_site(&current, &next) || (current.scheme() == "https" && next.scheme() == "http") {
                return Err(FetchError::OtherSite(Box::new(Redirect {
                    from: current,
                    to: next,
                    status,
                })));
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

/// Two addresses belong to the same site: exactly the same host (`example.com` and `www.example.com` are two hosts,
/// since the person's rules may allow one and not the other) on the same port.
pub fn same_site(a: &Url, b: &Url) -> bool {
    let host = |u: &Url| u.host_str().unwrap_or("").to_ascii_lowercase();
    // A move between http and https on their usual ports keeps the site; a move to another port is another server.
    let port = |u: &Url| match (u.scheme(), u.port()) {
        ("http", None | Some(80)) | ("https", None | Some(443)) => None,
        (_, p) => p,
    };
    host(a) == host(b) && port(a) == port(b)
}

/// The address is on this machine or the local network, by its own text: `localhost` (and names under it), `*.local`
/// (mDNS), or a local address written as numbers (see [`local_ip`]).
pub fn is_local(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("");
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    match host.parse::<IpAddr>() {
        Ok(ip) => local_ip(ip),
        Err(_) => {
            let d = host.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local")
        }
    }
}

/// An address on this machine or a local network: the IPv4 loopback, private, link-local (which holds the cloud
/// metadata service, 169.254.169.254), shared (100.64/10, carrier-grade NAT and Tailscale), "this network" (0/8) and
/// broadcast addresses, and the IPv6 loopback, unspecified, unique-local and link-local ones, including IPv4 addresses
/// written as IPv6.
pub fn local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => local_v4(ip),
        IpAddr::V6(ip) => local_v6(ip),
    }
}

fn local_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64)
}

fn local_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return local_v4(v4);
    }
    let first = ip.segments()[0];
    ip.is_loopback() || ip.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// The hosts of the proxies set in the environment, which the guarded resolver lets lead anywhere: a proxy on the
/// local network is common, and the person chose it.
fn proxy_hosts() -> Vec<String> {
    let mut hosts = Vec::new();
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        let Some(value) = std::env::var(key).ok().filter(|v| !v.trim().is_empty()) else {
            continue;
        };
        let value = value.trim();
        let parsed = Url::parse(value).or_else(|_| Url::parse(&format!("http://{value}")));
        if let Some(host) = parsed.ok().and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            && !hosts.contains(&host)
        {
            hosts.push(host);
        }
    }
    hosts
}

/// The resolver for connections to addresses that aren't local: it refuses a name that leads to any local address,
/// so the connection can only go where a public name should.
struct GuardedResolver {
    lookup: Lookup,
    /// Names let through whatever they lead to (the proxies').
    exempt: Vec<String>,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        let exempt = self.exempt.contains(&host);
        let found = (self.lookup)(host.clone());
        Box::pin(async move {
            let ips = found.await?;
            if !exempt && let Some(ip) = ips.iter().find(|ip| local_ip(**ip)) {
                return Err(format!(
                    "{host} leads to {ip}, an address on this machine or the local network, which is reached only \
                     when it is given as such"
                )
                .into());
            }
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}

/// A redirect that wasn't followed.
#[derive(Debug)]
pub(crate) struct Redirect {
    from: Url,
    to: Url,
    status: StatusCode,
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
    /// A redirect to another host (boxed: two addresses would make every result large).
    OtherSite(Box<Redirect>),
    /// A public name that leads to this local address.
    LeadsHere(Url, IpAddr),
    TooLarge {
        url: Url,
        max: u64,
        size: Option<u64>,
    },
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
            FetchError::LeadsHere(url, ip) => write!(
                f,
                "{} leads to {ip}, an address on this machine or the local network, so it wasn't fetched. A local \
                 server is read only when its address is given as such (such as http://localhost:8080/).",
                shown(url)
            ),
            FetchError::OtherSite(r) => write!(
                f,
                "{} redirected ({}) to {}, on another host or without https. It wasn't followed; call again with \
                 that address to read it.",
                shown(&r.from),
                r.status.as_u16(),
                shown(&r.to)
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
    fn same_site_allows_scheme_changes_on_the_same_host_only() {
        assert!(same_site(&u("http://example.com/a"), &u("https://example.com/b")));
        assert!(same_site(&u("https://Example.com/a"), &u("https://example.com:443/b")));
        // Another host is another site, even one that differs only by `www.`: the rules may allow one and not the other.
        assert!(!same_site(&u("http://example.com/a"), &u("https://www.example.com/b")));
        assert!(!same_site(&u("https://www.example.com/a"), &u("https://example.com/b")));
        assert!(!same_site(&u("https://example.com/"), &u("https://evil.com/")));
        assert!(!same_site(&u("http://localhost:1/"), &u("http://localhost:2/")));
    }

    #[test]
    fn local_ips_are_recognised() {
        for local in [
            "127.0.0.1",
            "127.8.9.10",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "0.1.2.3",
            "255.255.255.255",
            "::1",
            "::",
            "fd00::1",
            "fc12::3",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            assert!(local_ip(local.parse().unwrap()), "{local}");
        }
        for public in [
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "2001:4860::8888",
            "::ffff:1.1.1.1",
        ] {
            assert!(!local_ip(public.parse().unwrap()), "{public}");
        }
        assert!(is_local(&u("http://100.100.100.100/")));
        assert!(is_local(&u("http://[fd00::1]/")));
    }

    /// A lookup that answers from a fixed table, counting the calls; names not in it aren't found.
    fn fake_lookup(table: &[(&str, &[&str])], calls: Arc<std::sync::atomic::AtomicUsize>) -> Lookup {
        let table: Vec<(String, Vec<IpAddr>)> = table
            .iter()
            .map(|(name, ips)| (name.to_string(), ips.iter().map(|ip| ip.parse().unwrap()).collect()))
            .collect();
        Arc::new(move |host: String| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let found = table.iter().find(|(name, _)| *name == host).map(|(_, ips)| ips.clone());
            Box::pin(async move { found.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound)) })
        })
    }

    /// A server on 127.0.0.1 that counts the connections it gets and answers each with a small page.
    async fn counting_server() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi")
                    .await;
            }
        });
        (port, hits)
    }

    #[tokio::test]
    async fn a_public_name_that_leads_somewhere_local_is_refused() {
        let (port, hits) = counting_server().await;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lookup = fake_lookup(
            &[
                ("internal.example", &["127.0.0.1"]),
                ("metadata.example", &["93.184.216.34", "169.254.169.254"]),
            ],
            calls.clone(),
        );
        let http = Http::build(&WebConfig::default(), Some(lookup), false);
        for name in ["internal.example", "metadata.example", "INTERNAL.example"] {
            let url = u(&format!("http://{name}:{port}/"));
            match http.open(&url, "*/*").await {
                Err(e @ FetchError::LeadsHere(..)) => {
                    assert!(e.to_string().contains("this machine or the local network"), "{e}")
                }
                Err(e) => panic!("{name}: expected a refusal, got {e}"),
                Ok(_) => panic!("{name}: expected a refusal, got a page"),
            }
        }
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
        // The address itself, written as a local one, is still read (the rules judge it by what it says).
        let opened = http.open(&u(&format!("http://127.0.0.1:{port}/")), "*/*").await;
        assert!(opened.is_ok());
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_second_dns_answer_cannot_lead_somewhere_local() {
        let (port, hits) = counting_server().await;
        // The first look finds a public address; every later one (the connection's own) finds the loopback.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        let lookup: Lookup = Arc::new(move |_host: String| {
            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let ip: IpAddr = if n == 0 { "93.184.216.34" } else { "127.0.0.1" }.parse().unwrap();
            Box::pin(async move { Ok(vec![ip]) })
        });
        let http = Http::build(&WebConfig::default(), Some(lookup), false);
        let err = match http.open(&u(&format!("http://rebind.example:{port}/")), "*/*").await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected a refusal"),
        };
        assert!(err.contains("leads to 127.0.0.1"), "{err}");
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "the connection looked the name up again"
        );
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing was sent");
    }

    #[tokio::test]
    async fn a_name_that_cannot_be_looked_up_here_is_left_to_the_proxy() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let http = Http::build(&WebConfig::default(), Some(fake_lookup(&[], calls.clone())), false);
        assert!(http.check_destination(&u("https://unknown.example/")).await.is_ok());
        assert!(http.check_destination(&u("https://93.184.216.34/")).await.is_ok());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "addresses written as numbers aren't looked up"
        );
        // The search service's address is the person's own setting, and isn't checked.
        let configured = Http::for_configured_server(&WebConfig::default());
        assert!(configured.check_destination(&u("http://searx.example/")).await.is_ok());
    }

    #[tokio::test]
    async fn the_guarded_resolver_lets_only_the_proxy_lead_somewhere_local() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resolver = GuardedResolver {
            lookup: fake_lookup(
                &[
                    ("proxy.lan", &["10.0.0.2"]),
                    ("evil.example", &["10.0.0.2"]),
                    ("ok.example", &["1.1.1.1"]),
                ],
                calls,
            ),
            exempt: vec!["proxy.lan".into()],
        };
        let resolve = |name: &str| resolver.resolve(name.parse().unwrap());
        assert!(resolve("proxy.lan").await.is_ok());
        assert!(resolve("ok.example").await.is_ok());
        let err = resolve("evil.example").await.err().unwrap().to_string();
        assert!(err.contains("leads to 10.0.0.2"), "{err}");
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
