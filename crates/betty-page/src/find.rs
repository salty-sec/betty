//! Finding a browser to drive: one of the Chromium family, or Firefox.
//!
//! The order: the path in the settings, the `BETTY_BROWSER` environment variable, the usual program names on `PATH`,
//! the usual install places on a Mac, and last the browsers Playwright downloads into its cache (which need no root
//! to install, so they are often the easiest to get). Where both kinds are installed, a Chromium-family browser is
//! taken, because it can be asked more: it stops for a check before it loads a file, too.

use crate::tab::Engine;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// The environment variable that names the browser, after the settings.
pub const BROWSER_ENV: &str = "BETTY_BROWSER";

/// Program names looked for on `PATH`, in order.
const NAMES: &[&str] = &[
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "microsoft-edge",
    "microsoft-edge-stable",
    "brave-browser",
    "headless_shell",
    "chrome-headless-shell",
    "chrome",
    "firefox",
    "firefox-esr",
    "firefox-developer-edition",
    "librewolf",
];

/// Where browsers usually live on a Mac.
const MAC_APPS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    "/Applications/Firefox.app/Contents/MacOS/firefox",
];

/// What the person is told when there is no browser, with ways to get one. It reaches them through the model, so it
/// doesn't name the program (the environment variable is in docs/pages.md).
pub(crate) const INSTALL_HINT: &str = "Install one of these, or set [pages] browser in the settings to a browser's \
     path:\n\
     - Firefox, as your system offers it\n\
     - Chromium: sudo apt install chromium (Debian), sudo dnf install chromium (Fedora), sudo pacman -S chromium \
     (Arch); on Ubuntu, Google Chrome's .deb package works better than the snap\n\
     - Without root, on any Linux: npx playwright install chromium-headless-shell";

/// Find a browser: the one given in the settings, then the environment, then the usual places.
pub fn find_browser(configured: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(path) = configured {
        return check_given(path, "The browser set in the settings ([pages] browser)");
    }
    if let Some(value) = std::env::var_os(BROWSER_ENV).filter(|v| !v.is_empty()) {
        return check_given(Path::new(&value), "The browser named in the environment");
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    if let Some(found) = on_path(&path_var, NAMES) {
        return Ok(inside_snap(found));
    }
    if cfg!(target_os = "macos")
        && let Some(found) = MAC_APPS.iter().map(PathBuf::from).find(|p| is_executable(p))
    {
        return Ok(found);
    }
    for cache in playwright_caches() {
        if let Some(found) = in_playwright_cache(&cache) {
            return Ok(found);
        }
    }
    Err(format!(
        "No browser was found for the page tools (they work with Firefox and the Chromium family). {INSTALL_HINT}"
    ))
}

/// Which kind of browser a program is, by its name.
pub(crate) fn engine(exe: &Path) -> Engine {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let firefox = ["firefox", "librewolf", "waterfox", "floorp"];
    if firefox.iter().any(|f| name.contains(f)) {
        Engine::Firefox
    } else {
        Engine::Chrome
    }
}

/// Firefox itself, when `found` is only what starts it from a snap (as on Ubuntu, where `firefox` on the `PATH` leads
/// to `snap run`). A snap runs in a confinement of its own, which keeps it from the profile folder Betty gives it and
/// doesn't start inside another sandbox; the program in the snap runs as well without. Other programs are returned as
/// they are.
fn inside_snap(found: PathBuf) -> PathBuf {
    const FIREFOX: &str = "/snap/firefox/current/usr/lib/firefox/firefox";
    if engine(&found) != Engine::Firefox || !is_executable(Path::new(FIREFOX)) {
        return found;
    }
    let real = std::fs::canonicalize(&found).unwrap_or_else(|_| found.clone());
    // /snap/bin/firefox is a link to the snap program, and Ubuntu's /usr/bin/firefox a short script that starts it.
    let starts_snap = found.starts_with("/snap/bin")
        || real.file_name().is_some_and(|n| n == "snap")
        || (std::fs::metadata(&real).is_ok_and(|m| m.len() < 8 * 1024)
            && std::fs::read_to_string(&real).is_ok_and(|text| text.contains("/snap/bin/firefox")));
    if starts_snap { PathBuf::from(FIREFOX) } else { found }
}

/// A browser named by the person: a path, or a program name to look up on `PATH`.
fn check_given(path: &Path, what: &str) -> Result<PathBuf, String> {
    if path.components().count() == 1 && !path.is_absolute() {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let name = path.to_string_lossy();
        return on_path(&path_var, &[name.as_ref()])
            .map(inside_snap)
            .ok_or_else(|| format!("{what}, {}, isn't on PATH.", path.display()));
    }
    if is_executable(path) {
        Ok(inside_snap(path.to_path_buf()))
    } else if path.exists() {
        Err(format!("{what}, {}, isn't a program that can be run.", path.display()))
    } else {
        Err(format!("{what}, {}, doesn't exist.", path.display()))
    }
}

/// The first of `names` found in the folders of a `PATH`-style list.
fn on_path(path_var: &OsString, names: &[&str]) -> Option<PathBuf> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path_var).collect();
    names
        .iter()
        .flat_map(|name| dirs.iter().map(move |dir| dir.join(name)))
        .find(|candidate| is_executable(candidate))
}

/// The folders Playwright may have downloaded browsers into.
fn playwright_caches() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH").filter(|v| !v.is_empty() && v != "0") {
        out.push(PathBuf::from(p));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        out.push(home.join(".cache/ms-playwright"));
        out.push(home.join("Library/Caches/ms-playwright"));
    }
    out
}

/// The newest browser in a Playwright cache. The headless shell comes first: it starts faster and uses less memory,
/// and it is all the page tools need.
pub(crate) fn in_playwright_cache(cache: &Path) -> Option<PathBuf> {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return None;
    };
    let mut shells = Vec::new();
    let mut full = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(revision) = name.rsplit('-').next().and_then(|r| r.parse::<u64>().ok()) else {
            continue;
        };
        if name.starts_with("chromium_headless_shell-") {
            shells.push((revision, entry.path()));
        } else if name.starts_with("chromium-") {
            full.push((revision, entry.path()));
        }
    }
    shells.sort_by_key(|s| std::cmp::Reverse(s.0));
    full.sort_by_key(|f| std::cmp::Reverse(f.0));
    const SHELL_PATHS: &[&str] = &[
        "chrome-headless-shell-linux64/chrome-headless-shell",
        "chrome-linux/headless_shell",
        "chrome-headless-shell-mac-arm64/chrome-headless-shell",
        "chrome-headless-shell-mac-x64/chrome-headless-shell",
        "chrome-mac/headless_shell",
    ];
    const FULL_PATHS: &[&str] = &[
        "chrome-linux64/chrome",
        "chrome-linux/chrome",
        "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-mac-x64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    ];
    let pick = |dirs: &[(u64, PathBuf)], inner: &[&str]| {
        dirs.iter()
            .flat_map(|(_, dir)| inner.iter().map(move |p| dir.join(p)))
            .find(|p| is_executable(p))
    };
    pick(&shells, SHELL_PATHS).or_else(|| pick(&full, FULL_PATHS))
}

/// Whether the browser is Chrome's headless shell, which is always headless and refuses `--headless=new`.
pub(crate) fn is_headless_shell(exe: &Path) -> bool {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    name.contains("headless_shell") || name.contains("headless-shell")
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "page-find-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    fn make_exe(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn playwright_cache_prefers_the_newest_headless_shell() {
        let cache = temp("pw");
        make_exe(&cache.join("chromium-1200/chrome-linux/chrome"));
        make_exe(&cache.join("chromium_headless_shell-1100/chrome-linux/headless_shell"));
        make_exe(&cache.join("chromium_headless_shell-1260/chrome-headless-shell-linux64/chrome-headless-shell"));
        std::fs::create_dir_all(cache.join("chromium_headless_shell-1300")).unwrap(); // half-downloaded: no program
        let found = in_playwright_cache(&cache).unwrap();
        assert!(found.ends_with("chromium_headless_shell-1260/chrome-headless-shell-linux64/chrome-headless-shell"));
        assert!(is_headless_shell(&found));
    }

    #[cfg(unix)]
    #[test]
    fn playwright_cache_falls_back_to_full_chromium() {
        let cache = temp("pw-full");
        make_exe(&cache.join("chromium-1100/chrome-linux/chrome"));
        make_exe(&cache.join("chromium-1200/chrome-linux64/chrome"));
        let found = in_playwright_cache(&cache).unwrap();
        assert!(found.ends_with("chromium-1200/chrome-linux64/chrome"));
        assert!(!is_headless_shell(&found));
        assert!(in_playwright_cache(&temp("pw-empty")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn path_search_follows_the_name_order() {
        let a = temp("path-a");
        let b = temp("path-b");
        make_exe(&b.join("chromium"));
        make_exe(&a.join("google-chrome"));
        std::fs::write(a.join("chromium-browser"), "not executable").unwrap();
        let path_var = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(on_path(&path_var, NAMES).unwrap(), b.join("chromium"));
    }

    #[test]
    fn the_kind_of_browser_is_told_by_its_name() {
        for name in ["firefox", "/usr/lib/firefox-esr/firefox-esr", "/opt/x/LibreWolf"] {
            assert_eq!(engine(Path::new(name)), Engine::Firefox, "{name}");
        }
        for name in [
            "/usr/bin/chromium",
            "google-chrome",
            "/x/headless_shell",
            "/home/me/firefox/chrome",
        ] {
            assert_eq!(engine(Path::new(name)), Engine::Chrome, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn what_starts_a_snap_is_told_from_firefox_itself() {
        let dir = temp("snap");
        make_exe(&dir.join("firefox"));
        assert_eq!(inside_snap(dir.join("firefox")), dir.join("firefox"));
        std::fs::write(dir.join("firefox"), "#!/bin/sh\nexec /snap/bin/firefox \"$@\"\n").unwrap();
        let found = inside_snap(dir.join("firefox"));
        // Only where that snap is installed.
        if Path::new("/snap/firefox/current/usr/lib/firefox/firefox").exists() {
            assert!(found.starts_with("/snap/firefox/current"), "{found:?}");
        } else {
            assert_eq!(found, dir.join("firefox"));
        }
        assert_eq!(inside_snap(dir.join("chromium")), dir.join("chromium"));
    }

    #[cfg(unix)]
    #[test]
    fn a_configured_browser_must_exist_and_run() {
        let dir = temp("given");
        make_exe(&dir.join("my-chrome"));
        std::fs::write(dir.join("plain"), "x").unwrap();
        assert_eq!(
            find_browser(Some(&dir.join("my-chrome"))).unwrap(),
            dir.join("my-chrome")
        );
        assert!(
            find_browser(Some(&dir.join("plain")))
                .unwrap_err()
                .contains("can be run")
        );
        assert!(
            find_browser(Some(&dir.join("missing")))
                .unwrap_err()
                .contains("doesn't exist")
        );
    }
}
