//! Which addresses the page tools may open, and which requests a page may make.
//!
//! The page tools are for the person's own work: files inside the project and servers running on this computer.
//! Anything on the internet is the web tools' job, so an address there is refused with a message that says so. The
//! same rule holds for what a page loads by itself: a local page can't pull in a script from a CDN, send data to a
//! server elsewhere or navigate away to one, unless the person has allowed outside requests in the settings.
//!
//! A page is also kept to its own place on this computer ([`Scope`]). Pages are loaded without asking (looking at
//! one, and the check after an HTML file is edited), and their scripts run; this computer runs other services on
//! local ports (a model server, a notebook server, another project's development server) that trust whatever reaches
//! them from the computer itself. So a page opened from a file may load only files in the project, and a page served
//! from `localhost:PORT` may reach only the server on that port.

use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::{Component, Path, PathBuf},
};
use url::{Host, Url};

/// What the model is told when it asks for an address that isn't local.
pub(crate) const NOT_LOCAL: &str = "The page tools only open files in the project and pages served on this computer \
     (localhost, 127.0.0.1 or [::1], any port). Use the web tools for pages on the internet.";

/// Turn what the model wrote into an address the browser may open, or say why not.
///
/// Accepted forms: `http://` or `https://` on a local host (any port); `localhost:3000/path` without a scheme;
/// `file://` addresses and plain paths, which must lead to a file inside `project` (a relative path is taken from
/// the project folder, and a folder means its `index.html`). `project` must already be canonical.
pub(crate) fn resolve(input: &str, project: &Path) -> Result<Url, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err(
            "The url is empty. Give a file in the project (like index.html) or a local address \
                    (like http://localhost:3000)."
                .into(),
        );
    }
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let url = Url::parse(text).map_err(|e| format!("{text:?} isn't a valid address ({e})."))?;
        return local_http(url);
    }
    if lower.starts_with("file:") {
        let url = Url::parse(text).map_err(|e| format!("{text:?} isn't a valid file address ({e})."))?;
        let path = url
            .to_file_path()
            .map_err(|()| format!("{text:?} isn't a file address on this computer."))?;
        let mut out = file_in_project(&path, project)?;
        out.set_query(url.query());
        out.set_fragment(url.fragment());
        return Ok(out);
    }
    if looks_like_local_host(&lower) {
        let url =
            Url::parse(&format!("http://{text}")).map_err(|e| format!("{text:?} isn't a valid address ({e})."))?;
        return local_http(url);
    }
    if has_scheme(&lower) {
        return Err(format!("{text:?} can't be opened. {NOT_LOCAL}"));
    }
    // A path. Try it whole first, since a file name may hold '?' or '#', then without a query or fragment.
    match file_in_project(&in_project(text, project), project) {
        Ok(url) => Ok(url),
        Err(first) => {
            let Some(cut) = text.find(['?', '#']) else {
                return Err(first);
            };
            let (path, rest) = text.split_at(cut);
            let mut url = file_in_project(&in_project(path, project), project).map_err(|_| first)?;
            let (query, fragment) = match rest.strip_prefix('?') {
                Some(after) => match after.split_once('#') {
                    Some((q, f)) => (Some(q), Some(f)),
                    None => (Some(after), None),
                },
                None => (None, rest.strip_prefix('#')),
            };
            url.set_query(query);
            url.set_fragment(fragment);
            Ok(url)
        }
    }
}

/// Where the page a tab was asked to open lives, which decides what else it may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// A file in the project: it may load other files in the project, and nothing on a local port.
    File,
    /// A page served on this computer: it may reach the server on its own port, and no other local port.
    Server { port: u16 },
}

impl Scope {
    /// The scope of an address the tools open (one [`resolve`] accepted). None for anything else.
    pub(crate) fn of(url: &Url) -> Option<Scope> {
        match url.scheme() {
            "file" => Some(Scope::File),
            "http" | "https" if is_local_host(url) => url.port_or_known_default().map(|port| Scope::Server { port }),
            _ => None,
        }
    }
}

/// What a request from a page gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow,
    /// It would leave the computer, and outside requests aren't allowed.
    NotLocal,
    /// It stays on the computer but leaves the page's own place: a file outside the project, a local port from a
    /// page opened as a file, or another local port from a served page.
    OffSite,
}

/// May a page that is already open load `address` (a script, a picture, a frame, a form post, a navigation)?
///
/// The browser's own `data:`, `blob:` and `about:` addresses never leave the computer and may always be loaded.
/// Files may be loaded only from inside the project, and by a page opened as a file (or before any page is open).
/// Addresses on this computer may be loaded by a page served on the same port, or by any page before a scope is set;
/// a page opened as a file never reaches a local port, even with `allow_external` set, since that setting is about
/// the internet. With `allow_external`, a served page may also reach other local ports and the internet, and a file
/// page the internet. Everything else is refused.
pub(crate) fn judge(address: &str, project: &Path, allow_external: bool, scope: Option<Scope>) -> Verdict {
    let Ok(url) = Url::parse(address) else {
        return Verdict::NotLocal;
    };
    let outside = if allow_external {
        Verdict::Allow
    } else {
        Verdict::NotLocal
    };
    match url.scheme() {
        "data" | "blob" | "about" => Verdict::Allow,
        "http" | "https" | "ws" | "wss" if is_local_host(&url) => match scope {
            None => Verdict::Allow,
            Some(Scope::File) => Verdict::OffSite,
            Some(Scope::Server { port }) if url.port_or_known_default() == Some(port) => Verdict::Allow,
            Some(Scope::Server { .. }) if allow_external => Verdict::Allow,
            Some(Scope::Server { .. }) => Verdict::OffSite,
        },
        "http" | "https" | "ws" | "wss" => outside,
        "file" => match url.to_file_path() {
            Ok(path) if file_allowed(&path, project) => match scope {
                Some(Scope::Server { .. }) => Verdict::OffSite,
                _ => Verdict::Allow,
            },
            _ => Verdict::OffSite,
        },
        _ => outside,
    }
}

/// May the tab show `address` as its page, with `scope` the place it was asked to open? The same rules as for a
/// request, plus the browser's own error page (shown when a load fails or is refused) and the empty page of a new tab.
/// Checked after every load and action, because a page can move itself somewhere no request check saw: the browser
/// may load another file without asking the request check first.
pub(crate) fn page_allowed(address: &str, project: &Path, allow_external: bool, scope: Option<Scope>) -> bool {
    address.is_empty() || is_error_page(address) || judge(address, project, allow_external, scope) == Verdict::Allow
}

/// The browser's own page about an address that didn't load or was refused.
pub(crate) fn is_error_page(address: &str) -> bool {
    ["chrome-error:", "about:neterror", "about:certerror"]
        .iter()
        .any(|p| address.starts_with(p))
}

/// An `http` or `https` address the browser may open, with `0.0.0.0` (which servers print when they listen on every
/// address, but browsers may refuse to visit) turned into the loopback address.
fn local_http(mut url: Url) -> Result<Url, String> {
    match url.host() {
        Some(Host::Ipv4(ip)) if ip.is_unspecified() => {
            let _ = url.set_ip_host(Ipv4Addr::LOCALHOST.into());
        }
        Some(Host::Ipv6(ip)) if ip.is_unspecified() => {
            let _ = url.set_ip_host(Ipv6Addr::LOCALHOST.into());
        }
        _ => {}
    }
    if is_local_host(&url) {
        Ok(url)
    } else {
        Err(format!("{} isn't a local address. {NOT_LOCAL}", url.as_str()))
    }
}

/// Whether an address's host is this computer.
fn is_local_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified() || is_mapped_loopback(ip),
        None => false,
    }
}

/// `::ffff:127.0.0.1` and its kin: an IPv4 loopback address written as IPv6.
fn is_mapped_loopback(ip: Ipv6Addr) -> bool {
    ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
}

/// `localhost:3000/x`, `127.0.0.1:8080`, `[::1]:5173`, `0.0.0.0:8000`: a local host written without a scheme.
fn looks_like_local_host(lower: &str) -> bool {
    let host_end = lower.find(['/', '?', '#']).unwrap_or(lower.len());
    let hostport = &lower[..host_end];
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, after)) if after.is_empty() || after.starts_with(':') => h,
            _ => return false,
        }
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    if hostport.contains(':') && !hostport.starts_with('[') {
        let port = hostport.rsplit(':').next().unwrap_or("");
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host == "0.0.0.0"
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// Whether the text starts with a scheme such as `https:`, `about:` or `javascript:`.
fn has_scheme(lower: &str) -> bool {
    let Some(colon) = lower.find(':') else {
        return false;
    };
    let scheme = &lower[..colon];
    !scheme.is_empty()
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.')
}

/// A path as the model wrote it, taken from the project folder when it's relative.
fn in_project(path: &str, project: &Path) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        project.join(p)
    }
}

/// The `file://` address of a file inside the project, following links, or why it can't be opened.
fn file_in_project(path: &Path, project: &Path) -> Result<Url, String> {
    let real = std::fs::canonicalize(path).map_err(|_| {
        format!(
            "There is no file at {}. Give a path inside the project, or a local address like http://localhost:3000.",
            path.display()
        )
    })?;
    if !real.starts_with(project) {
        return Err(format!(
            "{} is outside the project folder ({}). The page tools only open files inside the project.",
            path.display(),
            project.display()
        ));
    }
    let real = if real.is_dir() {
        let index = real.join("index.html");
        if !index.is_file() {
            return Err(format!(
                "{} is a folder with no index.html in it. Give the page's file name.",
                path.display()
            ));
        }
        index
    } else {
        real
    };
    Url::from_file_path(&real).map_err(|()| format!("{} can't be written as a file address.", real.display()))
}

/// May a page load this file? Files inside the project may be loaded. A file that doesn't exist can't leak anything,
/// so it is judged by its path as written, with any `..` refused.
fn file_allowed(path: &Path, project: &Path) -> bool {
    match std::fs::canonicalize(path) {
        Ok(real) => real.starts_with(project),
        Err(_) => path.starts_with(project) && !path.components().any(|c| matches!(c, Component::ParentDir)),
    }
}

/// A file address shown to the model as a path inside the project, which is shorter and easier to act on. Other
/// addresses are shown as they are.
pub(crate) fn display_url(address: &str, project: &Path) -> String {
    if is_error_page(address) {
        // Where the browser goes when a page couldn't load or was refused.
        return "the browser's error page (the last address didn't load or was refused)".to_string();
    }
    if let Ok(url) = Url::parse(address)
        && url.scheme() == "file"
        && let Ok(path) = url.to_file_path()
        && let Ok(rel) = path.strip_prefix(project)
    {
        let mut out = rel.display().to_string();
        if out.is_empty() {
            out.push('.');
        }
        if let Some(q) = url.query() {
            out.push('?');
            out.push_str(q);
        }
        if let Some(f) = url.fragment() {
            out.push('#');
            out.push_str(f);
        }
        return out;
    }
    address.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "page-rules-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let proj = dir.join("proj");
        std::fs::create_dir_all(proj.join("site/sub")).unwrap();
        std::fs::write(proj.join("index.html"), "<p>hi</p>").unwrap();
        std::fs::write(proj.join("site/index.html"), "<p>site</p>").unwrap();
        std::fs::write(proj.join("site/a b.html"), "x").unwrap();
        std::fs::write(dir.join("secret.html"), "secret").unwrap();
        let canon = std::fs::canonicalize(&proj).unwrap();
        (dir, canon)
    }

    #[test]
    fn local_http_addresses_are_allowed() {
        let p = Path::new("/nowhere");
        for ok in [
            "http://localhost:3000/",
            "https://localhost/x?y=1#z",
            "http://127.0.0.1:8080",
            "http://127.1.2.3/",
            "http://[::1]:5173/app",
            "http://app.localhost:3000/",
            "HTTP://LOCALHOST:3000/",
        ] {
            assert!(resolve(ok, p).is_ok(), "{ok} should be allowed");
        }
    }

    #[test]
    fn unspecified_address_becomes_loopback() {
        let p = Path::new("/nowhere");
        assert_eq!(
            resolve("http://0.0.0.0:8000/a", p).unwrap().as_str(),
            "http://127.0.0.1:8000/a"
        );
        assert_eq!(resolve("0.0.0.0:8000", p).unwrap().as_str(), "http://127.0.0.1:8000/");
        assert_eq!(resolve("http://[::]:8000/", p).unwrap().as_str(), "http://[::1]:8000/");
    }

    #[test]
    fn host_without_scheme_gets_http() {
        let p = Path::new("/nowhere");
        assert_eq!(
            resolve("localhost:3000/x", p).unwrap().as_str(),
            "http://localhost:3000/x"
        );
        assert_eq!(resolve("127.0.0.1:8080", p).unwrap().as_str(), "http://127.0.0.1:8080/");
        assert_eq!(resolve("[::1]:5173", p).unwrap().as_str(), "http://[::1]:5173/");
        assert_eq!(resolve("localhost", p).unwrap().as_str(), "http://localhost/");
    }

    #[test]
    fn internet_and_other_schemes_are_refused() {
        let p = Path::new("/nowhere");
        for bad in [
            "https://example.com/",
            "http://192.168.1.5:3000/",
            "http://10.0.0.1/",
            "http://localhost.example.com/",
            "http://127.0.0.1.nip.io/",
            "javascript:alert(1)",
            "data:text/html,<p>x</p>",
            "chrome://settings",
            "about:blank",
            "ftp://localhost/",
            "example.com",
        ] {
            let err = resolve(bad, p).unwrap_err();
            assert!(!err.is_empty(), "{bad} should be refused");
        }
        assert!(resolve("https://example.com/", p).unwrap_err().contains("web tools"));
    }

    #[test]
    fn files_inside_the_project_are_allowed() {
        let (_dir, proj) = project();
        let url = resolve("index.html", &proj).unwrap();
        assert_eq!(url.to_file_path().unwrap(), proj.join("index.html"));
        let url = resolve("site", &proj).unwrap();
        assert_eq!(url.to_file_path().unwrap(), proj.join("site/index.html"));
        let url = resolve("site/a b.html", &proj).unwrap();
        assert!(url.as_str().ends_with("site/a%20b.html"));
        let abs = proj.join("index.html");
        assert!(resolve(abs.to_str().unwrap(), &proj).is_ok());
        let file_url = Url::from_file_path(&abs).unwrap();
        assert!(resolve(file_url.as_str(), &proj).is_ok());
        let url = resolve("index.html#top", &proj).unwrap();
        assert_eq!(url.fragment(), Some("top"));
        let url = resolve("index.html?x=1#top", &proj).unwrap();
        assert_eq!(url.query(), Some("x=1"));
        assert_eq!(url.fragment(), Some("top"));
    }

    #[test]
    fn files_outside_the_project_are_refused() {
        let (dir, proj) = project();
        assert!(
            resolve("../secret.html", &proj)
                .unwrap_err()
                .contains("outside the project")
        );
        let outside = dir.join("secret.html");
        assert!(resolve(outside.to_str().unwrap(), &proj).is_err());
        assert!(resolve(Url::from_file_path(&outside).unwrap().as_str(), &proj).is_err());
        assert!(resolve("missing.html", &proj).unwrap_err().contains("no file"));
        assert!(resolve("site/sub", &proj).unwrap_err().contains("index.html"));
    }

    #[cfg(unix)]
    #[test]
    fn links_leading_out_of_the_project_are_refused() {
        let (dir, proj) = project();
        std::os::unix::fs::symlink(dir.join("secret.html"), proj.join("link.html")).unwrap();
        assert!(resolve("link.html", &proj).unwrap_err().contains("outside the project"));
        let link = Url::from_file_path(proj.join("link.html")).unwrap();
        assert_eq!(judge(link.as_str(), &proj, false, None), Verdict::OffSite);
    }

    #[test]
    fn requests_from_a_page_are_judged() {
        let (dir, proj) = project();
        let allowed = |address: &str, external: bool| judge(address, &proj, external, None) == Verdict::Allow;
        let inside = Url::from_file_path(proj.join("index.html")).unwrap();
        let outside = Url::from_file_path(dir.join("secret.html")).unwrap();
        assert!(allowed(inside.as_str(), false));
        assert_eq!(judge(outside.as_str(), &proj, true, None), Verdict::OffSite);
        let missing = Url::from_file_path(proj.join("nope.js")).unwrap();
        assert!(allowed(missing.as_str(), false));
        assert!(allowed("http://localhost:5173/src/main.js", false));
        assert!(allowed("data:image/png;base64,AAAA", false));
        assert!(allowed("blob:http://localhost/uuid", false));
        assert_eq!(
            judge("https://cdn.jsdelivr.net/npm/x.js", &proj, false, None),
            Verdict::NotLocal
        );
        assert!(!allowed("wss://example.com/socket", false));
        assert!(allowed("https://cdn.jsdelivr.net/npm/x.js", true));
        assert!(!allowed("not a url", true));
    }

    #[test]
    fn a_file_page_reaches_only_project_files() {
        let (dir, proj) = project();
        let index = Url::from_file_path(proj.join("index.html")).unwrap();
        assert_eq!(Scope::of(&index), Some(Scope::File));
        let file = Some(Scope::File);
        let other = Url::from_file_path(proj.join("site/index.html")).unwrap();
        assert_eq!(judge(other.as_str(), &proj, false, file), Verdict::Allow);
        let outside = Url::from_file_path(dir.join("secret.html")).unwrap();
        assert_eq!(judge(outside.as_str(), &proj, false, file), Verdict::OffSite);
        // No local port at all, outside requests allowed or not: a model server or notebook server trusts the
        // computer itself.
        for external in [false, true] {
            for local in [
                "http://localhost:11434/api/generate",
                "http://127.0.0.1:8888/api/kernels",
                "ws://[::1]:8888/",
                "http://app.localhost:3000/",
            ] {
                assert_eq!(judge(local, &proj, external, file), Verdict::OffSite, "{local}");
            }
        }
        assert_eq!(
            judge("https://cdn.example.com/x.js", &proj, false, file),
            Verdict::NotLocal
        );
        assert_eq!(judge("https://cdn.example.com/x.js", &proj, true, file), Verdict::Allow);
        assert_eq!(judge("data:text/plain,x", &proj, false, file), Verdict::Allow);
    }

    #[test]
    fn a_served_page_reaches_only_its_own_server() {
        let (_dir, proj) = project();
        let page = Url::parse("http://localhost:5173/app").unwrap();
        let scope = Scope::of(&page);
        assert_eq!(scope, Some(Scope::Server { port: 5173 }));
        assert_eq!(
            Scope::of(&Url::parse("https://localhost/").unwrap()),
            Some(Scope::Server { port: 443 })
        );
        assert_eq!(Scope::of(&Url::parse("https://example.com/").unwrap()), None);
        for same in [
            "http://localhost:5173/src/main.js",
            "ws://localhost:5173/hmr",
            "http://127.0.0.1:5173/api",
            "http://[::1]:5173/",
        ] {
            assert_eq!(judge(same, &proj, false, scope), Verdict::Allow, "{same}");
        }
        for other in [
            "http://localhost:11434/api/generate",
            "http://127.0.0.1:8888/",
            "ws://localhost:5174/",
        ] {
            assert_eq!(judge(other, &proj, false, scope), Verdict::OffSite, "{other}");
            assert_eq!(judge(other, &proj, true, scope), Verdict::Allow, "{other}");
        }
        let file = Url::from_file_path(proj.join("index.html")).unwrap();
        assert_eq!(judge(file.as_str(), &proj, true, scope), Verdict::OffSite);
        assert_eq!(judge("https://example.com/", &proj, false, scope), Verdict::NotLocal);
    }

    #[test]
    fn the_page_shown_is_checked_too() {
        let (dir, proj) = project();
        let file = Some(Scope::File);
        let outside = Url::from_file_path(dir.join("secret.html")).unwrap();
        assert!(!page_allowed(outside.as_str(), &proj, true, file));
        assert!(!page_allowed(outside.as_str(), &proj, true, None));
        assert!(!page_allowed("file:///etc/hostname", &proj, true, None));
        let inside = Url::from_file_path(proj.join("index.html")).unwrap();
        assert!(page_allowed(inside.as_str(), &proj, false, file));
        assert!(page_allowed("about:blank", &proj, false, file));
        assert!(page_allowed("", &proj, false, file));
        assert!(page_allowed("chrome-error://chromewebdata/", &proj, false, file));
        assert!(!page_allowed("http://localhost:8888/tree", &proj, true, file));
        let served = Some(Scope::Server { port: 3000 });
        assert!(page_allowed("http://localhost:3000/next", &proj, false, served));
        assert!(!page_allowed("http://localhost:8888/tree", &proj, false, served));
        assert!(!page_allowed("https://example.com/", &proj, false, served));
        assert!(page_allowed("https://example.com/", &proj, true, served));
    }

    #[test]
    fn file_addresses_are_shown_as_project_paths() {
        let (_dir, proj) = project();
        let url = Url::from_file_path(proj.join("site/a b.html")).unwrap();
        assert_eq!(display_url(url.as_str(), &proj), "site/a b.html");
        assert_eq!(display_url("http://localhost:3000/", &proj), "http://localhost:3000/");
        assert!(display_url("chrome-error://chromewebdata/", &proj).contains("error page"));
    }
}
