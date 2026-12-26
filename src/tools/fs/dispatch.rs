//! Tool-name dispatch for synchronous workspace filesystem tools. Split 1:1 from `fs.rs` (v5.23.0).

use std::path::Path;

use serde_json::Value;

use super::super::shell::ShellPool;
use super::{
    create_file_tool, delete_file_tool, edit_file_tool, find_file_tool_for_conv,
    list_directory_tool_for_conv, read_file_tool_for_conv, search_directory_tool_for_conv,
};

#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    db_dir: Option<&Path>,
) -> (String, Option<String>) {
    execute_sync_fs_tool_inner(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        default_persistent_tid,
        db_dir,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool_with_turn_scope(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    db_dir: Option<&Path>,
    turn_scope: Option<&mut crate::tools::TurnShellScope>,
) -> (String, Option<String>) {
    execute_sync_fs_tool_inner(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        default_persistent_tid,
        db_dir,
        turn_scope,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_sync_fs_tool_with_turn_scope_and_cid(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    db_dir: Option<&Path>,
    turn_scope: Option<&mut crate::tools::TurnShellScope>,
    current_cid: Option<&str>,
) -> (String, Option<String>) {
    execute_sync_fs_tool_inner(
        name,
        args,
        workspace,
        allow_outside_reads,
        read_only,
        shell_pool,
        default_persistent_tid,
        db_dir,
        turn_scope,
        current_cid,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_sync_fs_tool_inner(
    name: &str,
    args: &Value,
    workspace: &str,
    allow_outside_reads: bool,
    read_only: bool,
    shell_pool: &ShellPool,
    default_persistent_tid: Option<&str>,
    db_dir: Option<&Path>,
    turn_scope: Option<&mut crate::tools::TurnShellScope>,
    current_cid: Option<&str>,
) -> (String, Option<String>) {
    let norm = name.to_ascii_lowercase();
    match norm.as_str() {
        "view_file" | "read_file" => (
            read_file_tool_for_conv(args, workspace, allow_outside_reads, db_dir, current_cid),
            None,
        ),
        "list_dir" | "list_directory" => (
            list_directory_tool_for_conv(args, workspace, allow_outside_reads, db_dir, current_cid),
            None,
        ),
        "find_by_name" | "find_file" => (
            find_file_tool_for_conv(args, workspace, allow_outside_reads, db_dir, current_cid),
            None,
        ),
        "grep_search" | "search_directory" => (
            search_directory_tool_for_conv(
                args,
                workspace,
                allow_outside_reads,
                db_dir,
                current_cid,
            ),
            None,
        ),
        "update_steps" => ("Steps updated.".to_string(), None),
        "edit_file" | "replace_file_content" | "patch_file" => {
            if read_only {
                (
                    "Error: read-only mode prevents editing files.".to_string(),
                    None,
                )
            } else {
                (
                    edit_file_tool(args, workspace, allow_outside_reads, db_dir),
                    None,
                )
            }
        }
        "write_to_file" | "create_file" => {
            if read_only {
                (
                    "Error: read-only mode prevents writing files.".to_string(),
                    None,
                )
            } else {
                (
                    create_file_tool(args, workspace, allow_outside_reads, db_dir),
                    None,
                )
            }
        }
        "delete_file" | "remove_file" => {
            if read_only {
                (
                    "Error: read-only mode prevents deleting files.".to_string(),
                    None,
                )
            } else {
                (
                    delete_file_tool(args, workspace, allow_outside_reads, db_dir),
                    None,
                )
            }
        }
        "run_command" => {
            if read_only {
                (
                    "Error: read-only mode disables run_command.".to_string(),
                    None,
                )
            } else {
                shell_pool.run_command_with_turn_scope(
                    args,
                    workspace,
                    default_persistent_tid,
                    turn_scope,
                )
            }
        }
        "command_status" => {
            let scope = turn_scope.as_deref().map(|s| s.owner_scope()).unwrap_or("");
            (shell_pool.command_status_scoped(args, scope), None)
        }
        "send_command_input" => {
            if read_only {
                (
                    "Error: read-only mode disables send_command_input.".to_string(),
                    None,
                )
            } else {
                let scope = turn_scope.as_deref().map(|s| s.owner_scope()).unwrap_or("");
                (shell_pool.send_command_input_scoped(args, scope), None)
            }
        }
        _ => (format!("Unknown tool '{name}'"), None),
    }
}
