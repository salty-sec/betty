//! Which addresses the page tools may open, and which requests a page may make.
//!
//! The page tools are for the person's own work: files inside the project and servers running on this computer.
//! Anything on the internet is the web tools' job, so an address there is refused with a message that says so. The
//! same rule holds for what a page loads by itself: a local page can't pull in a script from a CDN, send data to a
//! server elsewhere or navigate away to one, unless the person has allowed outside requests in the settings.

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

/// May a page that is already open load `address` (a script, a picture, a frame, a form post, a navigation)?
///
/// Local addresses and files inside the project may be loaded, and so may the browser's own `data:`, `blob:` and
/// `about:` addresses, which never leave the computer. Everything else is refused unless `allow_external` is set.
pub(crate) fn request_allowed(address: &str, project: &Path, allow_external: bool) -> bool {
    let Ok(url) = Url::parse(address) else {
        return false;
    };
    match url.scheme() {
        "data" | "blob" | "about" => true,
        "http" | "https" | "ws" | "wss" => allow_external || is_local_host(&url),
        "file" => match url.to_file_path() {
            Ok(path) => file_allowed(&path, project),
            Err(()) => false,
        },
        _ => allow_external,
    }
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
    if address.starts_with("chrome-error:") {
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
        assert!(!request_allowed(link.as_str(), &proj, false));
    }

    #[test]
    fn requests_from_a_page_are_judged() {
        let (dir, proj) = project();
        let inside = Url::from_file_path(proj.join("index.html")).unwrap();
        let outside = Url::from_file_path(dir.join("secret.html")).unwrap();
        assert!(request_allowed(inside.as_str(), &proj, false));
        assert!(!request_allowed(outside.as_str(), &proj, false));
        let missing = Url::from_file_path(proj.join("nope.js")).unwrap();
        assert!(request_allowed(missing.as_str(), &proj, false));
        assert!(request_allowed("http://localhost:5173/src/main.js", &proj, false));
        assert!(request_allowed("data:image/png;base64,AAAA", &proj, false));
        assert!(request_allowed("blob:http://localhost/uuid", &proj, false));
        assert!(!request_allowed("https://cdn.jsdelivr.net/npm/x.js", &proj, false));
        assert!(!request_allowed("wss://example.com/socket", &proj, false));
        assert!(request_allowed("https://cdn.jsdelivr.net/npm/x.js", &proj, true));
        assert!(!request_allowed("not a url", &proj, true));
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
