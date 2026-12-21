//! `serial`: open a serial port, send to it, read from it, with every byte logged.
//!
//! Lab hardware (a microcontroller's console, an instrument's command port, a USB-to-serial adapter) usually talks
//! over a serial port. This tool opens one, keeps it open between calls until it is closed or the session ends,
//! sends text or raw bytes, and reads what comes back.
//!
//! Every byte sent and received is appended to a log, one file per port per session, under
//! `$XDG_STATE_HOME/betty/serial/` (by default `~/.local/state/betty/serial/`). Each line of the log is one chunk with
//! the time it happened, `>` for bytes sent and `<` for bytes received, and every byte that isn't printable ASCII
//! written as an escape (`\r`, `\n`, `\xNN`), so the log stays readable and shows exactly what went over the wire.
//! The log is readable only by its owner, since a device's console can carry passwords.
//!
//! Ports are opened without becoming the controlling terminal and without waiting for a modem's carrier
//! (`O_NOCTTY | O_NONBLOCK`), set to raw mode (`cfmakeraw`) with the chosen speed, 8 data bits, no parity, one stop
//! bit and no flow control, and locked with `flock` so that two programs that respect the lock don't talk over each
//! other. Everything is done with the system's own termios calls through the `nix` crate: there is no C library to
//! install. Linux only for now; elsewhere the tool says it isn't supported.
//!
//! Only real serial devices are opened: the path is resolved (so a `/dev/serial/by-id` link leads to its device) and
//! must name a character device directly in `/dev` that the kernel lists as serial hardware (it has
//! `/sys/class/tty/<name>/device`) or that has a serial port's name (`ttyUSB0`, `ttyACM0`, `rfcomm0` and the like).
//! This is checked before anything is opened, because opening the wrong device has effects of its own: `/dev/tty` or
//! a `/dev/pts` terminal would put the person's own terminal in raw mode and read their keystrokes, and opening
//! `/dev/watchdog` starts a watchdog that reboots the machine.

use crate::args;
use betty_core::{BoxFuture, Tool, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

/// The speed used when none is given.
const DEFAULT_BAUD: u32 = 115_200;
/// How long a read waits for the first bytes when no time is given, in milliseconds.
const DEFAULT_WAIT_MS: u64 = 1_000;
/// The longest a read may wait, in milliseconds.
const MAX_WAIT_MS: u64 = 60_000;
/// Once bytes have started arriving, a read ends when none have come for this long.
const IDLE: Duration = Duration::from_millis(100);
/// The most bytes one read returns when no limit is given, and the most it may ask for.
const DEFAULT_MAX_BYTES: usize = 16 * 1024;
const MAX_MAX_BYTES: usize = 1024 * 1024;
/// The longest a send waits for the port to take its bytes.
const SEND_LIMIT: Duration = Duration::from_secs(10);

/// The serial ports open in one session, and where their logs go.
pub struct Serial {
    log_dir: PathBuf,
    /// When the session started, in the log files' names.
    session: String,
    /// Open ports, by their real path (a `/dev/serial/by-id` link and the device it leads to are the same port).
    ports: Mutex<BTreeMap<PathBuf, Arc<Port>>>,
    /// Whether terminals that aren't serial hardware may be opened too (tests only; see
    /// [`Serial::allowing_any_terminal`]).
    any_terminal: bool,
}

/// An open port.
struct Port {
    /// The path as it was given (shown to the model).
    name: String,
    baud: u32,
    device: Mutex<imp::Device>,
    log: Mutex<Log>,
}

impl Serial {
    /// No ports open yet. Logs go in `log_dir`, or in `$XDG_STATE_HOME/betty/serial` (by default
    /// `~/.local/state/betty/serial`) when it is None.
    pub fn new(log_dir: Option<PathBuf>) -> Self {
        Serial {
            log_dir: log_dir.unwrap_or_else(default_log_dir),
            session: file_stamp(SystemTime::now()),
            ports: Mutex::new(BTreeMap::new()),
            any_terminal: false,
        }
    }

    /// Also open terminals that aren't serial hardware, such as the far end of a pseudo-terminal. This exists for
    /// tests, which stand a pseudo-terminal in for a port; nothing a person runs should use it, because it lets the
    /// tool open their own terminal.
    #[doc(hidden)]
    pub fn allowing_any_terminal(mut self) -> Self {
        self.any_terminal = true;
        self
    }

    /// The folder the logs are written in.
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// Close every open port (the session is ending). Safe to call any number of times.
    pub fn close_all(&self) {
        let ports = std::mem::take(&mut *self.ports.lock().unwrap_or_else(|e| e.into_inner()));
        for port in ports.values() {
            port.note("closed (the session ended)");
        }
    }

    fn get(&self, key: &Path) -> Option<Arc<Port>> {
        self.ports.lock().unwrap_or_else(|e| e.into_inner()).get(key).cloned()
    }

    /// Open `name` at `baud`, or change the speed of a port already open. Returns the port and what was done.
    ///
    /// The speed and the device are both checked before an open port is touched, so a bad speed or path leaves a
    /// port that is already open as it was.
    fn open(&self, name: &str, baud: u32) -> Result<(Arc<Port>, String), String> {
        imp::check_speed(baud)?;
        let key = imp::serial_device(name, self.any_terminal)?;
        if let Some(port) = self.get(&key) {
            if port.baud == baud {
                return Ok((port, format!("{name} is already open at {baud} baud.")));
            }
            self.ports.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            port.note(&format!("closed to reopen at {baud} baud"));
        }
        // The resolved path is opened, not the name given, so a link changed after the check can't redirect the open.
        let device = imp::Device::open(&key, name, baud)?;
        // The log's folder isn't named to the model (its path names the program); the docs say where it is.
        std::fs::create_dir_all(&self.log_dir)
            .map_err(|e| format!("Opened {name}, but couldn't create the serial log folder: {e}. Nothing was sent."))?;
        let log_file = format!("{}-{}.log", port_file_name(name), self.session);
        let log_path = self.log_dir.join(&log_file);
        let log = Log::open(&log_path)
            .map_err(|e| format!("Opened {name}, but couldn't write its log {log_file}: {e}. Nothing was sent."))?;
        let port = Arc::new(Port {
            name: name.to_string(),
            baud,
            device: Mutex::new(device),
            log: Mutex::new(log),
        });
        port.note(&format!("opened {name} at {baud} baud, 8N1, no flow control"));
        self.ports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, port.clone());
        Ok((
            port,
            format!(
                "Opened {name} at {baud} baud, 8N1, no flow control. Every byte is logged to {log_file} in the \
                 serial log folder."
            ),
        ))
    }

    /// The port, opening it first (at `baud`) when it isn't open yet.
    fn port(&self, name: &str, baud: Option<u32>) -> Result<(Arc<Port>, Option<String>), String> {
        match self.get(&real_path(name)) {
            Some(port) if baud.is_none() || baud == Some(port.baud) => Ok((port, None)),
            _ => self
                .open(name, baud.unwrap_or(DEFAULT_BAUD))
                .map(|(port, said)| (port, Some(said))),
        }
    }

    fn close(&self, name: &str) -> String {
        match self
            .ports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&real_path(name))
        {
            Some(port) => {
                port.note("closed");
                format!("Closed {name}.")
            }
            None => format!("{name} wasn't open."),
        }
    }

    fn list(&self) -> String {
        let open: Vec<String> = self
            .ports
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|p| format!("{} ({} baud)", p.name, p.baud))
            .collect();
        let mut text = imp::list();
        if !open.is_empty() {
            text.push_str(&format!("\nOpen now: {}.", open.join(", ")));
        }
        text
    }
}

impl Drop for Serial {
    fn drop(&mut self) {
        self.close_all();
    }
}

impl Port {
    /// Write a line about the port (opened, closed) to its log.
    fn note(&self, what: &str) {
        if let Ok(mut log) = self.log.lock() {
            log.line('#', what);
        }
    }

    fn logged(&self, direction: char, bytes: &[u8]) {
        if !bytes.is_empty()
            && let Ok(mut log) = self.log.lock()
        {
            log.line(direction, &escape(bytes));
        }
    }
}

/// A port's log file.
struct Log {
    file: std::fs::File,
}

impl Log {
    fn open(path: &Path) -> std::io::Result<Log> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        Ok(Log {
            file: options.open(path)?,
        })
    }

    fn line(&mut self, direction: char, text: &str) {
        use std::io::Write;
        let _ = writeln!(self.file, "{} {direction} {text}", log_stamp(SystemTime::now()));
    }
}

fn default_log_dir() -> PathBuf {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    state.join("betty").join("serial")
}

/// A port as given ("ttyUSB0" means "/dev/ttyUSB0").
fn port_path(name: &str) -> String {
    let name = name.trim();
    if name.contains('/') {
        name.to_string()
    } else {
        format!("/dev/{name}")
    }
}

fn real_path(name: &str) -> PathBuf {
    std::fs::canonicalize(name).unwrap_or_else(|_| PathBuf::from(name))
}

/// A port's path as part of a file name: `/dev/ttyUSB0` becomes `ttyUSB0`.
fn port_file_name(name: &str) -> String {
    let short = name.strip_prefix("/dev/").unwrap_or(name);
    let clean: String = short
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    clean.trim_matches('_').chars().take(80).collect()
}

/// Bytes as one line for the log: printable ASCII as it is, every other byte escaped (`\r`, `\n`, `\t`, `\\`,
/// `\xNN`). Bytes beyond ASCII are escaped one by one even when they happen to form UTF-8, because the log is there to
/// show exactly what went over the wire, and binary data often looks like text by chance.
fn escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        match byte {
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b' '..=b'~' => out.push(byte as char),
            _ => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out
}

/// Bytes received, for the model: text with its line breaks (a `\r\n` read as a line break), and anything else that
/// isn't printable written as an escape.
fn show(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        let mut chars = chunk.valid().chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\n' | '\t' => out.push(c),
                '\r' if chars.peek() == Some(&'\n') => {}
                '\r' => out.push_str("\\r"),
                c if c.is_control() => {
                    let mut b = [0u8; 4];
                    for byte in c.encode_utf8(&mut b).bytes() {
                        out.push_str(&format!("\\x{byte:02x}"));
                    }
                }
                c => out.push(c),
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out
}

/// Bytes as hex, 16 to a line.
fn hex_dump(bytes: &[u8]) -> String {
    bytes
        .chunks(16)
        .map(|line| line.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Hex text ("48 65 6c", "48656c", "0x48,0x65") as bytes.
fn parse_hex(text: &str) -> Result<Vec<u8>, String> {
    let digits: String = text
        .split(|c: char| c.is_whitespace() || c == ',' || c == ':')
        .map(|part| {
            part.strip_prefix("0x")
                .or_else(|| part.strip_prefix("0X"))
                .unwrap_or(part)
        })
        .collect();
    if !digits.len().is_multiple_of(2) {
        return Err("The hex data has an odd number of digits; give two digits for each byte, like \"0d 0a\".".into());
    }
    (0..digits.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&digits[i..i + 2], 16).map_err(|_| {
                format!(
                    "{:?} isn't hex; give two hex digits for each byte, like \"0d 0a\".",
                    &digits[i..i + 2]
                )
            })
        })
        .collect()
}

/// Days since 1970-01-01 as a calendar date (Howard Hinnant's `civil_from_days`).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The time in UTC: date, hours, minutes, seconds and milliseconds.
fn utc(t: SystemTime) -> (i64, u32, u32, u64, u64, u64, u32) {
    let since = t.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (y, mo, d) = civil((secs / 86_400) as i64);
    let rem = secs % 86_400;
    (y, mo, d, rem / 3600, rem % 3600 / 60, rem % 60, since.subsec_millis())
}

/// "2026-12-20T10:04:05.123Z", for log lines.
fn log_stamp(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, ms) = utc(t);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

/// "20261220-100405", for file names.
fn file_stamp(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s, _) = utc(t);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// `serial`: list, open, send to, read from and close serial ports.
pub struct SerialTool(pub Arc<Serial>);

impl Tool for SerialTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "serial".into(),
            description: "List, open, send to, read from or close a serial port (ports stay open between calls; every \
                          byte is logged). send with wait_ms also reads the reply."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["list", "open", "send", "read", "close"]},
                    "port": {"type": "string", "description": "Such as /dev/ttyUSB0."},
                    "baud": {"type": "integer", "description": "Default 115200."},
                    "data": {"type": "string", "description": "What to send."},
                    "hex": {"type": "boolean", "description": "data is hex bytes, and received bytes are shown as hex."},
                    "newline": {"type": "string", "enum": ["none", "\n", "\r\n", "\r"], "description": "Appended to data (default none)."},
                    "wait_ms": {"type": "integer", "description": "Milliseconds to wait for data (read: default 1000; send reads only if set)."},
                    "max_bytes": {"type": "integer", "description": "Most bytes to return (default 16384)."}
                },
                "required": ["action"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    /// The port, which is what rules match (`serial(/dev/ttyUSB0)`); for the list action, which opens nothing, the
    /// word `list`, so that a rule `serial(list)` can allow listing alone.
    fn subject(&self, args: &Value) -> Option<String> {
        if args::opt_text(args, "action").is_some_and(|a| a.trim().eq_ignore_ascii_case("list")) {
            return Some("list".into());
        }
        args::opt_text(args, "port").map(port_path)
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let action = match args::text(args, "action") {
                Ok(a) => a.trim().to_lowercase(),
                Err(e) => return e,
            };
            if action == "list" {
                return ToolOutput::ok(self.0.list());
            }
            if !["open", "send", "read", "close"].contains(&action.as_str()) {
                return ToolOutput::err(format!(
                    "There is no action {action:?}; use list, open, send, read or close."
                ));
            }
            let Some(name) = args::opt_text(args, "port").map(port_path) else {
                return ToolOutput::err("Give the port, such as /dev/ttyUSB0 (the list action shows what there is).");
            };
            let baud = match args.get("baud") {
                None | Some(Value::Null) => None,
                Some(_) => match args::opt_u64(args, "baud").and_then(|b| u32::try_from(b).ok()) {
                    Some(b) => Some(b),
                    None => return ToolOutput::err("The baud rate must be a whole number, such as 115200."),
                },
            };
            let hex = args::opt_bool(args, "hex").unwrap_or(false);
            match action.as_str() {
                "close" => ToolOutput::ok(self.0.close(&name)),
                "open" => match self.0.open(&name, baud.unwrap_or(DEFAULT_BAUD)) {
                    Ok((_, said)) => ToolOutput::ok(said),
                    Err(e) => ToolOutput::err(e),
                },
                "send" => {
                    let data = match args::text(args, "data") {
                        Ok(d) => d,
                        Err(e) => return e,
                    };
                    let mut bytes = if hex {
                        match parse_hex(data) {
                            Ok(b) => b,
                            Err(e) => return ToolOutput::err(e),
                        }
                    } else {
                        data.as_bytes().to_vec()
                    };
                    match args::opt_text(args, "newline").unwrap_or("none") {
                        "none" | "" => {}
                        "\n" | "\\n" | "lf" => bytes.push(b'\n'),
                        "\r\n" | "\\r\\n" | "crlf" => bytes.extend_from_slice(b"\r\n"),
                        "\r" | "\\r" | "cr" => bytes.push(b'\r'),
                        other => {
                            return ToolOutput::err(format!(
                                "The newline {other:?} isn't one of none, \"\\n\", \"\\r\\n\" or \"\\r\"."
                            ));
                        }
                    }
                    if bytes.is_empty() {
                        return ToolOutput::err("There is nothing to send.");
                    }
                    let (port, opened) = match self.0.port(&name, baud) {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let mut text = opened.map(|o| format!("{o}\n")).unwrap_or_default();
                    let sent = match send(port.clone(), bytes).await {
                        Ok(n) => n,
                        Err(e) => return ToolOutput::err(format!("{text}{e}")),
                    };
                    text.push_str(&format!("Sent {sent} bytes."));
                    let wait = args::opt_u64(args, "wait_ms").unwrap_or(0);
                    if wait == 0 {
                        return ToolOutput::ok(text);
                    }
                    read_and_show(port, wait, args, hex, text).await
                }
                _ => {
                    let (port, opened) = match self.0.port(&name, baud) {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let text = opened.map(|o| format!("{o}\n")).unwrap_or_default();
                    let wait = args::opt_u64(args, "wait_ms").unwrap_or(DEFAULT_WAIT_MS);
                    read_and_show(port, wait, args, hex, text).await
                }
            }
        })
    }
}

async fn send(port: Arc<Port>, bytes: Vec<u8>) -> Result<usize, String> {
    tokio::task::spawn_blocking(move || {
        let device = port.device.lock().unwrap_or_else(|e| e.into_inner());
        let result = device.write_all(&bytes, SEND_LIMIT);
        let sent = match &result {
            Ok(n) | Err((n, _)) => *n,
        };
        port.logged('>', &bytes[..sent]);
        result.map_err(|(n, e)| format!("Sent {n} of {} bytes, then: {e}", bytes.len()))
    })
    .await
    .unwrap_or_else(|e| Err(format!("The send stopped unexpectedly: {e}")))
}

async fn read_and_show(port: Arc<Port>, wait_ms: u64, args: &Value, hex: bool, mut text: String) -> ToolOutput {
    let wait = Duration::from_millis(wait_ms.clamp(1, MAX_WAIT_MS));
    let max = args::opt_u64(args, "max_bytes")
        .map(|m| (m as usize).clamp(1, MAX_MAX_BYTES))
        .unwrap_or(DEFAULT_MAX_BYTES);
    let name = port.name.clone();
    let result = tokio::task::spawn_blocking(move || {
        let device = port.device.lock().unwrap_or_else(|e| e.into_inner());
        let result = device.read(wait, IDLE, max);
        let got = match &result {
            Ok(b) | Err((b, _)) => b,
        };
        port.logged('<', got);
        result
    })
    .await
    .unwrap_or_else(|e| Err((Vec::new(), format!("the read stopped unexpectedly: {e}"))));
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let (bytes, error) = match result {
        Ok(b) => (b, None),
        Err((b, e)) => (b, Some(e)),
    };
    if bytes.is_empty() {
        text.push_str(&format!("Nothing received from {name} within {} ms.", wait.as_millis()));
    } else {
        let more = if bytes.len() >= max {
            " (the limit; there may be more waiting)"
        } else {
            ""
        };
        text.push_str(&format!("Received {} bytes{more}:\n", bytes.len()));
        text.push_str(&if hex { hex_dump(&bytes) } else { show(&bytes) });
    }
    match error {
        Some(e) => {
            text.push_str(&format!("\n[{e}]"));
            ToolOutput::err(text)
        }
        None => ToolOutput::ok(text),
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use nix::{
        errno::Errno,
        fcntl::{Flock, FlockArg, OFlag},
        poll::{PollFd, PollFlags, PollTimeout, poll},
        sys::termios::{
            self, BaudRate, ControlFlags, SetArg, SpecialCharacterIndices, cfmakeraw, cfsetspeed, tcgetattr, tcsetattr,
        },
        unistd::{AccessFlags, access},
    };
    use std::{
        fs::File,
        io::{Read, Write},
        os::{
            fd::AsFd,
            unix::fs::{FileTypeExt, OpenOptionsExt},
        },
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    /// An open, configured, locked port.
    pub struct Device {
        file: Flock<File>,
    }

    const GROUP_HINT: &str = "Your user may not be in the group that owns serial ports: on Debian, Ubuntu and Fedora \
                              that is dialout, on Arch uucp (`sudo usermod -aG dialout $USER`, then log in again). \
                              That is for the person to decide.";

    fn speed(baud: u32) -> Option<BaudRate> {
        use BaudRate::*;
        Some(match baud {
            50 => B50,
            75 => B75,
            110 => B110,
            134 => B134,
            150 => B150,
            200 => B200,
            300 => B300,
            600 => B600,
            1200 => B1200,
            1800 => B1800,
            2400 => B2400,
            4800 => B4800,
            9600 => B9600,
            19200 => B19200,
            38400 => B38400,
            57600 => B57600,
            115200 => B115200,
            230400 => B230400,
            460800 => B460800,
            500000 => B500000,
            576000 => B576000,
            921600 => B921600,
            1000000 => B1000000,
            1152000 => B1152000,
            1500000 => B1500000,
            2000000 => B2000000,
            _ => return None,
        })
    }

    /// The speed for `baud`, or why it can't be used.
    pub fn check_speed(baud: u32) -> Result<BaudRate, String> {
        speed(baud).ok_or_else(|| {
            format!(
                "{baud} baud isn't a standard speed. Use one of 9600, 19200, 38400, 57600, 115200, 230400, 460800, \
                 921600, 1000000, 1500000 or 2000000 (or a slower standard one)."
            )
        })
    }

    /// Names of serial ports, each followed by a number: USB adapters, USB modems and boards, the Raspberry Pi's and
    /// the PC's UARTs, Exar and WCH adapters, Bluetooth serial and a USB gadget's serial port.
    const SERIAL_NAMES: [&str; 8] = [
        "ttyUSB",
        "ttyACM",
        "ttyAMA",
        "ttyS",
        "ttyXRUSB",
        "ttyCH343USB",
        "rfcomm",
        "ttyGS",
    ];

    /// Whether a device directly in `/dev`, by its name, is a serial port: never the controlling terminal, a console,
    /// a virtual console or the pseudo-terminal master; otherwise a serial port's name, or a terminal the kernel lists
    /// with hardware behind it (`/sys/class/tty/<name>/device`), which pseudo-terminals and consoles don't have.
    pub(super) fn is_serial_name(name: &str) -> bool {
        let digits_after = |prefix: &str| {
            name.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        };
        if name.is_empty()
            || name.contains('/')
            || ["tty", "console", "ptmx", "ttyprintk"].contains(&name)
            || digits_after("tty")
        {
            return false;
        }
        SERIAL_NAMES.iter().any(|p| digits_after(p)) || Path::new(&format!("/sys/class/tty/{name}/device")).exists()
    }

    /// The real path of the port `name`, once it is known to be a serial device (or, with `any_terminal`, any
    /// character device), without opening it.
    pub fn serial_device(name: &str, any_terminal: bool) -> Result<PathBuf, String> {
        let path = std::fs::canonicalize(name).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => format!("There is no {name}. The list action shows the ports there are."),
            std::io::ErrorKind::PermissionDenied => format!("Not allowed to open {name}. {GROUP_HINT}"),
            _ => format!("Couldn't find {name}: {e}."),
        })?;
        let not_serial = || {
            format!(
                "{name} isn't a serial port. Only serial devices such as /dev/ttyUSB0 or /dev/ttyACM0 are opened, \
                 never a terminal, a console or another kind of device; the list action shows the ports there are."
            )
        };
        let is_char_device = std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_char_device());
        if !is_char_device {
            return Err(not_serial());
        }
        if any_terminal {
            return Ok(path);
        }
        let short = path
            .strip_prefix("/dev")
            .ok()
            .and_then(|p| p.to_str())
            .unwrap_or_default();
        if is_serial_name(short) {
            Ok(path)
        } else {
            Err(not_serial())
        }
    }

    impl Device {
        /// Open the device at `path` (already checked by [`serial_device`]), calling it `name` in messages.
        pub fn open(path: &Path, name: &str, baud: u32) -> Result<Device, String> {
            let rate = check_speed(baud)?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags((OFlag::O_NOCTTY | OFlag::O_NONBLOCK).bits())
                .open(path)
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => {
                        format!("There is no {name}. The list action shows the ports there are.")
                    }
                    std::io::ErrorKind::PermissionDenied => {
                        format!("Not allowed to open {name}. {GROUP_HINT}")
                    }
                    _ if e.raw_os_error() == Some(Errno::EBUSY as i32) => {
                        format!("{name} is busy: another program has it open.")
                    }
                    _ => format!("Couldn't open {name}: {e}."),
                })?;
            let file = Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| {
                if e == Errno::EWOULDBLOCK {
                    format!("{name} is in use: another program (or this session, under another name) has it locked.")
                } else {
                    format!("Couldn't lock {name}: {e}.")
                }
            })?;
            let mut tio = tcgetattr(file.as_fd()).map_err(|e| {
                if e == Errno::ENOTTY {
                    format!("{name} isn't a serial port (it doesn't take terminal settings).")
                } else {
                    format!("Couldn't read {name}'s settings: {e}.")
                }
            })?;
            cfmakeraw(&mut tio);
            tio.control_flags &= !(ControlFlags::CSIZE | ControlFlags::CSTOPB | ControlFlags::PARENB);
            tio.control_flags &= !ControlFlags::CRTSCTS;
            tio.control_flags |= ControlFlags::CS8 | ControlFlags::CLOCAL | ControlFlags::CREAD;
            tio.input_flags &= !(termios::InputFlags::IXON | termios::InputFlags::IXOFF | termios::InputFlags::IXANY);
            tio.control_chars[SpecialCharacterIndices::VMIN as usize] = 0;
            tio.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
            cfsetspeed(&mut tio, rate).map_err(|e| format!("Couldn't set {name} to {baud} baud: {e}."))?;
            tcsetattr(file.as_fd(), SetArg::TCSANOW, &tio)
                .map_err(|e| format!("Couldn't set up {name} ({baud} baud, 8N1): {e}."))?;
            Ok(Device { file })
        }

        /// Wait until the port is ready (`want`), or the time runs out. Ok(false) when it ran out.
        fn ready(&self, want: PollFlags, wait: Duration) -> Result<bool, String> {
            let mut fds = [PollFd::new(self.file.as_fd(), want)];
            let ms = PollTimeout::try_from(wait).unwrap_or(PollTimeout::MAX);
            match poll(&mut fds, ms) {
                Ok(0) => Ok(false),
                Ok(_) => {
                    let got = fds[0].revents().unwrap_or(PollFlags::empty());
                    if got.intersects(want) {
                        Ok(true)
                    } else if got.contains(PollFlags::POLLHUP) {
                        Err("the port hung up (was the device unplugged?); close it and open it again".into())
                    } else if got.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
                        Err("the port reported an error (was the device unplugged?); close it and open it again".into())
                    } else {
                        Ok(false)
                    }
                }
                Err(Errno::EINTR) => Ok(false),
                Err(e) => Err(format!("waiting for the port failed: {e}")),
            }
        }

        /// Write every byte, waiting for the port when its buffer is full. On failure, how many went out.
        pub fn write_all(&self, bytes: &[u8], limit: Duration) -> Result<usize, (usize, String)> {
            let deadline = Instant::now() + limit;
            let mut sent = 0;
            while sent < bytes.len() {
                match (&*self.file).write(&bytes[sent..]) {
                    Ok(0) => return Err((sent, "the port took no more bytes".into())),
                    Ok(n) => sent += n,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return Err((sent, "the port stopped taking bytes (is flow control expected?)".into()));
                        }
                        self.ready(PollFlags::POLLOUT, left.min(Duration::from_millis(200)))
                            .map_err(|e| (sent, e))?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err((sent, format!("writing to the port failed: {e}"))),
                }
            }
            Ok(sent)
        }

        /// Read what arrives: wait up to `wait` for the first bytes, then keep reading until none have come for
        /// `idle`, `wait` has passed, or `max` bytes have come. On failure, what had arrived before it.
        pub fn read(&self, wait: Duration, idle: Duration, max: usize) -> Result<Vec<u8>, (Vec<u8>, String)> {
            let deadline = Instant::now() + wait;
            let mut got = Vec::new();
            let mut buf = vec![0u8; 4096];
            loop {
                // Take whatever is there already.
                loop {
                    if got.len() >= max {
                        return Ok(got);
                    }
                    let room = (max - got.len()).min(buf.len());
                    match (&*self.file).read(&mut buf[..room]) {
                        Ok(0) => break,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) if e.raw_os_error() == Some(Errno::EIO as i32) => {
                            return Err((
                                got,
                                "the port hung up (was the device unplugged?); close it and open it again".into(),
                            ));
                        }
                        Err(e) => return Err((got, format!("reading from the port failed: {e}"))),
                    }
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(got);
                }
                let wait_now = if got.is_empty() { left } else { left.min(idle) };
                match self.ready(PollFlags::POLLIN, wait_now) {
                    Ok(true) => {}
                    Ok(false) if got.is_empty() => {}
                    Ok(false) => return Ok(got),
                    Err(e) => return Err((got, e)),
                }
            }
        }
    }

    /// Whether a legacy `ttyS` port is real hardware: the kernel creates many of them, and reports type 0 (unknown)
    /// for the ones with nothing behind them.
    fn real_uart(name: &str) -> bool {
        match std::fs::read_to_string(format!("/sys/class/tty/{name}/type")) {
            Ok(t) => t.trim() != "0",
            Err(_) => true,
        }
    }

    /// The serial ports there are, without opening any.
    pub fn list() -> String {
        let mut ports = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/dev") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let usb = ["ttyUSB", "ttyACM", "ttyAMA", "rfcomm"]
                    .iter()
                    .any(|p| name.starts_with(p));
                let uart = name.starts_with("ttyS") && name[4..].chars().all(|c| c.is_ascii_digit());
                if usb || (uart && real_uart(&name)) {
                    ports.push(name);
                }
            }
        }
        ports.sort_by_key(|a| natural(a));
        let mut lines = Vec::new();
        for name in &ports {
            let path = format!("/dev/{name}");
            let note = if access(Path::new(&path), AccessFlags::R_OK | AccessFlags::W_OK).is_ok() {
                ""
            } else {
                " (you aren't allowed to open it)"
            };
            lines.push(format!("{path}{note}"));
        }
        let mut by_id = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/dev/serial/by-id") {
            for entry in entries.flatten() {
                let link = entry.path();
                let target = std::fs::canonicalize(&link)
                    .map(|t| t.display().to_string())
                    .unwrap_or_else(|_| "?".into());
                by_id.push(format!("{} -> {target}", link.display()));
            }
        }
        by_id.sort();
        let mut text = if lines.is_empty() {
            "No serial ports found (looked for /dev/ttyUSB*, /dev/ttyACM*, /dev/ttyAMA*, /dev/rfcomm* and /dev/ttyS*)."
                .to_string()
        } else {
            format!("Serial ports:\n{}", lines.join("\n"))
        };
        if !by_id.is_empty() {
            text.push_str(&format!("\nBy device (stable names):\n{}", by_id.join("\n")));
        }
        if lines.iter().any(|l| l.ends_with("open it)")) {
            text.push_str(&format!("\n{GROUP_HINT}"));
        }
        text
    }

    /// "ttyS10" after "ttyS2".
    fn natural(name: &str) -> (String, u64) {
        let digits = name.len() - name.chars().rev().take_while(|c| c.is_ascii_digit()).count();
        (name[..digits].to_string(), name[digits..].parse().unwrap_or(0))
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };

    const NOT_HERE: &str = "Serial ports are only supported on Linux so far.";

    pub struct Device;

    pub fn check_speed(_baud: u32) -> Result<(), String> {
        Err(NOT_HERE.into())
    }

    pub fn serial_device(_name: &str, _any_terminal: bool) -> Result<PathBuf, String> {
        Err(NOT_HERE.into())
    }

    impl Device {
        pub fn open(_path: &Path, _name: &str, _baud: u32) -> Result<Device, String> {
            Err(NOT_HERE.into())
        }
        pub fn write_all(&self, _bytes: &[u8], _limit: Duration) -> Result<usize, (usize, String)> {
            Err((0, NOT_HERE.into()))
        }
        pub fn read(&self, _wait: Duration, _idle: Duration, _max: usize) -> Result<Vec<u8>, (Vec<u8>, String)> {
            Err((Vec::new(), NOT_HERE.into()))
        }
    }

    pub fn list() -> String {
        NOT_HERE.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_for_the_log() {
        assert_eq!(escape(b"ok\r\n"), "ok\\r\\n");
        assert_eq!(escape(b"a\x00\xffb\\"), "a\\x00\\xffb\\\\");
        assert_eq!(escape("hé".as_bytes()), "h\\xc3\\xa9");
        assert_eq!(escape(&[0xde, 0xad]), "\\xde\\xad");
    }

    #[test]
    fn shows_text_with_line_breaks() {
        assert_eq!(show(b"one\r\ntwo\r\x07"), "one\ntwo\\r\\x07");
        assert_eq!(show(b"\xfe"), "\\xfe");
    }

    #[test]
    fn parses_hex_in_several_spellings() {
        assert_eq!(parse_hex("48 65 6c").unwrap(), b"Hel");
        assert_eq!(parse_hex("48656C").unwrap(), b"Hel");
        assert_eq!(parse_hex("0x0d,0x0a").unwrap(), b"\r\n");
        assert!(parse_hex("123").is_err());
        assert!(parse_hex("zz").is_err());
    }

    #[test]
    fn dates_are_right() {
        assert_eq!(civil(0), (1970, 1, 1));
        // 2026-12-20 is day 20807 since the epoch.
        assert_eq!(civil(20_807), (2026, 12, 20));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_serial_devices_count() {
        for name in [
            "ttyUSB0",
            "ttyACM12",
            "ttyAMA0",
            "ttyS3",
            "ttyXRUSB0",
            "ttyCH343USB1",
            "rfcomm0",
            "ttyGS0",
        ] {
            assert!(imp::is_serial_name(name), "{name}");
        }
        for name in [
            "tty",
            "tty0",
            "tty7",
            "console",
            "ptmx",
            "ttyprintk",
            "pts/3",
            "watchdog",
            "watchdog0",
            "null",
            "",
            "ttyUSB",
            "ttyUSBx",
        ] {
            assert!(!imp::is_serial_name(name), "{name}");
        }
    }

    #[test]
    fn listing_has_its_own_subject() {
        let tool = SerialTool(Arc::new(Serial::new(Some(std::env::temp_dir()))));
        assert_eq!(tool.subject(&json!({"action": "list"})).as_deref(), Some("list"));
        assert_eq!(
            tool.subject(&json!({"action": " List ", "port": "ttyUSB0"})).as_deref(),
            Some("list")
        );
        assert_eq!(
            tool.subject(&json!({"action": "open", "port": "ttyUSB0"})).as_deref(),
            Some("/dev/ttyUSB0")
        );
    }

    #[test]
    fn port_names() {
        assert_eq!(port_path("ttyUSB0"), "/dev/ttyUSB0");
        assert_eq!(port_file_name("/dev/ttyUSB0"), "ttyUSB0");
        assert_eq!(
            port_file_name("/dev/serial/by-id/usb-FTDI_x:y"),
            "serial_by-id_usb-FTDI_x_y"
        );
    }
}
