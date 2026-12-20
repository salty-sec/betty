//! The sandbox commands run in.
//!
//! By default every command the model runs sees the whole system read-only, can write only inside the project (and
//! the temporary folder), and has no network. The person can let it out (full access), and can widen it in their
//! settings: more folders to write, or the network on.
//!
//! On Linux there are two ways to build it, tried in this order:
//!
//! 1. **Betty's own helper.** Betty runs the command through itself (`betty sandbox-exec`), which, before starting
//!    the command, gives itself a network namespace of its own with nothing in it (where the system allows that),
//!    restricts which files may be written with Landlock (and on kernels from 6.7 on, which TCP ports may be
//!    reached), and installs a seccomp filter that refuses network sockets and a handful of system calls a project's
//!    commands never need (tracing other processes, mounting, loading kernel modules, io_uring). Landlock needs no
//!    special rights, so this works for an ordinary user on any recent kernel.
//! 2. **Bubblewrap**, when it is installed and the helper can't run (a kernel without Landlock).
//!
//! Before the first command, Betty checks that one of them really works ([`Sandbox::start`]). If neither does,
//! Betty says so plainly and why, and asks before every command, because a command would then run outside it. It
//! never falls back silently.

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
    /// Wanted, but it can't start here; `why` says why and what to change.
    Unavailable { why: String },
}

#[derive(Clone, Debug, PartialEq)]
enum Backend {
    Helper(PathBuf),
    Bubblewrap(PathBuf),
}

#[derive(Debug)]
struct Inner {
    enabled: bool,
    status: Status,
    backend: Option<Backend>,
}

/// The sandbox for one session.
#[derive(Debug)]
pub struct Sandbox {
    policy: SandboxPolicy,
    /// The `betty` program, which runs commands through `betty sandbox-exec`. None: only bubblewrap is tried.
    helper: Option<PathBuf>,
    inner: RwLock<Inner>,
}

impl Sandbox {
    pub fn new(policy: SandboxPolicy, helper: Option<PathBuf>, enabled: bool) -> Self {
        Sandbox {
            policy,
            helper,
            inner: RwLock::new(Inner {
                enabled,
                status: if enabled { Status::Unchecked } else { Status::Off },
                backend: None,
            }),
        }
    }

    pub fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    /// Check that the sandbox works, and pick how to build it. Safe to call again.
    pub async fn start(&self) -> Status {
        if !self.wanted() {
            return Status::Off;
        }
        let (status, backend) = self.probe().await;
        if let Ok(mut inner) = self.inner.write() {
            inner.backend = backend;
            inner.status = if inner.enabled { status } else { Status::Off };
            return inner.status.clone();
        }
        Status::Unavailable {
            why: "internal error".into(),
        }
    }

    pub fn status(&self) -> Status {
        self.inner.read().map(|i| i.status.clone()).unwrap_or(Status::Unchecked)
    }

    /// The person wants commands sandboxed (it may still be unavailable).
    pub fn wanted(&self) -> bool {
        self.inner.read().is_ok_and(|i| i.enabled)
    }

    /// Commands will run inside a working sandbox.
    pub fn active(&self) -> bool {
        self.inner
            .read()
            .is_ok_and(|i| i.enabled && i.backend.is_some() && matches!(i.status, Status::Ready { .. }))
    }

    /// Switch the sandbox on or off (full access switches it off). Switching it back on uses what the last check
    /// found; call [`Sandbox::start`] if it was never checked.
    pub fn set_enabled(&self, on: bool) {
        if let Ok(mut inner) = self.inner.write() {
            inner.enabled = on;
            inner.status = match (on, &inner.backend) {
                (false, _) => Status::Off,
                (true, Some(_)) => match &inner.status {
                    Status::Ready { how } => Status::Ready { how: how.clone() },
                    _ => Status::Unchecked,
                },
                (true, None) => Status::Unchecked,
            };
        }
    }

    /// The command that runs `script` with the shell in `cwd`: inside the sandbox when it is active, as it is
    /// otherwise. Whether running outside it is all right is the permission policy's decision, made before this.
    pub fn command(&self, script: &str, cwd: &Path) -> tokio::process::Command {
        let shell = shell();
        let backend = if self.active() {
            self.inner.read().ok().and_then(|i| i.backend.clone())
        } else {
            None
        };
        let mut cmd = match backend {
            Some(Backend::Helper(helper)) => {
                let mut c = tokio::process::Command::new(helper);
                c.arg("sandbox-exec");
                for w in &self.policy.writable {
                    c.arg("--write").arg(w);
                }
                if self.policy.network {
                    c.arg("--network");
                }
                c.arg("--").arg(&shell).arg("-c").arg(script);
                c
            }
            Some(Backend::Bubblewrap(bwrap)) => {
                let mut c = tokio::process::Command::new(bwrap);
                c.args(bwrap_args(&self.policy, cwd)).arg(&shell).arg("-c").arg(script);
                c
            }
            None => {
                let mut c = tokio::process::Command::new(&shell);
                c.arg("-c").arg(script);
                c
            }
        };
        cmd.current_dir(cwd);
        cmd
    }

    async fn probe(&self) -> (Status, Option<Backend>) {
        if !cfg!(target_os = "linux") {
            return (
                Status::Unavailable {
                    why: "the sandbox is only built for Linux so far (on a Mac it will use the system's own sandbox \
                          profiles, in a later version)"
                        .into(),
                },
                None,
            );
        }
        let mut reasons = Vec::new();
        if let Some(helper) = &self.helper {
            let mut c = tokio::process::Command::new(helper);
            c.arg("sandbox-exec").env("BETTY_SANDBOX_REPORT", "1");
            for w in &self.policy.writable {
                c.arg("--write").arg(w);
            }
            if self.policy.network {
                c.arg("--network");
            }
            c.arg("--").arg("true");
            match run_probe(c).await {
                Ok(report) => {
                    return (
                        Status::Ready {
                            how: describe_report(&report, self.policy.network),
                        },
                        Some(Backend::Helper(helper.clone())),
                    );
                }
                Err(why) => reasons.push(format!("Betty's own sandbox couldn't start: {why}")),
            }
        }
        match which("bwrap") {
            Some(bwrap) => {
                let mut c = tokio::process::Command::new(&bwrap);
                c.args(bwrap_args(&self.policy, Path::new("/"))).arg("true");
                match run_probe(c).await {
                    Ok(_) => {
                        let net = if self.policy.network {
                            "network on"
                        } else {
                            "no network"
                        };
                        return (
                            Status::Ready {
                                how: format!("bubblewrap, writing only in the allowed folders, {net}"),
                            },
                            Some(Backend::Bubblewrap(bwrap)),
                        );
                    }
                    Err(why) => reasons.push(format!(
                        "bubblewrap is installed but couldn't start: {why}{}",
                        BWRAP_HINT
                    )),
                }
            }
            None => reasons.push("bubblewrap (bwrap) isn't installed".into()),
        }
        (
            Status::Unavailable {
                why: reasons.join("; "),
            },
            None,
        )
    }
}

const BWRAP_HINT: &str = ". On Ubuntu 24.04 and later, AppArmor stops programs from making the user namespaces \
bubblewrap needs unless a profile allows it (the bwrap-userns-restrict profile limits it further); allowing it is a \
system setting for you to choose, such as `sudo sysctl kernel.apparmor_restrict_unprivileged_userns=0`";

fn bwrap_args(policy: &SandboxPolicy, cwd: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    for w in &policy.writable {
        if w.exists() {
            let w = w.display().to_string();
            a.extend(["--bind".to_string(), w.clone(), w]);
        }
    }
    if !policy.network {
        a.push("--unshare-net".into());
    }
    a.extend([
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--chdir".to_string(),
        cwd.display().to_string(),
        "--".to_string(),
    ]);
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
        Err(err.trim_start_matches("betty sandbox: ").to_string())
    }
}

/// The helper's report ("landlock=fully network=namespace"), in words for the person.
fn describe_report(report: &str, network: bool) -> String {
    let field = |k: &str| {
        report
            .split_whitespace()
            .find_map(|w| w.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
            .unwrap_or("")
            .to_string()
    };
    let files = match field("landlock").as_str() {
        "fully" => "Landlock limits writing to the allowed folders",
        _ => "Landlock limits writing to the allowed folders (this kernel supports only part of it)",
    };
    let net = if network {
        "network allowed by your settings".to_string()
    } else {
        match field("network").as_str() {
            "namespace" => "no network (an empty network namespace, and sockets refused)".into(),
            _ => "no network (sockets refused; this system doesn't allow a network namespace)".into(),
        }
    };
    format!("Betty's own sandbox: {files}, {net}")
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

/// The helper's side: what `betty sandbox-exec` runs. Parses its arguments, restricts this process, and replaces it
/// with the command. Returns only on failure, with the exit code to use (125, as `env` and `docker` do when they
/// couldn't start a command).
pub fn helper_main(args: &[String]) -> i32 {
    let mut writable = Vec::new();
    let mut network = false;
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
        match linux::enter(&policy) {
            Ok(report) => {
                if std::env::var_os("BETTY_SANDBOX_REPORT").is_some() {
                    eprintln!("{report}");
                }
            }
            Err(why) => {
                eprintln!("betty sandbox: {why}");
                return 125;
            }
        }
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env_remove("BETTY_SANDBOX_REPORT")
            .exec();
        eprintln!("betty sandbox: couldn't start {}: {err}", argv[0]);
        if err.kind() == std::io::ErrorKind::NotFound {
            127
        } else {
            126
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = policy;
        eprintln!("betty sandbox: the sandbox is only built for Linux so far");
        125
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::SandboxPolicy;
    use landlock::{
        ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, path_beneath_rules,
    };
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
    };
    use std::collections::BTreeMap;

    /// Restrict this process (and everything it starts) to the policy. Returns a short report of what was applied.
    pub fn enter(policy: &SandboxPolicy) -> Result<String, String> {
        // 1. A network of its own, with nothing in it. This needs a user namespace, which some systems refuse to
        //    ordinary users; the seccomp filter below refuses network sockets either way.
        let network = if policy.network {
            "on"
        } else if own_network().is_ok() {
            "namespace"
        } else {
            "filter"
        };
        // 2. Files (and TCP, where the kernel can) with Landlock.
        let landlock = landlock(policy)?;
        // 3. System calls with seccomp.
        seccomp(policy)?;
        Ok(format!("landlock={landlock} network={network}"))
    }

    fn own_network() -> Result<(), String> {
        use nix::{sched::CloneFlags, unistd};
        let (uid, gid) = (unistd::getuid(), unistd::getgid());
        nix::sched::unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNET).map_err(|e| e.to_string())?;
        // Keep the same user and group inside the new user namespace, so files are owned as before.
        let _ = std::fs::write("/proc/self/setgroups", "deny");
        std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1")).map_err(|e| e.to_string())?;
        std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1")).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn landlock(policy: &SandboxPolicy) -> Result<&'static str, String> {
        let abi = ABI::V5;
        let fail = |e: landlock::RulesetError| format!("Landlock: {e}");
        let mut ruleset = Ruleset::default()
            .handle_access(AccessFs::from_all(abi))
            .map_err(fail)?;
        if !policy.network {
            // On kernels before 6.7 this is quietly left out (best effort); seccomp still refuses the sockets.
            ruleset = ruleset.handle_access(AccessNet::from_all(abi)).map_err(fail)?;
        }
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
        match status.ruleset {
            RulesetStatus::FullyEnforced => Ok("fully"),
            RulesetStatus::PartiallyEnforced => Ok("partially"),
            RulesetStatus::NotEnforced => Err("this kernel doesn't have Landlock switched on (it needs Linux 5.13 or \
                                               later with landlock in its list of security modules)"
                .into()),
        }
    }

    fn seccomp(policy: &SandboxPolicy) -> Result<(), String> {
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
        // Never needed by a project's commands, and each one a way around the sandbox or into the kernel.
        for call in [
            libc::SYS_ptrace,
            libc::SYS_process_vm_writev,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_kexec_load,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_perf_event_open,
            // io_uring can open sockets without the socket system call, past the filter below.
            libc::SYS_io_uring_setup,
        ] {
            rules.insert(call, Vec::new());
        }
        if !policy.network {
            let mut socket_rules = Vec::new();
            for family in [libc::AF_INET, libc::AF_INET6, libc::AF_PACKET] {
                let cond = SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, family as u64)
                    .map_err(|e| format!("seccomp: {e}"))?;
                socket_rules.push(SeccompRule::new(vec![cond]).map_err(|e| format!("seccomp: {e}"))?);
            }
            rules.insert(libc::SYS_socket, socket_rules);
        }
        let arch = std::env::consts::ARCH
            .try_into()
            .map_err(|_| format!("seccomp: this processor ({}) isn't supported", std::env::consts::ARCH))?;
        let filter = SeccompFilter::new(
            rules,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EPERM as u32),
            arch,
        )
        .map_err(|e| format!("seccomp: {e}"))?;
        let program: BpfProgram = filter.try_into().map_err(|e| format!("seccomp: {e}"))?;
        seccompiler::apply_filter(&program).map_err(|e| format!("seccomp: {e}"))?;
        Ok(())
    }
}
