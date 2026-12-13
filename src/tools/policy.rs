//! Tool classification, backup mutation classification, and approval policy checks.

use serde_json::Value;

/// Canonical read-only tool names + aliases.
pub fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "view_file"
            | "read_file"
            | "list_dir"
            | "list_directory"
            | "find_by_name"
            | "find_file"
            | "grep_search"
            | "search_directory"
            | "command_status"
            | "update_steps"
            | "get_steps"
            | "share_file"
            | "invoke_subagent"
    )
}

pub fn is_file_modify_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "write_to_file"
            | "create_file"
            | "edit_file"
            | "replace_file_content"
            | "delete_file"
            | "remove_file"
            | "patch_file"
    )
}

/// v5.1.4: classify a file-modifying tool call for backup recording.
/// Returns Some(op) for operations that can destroy or replace existing
/// content, None for read-only/unknown tools. `op` is one of
/// "delete" | "create" | "overwrite" | "append" | "edit".
pub fn file_modify_op(name: &str, args: &Value) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    if n == "delete_file" || n == "remove_file" {
        return Some("delete");
    }
    if n == "create_file" || n == "write_to_file" {
        let append = args
            .get("Append")
            .or_else(|| args.get("append"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if append {
            return Some("append");
        }
        let overwrite = args
            .get("Overwrite")
            .or_else(|| args.get("overwrite"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if overwrite {
            return Some("overwrite");
        }
        return Some("create");
    }
    if n == "edit_file" || n == "replace_file_content" {
        return Some("edit");
    }
    // Generic fallbacks for exotic aliases that still mutate files.
    if is_file_modify_tool(name) {
        return Some("edit");
    }
    None
}

pub fn needs_approval(approval_mode: &str, tool_name: &str) -> bool {
    if approval_mode.eq_ignore_ascii_case("yolo") {
        return false;
    }
    let low = tool_name.to_ascii_lowercase();
    if is_file_modify_tool(&low) {
        return true;
    }
    !matches!(
        low.as_str(),
        "view_file"
            | "read_file"
            | "list_dir"
            | "list_directory"
            | "find_by_name"
            | "find_file"
            | "grep_search"
            | "search_directory"
            | "command_status"
            | "update_steps"
            | "get_steps"
            | "share_file"
            | "ask_user"
    )
}
