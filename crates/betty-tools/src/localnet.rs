//! The private localhost a session's sandboxed commands share.
//!
//! A sandboxed command has no network, but testing a web page or a small service needs one computer talking to
//! itself: a server started in one command, and a request, or the page tools' browser, coming from another. So each
//! session gets a network of its own in which the only thing there is, is its own `localhost`. Nothing outside it can
//! be reached from there: not the internet, not the local network, and not what else listens on this computer (a
//! model server, a database, another project's development server), whose `localhost` is a different one.
//!
//! A network namespace lasts as long as something is in it, and commands come and go, so a small process of Betty's
//! own holds it for the session: `betty sandbox-exec --hold-localhost`, which makes the namespace, switches its
//! loopback interface on, says it is ready, and then waits for Betty to go away. Each command's helper joins the
//! holder's network by the holder's process id before it restricts itself (`sandbox.rs`).

use std::{
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Mutex, mpsc},
    time::Duration,
};

/// How long the holder may take to say it is ready. It takes a few milliseconds.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// A session's private localhost, and the process that holds it.
#[derive(Debug)]
pub(crate) struct LocalNet {
    helper: PathBuf,
    holder: Mutex<Option<Holder>>,
}

#[derive(Debug)]
struct Holder {
    child: Child,
    /// The holder reads this until it closes, which it does when Betty lets go of it, however Betty ends.
    _alive: ChildStdin,
}

impl Drop for Holder {
    fn drop(&mut self) {
        // It hasn't been reaped, so its process id is still its own.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl LocalNet {
    /// Make a private localhost. `helper` is the `betty` program.
    pub(crate) fn start(helper: &Path) -> Result<LocalNet, String> {
        let holder = hold(helper)?;
        Ok(LocalNet {
            helper: helper.to_path_buf(),
            holder: Mutex::new(Some(holder)),
        })
    }

    /// The process id of the holder, whose network a command joins. A holder that has ended (the system ran out of
    /// memory and picked it, say) is replaced: servers started in the old network can't be reached from the new one,
    /// but commands go on working. None when there is no holder and a new one can't start.
    pub(crate) fn pid(&self) -> Option<u32> {
        let mut holder = self.holder.lock().unwrap_or_else(|e| e.into_inner());
        if holder.as_mut().is_none_or(|h| !matches!(h.child.try_wait(), Ok(None))) {
            *holder = hold(&self.helper).ok();
        }
        holder.as_ref().map(|h| h.child.id())
    }

    /// Whether something in this network is listening on `port`.
    pub(crate) fn listening(&self, port: u16) -> bool {
        self.pid()
            .is_some_and(|pid| listening_in(Path::new(&format!("/proc/{pid}/net")), port))
    }
}

/// Whether something on this computer (outside every private localhost) is listening on `port` where `localhost`
/// reaches it. False where the system doesn't say (it needs Linux's `/proc`).
pub fn computer_listening(port: u16) -> bool {
    listening_in(Path::new("/proc/self/net"), port)
}

/// Start the process that holds the network, and wait until it says it is ready.
fn hold(helper: &Path) -> Result<Holder, String> {
    let mut command = Command::new(helper);
    command
        .args(["sandbox-exec", "--hold-localhost"])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A group of its own, so that Ctrl-C in Betty's terminal doesn't reach it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let (Some(alive), Some(out), Some(mut err)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        return Err("its pipes couldn't be opened".into());
    };
    let holder = Holder { child, _alive: alive };
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(out).read_line(&mut line);
        let _ = tx.send(line);
    });
    match rx.recv_timeout(READY_TIMEOUT) {
        Ok(line) if line.trim() == "ready" => Ok(holder),
        Ok(_) => {
            // It ended without saying so; what it wrote to its error output says why.
            let mut why = String::new();
            drop(holder);
            let _ = err.read_to_string(&mut why);
            let why = why.trim().replace("betty sandbox: ", "");
            Err(if why.is_empty() {
                "it ended before it was ready".into()
            } else {
                why
            })
        }
        Err(_) => Err(format!("it wasn't ready after {} seconds", READY_TIMEOUT.as_secs())),
    }
}

/// Look through the kernel's tables of TCP sockets (`tcp` and `tcp6` in a `/proc/PID/net` folder) for one that is
/// listening on `port`, on the loopback address or on every address.
fn listening_in(net: &Path, port: u16) -> bool {
    ["tcp", "tcp6"]
        .iter()
        .filter_map(|table| std::fs::read_to_string(net.join(table)).ok())
        .any(|table| table.lines().skip(1).any(|line| listens(line, port)))
}

/// One line of such a table: `0: 0100007F:1F90 00000000:0000 0A ...` is 127.0.0.1:8080, listening (state 0A). The
/// address is in hexadecimal, each group of eight digits with its bytes in reverse on the usual processors.
fn listens(line: &str, port: u16) -> bool {
    const LISTEN: &str = "0A";
    let fields: Vec<&str> = line.split_whitespace().collect();
    let (Some(local), Some(state)) = (fields.get(1), fields.get(3)) else {
        return false;
    };
    let Some((address, number)) = local.rsplit_once(':') else {
        return false;
    };
    let every = address.bytes().all(|b| b == b'0');
    let loopback = match address.len() {
        8 => address.ends_with("7F") || address.starts_with("7F"),
        // ::1, and 127.x.x.x written as IPv6 (::ffff:127.0.0.1).
        32 => {
            address == "00000000000000000000000001000000"
                || address == "00000000000000000000000000000001"
                || (address[..24].contains("FFFF") && (address.ends_with("7F") || address[24..].starts_with("7F")))
        }
        _ => false,
    };
    *state == LISTEN && u16::from_str_radix(number, 16).is_ok_and(|p| p == port) && (every || loopback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listening_sockets_are_told_from_the_rest() {
        let v4 =
            "   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 1 1 0 100 0";
        assert!(listens(v4, 8080));
        assert!(!listens(v4, 8081));
        // Every address counts, another machine's view of this one doesn't, and neither does a connection.
        assert!(listens("0: 00000000:1F90 00000000:0000 0A", 8080));
        assert!(!listens("0: 0B02A8C0:1F90 00000000:0000 0A", 8080));
        assert!(!listens("0: 0100007F:1F90 0100007F:C350 01", 8080));
        let v6 = |a: &str| format!("0: {a}:1F90 00000000000000000000000000000000:0000 0A");
        assert!(listens(&v6("00000000000000000000000000000000"), 8080));
        assert!(listens(&v6("00000000000000000000000001000000"), 8080));
        assert!(listens(&v6("0000000000000000FFFF00000100007F"), 8080));
        assert!(!listens(&v6("000080FE00000000FF565002BD7CC0FE"), 8080));
        assert!(!listens("  sl  local_address rem_address   st", 8080));
        assert!(!listens("", 8080));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_on_this_computer_is_found() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        assert!(computer_listening(port));
        drop(server);
        assert!(!computer_listening(port));
    }

    #[test]
    fn a_helper_that_cannot_hold_a_network_says_why() {
        assert!(LocalNet::start(Path::new("/nonexistent/betty")).is_err());
        #[cfg(unix)]
        assert_eq!(
            LocalNet::start(Path::new("/bin/false")).unwrap_err(),
            "it ended before it was ready"
        );
    }
}
