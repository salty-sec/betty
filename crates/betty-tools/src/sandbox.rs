//! The sandbox commands run in.
//!
//! By default every command the model runs sees the whole system read-only, can write only inside the project (and
//! the temporary folder), and has no network but a private `localhost` that only this session's commands share
//! (`localnet.rs`), so a server started in one command can be tried from the next. The person can let it out (full
//! access), and can widen it in their settings: more folders to write, or the network on.
//!
//! On Linux there are two ways to build it, tried in this order:
//!
//! 1. **Betty's own helper.** Betty runs the command through itself (`betty sandbox-exec`), which, before starting
//!    the command, gives itself namespaces of its own (where the system allows it): a network with nothing in it
//!    but the session's own `localhost`;
//!    its own view of the mounts, in which the `.git`, `.betty` and `.claude` folders are read-only and the sockets
//!    of the person's session and of local services (the session bus, Docker, the display, ssh-agent) are hidden;
//!    and its own process numbers, so that everything the command starts ends with it. It then restricts which
//!    files may be written with Landlock (and on newer kernels which TCP ports may be reached, and which abstract
//!    sockets and processes outside may be reached), and installs a seccomp filter that refuses network sockets
//!    (except in the session's own network), typing into a terminal, and a handful of system calls a project's
//!    commands never need (tracing other
//!    processes, mounting, new user namespaces, loading kernel modules, io_uring). Landlock needs no special
//!    rights, so this works for an ordinary user on any recent kernel.
//! 2. **Bubblewrap**, when it is installed and the helper can't do all of that (a kernel without Landlock, or an
//!    old one), with the helper's seccomp filter inside it. There is no private `localhost` then.
//!
//! The page tools' browser runs through the helper too ([`Sandbox::browser`]), so that it can open what the session's
//! servers serve, and so that it can read only the project and the system, and write only its own profile.
//!
//! Before the first command, Betty checks that one of them really works ([`Sandbox::start`]). When neither works
//! fully (no namespaces allowed, or a Landlock too old to stop files being emptied), commands still run inside the
//! parts that work, but ask first, and Betty says why. When nothing works, Betty says so plainly and asks before
//! every command, because a command would then run outside it. It never falls back silently.

use crate::localnet::LocalNet;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, RwLock},
    time::Duration,
};

/// What a sandboxed command may do.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxPolicy {
    /// Folders the command may write in (the project first). Everything else is read-only.
    pub writable: Vec<PathBuf>,
    /// The command may use the network.
    pub network: bool,
    /// Without the network: give the session's commands a `localhost` of their own, which nothing outside the session
    /// is on.
    pub localhost: bool,
}

impl SandboxPolicy {
    /// The usual policy: write in the project and the temporary folders, no network but a private localhost.
    pub fn for_project(project: &Path) -> Self {
        let mut writable = vec![project.to_path_buf()];
        for tmp in [PathBuf::from("/tmp"), std::env::temp_dir()] {
            if !writable.contains(&tmp) {
                writable.push(tmp);
            }
        }
        SandboxPolicy {
            writable,
            network: false,
            localhost: true,
        }
    }
}

/// How far the sandbox got.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Not checked yet.
    Unchecked,
    /// Switched off by the person (full access, or `enabled = false` in the settings).
    Off,
    /// Working. `how` says what it uses, in words for the person.
    Ready { how: String },
    /// Wanted, but it can't start here, or only partly; `why` says why and what to change. Commands ask first. When
    /// it starts partly, they still run inside the parts that work.
    Unavailable { why: String },
}

#[derive(Clone, Debug, PartialEq)]
enum Backend {
    /// Betty's own helper: the `betty` program.
    Helper(PathBuf),
    /// Bubblewrap, with the helper inside it for the seccomp filter where there is a helper.
    Bubblewrap { bwrap: PathBuf, filter: Option<PathBuf> },
}

/// What the last check found.
#[derive(Clone, Debug)]
enum Found {
    /// Everything works: commands may run without asking.
    Working { how: String, backend: Backend },
    /// Only some of it works. Commands still run inside what works, but ask first.
    Partial { why: String, backend: Backend },
    /// Nothing works.
    Failed { why: String },
}

#[derive(Debug)]
struct Inner {
    /// The settings want the sandbox (it is checked even when the session starts in full access).
    configured: bool,
    /// Switched on now (full access switches it off).
    enabled: bool,
    found: Option<Found>,
    /// The session's private localhost, once the check has made one.
    localhost: Option<Arc<LocalNet>>,
}

/// The sandbox for one session.
#[derive(Debug)]
pub struct Sandbox {
    policy: SandboxPolicy,
    /// The `betty` program, which runs commands through `betty sandbox-exec`. None: only bubblewrap is tried, without
    /// the seccomp filter.
    helper: Option<PathBuf>,
    inner: RwLock<Inner>,
}

impl Sandbox {
    pub fn new(policy: SandboxPolicy, helper: Option<PathBuf>, enabled: bool) -> Self {
        Sandbox {
            policy,
            helper,
            inner: RwLock::new(Inner {
                configured: enabled,
                enabled,
                found: None,
                localhost: None,
            }),
        }
    }

    pub fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    /// Check that the sandbox works, and pick how to build it. Safe to call again. It checks whenever the settings
    /// want the sandbox, even while full access has switched it off, so that leaving full access finds it checked.
    pub async fn start(&self) -> Status {
        let wanted = self.inner.read().is_ok_and(|i| i.configured || i.enabled);
        if wanted {
            let localhost = self.make_localhost();
            let (found, localhost) = self.probe(localhost).await;
            if let Ok(mut inner) = self.inner.write() {
                inner.found = Some(found);
                inner.localhost = localhost;
            }
        }
        self.status()
    }

    pub fn status(&self) -> Status {
        let Ok(inner) = self.inner.read() else {
            return Status::Unchecked;
        };
        if !inner.enabled {
            return Status::Off;
        }
        match &inner.found {
            None => Status::Unchecked,
            Some(Found::Working { how, .. }) => Status::Ready { how: how.clone() },
            Some(Found::Partial { why, .. } | Found::Failed { why }) => Status::Unavailable { why: why.clone() },
        }
    }

    /// The sandbox is switched on (it may still be unavailable).
    pub fn wanted(&self) -> bool {
        self.inner.read().is_ok_and(|i| i.enabled)
    }

    /// Commands will run inside a sandbox that fully works, so they need not ask.
    pub fn active(&self) -> bool {
        self.inner
            .read()
            .is_ok_and(|i| i.enabled && matches!(i.found, Some(Found::Working { .. })))
    }

    /// Switch the sandbox on or off (full access switches it off). Switching it back on uses what the last check
    /// found; call [`Sandbox::start`] if it was never checked.
    pub fn set_enabled(&self, on: bool) {
        if let Ok(mut inner) = self.inner.write() {
            inner.enabled = on;
        }
    }

    /// How a command starts now: inside the sandbox when it is switched on and works at least partly; as it is
    /// otherwise.
    fn backend(&self) -> Option<Backend> {
        let inner = self.inner.read().ok()?;
        if !inner.enabled {
            return None;
        }
        match &inner.found {
            Some(Found::Working { backend, .. } | Found::Partial { backend, .. }) => Some(backend.clone()),
            _ => None,
        }
    }

    /// A private localhost for this session's commands, where they get one and it can be made. Checking again keeps
    /// the one there is, with the servers in it.
    fn make_localhost(&self) -> Result<Arc<LocalNet>, String> {
        if let Some(net) = self.inner.read().ok().and_then(|i| i.localhost.clone()) {
            return Ok(net);
        }
        if !cfg!(target_os = "linux") || self.policy.network || !self.policy.localhost {
            return Err(String::new());
        }
        let helper = self.helper.as_ref().ok_or("it needs Betty's own program")?;
        LocalNet::start(helper).map(Arc::new)
    }

    /// The process to join for the session's private localhost, when commands run in it now.
    fn localhost(&self) -> Option<Arc<LocalNet>> {
        let inner = self.inner.read().ok()?;
        if !inner.enabled || !matches!(&inner.found, Some(Found::Working { .. } | Found::Partial { .. })) {
            return None;
        }
        inner.localhost.clone()
    }

    /// Whether this session's commands share a `localhost` of their own now.
    pub fn has_localhost(&self) -> bool {
        self.localhost().is_some()
    }

    /// Whether commands run without the computer's network now: what one of them serves there is out of reach, except
    /// in the session's private localhost.
    pub fn empties_network(&self) -> bool {
        self.backend().is_some() && !self.policy.network
    }

    /// Whether a server is listening on `port` of the session's private localhost.
    pub fn serves(&self, port: u16) -> bool {
        self.localhost().is_some_and(|net| net.listening(port))
    }

    /// The start of a command that runs a browser, `program`, contained: it may read only the system's own folders and
    /// `read`, and write only in `write`. Add the browser's own arguments to it. With `private`, it is in the
    /// session's private localhost; without, it has the computer's network. None when Betty's helper can't do that
    /// here, or there is no private localhost now.
    ///
    /// The browser keeps its own sandbox for the pages it shows, which needs a few things a command is refused (user
    /// namespaces of its own), so the seccomp filter lets those through.
    pub fn browser(
        &self,
        program: &Path,
        read: &[PathBuf],
        write: &[PathBuf],
        private: bool,
    ) -> Option<std::process::Command> {
        let helper = match &self.inner.read().ok()?.found {
            Some(Found::Working {
                backend: Backend::Helper(helper),
                ..
            }) => helper.clone(),
            _ => return None,
        };
        let mut c = std::process::Command::new(helper);
        c.args(["sandbox-exec", "--browser"]);
        if private {
            c.arg("--localhost").arg(self.localhost()?.pid()?.to_string());
        } else {
            c.arg("--network");
        }
        for r in read {
            c.arg("--read").arg(r);
        }
        for w in write {
            c.arg("--write").arg(w);
        }
        for name in secret_variables() {
            c.env_remove(name);
        }
        c.arg("--").arg(program);
        Some(c)
    }

    /// A command that connects its standard input and output to `port` of the session's private localhost. None when
    /// there isn't one now.
    pub fn connect(&self, port: u16) -> Option<std::process::Command> {
        let pid = self.localhost()?.pid()?;
        let mut c = std::process::Command::new(self.helper.as_ref()?);
        c.args(["sandbox-exec", "--localhost", &pid.to_string()])
            .args(["--connect", &port.to_string()]);
        Some(c)
    }

    /// The command that runs `script` with the shell in `cwd`: inside the sandbox when it is switched on and works
    /// (fully, or partly), as it is otherwise. Whether it may run without asking is the permission policy's decision,
    /// made before this.
    pub fn command(&self, script: &str, cwd: &Path) -> tokio::process::Command {
        let shell = shell();
        let mut cmd = match self.backend() {
            Some(Backend::Helper(helper)) => {
                let mut c = tokio::process::Command::new(helper);
                let localhost = self.localhost().and_then(|net| net.pid());
                c.args(helper_args(&self.policy, localhost))
                    .arg(&shell)
                    .arg("-c")
                    .arg(script);
                c
            }
            Some(Backend::Bubblewrap { bwrap, filter }) => {
                let mut c = tokio::process::Command::new(bwrap);
                c.args(bwrap_args(&self.policy, cwd, filter.as_deref()))
                    .arg(&shell)
                    .arg("-c")
                    .arg(script);
                for name in SESSION_ENV {
                    c.env_remove(name);
                }
                c
            }
            None => {
                let mut c = tokio::process::Command::new(&shell);
                c.arg("-c").arg(script);
                c
            }
        };
        for name in secret_variables() {
            cmd.env_remove(name);
        }
        cmd.current_dir(cwd);
        cmd
    }

    /// Try each way of building the sandbox. The helper is tried inside the private localhost where there is one,
    /// and without it when that doesn't work; what is returned with the finding is the localhost commands will get.
    async fn probe(&self, localhost: Result<Arc<LocalNet>, String>) -> (Found, Option<Arc<LocalNet>>) {
        if !cfg!(target_os = "linux") {
            let why = "the sandbox is only built for Linux so far (on a Mac it will use the system's own sandbox \
                       profiles, in a later version)";
            return (Found::Failed { why: why.into() }, None);
        }
        let mut without = localhost.as_ref().err().cloned().unwrap_or_default();
        if let (Ok(net), Some(helper)) = (localhost, &self.helper)
            && let Some(pid) = net.pid()
        {
            match run_probe(self.helper_probe(helper, Some(pid))).await {
                Ok(text) => {
                    let report = Report::parse(&text);
                    if report.shortfall().is_none() && report.network == "localhost" {
                        let found = Found::Working {
                            how: report.describe(self.policy.network, ""),
                            backend: Backend::Helper(helper.clone()),
                        };
                        return (found, Some(net));
                    }
                }
                Err(why) => without = why,
            }
        }
        (self.probe_without_localhost(&without).await, None)
    }

    fn helper_probe(&self, helper: &Path, localhost: Option<u32>) -> tokio::process::Command {
        let mut c = tokio::process::Command::new(helper);
        c.args(helper_args(&self.policy, localhost))
            .arg("true")
            .env("BETTY_SANDBOX_REPORT", "1");
        c
    }

    /// `no_localhost` says why there is no private localhost, where one was wanted (empty where it wasn't).
    async fn probe_without_localhost(&self, no_localhost: &str) -> Found {
        let mut reasons = Vec::new();
        let mut partial = None;
        if let Some(helper) = &self.helper {
            match run_probe(self.helper_probe(helper, None)).await {
                Ok(text) => {
                    let report = Report::parse(&text);
                    match report.shortfall() {
                        None => {
                            return Found::Working {
                                how: report.describe(self.policy.network, no_localhost),
                                backend: Backend::Helper(helper.clone()),
                            };
                        }
                        Some(gaps) => partial = Some((gaps, Backend::Helper(helper.clone()))),
                    }
                }
                Err(why) => reasons.push(format!("Betty's own sandbox couldn't start: {why}")),
            }
        }
        match which("bwrap") {
            Some(bwrap) => {
                // With the helper's seccomp filter inside it where it can, without it otherwise.
                let mut tries = Vec::new();
                if let Some(helper) = &self.helper {
                    tries.push(Some(helper.clone()));
                }
                tries.push(None);
                let mut last = String::new();
                for filter in tries {
                    let mut c = tokio::process::Command::new(&bwrap);
                    c.args(bwrap_args(&self.policy, Path::new("/"), filter.as_deref()))
                        .arg("true");
                    match run_probe(c).await {
                        Ok(_) => {
                            let net = if self.policy.network {
                                "network on"
                            } else {
                                "no network"
                            };
                            let seccomp = if filter.is_some() {
                                "with the system-call filter"
                            } else {
                                "without the system-call filter (Betty's own program couldn't install it)"
                            };
                            return Found::Working {
                                how: format!(
                                    "bubblewrap, writing only in the allowed folders, with .git, .betty and .claude \
                                     read-only, the session's and local services' sockets hidden, {net}, {seccomp}"
                                ),
                                backend: Backend::Bubblewrap { bwrap, filter },
                            };
                        }
                        Err(why) => last = why,
                    }
                }
                reasons.push(format!(
                    "bubblewrap is installed but couldn't start: {last}{BWRAP_HINT}"
                ));
            }
            None => reasons.push("bubblewrap (bwrap) isn't installed".into()),
        }
        if let Some((gaps, backend)) = partial {
            return Found::Partial {
                why: format!(
                    "it only partly works here, so commands ask first (they still run inside the parts that work): \
                     {gaps}"
                ),
                backend,
            };
        }
        Found::Failed {
            why: reasons.join("; "),
        }
    }
}

const BWRAP_HINT: &str = ". On Ubuntu 24.04 and later, AppArmor stops programs from making the user namespaces \
bubblewrap needs unless a profile allows it (the bwrap-userns-restrict profile limits it further); allowing it is a \
system setting for you to choose, such as `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`";

const NAMESPACE_HINT: &str = "On Ubuntu 24.04 and later, AppArmor stops programs from making these namespaces unless \
a profile allows it; allowing it is a system setting for you to choose: an AppArmor profile for the betty program \
that allows `userns`, or `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`";

/// Variables named by [`hide_variables`]: the model server's key, which commands have no use for.
static HIDDEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Keep these variables out of every command's environment (and so out of anything a command could print into the
/// conversation and the session log): the session calls it with the model profile's key variable.
pub fn hide_variables(names: &[String]) {
    if let Ok(mut h) = HIDDEN.lock() {
        for n in names.iter().filter(|n| !n.is_empty()) {
            if !h.contains(n) {
                h.push(n.clone());
            }
        }
    }
}

/// The variables taken out of every command's environment: those [`hide_variables`] named, and any whose name ends
/// in `_API_KEY`, the usual name for a model service's key.
pub(crate) fn secret_variables() -> Vec<String> {
    let mut names: Vec<String> = HIDDEN.lock().map(|h| h.clone()).unwrap_or_default();
    for (k, _) in std::env::vars_os() {
        if let Some(k) = k.to_str()
            && k.ends_with("_API_KEY")
            && !names.iter().any(|n| n == k)
        {
            names.push(k.to_string());
        }
    }
    names
}

/// The variables that tell a program where the person's session bus, display, ssh-agent and gpg-agent are. They are
/// taken out of a sandboxed command's environment, as their sockets are hidden from it.
const SESSION_ENV: [&str; 9] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "DBUS_SYSTEM_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "GPG_AGENT_INFO",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "XAUTHORITY",
];

/// The folders, in the project and other folders a command may write, that hold settings, instructions or code
/// that runs later outside the sandbox: git's hooks and configuration, Betty's settings and skills, and Claude
/// Code's. The sandbox makes them read-only.
const PROTECTED_NAMES: [&str; 3] = [".git", ".betty", ".claude"];

/// How deep, and through how many folders, the search for nested `.git`, `.betty` and `.claude` folders goes (a
/// vendored repository's `.git`, say). The search runs before every command, so it is kept short.
const NESTED_DEPTH: usize = 4;
const NESTED_BUDGET: usize = 2_000;

/// Folders the search for nested ones doesn't go into: built or downloaded files, never a repository of their own
/// that the person works in.
const NESTED_SKIP: [&str; 2] = ["node_modules", "target"];

/// The helper's arguments for a command. `localhost` is the process whose private localhost it joins.
fn helper_args(policy: &SandboxPolicy, localhost: Option<u32>) -> Vec<String> {
    let mut a = vec!["sandbox-exec".to_string()];
    if let Some(pid) = localhost {
        a.extend(["--localhost".to_string(), pid.to_string()]);
    }
    for w in &policy.writable {
        a.push("--write".into());
        a.push(w.display().to_string());
    }
    if policy.network {
        a.push("--network".into());
    }
    a.push("--".into());
    a
}

fn bwrap_args(policy: &SandboxPolicy, cwd: &Path, filter: Option<&Path>) -> Vec<String> {
    let mut a: Vec<String> = ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]
        .map(String::from)
        .to_vec();
    // A folder that doesn't exist can't be bound, and a command can't create it either (as with Landlock).
    for w in &policy.writable {
        if w.exists() {
            let w = w.display().to_string();
            a.extend(["--bind".to_string(), w.clone(), w]);
        }
    }
    for p in protected_paths(&policy.writable) {
        let p = p.display().to_string();
        a.extend(["--ro-bind-try".to_string(), p.clone(), p]);
    }
    let hidden = hidden_paths(&policy.writable);
    for d in hidden.dirs {
        let d = d.display().to_string();
        a.extend(["--tmpfs".to_string(), d.clone(), "--remount-ro".to_string(), d]);
    }
    for f in hidden.files {
        a.extend([
            "--ro-bind-try".to_string(),
            "/dev/null".to_string(),
            f.display().to_string(),
        ]);
    }
    if !policy.network {
        a.push("--unshare-net".into());
    }
    a.extend(
        [
            "--unshare-pid",
            "--unshare-ipc",
            "--die-with-parent",
            "--new-session",
            "--chdir",
        ]
        .map(String::from),
    );
    a.push(cwd.display().to_string());
    a.push("--".into());
    if let Some(helper) = filter {
        a.extend([
            helper.display().to_string(),
            "sandbox-exec".into(),
            "--filter-only".into(),
        ]);
        if policy.network {
            a.push("--network".into());
        }
        a.push("--".into());
    }
    a
}

async fn run_probe(mut c: tokio::process::Command) -> Result<String, String> {
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(15), c.output())
        .await
        .map_err(|_| "the check took more than 15 seconds".to_string())?
        .map_err(|e| e.to_string())?;
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(err)
    } else if err.is_empty() {
        Err(format!("it ended with {}", out.status))
    } else {
        Err(err.replace("betty sandbox: ", ""))
    }
}

/// What the helper reports when asked (`network=localhost mounts=yes pid=yes landlock=fully abi=7 scope=yes`).
#[derive(Debug, Default, PartialEq)]
struct Report {
    landlock: String,
    abi: u32,
    scope: bool,
    network: String,
    mounts: bool,
    pid: bool,
}

impl Report {
    fn parse(text: &str) -> Report {
        let field = |k: &str| {
            text.split_whitespace()
                .find_map(|w| w.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
                .unwrap_or("")
                .to_string()
        };
        Report {
            landlock: field("landlock"),
            abi: field("abi").parse().unwrap_or(0),
            scope: field("scope") == "yes",
            network: field("network"),
            mounts: field("mounts") == "yes",
            pid: field("pid") == "yes",
        }
    }

    /// What keeps the helper from being a sandbox commands can run in without asking, in words for the person; None
    /// when nothing does.
    fn shortfall(&self) -> Option<String> {
        let mut gaps = Vec::new();
        if self.abi < 3 {
            gaps.push(format!(
                "this kernel's Landlock (version {}; Linux 6.2 and later have version 3) can't stop a command from \
                 emptying files it may only read",
                self.abi
            ));
        }
        if !self.mounts {
            gaps.push(format!(
                "this system doesn't let ordinary programs make the namespaces Betty uses to keep commands away from \
                 the project's .git, .betty and .claude folders and from the sockets of local services (such as the \
                 session bus, which can start programs outside the sandbox). {NAMESPACE_HINT}"
            ));
        }
        if gaps.is_empty() { None } else { Some(gaps.join("; ")) }
    }

    /// The report in words for the person. `no_localhost` says why commands have no private localhost, where they
    /// should have had one.
    fn describe(&self, network: bool, no_localhost: &str) -> String {
        let files = if self.landlock == "fully" {
            "Landlock limits writing to the allowed folders"
        } else {
            "Landlock limits writing to the allowed folders (this kernel supports most of it)"
        };
        let pid = if self.pid {
            ", and everything a command starts ends with it"
        } else {
            ""
        };
        let net = if network {
            "network allowed by your settings".to_string()
        } else {
            match self.network.as_str() {
                "localhost" => "no network but a private localhost, shared only by this session's commands and the \
                                page tools"
                    .into(),
                "namespace" if no_localhost.is_empty() => {
                    "no network (an empty network namespace, and sockets refused)".into()
                }
                "namespace" => format!(
                    "no network (an empty network namespace, and sockets refused; a private localhost for the \
                     session's servers couldn't be made: {no_localhost})"
                ),
                _ => "no network (sockets refused; this system doesn't allow a network namespace)".into(),
            }
        };
        format!(
            "Betty's own sandbox: {files}, with .git, .betty and .claude read-only, the session's and local services' \
             sockets hidden, {net}{pid}"
        )
    }
}

/// The shell commands run in: bash where it is installed, sh otherwise.
pub fn shell() -> String {
    if which("bash").is_some() {
        "bash".into()
    } else {
        "sh".into()
    }
}

/// Find a program on the PATH.
pub fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|p| p.is_file())
}

/// The folders (and the odd file) a sandboxed command mustn't change although they are inside a folder it may write:
/// `.git`, `.betty` and `.claude` at the top of each writable folder and a few levels down (see [`NESTED_DEPTH`]),
/// the folder a `.git` file points to (a worktree's or a submodule's) and the main repository's folder behind it,
/// and the person's own Betty and git settings. Only paths that exist inside a writable folder are listed, each once,
/// parents before what is inside them. A folder that doesn't exist yet can't be protected this way.
fn protected_paths(writable: &[PathBuf]) -> Vec<PathBuf> {
    let temps: Vec<PathBuf> = [PathBuf::from("/tmp"), std::env::temp_dir()]
        .iter()
        .filter_map(|t| t.canonicalize().ok())
        .collect();
    let roots: Vec<PathBuf> = writable.iter().filter_map(|w| w.canonicalize().ok()).collect();
    let mut found = Vec::new();
    for root in &roots {
        if temps.contains(root) {
            // The temporary folder is shared by everything on the machine: only its top is looked at.
            for name in PROTECTED_NAMES {
                protect_entry(&root.join(name), &mut found);
            }
            continue;
        }
        let mut queue = std::collections::VecDeque::from([(root.clone(), 0usize)]);
        let mut visited = 0;
        while let Some((dir, depth)) = queue.pop_front() {
            visited += 1;
            if visited > NESTED_BUDGET {
                break;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if PROTECTED_NAMES.contains(&name.as_ref()) {
                    protect_entry(&entry.path(), &mut found);
                } else if depth < NESTED_DEPTH
                    && !NESTED_SKIP.contains(&name.as_ref())
                    && entry.file_type().is_ok_and(|t| t.is_dir())
                {
                    queue.push_back((entry.path(), depth + 1));
                }
            }
        }
    }
    // The person's own settings, when a writable folder holds them (the home folder made writable, say).
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".config")));
    let mut own = Vec::new();
    if let Some(config) = &config {
        own.extend([config.join("betty"), config.join("git")]);
    }
    if let Some(home) = &home {
        own.extend([home.join(".gitconfig"), home.join(".claude"), home.join(".claude.json")]);
    }
    found.extend(own.iter().filter_map(|p| p.canonicalize().ok()));
    // Only what a command could write needs covering: anything else is read-only already. This also keeps a link
    // named `.git` that leads to `/` from making the whole system read-only for no gain.
    found.retain(|p| roots.iter().any(|r| p.starts_with(r)));
    tidy(found)
}

/// Add a `.git`, `.betty` or `.claude` entry (and what a `.git` file points to) to the protected paths. A link is
/// protected where it leads.
fn protect_entry(path: &Path, found: &mut Vec<PathBuf>) {
    let Ok(real) = path.canonicalize() else {
        return;
    };
    if real.is_file() && path.file_name().is_some_and(|n| n == ".git") {
        found.extend(git_file_targets(&real));
    }
    found.push(real);
}

/// A `.git` file (`gitdir: PATH`) points to the repository's folder for a worktree or a submodule; a worktree's
/// folder also names the main repository's folder (in `commondir`), where the hooks and the configuration are.
fn git_file_targets(file: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let Some(target) = text.lines().find_map(|l| l.strip_prefix("gitdir:")).map(str::trim) else {
        return Vec::new();
    };
    let base = file.parent().unwrap_or(Path::new("/"));
    let Ok(gitdir) = base.join(target).canonicalize() else {
        return Vec::new();
    };
    let mut out = vec![gitdir.clone()];
    if let Ok(common) = std::fs::read_to_string(gitdir.join("commondir"))
        && let Ok(common) = gitdir.join(common.trim()).canonicalize()
    {
        out.push(common);
    }
    out
}

/// Each path once, sorted, and none inside another (covering the outer one covers it).
fn tidy(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths.dedup();
    let mut out: Vec<PathBuf> = Vec::new();
    for p in paths {
        if !out.iter().any(|o| p.starts_with(o)) {
            out.push(p);
        }
    }
    out
}

/// Unix sockets a sandboxed command could use to have something outside the sandbox act for it: folders to cover
/// with an empty one, and single sockets to cover with `/dev/null`. The file of keys is covered the same way.
#[derive(Debug, Default, PartialEq)]
struct Hidden {
    dirs: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

/// What [`Hidden`] covers: the person's runtime folder (`/run/user/UID`: the session bus, Wayland, PipeWire, rootless
/// Docker and Podman, gpg-agent, the keyring's ssh-agent), the system bus, Docker, Podman, containerd, libvirt, LXD,
/// Incus and snapd, X11, Docker Desktop's and gpg-agent's sockets in the home folder, and the sockets the environment
/// names (`SSH_AUTH_SOCK`, `DBUS_SESSION_BUS_ADDRESS`, `DOCKER_HOST`, ...). A folder that holds a writable folder (a
/// temporary folder inside the runtime folder, say) isn't covered; the sockets in it are, one by one.
fn hidden_paths(writable: &[PathBuf]) -> Hidden {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        dirs.push(PathBuf::from(runtime));
    }
    #[cfg(target_os = "linux")]
    dirs.push(PathBuf::from(format!("/run/user/{}", nix::unistd::getuid())));
    for d in [
        "/run/dbus",
        "/var/run/dbus",
        "/run/podman",
        "/run/containerd",
        "/run/libvirt",
        "/var/run/libvirt",
        "/run/incus",
        "/var/lib/incus",
        "/var/lib/lxd",
        "/var/snap/lxd/common/lxd",
        "/tmp/.X11-unix",
        "/tmp/.ICE-unix",
    ] {
        dirs.push(PathBuf::from(d));
    }
    for f in [
        "/run/docker.sock",
        "/var/run/docker.sock",
        "/run/snapd.socket",
        "/run/snapd-snap.socket",
    ] {
        files.push(PathBuf::from(f));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".docker/run"));
        dirs.push(home.join(".docker/desktop"));
        files.extend(sockets_in(&home.join(".gnupg"), 1, &[]));
    }
    // Not a socket, but as little a command's business: the keys of the person's MCP servers.
    files.extend(crate::mcp_servers::keys_path());
    for var in [
        "SSH_AUTH_SOCK",
        "DBUS_SESSION_BUS_ADDRESS",
        "DBUS_SYSTEM_BUS_ADDRESS",
        "DOCKER_HOST",
        "GPG_AGENT_INFO",
        "PULSE_SERVER",
    ] {
        if let Some(value) = std::env::var_os(var) {
            files.extend(socket_paths_in(&value.to_string_lossy()));
        }
    }
    let writable: Vec<PathBuf> = writable.iter().filter_map(|w| w.canonicalize().ok()).collect();
    let mut covered: Vec<PathBuf> = Vec::new();
    for d in dirs {
        let Ok(d) = d.canonicalize() else { continue };
        if !d.is_dir() {
            continue;
        }
        if writable.iter().any(|w| w.starts_with(&d)) {
            files.extend(sockets_in(&d, 3, &writable));
        } else {
            covered.push(d);
        }
    }
    let covered = tidy(covered);
    let mut sockets: Vec<PathBuf> = files
        .into_iter()
        .filter_map(|f| f.canonicalize().ok())
        .filter(|f| !f.is_dir() && !covered.iter().any(|d| f.starts_with(d)))
        .collect();
    sockets.sort();
    sockets.dedup();
    Hidden {
        dirs: covered,
        files: sockets,
    }
}

/// The paths of Unix sockets in a variable's value: `unix:path=/x,guid=...;unix:abstract=...` (D-Bus),
/// `unix:///x` (Docker), `/x:123:1` (gpg-agent) or a plain path.
fn socket_paths_in(value: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for part in value.split(';') {
        let part = part.trim();
        let path = if let Some(rest) = part.strip_prefix("unix:") {
            match rest.strip_prefix("//") {
                Some(p) => Some(p),
                None => rest
                    .split(',')
                    .find_map(|kv| kv.strip_prefix("path="))
                    .or_else(|| rest.starts_with('/').then_some(rest)),
            }
        } else if part.starts_with('/') {
            part.split(':').next()
        } else {
            None
        };
        if let Some(p) = path
            && p.starts_with('/')
        {
            out.push(PathBuf::from(p));
        }
    }
    out
}

/// The Unix sockets in a folder, down to `depth` levels, leaving out the writable folders.
fn sockets_in(dir: &Path, depth: usize, writable: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_socket() {
                out.push(path);
            } else if kind.is_dir() && depth > 1 && !writable.contains(&path) {
                out.extend(sockets_in(&path, depth - 1, writable));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (dir, depth, writable);
    out
}

/// The helper's side: what `betty sandbox-exec` runs. Parses its arguments, restricts this process, and starts the
/// command. Returns when the command has ended (with its exit code, or 128 and the number of the signal that ended
/// it), or on failure, with the exit code to use (125, as `env` and `docker` do when they couldn't start a command).
///
/// It runs in up to two stages. The first makes the namespaces and the mounts, then starts the second (the same
/// program, with `--init`) as the first process of the new process namespace, and passes on the signals Betty sends
/// it. The second leaves Betty's terminal (a session of its own), restricts itself with Landlock and seccomp, starts
/// the command, and waits for it; when it ends, the kernel ends everything else the command started. Where the
/// system allows no process namespace, the first stage restricts itself and becomes the command. Inside bubblewrap,
/// `--filter-only` installs the seccomp filter and becomes the command.
///
/// Three more uses, all for the session's private localhost (`localnet.rs`): `--hold-localhost` makes it and holds it
/// until its standard input closes; `--localhost PID` runs the command in the one that process holds; and with
/// `--connect PORT` in place of a command, the helper connects its standard input and output to a port there. And
/// `--browser` runs the page tools' browser ([`Sandbox::browser`]).
pub fn helper_main(args: &[String]) -> i32 {
    let order = match Order::parse(args) {
        Ok(order) => order,
        Err(why) => {
            eprintln!("betty sandbox: {why}");
            return 125;
        }
    };
    #[cfg(target_os = "linux")]
    {
        match order.stage {
            Stage::Outer => linux::outer(&order),
            Stage::Init => linux::init(&order),
            Stage::FilterOnly => linux::filter_only(&order),
            Stage::HoldLocalhost => linux::hold_localhost(),
            Stage::Connect(port) => linux::connect(&order, port),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = order;
        eprintln!("betty sandbox: the sandbox is only built for Linux so far");
        125
    }
}

/// Which part of the helper runs (see [`helper_main`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    Outer,
    Init,
    FilterOnly,
    HoldLocalhost,
    Connect(u16),
}

/// What the helper was asked to do.
#[derive(Clone, Debug, PartialEq)]
struct Order {
    stage: Stage,
    writable: Vec<PathBuf>,
    /// The only folders a browser may read, besides the system's own. Empty: everything may be read.
    readable: Vec<PathBuf>,
    /// The computer's own network.
    network: bool,
    /// The process that holds the private localhost to join.
    join: Option<u32>,
    /// The first stage has joined it (for the second, which can't join anything any more).
    joined: bool,
    browser: bool,
    argv: Vec<String>,
}

impl Order {
    fn parse(args: &[String]) -> Result<Order, String> {
        let mut o = Order {
            stage: Stage::Outer,
            writable: Vec::new(),
            readable: Vec::new(),
            network: false,
            join: None,
            joined: false,
            browser: false,
            argv: Vec::new(),
        };
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            let mut value = || rest.next().ok_or_else(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--write" => o.writable.push(PathBuf::from(value()?)),
                "--read" => o.readable.push(PathBuf::from(value()?)),
                "--network" => o.network = true,
                "--localhost" => {
                    let pid = value()?;
                    o.join = Some(pid.parse().map_err(|_| format!("{pid:?} isn't a process id"))?);
                }
                "--joined" => o.joined = true,
                "--browser" => o.browser = true,
                "--init" => o.stage = Stage::Init,
                "--filter-only" => o.stage = Stage::FilterOnly,
                "--hold-localhost" => o.stage = Stage::HoldLocalhost,
                "--connect" => {
                    let port = value()?;
                    o.stage = Stage::Connect(port.parse().map_err(|_| format!("{port:?} isn't a port"))?);
                }
                "--" => break,
                other => return Err(format!("unknown option {other:?}")),
            }
        }
        o.argv = rest.cloned().collect();
        if o.argv.is_empty() && !matches!(o.stage, Stage::HoldLocalhost | Stage::Connect(_)) {
            return Err("no command given".into());
        }
        Ok(o)
    }

    /// Whether the command may open network sockets: it has the computer's network, or it is in the private one, where
    /// there is nothing to reach but the session's own servers.
    fn sockets(&self) -> bool {
        self.network || self.joined
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Hidden, Order, SESSION_ENV, hidden_paths, protected_paths};
    use landlock::{
        ABI, Access, AccessFs, AccessNet, LandlockStatus, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        Scope, path_beneath_rules,
    };
    use nix::{
        mount::{MsFlags, mount},
        sched::CloneFlags,
        sys::{
            signal::{SigSet, SigmaskHow, Signal, kill, killpg, sigprocmask},
            socket::{AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, recv, sendto, socket},
            statvfs::{FsFlags, statvfs},
            wait::{WaitStatus, waitpid},
        },
        unistd::{Pid, setsid},
    };
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
        TargetArch, sock_filter,
    };
    use std::{
        collections::BTreeMap,
        fs::File,
        io::{Read, Write},
        os::{
            fd::AsRawFd,
            unix::{fs::MetadataExt, process::ExitStatusExt},
        },
        path::{Path, PathBuf},
    };

    /// Which namespaces the first stage got.
    #[derive(Debug)]
    struct Namespaces {
        /// A network of its own, with nothing in it (or the session's private localhost, where it joined that).
        network: bool,
        /// A view of the mounts of its own.
        mounts: bool,
        /// Process numbers of its own.
        pid: bool,
    }

    /// The first stage: namespaces and mounts, then the second stage (or, without a process namespace, the command
    /// itself).
    pub fn outer(order: &Order) -> i32 {
        let parent = std::os::unix::process::parent_id();
        let mut order = order.clone();
        if let Some(holder) = order.join {
            if let Err(why) = join(holder) {
                return fail(&format!("couldn't join the session's private localhost: {why}"));
            }
            order.joined = true;
        }
        let order = &order;
        let ns = match unshare(order) {
            Ok(ns) => ns,
            Err(why) => return fail(&why),
        };
        // When Betty ends, so does the helper, and with it the command and everything it started. This is tied to
        // the thread of Betty's that started the helper. It is set after the namespaces, because changing
        // credentials clears it.
        let _ = nix::sys::prctl::set_pdeathsig(Signal::SIGKILL);
        if std::os::unix::process::parent_id() != parent {
            return fail("the program that started the command ended before it started");
        }
        if ns.mounts
            && let Err(why) = protect(&protected_paths(&order.writable), &hidden_paths(&order.writable))
        {
            return fail(&why);
        }
        let network = if order.network {
            "on"
        } else if order.joined {
            "localhost"
        } else if ns.network {
            "namespace"
        } else {
            "filter"
        };
        let yes = |b: bool| if b { "yes" } else { "no" };
        let report = format!("network={network} mounts={} pid={}", yes(ns.mounts), yes(ns.pid));
        if ns.pid {
            say(&report);
            return supervise(order);
        }
        // No process namespace: this process restricts itself and becomes the command. It leaves Betty's terminal
        // where it can (not when it leads a process group, as when Betty runs it; seccomp still stops it typing
        // into the terminal).
        let _ = setsid();
        match restrict(order) {
            Ok(more) => say(&format!("{report} {more}")),
            Err(why) => return fail(&why),
        }
        exec(&order.argv)
    }

    /// Make the session's private localhost and hold it: a network namespace with its loopback interface switched on,
    /// which lasts as long as something is in it. This process stays in it, doing nothing, until its standard input
    /// closes: when Betty lets go of it, and also when Betty ends in any other way.
    pub fn hold_localhost() -> i32 {
        if let Err(e) = own_users(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNET) {
            return fail(&e);
        }
        if let Err(e) = loopback_up() {
            return fail(&format!("couldn't switch on its localhost: {e}"));
        }
        println!("ready");
        let _ = std::io::stdout().flush();
        let mut nothing = [0u8; 64];
        while matches!(std::io::stdin().read(&mut nothing), Ok(n) if n > 0) {}
        0
    }

    /// Connect standard input and output to a port of the private localhost: how Betty, which is outside it, talks to
    /// a browser inside it.
    pub fn connect(order: &Order, port: u16) -> i32 {
        let Some(holder) = order.join else {
            return fail("--connect needs --localhost");
        };
        if let Err(why) = join(holder) {
            return fail(&format!("couldn't join the session's private localhost: {why}"));
        }
        let _ = nix::sys::prctl::set_pdeathsig(Signal::SIGKILL);
        let stream = match std::net::TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => s,
            Err(e) => return fail(&format!("couldn't connect to port {port} there: {e}")),
        };
        let _ = stream.set_nodelay(true);
        let Ok(mut to) = stream.try_clone() else {
            return fail("couldn't use the connection");
        };
        std::thread::spawn(move || {
            pass(&mut std::io::stdin().lock(), &mut to);
            let _ = to.shutdown(std::net::Shutdown::Write);
        });
        let mut from = stream;
        pass(&mut from, &mut std::io::stdout().lock());
        0
    }

    /// Hand on bytes as they come, until either side closes.
    fn pass(from: &mut impl Read, to: &mut impl Write) {
        let mut buf = [0u8; 64 * 1024];
        while let Ok(n) = from.read(&mut buf) {
            if n == 0 || to.write_all(&buf[..n]).is_err() || to.flush().is_err() {
                return;
            }
        }
    }

    /// Join the network of the process that holds the private localhost, through the user namespace that owns it.
    fn join(holder: u32) -> Result<(), String> {
        let place = |which: &str| format!("/proc/{holder}/ns/{which}");
        let open = |which: &str| File::open(place(which)).map_err(|e| format!("{}: {e}", place(which)));
        let here = || std::fs::metadata("/proc/self/ns/net").map(|m| m.ino());
        let before = here().map_err(|e| e.to_string())?;
        let (users, network) = (open("user")?, open("net")?);
        nix::sched::setns(&users, CloneFlags::CLONE_NEWUSER).map_err(|e| format!("its user namespace: {e}"))?;
        nix::sched::setns(&network, CloneFlags::CLONE_NEWNET).map_err(|e| format!("its network: {e}"))?;
        // From here on network sockets are let through, so make sure this isn't the network the helper started in.
        match here() {
            Ok(now) if now != before => Ok(()),
            _ => Err("it isn't a network of its own".into()),
        }
    }

    /// Switch on the loopback interface of the network this process is in, as `ip link set lo up` does. The kernel
    /// gives it 127.0.0.1 and ::1 then. It is asked over netlink: a header, and which interface to set which flag on.
    fn loopback_up() -> Result<(), String> {
        const RTM_NEWLINK: u16 = 16;
        const NLMSG_ERROR: u16 = 2;
        const NLM_F_REQUEST_ACK: u16 = 1 | 4;
        const LOOPBACK: i32 = 1; // Always the first interface of a network namespace.
        const IFF_UP: u32 = 1;
        const LENGTH: u32 = 32;
        let mut ask = Vec::with_capacity(LENGTH as usize);
        ask.extend(LENGTH.to_ne_bytes());
        ask.extend(RTM_NEWLINK.to_ne_bytes());
        ask.extend(NLM_F_REQUEST_ACK.to_ne_bytes());
        ask.extend(1u32.to_ne_bytes()); // a number for the question
        ask.extend(0u32.to_ne_bytes()); // to the kernel
        ask.extend(0u32.to_ne_bytes()); // address family and interface type: any
        ask.extend(LOOPBACK.to_ne_bytes());
        ask.extend(IFF_UP.to_ne_bytes()); // the flags' new values
        ask.extend(IFF_UP.to_ne_bytes()); // which flags to change
        let fd = socket(
            AddressFamily::Netlink,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC,
            SockProtocol::NetlinkRoute,
        )
        .map_err(|e| e.to_string())?;
        sendto(fd.as_raw_fd(), &ask, &NetlinkAddr::new(0, 0), MsgFlags::empty()).map_err(|e| e.to_string())?;
        // The answer: the same kind of header, then an error number (0: done, otherwise negative).
        let mut answer = [0u8; 1024];
        let n = recv(fd.as_raw_fd(), &mut answer, MsgFlags::empty()).map_err(|e| e.to_string())?;
        let kind = u16::from_ne_bytes([answer[4], answer[5]]);
        let code = i32::from_ne_bytes([answer[16], answer[17], answer[18], answer[19]]);
        if n < 20 || kind != NLMSG_ERROR {
            Err("the kernel's answer couldn't be read".into())
        } else if code != 0 {
            Err(std::io::Error::from_raw_os_error(-code).to_string())
        } else {
            Ok(())
        }
    }

    /// The second stage: the first process of the new process namespace.
    pub fn init(order: &Order) -> i32 {
        // The first stage blocks the signals it passes on, and a new process inherits that: unblock them, so the
        // command starts with none blocked.
        let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None);
        // A session of its own, with no terminal: the command can't reach Betty's.
        let _ = setsid();
        // When the first stage ends (Betty killed it, or Betty ended), this ends, and the kernel ends everything
        // else in the namespace.
        let _ = nix::sys::prctl::set_pdeathsig(Signal::SIGKILL);
        match restrict(order) {
            Ok(report) => say(&report),
            Err(why) => return fail(&why),
        }
        let child = match command(&order.argv).spawn() {
            Ok(c) => c,
            Err(e) => return couldnt_start(&order.argv[0], &e),
        };
        let pid = Pid::from_raw(child.id() as i32);
        // As the first process, it is the parent of every orphan in the namespace: reap them all, and end when the
        // command does.
        loop {
            match waitpid(None::<Pid>, None) {
                Ok(WaitStatus::Exited(p, code)) if p == pid => return code,
                Ok(WaitStatus::Signaled(p, sig, _)) if p == pid => return 128 + sig as i32,
                Ok(_) | Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => return fail(&format!("waiting for the command: {e}")),
            }
        }
    }

    /// Inside bubblewrap: only the seccomp filter, then the command.
    pub fn filter_only(order: &Order) -> i32 {
        if let Err(why) = seccomp(order) {
            return fail(&why);
        }
        say("filter=yes");
        exec(&order.argv)
    }

    /// The first stage, with a process namespace: start the second stage, pass on the signals Betty sends (to stop
    /// the command), and end with its exit code.
    fn supervise(order: &Order) -> i32 {
        let mut set = SigSet::empty();
        for sig in [
            Signal::SIGCHLD,
            Signal::SIGTERM,
            Signal::SIGINT,
            Signal::SIGHUP,
            Signal::SIGQUIT,
        ] {
            set.add(sig);
        }
        if let Err(e) = set.thread_block() {
            return fail(&format!("couldn't wait for signals: {e}"));
        }
        let mut c = std::process::Command::new("/proc/self/exe");
        c.arg("sandbox-exec").arg("--init");
        for w in &order.writable {
            c.arg("--write").arg(w);
        }
        for (set, flag) in [(order.network, "--network"), (order.joined, "--joined")] {
            if set {
                c.arg(flag);
            }
        }
        c.arg("--").args(&order.argv);
        let mut child = match c.spawn() {
            Ok(c) => c,
            Err(e) => return fail(&format!("couldn't start its second stage: {e}")),
        };
        let pid = Pid::from_raw(child.id() as i32);
        loop {
            match set.wait() {
                Ok(Signal::SIGCHLD) => match child.try_wait() {
                    Ok(Some(status)) => return status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
                    Ok(None) => continue,
                    Err(e) => return fail(&format!("waiting for the command: {e}")),
                },
                // The second stage leads the command's process group (and session). As the first process of its
                // namespace, it isn't touched by signals it doesn't handle; the command and its group are.
                Ok(sig) => {
                    if killpg(pid, sig).is_err() {
                        let _ = kill(pid, sig);
                    }
                }
                Err(_) => continue,
            }
        }
    }

    fn say(report: &str) {
        if std::env::var_os("BETTY_SANDBOX_REPORT").is_some() {
            eprintln!("{report}");
        }
    }

    fn fail(why: &str) -> i32 {
        eprintln!("betty sandbox: {why}");
        125
    }

    fn couldnt_start(program: &str, err: &std::io::Error) -> i32 {
        eprintln!("betty sandbox: couldn't start {program}: {err}");
        if err.kind() == std::io::ErrorKind::NotFound {
            127
        } else {
            126
        }
    }

    /// The command, without the variables that point at hidden sockets.
    fn command(argv: &[String]) -> std::process::Command {
        let mut c = std::process::Command::new(&argv[0]);
        c.args(&argv[1..]).env_remove("BETTY_SANDBOX_REPORT");
        for name in SESSION_ENV {
            c.env_remove(name);
        }
        c
    }

    fn exec(argv: &[String]) -> i32 {
        use std::os::unix::process::CommandExt;
        let err = command(argv).exec();
        couldnt_start(&argv[0], &err)
    }

    /// Make the namespaces: a user namespace (which lets an ordinary user make the others), a mount namespace, a
    /// process namespace and, without a network, a network namespace. Where the system refuses that, fewer.
    ///
    /// A command that joined the private localhost gets a user namespace of its own inside the one that owns that
    /// network, so it has no rights over the network itself. A browser gets no process namespace: it looks its own
    /// processes up in `/proc`, which shows them by their numbers outside, and Betty stops it by its process group.
    fn unshare(order: &Order) -> Result<Namespaces, String> {
        let net = if order.sockets() {
            CloneFlags::empty()
        } else {
            CloneFlags::CLONE_NEWNET
        };
        let user = CloneFlags::CLONE_NEWUSER;
        let pid = if order.browser {
            CloneFlags::empty()
        } else {
            CloneFlags::CLONE_NEWPID
        };
        let tries = [
            user | CloneFlags::CLONE_NEWNS | pid | net,
            user | CloneFlags::CLONE_NEWNS | net,
            user | net,
        ];
        for flags in tries {
            // A user namespace alone (the network on, and nothing else allowed) would add nothing.
            if flags == user {
                break;
            }
            match own_users(flags) {
                Ok(()) => {
                    return Ok(Namespaces {
                        network: order.joined || flags.contains(CloneFlags::CLONE_NEWNET),
                        mounts: flags.contains(CloneFlags::CLONE_NEWNS),
                        pid: flags.contains(CloneFlags::CLONE_NEWPID),
                    });
                }
                Err(why) if why.starts_with(KEEP) => return Err(why),
                Err(_) => continue,
            }
        }
        Ok(Namespaces {
            network: order.joined,
            mounts: false,
            pid: false,
        })
    }

    /// How the error starts when the namespaces were made but the user couldn't be kept inside: nothing works then.
    const KEEP: &str = "couldn't keep the";

    /// Make namespaces with a user namespace among them, and keep the same user and group inside it, so files are
    /// owned as before.
    fn own_users(flags: CloneFlags) -> Result<(), String> {
        use nix::unistd;
        let (uid, gid) = (unistd::getuid(), unistd::getgid());
        nix::sched::unshare(flags).map_err(|e| format!("this system doesn't allow the namespaces it needs ({e})"))?;
        let _ = std::fs::write("/proc/self/setgroups", "deny");
        std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))
            .map_err(|e| format!("{KEEP} user inside its namespace: {e}"))?;
        std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))
            .map_err(|e| format!("{KEEP} group inside its namespace: {e}"))?;
        Ok(())
    }

    /// In the helper's own mount namespace: make the protected folders read-only, cover the folders of sockets with
    /// an empty read-only folder, and single sockets with `/dev/null`. None of it is seen outside the namespace.
    fn protect(protected: &[PathBuf], hidden: &Hidden) -> Result<(), String> {
        let none = None::<&str>;
        mount(none, "/", none, MsFlags::MS_REC | MsFlags::MS_PRIVATE, none)
            .map_err(|e| format!("couldn't make its mounts its own: {e}"))?;
        for p in protected {
            read_only(p).map_err(|e| format!("couldn't make {} read-only: {e}", p.display()))?;
        }
        for d in &hidden.dirs {
            mount(
                Some("tmpfs"),
                d,
                Some("tmpfs"),
                MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC | MsFlags::MS_RDONLY,
                Some("size=4k,mode=755"),
            )
            .map_err(|e| format!("couldn't hide {}: {e}", d.display()))?;
        }
        for f in &hidden.files {
            mount(Some("/dev/null"), f, none, MsFlags::MS_BIND, none)
                .map_err(|e| format!("couldn't hide {}: {e}", f.display()))?;
        }
        Ok(())
    }

    /// Bind a path over itself and make the binding read-only. The flags its file system is mounted with (nosuid,
    /// nodev, noexec, the access-time ones) are kept, because a user namespace may not drop them.
    fn read_only(p: &Path) -> nix::Result<()> {
        let none = None::<&str>;
        mount(Some(p), p, none, MsFlags::MS_BIND | MsFlags::MS_REC, none)?;
        let mut flags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
        if let Ok(st) = statvfs(p) {
            let f = st.flags();
            for (fs, ms) in [
                (FsFlags::ST_NOSUID, MsFlags::MS_NOSUID),
                (FsFlags::ST_NODEV, MsFlags::MS_NODEV),
                (FsFlags::ST_NOEXEC, MsFlags::MS_NOEXEC),
                (FsFlags::ST_NOATIME, MsFlags::MS_NOATIME),
                (FsFlags::ST_NODIRATIME, MsFlags::MS_NODIRATIME),
                (FsFlags::ST_RELATIME, MsFlags::MS_RELATIME),
            ] {
                if f.contains(fs) {
                    flags |= ms;
                }
            }
        }
        mount(none, p, none, flags, none)
    }

    /// Landlock, then seccomp. Returns a short report of what was applied.
    fn restrict(order: &Order) -> Result<String, String> {
        let landlock = landlock(order)?;
        seccomp(order)?;
        Ok(landlock)
    }

    /// What a browser may read besides the folders it is given: the system's own folders, with programs, libraries,
    /// fonts and settings. Not the home folders, other disks, or the temporary folder.
    const SYSTEM: [&str; 18] = [
        "/usr",
        "/bin",
        "/sbin",
        "/lib",
        "/lib32",
        "/lib64",
        "/libx32",
        "/etc",
        "/opt",
        "/snap",
        "/nix",
        "/gnu",
        "/proc",
        "/sys",
        "/dev",
        "/var/cache/fontconfig",
        "/run/opengl-driver",
        "/run/current-system",
    ];

    /// Files (and TCP, where the kernel can) with Landlock; and, from Linux 6.12, no reaching abstract Unix sockets
    /// or sending signals outside the sandbox.
    fn landlock(order: &Order) -> Result<String, String> {
        let abi = ABI::V5;
        let fail = |e: landlock::RulesetError| format!("Landlock: {e}");
        let mut ruleset = Ruleset::default()
            .handle_access(AccessFs::from_all(abi))
            .map_err(fail)?;
        if !order.sockets() {
            // On kernels before 6.7 this is quietly left out (best effort); seccomp still refuses the sockets.
            ruleset = ruleset.handle_access(AccessNet::from_all(abi)).map_err(fail)?;
        }
        // Abstract sockets (an X server's, say) have no file to hide; without the network, a network namespace keeps
        // them apart too. Quietly left out before Linux 6.12.
        ruleset = ruleset.scope(Scope::AbstractUnixSocket | Scope::Signal).map_err(fail)?;
        let devices = [
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
            "/dev/tty",
            "/dev/ptmx",
            "/dev/pts",
            "/dev/shm",
        ];
        // A browser draws with the graphics card where it can, and sets up the sandbox of its page processes by
        // writing to its own files in /proc. (Other processes' files there stay out of reach: the kernel lets a
        // Landlocked process look into only those that are in the same sandbox.)
        let browser: &[&str] = if order.browser { &["/dev/dri", "/proc"] } else { &[] };
        let readable: Vec<PathBuf> = if order.readable.is_empty() {
            vec![PathBuf::from("/")]
        } else {
            let system = SYSTEM.iter().map(PathBuf::from);
            system.chain(order.readable.iter().cloned()).collect()
        };
        let status = ruleset
            .create()
            .map_err(fail)?
            .add_rules(path_beneath_rules(readable, AccessFs::from_read(abi)))
            .map_err(fail)?
            .add_rules(path_beneath_rules(devices, AccessFs::from_all(abi)))
            .map_err(fail)?
            .add_rules(path_beneath_rules(browser, AccessFs::from_all(abi)))
            .map_err(fail)?
            .add_rules(path_beneath_rules(&order.writable, AccessFs::from_all(abi)))
            .map_err(fail)?
            .restrict_self()
            .map_err(fail)?;
        let found = match status.landlock {
            LandlockStatus::Available { effective_abi, .. } => effective_abi as u32,
            _ => 0,
        };
        let enforced = match status.ruleset {
            RulesetStatus::FullyEnforced => "fully",
            RulesetStatus::PartiallyEnforced => "partially",
            RulesetStatus::NotEnforced => {
                return Err(
                    "this kernel doesn't have Landlock switched on (it needs Linux 5.13 or later with \
                            landlock in its list of security modules)"
                        .into(),
                );
            }
        };
        let scope = if found >= 6 { "yes" } else { "no" };
        Ok(format!("landlock={enforced} abi={found} scope={scope}"))
    }

    /// Never needed by a project's commands, and each one a way around the sandbox or into the kernel.
    const REFUSED: [i64; 30] = [
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsconfig,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_setns,
        libc::SYS_kexec_load,
        libc::SYS_kexec_file_load,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_perf_event_open,
        libc::SYS_bpf,
        libc::SYS_userfaultfd,
        // io_uring can open sockets without the socket system call, past the filter below.
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_acct,
        libc::SYS_quotactl,
    ];

    /// A rule that matches when argument `index` (its lower 32 bits) compares as `op` with `value`.
    fn arg(index: u8, op: SeccompCmpOp, value: u64) -> Result<SeccompRule, String> {
        let cond =
            SeccompCondition::new(index, SeccompCmpArgLen::Dword, op, value).map_err(|e| format!("seccomp: {e}"))?;
        SeccompRule::new(vec![cond]).map_err(|e| format!("seccomp: {e}"))
    }

    /// The seccomp programs: the main one, and one that answers `clone3` with "not implemented".
    pub(super) fn programs(order: &Order) -> Result<(BpfProgram, BpfProgram), String> {
        let e = |e: seccompiler::BackendError| format!("seccomp: {e}");
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        for call in REFUSED {
            rules.insert(call, Vec::new());
        }
        // Typing into a terminal (TIOCSTI), which whatever reads that terminal would take as typed, and the Linux
        // console's own requests (TIOCLINUX), which can do the same.
        // (The requests' type differs between C libraries; on some, the cast does nothing.)
        #[allow(clippy::unnecessary_cast)]
        let (tiocsti, tioclinux) = (libc::TIOCSTI as u64, libc::TIOCLINUX as u64);
        rules.insert(
            libc::SYS_ioctl,
            vec![arg(1, SeccompCmpOp::Eq, tiocsti)?, arg(1, SeccompCmpOp::Eq, tioclinux)?],
        );
        // A new user namespace would give the command every capability inside it, and with them much more of the
        // kernel to attack. A browser needs one, for the sandbox it puts its page processes in.
        let newuser = libc::CLONE_NEWUSER as u64;
        if !order.browser {
            rules.insert(
                libc::SYS_unshare,
                vec![arg(0, SeccompCmpOp::MaskedEq(newuser), newuser)?],
            );
            rules.insert(libc::SYS_clone, vec![arg(0, SeccompCmpOp::MaskedEq(newuser), newuser)?]);
        }
        let families: &[i32] = if order.network {
            &[]
        } else if order.sockets() {
            &[libc::AF_PACKET]
        } else {
            &[libc::AF_INET, libc::AF_INET6, libc::AF_PACKET]
        };
        if !families.is_empty() {
            let mut socket_rules = Vec::new();
            for family in families {
                socket_rules.push(arg(0, SeccompCmpOp::Eq, *family as u64)?);
            }
            rules.insert(libc::SYS_socket, socket_rules);
        }
        let arch: TargetArch = std::env::consts::ARCH
            .try_into()
            .map_err(|_| format!("seccomp: this processor ({}) isn't supported", std::env::consts::ARCH))?;
        let main = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EPERM as u32),
            arch,
        )
        .map_err(e)?;
        let main: BpfProgram = main.try_into().map_err(e)?;
        // clone3 keeps its flags where a filter can't read them, so a new user namespace can't be told apart:
        // answer that it isn't there, and the C library falls back to clone, whose flags the filter reads.
        let clone3 = SeccompFilter::new(
            BTreeMap::from([(libc::SYS_clone3, Vec::new())]),
            SeccompAction::Allow,
            SeccompAction::Errno(libc::ENOSYS as u32),
            arch,
        )
        .map_err(e)?;
        let clone3: BpfProgram = clone3.try_into().map_err(e)?;
        Ok((guard_x32(main), clone3))
    }

    /// On x86-64, the same system calls can be made with x32 numbers (the number with bit 30 set), which the
    /// compiled filter doesn't look at: put a check in front that refuses every number from 0x40000000 up.
    fn guard_x32(program: BpfProgram) -> BpfProgram {
        if !cfg!(target_arch = "x86_64") {
            return program;
        }
        const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
        const JEQ_K: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
        const JGE_K: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
        const RET_K: u16 = 0x06; // BPF_RET | BPF_K
        const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
        const X32_SYSCALL_BIT: u32 = 0x4000_0000;
        const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
        let op = |code, jt, jf, k| sock_filter { code, jt, jf, k };
        // Jumps are relative, so the compiled program after these needs no change. When the processor isn't
        // x86-64, the compiled program's own check refuses the call.
        let mut out = vec![
            op(LD_W_ABS, 0, 0, 4),              // the architecture
            op(JEQ_K, 0, 3, AUDIT_ARCH_X86_64), // not x86-64: on to the compiled program
            op(LD_W_ABS, 0, 0, 0),              // the system call's number
            op(JGE_K, 0, 1, X32_SYSCALL_BIT),   // below the x32 numbers: on to the compiled program
            op(RET_K, 0, 0, SECCOMP_RET_ERRNO | libc::EPERM as u32),
        ];
        out.extend(program);
        out
    }

    /// System calls with seccomp.
    fn seccomp(order: &Order) -> Result<(), String> {
        let (main, clone3) = programs(order)?;
        if !order.browser {
            seccompiler::apply_filter(&clone3).map_err(|e| format!("seccomp: {e}"))?;
        }
        seccompiler::apply_filter(&main).map_err(|e| format!("seccomp: {e}"))?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_x32_guard_comes_first_and_leaves_the_compiled_program_as_it_was() {
            let order = Order::parse(&["--".to_string(), "true".to_string()]).unwrap();
            let (main, clone3) = programs(&order).unwrap();
            assert!(main.len() < 4096 && clone3.len() < 4096);
            if cfg!(target_arch = "x86_64") {
                assert_eq!((main[0].code, main[0].k), (0x20, 4));
                assert_eq!((main[3].code, main[3].k), (0x35, 0x4000_0000));
                assert_eq!(main[4].k, 0x0005_0000 | libc::EPERM as u32);
                // The compiled program starts with its own architecture check.
                assert_eq!((main[5].code, main[5].k), (0x20, 4));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("betty-sandbox-unit-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn git_betty_and_claude_folders_are_found_at_the_top_and_nested() {
        let d = temp("protected");
        for p in [
            ".git/hooks",
            ".betty",
            "vendor/lib/.git",
            "a/b/c/d/e/.git",
            "node_modules/x/.git",
            "src",
        ] {
            std::fs::create_dir_all(d.join(p)).unwrap();
        }
        let found = protected_paths(std::slice::from_ref(&d));
        assert!(found.contains(&d.join(".git")), "{found:?}");
        assert!(found.contains(&d.join(".betty")), "{found:?}");
        assert!(found.contains(&d.join("vendor/lib/.git")), "{found:?}");
        // Deeper than the search goes, and inside a folder it skips.
        assert!(!found.contains(&d.join("a/b/c/d/e/.git")), "{found:?}");
        assert!(!found.contains(&d.join("node_modules/x/.git")), "{found:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_git_file_protects_the_folder_it_points_to_and_the_main_repository() {
        let d = temp("worktree");
        // A main repository whose folder isn't called .git (so only the worktree's .git file leads to it), and a
        // worktree of it; both inside a writable folder.
        let main = d.join("repos/main.git");
        let wt = d.join("wt");
        std::fs::create_dir_all(main.join("worktrees/wt")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(main.join("worktrees/wt/commondir"), "../..\n").unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join("worktrees/wt").display()),
        )
        .unwrap();
        let found = protected_paths(&[wt.clone(), d.clone()]);
        assert!(found.contains(&wt.join(".git")), "{found:?}");
        assert!(found.contains(&main), "{found:?}");
        // Outside every writable folder, nothing needs covering: it is read-only already.
        assert_eq!(protected_paths(std::slice::from_ref(&wt)), vec![wt.join(".git")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn socket_paths_are_read_from_the_usual_variables() {
        let p = |s: &str| vec![PathBuf::from(s)];
        assert_eq!(
            socket_paths_in("unix:path=/run/user/1000/bus,guid=abc"),
            p("/run/user/1000/bus")
        );
        assert_eq!(socket_paths_in("unix:abstract=/tmp/dbus-x"), Vec::<PathBuf>::new());
        assert_eq!(
            socket_paths_in("unix:///var/run/docker.sock"),
            p("/var/run/docker.sock")
        );
        assert_eq!(socket_paths_in("/run/gpg/S.gpg-agent:123:1"), p("/run/gpg/S.gpg-agent"));
        assert_eq!(socket_paths_in("/tmp/ssh-x/agent.1"), p("/tmp/ssh-x/agent.1"));
        assert_eq!(socket_paths_in("tcp://localhost:2375"), Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    #[test]
    fn a_runtime_folder_that_holds_a_writable_folder_has_its_sockets_hidden_one_by_one() {
        let d = temp("runtime");
        let runtime = d.join("run");
        std::fs::create_dir_all(runtime.join("tmp")).unwrap();
        std::fs::create_dir_all(runtime.join("gnupg")).unwrap();
        let bus = std::os::unix::net::UnixListener::bind(runtime.join("bus")).unwrap();
        let agent = std::os::unix::net::UnixListener::bind(runtime.join("gnupg/S.gpg-agent")).unwrap();
        let mine = std::os::unix::net::UnixListener::bind(runtime.join("tmp/mine")).unwrap();
        let found = sockets_in(&runtime, 3, &[runtime.join("tmp")]);
        assert!(found.contains(&runtime.join("bus")), "{found:?}");
        assert!(found.contains(&runtime.join("gnupg/S.gpg-agent")), "{found:?}");
        assert!(!found.contains(&runtime.join("tmp/mine")), "{found:?}");
        drop((bus, agent, mine));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_report_says_what_keeps_commands_asking() {
        let full = Report::parse("network=namespace mounts=yes pid=yes landlock=fully abi=7 scope=yes");
        assert_eq!(full.shortfall(), None);
        assert!(full.describe(false, "").contains("read-only"));
        assert!(
            full.describe(false, "too few namespaces")
                .contains("couldn't be made: too few namespaces")
        );
        let local = Report::parse("network=localhost mounts=yes pid=yes landlock=fully abi=7 scope=yes");
        assert_eq!(local.shortfall(), None);
        assert!(local.describe(false, "").contains("private localhost"));
        let old = Report::parse("network=namespace mounts=yes pid=yes landlock=partially abi=2 scope=no");
        assert!(old.shortfall().unwrap().contains("emptying files"));
        let no_ns = Report::parse("network=filter mounts=no pid=no landlock=fully abi=7 scope=yes");
        assert!(no_ns.shortfall().unwrap().contains(".git"));
        assert_eq!(Report::parse(""), Report::default());
    }

    #[test]
    fn the_helper_understands_what_it_is_given() {
        let parse = |args: &[&str]| Order::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        let policy = SandboxPolicy {
            writable: vec![PathBuf::from("/p")],
            network: false,
            localhost: true,
        };
        let mut args = helper_args(&policy, Some(42));
        assert_eq!(args.remove(0), "sandbox-exec");
        args.extend(["bash".into(), "-c".into(), "--network".into()]);
        let o = Order::parse(&args).unwrap();
        assert_eq!((o.stage, o.join, o.network), (Stage::Outer, Some(42), false));
        assert_eq!(o.writable, [PathBuf::from("/p")]);
        assert_eq!(o.argv, ["bash", "-c", "--network"]);
        // Asking to join a network isn't being in it: only the helper's first stage says that it has.
        assert!(!o.sockets());
        assert!(parse(&["--init", "--joined", "--", "x"]).unwrap().sockets());
        assert_eq!(parse(&["--hold-localhost"]).unwrap().stage, Stage::HoldLocalhost);
        assert_eq!(
            parse(&["--localhost", "7", "--connect", "80"]).unwrap().stage,
            Stage::Connect(80)
        );
        for bad in [&["--write"][..], &["--localhost", "x", "--", "a"], &["--what"], &["--"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn bubblewrap_gets_its_own_process_numbers_and_the_filter() {
        let d = temp("bwrap");
        std::fs::create_dir_all(d.join(".git")).unwrap();
        let policy = SandboxPolicy {
            writable: vec![d.clone()],
            network: false,
            localhost: true,
        };
        let a = bwrap_args(&policy, &d, Some(Path::new("/usr/bin/betty")));
        let joined = a.join(" ");
        for flag in [
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-net",
            "--die-with-parent",
            "--new-session",
        ] {
            assert!(a.iter().any(|x| x == flag), "{joined}");
        }
        assert!(
            joined.contains(&format!("--ro-bind-try {0}/.git {0}/.git", d.display())),
            "{joined}"
        );
        assert!(
            joined.ends_with("-- /usr/bin/betty sandbox-exec --filter-only --"),
            "{joined}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn starting_in_full_access_still_checks_so_leaving_it_finds_the_sandbox_checked() {
        let sb = Sandbox::new(SandboxPolicy::for_project(Path::new("/")), None, true);
        sb.set_enabled(false);
        assert_eq!(sb.start().await, Status::Off);
        sb.set_enabled(true);
        // Whatever this machine has, it was checked.
        assert_ne!(sb.status(), Status::Unchecked);
        let never = Sandbox::new(SandboxPolicy::for_project(Path::new("/")), None, false);
        assert_eq!(never.start().await, Status::Off);
        assert!(never.inner.read().unwrap().found.is_none());
    }
}
