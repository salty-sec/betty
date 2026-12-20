//! Server-sent events: the streaming format of all three APIs.
//!
//! A stream is lines of text. `event: name` names the next event, `data: ...` lines carry its body (several `data`
//! lines join with newlines), a line starting with `:` is a comment that keeps the connection alive, and a blank line
//! ends the event. Bytes arrive in arbitrary pieces, so a piece can end in the middle of a line or even in the middle
//! of a UTF-8 character; [`SseParser`] keeps the unfinished part until the rest arrives.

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
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next bytes and get back every event they finished.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = self.buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + pos;
            let line = String::from_utf8_lossy(&self.buf[start..end]).into_owned();
            start = end + 1;
            self.line(line.strip_suffix('\r').unwrap_or(&line), &mut out);
        }
        self.buf.drain(..start);
        out
    }

    /// The stream ended: hand over an event that was finished except for its blank line.
    pub fn finish(&mut self) -> Option<SseEvent> {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            let line = String::from_utf8_lossy(&rest).into_owned();
            let mut out = Vec::new();
            self.line(line.strip_suffix('\r').unwrap_or(&line), &mut out);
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
    fn several_data_lines_join_and_a_last_event_without_a_blank_line_is_kept() {
        let out = all(&[b"data: one\ndata: two\n\ndata: last"]);
        assert_eq!(out[0].data, "one\ntwo");
        assert_eq!(out[1].data, "last");
    }
}
