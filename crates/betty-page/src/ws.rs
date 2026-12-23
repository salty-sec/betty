//! The little of the WebSocket protocol (RFC 6455) that talking to Firefox takes: the opening request, text messages
//! both ways, and answering pings.
//!
//! Betty is the client and the other end is a browser it started itself, so there is no TLS, no compression and no
//! extension to agree on.

use std::hash::{BuildHasher, Hasher};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The longest answer to the opening request that is read before giving up.
const MAX_ANSWER: usize = 16 * 1024;

pub(crate) const TEXT: u8 = 0x1;
const CONTINUATION: u8 = 0x0;
const CLOSE: u8 = 0x8;
const PING: u8 = 0x9;
pub(crate) const PONG: u8 = 0xA;

/// Ask for a WebSocket on `path`, and wait until the other end agrees. Returns what it had already sent after its
/// answer, which belongs to the first messages.
pub(crate) async fn open<R, W>(reader: &mut R, writer: &mut W, port: u16, path: &str) -> Result<Vec<u8>, String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // The key only shows that the other end speaks WebSocket; it needn't be a secret, or different each time.
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    let failed = |e: std::io::Error| format!("the connection to it failed: {e}");
    writer.write_all(request.as_bytes()).await.map_err(failed)?;
    writer.flush().await.map_err(failed)?;
    let mut got = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = got.split_off(end + 4);
            let head = String::from_utf8_lossy(&got);
            let status = head.lines().next().unwrap_or_default();
            if status.split_whitespace().nth(1) != Some("101") {
                return Err(format!("it refused the connection ({status})"));
            }
            return Ok(rest);
        }
        if got.len() > MAX_ANSWER {
            return Err("its answer couldn't be read".into());
        }
        match reader.read(&mut chunk).await.map_err(failed)? {
            0 => return Err("it closed the connection".into()),
            n => got.extend_from_slice(&chunk[..n]),
        }
    }
}

/// One whole message as bytes to send. A client masks what it sends with four changing bytes, which the protocol
/// asks for so that no one in between mistakes it for something else.
pub(crate) fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut hasher = std::hash::RandomState::new().build_hasher();
    hasher.write_usize(payload.len());
    let mask = (hasher.finish() as u32).to_ne_bytes();
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | opcode); // the whole message in one frame
    match payload.len() {
        n if n < 126 => out.push(0x80 | n as u8),
        n if n <= 0xFFFF => {
            out.push(0x80 | 126);
            out.extend((n as u16).to_be_bytes());
        }
        n => {
            out.push(0x80 | 127);
            out.extend((n as u64).to_be_bytes());
        }
    }
    out.extend(mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

/// What the other end sent.
#[derive(Debug, PartialEq)]
pub(crate) enum Message {
    Text(Vec<u8>),
    /// To be answered with a [`PONG`] with the same bytes in it.
    Ping(Vec<u8>),
    Close,
}

/// Puts messages back together from the bytes as they arrive.
#[derive(Default)]
pub(crate) struct Frames {
    bytes: Vec<u8>,
    /// The frames so far of a message sent in several.
    message: Vec<u8>,
}

impl Frames {
    /// Take in more bytes; returns the messages they complete. An error when a message would be longer than `max`.
    pub(crate) fn push(&mut self, more: &[u8], max: usize) -> Result<Vec<Message>, ()> {
        self.bytes.extend_from_slice(more);
        let mut out = Vec::new();
        let mut at = 0;
        while let Some((head, length)) = header(&self.bytes[at..]) {
            if length > max || self.message.len() + length > max {
                return Err(());
            }
            let Some(payload) = self.bytes.get(at + head.size..at + head.size + length) else {
                break;
            };
            let mut payload = payload.to_vec();
            if let Some(mask) = head.mask {
                payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
            }
            at += head.size + length;
            match head.opcode {
                PING => out.push(Message::Ping(payload)),
                CLOSE => out.push(Message::Close),
                PONG => {}
                // Text, or more of a message begun earlier. (Betty's browser sends no binary messages; one would be
                // passed on and not understood.)
                _ => {
                    if head.opcode != CONTINUATION {
                        self.message.clear();
                    }
                    self.message.append(&mut payload);
                    if head.last {
                        out.push(Message::Text(std::mem::take(&mut self.message)));
                    }
                }
            }
        }
        self.bytes.drain(..at);
        Ok(out)
    }
}

struct Head {
    /// The header's own length.
    size: usize,
    opcode: u8,
    last: bool,
    mask: Option<[u8; 4]>,
}

/// The header at the start of `bytes` and the length of what follows it, once all of the header is there.
fn header(bytes: &[u8]) -> Option<(Head, usize)> {
    let (first, second) = (*bytes.first()?, *bytes.get(1)?);
    let (mut size, length) = match second & 0x7F {
        126 => (4, u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?) as usize),
        127 => {
            let n = u64::from_be_bytes(bytes.get(2..10)?.try_into().ok()?);
            (10, usize::try_from(n).unwrap_or(usize::MAX))
        }
        n => (2, n as usize),
    };
    let mask = if second & 0x80 != 0 {
        let mask: [u8; 4] = bytes.get(size..size + 4)?.try_into().ok()?;
        size += 4;
        Some(mask)
    } else {
        None
    };
    let head = Head {
        size,
        opcode: first & 0x0F,
        last: first & 0x80 != 0,
        mask,
    };
    Some((head, length))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: usize = 1 << 20;

    #[test]
    fn messages_of_every_length_come_back_whole() {
        for n in [0, 1, 125, 126, 127, 65_535, 65_536, 200_000] {
            let text: Vec<u8> = (0..n).map(|i| b'a' + (i % 26) as u8).collect();
            let sent = frame(TEXT, &text);
            let mut frames = Frames::default();
            let mut got = Vec::new();
            for piece in sent.chunks(7_001) {
                got.extend(frames.push(piece, MAX).unwrap());
            }
            assert_eq!(got, [Message::Text(text)], "{n} bytes");
            assert!(frames.bytes.is_empty());
        }
    }

    #[test]
    fn a_message_in_parts_with_a_ping_between_them_is_put_together() {
        // What a server sends has no mask: "Hel" (not the last), a ping, "lo" (the last), and half of a next one.
        let mut bytes = vec![0x01, 3];
        bytes.extend(b"Hel");
        bytes.extend([0x89, 1, b'!', 0x80, 2]);
        bytes.extend(b"lo");
        bytes.extend([0x81, 5, b'n']);
        let mut frames = Frames::default();
        assert_eq!(
            frames.push(&bytes, MAX).unwrap(),
            [Message::Ping(b"!".to_vec()), Message::Text(b"Hello".to_vec())]
        );
        assert_eq!(frames.push(b"ext!", MAX).unwrap(), [Message::Text(b"next!".to_vec())]);
        assert_eq!(frames.push(&[0x88, 0], MAX).unwrap(), [Message::Close]);
    }

    #[test]
    fn a_message_that_is_too_long_is_refused_before_it_arrives() {
        let mut frames = Frames::default();
        let mut head = vec![0x81, 127];
        head.extend((MAX as u64 + 1).to_be_bytes());
        assert!(frames.push(&head, MAX).is_err());
    }

    #[tokio::test]
    async fn the_opening_keeps_what_came_with_the_answer() {
        let (ours, mut theirs) = tokio::io::duplex(4096);
        let (mut read, mut write) = tokio::io::split(ours);
        let server = tokio::spawn(async move {
            let mut asked = vec![0u8; 1024];
            let n = theirs.read(&mut asked).await.unwrap();
            theirs
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n\x81\x02hi")
                .await
                .unwrap();
            String::from_utf8_lossy(&asked[..n]).into_owned()
        });
        let rest = open(&mut read, &mut write, 4321, "/session").await.unwrap();
        assert_eq!(rest, b"\x81\x02hi");
        let asked = server.await.unwrap();
        assert!(asked.starts_with("GET /session HTTP/1.1\r\n") && asked.contains("Host: 127.0.0.1:4321\r\n"));

        let (ours, mut theirs) = tokio::io::duplex(4096);
        let (mut read, mut write) = tokio::io::split(ours);
        theirs.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await.unwrap();
        assert!(open(&mut read, &mut write, 1, "/").await.unwrap_err().contains("400"));
    }
}
