//! The sandbox commands run in.
//!
//! By default every command the model runs sees the whole system read-only, can write only inside the project (and
//! the temporary folder), and has no network. The person can let it out (full access), and can widen it in their
//! settings: more folders to write, or the network on.
//!
//! On Linux there are two ways to build it, tried in this order:
//!
//! 1. **Betty's own helper.** Betty runs the command through itself (`betty sandbox-exec`), which, before starting
//!    the command, gives itself namespaces of its own (where the system allows it): a network with nothing in it;
//!    its own view of the mounts, in which the `.git`, `.betty` and `.claude` folders are read-only and the sockets
//!    of the person's session and of local services (the session bus, Docker, the display, ssh-agent) are hidden;
//!    and its own process numbers, so that everything the command starts ends with it. It then restricts which
//!    files may be written with Landlock (and on newer kernels which TCP ports may be reached, and which abstract
//!    sockets and processes outside may be reached), and installs a seccomp filter that refuses network sockets,
//!    typing into a terminal, and a handful of system calls a project's commands never need (tracing other
//!    processes, mounting, new user namespaces, loading kernel modules, io_uring). Landlock needs no special
//!    rights, so this works for an ordinary user on any recent kernel.
//! 2. **Bubblewrap**, when it is installed and the helper can't do all of that (a kernel without Landlock, or an
//!    old one), with the helper's seccomp filter inside it.
//!
//! Before the first command, Betty checks that one of them really works ([`Sandbox::start`]). When neither works
//! fully (no namespaces allowed, or a Landlock too old to stop files being emptied), commands still run inside the
//! parts that work, but ask first, and Betty says why. When nothing works, Betty says so plainly and asks before
//! every command, because a command would then run outside it. It never falls back silently.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::RwLock,
    time::Duration,
};

/// What a sandboxed command may do.
#[derive(Clone, Debug, PartialEq)]
pub struct SandboxPolicy {
    /// Folders the command may write in (the project first). Everything else is read-only.
    pub writable: Vec<PathBuf>,
    /// The command may use the network.
    pub network: bool,
}

impl SandboxPolicy {
    /// The usual policy: write in the project and the temporary folders, no network.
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
            let found = self.probe().await;
            if let Ok(mut inner) = self.inner.write() {
                inner.found = Some(found);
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

    /// The command that runs `script` with the shell in `cwd`: inside the sandbox when it is switched on and works
    /// (fully, or partly), as it is otherwise. Whether it may run without asking is the permission policy's decision,
    /// made before this.
    pub fn command(&self, script: &str, cwd: &Path) -> tokio::process::Command {
        let shell = shell();
        let mut cmd = match self.backend() {
            Some(Backend::Helper(helper)) => {
                let mut c = tokio::process::Command::new(helper);
                c.args(helper_args(&self.policy)).arg(&shell).arg("-c").arg(script);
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

    async fn probe(&self) -> Found {
        if !cfg!(target_os = "linux") {
            return Found::Failed {
                why: "the sandbox is only built for Linux so far (on a Mac it will use the system's own sandbox \
                      profiles, in a later version)"
                    .into(),
            };
        }
        let mut reasons = Vec::new();
        let mut partial = None;
        if let Some(helper) = &self.helper {
            let mut c = tokio::process::Command::new(helper);
            c.args(helper_args(&self.policy))
                .arg("true")
                .env("BETTY_SANDBOX_REPORT", "1");
            match run_probe(c).await {
                Ok(text) => {
                    let report = Report::parse(&text);
                    match report.shortfall() {
                        None => {
                            return Found::Working {
                                how: report.describe(self.policy.network),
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
fn secret_variables() -> Vec<String> {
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

fn helper_args(policy: &SandboxPolicy) -> Vec<String> {
    let mut a = vec!["sandbox-exec".to_string()];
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

/// What the helper reports when asked (`network=namespace mounts=yes pid=yes landlock=fully abi=7 scope=yes`).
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

    /// The report in words for the person.
    fn describe(&self, network: bool) -> String {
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
                "namespace" => "no network (an empty network namespace, and sockets refused)".into(),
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
/// with an empty one, and single sockets to cover with `/dev/null`.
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
pub fn helper_main(args: &[String]) -> i32 {
    let mut writable = Vec::new();
    let mut network = false;
    let mut stage = Stage::Outer;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--write" if i + 1 < args.len() => {
                writable.push(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--network" => {
                network = true;
                i += 1;
            }
            "--init" => {
                stage = Stage::Init;
                i += 1;
            }
            "--filter-only" => {
                stage = Stage::FilterOnly;
                i += 1;
            }
            "--" => {
                i += 1;
                break;
            }
            other => {
                eprintln!("betty sandbox: unknown option {other:?}");
                return 125;
            }
        }
    }
    let argv = &args[i..];
    if argv.is_empty() {
        eprintln!("betty sandbox: no command given");
        return 125;
    }
    let policy = SandboxPolicy { writable, network };
    #[cfg(target_os = "linux")]
    {
        match stage {
            Stage::Outer => linux::outer(&policy, argv),
            Stage::Init => linux::init(&policy, argv),
            Stage::FilterOnly => linux::filter_only(&policy, argv),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (policy, stage);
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
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Hidden, SESSION_ENV, SandboxPolicy, hidden_paths, protected_paths};
    use landlock::{
        ABI, Access, AccessFs, AccessNet, LandlockStatus, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        Scope, path_beneath_rules,
    };
    use nix::{
        mount::{MsFlags, mount},
        sched::CloneFlags,
        sys::{
            signal::{SigSet, SigmaskHow, Signal, kill, killpg, sigprocmask},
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
        os::unix::process::ExitStatusExt,
        path::{Path, PathBuf},
    };

    /// Which namespaces the first stage got.
    #[derive(Debug)]
    struct Namespaces {
        /// A network of its own, with nothing in it.
        network: bool,
        /// A view of the mounts of its own.
        mounts: bool,
        /// Process numbers of its own.
        pid: bool,
    }

    /// The first stage: namespaces and mounts, then the second stage (or, without a process namespace, the command
    /// itself).
    pub fn outer(policy: &SandboxPolicy, argv: &[String]) -> i32 {
        let parent = std::os::unix::process::parent_id();
        let ns = match unshare(policy) {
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
            && let Err(why) = protect(&protected_paths(&policy.writable), &hidden_paths(&policy.writable))
        {
            return fail(&why);
        }
        let network = if policy.network {
            "on"
        } else if ns.network {
            "namespace"
        } else {
            "filter"
        };
        let yes = |b: bool| if b { "yes" } else { "no" };
        let report = format!("network={network} mounts={} pid={}", yes(ns.mounts), yes(ns.pid));
        if ns.pid {
            say(&report);
            return supervise(policy, argv);
        }
        // No process namespace: this process restricts itself and becomes the command. It leaves Betty's terminal
        // where it can (not when it leads a process group, as when Betty runs it; seccomp still stops it typing
        // into the terminal).
        let _ = setsid();
        match restrict(policy) {
            Ok(more) => say(&format!("{report} {more}")),
            Err(why) => return fail(&why),
        }
        exec(argv)
    }

    /// The second stage: the first process of the new process namespace.
    pub fn init(policy: &SandboxPolicy, argv: &[String]) -> i32 {
        // The first stage blocks the signals it passes on, and a new process inherits that: unblock them, so the
        // command starts with none blocked.
        let _ = sigprocmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None);
        // A session of its own, with no terminal: the command can't reach Betty's.
        let _ = setsid();
        // When the first stage ends (Betty killed it, or Betty ended), this ends, and the kernel ends everything
        // else in the namespace.
        let _ = nix::sys::prctl::set_pdeathsig(Signal::SIGKILL);
        match restrict(policy) {
            Ok(report) => say(&report),
            Err(why) => return fail(&why),
        }
        let child = match command(argv).spawn() {
            Ok(c) => c,
            Err(e) => return couldnt_start(&argv[0], &e),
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
    pub fn filter_only(policy: &SandboxPolicy, argv: &[String]) -> i32 {
        if let Err(why) = seccomp(policy) {
            return fail(&why);
        }
        say("filter=yes");
        exec(argv)
    }

    /// The first stage, with a process namespace: start the second stage, pass on the signals Betty sends (to stop
    /// the command), and end with its exit code.
    fn supervise(policy: &SandboxPolicy, argv: &[String]) -> i32 {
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
        for w in &policy.writable {
            c.arg("--write").arg(w);
        }
        if policy.network {
            c.arg("--network");
        }
        c.arg("--").args(argv);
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
    /// process namespace and, without the network, a network namespace. Where the system refuses that, fewer.
    fn unshare(policy: &SandboxPolicy) -> Result<Namespaces, String> {
        use nix::unistd;
        let net = if policy.network {
            CloneFlags::empty()
        } else {
            CloneFlags::CLONE_NEWNET
        };
        let user = CloneFlags::CLONE_NEWUSER;
        let tries = [
            user | CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID | net,
            user | CloneFlags::CLONE_NEWNS | net,
            user | net,
        ];
        let (uid, gid) = (unistd::getuid(), unistd::getgid());
        for flags in tries {
            // A user namespace alone (the network on, and nothing else allowed) would add nothing.
            if flags == user {
                break;
            }
            if nix::sched::unshare(flags).is_err() {
                continue;
            }
            // Keep the same user and group inside the new user namespace, so files are owned as before. Inside a
            // user namespace without them nothing else works, so this failing ends the helper.
            let _ = std::fs::write("/proc/self/setgroups", "deny");
            std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))
                .map_err(|e| format!("couldn't keep the user inside its namespace: {e}"))?;
            std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))
                .map_err(|e| format!("couldn't keep the group inside its namespace: {e}"))?;
            return Ok(Namespaces {
                network: flags.contains(CloneFlags::CLONE_NEWNET),
                mounts: flags.contains(CloneFlags::CLONE_NEWNS),
                pid: flags.contains(CloneFlags::CLONE_NEWPID),
            });
        }
        Ok(Namespaces {
            network: false,
            mounts: false,
            pid: false,
        })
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
    fn restrict(policy: &SandboxPolicy) -> Result<String, String> {
        let landlock = landlock(policy)?;
        seccomp(policy)?;
        Ok(landlock)
    }

    /// Files (and TCP, where the kernel can) with Landlock; and, from Linux 6.12, no reaching abstract Unix sockets
    /// or sending signals outside the sandbox.
    fn landlock(policy: &SandboxPolicy) -> Result<String, String> {
        let abi = ABI::V5;
        let fail = |e: landlock::RulesetError| format!("Landlock: {e}");
        let mut ruleset = Ruleset::default()
            .handle_access(AccessFs::from_all(abi))
            .map_err(fail)?;
        if !policy.network {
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
        let status = ruleset
            .create()
            .map_err(fail)?
            .add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi)))
            .map_err(fail)?
            .add_rules(path_beneath_rules(devices, AccessFs::from_all(abi)))
            .map_err(fail)?
            .add_rules(path_beneath_rules(&policy.writable, AccessFs::from_all(abi)))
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
    pub(super) fn programs(policy: &SandboxPolicy) -> Result<(BpfProgram, BpfProgram), String> {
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
        // kernel to attack.
        let newuser = libc::CLONE_NEWUSER as u64;
        rules.insert(
            libc::SYS_unshare,
            vec![arg(0, SeccompCmpOp::MaskedEq(newuser), newuser)?],
        );
        rules.insert(libc::SYS_clone, vec![arg(0, SeccompCmpOp::MaskedEq(newuser), newuser)?]);
        if !policy.network {
            let mut socket_rules = Vec::new();
            for family in [libc::AF_INET, libc::AF_INET6, libc::AF_PACKET] {
                socket_rules.push(arg(0, SeccompCmpOp::Eq, family as u64)?);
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
    fn seccomp(policy: &SandboxPolicy) -> Result<(), String> {
        let (main, clone3) = programs(policy)?;
        seccompiler::apply_filter(&clone3).map_err(|e| format!("seccomp: {e}"))?;
        seccompiler::apply_filter(&main).map_err(|e| format!("seccomp: {e}"))?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_x32_guard_comes_first_and_leaves_the_compiled_program_as_it_was() {
            let policy = SandboxPolicy {
                writable: vec![],
                network: false,
            };
            let (main, clone3) = programs(&policy).unwrap();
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
        assert!(full.describe(false).contains("read-only"));
        let old = Report::parse("network=namespace mounts=yes pid=yes landlock=partially abi=2 scope=no");
        assert!(old.shortfall().unwrap().contains("emptying files"));
        let no_ns = Report::parse("network=filter mounts=no pid=no landlock=fully abi=7 scope=yes");
        assert!(no_ns.shortfall().unwrap().contains(".git"));
        assert_eq!(Report::parse(""), Report::default());
    }

    #[test]
    fn bubblewrap_gets_its_own_process_numbers_and_the_filter() {
        let d = temp("bwrap");
        std::fs::create_dir_all(d.join(".git")).unwrap();
        let policy = SandboxPolicy {
            writable: vec![d.clone()],
            network: false,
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
