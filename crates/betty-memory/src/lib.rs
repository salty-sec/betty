//! Betty's notebook and memory.
//!
//! - [`notebook`]: the `notebook` tool, the model's short working notes for one conversation, kept word for word
//!   through compaction (through the core's [`betty_core::Hooks::keep_through_compaction`]).
//! - [`memory`]: the `memory` tool, lasting notes across sessions, in two scopes (the user's, for every project,
//!   and the project's), kept as plain Markdown files the person can read and edit, with an index the model reads
//!   at the start of each session.
//! - [`secrets`]: the guard that keeps passwords and keys out of lasting notes.
//!
//! Neither tool changes anything outside Betty's own notes, so neither asks first; both are
//! [`betty_core::ToolKind::Talk`], which no permission mode blocks. `docs/memory.md` explains both for people.

pub mod memory;
pub mod notebook;
pub mod secrets;

pub use memory::{Entry, Memory, MemoryTool, Scope};
pub use notebook::{Notebook, NotebookTool};
