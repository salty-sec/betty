//! MCP, the Model Context Protocol: tools from other programs for Betty, and Betty's own tools for other programs.
//!
//! - [`client`]: connects to an MCP server, either a program Betty starts and talks to over its standard input and
//!   output, or an address it reaches over HTTP (the "streamable HTTP" transport), and turns each tool the server
//!   offers into a Betty tool named `mcp__<server>__<tool>`.
//! - [`server`]: serves a list of Betty tools over standard input and output, so any MCP client (an editor, another
//!   agent, Shannon) can use them (`betty mcp`).
//!
//! Both speak JSON-RPC 2.0 messages, one per line on stdio, as the MCP specification lays out.

pub mod client;
pub mod server;

pub use client::{Connected, McpClient, McpTool, ServerConfig, connect_all};

/// The MCP protocol version Betty speaks. Servers that speak an older one say so when they answer `initialize`, and
/// Betty goes on in theirs: the parts it uses (listing and calling tools) haven't changed.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
