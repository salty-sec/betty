//! Betty's model clients: how Betty talks to model servers.
//!
//! Betty's core loop (in `betty-core`) knows nothing about HTTP. This crate does the talking, over the three open
//! APIs that model servers speak:
//!
//! - **OpenAI chat completions** (`/v1/chat/completions`), which nearly every local engine serves: llama.cpp's
//!   server, vLLM, Ollama, Strata, Basalt, LM Studio and the rest.
//! - **Anthropic Messages** (`/v1/messages`), served by Anthropic's cloud API and by some local engines (Strata and
//!   llama.cpp's server among them).
//! - **OpenAI Responses** (`/v1/responses`), OpenAI's newer API, served by OpenAI's cloud and by some local engines.
//!
//! Which API to use, where the server is and what the model can do all come from a [`Profile`]: a small TOML file,
//! so a new model or engine needs a file rather than a new build. [`Client`] reads a profile and implements
//! [`betty_core::Model`], so the agent loop can use any of them.
//!
//! [`conformance`] holds the checks that prove an engine speaks its API the way Betty needs: plain and streamed
//! replies, tool calls, cut-off replies, long prompts, and the server's cache being reused.
//!
//! A tour:
//! - [`profile`]: model profiles, and finding them by name.
//! - [`client`]: the client itself, and the HTTP around every call.
//! - [`chat`], [`messages`], [`responses`]: one module per API, each turning Betty's conversation into that API's
//!   request and its streamed reply back into a [`betty_core::Reply`].
//! - [`sse`]: reading server-sent events, the streaming format all three APIs use.
//! - [`pictures`]: how pictures go to each API, and the notes that replace them for a model without vision.
//! - [`text_calls`]: tool calls that a model wrote into its text because the server didn't pick them out, and
//!   thinking written inline between `<think>` tags.
//! - [`conformance`]: the checks.
//! - [`server`]: server care, for profiles with a `[server]` table: starting and stopping the model server,
//!   restarting it after a crash, and holding requests while it comes back.

pub mod chat;
pub mod client;
pub mod conformance;
pub mod messages;
pub mod pictures;
pub mod profile;
pub mod responses;
pub mod server;
mod setup;
pub mod sse;
pub mod text_calls;
pub mod told;

mod collect;
mod progress;

pub use client::{CallOptions, Client, ToolChoice};
pub use profile::{Api, Profile, ProfileError, ToolCallMode};
pub use server::{Notify, ServerConfig, ServerKeeper, ServerStatus};
pub use setup::set_server_commands;
