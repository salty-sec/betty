//! Starting QEMU, and the `qemu-img` jobs: making a VM's disk and its snapshots.
//!
//! Every VM is one `qemu-system-*` process, started detached (`-daemonize`) so that it keeps running between tool
//! calls and survives the session that started it crashing; the session stops the VMs it started when it ends (see
//! [`crate::Vms::stop_all`]). QEMU writes its process id to the VM's `qemu.pid`, which is how a later session finds
//! a VM that is still running. Before a process id is trusted, its command line is checked for the VM's own control
//! socket, so a number reused by an unrelated program after a crash is never taken for a VM (and never sent a
//! signal).
//!
//! The machine is started paused (`-S`) so the internet card's cable can be unplugged before the guest runs a single
//! instruction; only then is it let go (`cont`).
//!
//! Networking is QEMU's user-mode network (slirp), which needs no root and no changes to the host's network:
//!
//! - card 1 (`ssh-nic`, MAC [`crate::seed::SSH_MAC`]) is `restrict=on`: the guest can't reach the host or the
//!   outside through it at all. Its only use is the one forwarded port, the host's `127.0.0.1:<port>` to the guest's
//!   SSH server, so nothing outside this machine can reach the VM either;
//! - card 2 (`wan-nic`, MAC [`crate::seed::NET_MAC`]) is ordinary user-mode networking, the way out to the internet.
//!   Its cable is unplugged at every start, and the internet switch (`vm_internet`) plugs it in and out with QMP's
//!   `set_link`.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

/// The device id of the card that carries SSH from the host.
pub const SSH_NIC: &str = "ssh-nic";
/// The device id of the card that reaches the internet when the switch is on.
pub const WAN_NIC: &str = "wan-nic";

/// The two cards' networks. They must differ: with both on QEMU's default network, the guest would take the same
/// address on both cards once the internet card is plugged in, and the replies to SSH could leave by the wrong one.
pub const SSH_NET: &str = "10.0.2.0/24";
pub const WAN_NET: &str = "10.0.3.0/24";

/// The longest a Unix socket path may be (the kernel's limit is 108 bytes, counting the final zero).
const MAX_SOCKET_PATH: usize = 107;

/// The files in one VM's folder.
#[derive(Clone, Debug)]
pub struct VmFiles {
    pub dir: PathBuf,
}

impl VmFiles {
    pub fn disk(&self) -> PathBuf {
        self.dir.join("disk.qcow2")
    }
    pub fn seed(&self) -> PathBuf {
        self.dir.join("seed.iso")
    }
    pub fn meta(&self) -> PathBuf {
        self.dir.join("vm.json")
    }
    pub fn qmp(&self) -> PathBuf {
        self.dir.join("qmp.sock")
    }
    pub fn serial(&self) -> PathBuf {
        self.dir.join("serial.log")
    }
    pub fn pid(&self) -> PathBuf {
        self.dir.join("qemu.pid")
    }
    pub fn host_key(&self) -> PathBuf {
        self.dir.join("host_key")
    }
    pub fn known_hosts(&self) -> PathBuf {
        self.dir.join("known_hosts")
    }
    pub fn screen(&self) -> PathBuf {
        self.dir.join("screen.png")
    }
}

/// The QEMU program for this machine's processor. VMs run the host's own architecture, so KVM can be used.
pub fn program() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "qemu-system-aarch64"
    } else {
        "qemu-system-x86_64"
    }
}

/// True when KVM can be used: `/dev/kvm` exists and this user may open it (on Ubuntu, by being in the `kvm` group).
/// Without it QEMU falls back to software emulation (TCG), which works but is many times slower.
pub fn kvm_usable() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

/// The UEFI firmware an ARM machine boots from; ARM's `virt` machine has no built-in firmware. The places the
/// distributions' packages put it are tried in turn.
pub fn arm_firmware() -> Option<PathBuf> {
    [
        "/usr/share/qemu-efi-aarch64/QEMU_EFI.fd",
        "/usr/share/AAVMF/AAVMF_CODE.fd",
        "/usr/share/edk2/aarch64/QEMU_EFI.fd",
        "/usr/share/edk2/aarch64/QEMU_EFI.silent.fd",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file())
}

/// Whether a program can be found on the `PATH`.
pub fn installed(program: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        let candidate = dir.join(program);
        std::fs::metadata(&candidate).is_ok_and(|m| m.is_file() && is_executable(&m))
    })
}

#[cfg(unix)]
fn is_executable(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_m: &std::fs::Metadata) -> bool {
    true
}

/// A free TCP port on the loopback address, for the SSH forward. The port is free when this returns; QEMU binds it
/// a moment later, and if something else took it in between, starting fails with a forwarding error and is tried
/// again with another port.
pub fn free_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("no free port could be found on 127.0.0.1: {e}"))?;
    listener
        .local_addr()
        .map(|a| a.port())
        .map_err(|e| format!("no free port could be found on 127.0.0.1: {e}"))
}

/// Check that a VM's folder can be handed to QEMU: QEMU's option syntax gives commas a meaning, and a Unix socket's
/// path has a length limit.
pub fn check_folder(files: &VmFiles) -> Result<(), String> {
    let dir = files.dir.to_string_lossy();
    if dir.contains(',') {
        return Err(format!(
            "The VM folder {dir} has a comma in its path, which QEMU's options can't take. Set [vms] dir to a folder \
             without one."
        ));
    }
    if files.qmp().as_os_str().len() > MAX_SOCKET_PATH {
        return Err(format!(
            "The VM folder {dir} is too deep: its control socket's path would be longer than the {MAX_SOCKET_PATH} \
             bytes a Unix socket allows. Set [vms] dir to a shorter path."
        ));
    }
    Ok(())
}

/// Everything needed to start one VM.
#[derive(Clone, Debug)]
pub struct Launch<'a> {
    pub name: &'a str,
    pub files: &'a VmFiles,
    pub memory_mb: u32,
    pub cpus: u32,
    pub ssh_port: u16,
    /// Use KVM's `host` processor; without KVM, QEMU's `max` processor under TCG.
    pub kvm: bool,
    /// The UEFI firmware, for ARM machines.
    pub firmware: Option<PathBuf>,
}

impl Launch<'_> {
    /// QEMU's command-line arguments.
    pub fn args(&self) -> Vec<String> {
        let f = self.files;
        let p = |path: PathBuf| path.display().to_string();
        let mut a: Vec<String> = Vec::new();
        let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
        // No default devices and no system-wide configuration file: only what is listed here exists in the VM.
        push(&["-nodefaults", "-no-user-config"]);
        push(&["-name", &format!("guest={},debug-threads=off", self.name)]);
        if cfg!(target_arch = "aarch64") {
            push(&["-machine", "virt,gic-version=max,accel=kvm:tcg"]);
        } else {
            // Try KVM first and fall back to TCG, so a VM starts either way.
            push(&["-machine", "q35,accel=kvm:tcg"]);
        }
        push(&["-cpu", if self.kvm { "host" } else { "max" }]);
        push(&["-m", &self.memory_mb.to_string(), "-smp", &self.cpus.to_string()]);
        if let Some(fw) = &self.firmware {
            push(&["-bios", &p(fw.clone())]);
        }
        push(&[
            "-drive",
            &format!("file={},if=virtio,format=qcow2,discard=unmap", p(f.disk())),
        ]);
        // Read-only, so it holds no state of its own and doesn't stop savevm (which needs every writable disk to
        // support snapshots, as raw files don't).
        push(&[
            "-drive",
            &format!("file={},if=virtio,format=raw,readonly=on", p(f.seed())),
        ]);
        push(&[
            "-netdev",
            &format!(
                "user,id=ssh,restrict=on,net={SSH_NET},hostfwd=tcp:127.0.0.1:{}-:22",
                self.ssh_port
            ),
            "-device",
            &format!("virtio-net-pci,netdev=ssh,mac={},id={SSH_NIC}", crate::seed::SSH_MAC),
            "-netdev",
            &format!("user,id=wan,net={WAN_NET}"),
            "-device",
            &format!("virtio-net-pci,netdev=wan,mac={},id={WAN_NIC}", crate::seed::NET_MAC),
        ]);
        // Randomness for the guest's kernel, so its first boot doesn't stall waiting for entropy.
        push(&["-device", "virtio-rng-pci"]);
        // A screen to take pictures of, but no window: the screen is only read through the control socket.
        if cfg!(target_arch = "aarch64") {
            push(&["-device", "virtio-gpu-pci"]);
        } else {
            push(&["-vga", "std"]);
        }
        push(&["-display", "none"]);
        push(&["-serial", &format!("file:{}", p(f.serial()))]);
        push(&["-qmp", &format!("unix:{},server=on,wait=off", p(f.qmp()))]);
        push(&["-pidfile", &p(f.pid())]);
        push(&["-S", "-daemonize"]);
        a
    }
}

/// How starting QEMU went wrong.
#[derive(Debug)]
pub enum StartError {
    /// The SSH port was taken between choosing it and QEMU binding it; try another.
    PortTaken,
    /// Anything else, explained.
    Failed(String),
}

/// Start QEMU. With `-daemonize`, the program started here exits as soon as the VM is set up (or has failed to be),
/// leaving the VM running on its own, so its exit status and error output say whether it worked.
pub async fn start(launch: &Launch<'_>) -> Result<(), StartError> {
    let program = program();
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(launch.args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| StartError::Failed(format!("{program} took more than a minute to start the VM")))?
        .map_err(|e| StartError::Failed(missing_or(e, program)))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if err.contains("host forwarding rule") || err.contains("hostfwd") {
        return Err(StartError::PortTaken);
    }
    Err(StartError::Failed(format!(
        "{program} couldn't start the VM: {}",
        betty_core::tool::clip_middle(&err, 2000)
    )))
}

/// The process id of the VM's QEMU, if it is running. The pid file alone isn't trusted: the process must be QEMU
/// started for this very VM (its command line names this VM's control socket).
pub fn running_pid(files: &VmFiles) -> Option<i32> {
    let text = std::fs::read_to_string(files.pid()).ok()?;
    let pid: i32 = text.trim().parse().ok()?;
    if pid <= 1 {
        return None;
    }
    is_this_vm(pid, files).then_some(pid)
}

#[cfg(target_os = "linux")]
fn is_this_vm(pid: i32, files: &VmFiles) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let socket = files.qmp().display().to_string();
    let needle = format!("unix:{socket},");
    cmdline
        .split(|b| *b == 0)
        .any(|arg| String::from_utf8_lossy(arg).starts_with(&needle))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_this_vm(pid: i32, _files: &VmFiles) -> bool {
    // Without /proc, the best available check is that the process exists.
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

#[cfg(not(unix))]
fn is_this_vm(_pid: i32, _files: &VmFiles) -> bool {
    false
}

/// Kill the VM's QEMU outright (after a check that the process is still this VM's).
pub fn kill(files: &VmFiles) {
    #[cfg(unix)]
    if let Some(pid) = running_pid(files) {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = files;
}

/// Wait until the VM's QEMU has exited, at most `wait`. True if it has.
pub async fn wait_exit(files: &VmFiles, wait: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if running_pid(files).is_none() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Remove what a stopped QEMU leaves behind (its socket and pid file), so the next start begins clean.
pub fn clean_up(files: &VmFiles) {
    let _ = std::fs::remove_file(files.qmp());
    let _ = std::fs::remove_file(files.pid());
    let _ = std::fs::remove_file(files.screen());
}

/// Run `qemu-img` with `args`, at most `wait`, and return its output.
pub async fn img(args: &[&str], wait: Duration) -> Result<String, String> {
    let out = tokio::time::timeout(
        wait,
        tokio::process::Command::new("qemu-img")
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("qemu-img {} took too long and was stopped", args.first().unwrap_or(&"")))?
    .map_err(|e| missing_or(e, "qemu-img"))?;
    if !out.status.success() {
        return Err(format!(
            "qemu-img {} failed: {}",
            args.first().unwrap_or(&""),
            betty_core::tool::clip_middle(String::from_utf8_lossy(&out.stderr).trim(), 2000)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// What `qemu-img info` says about a disk image.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageInfo {
    pub format: String,
    pub virtual_size: u64,
    pub snapshots: Vec<Snapshot>,
}

/// One snapshot inside a qcow2 disk.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub name: String,
    /// The size of the saved machine state (memory and devices): zero for a snapshot of the disk alone, taken while
    /// the VM was stopped.
    pub vm_state_size: u64,
    /// When it was taken, in seconds since 1970.
    pub date: u64,
}

impl ImageInfo {
    /// Read `qemu-img info --output=json`.
    pub fn parse(json: &str) -> Result<ImageInfo, String> {
        let v: serde_json::Value =
            serde_json::from_str(json).map_err(|e| format!("qemu-img's description couldn't be read: {e}"))?;
        let snapshots = v
            .get("snapshots")
            .and_then(|s| s.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|s| {
                        Some(Snapshot {
                            name: s.get("name")?.as_str()?.to_string(),
                            vm_state_size: s.get("vm-state-size").and_then(|n| n.as_u64()).unwrap_or(0),
                            date: s.get("date-sec").and_then(|n| n.as_u64()).unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(ImageInfo {
            format: v.get("format").and_then(|f| f.as_str()).unwrap_or("raw").to_string(),
            virtual_size: v.get("virtual-size").and_then(|n| n.as_u64()).unwrap_or(0),
            snapshots,
        })
    }
}

/// Describe a disk image. `-U` lets this read a disk a running VM has open.
pub async fn info(path: &Path) -> Result<ImageInfo, String> {
    let path = path.to_string_lossy();
    ImageInfo::parse(&img(&["info", "--output=json", "-U", &path], Duration::from_secs(30)).await?)
}

/// Make a VM's disk: a thin copy-on-write layer over the base image, which is never written. The layer's size is
/// `size` bytes (cloud-init grows the guest's file system to fill it on first boot), or the base image's own size if
/// that is larger.
pub async fn create_overlay(base: &Path, disk: &Path, size: u64) -> Result<(), String> {
    let base_info = info(base).await?;
    let size = size.max(base_info.virtual_size);
    let base_s = base.to_string_lossy();
    let disk_s = disk.to_string_lossy();
    img(
        &[
            "create",
            "-q",
            "-f",
            "qcow2",
            "-F",
            &base_info.format,
            "-b",
            &base_s,
            &disk_s,
            &size.to_string(),
        ],
        Duration::from_secs(60),
    )
    .await
    .map(|_| ())
}

/// Explain a program that couldn't be started, naming what to install when it is missing.
pub fn missing_or(e: std::io::Error, program: &str) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("{program} isn't installed, so VMs can't run here; {}", install_hint())
    } else {
        format!("{program} couldn't be started: {e}")
    }
}

/// What to tell the person to install.
pub fn install_hint() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "ask the user to install QEMU and SSH (on Ubuntu or Debian: sudo apt install qemu-system-arm qemu-utils \
         qemu-efi-aarch64 openssh-client)."
    } else {
        "ask the user to install QEMU and SSH (on Ubuntu or Debian: sudo apt install qemu-system-x86 qemu-utils \
         openssh-client)."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> VmFiles {
        VmFiles {
            dir: PathBuf::from("/data/vms/box1"),
        }
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].as_str())
            .collect()
    }

    #[test]
    fn the_command_line_has_both_cards_and_starts_paused_and_detached() {
        let f = files();
        let args = Launch {
            name: "box1",
            files: &f,
            memory_mb: 2048,
            cpus: 2,
            ssh_port: 40022,
            kvm: false,
            firmware: None,
        }
        .args();
        let netdevs = arg_after(&args, "-netdev");
        assert_eq!(
            netdevs,
            [
                "user,id=ssh,restrict=on,net=10.0.2.0/24,hostfwd=tcp:127.0.0.1:40022-:22",
                "user,id=wan,net=10.0.3.0/24"
            ]
        );
        let devices = arg_after(&args, "-device");
        assert!(devices.contains(&"virtio-net-pci,netdev=ssh,mac=52:54:00:00:00:01,id=ssh-nic"));
        assert!(devices.contains(&"virtio-net-pci,netdev=wan,mac=52:54:00:00:00:02,id=wan-nic"));
        assert_eq!(arg_after(&args, "-m"), ["2048"]);
        assert_eq!(arg_after(&args, "-smp"), ["2"]);
        assert_eq!(arg_after(&args, "-cpu"), ["max"]);
        assert_eq!(arg_after(&args, "-display"), ["none"]);
        assert_eq!(arg_after(&args, "-serial"), ["file:/data/vms/box1/serial.log"]);
        assert_eq!(
            arg_after(&args, "-qmp"),
            ["unix:/data/vms/box1/qmp.sock,server=on,wait=off"]
        );
        assert_eq!(arg_after(&args, "-pidfile"), ["/data/vms/box1/qemu.pid"]);
        let drives = arg_after(&args, "-drive");
        assert_eq!(drives.len(), 2);
        assert!(drives[0].starts_with("file=/data/vms/box1/disk.qcow2,") && drives[0].contains("format=qcow2"));
        assert!(drives[1].contains("seed.iso") && drives[1].contains("readonly=on"));
        assert!(args.iter().any(|a| a == "-S"));
        assert!(args.iter().any(|a| a == "-daemonize"));
        assert!(args.iter().any(|a| a == "-nodefaults"));
        if cfg!(target_arch = "x86_64") {
            assert_eq!(arg_after(&args, "-machine"), ["q35,accel=kvm:tcg"]);
            assert_eq!(arg_after(&args, "-vga"), ["std"]);
        }
    }

    #[test]
    fn kvm_uses_the_hosts_processor() {
        let f = files();
        let args = Launch {
            name: "box1",
            files: &f,
            memory_mb: 1024,
            cpus: 1,
            ssh_port: 1,
            kvm: true,
            firmware: Some(PathBuf::from("/fw.fd")),
        }
        .args();
        assert_eq!(arg_after(&args, "-cpu"), ["host"]);
        assert_eq!(arg_after(&args, "-bios"), ["/fw.fd"]);
    }

    #[test]
    fn folders_qemu_cant_take_are_refused() {
        assert!(check_folder(&files()).is_ok());
        let comma = VmFiles {
            dir: PathBuf::from("/data/a,b/box1"),
        };
        assert!(check_folder(&comma).unwrap_err().contains("comma"));
        let deep = VmFiles {
            dir: PathBuf::from(format!("/{}", "d".repeat(120))),
        };
        assert!(check_folder(&deep).unwrap_err().contains("too deep"));
    }

    #[test]
    fn image_info_is_read_with_its_snapshots() {
        let json = r#"{
            "virtual-size": 3758096384, "filename": "disk.qcow2", "format": "qcow2",
            "snapshots": [
                {"icount": 0, "vm-clock-nsec": 1, "name": "clean", "date-sec": 1766275200, "date-nsec": 0,
                 "vm-clock-sec": 30, "id": "1", "vm-state-size": 412345678},
                {"name": "disk-only", "date-sec": 1766275300, "vm-state-size": 0, "id": "2"}
            ]
        }"#;
        let info = ImageInfo::parse(json).unwrap();
        assert_eq!(info.format, "qcow2");
        assert_eq!(info.virtual_size, 3_758_096_384);
        assert_eq!(info.snapshots.len(), 2);
        assert_eq!(info.snapshots[0].name, "clean");
        assert_eq!(info.snapshots[0].vm_state_size, 412_345_678);
        assert_eq!(info.snapshots[1].vm_state_size, 0);
        let plain = ImageInfo::parse(r#"{"format": "raw", "virtual-size": 10}"#).unwrap();
        assert!(plain.snapshots.is_empty());
    }

    #[test]
    fn a_pid_file_naming_another_program_isnt_trusted() {
        let dir = std::env::temp_dir().join(format!("betty-vm-pid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = VmFiles { dir: dir.clone() };
        // This test's own process is alive, but it isn't this VM's QEMU.
        std::fs::write(f.pid(), std::process::id().to_string()).unwrap();
        assert_eq!(running_pid(&f), None);
        std::fs::write(f.pid(), "not a number").unwrap();
        assert_eq!(running_pid(&f), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_ports_are_found() {
        assert!(free_port().unwrap() > 0);
    }
}
