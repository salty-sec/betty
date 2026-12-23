//! MCP, the Model Context Protocol: tools from other programs for Betty, and Betty's own tools for other programs.
//!
//! - [`client`]: connects to an MCP server, either a program Betty starts and talks to over its standard input and
//!   output, or an address it reaches over HTTP (the "streamable HTTP" transport), and turns each tool the server
//!   offers into a Betty tool named `mcp__<server>__<tool>`.
//! - [`server`]: serves a list of Betty tools over standard input and output, so any MCP client (an editor, another
//!   agent, Shannon) can use them (`betty mcp`).
//! - [`registry`]: looks MCP servers up in a registry, and turns an entry into a [`ServerConfig`].
//!
//! Both speak JSON-RPC 2.0 messages, one per line on stdio, as the MCP specification lays out.

pub mod client;
pub mod registry;
pub mod server;

pub use client::{Connected, McpClient, McpTool, ServerConfig, connect_all};

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// The MCP protocol version Betty speaks, and asks for first.
pub const PROTOCOL_VERSION: &str = "2025-06-18";

/// Every MCP protocol version Betty can go on in, newest first. The parts Betty uses (listing and calling tools,
/// pings, roots and cancellation) are the same in all of them, so a server or client that speaks an older one is
/// served in its own. As a server, Betty answers a version it doesn't know with [`PROTOCOL_VERSION`], as the
/// specification asks; as a client, it notes a server's answer that isn't on this list and goes on as best it can.
pub const SUPPORTED_VERSIONS: &[&str] = &[PROTOCOL_VERSION, "2025-03-26", "2024-11-05"];

/// The longest message read from the other side, in bytes. A longer one is dropped instead of being held in memory,
/// so a misbehaving program can't make Betty run out of it.
pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;

/// One line read by [`LineReader`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Line {
    /// The line, without its line ending. Bytes that aren't UTF-8 are replaced, so one bad byte never stops reading.
    Text(String),
    /// The line was longer than the limit and was dropped; this many bytes were skipped.
    TooLong(usize),
}

/// Reads lines of at most a set length, replacing bytes that aren't UTF-8 instead of failing on them (as tokio's
/// `lines()` does, which would stop reading for good).
///
/// [`next`](LineReader::next) can be used in `tokio::select!`: the part of a line read so far is kept here, not in
/// the future, so nothing is lost when another branch wins.
pub(crate) struct LineReader<R> {
    inner: R,
    buf: Vec<u8>,
    /// How many bytes of the current line were skipped because it was too long; 0 while it still fits.
    dropped: usize,
    max: usize,
}

impl<R: AsyncBufRead + Unpin> LineReader<R> {
    pub(crate) fn new(inner: R, max: usize) -> Self {
        LineReader {
            inner,
            buf: Vec::new(),
            dropped: 0,
            max,
        }
    }

    /// The next line, or None at the end of the input. An error is a real failure to read, never bad text.
    pub(crate) async fn next(&mut self) -> std::io::Result<Option<Line>> {
        loop {
            let LineReader {
                inner,
                buf,
                dropped,
                max,
            } = self;
            // fill_buf is the only point where this waits, and it reads nothing when cancelled.
            let chunk = inner.fill_buf().await?;
            if chunk.is_empty() {
                if buf.is_empty() && *dropped == 0 {
                    return Ok(None);
                }
                return Ok(Some(self.take()));
            }
            let (n, ends) = match chunk.iter().position(|&b| b == b'\n') {
                Some(i) => (i + 1, true),
                None => (chunk.len(), false),
            };
            // The limit counts the line itself; its line ending may come on top.
            if *dropped == 0 && buf.len() + n <= *max + 2 {
                buf.extend_from_slice(&chunk[..n]);
            } else {
                if *dropped == 0 {
                    *dropped = buf.len();
                    *buf = Vec::new();
                }
                *dropped += n;
            }
            inner.consume(n);
            if ends {
                return Ok(Some(self.take()));
            }
        }
    }

    fn take(&mut self) -> Line {
        if self.dropped > 0 {
            return Line::TooLong(std::mem::take(&mut self.dropped));
        }
        let mut b = std::mem::take(&mut self.buf);
        if b.last() == Some(&b'\n') {
            b.pop();
        }
        if b.last() == Some(&b'\r') {
            b.pop();
        }
        if b.len() > self.max {
            return Line::TooLong(b.len());
        }
        Line::Text(String::from_utf8_lossy(&b).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lines_survive_bad_bytes_and_long_lines_are_dropped() {
        let input: &[u8] = b"one\n\xff\xfe two\r\n0123456789abc\nthree\nlast";
        let mut r = LineReader::new(input, 10);
        assert_eq!(r.next().await.unwrap(), Some(Line::Text("one".into())));
        assert_eq!(r.next().await.unwrap(), Some(Line::Text("\u{fffd}\u{fffd} two".into())));
        assert_eq!(r.next().await.unwrap(), Some(Line::TooLong(14)));
        assert_eq!(r.next().await.unwrap(), Some(Line::Text("three".into())));
        assert_eq!(r.next().await.unwrap(), Some(Line::Text("last".into())));
        assert_eq!(r.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_long_line_split_over_many_reads_is_dropped_whole() {
        // A tiny buffer makes the reader see the line a few bytes at a time.
        let input: &[u8] = b"abcdefghijklmnopqrstuvwxyz\nok\n";
        let mut r = LineReader::new(tokio::io::BufReader::with_capacity(3, input), 5);
        assert_eq!(r.next().await.unwrap(), Some(Line::TooLong(27)));
        assert_eq!(r.next().await.unwrap(), Some(Line::Text("ok".into())));
        assert_eq!(r.next().await.unwrap(), None);
    }
}
