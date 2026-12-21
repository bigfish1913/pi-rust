//! P0 native JSONL RPC building blocks.

pub(crate) mod client_requests;
pub(crate) mod context_files;
pub(crate) mod context_inventory;
pub(crate) mod events;
pub(crate) mod execution;
pub(crate) mod external_tools;
pub(crate) mod file_io;
pub(crate) mod framing;
pub(crate) mod prompt_content;
pub(crate) mod protocol;
pub(crate) mod reclaimed_drafts;
pub(crate) mod ui_bridge;
pub(crate) mod user_shell;
pub(crate) mod writer;

pub(crate) mod message_queries;
pub(crate) mod session_export;
pub(crate) mod session_tools;
pub(crate) mod session_tree;
pub(crate) mod tool_program_queries;

pub(crate) mod live_access;
