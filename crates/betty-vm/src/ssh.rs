//! Talking to a VM over SSH, with the system's `ssh` program.
//!
//! Each VM forwards one port on the host's loopback address to its SSH server. Every connection:
//!
//! - ignores the person's own SSH configuration (`-F /dev/null`), so a `ProxyCommand`, a shared connection or an
//!   agent set up for their real servers never comes into play, and forwards nothing (no agent, no X11, no ports):
//!   the VM is untrusted and must not reach back into the host;
//! - logs in with the key pair made for VMs, and nothing else (`IdentitiesOnly`);
//! - checks the VM's host key strictly against the one written into its seed when it was made, kept in the VM's own
//!   `known_hosts` under the VM's name (`HostKeyAlias`), so the port number, which changes on every start, doesn't
//!   matter, and nothing else listening on that port can pass for the VM.

use crate::qemu::missing_or;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncReadExt;

/// The most output kept from one command; beyond this the oldest is dropped.
const MAX_KEPT: usize = 1024 * 1024;

/// Where and how to reach one VM.
#[derive(Clone, Debug)]
pub struct Target {
    pub name: String,
    pub port: u16,
    pub key: PathBuf,
    pub known_hosts: PathBuf,
}

impl Target {
    /// The options every `ssh` call shares, ending with the destination.
    pub fn args(&self, connect_timeout: u64) -> Vec<String> {
        let mut a: Vec<String> = vec!["-F".into(), "/dev/null".into()];
        for opt in [
            format!("IdentityFile={}", self.key.display()),
            "IdentitiesOnly=yes".into(),
            format!("UserKnownHostsFile={}", self.known_hosts.display()),
            "GlobalKnownHostsFile=/dev/null".into(),
            "StrictHostKeyChecking=yes".into(),
            format!("HostKeyAlias={}", self.name),
            "HostKeyAlgorithms=ssh-ed25519".into(),
            "BatchMode=yes".into(),
            format!("ConnectTimeout={connect_timeout}"),
            "ServerAliveInterval=15".into(),
            "ServerAliveCountMax=4".into(),
            "ForwardAgent=no".into(),
            "ForwardX11=no".into(),
            "ClearAllForwardings=yes".into(),
            "PermitLocalCommand=no".into(),
            "LogLevel=ERROR".into(),
        ] {
            a.push("-o".into());
            a.push(opt);
        }
        a.push("-p".into());
        a.push(self.port.to_string());
        a.push(format!("{}@127.0.0.1", crate::seed::USER));
        a
    }
}

/// Quote text for a POSIX shell: inside single quotes, with each `'` written as `'\''`.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// What a command in the VM did.
#[derive(Debug)]
pub struct Ran {
    /// Standard output and standard error together, in the order they were written (the VM's shell joins them).
    pub output: String,
    /// Bytes dropped from the front because there was too much.
    pub dropped: usize,
    /// The exit code `ssh` reported: the command's own, or 255 when `ssh` itself failed. None when the command was
    /// stopped by the time limit.
    pub code: Option<i32>,
    /// The command was stopped because it ran past its time limit.
    pub timed_out: bool,
    /// What `ssh` itself said on its standard error (a connection failure, say).
    pub ssh_error: String,
}

/// Run `command` in the VM through its shell, as the VM's user, for at most `timeout`.
///
/// The VM's `timeout` program enforces the limit inside the VM too, so a command cut off here doesn't keep running
/// there (it stops the command's whole process group). `stdin` is sent to the command's standard input, if given.
/// Output already written when the limit is reached is kept.
///
/// When the command has finished, the VM's shell writes a line with a marker no command could guess and the exit
/// code, and the connection is closed as soon as that line arrives. Without it, a program the command left running in
/// the background would hold the connection open (its output still goes there) until that program ended. Such a
/// program loses its output when the connection closes, so long-running things should be started with their output
/// sent to a file (`nohup server > server.log 2>&1 &`).
pub async fn run(target: &Target, command: &str, timeout: Duration, stdin: Option<&Path>) -> Result<Ran, String> {
    let secs = timeout.as_secs().max(1);
    let marker = end_marker();
    let remote = format!(
        "exec 2>&1; timeout -k 5 {secs} bash -c {}; printf '\\n{marker} %d\\n' \"$?\"",
        quote(command)
    );
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(target.args(15))
        .arg(remote)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    match stdin {
        Some(path) => {
            let file = std::fs::File::open(path).map_err(|e| format!("the file to send couldn't be opened: {e}"))?;
            cmd.stdin(Stdio::from(file));
        }
        None => {
            cmd.stdin(Stdio::null());
        }
    }
    let started = std::time::Instant::now();
    let mut child = cmd.spawn().map_err(|e| missing_or(e, "ssh"))?;
    let mut out = child.stdout.take().expect("stdout is piped");
    let mut err = child.stderr.take().expect("stderr is piped");
    let mut kept = Vec::new();
    let mut dropped = 0usize;
    let mut errbuf = Vec::new();
    let mut ended: Option<i32> = None;
    let work = async {
        let mut buf = [0u8; 16 * 1024];
        let mut ebuf = [0u8; 4096];
        let (mut out_done, mut err_done) = (false, false);
        while !(out_done && err_done) {
            tokio::select! {
                n = out.read(&mut buf), if !out_done => match n {
                    Ok(0) | Err(_) => out_done = true,
                    Ok(n) => {
                        let scan_from = kept.len().saturating_sub(marker.len() + 2);
                        kept.extend_from_slice(&buf[..n]);
                        if let Some((at, code)) = find_end(&kept, scan_from, &marker) {
                            kept.truncate(at);
                            ended = Some(code);
                            return None;
                        }
                        if kept.len() > MAX_KEPT {
                            let cut = kept.len() - MAX_KEPT;
                            kept.drain(..cut);
                            dropped += cut;
                        }
                    }
                },
                n = err.read(&mut ebuf), if !err_done => match n {
                    Ok(0) | Err(_) => err_done = true,
                    Ok(n) => if errbuf.len() < 64 * 1024 { errbuf.extend_from_slice(&ebuf[..n]) },
                },
            }
        }
        Some(child.wait().await)
    };
    // A little longer than the VM's own limit, so the VM's `timeout` gets to stop the command first. The `ssh`
    // program is killed when the child is dropped (kill_on_drop), and its process group with it.
    let status = tokio::time::timeout(timeout + Duration::from_secs(20), work).await;
    let ssh_error = String::from_utf8_lossy(&errbuf).trim().to_string();
    let output = String::from_utf8_lossy(&kept).into_owned();
    let code = match status {
        Err(_) => {
            return Ok(Ran {
                output,
                dropped,
                code: None,
                timed_out: true,
                ssh_error,
            });
        }
        Ok(None) => ended,
        Ok(Some(status)) => status.map_err(|e| e.to_string())?.code(),
    };
    // `timeout` exits with 124 when it stopped the command (137 when it had to kill it). A command may exit with
    // those codes itself, so they only count as the time limit when the limit has passed.
    let timed_out = matches!(code, Some(124) | Some(137)) && started.elapsed().as_secs() >= secs;
    Ok(Ran {
        output,
        dropped,
        code: if timed_out { None } else { code },
        timed_out,
        ssh_error,
    })
}

/// A marker for the end of a command's output that the command can't have written by chance.
fn end_marker() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos ^ (u64::from(std::process::id()) << 32) ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(17);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hasher::write_u64(&mut hasher, mixed);
    format!("__end_{:016x}{:016x}", std::hash::Hasher::finish(&hasher), mixed)
}

/// Find the end line (`\n<marker> <code>\n`) in `kept`, looking from `from` on. Returns where the output ends (before
/// the newline the line starts with) and the exit code.
fn find_end(kept: &[u8], from: usize, marker: &str) -> Option<(usize, i32)> {
    let needle = format!("\n{marker} ");
    let needle = needle.as_bytes();
    let hay = &kept[from.min(kept.len())..];
    let pos = hay.windows(needle.len()).position(|w| w == needle)?;
    let rest = &hay[pos + needle.len()..];
    let nl = rest.iter().position(|b| *b == b'\n')?;
    let code = std::str::from_utf8(&rest[..nl]).ok()?.trim().parse().ok()?;
    Some((from + pos, code))
}

/// True when the VM's SSH server answers and accepts the key.
pub async fn ready(target: &Target) -> bool {
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(target.args(5))
        .arg("true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(20), cmd.status()).await {
        Ok(Ok(status)) => status.success(),
        _ => false,
    }
}

/// Copy a file out of the VM to `local`, refusing files larger than `max` bytes. The file is written whole into a new
/// temporary file beside `local`, then linked into place in a way that fails rather than replace anything that
/// appeared at `local` meanwhile.
pub async fn get(target: &Target, remote: &str, local: &Path, max: u64, timeout: Duration) -> Result<u64, String> {
    let q = quote(remote);
    // Check first that it is a regular file and not too big, so a device or an endless file isn't read for ever.
    let check = run(
        target,
        &format!("if [ ! -f {q} ]; then echo NOTFILE; else stat -c %s -- {q}; fi"),
        Duration::from_secs(30),
        None,
    )
    .await?;
    if check.code != Some(0) {
        return Err(failure(&check, "the file couldn't be checked"));
    }
    let answer = check.output.trim();
    if answer == "NOTFILE" {
        return Err(format!(
            "{remote} isn't a file in the VM (folders aren't copied; pack one with tar first)."
        ));
    }
    let size: u64 = answer
        .parse()
        .map_err(|_| format!("the VM's answer about {remote} couldn't be read: {answer}"))?;
    if size > max {
        return Err(format!(
            "{remote} is {} MB, more than the {} MB that can be copied out.",
            size / 1_048_576,
            max / 1_048_576
        ));
    }
    let tmp = local.with_file_name(format!(
        ".{}.vm-part",
        local.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    let file = new_file(&tmp)?;
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(target.args(15))
        .arg(format!("exec head -c {max} -- {q}"))
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Spawned and then waited for, rather than run with `output()`, which would replace the file given as standard
    // output with a pipe.
    let child = cmd.spawn().map_err(|e| missing_or(e, "ssh"));
    let out = match child {
        Ok(child) => tokio::time::timeout(timeout, child.wait_with_output()).await,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    let result = match out {
        Err(_) => Err("copying the file took too long and was stopped".to_string()),
        Ok(Err(e)) => Err(missing_or(e, "ssh")),
        Ok(Ok(o)) if !o.status.success() => Err(format!(
            "copying the file failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Ok(Ok(_)) => Ok(()),
    };
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let len = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if len != size {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "only {len} of {remote}'s {size} bytes arrived (the file may have changed while it was copied); try again"
        ));
    }
    let placed = place_new(&tmp, local);
    let _ = std::fs::remove_file(&tmp);
    placed?;
    Ok(len)
}

/// Make the temporary file a copy is written to, as a new file: never through a symbolic link planted at its name
/// (which would truncate the link's target, anywhere on the computer), and never a file someone else opened first.
/// A leftover from an earlier copy that broke off is removed first; removing a link removes only the link.
fn new_file(tmp: &Path) -> Result<std::fs::File, String> {
    if let Ok(meta) = std::fs::symlink_metadata(tmp)
        && !meta.is_dir()
    {
        let _ = std::fs::remove_file(tmp);
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // create_new already refuses a link at the name; this says so twice, in case a system doesn't.
        options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    options.open(tmp).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            "the temporary file for the copy was in the way and couldn't be removed; try again".to_string()
        } else {
            format!("the temporary file for the copy couldn't be made: {e}")
        }
    })
}

/// Put the finished copy at `local` without replacing anything: a hard link to the temporary file fails if anything
/// at all (a file, a link, a folder) appeared at `local` since it was checked, where a rename would replace it. On a
/// file system without hard links, the copy is written into a new file made at `local` instead, which fails the same
/// way. The temporary file is left for the caller to remove.
fn place_new(tmp: &Path, local: &Path) -> Result<(), String> {
    let taken = || "a file appeared at the destination while copying, and copying never replaces a file".to_string();
    match std::fs::hard_link(tmp, local) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(taken()),
        Err(_) => {
            let mut from = std::fs::File::open(tmp).map_err(|e| format!("the copy couldn't be read back: {e}"))?;
            let mut to = new_file_at(local).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    taken()
                } else {
                    format!("the file couldn't be written: {e}")
                }
            })?;
            if let Err(e) = std::io::copy(&mut from, &mut to) {
                drop(to);
                let _ = std::fs::remove_file(local);
                return Err(format!("the file couldn't be written: {e}"));
            }
            Ok(())
        }
    }
}

/// Open a new file at `path` for writing, failing if anything is there already (a link included).
fn new_file_at(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits());
    }
    options.open(path)
}

/// Copy the file `local` into the VM at `remote`, making its folder if need be, and check that all of it arrived.
pub async fn put(target: &Target, local: &Path, remote: &str, timeout: Duration) -> Result<u64, String> {
    let size = std::fs::metadata(local)
        .map_err(|e| format!("the file couldn't be read: {e}"))?
        .len();
    let q = quote(remote);
    let ran = run(
        target,
        &format!("mkdir -p -- \"$(dirname -- {q})\" && cat > {q} && stat -c %s -- {q}"),
        timeout,
        Some(local),
    )
    .await?;
    if ran.code != Some(0) {
        return Err(failure(&ran, "the file couldn't be copied in"));
    }
    let arrived: Option<u64> = ran.output.trim().lines().last().and_then(|l| l.trim().parse().ok());
    if arrived != Some(size) {
        return Err(format!(
            "the copy in the VM has {} bytes, not the {size} bytes of the original; try again",
            arrived.map_or_else(|| "an unknown number of".to_string(), |n| n.to_string())
        ));
    }
    Ok(size)
}

/// A sentence saying why a command in the VM failed.
pub fn failure(ran: &Ran, what: &str) -> String {
    let detail = if !ran.ssh_error.is_empty() {
        ran.ssh_error.clone()
    } else {
        ran.output.trim().to_string()
    };
    if ran.timed_out {
        return format!("{what}: it took too long and was stopped");
    }
    match ran.code {
        None => format!("{what}: it was stopped"),
        Some(code) if detail.is_empty() => format!("{what} (exit code {code})"),
        Some(code) => format!(
            "{what} (exit code {code}): {}",
            betty_core::tool::clip_middle(&detail, 2000)
        ),
    }
}

/// Make a key pair with `ssh-keygen` (no passphrase), if `path` doesn't exist yet.
pub async fn keygen(path: &Path, comment: &str) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
            .arg(path)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| "ssh-keygen took too long".to_string())?
    .map_err(|e| missing_or(e, "ssh-keygen"))?;
    if !out.status.success() {
        return Err(format!(
            "ssh-keygen couldn't make a key: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_line_is_found_and_cut_off() {
        let m = end_marker();
        assert_ne!(m, end_marker());
        let text = format!("hello\nworld\n{m} 3\nlater output from the background\n");
        let (at, code) = find_end(text.as_bytes(), 0, &m).unwrap();
        assert_eq!(&text[..at], "hello\nworld");
        assert_eq!(code, 3);
        // Not there yet, or only part of it.
        assert_eq!(find_end(b"hello\n", 0, &m), None);
        let partial = format!("x\n{m} 0");
        assert_eq!(find_end(partial.as_bytes(), 0, &m), None);
        // The command's own output ends without a newline: the line's own newline comes first.
        let text = format!("no newline\n{m} 0\n");
        let (at, _) = find_end(text.as_bytes(), 3, &m).unwrap();
        assert_eq!(&text[..at], "no newline");
    }

    #[test]
    fn quoting_survives_single_quotes() {
        assert_eq!(quote("it's"), r"'it'\''s'");
        assert_eq!(quote("a b"), "'a b'");
    }

    #[test]
    fn ssh_ignores_the_users_config_and_checks_the_host_key() {
        let t = Target {
            name: "box".into(),
            port: 2222,
            key: "/k/id".into(),
            known_hosts: "/k/known".into(),
        };
        let a = t.args(10).join(" ");
        assert!(a.starts_with("-F /dev/null "));
        for want in [
            "StrictHostKeyChecking=yes",
            "HostKeyAlias=box",
            "UserKnownHostsFile=/k/known",
            "IdentityFile=/k/id",
            "ForwardAgent=no",
            "BatchMode=yes",
            "-p 2222",
        ] {
            assert!(a.contains(want), "{want} missing from {a}");
        }
        assert!(a.ends_with("user@127.0.0.1"));
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vm-ssh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn the_temporary_file_never_follows_a_planted_link() {
        let dir = temp("link");
        let victim = dir.join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        let tmp = dir.join(".out.vm-part");
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        let mut file = new_file(&tmp).unwrap();
        std::io::Write::write_all(&mut file, b"from the vm").unwrap();
        drop(file);
        // The link was removed and a plain file made in its place; what it pointed at is untouched.
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
        assert!(!std::fs::symlink_metadata(&tmp).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "from the vm");
        // A stale plain file from an earlier copy is replaced too.
        drop(new_file(&tmp).unwrap());
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn placing_the_copy_never_replaces_anything() {
        let dir = temp("place");
        let tmp = dir.join(".a.vm-part");
        std::fs::write(&tmp, "copied").unwrap();
        // Something appeared at the destination: a file, or a link to a file elsewhere.
        let file = dir.join("a");
        std::fs::write(&file, "theirs").unwrap();
        assert!(place_new(&tmp, &file).unwrap_err().contains("never replaces"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs");
        let victim = dir.join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        let link = dir.join("b");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(place_new(&tmp, &link).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
        let dangling = dir.join("c");
        std::os::unix::fs::symlink(dir.join("nowhere"), &dangling).unwrap();
        assert!(place_new(&tmp, &dangling).is_err());
        assert!(!dir.join("nowhere").exists());
        // A free name gets the copy.
        place_new(&tmp, &dir.join("d")).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("d")).unwrap(), "copied");
        assert!(new_file_at(&dir.join("d")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
