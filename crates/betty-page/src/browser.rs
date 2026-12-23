//! Starting the browser and stopping it again.
//!
//! The browser runs headless, in a process group of its own, with a fresh profile in a temporary folder that is
//! removed when it stops.
//!
//! A Chromium-family browser talks over two pipes rather than a debugging port: a port on localhost is open to every
//! program on the computer (and every user of a shared one), while a pipe is open only to Betty. Firefox has only a
//! port. In the session's private localhost, no other program is there to reach it but the session's own commands;
//! and it takes commands from one session at a time, which is Betty's (`firefox.rs`).
//!
//! Where Betty's sandbox can do it ([`Containment`]), the browser is contained: it can read the project and the
//! system's own files, and write only its profile. So a page that shows a file from elsewhere shows nothing, and
//! whoever did get hold of the browser would gain nothing by it.

use crate::{Containment, PageConfig, find, tab::Engine};
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

/// How much of the browser's error output is kept, to explain a failed start.
const STDERR_KEEP: usize = 8 * 1024;
/// Where requests that leave the computer are sent: the discard port on the loopback address, where nothing should be
/// listening, so they fail. This catches what the request interception can't see (WebSockets, requests from workers).
const DEAD_PROXY: &str = "http://127.0.0.1:9";

/// The browser's process, its group and its temporary profile.
pub(crate) struct Process {
    child: Option<Child>,
    /// The process group, while signalling it is safe (see [`Process::reaped`]).
    group: Option<i32>,
    profile: PathBuf,
    stderr: Arc<Mutex<String>>,
}

/// Which browser to start, and where.
pub(crate) struct Launch<'a> {
    pub config: &'a PageConfig,
    pub exe: &'a Path,
    pub engine: Engine,
    /// Contain it, and put it in the session's private localhost if so asked.
    pub containment: Option<&'a dyn Containment>,
    pub private: bool,
}

/// What the pipes look like from Betty's side.
pub(crate) struct Pipes {
    /// Commands go here (the browser's descriptor 3).
    pub to_browser: std::io::PipeWriter,
    /// Answers and events come from here (the browser's descriptor 4).
    pub from_browser: std::io::PipeReader,
}

/// The command-line switches for the browser.
pub(crate) fn launch_args(config: &PageConfig, exe: &Path, profile: &Path, root: bool) -> Vec<String> {
    let mut args = Vec::new();
    if !find::is_headless_shell(exe) {
        args.push("--headless=new".to_string());
    }
    args.extend(
        [
            "--remote-debugging-pipe",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-default-apps",
            "--disable-sync",
            "--disable-dev-shm-usage",
            "--disable-features=Translate,MediaRouter,OptimizationHints",
            "--metrics-recording-only",
            "--mute-audio",
            "--hide-scrollbars",
            "--password-store=basic",
            "--use-mock-keychain",
        ]
        .map(String::from),
    );
    args.push(format!("--user-data-dir={}", profile.display()));
    args.push(format!("--window-size={},{}", config.width, config.height));
    if !config.allow_external {
        // Belt and braces behind the request interception: anything that would leave the computer goes to a proxy
        // that isn't there, names other than localhost don't resolve (so nothing leaks through a DNS lookup), and
        // WebRTC may not send its own traffic around the proxy.
        args.push(format!("--proxy-server={DEAD_PROXY}"));
        args.push("--proxy-bypass-list=localhost;*.localhost;127.0.0.1/8;[::1]".into());
        // The rules apply to addresses written as numbers too, so the loopback addresses are left out by name.
        args.push(
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE localhost, EXCLUDE *.localhost, EXCLUDE 127.0.0.1, \
             EXCLUDE [::1], EXCLUDE ::1, EXCLUDE 0.0.0.0"
                .into(),
        );
        args.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into());
    }
    let sandbox = config.sandbox.unwrap_or(!root);
    if !sandbox {
        // The browser's own sandbox needs a user namespace or a setuid helper, and it refuses to start as root at
        // all, which is how most containers run. The pages it shows are the person's own files and local servers.
        args.push("--no-sandbox".into());
    }
    args.push("about:blank".into());
    args
}

/// Firefox's switches. The port is one the system picks, and Firefox says which ([`Process::port`]).
pub(crate) fn firefox_args(profile: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["--headless", "--no-remote", "--profile"].map(String::from).to_vec();
    args.push(profile.display().to_string());
    args.extend(["--remote-debugging-port", "0", "about:blank"].map(String::from));
    args
}

/// Firefox's preferences when it is driven.
///
/// Left alone, a driven Firefox changes some sixty preferences to suit the test suites it is usually driven by. One of
/// them lets a page opened from a file read every other file, which would show the model a page that works and the
/// person one that doesn't. They can only be refused together, so what is needed is set here instead.
const FIREFOX_PREFS: &[(&str, &str)] = &[
    ("remote.prefs.recommended", "false"),
    // Clicks and keys count from the first moment a page is there, and in a window nobody is looking at.
    ("dom.input_events.security.minNumTicks", "0"),
    ("dom.input_events.security.minTimeElapsedInMS", "0"),
    ("focusmanager.testmode", "true"),
    // No question about a script that takes long or a page with many dialogs: nobody would answer it.
    ("dom.max_script_run_time", "0"),
    ("dom.max_chrome_script_run_time", "0"),
    ("dom.ipc.reportProcessHangs", "false"),
    ("dom.successive_dialog_time_limit", "0"),
    // The page is as fast as one in front of the person.
    ("dom.ipc.processPriorityManager.enabled", "false"),
    ("threads.lower_mainthread_priority_in_background.enabled", "false"),
    ("browser.tabs.unloadOnLowMemory", "false"),
    // A server's error is shown as the server sent it, even when it sent nothing with it.
    ("browser.http.blank_page_with_error_response.enabled", "true"),
    // A computer without a network, and the private localhost, aren't "offline": localhost is there.
    ("network.manage-offline-status", "false"),
    // The little picture in the tab: nobody sees it, and a page without one isn't broken.
    ("browser.chrome.site_icons", "false"),
    // Scroll bars over the page rather than beside it, so pictures show the page at the width asked for.
    ("ui.useOverlayScrollbars", "1"),
    // 3D drawing, in software where there is no display (with MOZ_WEBGL_FORCE_EGL, see `spawn`).
    ("webgl.force-enabled", "true"),
    // Nothing kept: the profile is gone when the session ends.
    ("browser.cache.disk.enable", "false"),
    ("browser.sessionstore.resume_from_crash", "false"),
    ("browser.pagethumbnails.capturing_disabled", "true"),
    ("signon.rememberSignons", "false"),
    ("signon.autofillForms", "false"),
    // No pages of its own on the first start.
    ("browser.aboutwelcome.enabled", "false"),
    ("browser.preonboarding.enabled", "false"),
    ("browser.shell.checkDefaultBrowser", "false"),
    ("browser.startup.homepage_override.mstone", "\"ignore\""),
    ("startup.homepage_welcome_url", "\"about:blank\""),
    ("termsofuse.bypassNotification", "true"),
    ("datareporting.policy.dataSubmissionPolicyBypassNotification", "true"),
    // It asks nobody for anything by itself: no updates, no reports, no lists of sites, no looking up where it is.
    ("app.update.disabledForTesting", "true"),
    ("extensions.update.enabled", "false"),
    ("extensions.systemAddon.update.enabled", "false"),
    ("extensions.getAddons.cache.enabled", "false"),
    ("app.normandy.enabled", "false"),
    ("app.normandy.api_url", "\"\""),
    ("datareporting.policy.dataSubmissionEnabled", "false"),
    ("datareporting.healthreport.uploadEnabled", "false"),
    ("datareporting.usage.uploadEnabled", "false"),
    ("toolkit.telemetry.server", "\"\""),
    ("telemetry.fog.test.localhost_port", "-1"),
    ("telemetry.fog.init_on_shutdown", "false"),
    ("services.settings.server", "\"data:,#none/v1\""),
    ("security.remote_settings.intermediates.enabled", "false"),
    ("security.certerrors.mitm.priming.enabled", "false"),
    ("browser.safebrowsing.blockedURIs.enabled", "false"),
    ("browser.safebrowsing.downloads.enabled", "false"),
    ("browser.safebrowsing.malware.enabled", "false"),
    ("browser.safebrowsing.phishing.enabled", "false"),
    ("browser.search.update", "false"),
    ("browser.region.network.url", "\"\""),
    ("geo.provider.network.url", "\"\""),
    ("browser.newtabpage.enabled", "false"),
    ("browser.topsites.contile.enabled", "false"),
    ("browser.ml.enable", "false"),
    ("browser.translations.enable", "false"),
    ("dom.push.connection.enabled", "false"),
    ("network.captive-portal-service.enabled", "false"),
    ("network.connectivity-service.enabled", "false"),
];

/// Firefox's preferences for the profile, as its `user.js`.
pub(crate) fn firefox_prefs(config: &PageConfig) -> String {
    let mut prefs = FIREFOX_PREFS.to_vec();
    if !config.allow_external {
        // Belt and braces behind the request check, as for Chromium: what would leave the computer goes to a proxy
        // that isn't there, names aren't looked up ahead of time or elsewhere, and WebRTC keeps to the proxy.
        prefs.extend([
            ("network.proxy.type", "1"),
            ("network.proxy.http", "\"127.0.0.1\""),
            ("network.proxy.http_port", "9"),
            ("network.proxy.ssl", "\"127.0.0.1\""),
            ("network.proxy.ssl_port", "9"),
            ("network.proxy.failover_direct", "false"),
            (
                "network.proxy.no_proxies_on",
                "\"localhost, .localhost, 127.0.0.0/8, ::1\"",
            ),
            ("network.trr.mode", "5"),
            ("network.dns.disablePrefetch", "true"),
            ("network.prefetch-next", "false"),
            ("network.http.speculative-parallel-limit", "0"),
            ("media.peerconnection.ice.proxy_only", "true"),
        ]);
    }
    if config.sandbox == Some(false) {
        prefs.push(("security.sandbox.content.level", "0"));
    }
    prefs
        .iter()
        .map(|(name, value)| format!("user_pref(\"{name}\", {value});\n"))
        .collect()
}

/// What a contained browser may read besides the system's own files: the project, the browser's own folder (it may be
/// installed in the home folder), and the person's fonts.
fn readable(config: &PageConfig, exe: &Path) -> Vec<PathBuf> {
    let project = std::fs::canonicalize(&config.project).unwrap_or_else(|_| config.project.clone());
    let mut read = vec![project];
    if let Some(dir) = std::fs::canonicalize(exe).ok().as_deref().and_then(Path::parent) {
        read.push(dir.to_path_buf());
    }
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(data) = data_home() {
        read.push(data.join("fonts"));
    }
    if let Some(home) = var("HOME") {
        read.extend([".fonts", ".config/fontconfig", ".cache/fontconfig"].map(|p| home.join(p)));
    }
    read
}

/// Where the person's programs keep their data, fonts among it.
fn data_home() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    var("XDG_DATA_HOME").or_else(|| var("HOME").map(|h| h.join(".local/share")))
}

/// Whether Betty runs as root.
pub(crate) fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

impl Process {
    /// Start the browser. Returns the pipes to a Chromium-family browser; Firefox is reached by its port.
    #[cfg(unix)]
    pub(crate) fn spawn(launch: &Launch<'_>) -> Result<(Process, Option<Pipes>), String> {
        use command_fds::{CommandFdExt, FdMapping};
        use std::os::{fd::OwnedFd, unix::process::CommandExt};

        let Launch { config, exe, .. } = launch;
        let profile = make_profile_dir()?;
        let cleanup = |e: String| {
            let _ = std::fs::remove_dir_all(&profile);
            e
        };
        let mut command = match launch.containment {
            Some(c) => {
                let mut command = c
                    .browser(
                        exe,
                        &readable(config, exe),
                        std::slice::from_ref(&profile),
                        launch.private,
                    )
                    .ok_or_else(|| cleanup("Betty's sandbox can't hold the browser now.".into()))?;
                // The profile is the only folder it may write in.
                command.env("TMPDIR", &profile);
                command
            }
            None => Command::new(exe),
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0);
        let mut pipes = None;
        match launch.engine {
            Engine::Chrome => {
                let (browser_reads, to_browser) =
                    std::io::pipe().map_err(|e| cleanup(format!("Couldn't make a pipe for the browser: {e}.")))?;
                let (from_browser, browser_writes) =
                    std::io::pipe().map_err(|e| cleanup(format!("Couldn't make a pipe for the browser: {e}.")))?;
                command
                    .args(launch_args(config, exe, &profile, running_as_root()))
                    .fd_mappings(vec![
                        FdMapping {
                            parent_fd: OwnedFd::from(browser_reads),
                            child_fd: 3,
                        },
                        FdMapping {
                            parent_fd: OwnedFd::from(browser_writes),
                            child_fd: 4,
                        },
                    ])
                    .map_err(|e| cleanup(format!("Couldn't hand the pipes to the browser: {e}.")))?;
                // Google Chrome keeps its crash reports with the person's own profile whatever profile it is given, and
                // doesn't start where it can't write there.
                command.env("BREAKPAD_DUMP_LOCATION", profile.join("crashes"));
                pipes = Some(Pipes {
                    to_browser,
                    from_browser,
                });
            }
            Engine::Firefox => {
                std::fs::write(profile.join("user.js"), firefox_prefs(config))
                    .map_err(|e| cleanup(format!("Couldn't write the browser's settings: {e}.")))?;
                command.args(firefox_args(&profile));
                // Its own home, so nothing is left in the person's; their fonts are found through the data folder.
                if let Some(data) = data_home() {
                    command.env("XDG_DATA_HOME", data);
                }
                command
                    .env("HOME", &profile)
                    .env("XDG_CONFIG_HOME", profile.join("config"))
                    .env("XDG_CACHE_HOME", profile.join("cache"))
                    .env("MOZ_CRASHREPORTER_DISABLE", "1")
                    .env("GSETTINGS_BACKEND", "memory");
                // Without a display, Firefox draws 3D only when told to do it this way. The display is taken away
                // even where there is one, so that a page is drawn the same on every computer.
                command.env("MOZ_WEBGL_FORCE_EGL", "1");
                for name in ["DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"] {
                    command.env_remove(name);
                }
            }
        }
        let spawned = command
            .spawn()
            .map_err(|e| cleanup(format!("Couldn't start the browser at {}: {e}.", exe.display())));
        // The command holds the browser's ends of the pipes until it is dropped; Betty sees the pipe close when the
        // browser exits only once they are gone.
        drop(command);
        let mut child = spawned?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let keep = stderr.clone();
            // The browser writes a lot to its error output; reading it all keeps the pipe from filling up and
            // stalling the browser, and the last part explains a failed start.
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut text) = keep.lock() {
                        text.push_str(&String::from_utf8_lossy(&chunk[..n]));
                        if text.len() > STDERR_KEEP {
                            let mut cut = text.len() - STDERR_KEEP;
                            while !text.is_char_boundary(cut) {
                                cut += 1;
                            }
                            text.drain(..cut);
                        }
                    }
                }
            });
        }
        let group = i32::try_from(child.id()).ok();
        Ok((
            Process {
                child: Some(child),
                group,
                profile,
                stderr,
            },
            pipes,
        ))
    }

    #[cfg(not(unix))]
    pub(crate) fn spawn(_launch: &Launch<'_>) -> Result<(Process, Option<Pipes>), String> {
        Err("The page tools work on Linux and macOS only.".into())
    }

    /// The port Firefox takes commands on, once it says so. An error when it exits first, or takes longer than
    /// `timeout`.
    pub(crate) async fn port(&mut self, timeout: Duration) -> Result<u16, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(port) = port_in(&self.stderr_tail()) {
                return Ok(port);
            }
            if self.has_exited() {
                return Err("it exited straight away.".into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "it wasn't ready to be driven after {} seconds.",
                    timeout.as_secs()
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Whether the browser has exited (reaping it if so).
    pub(crate) fn has_exited(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return true;
        };
        match child.try_wait() {
            Ok(Some(_)) => {
                self.reaped();
                true
            }
            Ok(None) => false,
            Err(_) => true,
        }
    }

    /// The last of what the browser wrote to its error output.
    pub(crate) fn stderr_tail(&self) -> String {
        self.stderr.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// The browser's first process has just been reaped. Whatever it left running is killed straight away, once, and
    /// the group is never signalled again: the system may give its number to someone else once nothing in it is left
    /// (the same reasoning as for commands; see `Group` in the tools crate's `shell.rs`).
    fn reaped(&mut self) {
        self.child = None;
        if let Some(group) = self.group.take() {
            kill_group(group);
        }
    }

    /// Wait up to `grace` for the browser to exit by itself (after it was asked to close), then make sure it has.
    pub(crate) async fn stop(mut self, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        while tokio::time::Instant::now() < deadline {
            if self.has_exited() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Drop does the rest: kills what's left and removes the profile.
    }

    /// Kill the whole group now, reap the first process and remove the profile.
    fn kill_and_clean(&mut self) {
        if let Some(group) = self.group.take() {
            // The first process hasn't been reaped yet, so the group's number is still ours.
            kill_group(group);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // A killed process exits at once; reaping it keeps it from lingering as a zombie.
            let _ = child.wait();
        }
        remove_profile(&self.profile);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.kill_and_clean();
    }
}

#[cfg(unix)]
fn kill_group(group: i32) {
    use nix::{sys::signal, unistd::Pid};
    let _ = signal::killpg(Pid::from_raw(group), signal::Signal::SIGKILL);
}

#[cfg(not(unix))]
fn kill_group(_group: i32) {}

/// The port in Firefox's line `WebDriver BiDi listening on ws://127.0.0.1:41027`.
fn port_in(output: &str) -> Option<u16> {
    let (_, rest) = output.split_once("WebDriver BiDi listening on ws://")?;
    // Only once the whole line is there: half a number is a number too.
    let (address, _) = rest.split_once('\n')?;
    address.trim().rsplit(':').next()?.parse().ok()
}

/// A new, private folder for the browser's profile.
fn make_profile_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut last = String::new();
    for attempt in 0..20u32 {
        let dir = base.join(format!("betty-browser-{}-{stamp}-{attempt}", std::process::id()));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => last = e.to_string(),
        }
    }
    Err(format!(
        "Couldn't make a temporary folder for the browser's profile in {}: {last}.",
        base.display()
    ))
}

/// Remove the profile. The browser's helper processes may still be finishing a write as they die, so a failed removal
/// is tried once more.
fn remove_profile(profile: &Path) {
    if std::fs::remove_dir_all(profile).is_err() && profile.exists() {
        std::thread::sleep(Duration::from_millis(200));
        let _ = std::fs::remove_dir_all(profile);
    }
}

/// Explain a browser that didn't start, from what it wrote to its error output.
pub(crate) fn start_failure(exe: &Path, why: &str, stderr: &str) -> String {
    let mut out = format!("The browser at {} didn't start: {why}", exe.display());
    let lower = stderr.to_lowercase();
    if lower.contains("error while loading shared libraries") && find::engine(exe) == Engine::Firefox {
        out.push_str("\nIt is missing system libraries. Install your system's own Firefox package, which brings them.");
    } else if lower.contains("error while loading shared libraries") {
        out.push_str(
            "\nIt is missing system libraries. On Ubuntu or Debian, `npx playwright install-deps chromium` installs \
             them (it needs sudo); or install the distribution's chromium package, which brings its own.",
        );
    } else if lower.contains("no usable sandbox") || lower.contains("sandbox") && lower.contains("namespace") {
        out.push_str(
            "\nThe browser's own sandbox couldn't start (Ubuntu limits the user namespaces it needs). Either use a \
             browser installed from a package (Google Chrome's .deb carries a helper that works), or set \
             [pages] sandbox = false in the settings to run it without its sandbox.",
        );
    } else if lower.contains("running as root without --no-sandbox") {
        out.push_str("\nAs root the browser needs [pages] sandbox = false (or leave the setting out).");
    }
    let tail: String = {
        let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(8)..].join("\n")
    };
    if !tail.is_empty() {
        out.push_str("\nIts last output:\n");
        out.push_str(&tail);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> PageConfig {
        PageConfig::new("/tmp/project")
    }

    #[test]
    fn switches_for_a_full_browser() {
        let args = launch_args(&config(), Path::new("/usr/bin/chromium"), Path::new("/tmp/prof"), false);
        assert!(args.contains(&"--headless=new".to_string()));
        assert!(args.contains(&"--remote-debugging-pipe".to_string()));
        assert!(args.contains(&"--user-data-dir=/tmp/prof".to_string()));
        assert!(args.contains(&"--window-size=1280,800".to_string()));
        assert!(!args.contains(&"--no-sandbox".to_string()));
        assert!(args.iter().any(|a| a.starts_with("--proxy-server=")));
        assert_eq!(args.last().unwrap(), "about:blank");
    }

    #[test]
    fn headless_shell_gets_no_headless_switch() {
        let exe = Path::new("/x/chromium_headless_shell-1260/chrome-linux/headless_shell");
        let args = launch_args(&config(), exe, Path::new("/tmp/prof"), false);
        assert!(!args.iter().any(|a| a.starts_with("--headless")));
    }

    #[test]
    fn sandbox_is_off_only_for_root_unless_set() {
        let exe = Path::new("/usr/bin/chromium");
        let root = launch_args(&config(), exe, Path::new("/p"), true);
        assert!(root.contains(&"--no-sandbox".to_string()));
        let mut c = config();
        c.sandbox = Some(true);
        assert!(!launch_args(&c, exe, Path::new("/p"), true).contains(&"--no-sandbox".to_string()));
        c.sandbox = Some(false);
        assert!(launch_args(&c, exe, Path::new("/p"), false).contains(&"--no-sandbox".to_string()));
    }

    #[test]
    fn outside_requests_are_only_blocked_when_not_allowed() {
        let mut c = config();
        c.allow_external = true;
        let args = launch_args(&c, Path::new("/usr/bin/chromium"), Path::new("/p"), false);
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("--proxy-server=") || a.starts_with("--host-resolver-rules"))
        );
    }

    #[test]
    fn firefox_gets_its_own_profile_and_says_its_port() {
        let args = firefox_args(Path::new("/tmp/prof"));
        assert_eq!(args[..4], ["--headless", "--no-remote", "--profile", "/tmp/prof"]);
        let mut c = config();
        let prefs = firefox_prefs(&c);
        assert!(prefs.contains("user_pref(\"network.proxy.type\", 1);"));
        assert!(prefs.contains("user_pref(\"network.proxy.http\", \"127.0.0.1\");"));
        assert!(!prefs.contains("security.sandbox"));
        c.allow_external = true;
        c.sandbox = Some(false);
        let prefs = firefox_prefs(&c);
        assert!(!prefs.contains("network.proxy") && prefs.contains("security.sandbox.content.level"));
        assert_eq!(
            port_in("noise\nWebDriver BiDi listening on ws://127.0.0.1:41027\nmore"),
            Some(41027)
        );
        assert_eq!(port_in("WebDriver BiDi listening on ws://127.0.0.1:410"), None);
        assert_eq!(port_in("nothing yet\n"), None);
    }

    #[test]
    fn failures_are_explained() {
        let msg = start_failure(
            Path::new("/b/chrome"),
            "it exited.",
            "chrome: error while loading shared libraries: libnss3.so: cannot open shared object file\n",
        );
        assert!(msg.contains("install-deps"));
        assert!(msg.contains("libnss3"));
        let msg = start_failure(Path::new("/b/chrome"), "it exited.", "FATAL: No usable sandbox! ...");
        assert!(msg.contains("sandbox = false"));
    }

    #[test]
    fn profile_folders_are_private_and_unique() {
        let a = make_profile_dir().unwrap();
        let b = make_profile_dir().unwrap();
        assert_ne!(a, b);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o700);
        }
        remove_profile(&a);
        remove_profile(&b);
        assert!(!a.exists() && !b.exists());
    }
}
