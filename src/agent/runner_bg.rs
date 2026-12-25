//! Background shell-command tracking for the turn loop: which background
//! commands are still active, waiting for their completion notices, and
//! reconciling their file-change snapshots once they finish.
//! Extracted from runner.rs (v5.6.2 module split) — behavior identical.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use crate::tools::{collect_post_shell_changes, truncate_chars, PreShellFileState};
use crate::util::lock_unpoison;

use super::live_turn::LiveTurn;
use super::AgentManager;

impl AgentManager {
    /// Track background commands started by `run_command` and their pre-shell
    /// snapshots: register newly-detached commands (unless an explicit daemon
    /// marker means the user does not expect a completion notice) and collect
    /// post-exec file changes for finished foreground commands.
    pub(super) async fn handle_shell_tool_post_exec(
        &self,
        ctx: &super::runner_common::TurnRunCtx<'_>,
        fn_name: &str,
        args_val: &serde_json::Value,
        out: &str,
        pre_shell: Option<PreShellFileState>,
        bg: (
            &mut HashMap<String, String>,
            &mut HashMap<String, PreShellFileState>,
        ),
    ) {
        let (active_bg_cmds, bg_shell_states) = bg;
        if fn_name.eq_ignore_ascii_case("run_command") {
            if let Some(id_rest) =
                out.strip_prefix("Command still running in background (CommandId: ")
            {
                if let Some(end_paren) = id_rest.find(')') {
                    let bg_id = id_rest[..end_paren].trim().to_string();
                    let cmd_str = args_val["CommandLine"]
                        .as_str()
                        .or_else(|| args_val["command"].as_str())
                        .unwrap_or("")
                        .trim();
                    let is_explicit_daemon = cmd_str.ends_with('&')
                        || cmd_str.contains("nohup ")
                        || cmd_str.contains("setsid ");
                    if !bg_id.is_empty() {
                        if !is_explicit_daemon {
                            active_bg_cmds.insert(bg_id.clone(), cmd_str.to_string());
                        }
                        if let Some(pre) = pre_shell {
                            bg_shell_states.insert(bg_id, pre);
                        }
                    }
                    return;
                }
            }
            if let Some(pre) = pre_shell {
                let changed = tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                    .await
                    .unwrap_or_default();
                self.record_changed_paths_into_turn(ctx.turn, &ctx.workspace, changed)
                    .await;
            }
        } else if matches!(
            fn_name.to_ascii_lowercase().as_str(),
            "command_status" | "send_command_input"
        ) {
            if let Some(cmd_id) = args_val["CommandId"]
                .as_str()
                .or_else(|| args_val["command_id"].as_str())
                .map(str::trim)
            {
                let terminated = fn_name.eq_ignore_ascii_case("send_command_input")
                    && args_val["Terminate"].as_bool().unwrap_or(false);
                if terminated
                    || self
                        .shell_pool
                        .bg_status_snapshot(cmd_id)
                        .map(|(done, _, _)| done)
                        .unwrap_or(true)
                {
                    active_bg_cmds.remove(cmd_id);
                    if let Some(pre) = bg_shell_states.remove(cmd_id) {
                        let changed =
                            tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                                .await
                                .unwrap_or_default();
                        self.record_changed_paths_into_turn(ctx.turn, &ctx.workspace, changed)
                            .await;
                    }
                }
            }
        }
    }

    /// Collect the file changes of background commands that finished while the
    /// model was working, recording them into the live turn's diff set.
    pub(super) async fn reconcile_bg_shell_ids(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        workspace: &str,
        bg_shell_states: &mut HashMap<String, PreShellFileState>,
        done_ids: Vec<String>,
    ) {
        for cmd_id in done_ids {
            if let Some(pre) = bg_shell_states.remove(&cmd_id) {
                let changed = tokio::task::spawn_blocking(move || collect_post_shell_changes(&pre))
                    .await
                    .unwrap_or_default();
                self.record_changed_paths_into_turn(turn, workspace, changed)
                    .await;
            }
        }
    }

    /// Wait (up to 45s, cancel-aware) for at least one tracked background
    /// command to finish, then report their statuses to the model. Returns
    /// `None` when the wait was cancelled (caller must treat the turn as
    /// cancelled) or `Some("")` when nothing needed reporting.
    pub(super) async fn wait_active_bg_commands(
        &self,
        turn: &Arc<Mutex<LiveTurn>>,
        active_bg_cmds: &mut HashMap<String, String>,
        max_output_chars: usize,
        untrusted_nonce: Option<&str>,
    ) -> Option<String> {
        let summary_list: Vec<String> = active_bg_cmds
            .values()
            .map(|c| truncate_chars(c, 48))
            .collect();
        {
            let mut g = lock_unpoison(turn);
            let detail = format!("Waiting for running command: {}…", summary_list.join(", "));
            let phase = json!({"stage": "waiting_command", "detail": detail});
            g.status_phase = Some(phase.clone());
            g.emit("status", phase);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
        let mut cancelled_wait = false;
        loop {
            let any_done = active_bg_cmds.keys().any(|id| {
                self.shell_pool
                    .bg_status_snapshot(id)
                    .map(|(done, _, _)| done)
                    .unwrap_or(true)
            });
            if any_done || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = super::live_turn::wait_turn_cancel(turn) => {
                    cancelled_wait = true;
                    break;
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
        if cancelled_wait {
            for id in active_bg_cmds.keys() {
                self.shell_pool.terminate_bg(id);
            }
            return None;
        }
        let mut updates = Vec::new();
        let mut finished_ids = Vec::new();
        for (id, cmd) in active_bg_cmds.iter() {
            if let Some((done, code, out)) = self.shell_pool.bg_status_snapshot(id) {
                let st = if done {
                    finished_ids.push(id.clone());
                    format!("finished (ExitCode: {})", code.unwrap_or(-1))
                } else {
                    "still running".to_string()
                };
                let body = if out.is_empty() {
                    "(no output yet)".to_string()
                } else {
                    let capped = if max_output_chars > 0 {
                        super::sanitize::cap_llm_tool_output(&out, max_output_chars)
                    } else {
                        out
                    };
                    super::sanitize::wrap_untrusted_output_with_nonce(
                        "run_command_bg",
                        &capped,
                        untrusted_nonce,
                    )
                };
                updates.push(format!(
                    "Command `{}` ({}) — {}:\n{}",
                    truncate_chars(cmd, 80),
                    id,
                    st,
                    body
                ));
            } else {
                finished_ids.push(id.clone());
            }
        }
        for id in finished_ids {
            active_bg_cmds.remove(&id);
        }
        if updates.is_empty() {
            Some(String::new())
        } else {
            Some(super::sanitize::format_harness_notice(&format!(
                "Background command(s) updated:\n\n{}\n\nInspect the results, poll `command_status` if any command is still running, resolve failures, and finish the task.",
                updates.join("\n\n")
            )))
        }
    }
}
