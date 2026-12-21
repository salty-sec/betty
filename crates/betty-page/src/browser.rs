//! Starting the browser and stopping it again.
//!
//! The browser runs headless, in a process group of its own, with a fresh profile in a temporary folder that is
//! removed when it stops. It talks over two pipes rather than a debugging port: a port on localhost is open to every
//! program on the computer (and every user of a shared one), while a pipe is open only to Betty.

use crate::{PageConfig, find};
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
    /// Start the browser at `exe`.
    #[cfg(unix)]
    pub(crate) fn spawn(config: &PageConfig, exe: &Path) -> Result<(Process, Pipes), String> {
        use command_fds::{CommandFdExt, FdMapping};
        use std::os::{fd::OwnedFd, unix::process::CommandExt};

        let profile = make_profile_dir()?;
        let cleanup = |e: String| {
            let _ = std::fs::remove_dir_all(&profile);
            e
        };
        let (browser_reads, to_browser) =
            std::io::pipe().map_err(|e| cleanup(format!("Couldn't make a pipe for the browser: {e}.")))?;
        let (from_browser, browser_writes) =
            std::io::pipe().map_err(|e| cleanup(format!("Couldn't make a pipe for the browser: {e}.")))?;
        let args = launch_args(config, exe, &profile, running_as_root());
        let mut child = {
            // The command holds the browser's ends of the pipes until it is dropped, at the end of this block, so
            // that Betty sees the pipe close when the browser exits.
            let mut command = Command::new(exe);
            command
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .process_group(0)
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
            command
                .spawn()
                .map_err(|e| cleanup(format!("Couldn't start the browser at {}: {e}.", exe.display())))?
        };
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
            Pipes {
                to_browser,
                from_browser,
            },
        ))
    }

    #[cfg(not(unix))]
    pub(crate) fn spawn(_config: &PageConfig, _exe: &Path) -> Result<(Process, Pipes), String> {
        Err("The page tools work on Linux and macOS only.".into())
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
    if lower.contains("error while loading shared libraries") {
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
