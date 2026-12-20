//! Server-sent events: the streaming format of all three APIs.
//!
//! A stream is lines of text, each ended by a line feed, a carriage return, or both (CRLF), as the SSE standard
//! allows. `event: name` names the next event, `data: ...` lines carry its body (several `data` lines join with
//! newlines), a line starting with `:` is a comment that keeps the connection alive, and a blank line ends the event.
//! Bytes arrive in arbitrary pieces, so a piece can end in the middle of a line or even in the middle of a UTF-8
//! character; [`SseParser`] keeps the unfinished part until the rest arrives, up to [`MAX_PENDING`] bytes.

/// The most an unfinished event may hold (its unfinished line and the data lines before it). A server that never
/// ends a line or an event would otherwise fill the memory.
pub const MAX_PENDING: usize = 64 * 1024 * 1024;

/// One event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// The `event:` name, or empty when the server gave none (as in chat completions).
    pub event: String,
    pub data: String,
}

/// Turns bytes into events as they arrive.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: String,
    has_data: bool,
    /// The last line ended with a carriage return, so a line feed that comes first in the next piece belongs to it.
    after_cr: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next bytes and get back every event they finished. Fails when the unfinished event grows past
    /// [`MAX_PENDING`]: the stream is broken, so it shouldn't be read any further.
    pub fn try_push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, String> {
        match self.feed(bytes) {
            (out, None) => Ok(out),
            (_, Some(e)) => Err(e),
        }
    }

    /// [`try_push`](SseParser::try_push) for callers that would rather not handle the error: an event that grows
    /// past [`MAX_PENDING`] is thrown away (so memory stays bounded), and the events finished before it are still
    /// returned.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.feed(bytes).0
    }

    /// The events `bytes` finished, and an error when the unfinished event is now too big (it is then dropped).
    fn feed(&mut self, bytes: &[u8]) -> (Vec<SseEvent>, Option<String>) {
        let mut bytes = bytes;
        if self.after_cr && !bytes.is_empty() {
            if bytes[0] == b'\n' {
                bytes = &bytes[1..];
            }
            self.after_cr = false;
        }
        // What was kept from before holds no line ending (each one found was used), so only the new bytes are
        // searched; searching it all again would make a long line slow to arrive in many pieces.
        let mut from = self.buf.len();
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = self.buf[from..].iter().position(|&b| b == b'\n' || b == b'\r') {
            let end = from + pos;
            let line = String::from_utf8_lossy(&self.buf[start..end]).into_owned();
            start = end + 1;
            if self.buf[end] == b'\r' {
                match self.buf.get(start) {
                    Some(b'\n') => start += 1,
                    Some(_) => {}
                    // The piece ended on the carriage return: a line feed may still be on its way.
                    None => self.after_cr = true,
                }
            }
            from = start;
            self.line(&line, &mut out);
        }
        self.buf.drain(..start);
        if self.buf.len() + self.data.len() > MAX_PENDING {
            self.buf = Vec::new();
            self.data = String::new();
            self.has_data = false;
            self.event.clear();
            let e = format!(
                "the server sent more than {} MB without finishing an event, which no real reply does",
                MAX_PENDING / (1024 * 1024)
            );
            return (out, Some(e));
        }
        (out, None)
    }

    /// The stream ended: hand over an event that was finished except for its blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            let line = String::from_utf8_lossy(&rest).into_owned();
            let mut out = Vec::new();
            self.line(&line, &mut out);
            if let Some(e) = out.pop() {
                return Some(e);
            }
        }
        self.dispatch()
    }

    fn line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if let Some(e) = self.dispatch() {
                out.push(e);
            }
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            _ => {}
        }
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let event = std::mem::take(&mut self.event);
        if !self.has_data {
            return None;
        }
        self.has_data = false;
        Some(SseEvent {
            event,
            data: std::mem::take(&mut self.data),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(pieces: &[&[u8]]) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        for piece in pieces {
            out.extend(p.push(piece));
        }
        out.extend(p.finish());
        out
    }

    #[test]
    fn events_split_across_pieces_come_out_whole() {
        let out = all(&[b"data: {\"a\"", b":1}\n", b"\ndata: [DONE]\n\n"]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].data, "{\"a\":1}");
        assert_eq!(out[1].data, "[DONE]");
    }

    #[test]
    fn named_events_comments_and_crlf() {
        let out = all(&[b": keep-alive\r\n\r\nevent: message_start\r\ndata: {}\r\n\r\n"]);
        assert_eq!(
            out,
            vec![SseEvent {
                event: "message_start".into(),
                data: "{}".into()
            }]
        );
    }

    #[test]
    fn a_character_split_between_pieces_survives() {
        let text = "data: caf\u{e9} \u{1F600}\n\n".as_bytes();
        let (a, b) = text.split_at(10);
        let out = all(&[a, b]);
        assert_eq!(out[0].data, "caf\u{e9} \u{1F600}");
    }

    #[test]
    fn lines_may_end_with_a_bare_carriage_return_even_across_pieces() {
        let out = all(&[b"event: a\rdata: one\r\r", b"data: two\r", b"\ndata: three\r\n\r\n"]);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0],
            SseEvent {
                event: "a".into(),
                data: "one".into()
            }
        );
        // The CR at the end of one piece and the LF at the start of the next are one line ending, not two.
        assert_eq!(out[1].data, "two\nthree");
    }

    #[test]
    fn an_event_that_never_ends_is_refused_once_too_big() {
        let mut p = SseParser::new();
        assert!(p.try_push(b"data: ok\n\n").unwrap().len() == 1);
        let big = vec![b'x'; 1024 * 1024];
        assert!(p.try_push(b"data: ").is_ok());
        let mut failed = false;
        for _ in 0..(MAX_PENDING / big.len() + 2) {
            if p.try_push(&big).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed, "a line with no end must not grow without bound");
        assert!(p.buf.capacity() < MAX_PENDING, "the buffer was let go");
        // Many data lines with no blank line to end the event count too, and push keeps memory bounded quietly.
        let mut q = SseParser::new();
        let line = [b"data: ".as_slice(), &big, b"\n"].concat();
        for _ in 0..(MAX_PENDING / big.len() + 2) {
            assert!(q.push(&line).is_empty());
        }
        assert!(q.data.len() <= MAX_PENDING);
    }

    #[test]
    fn several_data_lines_join_and_a_last_event_without_a_blank_line_is_kept() {
        let out = all(&[b"data: one\ndata: two\n\ndata: last"]);
        assert_eq!(out[0].data, "one\ntwo");
        assert_eq!(out[1].data, "last");
    }
}
