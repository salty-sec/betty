//! The DevTools protocol over the browser's two pipes.
//!
//! Started with `--remote-debugging-pipe`, a Chromium-family browser reads commands from its file descriptor 3 and
//! writes answers and events to its file descriptor 4. Each message is one JSON object followed by a NUL byte.
//! Commands carry an `id`, and the answer carries the same `id`; events carry a `method` and no `id`. Commands for a
//! tab carry the `sessionId` that attaching to the tab returned, and so do the tab's events.
//!
//! One task reads the pipe and hands each answer to the call waiting for it and each event to the tab it belongs to.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

/// How long a command may take before the call gives up on it.
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long writing one command may take. The browser reads its pipe promptly, so a write that blocks this long
/// means it has stopped working.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest message accepted from the browser. Screenshots are the largest messages; a full-page one fits well
/// within this.
const MAX_MESSAGE: usize = 128 * 1024 * 1024;

/// An event from the browser.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub method: String,
    pub params: Value,
}

type Writer = Box<dyn AsyncWrite + Send + Unpin>;
type Answer = Result<Value, String>;

/// A connection to one browser.
pub(crate) struct Conn {
    writer: tokio::sync::Mutex<Writer>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
    sessions: Mutex<HashMap<String, mpsc::UnboundedSender<Event>>>,
    closed: AtomicBool,
}

impl Conn {
    /// Start talking over a pipe pair: `writer` goes to the browser's descriptor 3, `reader` comes from its 4. The
    /// returned task reads until the browser closes its end; it ends by itself then.
    pub(crate) fn start<R, W>(reader: R, writer: W) -> (Arc<Conn>, JoinHandle<()>)
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let conn = Arc::new(Conn {
            writer: tokio::sync::Mutex::new(Box::new(writer)),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });
        let task = tokio::spawn(read_loop(conn.clone(), reader));
        (conn, task)
    }

    /// Whether the browser has closed the connection.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Send events for a tab's session to `events`, from now on.
    pub(crate) fn route(&self, session: &str, events: mpsc::UnboundedSender<Event>) {
        if let Ok(mut map) = self.sessions.lock() {
            map.insert(session.to_string(), events);
        }
    }

    /// Stop sending a session's events anywhere.
    pub(crate) fn unroute(&self, session: &str) {
        if let Ok(mut map) = self.sessions.lock() {
            map.remove(session);
        }
    }

    /// Send a command and wait for its answer.
    pub(crate) async fn call(&self, session: Option<&str>, method: &str, params: Value) -> Answer {
        self.call_for(session, method, params, COMMAND_TIMEOUT).await
    }

    /// Send a command and wait up to `timeout` for its answer.
    pub(crate) async fn call_for(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Answer {
        if self.is_closed() {
            return Err(closed_message());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(id, tx);
        }
        // Forget the call if this future is dropped (the tool call was cancelled) or gives up.
        let _forget = Forget { conn: self, id };
        self.write(&encode(id, session, method, params)).await?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(closed_message()),
            Err(_) => Err(format!(
                "The browser didn't answer {method} within {} seconds.",
                timeout.as_secs()
            )),
        }
    }

    /// Send a command without waiting for its answer (used while handling events, which must not wait).
    pub(crate) async fn notify(&self, session: Option<&str>, method: &str, params: Value) {
        if self.is_closed() {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let _ = self.write(&encode(id, session, method, params)).await;
    }

    async fn write(&self, bytes: &[u8]) -> Result<(), String> {
        let mut writer = self.writer.lock().await;
        let write = async {
            writer.write_all(bytes).await?;
            writer.flush().await
        };
        match tokio::time::timeout(WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => {
                self.close();
                Err(closed_message())
            }
            Err(_) => {
                self.close();
                Err("The browser stopped reading commands.".into())
            }
        }
    }

    /// Mark the connection closed and tell every waiting call.
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let waiting: Vec<_> = self.pending.lock().map(|mut p| p.drain().collect()).unwrap_or_default();
        for (_, tx) in waiting {
            let _ = tx.send(Err(closed_message()));
        }
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.clear();
        }
    }

    /// Hand one message from the browser to whoever is waiting for it.
    fn dispatch(&self, message: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(message) else {
            return;
        };
        match decode(value) {
            Incoming::Answer(id, answer) => {
                let tx = self.pending.lock().ok().and_then(|mut p| p.remove(&id));
                if let Some(tx) = tx {
                    let _ = tx.send(answer);
                }
            }
            Incoming::Event(Some(session), event) => {
                let tx = self.sessions.lock().ok().and_then(|s| s.get(&session).cloned());
                if let Some(tx) = tx {
                    let _ = tx.send(event);
                }
            }
            Incoming::Event(None, _) | Incoming::Other => {}
        }
    }
}

/// Removes a call from the waiting list when the call is over, however it ended.
struct Forget<'a> {
    conn: &'a Conn,
    id: u64,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.conn.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

fn closed_message() -> String {
    "The browser has stopped (it closed its connection).".into()
}

/// One command as bytes on the pipe: JSON and a NUL.
pub(crate) fn encode(id: u64, session: Option<&str>, method: &str, params: Value) -> Vec<u8> {
    let mut message = json!({"id": id, "method": method, "params": params});
    if let Some(session) = session {
        message["sessionId"] = Value::String(session.to_string());
    }
    let mut bytes = serde_json::to_vec(&message).unwrap_or_default();
    bytes.push(0);
    bytes
}

/// What a message from the browser is.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// The answer to the command with this id: its result, or the browser's error.
    Answer(u64, Answer),
    /// An event, with the session it belongs to (None for the browser itself).
    Event(Option<String>, Event),
    Other,
}

pub(crate) fn decode(mut value: Value) -> Incoming {
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        if let Some(error) = value.get("error") {
            let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
            let data = error.get("data").and_then(Value::as_str).unwrap_or("");
            let text = if data.is_empty() {
                message.to_string()
            } else {
                format!("{message} ({data})")
            };
            return Incoming::Answer(id, Err(text));
        }
        return Incoming::Answer(id, Ok(value.get_mut("result").map(Value::take).unwrap_or(Value::Null)));
    }
    if let Some(method) = value.get("method").and_then(Value::as_str) {
        let session = value.get("sessionId").and_then(Value::as_str).map(str::to_string);
        let event = Event {
            method: method.to_string(),
            params: value.get_mut("params").map(Value::take).unwrap_or(Value::Null),
        };
        return Incoming::Event(session, event);
    }
    Incoming::Other
}

/// Read NUL-separated messages until the browser closes its end, then close the connection.
async fn read_loop<R: AsyncRead + Unpin>(conn: Arc<Conn>, mut reader: R) {
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut scanned = 0;
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        let mut start = 0;
        while let Some(pos) = buf[scanned..].iter().position(|b| *b == 0) {
            let end = scanned + pos;
            conn.dispatch(&buf[start..end]);
            start = end + 1;
            scanned = start;
        }
        buf.drain(..start);
        scanned = buf.len();
        if buf.len() > MAX_MESSAGE {
            break;
        }
    }
    conn.close();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn commands_are_json_and_a_nul() {
        let bytes = encode(7, Some("S1"), "Page.navigate", json!({"url": "http://localhost/"}));
        assert_eq!(*bytes.last().unwrap(), 0);
        let value: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(value["id"], 7);
        assert_eq!(value["method"], "Page.navigate");
        assert_eq!(value["sessionId"], "S1");
        assert_eq!(value["params"]["url"], "http://localhost/");
        let bytes = encode(8, None, "Browser.getVersion", json!({}));
        let value: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
        assert!(value.get("sessionId").is_none());
    }

    #[test]
    fn answers_errors_and_events_are_told_apart() {
        match decode(json!({"id": 3, "result": {"frameId": "F"}})) {
            Incoming::Answer(3, Ok(v)) => assert_eq!(v["frameId"], "F"),
            other => panic!("{other:?}"),
        }
        match decode(json!({"id": 4, "error": {"code": -32000, "message": "No node", "data": "id 9"}})) {
            Incoming::Answer(4, Err(e)) => assert_eq!(e, "No node (id 9)"),
            other => panic!("{other:?}"),
        }
        match decode(json!({"method": "Page.loadEventFired", "params": {"timestamp": 1}, "sessionId": "S"})) {
            Incoming::Event(Some(s), e) => {
                assert_eq!(s, "S");
                assert_eq!(e.method, "Page.loadEventFired");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(decode(json!({"hello": 1})), Incoming::Other));
    }

    /// A pretend browser on an in-memory pipe: answers each command with its method name, split across writes, and
    /// sends an event for session S before each answer.
    #[tokio::test]
    async fn calls_get_their_answers_and_events_reach_their_session() {
        let (ours, theirs) = tokio::io::duplex(64);
        let (their_read, mut their_write) = tokio::io::split(theirs);
        let (our_read, our_write) = tokio::io::split(ours);
        tokio::spawn(async move {
            let mut lines = BufReader::new(their_read);
            let mut message = Vec::new();
            while lines.read_until(0, &mut message).await.unwrap_or(0) > 0 {
                message.pop();
                let v: Value = serde_json::from_slice(&message).unwrap();
                message.clear();
                let event = json!({"method": "Test.event", "params": {"for": v["method"]}, "sessionId": "S"});
                let answer = json!({"id": v["id"], "result": {"method": v["method"]}});
                let mut out = serde_json::to_vec(&event).unwrap();
                out.push(0);
                out.extend(serde_json::to_vec(&answer).unwrap());
                out.push(0);
                for piece in out.chunks(5) {
                    their_write.write_all(piece).await.unwrap();
                }
            }
        });
        let (conn, _task) = Conn::start(our_read, our_write);
        let (tx, mut rx) = mpsc::unbounded_channel();
        conn.route("S", tx);
        let (a, b) = tokio::join!(
            conn.call(Some("S"), "A.one", json!({})),
            conn.call(None, "B.two", json!({}))
        );
        assert_eq!(a.unwrap()["method"], "A.one");
        assert_eq!(b.unwrap()["method"], "B.two");
        let first = rx.recv().await.unwrap();
        assert_eq!(first.method, "Test.event");
        assert!(conn.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_closed_pipe_fails_waiting_calls() {
        let (ours, theirs) = tokio::io::duplex(1024);
        let (our_read, our_write) = tokio::io::split(ours);
        let (conn, task) = Conn::start(our_read, our_write);
        let call = tokio::spawn({
            let conn = conn.clone();
            async move { conn.call(None, "Never.answered", json!({})).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(theirs);
        let answer = call.await.unwrap();
        assert!(answer.unwrap_err().contains("stopped"));
        task.await.unwrap();
        assert!(conn.is_closed());
        assert!(conn.call(None, "After.close", json!({})).await.is_err());
    }
}
