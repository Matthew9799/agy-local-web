//! Shared per-turn execution context and small pure classification helpers
//! used by the runner, tool-call dispatcher, and recovery modules.
//! Extracted from runner.rs as part of the v5.6.2 module split — pure move,
//! no behavior changes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::mcp::McpToolSpec;
use crate::tools::PreShellFileState;

use super::live_turn::LiveTurn;

/// v5.6.0: per-turn mutable deferred-tool state shared across the turn loop:
/// - `0`: remaining deferred catalog entries (activated tools are removed)
/// - `1`: activated tool names (idempotence across repeated activations)
/// - `2`: full JSON schemas loaded on demand, appended to each request
pub(super) type DeferredTurnState = (Vec<DeferredToolEntryAlias>, Vec<String>, Vec<Value>);

/// Re-exported so this module's signature does not depend on caller import order.
pub(super) use crate::tools::DeferredToolEntry as DeferredToolEntryAlias;

/// Per-step bookkeeping threaded through tool execution so side channels
/// (background-command maps, plan-step counters, subagent metadata) stay
/// visible to the caller after a tool call completes.
pub(super) struct ToolStepTrack<'a> {
    pub active_bg_cmds: &'a mut HashMap<String, String>,
    pub bg_shell_states: &'a mut HashMap<String, PreShellFileState>,
    pub step_called_update_steps: &'a mut bool,
    pub steps_since_plan_update: &'a mut u32,
    pub tool_err: &'a mut String,
    pub tool_entry_idx: usize,
    pub sub_meta: &'a mut Option<(String, u64, f64)>,
}

/// Everything one turn's tool loop needs to know about the conversation,
/// approval policy, MCP tool surface, and live turn. Built once per turn in
/// `execute_single_turn` and shared immutably by all step processing.
pub(super) struct TurnRunCtx<'a> {
    pub cid: &'a str,
    pub turn: &'a Arc<Mutex<LiveTurn>>,
    pub workspace: String,
    pub approval_mode: String,
    pub review_file_edits: bool,
    pub allow_outside_reads: bool,
    pub read_only: bool,
    pub allow_subagents: bool,
    pub orchestrator_only: bool,
    pub mcp_map: HashMap<String, McpToolSpec>,
    /// v5.6.0: mutable deferred-tool state shared across the whole turn.
    /// Mutex guard so `&mut` catalog updates are visible to every later step's
    /// request build (the tool set is re-derived per step from these fields):
    /// - `0`: remaining deferred catalog entries (activated tools are removed)
    /// - `1`: activated tool names (idempotence across repeated activations)
    /// - `2`: full JSON schemas loaded on demand, appended to each request
    pub deferred_state: Arc<Mutex<DeferredTurnState>>,
    /// Full MCP tool specs for this turn — the source of schemas for
    /// on-demand activation of deferred tools.
    pub mcp_all: Vec<McpToolSpec>,
    pub prompt: &'a str,
    pub assistant_msg_id: String,
    pub subagent_run_id: &'a str,
}

/// Max deferred tools whose schemas `mcp_search` activates per call.
pub(super) const MCP_SEARCH_ACTIVATE_LIMIT: usize = 5;
pub(super) const MAX_TERM_LRU: usize = 256;

/// Classify a tool result string as an error (used to fail the tool entry and
/// record `tool_err` without treating a plain success string as failure).
pub(super) fn is_tool_error_output(out: &str) -> bool {
    out.starts_with("Error:") || out.starts_with("Error ") || out.starts_with("Tool panicked:")
}

/// Plan-card bookkeeping tools never block parallel pre-launch ordering.
pub(super) fn is_plan_bookkeeping_tool(low: &str) -> bool {
    matches!(low, "update_steps" | "get_steps")
}

/// Read-only filesystem/status tools safe to pre-launch in parallel.
pub(super) fn is_parallel_read_fs_tool(low: &str) -> bool {
    matches!(
        low,
        "read_file"
            | "view_file"
            | "list_directory"
            | "list_dir"
            | "find_file"
            | "find_by_name"
            | "search_directory"
            | "grep_search"
            | "command_status"
    )
}

/// Parse the tolerant `invoke_subagent` argument shape (Pascal/camel/snake
/// aliases) into (prompt, role, model, workspace, read_only).
pub(super) fn parse_subagent_call_args(
    args_val: &Value,
    default_ws: &str,
) -> (String, String, String, String, bool) {
    let sub_prompt = args_val["Prompt"]
        .as_str()
        .or_else(|| args_val["prompt"].as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let sub_role = args_val["Role"]
        .as_str()
        .or_else(|| args_val["role"].as_str())
        .unwrap_or("Researcher")
        .to_string();
    let sub_model = args_val["Model"]
        .as_str()
        .or_else(|| args_val["model"].as_str())
        .unwrap_or("")
        .to_string();
    let sub_ws = args_val["Workspace"]
        .as_str()
        .or_else(|| args_val["workspace"].as_str())
        .unwrap_or(default_ws)
        .to_string();
    let sub_ro = args_val["ReadOnly"]
        .as_bool()
        .or_else(|| args_val["read_only"].as_bool())
        .unwrap_or(false);
    (sub_prompt, sub_role, sub_model, sub_ws, sub_ro)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn is_tool_error_output_only_matches_error_prefixes() {
        assert!(is_tool_error_output("Error: nope"));
        assert!(is_tool_error_output("Error something"));
        assert!(is_tool_error_output("Tool panicked: boom"));
        assert!(!is_tool_error_output("Errors are fine here"));
        assert!(!is_tool_error_output(""));
        assert!(!is_tool_error_output("Done."));
    }

    #[test]
    fn plan_bookkeeping_tools_are_recognized() {
        assert!(is_plan_bookkeeping_tool("update_steps"));
        assert!(is_plan_bookkeeping_tool("get_steps"));
        assert!(!is_plan_bookkeeping_tool("run_command"));
    }

    #[test]
    fn parallel_read_fs_tools_exclude_mutators() {
        assert!(is_parallel_read_fs_tool("read_file"));
        assert!(is_parallel_read_fs_tool("grep_search"));
        assert!(is_parallel_read_fs_tool("command_status"));
        assert!(!is_parallel_read_fs_tool("write_to_file"));
        assert!(!is_parallel_read_fs_tool("run_command"));
    }

    #[test]
    fn parse_subagent_call_args_uses_aliases_and_defaults() {
        let args = json!({"prompt": "  audit the repo  ", "role": "Auditor", "read_only": true});
        let (prompt, role, model, ws, ro) = parse_subagent_call_args(&args, "/default/ws");
        assert_eq!(prompt, "audit the repo");
        assert_eq!(role, "Auditor");
        assert_eq!(model, "");
        assert_eq!(ws, "/default/ws");
        assert!(ro);
    }

    #[test]
    fn parse_subagent_call_args_prefers_pascal_case_keys() {
        let args = json!({"Prompt": "p", "Role": "R", "Model": "m1", "Workspace": "/w", "ReadOnly": false, "prompt": "ignored"});
        let (prompt, role, model, ws, ro) = parse_subagent_call_args(&args, "/default/ws");
        assert_eq!(prompt, "p");
        assert_eq!(role, "R");
        assert_eq!(model, "m1");
        assert_eq!(ws, "/w");
        assert!(!ro);
    }

    #[test]
    fn parse_subagent_call_args_defaults_role_and_empty_prompt() {
        let args = json!({});
        let (prompt, role, _model, ws, ro) = parse_subagent_call_args(&args, "/ws");
        assert_eq!(prompt, "");
        assert_eq!(role, "Researcher");
        assert_eq!(ws, "/ws");
        assert!(!ro);
    }
}
