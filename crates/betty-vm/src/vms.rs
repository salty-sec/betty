//! The VMs themselves: where they are kept, and making, starting, stopping, snapshotting and deleting them.
//!
//! Everything lives under one folder, `$XDG_DATA_HOME/betty/vms` (usually `~/.local/share/betty/vms`), private to
//! the user:
//!
//! ```text
//! vms/
//!   key, key.pub        the key pair the host logs in to every VM with (made once with ssh-keygen)
//!   images/             the base image, downloaded once and never written
//!   <name>/
//!     vm.json           the VM's settings and state
//!     disk.qcow2        its disk: a thin copy-on-write layer over the base image, holding its snapshots too
//!     seed.iso          the cloud-init seed it boots with
//!     host_key(.pub)    its SSH host key, made on the host so the host knows it before the first connection
//!     known_hosts       that key, the only one SSH accepts for this VM
//!     serial.log        everything written to its serial console (the boot log)
//!     qmp.sock          QEMU's control socket, while it runs
//!     qemu.pid          QEMU's process id, while it runs
//! ```

use crate::{
    image::{self, Source},
    qemu::{self, Launch, StartError, VmFiles, WAN_NIC},
    qmp::{ANSWER, Qmp},
    seed::Seed,
    ssh::{self, Target},
};
use betty_core::message::Image;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// The VM settings, from the person's settings file (`[vms]`).
#[derive(Clone, Debug)]
pub struct VmConfig {
    /// The project folder. Files are copied into and out of VMs only from and to inside it.
    pub project: PathBuf,
    /// Where VMs are kept (`[vms] dir`). None: `$XDG_DATA_HOME/betty/vms`, or `~/.local/share/betty/vms`.
    pub dir: Option<PathBuf>,
    /// The base image (`[vms] image`): a file on this machine or an https URL. None: Ubuntu 24.04's cloud image.
    pub image: Option<String>,
    /// The SHA-256 checksum a downloaded image must have (`[vms] image_sha256`). None: it is looked up in the
    /// `SHA256SUMS` file published beside the image.
    pub image_sha256: Option<String>,
    /// Each new VM's memory in megabytes (`[vms] memory_mb`), unless the call asks for another amount.
    pub memory_mb: u32,
    /// Each new VM's processor count (`[vms] cpus`), unless the call asks for another number.
    pub cpus: u32,
    /// The size of each new VM's disk in gigabytes (`[vms] disk_gb`). It takes room on the host only as it fills.
    pub disk_gb: u32,
    /// Leave the VMs a session started running when the session ends (`[vms] keep_running`). By default they are
    /// shut down, so no forgotten VM keeps holding memory.
    pub keep_running: bool,
}

impl Default for VmConfig {
    fn default() -> Self {
        VmConfig {
            project: PathBuf::from("."),
            dir: None,
            image: None,
            image_sha256: None,
            memory_mb: 2048,
            cpus: 2,
            disk_gb: 20,
            keep_running: false,
        }
    }
}

/// What is kept about one VM in its `vm.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    pub name: String,
    /// Different for every VM ever made, so cloud-init treats a new VM of an old name as new.
    pub instance_id: String,
    /// When it was made, in seconds since 1970.
    pub created: u64,
    pub memory_mb: u32,
    pub cpus: u32,
    /// The base image its disk is layered over.
    pub base: PathBuf,
    /// The host port forwarded to its SSH server, chosen afresh at every start.
    #[serde(default)]
    pub ssh_port: u16,
    /// Whether its internet card is plugged in. Always false at start.
    #[serde(default)]
    pub internet: bool,
}

/// The longest the bigger jobs (a boot, a snapshot) are given when the caller gives no limit.
const LONGEST: Duration = Duration::from_secs(30 * 60);
/// How long a VM is given to shut down when asked before QEMU is told to quit.
const SHUTDOWN: Duration = Duration::from_secs(120);
/// The largest file copied into or out of a VM.
pub const MAX_COPY: u64 = 2 * 1024 * 1024 * 1024;

/// The VMs, shared by the tools of one session.
pub struct Vms {
    cfg: VmConfig,
    root: Option<PathBuf>,
    /// One lock per VM, so two calls never start, stop or snapshot the same VM at once.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Held while the base image is being fetched, so two new VMs don't download it twice.
    image_lock: tokio::sync::Mutex<()>,
    /// The VMs this session started (or found running and used), which [`Vms::stop_all`] stops.
    started: Mutex<BTreeSet<String>>,
}

/// Check a VM's name: 1 to 32 lower-case letters, digits and hyphens, starting and ending with a letter or digit.
/// It becomes the VM's host name and its folder's name, so it must be safe as both.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{name:?} isn't a usable VM name: use 1 to 32 lower-case letters, digits and hyphens, starting and \
             ending with a letter or digit (like \"build-1\")."
        ))
    }
}

/// Check a snapshot's name: 1 to 40 letters, digits, `-`, `_` and `.`, starting with a letter (QEMU takes a name
/// made of digits as a snapshot's number instead).
pub fn check_snapshot_name(name: &str) -> Result<(), String> {
    let ok = name.len() <= 40
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{name:?} isn't a usable snapshot name: use 1 to 40 letters, digits, '-', '_' and '.', starting with a \
             letter (like \"clean\" or \"before-install\")."
        ))
    }
}

/// The default folder for VMs: `$XDG_DATA_HOME/betty/vms` when that is an absolute path (as the XDG rules say),
/// otherwise `~/.local/share/betty/vms`.
pub fn default_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| betty_tools::paths::home().map(|h| h.join(".local/share")))?;
    Some(data.join("betty").join("vms"))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Make a folder only this user can open.
fn private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("The folder {} couldn't be made: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// The end of a VM's serial console log, with terminal colour codes taken out, for explaining a failed boot.
fn serial_tail(files: &VmFiles, lines: usize) -> String {
    let Ok(bytes) = std::fs::read(files.serial()) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(64 * 1024);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let clean = strip_escapes(&text);
    let all: Vec<&str> = clean.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = all[all.len().saturating_sub(lines)..].join("\n");
    betty_core::tool::clip_middle(&tail, 3000)
}

/// Remove terminal escape sequences (`ESC [ ... letter`) and carriage returns.
fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for c in chars.by_ref() {
                        if c.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            }
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// A length of time in words, for messages.
fn minutes(d: Duration) -> String {
    let m = d.as_secs() / 60;
    if m >= 2 {
        format!("{m} minutes")
    } else {
        format!("{} seconds", d.as_secs())
    }
}

impl Vms {
    pub fn new(cfg: VmConfig) -> Vms {
        let root = cfg
            .dir
            .clone()
            .map(|d| std::path::absolute(&d).unwrap_or(d))
            .or_else(default_dir);
        Vms {
            cfg,
            root,
            locks: Mutex::new(HashMap::new()),
            image_lock: tokio::sync::Mutex::new(()),
            started: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn config(&self) -> &VmConfig {
        &self.cfg
    }

    /// The folder VMs are kept in.
    pub fn root(&self) -> Result<&Path, String> {
        self.root.as_deref().ok_or_else(|| {
            "There's no folder to keep VMs in: neither HOME nor XDG_DATA_HOME is set. Ask the user to set [vms] dir \
             in the settings."
                .to_string()
        })
    }

    fn files(&self, name: &str) -> Result<VmFiles, String> {
        check_name(name)?;
        Ok(VmFiles {
            dir: self.root()?.join(name),
        })
    }

    fn lock(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(name.to_string()).or_default().clone()
    }

    fn mark_started(&self, name: &str, started: bool) {
        let mut set = self.started.lock().unwrap_or_else(|e| e.into_inner());
        if started {
            set.insert(name.to_string());
        } else {
            set.remove(name);
        }
    }

    fn load(&self, name: &str) -> Result<(VmFiles, Meta), String> {
        let files = self.files(name)?;
        let text = std::fs::read_to_string(files.meta()).map_err(|_| {
            format!("There's no VM named {name}. The list action shows the VMs there are; new makes one.")
        })?;
        let meta: Meta = serde_json::from_str(&text).map_err(|e| {
            format!(
                "VM {name}'s settings file ({}) couldn't be read: {e}",
                files.meta().display()
            )
        })?;
        Ok((files, meta))
    }

    fn save(files: &VmFiles, meta: &Meta) -> Result<(), String> {
        let text = serde_json::to_string_pretty(meta).expect("the VM's settings can always be written as JSON");
        let tmp = files.dir.join(".vm.json.tmp");
        std::fs::write(&tmp, text + "\n")
            .and_then(|_| std::fs::rename(&tmp, files.meta()))
            .map_err(|e| format!("VM {}'s settings couldn't be saved: {e}", meta.name))
    }

    fn target(&self, files: &VmFiles, meta: &Meta) -> Result<Target, String> {
        Ok(Target {
            name: meta.name.clone(),
            port: meta.ssh_port,
            key: self.root()?.join("key"),
            known_hosts: files.known_hosts(),
        })
    }

    /// A VM that must be running for what was asked.
    fn running(&self, name: &str) -> Result<(VmFiles, Meta), String> {
        let (files, meta) = self.load(name)?;
        if qemu::running_pid(&files).is_none() {
            return Err(format!(
                "VM {name} isn't running. Start it with the vm tool (action \"start\") first."
            ));
        }
        Ok((files, meta))
    }

    /// The programs VMs need, all of them, before anything is made.
    fn check_programs() -> Result<(), String> {
        for program in [qemu::program(), "qemu-img", "ssh", "ssh-keygen"] {
            if !qemu::installed(program) {
                return Err(format!(
                    "{program} isn't installed, so VMs can't run here; {}",
                    qemu::install_hint()
                ));
            }
        }
        Ok(())
    }

    fn image_label(&self) -> &'static str {
        if self.cfg.image.is_some() {
            "the configured image"
        } else {
            "Ubuntu 24.04"
        }
    }

    /// Make a VM, start it and wait (up to `budget`) until it answers SSH and cloud-init has finished.
    pub async fn create(
        &self,
        name: &str,
        memory_mb: Option<u32>,
        cpus: Option<u32>,
        budget: Duration,
    ) -> Result<String, String> {
        let began = Instant::now();
        let files = self.files(name)?;
        let memory_mb = memory_mb.unwrap_or(self.cfg.memory_mb).clamp(512, 1024 * 1024);
        let cpus = cpus.unwrap_or(self.cfg.cpus).clamp(1, 256);
        Self::check_programs()?;
        qemu::check_folder(&files)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        if files.dir.exists() {
            return Err(format!(
                "A VM named {name} already exists. Start it, use another name, or delete it first."
            ));
        }
        let root = self.root()?.to_path_buf();
        private_dir(&root)?;
        ssh::keygen(&root.join("key"), "vm-login").await?;

        let source = Source::from_setting(self.cfg.image.as_deref(), self.cfg.image_sha256.as_deref());
        let images = root.join("images");
        let (base, downloaded) = {
            let _image = self.image_lock.lock().await;
            let had = image::cached_path(&source, &images).is_some_and(|p| p.is_file());
            let base = image::ensure(&source, &images, &|_| {}).await?;
            (base, !had)
        };

        private_dir(&files.dir)?;
        let made = self.make_files(name, &files, &base, memory_mb, cpus).await;
        let meta = match made {
            Ok(meta) => meta,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&files.dir);
                return Err(e);
            }
        };

        let mut notes = Vec::new();
        if downloaded {
            notes.push("Downloaded the base image (about 600 MB) once; later VMs reuse it.".to_string());
        }
        let kvm = qemu::kvm_usable();
        let meta = self.boot(&files, meta, kvm).await.map_err(|e| {
            format!("{e} VM {name} was made but didn't start: once the problem is fixed, start it, or delete it.")
        })?;
        notes.push(format!(
            "Made VM {name} ({}, {memory_mb} MB memory, {cpus} CPUs, {} GB disk) and started it.",
            self.image_label(),
            self.cfg.disk_gb
        ));
        if !kvm {
            notes.push(
                "This machine has no usable KVM, so the VM runs under software emulation and is many times slower \
                 than usual."
                    .into(),
            );
        }
        let target = self.target(&files, &meta)?;
        let deadline = began + budget;
        if !Self::wait_ssh(&target, &files, deadline).await? {
            notes.push(format!(
                "It is still booting and doesn't answer SSH yet after {}; call the start action on it to keep \
                 waiting.",
                minutes(began.elapsed())
            ));
            return Ok(notes.join(" "));
        }
        // SSH comes up before cloud-init's last stage has finished; wait for it, so the VM is fully set up.
        let left = deadline.saturating_duration_since(Instant::now());
        let wait = left.clamp(Duration::from_secs(30), Duration::from_secs(600));
        let _ = ssh::run(&target, "cloud-init status --wait >/dev/null 2>&1; true", wait, None).await;
        notes.push(format!(
            "It answers SSH (ready in {}). Run commands with vm_run as a user with passwordless sudo. The internet \
             is off; turn it on with vm_internet when something must be downloaded.",
            minutes(began.elapsed())
        ));
        Ok(notes.join(" "))
    }

    /// The files of a new VM: its host key, seed, disk and settings.
    async fn make_files(
        &self,
        name: &str,
        files: &VmFiles,
        base: &Path,
        memory_mb: u32,
        cpus: u32,
    ) -> Result<Meta, String> {
        let root = self.root()?;
        ssh::keygen(&files.host_key(), name).await?;
        let read =
            |p: PathBuf| std::fs::read_to_string(&p).map_err(|e| format!("{} couldn't be read: {e}", p.display()));
        let host_private = read(files.host_key())?;
        let host_public = read(files.host_key().with_extension("pub"))?;
        let login_public = read(root.join("key.pub"))?;
        // The VM's host key under the VM's name, which every connection gives as its HostKeyAlias.
        let mut fields = host_public.split_whitespace();
        let known = format!(
            "{name} {} {}\n",
            fields.next().unwrap_or_default(),
            fields.next().unwrap_or_default()
        );
        std::fs::write(files.known_hosts(), known).map_err(|e| format!("known_hosts couldn't be written: {e}"))?;
        let created = now_secs();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let instance_id = format!("{name}-{created}-{nanos}");
        let seed = Seed {
            name,
            instance_id: &instance_id,
            authorized_key: &login_public,
            host_private: &host_private,
            host_public: &host_public,
        };
        std::fs::write(files.seed(), seed.iso()).map_err(|e| format!("the seed disc couldn't be written: {e}"))?;
        qemu::create_overlay(base, &files.disk(), u64::from(self.cfg.disk_gb) * 1024 * 1024 * 1024).await?;
        let meta = Meta {
            name: name.to_string(),
            instance_id,
            created,
            memory_mb,
            cpus,
            base: base.to_path_buf(),
            ssh_port: 0,
            internet: false,
        };
        Self::save(files, &meta)?;
        Ok(meta)
    }

    /// Start QEMU for a VM that isn't running, with its internet card unplugged, and let it run.
    async fn boot(&self, files: &VmFiles, mut meta: Meta, kvm: bool) -> Result<Meta, String> {
        qemu::check_folder(files)?;
        if !meta.base.is_file() {
            return Err(format!(
                "VM {}'s disk is built on the base image {}, which is gone, so it can't start. Delete the VM and \
                 make a new one.",
                meta.name,
                meta.base.display()
            ));
        }
        qemu::clean_up(files);
        let firmware = if cfg!(target_arch = "aarch64") {
            Some(qemu::arm_firmware().ok_or_else(|| {
                "No UEFI firmware for ARM VMs was found; ask the user to install qemu-efi-aarch64 (Ubuntu or \
                 Debian) or edk2-aarch64 (Fedora or Arch)."
                    .to_string()
            })?)
        } else {
            None
        };
        let mut port = 0;
        for attempt in 1..=3 {
            port = qemu::free_port()?;
            let launch = Launch {
                name: &meta.name,
                files,
                memory_mb: meta.memory_mb,
                cpus: meta.cpus,
                ssh_port: port,
                kvm,
                firmware: firmware.clone(),
            };
            match qemu::start(&launch).await {
                Ok(()) => break,
                Err(StartError::PortTaken) if attempt < 3 => continue,
                Err(StartError::PortTaken) => {
                    return Err("QEMU couldn't forward an SSH port three times in a row; try again.".into());
                }
                Err(StartError::Failed(e)) => {
                    qemu::clean_up(files);
                    return Err(e);
                }
            }
        }
        let released = async {
            let mut q = Qmp::connect(&files.qmp()).await?;
            q.execute("set_link", Some(json!({"name": WAN_NIC, "up": false})), ANSWER)
                .await?;
            q.execute("cont", None, ANSWER).await
        }
        .await;
        if let Err(e) = released {
            qemu::kill(files);
            qemu::wait_exit(files, Duration::from_secs(5)).await;
            qemu::clean_up(files);
            return Err(format!("The VM was started but couldn't be set going: {e}."));
        }
        meta.ssh_port = port;
        meta.internet = false;
        Self::save(files, &meta)?;
        self.mark_started(&meta.name, true);
        Ok(meta)
    }

    /// Wait until the VM answers SSH, until `deadline`. False when the time ran out; an error if QEMU stopped.
    async fn wait_ssh(target: &Target, files: &VmFiles, deadline: Instant) -> Result<bool, String> {
        loop {
            if ssh::ready(target).await {
                return Ok(true);
            }
            if qemu::running_pid(files).is_none() {
                return Err(format!(
                    "VM {} stopped while booting. The end of its console log:\n{}",
                    target.name,
                    serial_tail(files, 25)
                ));
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }

    /// Start a stopped VM, or wait for a running one, until it answers SSH (at most `budget`).
    pub async fn start(&self, name: &str, budget: Duration) -> Result<String, String> {
        let began = Instant::now();
        let (files, meta) = self.load(name)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        let was_running = qemu::running_pid(&files).is_some();
        let kvm = qemu::kvm_usable();
        let meta = if was_running {
            self.mark_started(name, true);
            meta
        } else {
            Self::check_programs()?;
            self.boot(&files, meta, kvm).await?
        };
        let target = self.target(&files, &meta)?;
        let ready = Self::wait_ssh(&target, &files, began + budget).await?;
        let mut out = if was_running {
            format!("VM {name} was already running")
        } else {
            format!("Started VM {name}")
        };
        if ready {
            out.push_str(&format!(
                " and it answers SSH. The internet is {}.",
                if meta.internet { "on" } else { "off" }
            ));
        } else {
            out.push_str(&format!(
                ", but it doesn't answer SSH yet after {}; call start again to keep waiting.",
                minutes(began.elapsed())
            ));
        }
        if !was_running && !kvm {
            out.push_str(" It runs under software emulation (no KVM), so it is slow.");
        }
        Ok(out)
    }

    /// Ask a running VM to shut down, and make QEMU quit (or kill it) if it hasn't within `grace`. True when it shut
    /// down by itself.
    async fn halt(files: &VmFiles, grace: Duration) -> bool {
        if let Ok(mut q) = Qmp::connect(&files.qmp()).await {
            let _ = q.execute("system_powerdown", None, ANSWER).await;
        }
        let clean = qemu::wait_exit(files, grace).await;
        if !clean {
            Self::quit(files).await;
        }
        qemu::clean_up(files);
        clean
    }

    /// Make QEMU quit at once (the guest gets no say), killing it if it doesn't.
    async fn quit(files: &VmFiles) {
        if let Ok(mut q) = Qmp::connect(&files.qmp()).await {
            let _ = q.execute("quit", None, Duration::from_secs(5)).await;
        }
        if !qemu::wait_exit(files, Duration::from_secs(10)).await {
            qemu::kill(files);
            qemu::wait_exit(files, Duration::from_secs(5)).await;
        }
        qemu::clean_up(files);
    }

    /// Shut a VM down.
    pub async fn stop(&self, name: &str) -> Result<String, String> {
        let (files, _meta) = self.load(name)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        self.mark_started(name, false);
        if qemu::running_pid(&files).is_none() {
            qemu::clean_up(&files);
            return Ok(format!("VM {name} is already stopped."));
        }
        Ok(if Self::halt(&files, SHUTDOWN).await {
            format!("VM {name} shut down. Its disk and snapshots are kept; start brings it back.")
        } else {
            format!(
                "VM {name} didn't shut down within {}, so it was switched off. Its disk and snapshots are kept.",
                minutes(SHUTDOWN)
            )
        })
    }

    /// Switch a VM off and remove it, disk, snapshots and all.
    pub async fn delete(&self, name: &str) -> Result<String, String> {
        let files = self.files(name)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        // Only a folder that is really a VM's is removed.
        let is_vm = files.meta().is_file() || files.disk().is_file() || files.seed().is_file();
        if !files.dir.is_dir() || !is_vm {
            return Err(format!(
                "There's no VM named {name}. The list action shows the VMs there are."
            ));
        }
        if qemu::running_pid(&files).is_some() {
            Self::quit(&files).await;
        }
        if qemu::running_pid(&files).is_some() {
            return Err(format!("VM {name} couldn't be switched off, so it wasn't deleted."));
        }
        self.mark_started(name, false);
        std::fs::remove_dir_all(&files.dir).map_err(|e| format!("VM {name}'s folder couldn't be removed: {e}"))?;
        Ok(format!("Deleted VM {name}, with its disk and snapshots."))
    }

    /// The VMs there are, or one VM in detail.
    pub async fn list(&self, name: Option<&str>) -> Result<String, String> {
        let names = match name {
            Some(n) => {
                self.load(n)?;
                vec![n.to_string()]
            }
            None => {
                let root = self.root()?;
                let mut names: Vec<String> = std::fs::read_dir(root)
                    .map(|rd| {
                        rd.filter_map(Result::ok)
                            .filter(|e| e.path().join("vm.json").is_file())
                            .filter_map(|e| e.file_name().to_str().map(String::from))
                            .filter(|n| check_name(n).is_ok())
                            .collect()
                    })
                    .unwrap_or_default();
                names.sort();
                names
            }
        };
        if names.is_empty() {
            return Ok("There are no VMs yet; the new action makes one.".into());
        }
        let mut lines = Vec::new();
        for n in names {
            let Ok((files, meta)) = self.load(&n) else {
                continue;
            };
            let running = qemu::running_pid(&files).is_some();
            let snapshots = qemu::info(&files.disk())
                .await
                .map(|i| i.snapshots.into_iter().map(|s| s.name).collect::<Vec<_>>())
                .unwrap_or_default();
            let mut line = format!(
                "{n}: {}, {} MB, {} CPUs",
                if running {
                    if meta.internet {
                        "running, internet on"
                    } else {
                        "running, internet off"
                    }
                } else {
                    "stopped"
                },
                meta.memory_mb,
                meta.cpus
            );
            if snapshots.is_empty() {
                line.push_str(", no snapshots");
            } else {
                line.push_str(&format!(", snapshots: {}", snapshots.join(", ")));
            }
            lines.push(line);
        }
        Ok(lines.join("\n"))
    }

    /// Save a snapshot: of everything, running programs included, when the VM is running; of its disk when it is
    /// stopped. A snapshot of the same name is replaced.
    pub async fn snapshot(&self, name: &str, snapshot: &str, budget: Duration) -> Result<String, String> {
        check_snapshot_name(snapshot)?;
        let (files, _meta) = self.load(name)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        if qemu::running_pid(&files).is_some() {
            let mut q = Qmp::connect(&files.qmp()).await.map_err(|e| format!("{e}."))?;
            let out = q
                .human(&format!("savevm {snapshot}"), budget.min(LONGEST))
                .await
                .map_err(|e| format!("The snapshot couldn't be saved: {e}."))?;
            if !out.trim().is_empty() {
                return Err(format!("The snapshot couldn't be saved: {}", out.trim()));
            }
            Ok(format!(
                "Saved snapshot {snapshot} of VM {name}, including its memory, so reverting to it brings back running \
                 programs too."
            ))
        } else {
            let disk = files.disk().to_string_lossy().into_owned();
            let info = qemu::info(&files.disk()).await?;
            if info.snapshots.iter().any(|s| s.name == snapshot) {
                qemu::img(&["snapshot", "-d", snapshot, &disk], LONGEST).await?;
            }
            qemu::img(&["snapshot", "-c", snapshot, &disk], LONGEST).await?;
            Ok(format!(
                "Saved snapshot {snapshot} of VM {name}'s disk (the VM is stopped)."
            ))
        }
    }

    /// Go back to a snapshot.
    pub async fn revert(&self, name: &str, snapshot: &str, budget: Duration) -> Result<String, String> {
        let began = Instant::now();
        check_snapshot_name(snapshot)?;
        let (files, meta) = self.load(name)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        let info = qemu::info(&files.disk()).await?;
        let Some(snap) = info.snapshots.iter().find(|s| s.name == snapshot) else {
            let names: Vec<&str> = info.snapshots.iter().map(|s| s.name.as_str()).collect();
            return Err(if names.is_empty() {
                format!("VM {name} has no snapshots; the snapshot action saves one.")
            } else {
                format!(
                    "VM {name} has no snapshot named {snapshot}; it has: {}.",
                    names.join(", ")
                )
            });
        };
        let disk = files.disk().to_string_lossy().into_owned();
        let running = qemu::running_pid(&files).is_some();
        if running && snap.vm_state_size > 0 {
            let mut q = Qmp::connect(&files.qmp()).await.map_err(|e| format!("{e}."))?;
            let out = q
                .human(&format!("loadvm {snapshot}"), budget.min(LONGEST))
                .await
                .map_err(|e| format!("The snapshot couldn't be loaded: {e}."))?;
            if !out.trim().is_empty() {
                return Err(format!("The snapshot couldn't be loaded: {}", out.trim()));
            }
            // The internet card's cable isn't part of a snapshot; put it back the way the switch says.
            let _ = q
                .execute("set_link", Some(json!({"name": WAN_NIC, "up": meta.internet})), ANSWER)
                .await;
            return Ok(format!(
                "VM {name} is back at snapshot {snapshot}, running programs included. The internet is {}.",
                if meta.internet { "on" } else { "off" }
            ));
        }
        if running {
            // A snapshot of the disk alone: the running machine can't take it, so it is switched off (what it was
            // doing is being thrown away anyway), reverted, and started again.
            Self::quit(&files).await;
            qemu::img(&["snapshot", "-a", snapshot, &disk], LONGEST).await?;
            let meta = self.boot(&files, meta, qemu::kvm_usable()).await?;
            let target = self.target(&files, &meta)?;
            let ready = Self::wait_ssh(&target, &files, began + budget).await?;
            return Ok(format!(
                "VM {name}'s disk is back at snapshot {snapshot}, which was saved while it was stopped, so the VM was \
                 restarted from it{}. The internet is off.",
                if ready {
                    " and answers SSH"
                } else {
                    "; it is still booting (call start to wait)"
                }
            ));
        }
        qemu::img(&["snapshot", "-a", snapshot, &disk], LONGEST).await?;
        Ok(format!(
            "VM {name}'s disk is back at snapshot {snapshot}. The VM is stopped; start it to use it{}.",
            if snap.vm_state_size > 0 {
                " (it boots afresh: the snapshot's running programs come back only when reverting a running VM)"
            } else {
                ""
            }
        ))
    }

    /// A picture of the VM's screen, as PNG.
    pub async fn screen(&self, name: &str) -> Result<Image, String> {
        let (files, _meta) = self.running(name)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        let path = files.screen();
        let _ = std::fs::remove_file(&path);
        let mut q = Qmp::connect(&files.qmp()).await.map_err(|e| format!("{e}."))?;
        q.execute(
            "screendump",
            Some(json!({"filename": path.to_string_lossy(), "format": "png"})),
            Duration::from_secs(30),
        )
        .await
        .map_err(|e| format!("The screen couldn't be captured: {e}."))?;
        let bytes = std::fs::read(&path).map_err(|e| format!("The screen picture couldn't be read: {e}."))?;
        let _ = std::fs::remove_file(&path);
        if bytes.len() > 8 * 1024 * 1024 {
            return Err("The screen picture came out far larger than a screen should; try again.".into());
        }
        use base64::Engine as _;
        Ok(Image {
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }

    /// Plug the VM's internet card in or out.
    ///
    /// With it plugged in, the VM can reach more than the internet: QEMU's user-mode network hands connections to the
    /// card's gateway address to this computer's loopback address, where local services listen, and QEMU has no
    /// option to stop that alone. The answer says so, so the model knows what it has switched on.
    pub async fn internet(&self, name: &str, on: bool) -> Result<String, String> {
        let (files, mut meta) = self.running(name)?;
        let lock = self.lock(name);
        let _guard = lock.lock().await;
        let mut q = Qmp::connect(&files.qmp()).await.map_err(|e| format!("{e}."))?;
        q.execute("set_link", Some(json!({"name": WAN_NIC, "up": on})), ANSWER)
            .await
            .map_err(|e| format!("The internet switch couldn't be changed: {e}."))?;
        meta.internet = on;
        Self::save(&files, &meta)?;
        Ok(if on {
            format!(
                "VM {name} can reach the internet now (it takes a few seconds to get an address). It can also reach \
                 services listening on this computer and its local network, so turn it off again as soon as the \
                 download or install is done."
            )
        } else {
            format!("VM {name} is cut off from the internet.")
        })
    }

    /// Run a command in a running VM.
    pub async fn run(&self, name: &str, command: &str, timeout: Duration) -> Result<ssh::Ran, String> {
        let (files, meta) = self.running(name)?;
        let target = self.target(&files, &meta)?;
        ssh::run(&target, command, timeout, None).await
    }

    /// Copy the project file `local` into a running VM at `remote`.
    pub async fn put(&self, name: &str, local: &Path, remote: &str, timeout: Duration) -> Result<String, String> {
        let (files, meta) = self.running(name)?;
        self.check_inside(local)?;
        let shown = self.show(local);
        let m = std::fs::metadata(local).map_err(|_| format!("{shown} doesn't exist."))?;
        if !m.is_file() {
            return Err(format!(
                "{shown} isn't a file (folders aren't copied; pack one with tar first)."
            ));
        }
        if m.len() > MAX_COPY {
            return Err(format!("{shown} is larger than the 2 GB that can be copied."));
        }
        let target = self.target(&files, &meta)?;
        let size = ssh::put(&target, local, remote, timeout)
            .await
            .map_err(|e| format!("Copying into VM {name} failed: {e}."))?;
        Ok(format!("Copied {shown} ({size} bytes) into VM {name} at {remote}."))
    }

    /// Copy a file out of a running VM to `local`, a new file inside the project and outside the folders that always
    /// ask ([`check_writable`](Self::check_writable)).
    pub async fn get(&self, name: &str, remote: &str, local: &Path, timeout: Duration) -> Result<String, String> {
        let (files, meta) = self.running(name)?;
        self.check_writable(local)?;
        let shown = self.show(local);
        if local.symlink_metadata().is_ok() {
            return Err(format!(
                "{shown} already exists, and copying out of a VM never replaces a file. Choose a new path."
            ));
        }
        if let Some(parent) = local.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "The folder {} couldn't be made: {e}",
                    parent
                        .file_name()
                        .map_or_else(|| shown.clone(), |n| n.to_string_lossy().into_owned())
                )
            })?;
            // Making the folders mustn't have led outside the project, or into a folder that always asks, through a
            // link.
            self.check_writable(local)?;
        }
        let target = self.target(&files, &meta)?;
        let size = ssh::get(&target, remote, local, MAX_COPY, timeout)
            .await
            .map_err(|e| format!("Copying out of VM {name} failed: {e}."))?;
        Ok(format!("Copied {remote} from VM {name} to {shown} ({size} bytes)."))
    }

    fn check_inside(&self, path: &Path) -> Result<(), String> {
        if betty_tools::paths::inside(&self.cfg.project, path) {
            Ok(())
        } else {
            Err(format!(
                "{} is outside the project; files are copied into and out of VMs only from and to the project folder.",
                path.display()
            ))
        }
    }

    /// May a file copied out of a VM be written at `path`? It must be inside the project, with every link along the
    /// way followed (dangling ones too, since writing through one creates its target), and not in a folder whose
    /// files are settings or code that runs later: `.git` (hooks), `.betty` and `.claude` (settings, skills), or the
    /// project's `profiles/` folder (model profiles, whose `[server]` table names a command to run). A file written in
    /// the VM must never be able to plant one of those.
    fn check_writable(&self, path: &Path) -> Result<(), String> {
        self.check_inside(path)?;
        let project = betty_tools::paths::real(&self.cfg.project);
        let real = betty_tools::paths::real(path);
        let absolute = |p: &Path| betty_tools::paths::normalize(&std::path::absolute(p).unwrap_or_else(|_| p.into()));
        let as_written = absolute(path);
        let written_project = absolute(&self.cfg.project);
        let protected = [
            real.strip_prefix(&project).ok(),
            as_written.strip_prefix(&written_project).ok(),
        ]
        .into_iter()
        .flatten()
        .any(is_protected);
        if protected {
            return Err(format!(
                "{} is in a folder that holds settings, hooks or model profiles (.git, .betty, .claude or profiles), \
                 which files from a VM are never copied into. Copy it somewhere else in the project.",
                self.show(path)
            ));
        }
        Ok(())
    }

    fn show(&self, path: &Path) -> String {
        betty_tools::paths::relative_to(&self.cfg.project, path)
    }

    /// Text for the model with the folder VMs are kept in written as `<VM folder>`: its path names the program
    /// (`~/.local/share/betty/vms`), which text a tool returns never does, and the model has no use for it. Error
    /// messages from QEMU, `qemu-img` and the file system quote paths there freely, so every message passes through
    /// here on its way out.
    pub fn tidy(&self, text: String) -> String {
        let Some(root) = self.root.as_deref() else {
            return text;
        };
        let mut out = text;
        let mut forms = vec![root.to_string_lossy().into_owned()];
        if let Ok(canonical) = std::fs::canonicalize(root) {
            forms.push(canonical.to_string_lossy().into_owned());
        }
        // The longer form first, so a path that is a prefix of the other doesn't leave half of it behind.
        forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
        for form in forms {
            if form.len() > 1 {
                out = out.replace(&form, "<VM folder>");
            }
        }
        out
    }

    /// Shut down the VMs this session started, when the session ends, unless the settings keep them running. They
    /// are all asked at once and given half a minute, then switched off.
    pub async fn stop_all(&self) {
        if self.cfg.keep_running {
            return;
        }
        let names: Vec<String> = std::mem::take(&mut *self.started.lock().unwrap_or_else(|e| e.into_inner()))
            .into_iter()
            .collect();
        let mut running = Vec::new();
        for name in names {
            let Ok(files) = self.files(&name) else { continue };
            if qemu::running_pid(&files).is_none() {
                continue;
            }
            if let Ok(mut q) = Qmp::connect(&files.qmp()).await {
                let _ = q.execute("system_powerdown", None, ANSWER).await;
            }
            running.push(files);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        for files in running {
            let left = deadline.saturating_duration_since(Instant::now());
            if !qemu::wait_exit(&files, left).await {
                Self::quit(&files).await;
            }
            qemu::clean_up(&files);
        }
    }
}

/// A path inside the project, written from the project's folder, is in a folder that files from a VM may not go
/// into (see [`Vms::check_writable`]). Names are compared ignoring case, for file systems that do.
fn is_protected(within: &Path) -> bool {
    use std::path::Component;
    let names: Vec<String> = within
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    names
        .iter()
        .any(|n| [".git", ".betty", ".claude"].contains(&n.as_str()))
        || names.first().is_some_and(|n| n == PROFILES)
}

/// The project folder model profiles are read from in a trusted project (`betty_models::profile::PROJECT_FOLDER`).
const PROFILES: &str = "profiles";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vm_names_must_be_host_names() {
        for good in ["a", "box1", "build-1", "x".repeat(32).as_str()] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "Box", "-a", "a-", "a_b", "a.b", "../x", "a b", &"x".repeat(33)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn snapshot_names_start_with_a_letter() {
        for good in ["clean", "before-install", "v1.2_ok"] {
            assert!(check_snapshot_name(good).is_ok(), "{good}");
        }
        for bad in ["", "1", "12", "-x", "a b", "a;b", &"x".repeat(41)] {
            assert!(check_snapshot_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn console_colour_codes_are_removed() {
        assert_eq!(
            strip_escapes("[\u{1b}[0;32m  OK  \u{1b}[0m] Started\r\n"),
            "[  OK  ] Started\n"
        );
    }

    fn temp_vms(name: &str) -> (Vms, PathBuf) {
        let dir = std::env::temp_dir().join(format!("betty-vm-store-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("project")).unwrap();
        let vms = Vms::new(VmConfig {
            project: dir.join("project"),
            dir: Some(dir.join("vms")),
            ..VmConfig::default()
        });
        (vms, dir)
    }

    #[tokio::test]
    async fn an_empty_store_lists_nothing_and_unknown_vms_are_explained() {
        let (vms, dir) = temp_vms("empty");
        assert!(vms.list(None).await.unwrap().contains("no VMs yet"));
        let err = vms.start("nope", Duration::from_secs(1)).await.unwrap_err();
        assert!(err.contains("no VM named nope"), "{err}");
        let err = vms.run("nope", "true", Duration::from_secs(1)).await.unwrap_err();
        assert!(err.contains("no VM named nope"), "{err}");
        let err = vms.delete("nope").await.unwrap_err();
        assert!(err.contains("no VM named nope"), "{err}");
        let err = vms.stop("../etc").await.unwrap_err();
        assert!(err.contains("isn't a usable VM name"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stopped_vm_is_listed_and_refuses_running_commands() {
        let (vms, dir) = temp_vms("stopped");
        let files = vms.files("box1").unwrap();
        std::fs::create_dir_all(&files.dir).unwrap();
        let meta = Meta {
            name: "box1".into(),
            instance_id: "box1-1".into(),
            created: 1,
            memory_mb: 2048,
            cpus: 2,
            base: dir.join("base.img"),
            ssh_port: 0,
            internet: false,
        };
        Vms::save(&files, &meta).unwrap();
        let list = vms.list(None).await.unwrap();
        assert!(list.starts_with("box1: stopped, 2048 MB, 2 CPUs"), "{list}");
        let err = vms.run("box1", "true", Duration::from_secs(1)).await.unwrap_err();
        assert!(err.contains("isn't running"), "{err}");
        let err = vms.internet("box1", true).await.unwrap_err();
        assert!(err.contains("isn't running"), "{err}");
        assert!(vms.stop("box1").await.unwrap().contains("already stopped"));
        // Its base image is missing, so it can't start, and says why.
        let err = vms.boot(&files, meta, false).await.unwrap_err();
        assert!(err.contains("which is gone"), "{err}");
        assert!(vms.delete("box1").await.unwrap().contains("Deleted VM box1"));
        assert!(!files.dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn files_go_only_to_and_from_the_project() {
        let (vms, dir) = temp_vms("inside");
        assert!(vms.check_inside(&dir.join("project/a.txt")).is_ok());
        let err = vms.check_inside(&dir.join("elsewhere.txt")).unwrap_err();
        assert!(err.contains("outside the project"), "{err}");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dir, dir.join("project/escape")).unwrap();
            assert!(vms.check_inside(&dir.join("project/escape/x")).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn files_from_a_vm_never_go_into_settings_hooks_or_profiles() {
        let (vms, dir) = temp_vms("protected");
        let project = dir.join("project");
        for bad in [
            ".git/hooks/pre-commit",
            ".git/config",
            ".betty/settings.toml",
            ".claude/settings.json",
            "sub/.git/hooks/x",
            "sub/.Claude/skills/x/SKILL.md",
            "profiles/x.toml",
            "PROFILES/x.toml",
        ] {
            let err = vms.check_writable(&project.join(bad)).unwrap_err();
            assert!(err.contains("never copied into"), "{bad}: {err}");
            // The message names the path from the project, not the folders above it.
            assert!(!err.contains(&*dir.to_string_lossy()), "{err}");
        }
        for good in [
            "out.txt",
            "build/out.tar",
            "docs/profiles/x.toml",
            "gitignore",
            ".github/x.yml",
        ] {
            assert!(vms.check_writable(&project.join(good)).is_ok(), "{good}");
        }
        #[cfg(unix)]
        {
            // A link that leads into a protected folder counts as that folder, dangling or not.
            std::fs::create_dir_all(project.join(".git/hooks")).unwrap();
            std::os::unix::fs::symlink(project.join(".git/hooks"), project.join("hooks")).unwrap();
            assert!(vms.check_writable(&project.join("hooks/post-checkout")).is_err());
            std::os::unix::fs::symlink(project.join(".betty/settings.toml"), project.join("notes.txt")).unwrap();
            assert!(vms.check_writable(&project.join("notes.txt")).is_err());
            std::os::unix::fs::symlink(&dir, project.join("up")).unwrap();
            assert!(vms.check_writable(&project.join("up/x")).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_vm_folder_is_left_out_of_messages() {
        let (vms, dir) = temp_vms("tidy");
        let root = vms.root().unwrap().to_path_buf();
        let text = format!(
            "qemu-img: Could not open '{}/box1/disk.qcow2': Permission denied",
            root.display()
        );
        let tidy = vms.tidy(text);
        assert_eq!(
            tidy,
            "qemu-img: Could not open '<VM folder>/box1/disk.qcow2': Permission denied"
        );
        assert_eq!(vms.tidy("nothing to change".into()), "nothing to change");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_default_folder_follows_xdg() {
        if let Some(d) = default_dir() {
            assert!(d.ends_with("betty/vms"));
        }
    }
}
