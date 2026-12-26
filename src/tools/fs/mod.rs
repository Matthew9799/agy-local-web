//! Synchronous workspace filesystem tool handlers and tool execution dispatcher.
//! Split 1:1 into `common`, `read`, `list`, `search`, `edit`, `write`, and
//! `dispatch` (v5.23.0). Each tool handler is independently testable; the
//! main loop calls only the `dispatch` entry points.

pub mod common;
pub mod dispatch;
pub mod edit;
pub mod list;
pub mod read;
pub mod search;
pub mod write;

pub use dispatch::{
    execute_sync_fs_tool, execute_sync_fs_tool_with_turn_scope,
    execute_sync_fs_tool_with_turn_scope_and_cid,
};

pub(super) use edit::edit_file_tool;
pub(super) use list::list_directory_tool_for_conv;
pub(super) use read::read_file_tool_for_conv;
pub(super) use search::{find_file_tool_for_conv, search_directory_tool_for_conv};
pub(super) use write::{create_file_tool, delete_file_tool};
