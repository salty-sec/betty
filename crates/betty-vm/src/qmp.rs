//! A small client for QMP, the QEMU Machine Protocol: JSON messages, one per line, over the VM's control socket.
//!
//! A conversation goes: QEMU sends a greeting, the client says `qmp_capabilities` to leave the greeting mode, then
//! each command gets either `{"return": ...}` or `{"error": {...}}`. QEMU may slip events (`{"event": ...}`) in at any
//! time; they are skipped. Every read has a time limit, so a QEMU that has hung never hangs the caller.
//!
//! QEMU serves one control connection at a time, so each use opens a connection, does its work and closes it.

use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt as _, AsyncWriteExt, BufReader},
    net::UnixStream,
};

/// How long to wait for QEMU to answer an ordinary command.
pub const ANSWER: Duration = Duration::from_secs(10);
/// The longest line QEMU is expected to send; anything longer means the other end isn't QEMU.
const MAX_LINE: usize = 1024 * 1024;

/// A connection to one VM's control socket.
pub struct Qmp {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

/// What went wrong talking to QEMU.
#[derive(Debug)]
pub enum QmpError {
    /// The socket couldn't be reached or broke: QEMU isn't running (or has just stopped).
    Gone(String),
    /// QEMU didn't answer in time.
    Timeout,
    /// QEMU answered with an error (its class and description).
    Refused(String),
    /// The other end said something that isn't QMP.
    Garbled(String),
}

impl std::fmt::Display for QmpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QmpError::Gone(why) => write!(f, "the VM's control socket can't be reached ({why})"),
            QmpError::Timeout => write!(f, "QEMU didn't answer in time"),
            QmpError::Refused(why) => write!(f, "QEMU refused: {why}"),
            QmpError::Garbled(why) => write!(f, "QEMU's answer couldn't be read ({why})"),
        }
    }
}

impl Qmp {
    /// Connect, read the greeting and leave greeting mode.
    pub async fn connect(socket: &Path) -> Result<Qmp, QmpError> {
        let stream = tokio::time::timeout(ANSWER, UnixStream::connect(socket))
            .await
            .map_err(|_| QmpError::Timeout)?
            .map_err(|e| QmpError::Gone(e.to_string()))?;
        let (r, w) = stream.into_split();
        let mut qmp = Qmp {
            reader: BufReader::new(r),
            writer: w,
        };
        let greeting = qmp.read_message(ANSWER).await?;
        if greeting.get("QMP").is_none() {
            return Err(QmpError::Garbled("no greeting".into()));
        }
        qmp.execute("qmp_capabilities", None, ANSWER).await?;
        Ok(qmp)
    }

    /// Run a command and return what it returned, waiting at most `wait` for the answer.
    pub async fn execute(
        &mut self,
        command: &str,
        arguments: Option<Value>,
        wait: Duration,
    ) -> Result<Value, QmpError> {
        let mut msg = json!({ "execute": command });
        if let Some(args) = arguments {
            msg["arguments"] = args;
        }
        let mut line = msg.to_string();
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .map_err(|e| QmpError::Gone(e.to_string()))?;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let reply = self.read_message(left).await?;
            if let Some(ret) = reply.get("return") {
                return Ok(ret.clone());
            }
            if let Some(err) = reply.get("error") {
                let class = err.get("class").and_then(Value::as_str).unwrap_or("Error");
                let desc = err.get("desc").and_then(Value::as_str).unwrap_or("no description");
                return Err(QmpError::Refused(format!("{class}: {desc}")));
            }
            // An event, or something else unasked for: keep reading.
        }
    }

    /// Run a command for the human monitor (for `savevm` and `loadvm`, which have no QMP command of their own in
    /// QEMU 8) and return its printed output. The human monitor reports failure only in that text, so any output is
    /// treated as an error message by the callers that expect silence.
    pub async fn human(&mut self, command_line: &str, wait: Duration) -> Result<String, QmpError> {
        let ret = self
            .execute(
                "human-monitor-command",
                Some(json!({ "command-line": command_line })),
                wait,
            )
            .await?;
        Ok(ret.as_str().unwrap_or_default().to_string())
    }

    /// Wait until QEMU closes the connection (it has exited), at most `wait`. True if it did.
    pub async fn wait_closed(&mut self, wait: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.read_message(left).await {
                Ok(_) => continue,
                Err(QmpError::Gone(_)) => return true,
                Err(QmpError::Timeout) => return false,
                Err(_) => return true,
            }
        }
    }

    async fn read_message(&mut self, wait: Duration) -> Result<Value, QmpError> {
        let mut line = String::new();
        let read = async {
            loop {
                line.clear();
                let n = (&mut self.reader)
                    .take(MAX_LINE as u64)
                    .read_line(&mut line)
                    .await
                    .map_err(|e| QmpError::Gone(e.to_string()))?;
                if n == 0 {
                    return Err(QmpError::Gone("QEMU closed the connection".into()));
                }
                if !line.ends_with('\n') && n >= MAX_LINE {
                    return Err(QmpError::Garbled("a line far too long".into()));
                }
                if line.trim().is_empty() {
                    continue;
                }
                return serde_json::from_str::<Value>(line.trim()).map_err(|e| QmpError::Garbled(e.to_string()));
            }
        };
        tokio::time::timeout(wait, read).await.map_err(|_| QmpError::Timeout)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    /// A stand-in for QEMU's control socket: greets, then answers each line with the next canned reply.
    async fn fake(path: std::path::PathBuf, replies: Vec<&'static str>) -> tokio::task::JoinHandle<Vec<String>> {
        let listener = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            let mut r = BufReader::new(r);
            w.write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n")
                .await
                .unwrap();
            let mut seen = Vec::new();
            for reply in replies {
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                seen.push(line.trim().to_string());
                w.write_all(reply.as_bytes()).await.unwrap();
            }
            // Stay connected, silent, until the client hangs up, as a hung QEMU would.
            let mut rest = String::new();
            while r.read_line(&mut rest).await.unwrap_or(0) > 0 {}
            seen
        })
    }

    fn sock(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("betty-vm-qmp-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("qmp.sock")
    }

    #[tokio::test]
    async fn commands_get_their_returns_and_events_are_skipped() {
        let path = sock("ok");
        let server = fake(
            path.clone(),
            vec![
                "{\"return\": {}}\n",
                "{\"event\": \"NIC_RX_FILTER_CHANGED\", \"data\": {}}\n{\"return\": {\"status\": \"running\"}}\n",
            ],
        )
        .await;
        let mut q = Qmp::connect(&path).await.unwrap();
        let ret = q.execute("query-status", None, ANSWER).await.unwrap();
        assert_eq!(ret["status"], "running");
        drop(q);
        let seen = server.await.unwrap();
        assert_eq!(seen[0], "{\"execute\":\"qmp_capabilities\"}");
        assert_eq!(seen[1], "{\"execute\":\"query-status\"}");
    }

    #[tokio::test]
    async fn errors_carry_their_class_and_description() {
        let path = sock("err");
        let _server = fake(
            path.clone(),
            vec![
                "{\"return\": {}}\n",
                "{\"error\": {\"class\": \"DeviceNotFound\", \"desc\": \"Device 'x' not found\"}}\n",
            ],
        )
        .await;
        let mut q = Qmp::connect(&path).await.unwrap();
        let err = q
            .execute("set_link", Some(json!({"name": "x", "up": false})), ANSWER)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("DeviceNotFound: Device 'x' not found"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_silent_qemu_times_out() {
        let path = sock("silent");
        let _server = fake(path.clone(), vec!["{\"return\": {}}\n"]).await;
        let mut q = Qmp::connect(&path).await.unwrap();
        let err = q
            .execute("query-status", None, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(matches!(err, QmpError::Timeout));
    }

    #[tokio::test]
    async fn a_missing_socket_means_the_vm_is_gone() {
        let path = sock("none");
        assert!(matches!(Qmp::connect(&path).await, Err(QmpError::Gone(_))));
    }

    #[tokio::test]
    async fn human_monitor_output_comes_back_as_text() {
        let path = sock("hmp");
        let _server = fake(
            path.clone(),
            vec![
                "{\"return\": {}}\n",
                "{\"return\": \"Error: Snapshot 'x' does not exist\\r\\n\"}\n",
            ],
        )
        .await;
        let mut q = Qmp::connect(&path).await.unwrap();
        let out = q.human("loadvm x", ANSWER).await.unwrap();
        assert!(out.contains("does not exist"));
    }
}
