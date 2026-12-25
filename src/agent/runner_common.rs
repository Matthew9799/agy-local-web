//! Shared per-turn execution context and small pure classification helpers
//! used by the runner, tool-call dispatcher, and recovery modules.
//! Extracted from runner.rs as part of the v5.6.2 module split — pure move,
//! no behavior changes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::mcp::McpToolSpec;
use crate::tools::PreShellFileState;

use super::live_turn::LiveTurn;

/// Bounded semaphore guarding synchronous tool `spawn_blocking` tasks so even a
/// burst of parallel subagent/shell/search tools can never exhaust Tokio's
/// blocking thread pool (default 64) and starve PBKDF2 auth, file UI, or sweeps.
pub fn tool_blocking_semaphore() -> &'static tokio::sync::Semaphore {
    static SEM: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    SEM.get_or_init(|| {
        let permits = std::env::var("AGY_MAX_CONCURRENT_BLOCKING_TOOLS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| (1..=256).contains(n))
            .unwrap_or(24);
        tokio::sync::Semaphore::new(permits)
    })
}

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
    pub prompt: &'a str,
    pub assistant_msg_id: String,
    pub subagent_run_id: &'a str,
    pub max_llm_tool_output_chars: usize,
    pub blocked_shell_patterns: Vec<String>,
    pub untrusted_nonce: Option<String>,
}

pub(super) const MAX_TERM_LRU: usize = 256;

/// Classify a tool result string as an error (used to fail the tool entry and
/// record `tool_err` without treating a plain success string as failure).
/// Catches non-zero shell exit codes across foreground (`Command exited with
/// status N.`), persistent (`Exit code: N`), and background (`ExitCode: N`)
/// formats as well as policy/circuit-breaker blocks.
pub(super) fn is_tool_error_output(out: &str) -> bool {
    if out.starts_with("Error:")
        || out.starts_with("Error ")
        || out.starts_with("Tool panicked:")
        || out.starts_with("Circuit breaker:")
        || out.starts_with("Policy block:")
    {
        return true;
    }
    for line in out.lines().take(6) {
        let t = line.trim();
        if let Some(rest) = t
            .strip_prefix("ExitCode:")
            .or_else(|| t.strip_prefix("Exit code:"))
        {
            let code_tok = rest.split_whitespace().next().unwrap_or("");
            if let Ok(code) = code_tok.parse::<i32>() {
                return code != 0;
            }
        }
        if let Some(rest) = t.strip_prefix("Command exited with status ") {
            let code_tok = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_end_matches('.');
            if let Ok(code) = code_tok.parse::<i32>() {
                return code != 0;
            }
        }
    }
    false
}

/// Fast pre-execution schema sanity check for required builtin tool arguments,
/// returning an actionable error string when a required key is missing/empty.
pub(super) fn validate_tool_call_args(fn_name: &str, args: &Value) -> Option<String> {
    let low = fn_name.to_ascii_lowercase();
    let has_any_nonempty_str = |keys: &[&str]| {
        keys.iter().any(|k| {
            args.get(*k)
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        })
    };
    let has_path = crate::tools::extract_raw_path(args).is_some();
    match low.as_str() {
        "read_file" | "view_file" | "delete_file" | "remove_file" => {
            if !has_path {
                return Some(format!(
                    "Error: `{fn_name}` requires a non-empty `path` string argument."
                ));
            }
        }
        "edit_file" | "replace_file_content" | "patch_file" => {
            if !has_path {
                return Some(format!(
                    "Error: `{fn_name}` requires a non-empty `path` string argument."
                ));
            }
            let has_single = (args.get("Target").or_else(|| args.get("target")).is_some()
                && args
                    .get("Replacement")
                    .or_else(|| args.get("replacement"))
                    .is_some())
                || (args
                    .get("TargetContent")
                    .or_else(|| args.get("target_content"))
                    .is_some()
                    && args
                        .get("ReplacementContent")
                        .or_else(|| args.get("replacement_content"))
                        .is_some());
            let has_edits = args
                .get("Edits")
                .or_else(|| args.get("edits"))
                .or_else(|| args.get("ReplacementChunks"))
                .or_else(|| args.get("replacement_chunks"))
                .map(|v| match v {
                    Value::Array(a) => !a.is_empty(),
                    Value::String(s) => !s.trim().is_empty(),
                    _ => false,
                })
                .unwrap_or(false);
            if !has_single && !has_edits {
                return Some(format!(
                    "Error: `{fn_name}` requires either `Target`+`Replacement` or a non-empty `Edits` array."
                ));
            }
        }
        "create_file" | "write_to_file" => {
            if !has_path {
                return Some(format!(
                    "Error: `{fn_name}` requires a non-empty `path` string argument."
                ));
            }
            if args
                .get("Content")
                .or_else(|| args.get("content"))
                .or_else(|| args.get("CodeContent"))
                .is_none()
            {
                return Some(format!(
                    "Error: `{fn_name}` requires a `Content` string argument."
                ));
            }
        }
        "search_directory" | "grep_search" => {
            if !has_any_nonempty_str(&["Query", "query"]) {
                return Some(format!(
                    "Error: `{fn_name}` requires a non-empty `Query` string argument."
                ));
            }
        }
        "find_file" | "find_by_name" => {
            if !has_any_nonempty_str(&["Pattern", "pattern"]) {
                return Some(format!(
                    "Error: `{fn_name}` requires a non-empty `Pattern` string argument."
                ));
            }
        }
        "run_command" => {
            if !has_any_nonempty_str(&["CommandLine", "command", "cmd"]) {
                return Some(
                    "Error: `run_command` requires a non-empty `CommandLine` string argument."
                        .to_string(),
                );
            }
        }
        "command_status" if !has_any_nonempty_str(&["CommandId", "command_id"]) => {
            return Some(
                "Error: `command_status` requires a non-empty `CommandId` string argument."
                    .to_string(),
            );
        }
        _ => {}
    }
    None
}

/// Deterministic `PreToolUse` policy gate (`M19` / ARCBench): enforces
/// unambiguous must-never shell constraints in code rather than relying solely
/// on prompt prose that degrades after compaction.
pub(super) fn check_pre_tool_policy(
    fn_name: &str,
    args: &Value,
    blocked_shell_patterns: &[String],
) -> Option<String> {
    if !fn_name.eq_ignore_ascii_case("run_command") {
        return None;
    }
    let cmd = args
        .get("CommandLine")
        .or_else(|| args.get("command"))
        .or_else(|| args.get("cmd"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if cmd.is_empty() {
        return None;
    }
    let low = cmd.to_ascii_lowercase();
    let allow_tmp_override = low.contains("agy_allow_tmp_build=1")
        || std::env::var("AGY_ALLOW_TMP_BUILD").ok().as_deref() == Some("1");
    if !allow_tmp_override
        && (low.contains("cargo_target_dir=/tmp")
            || low.contains("cargo_target_dir=\"/tmp")
            || low.contains("cargo_target_dir='/tmp")
            || low.contains("--target-dir /tmp")
            || low.contains("--target-dir=/tmp"))
    {
        return Some(
            "Policy block: pointing Cargo builds at /tmp is disabled (tmpfs exhaustion risk). Use a workspace-local target dir on persistent disk, or set AGY_ALLOW_TMP_BUILD=1 if explicitly required."
                .to_string(),
        );
    }
    for pat in blocked_shell_patterns {
        let p = pat.trim();
        if !p.is_empty() && low.contains(&p.to_ascii_lowercase()) {
            return Some(format!(
                "Policy block: command matched configured `blocked_shell_patterns` entry `{p}`."
            ));
        }
    }
    None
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
/// aliases) into (prompt, role, model, workspace, read_only, max_steps).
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

pub(super) fn parse_subagent_max_steps(args_val: &Value) -> Option<u32> {
    args_val
        .get("MaxSteps")
        .or_else(|| args_val.get("max_steps"))
        .and_then(|v| v.as_u64())
        .filter(|&n| n > 0)
        .map(|n| n.min(200) as u32)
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
        assert!(is_tool_error_output("ExitCode: 1\nboom"));
        assert!(is_tool_error_output("output\nExitCode: 127"));
        assert!(!is_tool_error_output("ExitCode: 0\nok"));
        assert!(is_tool_error_output("Command exited with status 1.\nfail"));
        assert!(!is_tool_error_output("Command exited with status 0.\nok"));
        assert!(is_tool_error_output("TerminalID: t1\nExit code: 2\nerr"));
        assert!(!is_tool_error_output("TerminalID: t1\nExit code: 0\nok"));
        assert!(is_tool_error_output("Circuit breaker: blocked"));
        assert!(is_tool_error_output("Policy block: disallowed"));
    }

    #[test]
    fn validate_tool_call_args_catches_missing_required_keys() {
        assert!(validate_tool_call_args("read_file", &json!({})).is_some());
        assert!(validate_tool_call_args("read_file", &json!({"path": "a.rs"})).is_none());
        assert!(
            validate_tool_call_args("read_file", &json!({"AbsolutePath": "/ws/a.rs"})).is_none()
        );
        assert!(validate_tool_call_args("edit_file", &json!({"path": "a.rs"})).is_some());
        assert!(validate_tool_call_args(
            "edit_file",
            &json!({"path": "a.rs", "Target": "x", "Replacement": "y"})
        )
        .is_none());
        assert!(validate_tool_call_args(
            "edit_file",
            &json!({"TargetFile": "a.rs", "TargetContent": "x", "ReplacementContent": "y"})
        )
        .is_none());
        assert!(validate_tool_call_args(
            "create_file",
            &json!({"TargetFile": "a.rs", "CodeContent": "hi"})
        )
        .is_none());
        assert!(validate_tool_call_args("run_command", &json!({"CommandLine": "  "})).is_some());
        assert!(validate_tool_call_args("run_command", &json!({"CommandLine": "ls"})).is_none());
    }

    #[test]
    fn check_pre_tool_policy_blocks_tmp_cargo_and_configured_patterns() {
        assert!(check_pre_tool_policy(
            "run_command",
            &json!({"CommandLine": "CARGO_TARGET_DIR=/tmp/tgt cargo check"}),
            &[]
        )
        .is_some());
        assert!(check_pre_tool_policy(
            "run_command",
            &json!({"CommandLine": "cargo test --target-dir=/tmp/out"}),
            &[]
        )
        .is_some());
        assert!(check_pre_tool_policy(
            "run_command",
            &json!({"CommandLine": "AGY_ALLOW_TMP_BUILD=1 CARGO_TARGET_DIR=/tmp/tgt cargo check"}),
            &[]
        )
        .is_none());
        let blocked = vec!["docker compose up".to_string()];
        assert!(check_pre_tool_policy(
            "run_command",
            &json!({"CommandLine": "docker compose up -d"}),
            &blocked
        )
        .is_some());
        assert!(check_pre_tool_policy(
            "read_file",
            &json!({"path": "docker compose up"}),
            &blocked
        )
        .is_none());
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

    #[tokio::test]
    async fn tool_blocking_semaphore_bounds_tools_without_starving_runtime_blocking_pool() {
        use std::time::{Duration, Instant};

        let sem = tool_blocking_semaphore();
        let total_permits = sem.available_permits();
        assert!(
            (1..=256).contains(&total_permits),
            "unexpected permit count: {total_permits}"
        );
        let mut held = Vec::with_capacity(total_permits);
        for _ in 0..total_permits {
            held.push(sem.acquire().await.expect("acquire permit"));
        }
        assert_eq!(sem.available_permits(), 0);
        let t0 = Instant::now();
        let ui_res = tokio::task::spawn_blocking(|| 42u32).await.expect("join");
        assert_eq!(ui_res, 42);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "independent spawn_blocking starved behind saturated tool permits"
        );
        drop(held);
        assert_eq!(sem.available_permits(), total_permits);
    }
}
