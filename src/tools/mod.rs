//! Native agent filesystem/command tools, diff computation, step checklists, and persistent shells.

mod ask_user;
mod diff;
pub mod fs;
mod leaked_calls;
mod path;
mod plan_steps;
mod policy;
mod schemas;
mod share_file;
mod shell;

pub use ask_user::{format_ask_user_answer_result, parse_ask_user_args};
pub use diff::{
    build_file_diff_entry, capture_pre_shell_state, collect_post_shell_changes,
    compute_approval_diff, compute_approval_diff_with_policy, read_text_snapshot,
    PreShellFileState, DIFF_SNAPSHOT_MAX_BYTES,
};
pub use fs::{
    execute_sync_fs_tool, execute_sync_fs_tool_with_turn_scope,
    execute_sync_fs_tool_with_turn_scope_and_cid,
};
pub use leaked_calls::{detect_leaked_tool_call, extract_leaked_tool_calls};
pub(crate) use path::extract_raw_path;
pub use path::{
    canonicalize_partial_strict, extract_file_path_from_args, resolve_workspace_path,
    resolve_workspace_path_for_conv, spill_subdir_name,
};
pub use plan_steps::{
    apply_step_operations, auto_start_first_step, auto_start_next_pending_step, finalize_steps,
    format_plan_status, format_plan_sync_reminder, is_complete_step_status, normalize_step_status,
    normalize_steps, parse_step_operations, reconcile_plan, StepOp, StepOpKind,
};
pub use policy::{file_modify_op, is_file_modify_tool, is_read_only_tool, needs_approval};
pub use schemas::builtin_tool_schemas;
pub use share_file::{execute_share_file, sanitize_shared_filename, MAX_SHARED_FILES_PER_TURN};
pub use shell::{
    sh_quote, wrap_host_command, BgCmdState, PersistentTerm, ShellPool, TurnShellScope,
};

/// Truncate `s` to at most `max_chars` Unicode scalar values without splitting UTF-8 sequences.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}
