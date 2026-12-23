//! Talking to the browser: commands out, answers and events back.
//!
//! The two kinds of browser speak different protocols over different channels, but both exchange JSON messages the same
//! way: a command carries an `id`, its answer carries the same `id`, and an event carries a `method` and no `id`.
//!
//! - A **Chromium-family** browser speaks the DevTools protocol over two pipes. Started with
//!   `--remote-debugging-pipe`, it reads commands from its file descriptor 3 and writes answers and events to its file
//!   descriptor 4, each message one JSON object followed by a NUL byte. Commands for a tab carry the `sessionId` that
//!   attaching to the tab returned, and so do the tab's events.
//! - **Firefox** speaks WebDriver BiDi over a WebSocket (`ws.rs`). Commands name the tab (its "browsing context") among
//!   their parameters, and so do events; a frame inside a page is a context of its own, with its page's as its parent.
//!
//! One task reads the channel and hands each answer to the call waiting for it and each event to the tab it belongs to.

use crate::ws;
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

/// Which protocol the browser speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    /// Chromium's: JSON and a NUL byte, on pipes.
    DevTools,
    /// Firefox's: JSON in WebSocket messages.
    BiDi,
}

/// Where events go that belong to no tab the tools opened (a window a page opened by itself).
pub(crate) const STRAY: &str = "";

type Writer = Box<dyn AsyncWrite + Send + Unpin>;
type Answer = Result<Value, String>;

/// A connection to one browser.
pub(crate) struct Conn {
    protocol: Protocol,
    writer: tokio::sync::Mutex<Writer>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
    sessions: Mutex<HashMap<String, mpsc::UnboundedSender<Event>>>,
    /// BiDi: which tab each frame inside a page belongs to.
    frames: Mutex<HashMap<String, String>>,
    closed: AtomicBool,
}

impl Conn {
    /// Start talking: `writer` goes to the browser, `reader` comes from it, and `early` is what was already read from
    /// it. The returned task reads until the browser closes its end; it ends by itself then.
    pub(crate) fn start<R, W>(protocol: Protocol, reader: R, writer: W, early: Vec<u8>) -> (Arc<Conn>, JoinHandle<()>)
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let conn = Arc::new(Conn {
            protocol,
            writer: tokio::sync::Mutex::new(Box::new(writer)),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            frames: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });
        let task = tokio::spawn(read_loop(conn.clone(), reader, early));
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
        self.write(&encode(self.protocol, id, session, method, params)).await?;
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
        let _ = self.write(&encode(self.protocol, id, session, method, params)).await;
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
        match decode(self.protocol, value) {
            Incoming::Answer(id, answer) => {
                let tx = self.pending.lock().ok().and_then(|mut p| p.remove(&id));
                if let Some(tx) = tx {
                    let _ = tx.send(answer);
                }
            }
            Incoming::Event(Some(session), event) => {
                let session = match self.protocol {
                    Protocol::DevTools => session,
                    Protocol::BiDi => self.tab_of(session, &event),
                };
                let tx = self
                    .sessions
                    .lock()
                    .ok()
                    .and_then(|s| s.get(&session).or_else(|| s.get(STRAY)).cloned());
                if let Some(tx) = tx {
                    let _ = tx.send(event);
                }
            }
            Incoming::Event(None, _) | Incoming::Other => {}
        }
    }

    /// The tab an event's context belongs to: the page a frame is in (however deep), or the context itself. Learns
    /// about frames from the events that say they were made and removed.
    fn tab_of(&self, context: String, event: &Event) -> String {
        let Ok(mut frames) = self.frames.lock() else {
            return context;
        };
        if event.method == "browsingContext.contextCreated"
            && let Some(parent) = event.params["parent"].as_str()
        {
            let tab = frames.get(parent).cloned().unwrap_or_else(|| parent.to_string());
            frames.insert(context, tab.clone());
            return tab;
        }
        let tab = frames.get(&context).cloned().unwrap_or_else(|| context.clone());
        if event.method == "browsingContext.contextDestroyed" {
            frames.remove(&context);
        }
        tab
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

/// One command as bytes for the browser: JSON and a NUL, or JSON in a WebSocket message.
pub(crate) fn encode(protocol: Protocol, id: u64, session: Option<&str>, method: &str, params: Value) -> Vec<u8> {
    let mut message = json!({"id": id, "method": method, "params": params});
    if let Some(session) = session {
        message["sessionId"] = Value::String(session.to_string());
    }
    let mut bytes = serde_json::to_vec(&message).unwrap_or_default();
    match protocol {
        Protocol::DevTools => {
            bytes.push(0);
            bytes
        }
        Protocol::BiDi => ws::frame(ws::TEXT, &bytes),
    }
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

pub(crate) fn decode(protocol: Protocol, mut value: Value) -> Incoming {
    if let Some(id) = value.get("id").and_then(Value::as_u64) {
        if protocol == Protocol::BiDi
            && let Some(error) = value["error"].as_str()
        {
            // The kind of error, and what happened: often "Error: " and the name of one of Firefox's own.
            let message = value["message"].as_str().unwrap_or_default();
            let message = message.strip_prefix("Error: ").unwrap_or(message);
            return Incoming::Answer(
                id,
                Err(match (error, message) {
                    (_, "") => error.to_string(),
                    ("unknown error", _) => message.to_string(),
                    _ => format!("{message} ({error})"),
                }),
            );
        }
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
        let session = match protocol {
            Protocol::DevTools => value.get("sessionId"),
            Protocol::BiDi => {
                let params = &value["params"];
                params
                    .get("context")
                    .or_else(|| params.get("source").and_then(|s| s.get("context")))
            }
        };
        let session = session.and_then(Value::as_str).map(str::to_string);
        let event = Event {
            method: method.to_string(),
            params: value.get_mut("params").map(Value::take).unwrap_or(Value::Null),
        };
        return Incoming::Event(session, event);
    }
    Incoming::Other
}

/// Read messages until the browser closes its end, then close the connection.
async fn read_loop<R: AsyncRead + Unpin>(conn: Arc<Conn>, mut reader: R, early: Vec<u8>) {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut messages = Messages::new(conn.protocol);
    let mut open = messages.take(&conn, &early).await;
    while open {
        open = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => false,
            Ok(n) => messages.take(&conn, &chunk[..n]).await,
        };
    }
    conn.close();
}

/// Tells messages apart in the bytes as they arrive.
enum Messages {
    /// Each ends with a NUL. `scanned` bytes have been searched for one.
    Nul {
        bytes: Vec<u8>,
        scanned: usize,
    },
    WebSocket(ws::Frames),
}

impl Messages {
    fn new(protocol: Protocol) -> Messages {
        match protocol {
            Protocol::DevTools => Messages::Nul {
                bytes: Vec::with_capacity(64 * 1024),
                scanned: 0,
            },
            Protocol::BiDi => Messages::WebSocket(ws::Frames::default()),
        }
    }

    /// Take in more bytes and hand on the messages they complete. False when nothing more should be read.
    async fn take(&mut self, conn: &Conn, more: &[u8]) -> bool {
        match self {
            Messages::Nul { bytes, scanned } => {
                bytes.extend_from_slice(more);
                let mut start = 0;
                while let Some(pos) = bytes[*scanned..].iter().position(|b| *b == 0) {
                    let end = *scanned + pos;
                    conn.dispatch(&bytes[start..end]);
                    start = end + 1;
                    *scanned = start;
                }
                bytes.drain(..start);
                *scanned = bytes.len();
                bytes.len() <= MAX_MESSAGE
            }
            Messages::WebSocket(frames) => {
                let Ok(messages) = frames.push(more, MAX_MESSAGE) else {
                    return false;
                };
                for message in messages {
                    match message {
                        ws::Message::Text(text) => conn.dispatch(&text),
                        ws::Message::Ping(bytes) => {
                            let _ = conn.write(&ws::frame(ws::PONG, &bytes)).await;
                        }
                        ws::Message::Close => return false,
                    }
                }
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[test]
    fn commands_are_json_and_a_nul() {
        let bytes = encode(
            Protocol::DevTools,
            7,
            Some("S1"),
            "Page.navigate",
            json!({"url": "http://localhost/"}),
        );
        assert_eq!(*bytes.last().unwrap(), 0);
        let value: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(value["id"], 7);
        assert_eq!(value["method"], "Page.navigate");
        assert_eq!(value["sessionId"], "S1");
        assert_eq!(value["params"]["url"], "http://localhost/");
        let bytes = encode(Protocol::DevTools, 8, None, "Browser.getVersion", json!({}));
        let value: Value = serde_json::from_slice(&bytes[..bytes.len() - 1]).unwrap();
        assert!(value.get("sessionId").is_none());
    }

    #[test]
    fn answers_errors_and_events_are_told_apart() {
        match decode(Protocol::DevTools, json!({"id": 3, "result": {"frameId": "F"}})) {
            Incoming::Answer(3, Ok(v)) => assert_eq!(v["frameId"], "F"),
            other => panic!("{other:?}"),
        }
        match decode(
            Protocol::DevTools,
            json!({"id": 4, "error": {"code": -32000, "message": "No node", "data": "id 9"}}),
        ) {
            Incoming::Answer(4, Err(e)) => assert_eq!(e, "No node (id 9)"),
            other => panic!("{other:?}"),
        }
        match decode(
            Protocol::DevTools,
            json!({"method": "Page.loadEventFired", "params": {"timestamp": 1}, "sessionId": "S"}),
        ) {
            Incoming::Event(Some(s), e) => {
                assert_eq!(s, "S");
                assert_eq!(e.method, "Page.loadEventFired");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            decode(Protocol::DevTools, json!({"hello": 1})),
            Incoming::Other
        ));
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
        let (conn, _task) = Conn::start(Protocol::DevTools, our_read, our_write, Vec::new());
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

    #[test]
    fn firefox_s_answers_errors_and_events_are_told_apart() {
        let decode = |v| decode(Protocol::BiDi, v);
        match decode(json!({"type": "success", "id": 3, "result": {"context": "C"}})) {
            Incoming::Answer(3, Ok(v)) => assert_eq!(v["context"], "C"),
            other => panic!("{other:?}"),
        }
        for (error, message, want) in [
            (
                "unknown error",
                "Error: NS_ERROR_CONNECTION_REFUSED",
                "NS_ERROR_CONNECTION_REFUSED",
            ),
            (
                "no such frame",
                "Browsing context gone",
                "Browsing context gone (no such frame)",
            ),
            ("invalid argument", "", "invalid argument"),
        ] {
            match decode(json!({"type": "error", "id": 4, "error": error, "message": message, "stacktrace": "x"})) {
                Incoming::Answer(4, Err(e)) => assert_eq!(e, want),
                other => panic!("{other:?}"),
            }
        }
        for params in [
            json!({"context": "C", "url": "u"}),
            json!({"source": {"realm": "r", "context": "C"}}),
        ] {
            match decode(json!({"type": "event", "method": "x.y", "params": params})) {
                Incoming::Event(Some(c), e) => assert_eq!((c.as_str(), e.method.as_str()), ("C", "x.y")),
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn events_from_a_frame_reach_its_page_and_strays_have_a_place() {
        let (ours, theirs) = tokio::io::duplex(4096);
        let (our_read, our_write) = tokio::io::split(ours);
        let event = |method: &str, params: Value| {
            let text = json!({"type": "event", "method": method, "params": params}).to_string();
            ws::frame(ws::TEXT, text.as_bytes())
        };
        let (conn, _task) = Conn::start(Protocol::BiDi, our_read, our_write, Vec::new());
        let (tx, mut tab) = mpsc::unbounded_channel();
        conn.route("tab", tx);
        let (tx, mut stray) = mpsc::unbounded_channel();
        conn.route(STRAY, tx);
        let (mut their_read, mut their_write) = tokio::io::split(theirs);
        for bytes in [
            event(
                "browsingContext.contextCreated",
                json!({"context": "a", "parent": "tab"}),
            ),
            event("browsingContext.contextCreated", json!({"context": "b", "parent": "a"})),
            event("log.entryAdded", json!({"source": {"context": "b"}, "text": "deep"})),
            event(
                "browsingContext.contextDestroyed",
                json!({"context": "b", "parent": "a"}),
            ),
            event("x.after", json!({"context": "b"})),
            ws::frame(0x9, b"ping"),
        ] {
            their_write.write_all(&bytes).await.unwrap();
        }
        let mut got = Vec::new();
        for _ in 0..4 {
            got.push(tab.recv().await.unwrap().method);
        }
        assert_eq!(got[2], "log.entryAdded");
        assert_eq!(stray.recv().await.unwrap().method, "x.after");
        // The ping was answered, with the same bytes.
        let mut answer = [0u8; 10];
        their_read.read_exact(&mut answer).await.unwrap();
        assert_eq!(answer[0] & 0x0F, ws::PONG);
        assert!(!conn.is_closed());
    }

    #[tokio::test]
    async fn a_closed_pipe_fails_waiting_calls() {
        let (ours, theirs) = tokio::io::duplex(1024);
        let (our_read, our_write) = tokio::io::split(ours);
        let (conn, task) = Conn::start(Protocol::DevTools, our_read, our_write, Vec::new());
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
